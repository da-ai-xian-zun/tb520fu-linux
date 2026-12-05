// SPDX-License-Identifier: MIT
//! End-to-end socket protocol tests (`start` / `stop` / `status`, multi-client broadcast,
//! `mic` <-> `system` source switching, immediate capture teardown when all clients disconnect,
//! and idle auto-exit) using fake PCM audio without requiring PipeWire or model weights.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tb520fu_asr::{
    serve_with_listener, AsrEvent, AudioCaptureProvider, AudioSource, CaptureStream,
    RecognizerSession, ServerConfig, SessionBackend,
};

struct FakeCaptureGuard {
    active_streams: Arc<AtomicUsize>,
}

impl Drop for FakeCaptureGuard {
    fn drop(&mut self) {
        self.active_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

struct PacedPcmReader {
    sample_val: i16,
    emitted_chunks: usize,
}

impl Read for PacedPcmReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        thread::sleep(Duration::from_millis(20));
        self.emitted_chunks += 1;
        let even = (buf.len() & !1).min(1600);
        let bytes = self.sample_val.to_le_bytes();
        let mut i = 0;
        while i + 1 < even {
            buf[i] = bytes[0];
            buf[i + 1] = bytes[1];
            i += 2;
        }
        Ok(even)
    }
}

struct FakeCaptureProvider {
    active_streams: Arc<AtomicUsize>,
    history: Arc<Mutex<Vec<AudioSource>>>,
}

impl AudioCaptureProvider for FakeCaptureProvider {
    fn open_source(&self, source: AudioSource) -> Result<CaptureStream, String> {
        self.active_streams.fetch_add(1, Ordering::SeqCst);
        self.history.lock().unwrap().push(source);
        let sample_val = match source {
            AudioSource::Mic => 1000i16,
            AudioSource::System => 2000i16,
        };
        Ok(CaptureStream::new(
            Box::new(PacedPcmReader {
                sample_val,
                emitted_chunks: 0,
            }),
            16_000,
            1,
            Box::new(FakeCaptureGuard {
                active_streams: Arc::clone(&self.active_streams),
            }),
        ))
    }
}

struct FakeRecognizerSession {
    seq: u64,
    chunks: usize,
    tag: &'static str,
}

impl RecognizerSession for FakeRecognizerSession {
    fn accept_pcm_i16(&mut self, samples: &[i16], _rate: u32, _ch: u16) -> Result<Vec<AsrEvent>, String> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        self.tag = if samples[0] >= 1500 { "system" } else { "mic" };
        self.chunks += 1;
        if self.chunks <= 2 {
            self.seq += 1;
            Ok(vec![AsrEvent::partial(
                format!("{}-partial-{}", self.tag, self.chunks),
                self.seq,
            )])
        } else {
            Ok(Vec::new())
        }
    }

    fn finish(&mut self) -> Result<Vec<AsrEvent>, String> {
        if self.chunks > 0 {
            self.seq += 1;
            Ok(vec![AsrEvent::r#final(
                format!("{}-final", self.tag),
                self.seq,
            )])
        } else {
            Ok(Vec::new())
        }
    }
}

struct FakeBackend;

impl SessionBackend for FakeBackend {
    fn start_session(&self) -> Result<Box<dyn RecognizerSession>, String> {
        Ok(Box::new(FakeRecognizerSession {
            seq: 0,
            chunks: 0,
            tag: "mic",
        }))
    }
}

fn send_cmd(stream: &mut UnixStream, cmd_json: &str) {
    writeln!(stream, "{cmd_json}").unwrap();
    stream.flush().unwrap();
}

fn recv_until<F>(reader: &mut BufReader<UnixStream>, pred: F) -> Value
where
    F: Fn(&Value) -> bool,
{
    let mut line = String::new();
    for _ in 0..32 {
        line.clear();
        let n = reader.read_line(&mut line).expect("socket read");
        assert!(n > 0, "unexpected EOF while waiting for expected message");
        let v: Value = serde_json::from_str(line.trim()).expect("valid JSON line");
        if pred(&v) {
            return v;
        }
    }
    panic!("did not observe matching message within 32 lines");
}

