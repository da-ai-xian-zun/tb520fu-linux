// SPDX-License-Identifier: MIT
//! Dynamic FFI bindings (`libloading`) to `sherpa-onnx` v2.0.x official C API (`c-api.h`).

use std::env;
use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::os::raw::{c_char, c_float};
use std::path::{Path, PathBuf};

use libloading::os::unix::Library as UnixLibrary;
use libloading::Library;

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineTransducerModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub joiner: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineParaformerModelConfig { pub encoder: *const c_char, pub decoder: *const c_char }
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineSingleModelConfig { pub model: *const c_char }
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxFeatureConfig { pub sample_rate: i32, pub feature_dim: i32 }
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineCtcFstDecoderConfig { pub graph: *const c_char, pub max_active: i32 }
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxHomophoneReplacerConfig {
    pub dict_dir: *const c_char,
    pub lexicon: *const c_char,
    pub rule_fsts: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineModelConfig {
    pub transducer: SherpaOnnxOnlineTransducerModelConfig,
    pub paraformer: SherpaOnnxOnlineParaformerModelConfig,
    pub zipformer2_ctc: SherpaOnnxOnlineSingleModelConfig,
    pub tokens: *const c_char,
    pub num_threads: i32,
    pub provider: *const c_char,
    pub debug: i32,
    pub model_type: *const c_char,
    pub modeling_unit: *const c_char,
    pub bpe_vocab: *const c_char,
    pub tokens_buf: *const c_char,
    pub tokens_buf_size: i32,
    pub nemo_ctc: SherpaOnnxOnlineSingleModelConfig,
    pub t_one_ctc: SherpaOnnxOnlineSingleModelConfig,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineRecognizerConfig {
    pub feat_config: SherpaOnnxFeatureConfig,
    pub model_config: SherpaOnnxOnlineModelConfig,
    pub decoding_method: *const c_char,
    pub max_active_paths: i32,
    pub enable_endpoint: i32,
    pub rule1_min_trailing_silence: c_float,
    pub rule2_min_trailing_silence: c_float,
    pub rule3_min_utterance_length: c_float,
    pub hotwords_file: *const c_char,
    pub hotwords_score: c_float,
    pub ctc_fst_decoder_config: SherpaOnnxOnlineCtcFstDecoderConfig,
    pub rule_fsts: *const c_char,
    pub rule_fars: *const c_char,
    pub blank_penalty: c_float,
    pub hotwords_buf: *const c_char,
    pub hotwords_buf_size: i32,
    pub hr: SherpaOnnxHomophoneReplacerConfig,
}

impl Default for SherpaOnnxOnlineRecognizerConfig {
    fn default() -> Self {
        // SAFETY: All C pointers/scalars in `SherpaOnnxOnlineRecognizerConfig` accept zeroed bits.
        let mut cfg = unsafe { MaybeUninit::<Self>::zeroed().assume_init() };
        cfg.feat_config = SherpaOnnxFeatureConfig { sample_rate: 16_000, feature_dim: 80 };
        cfg.model_config.num_threads = 1;
        cfg.max_active_paths = 4;
        cfg.enable_endpoint = 1;
        cfg.rule1_min_trailing_silence = 2.4;
        cfg.rule2_min_trailing_silence = 1.2;
        cfg.rule3_min_utterance_length = 20.0;
        cfg.hotwords_score = 1.5;
        cfg.ctc_fst_decoder_config.max_active = 3000;
        cfg
    }
}

#[repr(C)]
pub struct SherpaOnnxOnlineRecognizer { _private: [u8; 0] }
#[repr(C)]
pub struct SherpaOnnxOnlineStream { _private: [u8; 0] }

type FnGetVersionStr = unsafe extern "C" fn() -> *const c_char;
type FnCreateRecognizer =
    unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizerConfig) -> *const SherpaOnnxOnlineRecognizer;
type FnDestroyRecognizer = unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer);
type FnCreateStream =
    unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer) -> *const SherpaOnnxOnlineStream;
type FnDestroyStream = unsafe extern "C" fn(*const SherpaOnnxOnlineStream);
type FnAcceptWaveform = unsafe extern "C" fn(*const SherpaOnnxOnlineStream, i32, *const f32, i32);
type FnStreamPred =
    unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer, *const SherpaOnnxOnlineStream) -> i32;
