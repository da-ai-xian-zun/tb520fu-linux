// SPDX-License-Identifier: MIT
//! Unix domain socket server (`$XDG_RUNTIME_DIR/tb520fu-asr.sock`), systemd socket activation,
//! single-session audio capture coordinator, multi-client broadcast, and 60s idle auto-exit.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::capture::{AudioCaptureProvider, AudioSource};
use crate::engine::{AsrEngine, EngineConfig, StreamingSession};
use crate::event::{AsrErrorMsg, AsrEvent, AsrStateMsg};

pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
pub const LIVE_CHUNK_MS: u32 = 50;
const MAX_CMD_LINE_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CLIENTS: usize = 32;

/// Abstraction over streaming ASR sessions so socket protocol tests run offline without models.
pub trait RecognizerSession: Send {
    fn accept_pcm_i16(&mut self, samples: &[i16], rate: u32, ch: u16) -> Result<Vec<AsrEvent>, String>;
    fn finish(&mut self) -> Result<Vec<AsrEvent>, String>;
}

impl RecognizerSession for StreamingSession {
    fn accept_pcm_i16(&mut self, samples: &[i16], rate: u32, ch: u16) -> Result<Vec<AsrEvent>, String> {
        StreamingSession::accept_pcm_i16(self, samples, rate, ch).map_err(|e| e.to_string())
    }

    fn finish(&mut self) -> Result<Vec<AsrEvent>, String> {
        StreamingSession::finish(self).map_err(|e| e.to_string())
    }
}

pub trait SessionBackend: Send + Sync {
    fn start_session(&self) -> Result<Box<dyn RecognizerSession>, String>;
}

/// Lazily initializes `AsrEngine` on the first `start` command so socket activation stays fast
/// and clear JSON error messages can be returned over the socket if the model is missing.
pub struct LazySherpaBackend {
    cfg: EngineConfig,
    engine: Mutex<Option<AsrEngine>>,
}

impl LazySherpaBackend {
    pub fn new(cfg: EngineConfig) -> Self {
        Self {
            cfg,
            engine: Mutex::new(None),
        }
    }
}

impl SessionBackend for LazySherpaBackend {
    fn start_session(&self) -> Result<Box<dyn RecognizerSession>, String> {
        let mut guard = self.engine.lock().map_err(|_| "engine mutex poisoned".to_string())?;
        if guard.is_none() {
            let eng = AsrEngine::new(self.cfg.clone()).map_err(|e| e.to_string())?;
            *guard = Some(eng);
        }
        let s = guard
            .as_ref()
            .expect("initialized")
            .start_session()
            .map_err(|e| e.to_string())?;
        Ok(Box::new(s))
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
enum ClientCmd {
    Start { source: AudioSource },
    Stop,
    Status,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub idle_timeout: Duration,
    pub chunk_ms: u32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            chunk_ms: LIVE_CHUNK_MS,
        }
    }
}

enum HubEvent {
    ClientConnected { id: u64, writer: UnixStream },
    ClientLine { id: u64, line: String },
    ClientProtocolError { id: u64, msg: &'static str },
    ClientDisconnected { id: u64 },
    AsrOutput { session_gen: u64, event: AsrEvent },
    CaptureFailed { session_gen: u64, err: String },
    CaptureEof { session_gen: u64 },
}

struct ActiveWorker {
    source: AudioSource,
    session_gen: u64,
    stop_flag: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl ActiveWorker {
    fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

pub fn default_socket_path() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("tb520fu-asr.sock"));
        }
    }
    let uid = unsafe { libc::geteuid() };
    Ok(PathBuf::from(format!("/run/user/{uid}/tb520fu-asr.sock")))
}

