// SPDX-License-Identifier: MIT
//! End-to-end integration test requiring a real `sherpa-onnx` model and runtime library.
//! Automatically skips (without failing) when no model or runtime `.so` is installed.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use tb520fu_asr::{
    read_wav, AsrEngine, AsrError, AsrEventKind, EngineConfig, StreamingResampler,
    DEFAULT_CHUNK_MS, DEFAULT_MODEL_DIR,
};

fn find_sample_wav(model_dir: &Path) -> Option<PathBuf> {
    if let Some(pb) = env::var_os("TB520FU_ASR_TEST_WAV").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(pb);
    }
    for dir in [model_dir.join("test_wavs"), model_dir.to_path_buf()] {
        let zero = dir.join("0.wav");
        if zero.is_file() {
            return Some(zero);
        }
        let mut wavs: Vec<PathBuf> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("wav"))
            .collect();
        wavs.sort();
        if let Some(first) = wavs.into_iter().next() {
            return Some(first);
        }
    }
    None
}

#[test]
fn streaming_transcribe_with_model_when_available() {
    let model_dir = env::var_os("TB520FU_ASR_MODEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MODEL_DIR));
    if !model_dir.is_dir() {
        eprintln!("skipping model integration test: {} not present", model_dir.display());
        return;
    }

    let engine = match AsrEngine::new(EngineConfig { model_dir, ..EngineConfig::default() }) {
        Ok(e) => e,
        Err(AsrError::ModelNotFound(m) | AsrError::LibraryLoad(m)) => {
            eprintln!("skipping model integration test: {m}");
            return;
        }
        Err(other) => panic!("unexpected engine init failure: {other}"),
    };

    let Some(wav_path) = find_sample_wav(&engine.resolved_model().root_dir) else {
        eprintln!("skipping model integration test: no test .wav found");
        return;
    };

    let wav = read_wav(&wav_path).expect("read sample wav");
    let mut session = engine.start_session().expect("start session");
    let mut events = Vec::new();
    for chunk in wav.chunks_ms(DEFAULT_CHUNK_MS) {
        events.extend(session.accept_pcm_f32(chunk, wav.sample_rate, wav.channels).unwrap());
    }
    events.extend(session.finish().unwrap());

    assert!(!events.is_empty(), "expected at least one ASR event");
    for (i, ev) in events.iter().enumerate() {
        assert_eq!(ev.seq, (i as u64) + 1);
        assert!(ev.to_json_line().unwrap().starts_with("{\"type\":"));
    }
    let final_text: String = events
        .iter()
        .filter(|e| e.kind == AsrEventKind::Final)
        .map(|e| e.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!final_text.trim().is_empty(), "empty final text from {}", wav_path.display());

    // Verify 48 kHz stereo resampling path end-to-end when input WAV is mono != 48 kHz.
    if wav.channels == 1 && wav.sample_rate != 48_000 {
        let mut up = StreamingResampler::new(wav.sample_rate, 48_000).unwrap();
        let mut mono_48k = up.process(&wav.samples);
        mono_48k.extend(up.flush());
        let stereo_48k: Vec<f32> = mono_48k.into_iter().flat_map(|s| [s, s]).collect();

        let mut s2 = engine.start_session().unwrap();
        let mut ev2 = Vec::new();
        for chunk in stereo_48k.chunks(4800 * 2) {
            ev2.extend(s2.accept_pcm_f32(chunk, 48_000, 2).unwrap());
        }
        ev2.extend(s2.finish().unwrap());
        let txt2: String = ev2.iter().filter(|e| e.kind == AsrEventKind::Final).map(|e| e.text.as_str()).collect();
        assert!(!txt2.trim().is_empty(), "48 kHz stereo pipeline yielded empty text");
    }
}