type FnStreamAction =
    unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer, *const SherpaOnnxOnlineStream);
type FnGetResultJson =
    unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer, *const SherpaOnnxOnlineStream) -> *const c_char;
type FnDestroyResultJson = unsafe extern "C" fn(*const c_char);
type FnInputFinished = unsafe extern "C" fn(*const SherpaOnnxOnlineStream);

pub struct SherpaApi {
    pub(crate) create_recognizer: FnCreateRecognizer,
    pub(crate) destroy_recognizer: FnDestroyRecognizer,
    pub(crate) create_stream: FnCreateStream,
    pub(crate) destroy_stream: FnDestroyStream,
    pub(crate) accept_waveform: FnAcceptWaveform,
    pub(crate) is_ready: FnStreamPred,
    pub(crate) decode: FnStreamAction,
    pub(crate) get_result_json: FnGetResultJson,
    pub(crate) destroy_result_json: FnDestroyResultJson,
    pub(crate) reset: FnStreamAction,
    pub(crate) input_finished: FnInputFinished,
    pub(crate) is_endpoint: FnStreamPred,
    pub(crate) version: String,
    pub(crate) loaded_path: PathBuf,
    _c_api_lib: Library,
    _ort_lib: Option<Library>,
}

unsafe fn load_sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, String> {
    lib.get::<T>(name).map(|s| *s).map_err(|e| e.to_string())
}

impl SherpaApi {
    pub fn load(explicit_dir: Option<&Path>, model_dir: &Path) -> Result<Self, String> {
        let mut errors = Vec::new();
        for dir in candidate_lib_dirs(explicit_dir, model_dir) {
            let c_api_path = dir.join("libsherpa-onnx-c-api.so");
            if c_api_path.is_file() {
                match Self::open_from_dir(&dir, &c_api_path) {
                    Ok(api) => return Ok(api),
                    Err(e) => errors.push(format!("{}: {e}", c_api_path.display())),
                }
            }
        }
        match unsafe { Library::new("libsherpa-onnx-c-api.so") } {
            Ok(lib) => Self::bind_symbols(lib, None, PathBuf::from("libsherpa-onnx-c-api.so")),
            Err(e) => Err(format!(
                "libsherpa-onnx-c-api.so not found (run scripts/fetch-model.sh or set SHERPA_ONNX_LIB_DIR): {}; system dlopen: {e}",
                errors.join("; ")
            )),
        }
    }

    fn open_from_dir(dir: &Path, c_api_path: &Path) -> Result<Self, String> {
        let ort_path = dir.join("libonnxruntime.so");
        let ort_lib = if ort_path.is_file() {
            let u = unsafe { UnixLibrary::open(Some(&ort_path), libc::RTLD_NOW | libc::RTLD_GLOBAL) }
                .map_err(|e| format!("dlopen {}: {e}", ort_path.display()))?;
            Some(Library::from(u))
        } else {
            None
        };
        let c_api_lib = unsafe { Library::new(c_api_path) }
            .map_err(|e| format!("dlopen {}: {e}", c_api_path.display()))?;
        Self::bind_symbols(c_api_lib, ort_lib, c_api_path.to_path_buf())
    }

