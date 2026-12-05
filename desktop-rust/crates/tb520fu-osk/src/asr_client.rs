// SPDX-License-Identifier: MIT
//! Pure-`std` non-blocking Unix domain socket client for `$XDG_RUNTIME_DIR/tb520fu-asr.sock`.
//!
//! Spawns zero connections, zero background threads, and zero wakeups while inactive.
//! Enforces a 16 KiB per-line limit, supports custom socket path injection for offline unit tests,
//! pokes `wakeup_fd` (`eventfd`) on incoming messages, and sends `{"cmd":"stop"}` before closing
//! the socket on `stop()` or `Drop`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Deserialize;

pub const MAX_ASR_LINE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrClientMsg {
    Partial { text: String, seq: u64 },
    Final { text: String, seq: u64 },
    State { running: bool, source: String },
    Error(String),
    ConnectFailed(String),
    Disconnected,
}

#[derive(Debug, Deserialize)]
struct WireEnvelope {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    source: String,
    #[serde(default)]
    msg: String,
}

struct ActiveConn {
    conn_gen: u64,
    cancelled: Arc<AtomicBool>,
    writer: Arc<Mutex<Option<UnixStream>>>,
    rx: mpsc::Receiver<(u64, AsrClientMsg)>,
    _join: JoinHandle<()>,
}

impl ActiveConn {
    fn shutdown_now(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.writer.lock() {
            if let Some(mut s) = guard.take() {
                let _ = s.set_write_timeout(Some(Duration::from_millis(60)));
                let _ = s.write_all(b"{\"cmd\":\"stop\"}\n");
                let _ = s.flush();
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

pub struct AsrClient {
    sock_override: Option<PathBuf>,
    wakeup_fd: Option<i32>,
    next_gen: u64,
    active: Option<ActiveConn>,
}

impl Default for AsrClient {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AsrClient {
    pub fn new(wakeup_fd: Option<i32>) -> Self {
        Self {
            sock_override: None,
            wakeup_fd,
            next_gen: 1,
            active: None,
        }
    }

    pub fn set_wakeup_fd(&mut self, wakeup_fd: Option<i32>) {
        self.wakeup_fd = wakeup_fd;
    }

    pub fn set_socket_path(&mut self, path: Option<PathBuf>) {
        self.sock_override = path;
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn resolve_socket_path(&self) -> PathBuf {
        if let Some(ref p) = self.sock_override {
            return p.clone();
        }
        if let Ok(env_p) = std::env::var("TB520FU_ASR_SOCK") {
            let t = env_p.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let t = xdg.trim();
            if !t.is_empty() {
                return PathBuf::from(t).join("tb520fu-asr.sock");
            }
        }
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/run/user/{uid}/tb520fu-asr.sock"))
    }

    pub fn start(&mut self, source: &'static str) {
        self.stop();
        let conn_gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);

        let sock_path = self.resolve_socket_path();
        let wakeup_fd = self.wakeup_fd;
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancelled.clone();
        let writer_slot: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let writer_bg = writer_slot.clone();
        let (tx, rx) = mpsc::channel::<(u64, AsrClientMsg)>();

        let join = thread::Builder::new()
            .name(format!("asr-cli-{source}"))
            .spawn(move || {
                run_reader_thread(sock_path, source, conn_gen, cancel_bg, writer_bg, tx, wakeup_fd);
            })
            .expect("spawn asr reader thread");

        self.active = Some(ActiveConn {
            conn_gen,
            cancelled,
            writer: writer_slot,
            rx,
            _join: join,
        });
    }

    /// Send `{"cmd":"stop"}` and immediately close the Unix socket.
    pub fn stop(&mut self) {
        if let Some(mut conn) = self.active.take() {
            conn.shutdown_now();
        }
    }

    /// Drain pending background messages without blocking.
    pub fn drain_messages(&mut self) -> Vec<AsrClientMsg> {
        let Some(ref conn) = self.active else {
            return Vec::new();
        };
        let expected_gen = conn.conn_gen;
        let mut out = Vec::new();
        let mut drop_active = false;
        while let Ok((g, msg)) = conn.rx.try_recv() {
            if g != expected_gen {
                continue;
            }
            if matches!(
                msg,
                AsrClientMsg::ConnectFailed(_) | AsrClientMsg::Disconnected
            ) {
                drop_active = true;
            }
            out.push(msg);
        }
        if drop_active {
            self.stop();
        }
        out
    }
}

impl Drop for AsrClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn poke_wakeup(fd: Option<i32>) {
    if let Some(fd) = fd {
        if fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
            }
        }
    }
}

fn read_bounded_json_line<R: BufRead>(reader: &mut R, buf: &mut String) -> std::io::Result<usize> {
    buf.clear();
    let mut limited = reader.take((MAX_ASR_LINE_BYTES + 1) as u64);
    let n = limited.read_line(buf)?;
    if n == 0 {
        return Ok(0);
    }
    if n > MAX_ASR_LINE_BYTES && !buf.ends_with('\n') {
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = chunk.len();
            reader.consume(len);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ASR event line exceeded 16 KiB limit",
        ));
    }
    Ok(n)
}

pub fn parse_wire_line(line: &str) -> Option<AsrClientMsg> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let env: WireEnvelope = serde_json::from_str(trimmed).ok()?;
    match env.kind.as_str() {
        "partial" => Some(AsrClientMsg::Partial {
            text: env.text,
            seq: env.seq,
        }),
        "final" => Some(AsrClientMsg::Final {
            text: env.text,
            seq: env.seq,
        }),
        "state" => Some(AsrClientMsg::State {
            running: env.running,
            source: env.source,
        }),
        "error" => Some(AsrClientMsg::Error(if env.msg.is_empty() {
            "ASR error".into()
        } else {
            env.msg
        })),
        _ => None,
    }
}