/// Acquire either a systemd socket-activated listener (`LISTEN_FDS` fd 3) or bind `sock_path`.
/// Returns `(listener, systemd_owned)`.
pub fn bind_or_adopt_listener(sock_path: &Path) -> Result<(UnixListener, bool), String> {
    if let (Ok(fds), Ok(pid)) = (std::env::var("LISTEN_FDS"), std::env::var("LISTEN_PID")) {
        if pid.trim().parse::<u32>().ok() == Some(std::process::id())
            && fds.trim().parse::<i32>().unwrap_or(0) >= 1
        {
            let listener = unsafe { UnixListener::from_raw_fd(3) };
            return Ok((listener, true));
        }
    }

    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(sock_path) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(format!(
                "refusing to overwrite non-socket path {}",
                sock_path.display()
            ));
        }
        let _ = std::fs::remove_file(sock_path);
    }
    let prev_mask = unsafe { libc::umask(0o077) };
    let bind_res = UnixListener::bind(sock_path);
    unsafe {
        libc::umask(prev_mask);
    }
    let listener = bind_res.map_err(|e| format!("bind {}: {e}", sock_path.display()))?;
    let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600));
    Ok((listener, false))
}

fn send_json_line(stream: &mut UnixStream, json_line: &str) -> bool {
    let mut buf = Vec::with_capacity(json_line.len() + 1);
    buf.extend_from_slice(json_line.as_bytes());
    buf.push(b'\n');
    stream.write_all(&buf).is_ok() && stream.flush().is_ok()
}

fn broadcast_line(clients: &mut HashMap<u64, UnixStream>, json_line: &str) {
    clients.retain(|_, stream| send_json_line(stream, json_line));
}