    fn bind_symbols(lib: Library, ort_lib: Option<Library>, loaded_path: PathBuf) -> Result<Self, String> {
        unsafe {
            let version = lib
                .get::<FnGetVersionStr>(b"SherpaOnnxGetVersionStr\0")
                .ok()
                .map(|sym| sym())
                .filter(|p| !p.is_null())
                .map(|p| CStr::from_ptr(p).to_string_lossy().into_owned())
                .unwrap_or_else(|| "1.x-or-unknown".into());
            if !version.starts_with("2.") {
                return Err(format!("incompatible libsherpa-onnx-c-api.so '{version}' (expected 2.x)"));
            }
            Ok(Self {
                create_recognizer: load_sym(&lib, b"SherpaOnnxCreateOnlineRecognizer\0")?,
                destroy_recognizer: load_sym(&lib, b"SherpaOnnxDestroyOnlineRecognizer\0")?,
                create_stream: load_sym(&lib, b"SherpaOnnxCreateOnlineStream\0")?,
                destroy_stream: load_sym(&lib, b"SherpaOnnxDestroyOnlineStream\0")?,
                accept_waveform: load_sym(&lib, b"SherpaOnnxOnlineStreamAcceptWaveform\0")?,
                is_ready: load_sym(&lib, b"SherpaOnnxIsOnlineStreamReady\0")?,
                decode: load_sym(&lib, b"SherpaOnnxDecodeOnlineStream\0")?,
                get_result_json: load_sym(&lib, b"SherpaOnnxGetOnlineStreamResultAsJson\0")?,
                destroy_result_json: load_sym(&lib, b"SherpaOnnxDestroyOnlineStreamResultJson\0")?,
                reset: load_sym(&lib, b"SherpaOnnxOnlineStreamReset\0")?,
                input_finished: load_sym(&lib, b"SherpaOnnxOnlineStreamInputFinished\0")?,
                is_endpoint: load_sym(&lib, b"SherpaOnnxOnlineStreamIsEndpoint\0")?,
                version,
                loaded_path,
                _c_api_lib: lib,
                _ort_lib: ort_lib,
            })
        }
    }
}

fn candidate_lib_dirs(explicit_dir: Option<&Path>, model_dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = explicit_dir.into_iter().map(Path::to_path_buf).collect();
    for var in ["TB520FU_ASR_LIB_DIR", "SHERPA_ONNX_LIB_DIR"] {
        if let Some(v) = env::var_os(var).filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(v));
        }
    }
    dirs.push(model_dir.join("lib"));
    if let Some(parent) = model_dir.parent() {
        dirs.push(parent.join("lib"));
    }
    dirs.extend([
        PathBuf::from("/usr/share/tb520fu-asr/lib"),
        PathBuf::from("/usr/local/lib/tb520fu-asr"),
        PathBuf::from("/usr/lib/tb520fu-asr"),
    ]);
    if let Some(exe_dir) = env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(exe_dir.join("lib"));
        if let Some(prefix) = exe_dir.parent() {
            dirs.push(prefix.join("lib/tb520fu-asr"));
        }
    }
    dirs
}