fn run_reader_thread(
    sock_path: PathBuf,
    source: &'static str,
    conn_gen: u64,
    cancelled: Arc<AtomicBool>,
    writer_slot: Arc<Mutex<Option<UnixStream>>>,
    tx: mpsc::Sender<(u64, AsrClientMsg)>,
    wakeup_fd: Option<i32>,
) {
    let mut stream = match UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(e) => {
            if !cancelled.load(Ordering::SeqCst) {
                let _ = tx.send((conn_gen, AsrClientMsg::ConnectFailed(e.to_string())));
                poke_wakeup(wakeup_fd);
            }
            return;
        }
    };

    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let start_cmd = format!("{{\"cmd\":\"start\",\"source\":\"{source}\"}}\n");
    if let Err(e) = stream.write_all(start_cmd.as_bytes()).and_then(|_| stream.flush()) {
        if !cancelled.load(Ordering::SeqCst) {
            let _ = tx.send((conn_gen, AsrClientMsg::ConnectFailed(e.to_string())));
            poke_wakeup(wakeup_fd);
        }
        return;
    }

    let Ok(writer_clone) = stream.try_clone() else {
        if !cancelled.load(Ordering::SeqCst) {
            let _ = tx.send((conn_gen, AsrClientMsg::ConnectFailed("stream clone failed".into())));
            poke_wakeup(wakeup_fd);
        }
        return;
    };

    if cancelled.load(Ordering::SeqCst) {
        let mut w = writer_clone;
        let _ = w.write_all(b"{\"cmd\":\"stop\"}\n");
        let _ = w.shutdown(Shutdown::Both);
        return;
    }

    if let Ok(mut g) = writer_slot.lock() {
        *g = Some(writer_clone);
    }

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        match read_bounded_json_line(&mut reader, &mut line) {
            Ok(0) => {
                if !cancelled.load(Ordering::SeqCst) {
                    let _ = tx.send((conn_gen, AsrClientMsg::Disconnected));
                    poke_wakeup(wakeup_fd);
                }
                break;
            }
            Ok(_) => {
                if cancelled.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(msg) = parse_wire_line(&line) {
                    let _ = tx.send((conn_gen, msg));
                    poke_wakeup(wakeup_fd);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                if !cancelled.load(Ordering::SeqCst) {
                    let _ = tx.send((conn_gen, AsrClientMsg::Error(e.to_string())));
                    poke_wakeup(wakeup_fd);
                }
            }
            Err(_) => {
                if !cancelled.load(Ordering::SeqCst) {
                    let _ = tx.send((conn_gen, AsrClientMsg::Disconnected));
                    poke_wakeup(wakeup_fd);
                }
                break;
            }
        }
    }
}
