// SPDX-License-Identifier: MIT
//! High-level streaming ASR engine and session pipeline (`AsrEngine` / `StreamingSession`).

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, fs};

use serde::Deserialize;

use crate::event::AsrEvent;
use crate::ffi::{
    SherpaApi, SherpaOnnxOnlineRecognizer, SherpaOnnxOnlineRecognizerConfig, SherpaOnnxOnlineStream,
};
use crate::resample::{downmix_to_mono_f32, i16_to_f32, StreamingResampler};

pub const DEFAULT_MODEL_DIR: &str = "/usr/share/tb520fu-asr/model";
pub const MODEL_SAMPLE_RATE: u32 = 16_000;
const TAIL_PADDING_SAMPLES: usize = 10_560; // 0.66 s at 16 kHz to flush right-context chunks

#[derive(Debug, Clone)]
pub enum AsrError {
    ModelNotFound(String),
    LibraryLoad(String),
    RecognizerInit(String),
    InvalidAudio(String),
}

impl fmt::Display for AsrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotFound(m) => write!(f, "ASR model not found: {m}"),
            Self::LibraryLoad(m) => write!(f, "ASR runtime library error: {m}"),
            Self::RecognizerInit(m) => write!(f, "ASR recognizer init failed: {m}"),
            Self::InvalidAudio(m) => write!(f, "invalid PCM audio input: {m}"),
        }
    }
}
impl std::error::Error for AsrError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelKind {
    Transducer { encoder: PathBuf, decoder: PathBuf, joiner: PathBuf },
    Paraformer { encoder: PathBuf, decoder: PathBuf },
    Zipformer2Ctc { model: PathBuf },
}

impl ModelKind {
    pub fn family_name(&self) -> &'static str {
        match self {
            Self::Transducer { .. } => "transducer",
            Self::Paraformer { .. } => "paraformer",
            Self::Zipformer2Ctc { .. } => "zipformer2-ctc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub root_dir: PathBuf,
    pub tokens: PathBuf,
    pub kind: ModelKind,
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub model_dir: PathBuf,
    pub lib_dir: Option<PathBuf>,
    pub num_threads: usize,
    pub enable_endpoint: bool,
    pub rule1_min_trailing_silence: f32,
    pub rule2_min_trailing_silence: f32,
    pub rule3_min_utterance_length: f32,
    pub decoding_method: String,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            model_dir: PathBuf::from(DEFAULT_MODEL_DIR),
            lib_dir: None,
            num_threads: 1,
            enable_endpoint: true,
            rule1_min_trailing_silence: 2.4,
            rule2_min_trailing_silence: 0.85,
            rule3_min_utterance_length: 10.0,
            decoding_method: "greedy_search".to_string(),
        }
    }
}

struct RecognizerHandle { ptr: *const SherpaOnnxOnlineRecognizer, api: Arc<SherpaApi> }
unsafe impl Send for RecognizerHandle {}
unsafe impl Sync for RecognizerHandle {}
impl Drop for RecognizerHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.api.destroy_recognizer)(self.ptr) };
        }
    }
}

#[derive(Clone)]
pub struct AsrEngine {
    inner: Arc<RecognizerHandle>,
    resolved: ResolvedModel,
    num_threads: usize,
}

