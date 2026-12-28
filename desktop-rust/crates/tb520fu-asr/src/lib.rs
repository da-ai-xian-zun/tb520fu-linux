// SPDX-License-Identifier: MIT
//! `tb520fu-asr`: local streaming speech recognition backend for TB520FU (Snapdragon 8 Gen 3).
//!
//! G1a + G1b: streaming engine (`sherpa-onnx` online C API via `libloading`), stateful polyphase
//! resampler, RIFF/WAVE reader, PipeWire `mic`/`system` (pre-speaker-protect) capture, and
//! socket-activated Unix domain socket daemon (`$XDG_RUNTIME_DIR/tb520fu-asr.sock`).

pub mod capture;
pub mod engine;
pub mod event;
pub mod ffi;
pub mod resample;
pub mod server;
pub mod wav;

pub use capture::{
    resolve_system_capture_target, AudioCaptureProvider, AudioSource, CaptureStream,
    PipeWireSubprocessCapture, SystemCaptureTarget, CAPTURE_CHANNELS, CAPTURE_SAMPLE_RATE,
    SPEAKER_PROTECT_NODE,
};
pub use engine::{
    resolve_model_dir, AsrEngine, AsrError, EngineConfig, ModelKind, ResolvedModel,
    StreamingSession, DEFAULT_MODEL_DIR, MODEL_SAMPLE_RATE,
};
pub use event::{
    parse_wire_line, AsrClientMsg, AsrErrorMsg, AsrEvent, AsrEventKind, AsrStateMsg,
    MAX_ASR_LINE_BYTES,
};
pub use resample::{downmix_to_mono_f32, i16_to_f32, StreamingResampler};
pub use server::{
    bind_or_adopt_listener, default_socket_path, serve_with_listener, LazySherpaBackend,
    RecognizerSession, ServerConfig, SessionBackend, DEFAULT_IDLE_TIMEOUT_SECS, LIVE_CHUNK_MS,
};
pub use wav::{parse_wav_bytes, read_wav, WavData};

/// Default chunk duration in milliseconds used by `tb520fu-asr transcribe` to simulate real-time.
pub const DEFAULT_CHUNK_MS: u32 = 100;