fn state_json(active: &Option<ActiveWorker>) -> String {
    let (running, src) = match active {
        Some(w) => (true, w.source.as_str()),
        None => (false, ""),
    };
    AsrStateMsg::new(running, src)
        .to_json_line()
        .unwrap_or_else(|_| r#"{"type":"state","running":false,"source":""}"#.into())
}

fn error_json(msg: &str) -> String {
    AsrErrorMsg::new(msg)
        .to_json_line()
        .unwrap_or_else(|_| r#"{"type":"error","msg":"internal error"}"#.into())
}

fn spawn_capture_worker(
    source: AudioSource,
    session_gen: u64,
    chunk_ms: u32,
    mut stream: crate::capture::CaptureStream,
    mut recognizer: Box<dyn RecognizerSession>,
    tx: mpsc::Sender<HubEvent>,
) -> Result<ActiveWorker, String> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);

    let join = thread::spawn(move || {
        let rate = stream.sample_rate.max(1);
        let ch = stream.channels.max(1);
        let frames_per_chunk = ((u64::from(rate) * u64::from(chunk_ms.max(10))) / 1000).max(160) as usize;
        let samples_per_chunk = frames_per_chunk * usize::from(ch);
        let mut byte_buf = vec![0u8; samples_per_chunk * 2];
        let mut carry_byte: Option<u8> = None;
        // Start in silent-gated state (`> 12`) so enabling Live Subtitles while no audio plays
        // burns 0.0% ONNX CPU instead of feeding digital zeros at 29% A720 load; once audio
        // speaks and stops, 12 trailing silent chunks (~1.2s) still flow through so sherpa-onnx
        // endpointing finalizes and punctuates the sentence cleanly.
        let mut silent_chunks: u32 = 16;

        while !stop_clone.load(Ordering::SeqCst) {
            let start_off = if let Some(b) = carry_byte.take() {
                byte_buf[0] = b;
                1
            } else {
                0
            };
            match stream.reader.read(&mut byte_buf[start_off..]) {
                Ok(0) => {
                    if let Ok(finals) = recognizer.finish() {
                        for ev in finals {
                            if !ev.text.is_empty() {
                                let _ = tx.send(HubEvent::AsrOutput { session_gen, event: ev });
                            }
                        }
                    }
                    let _ = tx.send(HubEvent::CaptureEof { session_gen });
                    return;
                }
                Ok(n) => {
                    if stop_clone.load(Ordering::SeqCst) {
                        break;
                    }
                    let total = start_off + n;
                    let even = total & !1;
                    if total > even {
                        carry_byte = Some(byte_buf[total - 1]);
                    }
                    if even > 0 {
                        let mut pcm = Vec::with_capacity(even / 2);
                        let mut idx = 0;
                        while idx + 1 < even {
                            pcm.push(i16::from_le_bytes([byte_buf[idx], byte_buf[idx + 1]]));
                            idx += 2;
                        }
                        if pcm.iter().all(|&s| s.unsigned_abs() <= 2) {
                            silent_chunks = silent_chunks.saturating_add(1);
                            if silent_chunks > 12 {
                                continue;
                            }
                        } else {
                            silent_chunks = 0;
                        }
                        match recognizer.accept_pcm_i16(&pcm, rate, ch) {
                            Ok(events) => {
                                for ev in events {
                                    let _ = tx.send(HubEvent::AsrOutput { session_gen, event: ev });
                                }
                            }
                            Err(err) => {
                                let _ = tx.send(HubEvent::CaptureFailed { session_gen, err });
                                return;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if !stop_clone.load(Ordering::SeqCst) {
                        let _ = tx.send(HubEvent::CaptureFailed {
                            session_gen,
                            err: format!("audio capture read error: {e}"),
                        });
                    }
                    return;
                }
            }
        }

        // Flush any trailing partial text upon explicit stop / source switch
        drop(stream);
        if let Ok(finals) = recognizer.finish() {
            for ev in finals {
                if !ev.text.is_empty() {
                    let _ = tx.send(HubEvent::AsrOutput { session_gen, event: ev });
                }
            }
        }
    });

    Ok(ActiveWorker {
        source,
        session_gen,
        stop_flag,
        join: Some(join),
    })
}

/// Run the single-instance ASR socket server until `shutdown` is set or `idle_timeout` elapses
/// with zero connected clients.
pub fn serve_with_listener(
    listener: UnixListener,
    cfg: ServerConfig,
    backend: Arc<dyn SessionBackend>,
    capture: Arc<dyn AudioCaptureProvider>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;

    let (tx, rx) = mpsc::channel::<HubEvent>();
    let accept_stop = Arc::new(AtomicBool::new(false));
    let accept_stop_clone = Arc::clone(&accept_stop);
    let live_clients = Arc::new( std::sync::atomic::AtomicUsize::new(0));
    let live_clients_accept = Arc::clone(&live_clients);
    let tx_accept = tx.clone();

    let accept_handle = thread::spawn(move || {
        let mut next_client_id: u64 = 1;
        while !accept_stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    let prev_cnt = live_clients_accept.fetch_add(1, Ordering::SeqCst);
                    if prev_cnt >= MAX_CONCURRENT_CLIENTS {
                        live_clients_accept.fetch_sub(1, Ordering::SeqCst);
                        let _ = send_json_line(&mut stream, &error_json("too many concurrent ASR clients"));
                        continue;
                    }
                    let Ok(reader_stream) = stream.try_clone() else {
                        live_clients_accept.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    };
                    let id = next_client_id;
                    next_client_id += 1;
                    if tx_accept
                        .send(HubEvent::ClientConnected { id, writer: stream })
                        .is_err()
                    {
                        live_clients_accept.fetch_sub(1, Ordering::SeqCst);
                        break;
                    }
                    let tx_reader = tx_accept.clone();
                    let live_reader_cnt = Arc::clone(&live_clients_accept);
                    thread::spawn(move || {
                        let mut br = BufReader::new(reader_stream);
                        let mut raw = Vec::new();
                        loop {
                            raw.clear();
                            match br.by_ref().take((MAX_CMD_LINE_BYTES + 1) as u64).read_until(b'\n', &mut raw) {
                                Ok(0) => break,
                                Ok(_) => {
                                    if raw.len() > MAX_CMD_LINE_BYTES {
                                        let _ = tx_reader.send(HubEvent::ClientProtocolError {
                                            id,
                                            msg: "command line exceeds 16384 bytes",
                                        });
                                        break;
                                    }
                                    let Ok(text) = std::str::from_utf8(&raw) else {
                                        let _ = tx_reader.send(HubEvent::ClientProtocolError {
                                            id,
                                            msg: "command line is not valid UTF-8",
                                        });
                                        break;
                                    };
                                    let trimmed = text.trim().to_string();
                                    if trimmed.is_empty() {
                                        continue;
                                    }
                                    if tx_reader
                                        .send(HubEvent::ClientLine { id, line: trimmed })
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                        live_reader_cnt.fetch_sub(1, Ordering::SeqCst);
                        let _ = tx_reader.send(HubEvent::ClientDisconnected { id });
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
                {
                    thread::sleep(Duration::from_millis(60));
                }
                Err(e) => {
                    eprintln!("tb520fu-asr: accept error on control socket: {e}");
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
                    ) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }
        }
    });

    let mut clients: HashMap<u64, UnixStream> = HashMap::new();
    let mut active: Option<ActiveWorker> = None;
    let mut session_gen: u64 = 0;
    let mut idle_since = Instant::now();
    let mut deferred: VecDeque<HubEvent> = VecDeque::new();

    while !shutdown.load(Ordering::SeqCst) {
        let next_ev = if let Some(ev) = deferred.pop_front() {
            Ok(ev)
        } else {
            rx.recv_timeout(Duration::from_millis(100))
        };
        match next_ev {
            Ok(HubEvent::ClientConnected { id, writer }) => {
                clients.insert(id, writer);
            }
            Ok(HubEvent::ClientProtocolError { id, msg }) => {
                if let Some(mut s) = clients.remove(&id) {
                    let _ = send_json_line(&mut s, &error_json(msg));
                }
                if clients.is_empty() {
                    if let Some(mut w) = active.take() {
                        w.stop_and_join();
                    }
                    idle_since = Instant::now();
                }
            }
            Ok(HubEvent::ClientDisconnected { id }) => {
                clients.remove(&id);
                if clients.is_empty() {
                    if let Some(mut w) = active.take() {
                        w.stop_and_join();
                    }
                    idle_since = Instant::now();
                }
            }
            Ok(HubEvent::ClientLine { id, line }) => {
                match serde_json::from_str::<ClientCmd>(&line) {
                    Ok(ClientCmd::Status) => {
                        let st = state_json(&active);
                        if let Some(s) = clients.get_mut(&id) {
                            if !send_json_line(s, &st) {
                                clients.remove(&id);
                            }
                        }
                    }
                    Ok(ClientCmd::Stop) => {
                        if let Some(mut w) = active.take() {
                            let stopped_gen = w.session_gen;
                            w.stop_and_join();
                            while let Ok(ev) = rx.try_recv() {
                                match ev {
                                    HubEvent::AsrOutput { session_gen: g, event } if g == stopped_gen => {
                                        if let Ok(jl) = event.to_json_line() {
                                            broadcast_line(&mut clients, &jl);
                                        }
                                    }
                                    other => deferred.push_back(other),
                                }
                            }
                        }
                        let st = state_json(&active);
                        broadcast_line(&mut clients, &st);
                    }
                    Ok(ClientCmd::Start { source }) => {
                        if active.as_ref().is_some_and(|w| w.source == source) {
                            let st = state_json(&active);
                            if let Some(s) = clients.get_mut(&id) {
                                if !send_json_line(s, &st) {
                                    clients.remove(&id);
                                }
                            }
                            continue;
                        }
                        if let Some(mut prev) = active.take() {
                            let stopped_gen = prev.session_gen;
                            prev.stop_and_join();
                            while let Ok(ev) = rx.try_recv() {
                                match ev {
                                    HubEvent::AsrOutput { session_gen: g, event } if g == stopped_gen => {
                                        if let Ok(jl) = event.to_json_line() {
                                            broadcast_line(&mut clients, &jl);
                                        }
                                    }
                                    other => deferred.push_back(other),
                                }
                            }
                        }
                        // Open audio capture BEFORE initializing ONNX recognizer: `pw-record`'s
                        // 256 KiB kernel pipe (~8.2s at 16 kHz mono s16le) buffers early speech
                        // while ONNX loads (~2.3s on cold start), so opening words are never lost.
                        let opened_stream = match capture.open_source(source) {
                            Ok(st) => st,
                            Err(err) => {
                                let ej = error_json(&err);
                                broadcast_line(&mut clients, &ej);
                                let st = state_json(&active);
                                broadcast_line(&mut clients, &st);
                                continue;
                            }
                        };
                        match backend.start_session() {
                            Ok(rec_sess) => {
                                session_gen += 1;
                                match spawn_capture_worker(
                                    source,
                                    session_gen,
                                    cfg.chunk_ms,
                                    opened_stream,
                                    rec_sess,
                                    tx.clone(),
                                ) {
                                    Ok(worker) => {
                                        active = Some(worker);
                                        let st = state_json(&active);
                                        broadcast_line(&mut clients, &st);
                                    }
                                    Err(err) => {
                                        let ej = error_json(&err);
                                        broadcast_line(&mut clients, &ej);
                                        let st = state_json(&active);
                                        broadcast_line(&mut clients, &st);
                                    }
                                }
                            }
                            Err(err) => {
                                drop(opened_stream);
                                let ej = error_json(&err);
                                if let Some(s) = clients.get_mut(&id) {
                                    let _ = send_json_line(s, &ej);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let ej = error_json(&format!("invalid command JSON: {e}"));
                        if let Some(s) = clients.get_mut(&id) {
                            if !send_json_line(s, &ej) {
                                clients.remove(&id);
                            }
                        }
                    }
                }
                if clients.is_empty() {
                    if let Some(mut w) = active.take() {
                        w.stop_and_join();
                    }
                    idle_since = Instant::now();
                }
            }
            Ok(HubEvent::AsrOutput {
                session_gen: gen_id,
                event,
            }) => {
                if active.as_ref().is_some_and(|w| w.session_gen == gen_id) {
                    if let Ok(jl) = event.to_json_line() {
                        broadcast_line(&mut clients, &jl);
                    }
                    if clients.is_empty() {
                        if let Some(mut w) = active.take() {
                            w.stop_and_join();
                        }
                        idle_since = Instant::now();
                    }
                }
            }
            Ok(HubEvent::CaptureFailed {
                session_gen: gen_id,
                err,
            }) => {
                if active.as_ref().is_some_and(|w| w.session_gen == gen_id) {
                    if let Some(mut w) = active.take() {
                        w.stop_and_join();
                    }
                    broadcast_line(&mut clients, &error_json(&err));
                    broadcast_line(&mut clients, &state_json(&active));
                }
            }
            Ok(HubEvent::CaptureEof {
                session_gen: gen_id,
            }) => {
                if active.as_ref().is_some_and(|w| w.session_gen == gen_id) {
                    if let Some(mut w) = active.take() {
                        w.stop_and_join();
                    }
                    broadcast_line(&mut clients, &state_json(&active));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if clients.is_empty() && idle_since.elapsed() >= cfg.idle_timeout {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if let Some(mut w) = active.take() {
        w.stop_and_join();
    }
    accept_stop.store(true, Ordering::SeqCst);
    let _ = accept_handle.join();
    Ok(())
}

#[cfg(test)]
mod g32_fix04_server_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn bind_refuses_regular_file_or_symlink_and_oversized_line_returns_error() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("asr-fix04-{ns}"));
        std::fs::create_dir_all(&td).unwrap();
        let reg = td.join("keep.txt");
        std::fs::write(&reg, b"important").unwrap();
        assert!(bind_or_adopt_listener(&reg).is_err());
        assert_eq!(std::fs::read(&reg).unwrap(), b"important");
        let sym = td.join("sym.sock");
        symlink(&reg, &sym).unwrap();
        assert!(bind_or_adopt_listener(&sym).is_err());
        let sock = td.join("real.sock");
        let (listener, sd) = bind_or_adopt_listener(&sock).unwrap();
        assert!(!sd);
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        struct DummyBackend;
        impl SessionBackend for DummyBackend {
            fn start_session(&self) -> Result<Box<dyn RecognizerSession>, String> {
                Err("unused".into())
            }
        }
        struct DummyCap;
        impl AudioCaptureProvider for DummyCap {
            fn open_source(&self, _: AudioSource) -> Result<crate::capture::CaptureStream, String> {
                Err("unused".into())
            }
        }
        let sh = Arc::new(AtomicBool::new(false));
        let sh2 = Arc::clone(&sh);
        let handle = thread::spawn(move || {
            serve_with_listener(
                listener,
                ServerConfig { idle_timeout: Duration::from_millis(120), chunk_ms: 20 },
                Arc::new(DummyBackend),
                Arc::new(DummyCap),
                sh2,
            )
        });
        let mut c = UnixStream::connect(&sock).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = BufReader::new(c.try_clone().unwrap());
        let huge = "x".repeat(MAX_CMD_LINE_BYTES + 256);
        let _ = c.write_all(huge.as_bytes());
        let _ = c.flush();
        let mut reply = String::new();
        r.read_line(&mut reply).unwrap();
        assert!(reply.contains("error") && reply.contains("16384"), "got: {reply}");
        sh.store(true, Ordering::SeqCst);
        drop(r);
        drop(c);
        handle.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(td);
    }
}