impl AsrEngine {
    pub fn new(config: EngineConfig) -> Result<Self, AsrError> {
        let resolved = resolve_model_dir(&config.model_dir)?;
        let api = Arc::new(
            SherpaApi::load(config.lib_dir.as_deref(), &resolved.root_dir)
                .map_err(AsrError::LibraryLoad)?,
        );
        let num_threads = config.num_threads.clamp(1, 32);

        let mut pool = Vec::new();
        let mut sys_cfg = SherpaOnnxOnlineRecognizerConfig::default();
        sys_cfg.feat_config.sample_rate = MODEL_SAMPLE_RATE as i32;
        sys_cfg.model_config.tokens = push_path_cstr(&mut pool, &resolved.tokens)?;
        let bpe_path = resolved.root_dir.join("bpe.vocab");
        if bpe_path.is_file() {
            sys_cfg.model_config.bpe_vocab = push_path_cstr(&mut pool, &bpe_path)?;
            sys_cfg.model_config.modeling_unit = push_cstr(&mut pool, "cjkchar+bpe")?;
        }
        sys_cfg.model_config.num_threads = num_threads as i32;
        sys_cfg.model_config.provider = push_cstr(&mut pool, "cpu")?;
        sys_cfg.decoding_method = push_cstr(&mut pool, &config.decoding_method)?;
        sys_cfg.enable_endpoint = i32::from(config.enable_endpoint);
        sys_cfg.rule1_min_trailing_silence = config.rule1_min_trailing_silence;
        sys_cfg.rule2_min_trailing_silence = config.rule2_min_trailing_silence;
        sys_cfg.rule3_min_utterance_length = config.rule3_min_utterance_length;

        match &resolved.kind {
            ModelKind::Transducer { encoder, decoder, joiner } => {
                sys_cfg.model_config.transducer.encoder = push_path_cstr(&mut pool, encoder)?;
                sys_cfg.model_config.transducer.decoder = push_path_cstr(&mut pool, decoder)?;
                sys_cfg.model_config.transducer.joiner = push_path_cstr(&mut pool, joiner)?;
            }
            ModelKind::Paraformer { encoder, decoder } => {
                sys_cfg.model_config.paraformer.encoder = push_path_cstr(&mut pool, encoder)?;
                sys_cfg.model_config.paraformer.decoder = push_path_cstr(&mut pool, decoder)?;
            }
            ModelKind::Zipformer2Ctc { model } => {
                sys_cfg.model_config.zipformer2_ctc.model = push_path_cstr(&mut pool, model)?;
            }
        }

        let ptr = unsafe { (api.create_recognizer)(&sys_cfg) };
        drop(pool);
        if ptr.is_null() {
            return Err(AsrError::RecognizerInit(format!(
                "SherpaOnnxCreateOnlineRecognizer returned NULL for {}",
                resolved.root_dir.display()
            )));
        }
        Ok(Self { inner: Arc::new(RecognizerHandle { ptr, api }), resolved, num_threads })
    }

    pub fn resolved_model(&self) -> &ResolvedModel { &self.resolved }
    pub fn runtime_version(&self) -> &str { &self.inner.api.version }
    pub fn runtime_library_path(&self) -> &Path { &self.inner.api.loaded_path }
    pub fn num_threads(&self) -> usize { self.num_threads }

    pub fn start_session(&self) -> Result<StreamingSession, AsrError> {
        let stream_ptr = unsafe { (self.inner.api.create_stream)(self.inner.ptr) };
        if stream_ptr.is_null() {
            return Err(AsrError::RecognizerInit("SherpaOnnxCreateOnlineStream returned NULL".into()));
        }
        Ok(StreamingSession {
            recognizer: Arc::clone(&self.inner),
            stream_ptr,
            resampler: None,
            next_seq: 1,
            last_partial: String::new(),
            emitted_any_final: false,
            finished: false,
        })
    }
}

#[derive(Deserialize)]
struct RawJsonResult { #[serde(default)] text: String }

pub struct StreamingSession {
    recognizer: Arc<RecognizerHandle>,
    stream_ptr: *const SherpaOnnxOnlineStream,
    resampler: Option<StreamingResampler>,
    next_seq: u64,
    last_partial: String,
    emitted_any_final: bool,
    finished: bool,
}
unsafe impl Send for StreamingSession {}
impl Drop for StreamingSession {
    fn drop(&mut self) {
        if !self.stream_ptr.is_null() {
            unsafe { (self.recognizer.api.destroy_stream)(self.stream_ptr) };
        }
    }
}

impl StreamingSession {
    pub fn accept_pcm_i16(&mut self, samples: &[i16], rate: u32, ch: u16) -> Result<Vec<AsrEvent>, AsrError> {
        self.accept_pcm_f32(&i16_to_f32(samples), rate, ch)
    }