#[cfg(test)]
mod g32_fix04_ffi_tests {
    use super::*;
    use crate::engine::{AsrEngine, EngineConfig};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn exec_scratch_dir(tag: &str) -> Option<PathBuf> {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let mut candidates = vec![std::env::temp_dir()];
        if let Ok(t) = std::env::var("CARGO_TARGET_DIR") {
            candidates.insert(0, PathBuf::from(t));
        }
        for base in candidates {
            let d = base.join(format!("asr-ffi-mock-{tag}-{ns}"));
            if std::fs::create_dir_all(&d).is_err() {
                continue;
            }
            let probe_c = d.join("p.c");
            let probe_so = d.join("libp.so");
            let _ = std::fs::write(&probe_c, "int x(void){return 1;}\n");
            let ok = Command::new("cc")
                .args(["-shared", "-fPIC", probe_c.to_str()?, "-o", probe_so.to_str()?])
                .status()
                .is_ok_and(|s| s.success())
                && unsafe { Library::new(&probe_so) }.is_ok();
            let _ = std::fs::remove_file(&probe_c);
            let _ = std::fs::remove_file(&probe_so);
            if ok {
                return Some(d);
            }
            let _ = std::fs::remove_dir_all(&d);
        }
        None
    }
    #[test]
    fn mock_cdylib_verifies_version_gate_missing_sym_and_null_guards() {
        let Some(dir) = exec_scratch_dir("sherpa") else {
            return;
        };
        let model_dir = dir.join("model");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("tokens.txt"), b"a 0\n").unwrap();
        std::fs::write(model_dir.join("model.int8.onnx"), b"onnx").unwrap();
        let v1_dir = dir.join("v1");
        std::fs::create_dir_all(&v1_dir).unwrap();
        let v1_c = v1_dir.join("m.c");
        std::fs::write(&v1_c, "const char* SherpaOnnxGetVersionStr(void){return \"1.9.0\";}\n").unwrap();
        assert!(Command::new("cc")
            .args(["-shared", "-fPIC", v1_c.to_str().unwrap(), "-o", v1_dir.join("libsherpa-onnx-c-api.so").to_str().unwrap()])
            .status().unwrap().success());
        let e1 = SherpaApi::load(Some(&v1_dir), &model_dir).err().unwrap();
        assert!(e1.contains("expected 2.x"), "got: {e1}");
        let miss_dir = dir.join("miss");
        std::fs::create_dir_all(&miss_dir).unwrap();
        let miss_c = miss_dir.join("m.c");
        std::fs::write(&miss_c, "const char* SherpaOnnxGetVersionStr(void){return \"2.0.1\";}\n").unwrap();
        assert!(Command::new("cc")
            .args(["-shared", "-fPIC", miss_c.to_str().unwrap(), "-o", miss_dir.join("libsherpa-onnx-c-api.so").to_str().unwrap()])
            .status().unwrap().success());
        assert!(SherpaApi::load(Some(&miss_dir), &model_dir).is_err());
        let ok_dir = dir.join("ok");
        std::fs::create_dir_all(&ok_dir).unwrap();
        let ok_c = ok_dir.join("m.c");
        std::fs::write(
            &ok_c,
            r#"
#include <stdlib.h>
#include <string.h>
static int g_calls = 0;
const char* SherpaOnnxGetVersionStr(void) { return "2.0.1"; }
void* SherpaOnnxCreateOnlineRecognizer(const void* cfg) { (void)cfg; return (void*)0x1000; }
void SherpaOnnxDestroyOnlineRecognizer(const void* r) { (void)r; }
void* SherpaOnnxCreateOnlineStream(const void* r) { (void)r; g_calls = 0; return (void*)0x2000; }
void SherpaOnnxDestroyOnlineStream(const void* s) { (void)s; }
void SherpaOnnxOnlineStreamAcceptWaveform(const void* s, int rate, const float* p, int n) { (void)s; (void)rate; (void)p; if (n > 0) g_calls++; }
int SherpaOnnxIsOnlineStreamReady(const void* r, const void* s) { (void)r; (void)s; return 0; }
void SherpaOnnxDecodeOnlineStream(const void* r, const void* s) { (void)r; (void)s; }
const char* SherpaOnnxGetOnlineStreamResultAsJson(const void* r, const void* s) {
    (void)r; (void)s;
    if (g_calls == 1) return NULL;
    char* buf = (char*)malloc(64);
    if (g_calls == 2) { memcpy(buf, "{\"text\":\"\xffhello\"}", 18); return buf; }
    strcpy(buf, "{\"text\":\" mock ok \"}");
    return buf;
}
void SherpaOnnxDestroyOnlineStreamResultJson(const char* p) { free((void*)p); }
void SherpaOnnxOnlineStreamReset(const void* r, const void* s) { (void)r; (void)s; }
void SherpaOnnxOnlineStreamInputFinished(const void* s) { (void)s; }
int SherpaOnnxOnlineStreamIsEndpoint(const void* r, const void* s) { (void)r; (void)s; return g_calls == 3 ? 1 : 0; }
"#,
        )
        .unwrap();
        assert!(Command::new("cc")
            .args(["-shared", "-fPIC", ok_c.to_str().unwrap(), "-o", ok_dir.join("libsherpa-onnx-c-api.so").to_str().unwrap()])
            .status().unwrap().success());
        let eng = AsrEngine::new(EngineConfig {
            model_dir: model_dir.clone(),
            lib_dir: Some(ok_dir),
            ..EngineConfig::default()
        })
        .unwrap();
        assert_eq!(eng.runtime_version(), "2.0.1");
        let mut sess = eng.start_session().unwrap();
        assert!(sess.accept_pcm_f32(&[0.1; 320], 16_000, 1).unwrap().is_empty()); // NULL json -> safe empty
        let ev2 = sess.accept_pcm_f32(&[0.1; 320], 16_000, 1).unwrap(); // non-UTF8 -> lossy decoded
        assert_eq!(ev2.len(), 1);
        let ev3 = sess.accept_pcm_f32(&[0.1; 320], 16_000, 1).unwrap(); // endpoint -> final
        assert_eq!(ev3[0].text, "mock ok");
        let fin = sess.finish().unwrap();
        assert_eq!(fin[0].text, "mock ok");
        assert!(sess.accept_pcm_f32(&[0.1; 16], 16_000, 1).is_err()); // post-finish rejected
        let _ = std::fs::remove_dir_all(&dir);
    }
}
