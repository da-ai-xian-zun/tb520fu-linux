// SPDX-License-Identifier: MIT
//! Offline dataplane, malformed input, resampler, model-resolution, and multi-client
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use serde_json::Value;
use tb520fu_asr::{
    downmix_to_mono_f32, i16_to_f32, parse_wav_bytes, resolve_model_dir,
    resolve_system_capture_target, serve_with_listener, AsrError, AsrErrorMsg, AsrEvent,
    AsrEventKind, AsrStateMsg, AudioCaptureProvider, AudioSource, CaptureStream, EngineConfig,
    LazySherpaBackend, ModelKind, RecognizerSession, ServerConfig, SessionBackend,
    StreamingResampler, SystemCaptureTarget,
};
fn build_pcm_wav(tag: u16, rate: u32, ch: u16, bits: u16, data: &[u8]) -> Vec<u8> {
    let block_align = ch.saturating_mul(bits / 8);
    let riff_len = 4 + 24 + 8 + (data.len() as u32);
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&ch.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate.saturating_mul(u32::from(block_align))).to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}
#[test]
fn wav_supports_pcm8_pcm24_pcm32_and_float64() {
    let w8 = parse_wav_bytes(&build_pcm_wav(1, 16_000, 1, 8, &[128, 255, 0])).unwrap();
    assert_eq!(w8.frames(), 3);
    assert!(w8.samples[0].abs() < 1e-6 && w8.samples[1] > 0.98 && (w8.samples[2] + 1.0).abs() < 1e-6);
    let w24 = parse_wav_bytes(&build_pcm_wav(1, 16_000, 1, 24, &[0x00, 0x00, 0x40, 0x00, 0x00, 0xC0])).unwrap();
    assert_eq!(w24.samples.len(), 2);
    assert!((w24.samples[0] - 0.5).abs() < 1e-6 && (w24.samples[1] + 0.5).abs() < 1e-6);
    let raw32: Vec<u8> = [1_073_741_824i32, -1_073_741_824i32].into_iter().flat_map(i32::to_le_bytes).collect();
    let w32 = parse_wav_bytes(&build_pcm_wav(1, 16_000, 1, 32, &raw32)).unwrap();
    assert!((w32.samples[0] - 0.5).abs() < 1e-6 && (w32.samples[1] + 0.5).abs() < 1e-6);
    let raw64: Vec<u8> = [0.25f64, f64::INFINITY, -2.5f64].into_iter().flat_map(f64::to_le_bytes).collect();
    let wf64 = parse_wav_bytes(&build_pcm_wav(3, 16_000, 1, 64, &raw64)).unwrap();
    assert_eq!(wf64.samples, vec![0.25, 0.0, -1.0]);
}
#[test]
fn wav_extensible_valid_and_truncated_rejected() {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&60u32.to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&16_000u32.to_le_bytes());
    buf.extend_from_slice(&32_000u32.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(&22u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(&4u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&[0u8; 14]);
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&4u32.to_le_bytes());
    buf.extend_from_slice(&16384i16.to_le_bytes());
    buf.extend_from_slice(&(-16384i16).to_le_bytes());
    let parsed = parse_wav_bytes(&buf).unwrap();
    assert_eq!(parsed.frames(), 2);
    let mut bad_ext = Vec::new();
    bad_ext.extend_from_slice(b"RIFF\x24\x00\x00\x00WAVEfmt ");
    bad_ext.extend_from_slice(&20u32.to_le_bytes());
    bad_ext.extend_from_slice(&0xFFFEu16.to_le_bytes());
    bad_ext.extend_from_slice(&[0u8; 18]);
    assert!(parse_wav_bytes(&bad_ext).is_err());
}
#[test]
fn wav_rejects_zero_channels_zero_rate_bad_bits_and_missing_chunks() {
    assert!(parse_wav_bytes(&build_pcm_wav(1, 16_000, 0, 16, &[0, 0])).is_err());
    assert!(parse_wav_bytes(&build_pcm_wav(1, 0, 1, 16, &[0, 0])).is_err());
    assert!(parse_wav_bytes(&build_pcm_wav(1, 16_000, 1, 12, &[0, 0, 0])).is_err());
    assert!(parse_wav_bytes(&build_pcm_wav(0x0055, 16_000, 1, 16, &[0, 0])).is_err());
    assert!(parse_wav_bytes(b"RIFF\x1c\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80>\x00\x00\x00}\x00\x00\x02\x00\x10\x00").is_err());
    assert!(parse_wav_bytes(b"RIFF\x10\x00\x00\x00WAVEdata\x04\x00\x00\x00\x00\x00\x00\x00").is_err());
}
#[test]
fn resampler_rejects_zero_rates_and_zero_channels() {
    assert!(StreamingResampler::new(0, 16_000).is_err());
    assert!(StreamingResampler::new(48_000, 0).is_err());
    assert!(downmix_to_mono_f32(&[0.1, 0.2], 0).is_err());
    let f = i16_to_f32(&[i16::MIN, 0, i16::MAX]);
    assert!((f[0] + 1.0).abs() < 1e-6 && f[1] == 0.0 && f[2] > 0.9999);
}
#[test]
fn resampler_single_sample_streaming_96k_and_repeated_flush_reset() {
    let mut r = StreamingResampler::new(96_000, 16_000).unwrap();
    assert_eq!((r.in_rate(), r.out_rate()), (96_000, 16_000));
    assert!(r.process(&[]).is_empty());
    assert!(r.flush().is_empty());
    let mut out = Vec::new();
    for _ in 0..9_600 {
        out.extend(r.process(&[0.5]));
    }
    out.extend(r.flush());
    assert!((out.len() as isize - 1_600).abs() <= 2);
    assert!(out[40..1550].iter().all(|&v| (v - 0.5).abs() < 1e-3));
    assert!(r.flush().is_empty());
}
#[test]
fn resolve_model_dir_zipformer2_ctc_nested_subdir_and_error_cases() {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("asr-g32-models-{ns}"));
    let nested = root.join("sherpa-zipformer-ctc");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("tokens.txt"), b"a 0\n").unwrap();
    fs::write(nested.join("model.int8.onnx"), b"onnx").unwrap();
    let resolved = resolve_model_dir(&root).unwrap();
    assert_eq!(resolved.kind.family_name(), "zipformer2-ctc");
    assert!(matches!(resolved.kind, ModelKind::Zipformer2Ctc { .. }));
    assert!(matches!(
        resolve_model_dir(&root.join("missing")),
        Err(AsrError::ModelNotFound(_))
    ));
    let empty_tok = root.join("only-tokens");
    fs::create_dir_all(&empty_tok).unwrap();
    fs::write(empty_tok.join("tokens.txt"), b"a 0\n").unwrap();
    let err = resolve_model_dir(&empty_tok).unwrap_err();
    assert!(err.to_string().contains("ASR model not found"));
    let _ = fs::remove_dir_all(root);
}
#[test]
fn lazy_backend_surfaces_clean_error_when_model_missing() {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let backend = LazySherpaBackend::new(EngineConfig {
        model_dir: std::env::temp_dir().join(format!("no-such-asr-model-{ns}")),
        ..EngineConfig::default()
    });
    let err = match backend.start_session() {
        Ok(_) => panic!("expected missing model error"),
        Err(e) => e,
    };
    assert!(err.contains("ASR model not found"), "got: {err}");
}
#[test]
fn capture_target_handles_empty_wpctl_and_pactl_fallback() {
    assert_eq!(
        resolve_system_capture_target("", None),
        SystemCaptureTarget::DefaultSinkMonitor {
            sink_id: None,
            sink_name: String::new(),
        }
    );
    assert_eq!(
        resolve_system_capture_target("", Some("alsa_output.HiFi__Speaker__sink")),
        SystemCaptureTarget::PreSpeakerProtect
    );
}
#[test]
fn wav_frames_per_chunk_and_duration_handle_edge_chunk_sizes() {
    let raw: Vec<u8> = (0..1600i16).flat_map(i16::to_le_bytes).collect();
    let wav = parse_wav_bytes(&build_pcm_wav(1, 16_000, 1, 16, &raw)).unwrap();
    assert_eq!(wav.frames_per_chunk(0), 1);
    assert_eq!(wav.frames_per_chunk(50), 800);
    assert_eq!(wav.chunks_ms(50).count(), 2);
}
#[test]
fn capture_target_selects_external_usb_dac_when_default_sink_not_builtin() {
    let usb_wpctl = "Audio\n ├─ Sinks:\n │  *   88. USB-C HiFi Dongle [vol: 0.80]\n ├─ Filters:\n │      36. tb520fu.speaker-protect [Audio/Sink]\n";
    assert_eq!(
        resolve_system_capture_target(usb_wpctl, Some("alsa_output.usb-dongle")),
        SystemCaptureTarget::DefaultSinkMonitor {
            sink_id: Some(88),
            sink_name: "USB-C HiFi Dongle".into(),
        }
    );
}
#[test]
fn resampler_multichannel_downmix_4ch_and_upsample_22k05_accuracy() {
    let quad = vec![0.4f32, 0.2, -0.2, 0.0, 1.0, 1.0, 0.0, 0.0];
    let mono = downmix_to_mono_f32(&quad, 4).unwrap();
    assert_eq!(mono.len(), 2);
    assert!((mono[0] - 0.1).abs() < 1e-6 && (mono[1] - 0.5).abs() < 1e-6);
    let mut r = StreamingResampler::new(22_050, 16_000).unwrap();
    let mut out = r.process(&vec![-0.3f32; 22_050]);
    out.extend(r.flush());
    assert!((out.len() as isize - 16_000).abs() <= 2);
    assert!(out[60..15_900].iter().all(|&v| (v + 0.3).abs() < 1e-3));
}
#[test]
fn event_messages_roundtrip_unicode_and_escaping() {
    let ev = AsrEvent::r#final("你好\t\"世界\" \\ 123", 42);
    let line = ev.to_json_line().unwrap();
    assert!(!line.contains('\n'));
    let parsed: AsrEvent = serde_json::from_str(&line).unwrap();
    assert_eq!(parsed.kind, AsrEventKind::Final);
    assert_eq!(parsed.seq, 42);
    let st: AsrStateMsg = serde_json::from_str(&AsrStateMsg::new(false, "").to_json_line().unwrap()).unwrap();
    assert!(!st.running && st.source.is_empty());
    let em: AsrErrorMsg = serde_json::from_str(&AsrErrorMsg::new("bad\nline").to_json_line().unwrap()).unwrap();
    assert_eq!(em.msg, "bad\nline");
}
struct BurstPcmReader {
    chunks_left: usize,
    fail_after: Option<usize>,
    odd_split: bool,
    step: usize,
}
impl Read for BurstPcmReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        thread::sleep(Duration::from_millis(10));
        if self.fail_after == Some(self.step) {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "simulated pw-record crash"));
        }
        if self.chunks_left == 0 {
            return Ok(0);
        }
        self.chunks_left -= 1;
        self.step += 1;
        if self.odd_split && self.step == 1 {
            buf[0] = 0x34;
            return Ok(1);
        }
        if self.odd_split && self.step == 2 {
            buf[0] = 0x12;
            return Ok(1);
        }
        let n = buf.len().min(640) & !1;
        for b in &mut buf[..n] {
            *b = 0x10;
        }
        Ok(n)
    }
}
struct ConfigurableCapture {
    mode: &'static str,
}
impl AudioCaptureProvider for ConfigurableCapture {
    fn open_source(&self, _source: AudioSource) -> Result<CaptureStream, String> {
        match self.mode {
            "open_err" => Err("pw-record missing".into()),
            "read_err" => Ok(CaptureStream::new(
                Box::new(BurstPcmReader { chunks_left: 5, fail_after: Some(1), odd_split: false, step: 0 }),
                16_000,
                1,
                Box::new(()),
            )),
            "eof_odd" => Ok(CaptureStream::new(
                Box::new(BurstPcmReader { chunks_left: 2, fail_after: None, odd_split: true, step: 0 }),
                16_000,
                1,
                Box::new(()),
            )),
            _ => Ok(CaptureStream::new(
                Box::new(BurstPcmReader { chunks_left: 200, fail_after: None, odd_split: false, step: 0 }),
                16_000,
                1,
                Box::new(()),
            )),
        }
    }
}
struct EchoSession {
    seq: u64,
    seen_samples: Vec<i16>,
    big_payload: bool,
}
impl RecognizerSession for EchoSession {
    fn accept_pcm_i16(&mut self, samples: &[i16], _rate: u32, _ch: u16) -> Result<Vec<AsrEvent>, String> {
        self.seen_samples.extend_from_slice(samples);
        self.seq += 1;
        let text = if self.big_payload {
            "x".repeat(32 * 1024)
        } else {
            format!("n={}", self.seen_samples.len())
        };
        Ok(vec![AsrEvent::partial(text, self.seq)])
    }
    fn finish(&mut self) -> Result<Vec<AsrEvent>, String> {
        self.seq += 1;
        let first = self.seen_samples.first().copied().unwrap_or(0);
        Ok(vec![AsrEvent::r#final(format!("done:0x{first:04x}"), self.seq)])
    }
}
struct EchoBackend {
    big_payload: bool,
}
impl SessionBackend for EchoBackend {
    fn start_session(&self) -> Result<Box<dyn RecognizerSession>, String> {
        Ok(Box::new(EchoSession {
            seq: 0,
            seen_samples: Vec::new(),
            big_payload: self.big_payload,
        }))
    }
}
fn temp_sock(tag: &str) -> (std::path::PathBuf, UnixListener) {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("asr-g32-sock-{tag}-{ns}"));
    fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("asr.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    (dir, listener)
}
fn read_until(r: &mut BufReader<UnixStream>, pred: impl Fn(&Value) -> bool) -> Value {
    let mut line = String::new();
    for _ in 0..64 {
        line.clear();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected socket EOF");
        let v: Value = serde_json::from_str(line.trim()).unwrap();
        if pred(&v) {
            return v;
        }
    }
    panic!("predicate not matched within 64 lines");
}
#[test]
fn server_recombines_odd_pcm_bytes_and_flushes_final_on_eof() {
    let (dir, listener) = temp_sock("odd-eof");
    let shutdown = Arc::new(AtomicBool::new(false));
    let sh = Arc::clone(&shutdown);
    let h = thread::spawn(move || {
        serve_with_listener(listener, ServerConfig { idle_timeout: Duration::from_millis(120), chunk_ms: 20 }, Arc::new(EchoBackend { big_payload: false }), Arc::new(ConfigurableCapture { mode: "eof_odd" }), sh)
    });
    let mut w = UnixStream::connect(dir.join("asr.sock")).unwrap();
    w.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut r = BufReader::new(w.try_clone().unwrap());
    writeln!(w, r#"{{"cmd":"start","source":"mic"}}"#).unwrap();
    let fin = read_until(&mut r, |v| v["type"] == "final");
    assert_eq!(fin["text"], "done:0x1234");
    let st = read_until(&mut r, |v| v["type"] == "state" && v["running"] == false);
    assert_eq!(st["source"], "");
    drop(r);
    drop(w);
    h.join().unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}
#[test]
fn server_broadcasts_capture_open_and_runtime_errors_then_recovers() {
    for mode in ["open_err", "read_err"] {
        let (dir, listener) = temp_sock(mode);
        let shutdown = Arc::new(AtomicBool::new(false));
        let sh = Arc::clone(&shutdown);
        let h = thread::spawn(move || {
            serve_with_listener(listener, ServerConfig { idle_timeout: Duration::from_millis(120), chunk_ms: 20 }, Arc::new(EchoBackend { big_payload: false }), Arc::new(ConfigurableCapture { mode }), sh)
        });
        let mut w = UnixStream::connect(dir.join("asr.sock")).unwrap();
        w.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = BufReader::new(w.try_clone().unwrap());
        writeln!(w, r#"{{"cmd":"start","source":"system"}}"#).unwrap();
        let err_msg = read_until(&mut r, |v| v["type"] == "error");
        assert!(!err_msg["msg"].as_str().unwrap_or("").is_empty());
        let st = read_until(&mut r, |v| v["type"] == "state" && v["running"] == false);
        assert_eq!(st["running"], false);
        shutdown.store(true, Ordering::SeqCst);
        drop(r);
        drop(w);
        h.join().unwrap().unwrap();
        let _ = fs::remove_dir_all(dir);
    }
}
#[test]
fn server_idempotent_same_source_start_and_explicit_stop_flushes_final() {
    let (dir, listener) = temp_sock("stop-flush");
    let shutdown = Arc::new(AtomicBool::new(false));
    let sh = Arc::clone(&shutdown);
    let h = thread::spawn(move || {
        serve_with_listener(listener, ServerConfig { idle_timeout: Duration::from_millis(120), chunk_ms: 20 }, Arc::new(EchoBackend { big_payload: false }), Arc::new(ConfigurableCapture { mode: "steady" }), sh)
    });
    let mut w = UnixStream::connect(dir.join("asr.sock")).unwrap();
    w.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut r = BufReader::new(w.try_clone().unwrap());
    writeln!(w, r#"{{"cmd":"start","source":"mic"}}"#).unwrap();
    let _ = read_until(&mut r, |v| v["type"] == "partial");
    writeln!(w, r#"{{"cmd":"start","source":"mic"}}"#).unwrap();
    let st_same = read_until(&mut r, |v| v["type"] == "state");
    assert_eq!(st_same["running"], true);
    assert_eq!(st_same["source"], "mic");
    writeln!(w, r#"{{"cmd":"stop"}}"#).unwrap();
    let fin = read_until(&mut r, |v| v["type"] == "final");
    assert!(fin["text"].as_str().unwrap().starts_with("done:"));
    let st_off = read_until(&mut r, |v| v["type"] == "state" && v["running"] == false);
    assert_eq!(st_off["running"], false);
    shutdown.store(true, Ordering::SeqCst);
    drop(r);
    drop(w);
    h.join().unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}
#[test]
fn server_evicts_stalled_slow_client_without_blocking_healthy_clients() {
    let (dir, listener) = temp_sock("slow-client");
    let shutdown = Arc::new(AtomicBool::new(false));
    let sh = Arc::clone(&shutdown);
    let h = thread::spawn(move || {
        serve_with_listener(listener, ServerConfig { idle_timeout: Duration::from_millis(150), chunk_ms: 10 }, Arc::new(EchoBackend { big_payload: true }), Arc::new(ConfigurableCapture { mode: "steady" }), sh)
    });
    let stalled = UnixStream::connect(dir.join("asr.sock")).unwrap();
    unsafe {
        use std::os::fd::AsRawFd;
        let small: libc::c_int = 4096;
        let _ = libc::setsockopt(
            stalled.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &small as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let mut fast_w = UnixStream::connect(dir.join("asr.sock")).unwrap();
    fast_w.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut fast_r = BufReader::new(fast_w.try_clone().unwrap());
    writeln!(fast_w, r#"{{"cmd":"start","source":"mic"}}"#).unwrap();
    let mut received = 0usize;
    while received < 12 {
        let v = read_until(&mut fast_r, |v| v["type"] == "partial");
        assert!(v["seq"].as_u64().unwrap() >= 1);
        received += 1;
    }
    shutdown.store(true, Ordering::SeqCst);
    drop(stalled);
    drop(fast_r);
    drop(fast_w);
    h.join().unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}
#[test]
fn server_handles_concurrent_multi_client_source_preemption_storm() {
    let (dir, listener) = temp_sock("preempt-storm");
    let sock_path = dir.join("asr.sock");
    let shutdown = Arc::new(AtomicBool::new(false));
    let sh = Arc::clone(&shutdown);
    let h = thread::spawn(move || {
        serve_with_listener(listener, ServerConfig { idle_timeout: Duration::from_millis(150), chunk_ms: 15 }, Arc::new(EchoBackend { big_payload: false }), Arc::new(ConfigurableCapture { mode: "steady" }), sh)
    });
    let done_count = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for idx in 0..4usize {
        let sp = sock_path.clone();
        let dc = Arc::clone(&done_count);
        workers.push(thread::spawn(move || {
            let mut w = UnixStream::connect(sp).unwrap();
            w.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut r = BufReader::new(w.try_clone().unwrap());
            let src = if idx.is_multiple_of(2) { "mic" } else { "system" };
            writeln!(w, r#"{{"cmd":"start","source":"{src}"}}"#).unwrap();
            writeln!(w, r#"{{"cmd":"status"}}"#).unwrap();
            let st = read_until(&mut r, |v| v["type"] == "state");
            assert!(st["running"].is_boolean());
            dc.fetch_add(1, Ordering::SeqCst);
        }));
    }
    for j in workers {
        j.join().unwrap();
    }
    assert_eq!(done_count.load(Ordering::SeqCst), 4);
    h.join().unwrap().unwrap();
    let _ = fs::remove_dir_all(dir);
}