    pub fn accept_pcm_f32(&mut self, samples: &[f32], rate: u32, ch: u16) -> Result<Vec<AsrEvent>, AsrError> {
        if self.finished {
            return Err(AsrError::InvalidAudio("cannot feed audio into a finished session".into()));
        }
        if rate == 0 {
            return Err(AsrError::InvalidAudio("sample_rate must be > 0".into()));
        }
        let mono = downmix_to_mono_f32(samples, ch).map_err(AsrError::InvalidAudio)?;
        if mono.is_empty() {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        if self.resampler.as_ref().is_none_or(|r| r.in_rate() != rate) {
            if let Some(mut prev) = self.resampler.take() {
                let tail = prev.flush();
                if !tail.is_empty() {
                    self.feed_16k_and_step(&tail, &mut events);
                }
            }
            self.resampler =
                Some(StreamingResampler::new(rate, MODEL_SAMPLE_RATE).map_err(AsrError::InvalidAudio)?);
        }
        let pcm16k = self.resampler.as_mut().expect("resampler initialized").process(&mono);
        if !pcm16k.is_empty() {
            self.feed_16k_and_step(&pcm16k, &mut events);
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<AsrEvent>, AsrError> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        if let Some(mut resampler) = self.resampler.take() {
            self.accept_16k_raw(&resampler.flush());
        }
        self.accept_16k_raw(&vec![0.0f32; TAIL_PADDING_SAMPLES]);
        unsafe { (self.recognizer.api.input_finished)(self.stream_ptr) };
        self.decode_available();

        let mut events = Vec::new();
        let text = self.current_text();
        if !text.is_empty() || !self.emitted_any_final {
            events.push(self.alloc_event(true, text));
        }
        self.last_partial.clear();
        Ok(events)
    }

    pub fn reset_utterance(&mut self) {
        if !self.finished {
            unsafe { (self.recognizer.api.reset)(self.recognizer.ptr, self.stream_ptr) };
            self.last_partial.clear();
        }
    }

    fn feed_16k_and_step(&mut self, pcm16k: &[f32], events: &mut Vec<AsrEvent>) {
        self.accept_16k_raw(pcm16k);
        self.decode_available();
        let text = self.current_text();
        if unsafe { (self.recognizer.api.is_endpoint)(self.recognizer.ptr, self.stream_ptr) != 0 } {
            if !text.is_empty() {
                events.push(self.alloc_event(true, text));
            }
            unsafe { (self.recognizer.api.reset)(self.recognizer.ptr, self.stream_ptr) };
            self.last_partial.clear();
        } else if !text.is_empty() && text != self.last_partial {
            self.last_partial = text.clone();
            events.push(self.alloc_event(false, text));
        }
    }

    fn accept_16k_raw(&self, pcm16k: &[f32]) {
        const MAX_ACCEPT_SAMPLES: usize = 160_000;
        let fn_accept = self.recognizer.api.accept_waveform;
        for chunk in pcm16k.chunks(MAX_ACCEPT_SAMPLES) {
            unsafe {
                fn_accept(
                    self.stream_ptr,
                    MODEL_SAMPLE_RATE as i32,
                    chunk.as_ptr(),
                    chunk.len() as i32,
                );
            }
        }
    }

    fn decode_available(&self) {
        unsafe {
            while (self.recognizer.api.is_ready)(self.recognizer.ptr, self.stream_ptr) != 0 {
                (self.recognizer.api.decode)(self.recognizer.ptr, self.stream_ptr);
            }
        }
    }

    fn current_text(&self) -> String {
        unsafe {
            let ptr = (self.recognizer.api.get_result_json)(self.recognizer.ptr, self.stream_ptr);
            if ptr.is_null() {
                return String::new();
            }
            let raw = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            (self.recognizer.api.destroy_result_json)(ptr);
            serde_json::from_str::<RawJsonResult>(&raw).map(|r| r.text.trim().to_string()).unwrap_or_default()
        }
    }

    fn alloc_event(&mut self, is_final: bool, text: String) -> AsrEvent {
        let seq = self.next_seq;
        self.next_seq += 1;
        if is_final {
            self.emitted_any_final = true;
            AsrEvent::r#final(text, seq)
        } else {
            AsrEvent::partial(text, seq)
        }
    }
}

pub fn resolve_model_dir(model_dir: &Path) -> Result<ResolvedModel, AsrError> {
    if !model_dir.is_dir() {
        return Err(AsrError::ModelNotFound(format!("directory does not exist: {}", model_dir.display())));
    }
    let root_dir = if model_dir.join("tokens.txt").is_file() {
        model_dir.to_path_buf()
    } else {
        let subs: Vec<PathBuf> = fs::read_dir(model_dir)
            .into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.is_dir() && p.join("tokens.txt").is_file())
            .collect();
        if subs.len() == 1 {
            subs.into_iter().next().unwrap()
        } else {
            return Err(AsrError::ModelNotFound(format!("missing tokens.txt in {}", model_dir.display())));
        }
    };

    let mut onnx: Vec<PathBuf> = fs::read_dir(&root_dir)
        .map_err(|e| AsrError::ModelNotFound(format!("read {}: {e}", root_dir.display())))?
        .flatten().map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("onnx"))
        .collect();
    onnx.sort();