#[test]
fn multi_client_source_switch_disconnect_stop_and_idle_exit() {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sock_dir = std::env::temp_dir().join(format!("tb520fu-asr-e2e-{ns}"));
    std::fs::create_dir_all(&sock_dir).unwrap();
    let sock_path = sock_dir.join("tb520fu-asr.sock");

    let listener = UnixListener::bind(&sock_path).unwrap();
    let active_streams = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::new(FakeCaptureProvider {
        active_streams: Arc::clone(&active_streams),
        history: Arc::clone(&history),
    });
    let backend = Arc::new(FakeBackend);
    let shutdown = Arc::new(AtomicBool::new(false));

    let server_handle = thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        move || {
            serve_with_listener(
                listener,
                ServerConfig {
                    idle_timeout: Duration::from_millis(180),
                    chunk_ms: 20,
                },
                backend,
                capture,
                shutdown,
            )
        }
    });

    // 1. Client A connects, checks initial idle status, and starts "mic"
    let mut c1_w = UnixStream::connect(&sock_path).unwrap();
    c1_w.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut c1_r = BufReader::new(c1_w.try_clone().unwrap());

    send_cmd(&mut c1_w, r#"{"cmd":"status"}"#);
    let st0 = recv_until(&mut c1_r, |v| v["type"] == "state");
    assert_eq!(st0["running"], false);
    assert_eq!(st0["source"], "");

    send_cmd(&mut c1_w, r#"{"cmd":"start","source":"mic"}"#);
    let st1 = recv_until(&mut c1_r, |v| v["type"] == "state" && v["running"] == true);
    assert_eq!(st1["source"], "mic");
    assert_eq!(active_streams.load(Ordering::SeqCst), 1);

    let p1 = recv_until(&mut c1_r, |v| v["type"] == "partial");
    assert_eq!(p1["text"], "mic-partial-1");

    // 2. Client B connects, checks status, then switches source to "system"
    let mut c2_w = UnixStream::connect(&sock_path).unwrap();
    c2_w.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut c2_r = BufReader::new(c2_w.try_clone().unwrap());

    send_cmd(&mut c2_w, r#"{"cmd":"status"}"#);
    let st_b = recv_until(&mut c2_r, |v| v["type"] == "state");
    assert_eq!(st_b["running"], true);
    assert_eq!(st_b["source"], "mic");

    send_cmd(&mut c2_w, r#"{"cmd":"start","source":"system"}"#);

    // BOTH Client A and Client B receive the switched state ("system") and subsequent partials,
    // while total active capture streams stays strictly == 1!
    let c1_sw = recv_until(&mut c1_r, |v| v["type"] == "state" && v["source"] == "system");
    let c2_sw = recv_until(&mut c2_r, |v| v["type"] == "state" && v["source"] == "system");
    assert_eq!(c1_sw["running"], true);
    assert_eq!(c2_sw["running"], true);
    assert_eq!(active_streams.load(Ordering::SeqCst), 1);

    let c1_sys_p = recv_until(&mut c1_r, |v| {
        v["type"] == "partial" && v["text"].as_str().unwrap_or("").starts_with("system-")
    });
    let c2_sys_p = recv_until(&mut c2_r, |v| {
        v["type"] == "partial" && v["text"].as_str().unwrap_or("").starts_with("system-")
    });
    assert!(c1_sys_p["seq"].as_u64().unwrap() >= 1);
    assert!(c2_sys_p["seq"].as_u64().unwrap() >= 1);

    // Invalid command produces {"type":"error","msg":"..."} without interrupting session
    send_cmd(&mut c2_w, r#"{"cmd":"bogus"}"#);
    let err_v = recv_until(&mut c2_r, |v| v["type"] == "error");
    assert!(!err_v["msg"].as_str().unwrap_or("").is_empty());
    assert_eq!(active_streams.load(Ordering::SeqCst), 1);

    // 3. Disconnect BOTH clients without sending {"cmd":"stop"} -> capture stops immediately!
    drop(c1_r);
    drop(c1_w);
    drop(c2_r);
    drop(c2_w);

    let t_disc = Instant::now();
    while active_streams.load(Ordering::SeqCst) != 0 && t_disc.elapsed() < Duration::from_millis(500) {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        active_streams.load(Ordering::SeqCst),
        0,
        "capture stream must stop immediately after all clients disconnect"
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec![AudioSource::Mic, AudioSource::System]
    );

    // 4. Server exits automatically once idle_timeout (180 ms) elapses with 0 clients
    let res = server_handle.join().expect("server thread panicked");
    assert!(res.is_ok());

    let _ = std::fs::remove_dir_all(&sock_dir);
}