    let enc = find_onnx(&onnx, "encoder", true).or_else(|| find_onnx(&onnx, "encoder", false));
    let dec_i8 = find_onnx(&onnx, "decoder", true);
    let dec_fp = find_onnx(&onnx, "decoder", false);
    let joiner = find_onnx(&onnx, "joiner", true).or_else(|| find_onnx(&onnx, "joiner", false));

    let kind = if let (Some(encoder), Some(joiner)) = (enc.clone(), joiner) {
        let decoder = dec_fp.or(dec_i8).ok_or_else(|| AsrError::ModelNotFound("missing decoder*.onnx".into()))?;
        ModelKind::Transducer { encoder, decoder, joiner }
    } else if let Some(encoder) = enc {
        let decoder = dec_i8.or(dec_fp).ok_or_else(|| AsrError::ModelNotFound("missing decoder*.onnx".into()))?;
        ModelKind::Paraformer { encoder, decoder }
    } else if let Some(model) = ["ctc", "model"]
        .into_iter()
        .find_map(|kw| find_onnx(&onnx, kw, true).or_else(|| find_onnx(&onnx, kw, false)))
    {
        ModelKind::Zipformer2Ctc { model }
    } else {
        return Err(AsrError::ModelNotFound(format!("no streaming ONNX weights in {}", root_dir.display())));
    };
    Ok(ResolvedModel { tokens: root_dir.join("tokens.txt"), root_dir, kind })
}

fn find_onnx(files: &[PathBuf], kw: &str, want_int8: bool) -> Option<PathBuf> {
    files.iter().find(|p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
            let l = name.to_ascii_lowercase();
            l.contains(kw) && (l.ends_with(".int8.onnx") == want_int8)
        })
    }).cloned()
}

fn push_cstr(pool: &mut Vec<CString>, s: &str) -> Result<*const c_char, AsrError> {
    let cs = CString::new(s).map_err(|e| AsrError::RecognizerInit(format!("invalid C string: {e}")))?;
    let ptr = cs.as_ptr();
    pool.push(cs);
    Ok(ptr)
}

fn push_path_cstr(pool: &mut Vec<CString>, path: &Path) -> Result<*const c_char, AsrError> {
    push_cstr(pool, path.to_str().ok_or_else(|| AsrError::ModelNotFound("non-UTF8 model path".into()))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn auto_detect_transducer_and_paraformer_layouts() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tb520fu-asr-td-{ns}"));
        fs::create_dir_all(&td).unwrap();
        for f in ["tokens.txt", "encoder.int8.onnx", "encoder.onnx", "decoder.int8.onnx", "decoder.onnx", "joiner.int8.onnx"] {
            fs::write(td.join(f), b"x").unwrap();
        }
        let ModelKind::Transducer { encoder, decoder, joiner } = resolve_model_dir(&td).unwrap().kind else {
            panic!("expected Transducer");
        };
        assert!(encoder.ends_with("encoder.int8.onnx") && decoder.ends_with("decoder.onnx") && joiner.ends_with("joiner.int8.onnx"));
        let _ = fs::remove_dir_all(&td);

        let pf = std::env::temp_dir().join(format!("tb520fu-asr-pf-{ns}"));
        fs::create_dir_all(&pf).unwrap();
        for f in ["tokens.txt", "encoder.int8.onnx", "decoder.int8.onnx"] {
            fs::write(pf.join(f), b"x").unwrap();
        }
        assert!(matches!(resolve_model_dir(&pf).unwrap().kind, ModelKind::Paraformer { .. }));
        let _ = fs::remove_dir_all(&pf);
    }
}
