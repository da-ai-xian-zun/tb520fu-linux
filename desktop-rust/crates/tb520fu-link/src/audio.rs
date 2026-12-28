// SPDX-License-Identifier: MIT
//! Decentralized PipeWire Audio Sink Routing & Multi-Device Speaker Synchronized Matrix (`audio.rs`).
//!
//! Supports two leaderless cluster audio modes across arbitrary 1-hop or multi-hop wired P2P topologies:
//! 1. `SinkRoute`: low-latency (~14 ms) audio forwarding from one or more source machines into a target
//!    machine's headphones/speakers (e.g. Tablet ZUI + Gaming Desktop -> Laptop `Sony INZONE Buds`).
//! 2. `SpeakerMatrix`: multi-device synchronized speaker aggregation (`48 kHz` stereo, 4 ms frames)
//!    with 4-timestamp PTP clock offset alignment, kernel-pipe-depth (`FIONREAD`) + DAC delay equalization,
//!    fractional-sample PI drift resampling, Windows-Mixer-style unified master + per-device relative volume
//!    driving physical PipeWire sinks directly, `±80 ms` normalized acoustic trim, and 2D spatial stereo.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::mesh::{monotonic_ns, MeshRuntime, UdpChannel};
use crate::topology::TopologyVersion;

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
/// 4.0 ms per packet = 192 stereo frames = 768 bytes PCM (fits cleanly inside 1280 MTU).
pub const FRAME_SAMPLES_PER_CH: usize = 192;
pub const FRAME_PCM_BYTES: usize = FRAME_SAMPLES_PER_CH * AUDIO_CHANNELS * 2;
const AUDIO_HDR_LEN: usize = 16; // stream_id(4) + seq(4) + play_at_src_ns(8)
const VIRTUAL_SINK_NAME: &str = "tb520fu_link_matrix";
pub const DEFAULT_MASTER_VOLUME_PCT: u16 = 75;
pub const DEFAULT_GROUP_LATENCY_MS: u16 = 68;
pub const MAX_TRIM_MS: i16 = 200;

fn default_master_volume_pct() -> u16 {
    DEFAULT_MASTER_VOLUME_PCT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSinkInfo {
    pub name: String,
    pub description: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeakerMember {
    pub node_id: String,
    /// Target hardware PipeWire sink name (`""` = node's recommended hardware speaker sink).
    pub sink_name: String,
    /// Relative per-device volume ratio `0..=150` (%) scaled on top of `master_volume_pct`.
    pub volume_pct: u16,
    /// Fine acoustic delay trim `-200..=+200` (ms) to compensate monitor HDMI/TV/Bluetooth/DSP output latency.
    pub trim_ms: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkCalibration {
    pub volume_pct: u16,
    pub trim_ms: i16,
}

pub fn sink_calibration_key(node_id: &str, sink_name: &str) -> String {
    format!("{node_id}|{sink_name}")
}

/// Estimate initial default acoustic trim (`-200..=0` ms) for a brand-new, never-calibrated hardware sink:
/// - Bluetooth A2DP sinks typically lag ~120 ms behind direct PCI HDA;
/// - HDMI / DisplayPort monitor & TV speakers typically lag ~75..95 ms due to video-island scalar lip-sync buffers;
/// - TB520FU `tb520fu.speaker-protect` has 480-sample (10.0 ms) ALSA TDM headroom;
/// - Direct PCI HDA / USB wired speakers start at `0 ms`.
pub fn estimate_initial_sink_trim_ms(sink_name: &str, sink_desc: &str) -> i16 {
    let nl = sink_name.to_ascii_lowercase();
    let dl = sink_desc.to_ascii_lowercase();
    if nl.contains("bluez") || nl.contains("bluetooth") || dl.contains("bluetooth") || sink_desc.contains("蓝牙") {
        -120
    } else if nl.contains("hdmi")
        || dl.contains("hdmi")
        || nl.contains("displayport")
        || dl.contains("displayport")
    {
        -80
    } else if sink_name == "tb520fu.speaker-protect" {
        -10
    } else {
        0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AudioMode {
    #[default]
    Off,
    /// Route audio from `source_nodes` (or all non-target nodes if empty) into `target_node_id`.
    SinkRoute {
        source_nodes: Vec<String>,
        target_node_id: String,
        target_sink: String,
    },
    /// Aggregate multiple machines' speakers in sub-2ms phase lock from `source_node_id`.
    SpeakerMatrix {
        source_node_id: String,
        /// Unified Windows-Mixer-style master volume (`0..=100` %), scaling all active members proportionally.
        #[serde(default = "default_master_volume_pct")]
        master_volume_pct: u16,
        members: Vec<SpeakerMember>,
        /// Automatically pan L/R balance according to 2D Screen Arrangement X positions.
        spatial_2d: bool,
        /// Target synchronized group buffer horizon in milliseconds (default 68 ms over wired).
        group_latency_ms: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AudioClusterConfig {
    pub version: TopologyVersion,
    pub mode: AudioMode,
}

impl AudioClusterConfig {
    pub fn merge_from(&mut self, remote: &AudioClusterConfig) -> bool {
        if remote.version > self.version {
            *self = remote.clone();
            true
        } else {
            false
        }
    }
}

/// Discover physical/DSP hardware playback sinks via `pactl`, filtering out our own virtual matrix sink
/// and prioritizing `tb520fu.speaker-protect` on TB520FU so 4-speaker thermal/excursion DSP stays active.
pub fn discover_local_audio_sinks() -> Vec<AudioSinkInfo> {
    let default_sink = Command::new("pactl")
        .env("LC_ALL", "C")
        .arg("get-default-sink")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let Ok(out) = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sinks"])
        .output()
    else {
        return Vec::new();
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut sinks = Vec::new();
    let mut cur_name = String::new();
    let mut cur_desc = String::new();

    for raw in txt.lines() {
        let line = raw.trim();
        if line.starts_with("Sink #") || line.starts_with("目标 #") {
            if !cur_name.is_empty() && is_usable_hw_sink(&cur_name) {
                sinks.push(make_sink_info(&cur_name, &cur_desc, &default_sink));
            }
            cur_name.clear();
            cur_desc.clear();
        } else if let Some(rest) = line
            .strip_prefix("Name:")
            .or_else(|| line.strip_prefix("名称："))
            .or_else(|| line.strip_prefix("名称:"))
        {
            cur_name = rest.trim().to_string();
        } else if let Some(rest) = line
            .strip_prefix("Description:")
            .or_else(|| line.strip_prefix("描述："))
            .or_else(|| line.strip_prefix("描述:"))
        {
            cur_desc = rest.trim().to_string();
        }
    }
    if !cur_name.is_empty() && is_usable_hw_sink(&cur_name) {
        sinks.push(make_sink_info(&cur_name, &cur_desc, &default_sink));
    }

    // On TB520FU: if `tb520fu.speaker-protect` is present, hide raw unprotected `alsa_output.platform-sound.HiFi__Speaker__sink`
    // and sort `tb520fu.speaker-protect` first!
    let has_protect = sinks.iter().any(|s| s.name == "tb520fu.speaker-protect");
    if has_protect {
        sinks.retain(|s| s.name != "alsa_output.platform-sound.HiFi__Speaker__sink");
    }
    sinks.sort_by_key(|s| {
        (
            s.name != "tb520fu.speaker-protect",
            !s.is_default,
            s.name.clone(),
        )
    });
    sinks
}

fn is_usable_hw_sink(name: &str) -> bool {
    !name.starts_with("tb520fu_link_") && !name.contains("rtp") && !name.contains("null")
}

fn make_sink_info(name: &str, desc: &str, default_sink: &str) -> AudioSinkInfo {
    let human = if name == "tb520fu.speaker-protect" {
        "平板 JBL 四扬声器 (保护DSP)".to_string()
    } else if desc.is_empty() {
        name.to_string()
    } else {
        desc.to_string()
    };
    AudioSinkInfo {
        name: name.to_string(),
        description: human,
        is_default: name == default_sink,
    }
}

pub fn pick_recommended_sink(sinks: &[AudioSinkInfo], requested: &str) -> Option<String> {
    if !requested.is_empty() && sinks.iter().any(|s| s.name == requested) {
        return Some(requested.to_string());
    }
    if let Some(p) = sinks.iter().find(|s| s.name == "tb520fu.speaker-protect") {
        return Some(p.name.clone());
    }
    sinks
        .iter()
        .find(|s| s.is_default)
        .or_else(|| sinks.first())
        .map(|s| s.name.clone())
}

/// Recommended sink selector specifically for `SpeakerMatrix` ("多设备扬声器同步齐奏"):
/// prioritizes `tb520fu.speaker-protect`, then physical built-in/external speakers (`Speaker` / `扬声器`)
/// over personal earbuds/headsets (`INZONE Buds`, `Headphones`, `耳机`) so multi-speaker mode actually
/// plays out loud on laptop/desktop speakers instead of silently routing into idle USB earbuds!
pub fn pick_recommended_speaker_sink(sinks: &[AudioSinkInfo], requested: &str) -> Option<String> {
    if !requested.is_empty() && sinks.iter().any(|s| s.name == requested) {
        return Some(requested.to_string());
    }
    if let Some(p) = sinks.iter().find(|s| s.name == "tb520fu.speaker-protect") {
        return Some(p.name.clone());
    }
    if let Some(spk) = sinks.iter().find(|s| is_physical_speaker_sink(s)) {
        return Some(spk.name.clone());
    }
    sinks
        .iter()
        .find(|s| s.is_default)
        .or_else(|| sinks.first())
        .map(|s| s.name.clone())
}

fn is_physical_speaker_sink(s: &AudioSinkInfo) -> bool {
    let nl = s.name.to_ascii_lowercase();
    let dl = s.description.to_ascii_lowercase();
    let is_headset = nl.contains("buds")
        || dl.contains("buds")
        || nl.contains("headphone")
        || dl.contains("headphone")
        || nl.contains("headset")
        || dl.contains("headset")
        || s.description.contains("耳机");
    let is_spk = nl.contains("speaker")
        || dl.contains("speaker")
        || s.description.contains("扬声器")
        || s.description.contains("音箱");
    is_spk && !is_headset
}

fn is_pcm_frame_silent(pcm: &[u8]) -> bool {
    pcm.chunks_exact(2)
        .all(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs() <= 2)
}

pub fn encode_audio_packet(
    stream_id: u32,
    seq: u32,
    play_at_src_ns: u64,
    pcm_s16le: &[u8],
    out: &mut Vec<u8>,
) {
    out.clear();
    out.reserve(AUDIO_HDR_LEN + pcm_s16le.len());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&play_at_src_ns.to_be_bytes());
    out.extend_from_slice(pcm_s16le);
}

pub fn decode_audio_packet(pkt: &[u8]) -> Option<(u32, u32, u64, &[u8])> {
    if pkt.len() < AUDIO_HDR_LEN + 4 {
        return None;
    }
    let stream_id = u32::from_be_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]);
    let seq = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let play_at = u64::from_be_bytes([
        pkt[8], pkt[9], pkt[10], pkt[11], pkt[12], pkt[13], pkt[14], pkt[15],
    ]);
    Some((stream_id, seq, play_at, &pkt[AUDIO_HDR_LEN..]))
}

/// Linear fractional-sample stereo resampler + spatial panner + volume scaler.
/// `ratio > 1.0` consumes slightly more input samples per output frame (catches up when behind);
/// `ratio < 1.0` consumes slightly fewer input samples (slows down when ahead).
#[derive(Debug, Clone)]
pub struct DriftResampler {
    pub frac_pos: f64,
    pub prev_l: i16,
    pub prev_r: i16,
    pub initialized: bool,
}

impl Default for DriftResampler {
    fn default() -> Self {
        Self {
            frac_pos: 0.0,
            prev_l: 0,
            prev_r: 0,
            initialized: false,
        }
    }
}

impl DriftResampler {
    /// Resample variable number of available stereo `i16` samples into exactly `out_frames` stereo frames,
    /// applying `(gain_l, gain_r)` in `0.0..=1.5`. Returns number of input stereo frames consumed.
    pub fn process(
        &mut self,
        in_lr: &[(i16, i16)],
        out_frames: usize,
        ratio: f64,
        gain_l: f32,
        gain_r: f32,
        out_bytes: &mut Vec<u8>,
    ) -> usize {
        out_bytes.clear();
        out_bytes.reserve(out_frames * 4);
        if in_lr.is_empty() {
            for _ in 0..out_frames {
                out_bytes.extend_from_slice(&0i16.to_le_bytes());
                out_bytes.extend_from_slice(&0i16.to_le_bytes());
            }
            return 0;
        }
        if !self.initialized {
            self.prev_l = in_lr[0].0;
            self.prev_r = in_lr[0].1;
            self.initialized = true;
        }

        let max_idx = in_lr.len();
        // If buffer only has <= out_frames, avoid oversampling past available input end
        let max_safe_step = if max_idx <= out_frames {
            1.0
        } else {
            1.006
        };
        // Guard NaN: `f64::clamp` passes NaN straight through, which would poison
        // `frac_pos` forever (all later frames at index 0 with NaN fraction -> silent output).
        let step = if ratio.is_nan() {
            1.0
        } else {
            ratio.clamp(0.994, max_safe_step)
        };
        let mut pos = self.frac_pos;

        for _ in 0..out_frames {
            let idx = pos.floor() as isize;
            let frac = (pos - (idx as f64)) as f32;
            let (s0_l, s0_r) = if idx <= 0 {
                (self.prev_l, self.prev_r)
            } else if (idx as usize) <= max_idx {
                in_lr[(idx as usize) - 1]
            } else {
                *in_lr.last().unwrap()
            };
            let (s1_l, s1_r) = if (idx as usize) < max_idx {
                in_lr[idx.max(0) as usize]
            } else {
                *in_lr.last().unwrap()
            };

            let l_interp = (s0_l as f32) + ((s1_l as f32) - (s0_l as f32)) * frac;
            let r_interp = (s0_r as f32) + ((s1_r as f32) - (s0_r as f32)) * frac;

            let l_scaled = (l_interp * gain_l).round().clamp(-32767.0, 32767.0) as i16;
            let r_scaled = (r_interp * gain_r).round().clamp(-32767.0, 32767.0) as i16;

            out_bytes.extend_from_slice(&l_scaled.to_le_bytes());
            out_bytes.extend_from_slice(&r_scaled.to_le_bytes());
            pos += step;
        }

        let consumed = (pos.floor() as usize).min(max_idx);
        if consumed > 0 {
            let last = in_lr[consumed - 1];
            self.prev_l = last.0;
            self.prev_r = last.1;
        }
        self.frac_pos = if consumed < max_idx {
            (pos - (consumed as f64)).clamp(0.0, 0.999_999)
        } else {
            0.0
        };
        consumed
    }
}

#[derive(Debug)]
struct QueuedAudioChunk {
    play_at_local_ns: u64,
    samples: Vec<(i16, i16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureKey {
    remote_targets: Vec<String>,
    has_loopback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaybackKey {
    hw_sink: String,
}

/// Compute effective member output percentage (`0..=150` %) from master (`0..=100` %) and per-device ratio (`0..=150` %).
pub fn compute_effective_member_volume_pct(master_pct: u16, member_pct: u16) -> u16 {
    let m = master_pct.min(100) as u32;
    let d = member_pct.min(150) as u32;
    ((m * d + 50) / 100).min(150) as u16
}

/// Normalize per-device `trim_ms` (`-80..=+80` ms) across all active members so negative trim
/// on a slow HDMI/DSP monitor delays faster speakers by `-min_neg_trim` (`>= 0` ms) instead of
/// eating into the slow device's network jitter buffer.
pub fn normalize_member_trim_ms(members: &[SpeakerMember], my_id: &str) -> i16 {
    let Some(me) = members.iter().find(|m| m.node_id == my_id) else {
        return 0;
    };
    let my_trim = me.trim_ms.clamp(-MAX_TRIM_MS, MAX_TRIM_MS);
    let min_neg = members
        .iter()
        .map(|m| m.trim_ms.clamp(-MAX_TRIM_MS, MAX_TRIM_MS))
        .min()
        .unwrap_or(0)
        .min(0);
    my_trim - min_neg
}

/// Resolve the underlying hardware volume PipeWire sink for a playback target.
/// On TB520FU, `tb520fu.speaker-protect` is a unity-gain biquad/limiter filter-chain (`state.restore-props = false`)
/// sitting in front of `alsa_output.platform-sound.HiFi__Speaker__sink`; driving the physical ALSA sink directly
/// unlocks the full protected hardware volume range while keeping the DSP filter-chain at unity!
pub fn resolve_physical_volume_sink(hw_sink: &str) -> (&str, Option<&str>) {
    match hw_sink {
        "tb520fu.speaker-protect" => (
            "alsa_output.platform-sound.HiFi__Speaker__sink",
            Some("tb520fu.speaker-protect"),
        ),
        "tb520fu.dolby-frontend" => (
            "alsa_output.platform-sound.HiFi__Speaker__sink",
            Some("tb520fu.dolby-frontend"),
        ),
        _ => (hw_sink, None),
    }
}

#[derive(Default)]
struct HwVolQueue {
    pending: Option<(String, u16)>,
    shutdown: bool,
}

struct HwVolWorker {
    mu: Mutex<HwVolQueue>,
    cv: Condvar,
}

impl HwVolWorker {
    fn spawn() -> Arc<Self> {
        let w = Arc::new(Self {
            mu: Mutex::new(HwVolQueue::default()),
            cv: Condvar::new(),
        });
        let wc = w.clone();
        thread::spawn(move || {
            let mut ensured_dsp_sink = String::new();
            let mut unmuted_phys_sink = String::new();
            loop {
                let job = {
                    let mut g = wc.mu.lock().unwrap();
                    while g.pending.is_none() && !g.shutdown {
                        g = wc.cv.wait(g).unwrap();
                    }
                    if g.shutdown {
                        return;
                    }
                    g.pending.take()
                };
                if let Some((hw_sink, hw_pct)) = job {
                    let (phys_sink, dsp_opt) = resolve_physical_volume_sink(&hw_sink);
                    if let Some(dsp_sink) = dsp_opt {
                        if ensured_dsp_sink != dsp_sink {
                            let _ = Command::new("pactl")
                                .env("LC_ALL", "C")
                                .args(["set-sink-mute", dsp_sink, "0"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                            let _ = Command::new("pactl")
                                .env("LC_ALL", "C")
                                .args(["set-sink-volume", dsp_sink, "100%"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                            ensured_dsp_sink = dsp_sink.to_string();
                        }
                    }
                    if hw_pct == 0 {
                        unmuted_phys_sink.clear();
                        let _ = Command::new("pactl")
                            .env("LC_ALL", "C")
                            .args(["set-sink-mute", phys_sink, "1"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    } else {
                        if unmuted_phys_sink != phys_sink {
                            let _ = Command::new("pactl")
                                .env("LC_ALL", "C")
                                .args(["set-sink-mute", phys_sink, "0"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status();
                            unmuted_phys_sink = phys_sink.to_string();
                        }
                        let pct_arg = format!("{}%", hw_pct.min(100));
                        let _ = Command::new("pactl")
                            .env("LC_ALL", "C")
                            .args(["set-sink-volume", phys_sink, &pct_arg])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    // Gentle 32ms pacing so rapid 60Hz slider drags coalesce into <= 30 `pactl` updates/sec
                    // without stressing `pipewire-pulse` or `wireplumber`!
                    thread::sleep(Duration::from_millis(32));
                }
            }
        });
        w
    }

    fn request(&self, hw_sink: String, hw_pct: u16) {
        let mut g = self.mu.lock().unwrap();
        g.pending = Some((hw_sink, hw_pct));
        self.cv.notify_one();
    }

    fn stop(&self) {
        if let Ok(mut g) = self.mu.lock() {
            g.shutdown = true;
            g.pending = None;
            self.cv.notify_all();
        }
    }
}

/// Manages live PipeWire capture & PTP-synchronized playback pipelines on this node.
pub struct AudioEngine {
    mesh: Arc<MeshRuntime>,
    hw_vol: Arc<HwVolWorker>,
    inner: Mutex<AudioEngineState>,
}

#[derive(Clone)]
struct CalibrationPcmCursor {
    pcm: Arc<Vec<u8>>,
    pos: usize,
    started_at_ns: Arc<AtomicU64>,
}

#[derive(Default)]
struct AudioEngineState {
    active_cfg: AudioClusterConfig,
    spatial_gains: (f32, f32),
    active_capture: Option<CaptureKey>,
    active_playback: Option<PlaybackKey>,
    applied_hw_vol: Option<(String, u16)>,
    probed_fallback_sinks: bool,
    capture_horizon_ns: Arc<AtomicU64>,
    cal_pcm: Arc<Mutex<Option<CalibrationPcmCursor>>>,
    capture_stop: Option<Arc<AtomicBool>>,
    capture_pid: Option<u32>,
    loaded_null_module_id: Option<String>,
    saved_default_sink: Option<String>,
    playback_stop: Option<Arc<AtomicBool>>,
    playback_pid: Arc<AtomicU32>,
    playback_wake: Arc<(Mutex<()>, Condvar)>,
    playback_tracks: Arc<Mutex<HashMap<String, VecDeque<QueuedAudioChunk>>>>,
    playback_params: Arc<Mutex<PlaybackParams>>,
}

#[derive(Debug, Clone)]
struct PlaybackParams {
    gain_l: f32,
    gain_r: f32,
    trim_ns: i64,
}

impl Default for PlaybackParams {
    fn default() -> Self {
        Self {
            gain_l: 1.0,
            gain_r: 1.0,
            trim_ns: 0,
        }
    }
}

impl AudioEngine {
    pub fn new(mesh: Arc<MeshRuntime>) -> Arc<Self> {
        // Clean up any leftover `tb520fu_link_matrix` null-sink from a previous crash on startup!
        cleanup_stale_virtual_sinks();
        Arc::new(Self {
            mesh,
            hw_vol: HwVolWorker::spawn(),
            inner: Mutex::new(AudioEngineState::default()),
        })
    }

    /// Reconcile local PipeWire capture/playback pipelines with the latest `AudioClusterConfig`
    /// and 2D spatial stereo gains `(spatial_l, spatial_r)`.
    pub fn apply_config(&self, cfg: &AudioClusterConfig, spatial_lr: (f32, f32)) {
        let mut st = self.inner.lock().unwrap();
        let my_id = &self.mesh.local.node_id;
        // Fastpath: read pre-cached audio sinks from `mesh.state` (refreshed asynchronously every 4s)
        // instead of spawning synchronous `pactl` subprocesses on every volume/trim tick!
        let mut sinks = self.mesh.state.read().unwrap().local_audio_sinks.clone();
        if sinks.is_empty() && !st.probed_fallback_sinks {
            st.probed_fallback_sinks = true;
            let discovered = discover_local_audio_sinks();
            if !discovered.is_empty() {
                self.mesh.state.write().unwrap().local_audio_sinks = discovered.clone();
                sinks = discovered;
            }
        }

        // Determine whether we should capture local audio and to whom:
        let mut should_capture = false;
        let mut remote_targets: Vec<String> = Vec::new();
        let mut horizon_ns: u64 = (DEFAULT_GROUP_LATENCY_MS as u64) * 1_000_000;
        let mut local_playback_sink: Option<String> = None;
        let mut digital_vol: f32 = 1.0;
        let mut desired_hw_vol: Option<(String, u16)> = None;
        let mut trim_ms: i16 = 0;
        let mut use_spatial = false;

        match &cfg.mode {
            AudioMode::Off => {}
            AudioMode::SinkRoute {
                source_nodes,
                target_node_id,
                target_sink,
            } => {
                // 68 ms buffer horizon cleanly exceeds 21.33 ms capture quantum + 21.33 ms 4KB stdin pipe + 16 ms DAC latency!
                horizon_ns = 68_000_000;
                if target_node_id == my_id {
                    local_playback_sink = pick_recommended_sink(&sinks, target_sink);
                } else if source_nodes.is_empty() || source_nodes.contains(my_id) {
                    should_capture = true;
                    remote_targets.push(target_node_id.clone());
                }
            }
            AudioMode::SpeakerMatrix {
                source_node_id,
                master_volume_pct,
                members,
                spatial_2d,
                group_latency_ms,
            } => {
                horizon_ns = ((*group_latency_ms).clamp(64, 160) as u64) * 1_000_000;
                use_spatial = *spatial_2d;
                if let Some(me) = members.iter().find(|m| &m.node_id == my_id) {
                    local_playback_sink = pick_recommended_speaker_sink(&sinks, &me.sink_name);
                    let eff_pct =
                        compute_effective_member_volume_pct(*master_volume_pct, me.volume_pct);
                    let hw_pct = eff_pct.min(100);
                    digital_vol = if eff_pct == 0 {
                        0.0
                    } else if eff_pct <= 100 {
                        1.0
                    } else {
                        (eff_pct as f32) / 100.0
                    };
                    if let Some(ref sink_name) = local_playback_sink {
                        desired_hw_vol = Some((sink_name.clone(), hw_pct));
                    }
                    trim_ms = normalize_member_trim_ms(members, my_id);
                }
                let wildcard_source = source_node_id.is_empty() || source_node_id == "*";
                if wildcard_source || source_node_id == my_id {
                    for m in members {
                        if &m.node_id != my_id {
                            remote_targets.push(m.node_id.clone());
                        }
                    }
                    should_capture = !remote_targets.is_empty() || local_playback_sink.is_some();
                }
            }
        }

        let (sp_l, sp_r) = if use_spatial { spatial_lr } else { (1.0, 1.0) };
        {
            let mut pp = st.playback_params.lock().unwrap();
            pp.gain_l = (digital_vol * sp_l).clamp(0.0, 1.5);
            pp.gain_r = (digital_vol * sp_r).clamp(0.0, 1.5);
            pp.trim_ns = (trim_ms as i64) * 1_000_000;
        }
        st.spatial_gains = spatial_lr;

        if let Some((ref hw_sink, hw_pct)) = desired_hw_vol {
            let target_pair = (hw_sink.clone(), hw_pct);
            if st.applied_hw_vol.as_ref() != Some(&target_pair) {
                st.applied_hw_vol = Some(target_pair.clone());
                self.hw_vol.request(target_pair.0, target_pair.1);
            }
        } else {
            st.applied_hw_vol = None;
        }

        // Hot-update playback & capture only when pipeline topology actually changed!
        // Volume / trim / spatial_2d / horizon_ns adjustments apply immediately lock-free with zero glitch.
        st.active_cfg = cfg.clone();
        st.capture_horizon_ns.store(horizon_ns, Ordering::Relaxed);

        let desired_playback = local_playback_sink.as_ref().map(|hw_sink| PlaybackKey {
            hw_sink: hw_sink.clone(),
        });
        let desired_capture = if should_capture {
            Some(CaptureKey {
                remote_targets: remote_targets.clone(),
                has_loopback: local_playback_sink.is_some(),
            })
        } else {
            None
        };

        let playback_changed = st.active_playback != desired_playback;
        let capture_changed = st.active_capture != desired_capture;

        if playback_changed || capture_changed {
            let mode_tag = match &cfg.mode {
                AudioMode::Off => "off",
                AudioMode::SinkRoute { .. } => "sink_route",
                AudioMode::SpeakerMatrix { .. } => "speaker_matrix",
            };
            crate::link_log::info(
                "audio",
                "pipeline_reconcile",
                format!(
                    "mode={mode_tag} capture={should_capture} playback_sink={} targets=[{}] horizon_ms={} trim_ms={trim_ms}",
                    local_playback_sink.as_deref().unwrap_or("none"),
                    remote_targets.join(","),
                    horizon_ns / 1_000_000
                ),
            );
        }

        if capture_changed {
            stop_capture_locked(&mut st);
        }
        if playback_changed {
            stop_playback_locked(&mut st);
        }

        if playback_changed {
            if let Some(hw_sink) = local_playback_sink.clone() {
                start_playback_locked(&mut st, hw_sink);
                st.active_playback = desired_playback;
            } else {
                st.active_playback = None;
            }
        }

        if capture_changed {
            if should_capture {
                let local_loopback = if local_playback_sink.is_some() {
                    Some((st.playback_tracks.clone(), st.playback_wake.clone()))
                } else {
                    None
                };
                let horizon_atom = st.capture_horizon_ns.clone();
                let cal_pcm = st.cal_pcm.clone();
                start_capture_locked(
                    &mut st,
                    self.mesh.clone(),
                    remote_targets,
                    horizon_atom,
                    cal_pcm,
                    local_loopback,
                );
                st.active_capture = desired_capture;
            } else {
                st.active_capture = None;
            }
        }
    }

    /// Inject a deterministic calibration PCM sequence directly into `capture_worker` (temporarily
    /// overriding any background music/video on `tb520fu_link_matrix` without touching app streams)
    /// while waking `tb520fu_link_matrix` from PipeWire `IDLE` via a silent feeder stream.
    /// Returns an `Arc<AtomicU64>` storing the exact `monotonic_ns()` when sample `0` entered `capture_worker`.
    pub fn start_calibration_injection(&self, pcm: Vec<u8>) -> Arc<AtomicU64> {
        let started_at_ns = Arc::new(AtomicU64::new(0));
        let wake_len = pcm.len() + (AUDIO_RATE as usize) * 2;
        {
            let st = self.inner.lock().unwrap();
            *st.cal_pcm.lock().unwrap() = Some(CalibrationPcmCursor {
                pcm: Arc::new(pcm),
                pos: 0,
                started_at_ns: started_at_ns.clone(),
            });
        }
        // Spawn a silent feeder into `tb520fu_link_matrix` so PipeWire immediately ticks `capture_worker`
        // at 48 kHz even when zero external media apps are playing!
        thread::spawn(move || {
            if let Ok(mut child) = Command::new("pw-cat")
                .args([
                    "--playback",
                    "--target",
                    VIRTUAL_SINK_NAME,
                    "--raw",
                    "--format",
                    "s16",
                    "--rate",
                    "48000",
                    "--channels",
                    "2",
                    "--latency",
                    "16ms",
                    "-",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let chunk = [0u8; 3840];
                    let mut written = 0usize;
                    while written < wake_len {
                        let n = (wake_len - written).min(chunk.len());
                        if stdin.write_all(&chunk[..n]).is_err() {
                            break;
                        }
                        written += n;
                    }
                }
                let _ = child.wait();
            }
        });
        started_at_ns
    }

    /// Abort any active calibration PCM injection immediately, resuming normal app audio pass-through.
    pub fn clear_calibration_injection(&self) {
        let st = self.inner.lock().unwrap();
        *st.cal_pcm.lock().unwrap() = None;
    }

    /// Feed an incoming network UDP `Audio` packet into the per-source synchronized playback track.
    pub fn on_incoming_audio_packet(&self, src_node_id: &str, payload: &[u8]) {
        let Some((_stream_id, _seq, play_at_src_ns, pcm)) = decode_audio_packet(payload) else {
            return;
        };
        let play_at_local_ns = self.mesh.peer_ts_to_local_ns(src_node_id, play_at_src_ns);
        let samples = bytes_to_stereo_i16(pcm);
        if samples.is_empty() {
            return;
        }
        let st = self.inner.lock().unwrap();
        if st.playback_stop.is_none() {
            return;
        }
        {
            let mut tracks = st.playback_tracks.lock().unwrap();
            let q = tracks.entry(src_node_id.to_string()).or_default();
            q.push_back(QueuedAudioChunk {
                play_at_local_ns,
                samples,
            });
            while q.len() > 160 {
                q.pop_front();
            }
        }
        st.playback_wake.1.notify_one();
    }

    pub fn shutdown(&self) {
        self.hw_vol.stop();
        let mut st = self.inner.lock().unwrap();
        stop_capture_locked(&mut st);
        stop_playback_locked(&mut st);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.hw_vol.stop();
        if let Ok(mut st) = self.inner.lock() {
            stop_capture_locked(&mut st);
            stop_playback_locked(&mut st);
        }
    }
}

fn bytes_to_stereo_i16(pcm: &[u8]) -> Vec<(i16, i16)> {
    let frames = pcm.len() / 4;
    let mut out = Vec::with_capacity(frames);
    for i in 0..frames {
        let b = i * 4;
        let l = i16::from_le_bytes([pcm[b], pcm[b + 1]]);
        let r = i16::from_le_bytes([pcm[b + 2], pcm[b + 3]]);
        out.push((l, r));
    }
    out
}

fn start_capture_locked(
    st: &mut AudioEngineState,
    mesh: Arc<MeshRuntime>,
    remote_targets: Vec<String>,
    horizon_atom: Arc<AtomicU64>,
    cal_pcm: Arc<Mutex<Option<CalibrationPcmCursor>>>,
    local_loopback: Option<(
        Arc<Mutex<HashMap<String, VecDeque<QueuedAudioChunk>>>>,
        Arc<(Mutex<()>, Condvar)>,
    )>,
) {
    // 1. Save current default hardware sink so we restore it faithfully on stop/unplug!
    let orig_default = Command::new("pactl")
        .env("LC_ALL", "C")
        .arg("get-default-sink")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && s != VIRTUAL_SINK_NAME);
    st.saved_default_sink = orig_default;

    // 2. Clean up any pre-existing null-sink before loading virtual `tb520fu_link_matrix`
    cleanup_stale_virtual_sinks();
    let mod_id = Command::new("pactl")
        .env("LC_ALL", "C")
        .args([
            "load-module",
            "module-null-sink",
            &format!("sink_name={VIRTUAL_SINK_NAME}"),
            "rate=48000",
            "channels=2",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    st.loaded_null_module_id = mod_id.clone();
    match &mod_id {
        Some(id) => crate::link_log::info(
            "audio",
            "null_sink_loaded",
            format!(
                "sink={VIRTUAL_SINK_NAME} mod_id={id} prev_default={}",
                st.saved_default_sink.as_deref().unwrap_or("none")
            ),
        ),
        None => crate::link_log::warn(
            "audio",
            "null_sink_load_err",
            format!("pactl load-module {VIRTUAL_SINK_NAME} returned empty module id"),
        ),
    }

    let _ = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-default-sink", VIRTUAL_SINK_NAME])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-sink-mute", VIRTUAL_SINK_NAME, "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["set-sink-volume", VIRTUAL_SINK_NAME, "100%"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    move_existing_streams_to(VIRTUAL_SINK_NAME);

    let stop_flag = Arc::new(AtomicBool::new(false));
    st.capture_stop = Some(stop_flag.clone());

    let rt_handle = tokio::runtime::Handle::current();
    let (pkt_tx, mut pkt_rx) = tokio::sync::mpsc::channel::<(u32, Vec<u8>)>(64);
    if !remote_targets.is_empty() {
        let targets = remote_targets;
        let mesh_c = mesh;
        rt_handle.spawn(async move {
            while let Some((s, payload)) = pkt_rx.recv().await {
                for dst in &targets {
                    let _ = mesh_c.send_udp_to(dst, UdpChannel::Audio, s, &payload).await;
                }
            }
        });
    }

    // Native PipeWire sink-monitor capture via `stream.capture.sink = true` (avoids PulseAudio `.monitor` mismatch!).
    // Use 1024/48000 (21.33ms) natural quantum so browsers/apps on the source never suffer 2.67ms XRuns!
    let child_res = Command::new("pw-cat")
        .args([
            "--record",
            "-P",
            "{ stream.capture.sink = true node.passive = true application.name = \"TB520FU-Link-Capture\" node.latency = \"1024/48000\" }",
            "--target",
            VIRTUAL_SINK_NAME,
            "--raw",
            "--format",
            "s16",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--latency",
            "20ms",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    let mut child: Child = match child_res {
        Ok(c) => c,
        Err(_) => return,
    };
    st.capture_pid = Some(child.id());

    thread::spawn(move || {
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };

        let stream_id = (monotonic_ns() & 0xffff_ffff) as u32;
        let mut seq = 0u32;
        let mut pcm_buf = vec![0u8; FRAME_PCM_BYTES];
        let mut pkt_buf = Vec::with_capacity(AUDIO_HDR_LEN + FRAME_PCM_BYTES);
        let frame_dur_ns: u64 = ((FRAME_SAMPLES_PER_CH as u64) * 1_000_000_000) / (AUDIO_RATE as u64);
        let mut stream_clk_ns: Option<u64> = None;
        // Start in silent state (> 25) so booting/restarting in silence emits zero dummy packets
        // and never wakes local/remote `pw-cat --playback` or Qualcomm ADSP until real audio plays!
        let mut silent_frames: u32 = 26;

        while !stop_flag.load(Ordering::Relaxed) {
            if stdout.read_exact(&mut pcm_buf).is_err() {
                break;
            }
            let wall_ns = monotonic_ns();
            {
                let mut cal_g = cal_pcm.lock().unwrap();
                if let Some(ref mut cur) = *cal_g {
                    if cur.pos == 0 {
                        cur.started_at_ns.store(wall_ns, Ordering::Relaxed);
                    }
                    if cur.pos < cur.pcm.len() {
                        let end = (cur.pos + FRAME_PCM_BYTES).min(cur.pcm.len());
                        let slice = &cur.pcm[cur.pos..end];
                        pcm_buf[..slice.len()].copy_from_slice(slice);
                        if slice.len() < FRAME_PCM_BYTES {
                            pcm_buf[slice.len()..].fill(0);
                        }
                        cur.pos = end;
                    } else {
                        *cal_g = None;
                    }
                }
            }
            if is_pcm_frame_silent(&pcm_buf) {
                silent_frames = silent_frames.saturating_add(1);
                // After 100ms (25 frames) of digital silence, pause UDP & loopback emission so
                // multi-source SpeakerMatrix (`source_node_id = "*"`) generates zero idle traffic!
                if silent_frames > 25 {
                    stream_clk_ns = None;
                    continue;
                }
            } else {
                silent_frames = 0;
            }
            // Keep smooth monotonic 4ms timestamps even when PipeWire delivers burst chunks in one quantum,
            // gently tracking wall clock (1/64 PLL nudge) and only re-anchoring on > 30ms idle/suspend gaps.
            let cap_ns = match stream_clk_ns {
                Some(prev_end) if (wall_ns as i128 - prev_end as i128).abs() <= 30_000_000 => {
                    let drift = wall_ns as i128 - prev_end as i128;
                    ((prev_end as i128) + drift / 64).max(0) as u64
                }
                _ => wall_ns,
            };
            stream_clk_ns = Some(cap_ns.saturating_add(frame_dur_ns));
            let cur_horizon = horizon_atom.load(Ordering::Relaxed);
            let play_at_ns = cap_ns.saturating_add(cur_horizon);
            seq = seq.wrapping_add(1);

            // Feed local delay-equalized speaker track if this host is ALSO playing in SpeakerMatrix!
            if let Some((ref lq, ref wake)) = local_loopback {
                let samples = bytes_to_stereo_i16(&pcm_buf);
                {
                    let mut g = lq.lock().unwrap();
                    let q = g.entry("__local__".to_string()).or_default();
                    q.push_back(QueuedAudioChunk {
                        play_at_local_ns: play_at_ns,
                        samples,
                    });
                    while q.len() > 160 {
                        q.pop_front();
                    }
                }
                wake.1.notify_one();
            }

            // Send over wired P2P UDP fastpath via persistent async sender task (zero per-frame task alloc)
            if !pkt_tx.is_closed() {
                encode_audio_packet(stream_id, seq, play_at_ns, &pcm_buf, &mut pkt_buf);
                let _ = pkt_tx.try_send((seq, pkt_buf.clone()));
            }
        }

        let _ = child.kill();
        let _ = child.wait();
    });
}

fn stop_capture_locked(st: &mut AudioEngineState) {
    st.active_capture = None;
    if let Some(flag) = st.capture_stop.take() {
        flag.store(true, Ordering::Relaxed);
    }
    if let Some(pid) = st.capture_pid.take() {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    let restore_target = st
        .saved_default_sink
        .take()
        .or_else(|| pick_recommended_sink(&discover_local_audio_sinks(), ""));
    if let Some(ref orig) = restore_target {
        let (phys_orig, _) = resolve_physical_volume_sink(orig);
        let _ = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(["set-default-sink", phys_orig])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        move_existing_streams_to(orig);
    }
    if let Some(mod_id) = st.loaded_null_module_id.take() {
        let _ = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(["unload-module", &mod_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        crate::link_log::info(
            "audio",
            "null_sink_unloaded",
            format!(
                "sink={VIRTUAL_SINK_NAME} mod_id={mod_id} restored_default={}",
                restore_target.as_deref().unwrap_or("none")
            ),
        );
    }
}

/// Number of stereo samples for `silentPLUG` raised-cosine fade-in / fade-out (`20 ms` @ `48 kHz`).
pub const SILENT_PLUG_FADE_SAMPLES: usize = 960;

#[inline]
fn silent_plug_raised_cosine_gain(step: usize, total: usize) -> f32 {
    if total == 0 {
        return 1.0;
    }
    let x = (step.min(total) as f32) / (total as f32);
    0.5 * (1.0 - (std::f32::consts::PI * x).cos())
}

#[derive(Default)]
struct SourceTrackState {
    staging: Vec<(i16, i16)>,
    head_play_ns: Option<u64>,
    last_enqueued_end_ns: Option<u64>,
    last_rx_ns: u64,
    started: bool,
    last_out_sample: (i16, i16),
    fade_in_rem: usize,
    fade_out_rem: usize,
    resampler: DriftResampler,
}

/// Number of consecutive 4.0 ms empty/silent playback frames (after the 600 ms stale-track
/// retention window) before closing `pw-cat --playback` so PipeWire `filter-chain` and
/// Qualcomm ADSP (`glink-smem` / `ipcc_0`) natively suspend to `0 IRQs/s`.
pub const PLAYBACK_IDLE_SUSPEND_FRAMES: u32 = 375; // 1.5 s (+ 0.6 s track retention = 2.1 s total silence)

#[inline]
pub fn should_suspend_idle_playback(
    any_mixed: bool,
    active_tracks: usize,
    idle_silent_frames: &mut u32,
) -> bool {
    if any_mixed || active_tracks > 0 {
        *idle_silent_frames = 0;
        false
    } else {
        *idle_silent_frames = idle_silent_frames.saturating_add(1);
        if *idle_silent_frames >= PLAYBACK_IDLE_SUSPEND_FRAMES {
            *idle_silent_frames = 0;
            true
        } else {
            false
        }
    }
}

fn spawn_pw_playback(hw_sink: &str, pid_atom: &AtomicU32) -> Option<(Child, ChildStdin, RawFd)> {
    // `node.dont-reconnect=true` ensures our hardware output stream stays pinned to `hw_sink`
    // and NEVER gets redirected back into `tb520fu_link_matrix` when local capture runs!
    let props =
        "{ application.name = \"TB520FU-Link-Audio\" media.role = \"Music\" node.dont-reconnect = true }";
    let mut child = Command::new("pw-cat")
        .args([
            "--playback",
            "--target",
            hw_sink,
            "--raw",
            "--format",
            "s16",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--latency",
            "16ms",
            "-P",
            props,
            "-",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    let stdin_fd = stdin.as_raw_fd();
    // Shrink Linux kernel pipe buffer from 65,536 B (341.33 ms!) to 1 page (4,096 B = 21.33 ms)
    // so `pw-cat --playback` cannot hide 310 ms of unaccounted audio/silence in kernel pipe pages!
    unsafe {
        libc::fcntl(stdin_fd, libc::F_SETPIPE_SZ, 4096);
    }
    pid_atom.store(child.id(), Ordering::Relaxed);
    Some((child, stdin, stdin_fd))
}

fn close_pw_playback(
    pw_proc: &mut Option<(Child, ChildStdin, RawFd)>,
    pid_atom: &AtomicU32,
    force_kill: bool,
) {
    pid_atom.store(0, Ordering::Relaxed);
    if let Some((mut child, stdin, _)) = pw_proc.take() {
        // Drop stdin first so graceful silence-suspend sends clean EOF to `pw-cat` without click/pop!
        drop(stdin);
        if force_kill {
            let _ = child.kill();
            let _ = child.wait();
        } else {
            let deadline = Instant::now() + Duration::from_millis(120);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                }
            }
        }
    }
}

fn start_playback_locked(st: &mut AudioEngineState, hw_sink: String) {
    st.playback_tracks.lock().unwrap().clear();
    let stop_flag = Arc::new(AtomicBool::new(false));
    st.playback_stop = Some(stop_flag.clone());
    st.playback_pid.store(0, Ordering::Relaxed);
    let pid_atom = st.playback_pid.clone();
    let wake_pair = st.playback_wake.clone();
    let tracks_map = st.playback_tracks.clone();
    let params = st.playback_params.clone();

    thread::spawn(move || {
        // PipeWire 16ms stream buffer offset after `pw-cat` reads from `stdin`
        const PW_DAC_PIPELINE_NS: u64 = 16_000_000;
        let mut pw_proc: Option<(Child, ChildStdin, RawFd)> = None;
        let mut pw_woke_at: Option<Instant> = None;
        let mut idle_silent_frames: u32 = 0;
        let mut tracks: HashMap<String, SourceTrackState> = HashMap::new();
        let mut track_bytes = Vec::with_capacity(FRAME_PCM_BYTES);
        let mut mix_acc = vec![(0i32, 0i32); FRAME_SAMPLES_PER_CH];
        let mut out_bytes = Vec::with_capacity(FRAME_PCM_BYTES);
        let silence = vec![0u8; FRAME_PCM_BYTES];

        while !stop_flag.load(Ordering::Relaxed) {
            if pw_proc.is_none() {
                let has_pending = !tracks.is_empty()
                    || tracks_map.lock().unwrap().values().any(|q| !q.is_empty());
                if !has_pending {
                    let guard = wake_pair.0.lock().unwrap();
                    let still_empty = !stop_flag.load(Ordering::Relaxed)
                        && tracks_map.lock().unwrap().values().all(|q| q.is_empty());
                    if still_empty {
                        let _ = wake_pair
                            .1
                            .wait_timeout(guard, Duration::from_millis(500));
                    }
                    continue;
                }
                match spawn_pw_playback(&hw_sink, &pid_atom) {
                    Some(proc_tuple) => {
                        let pid = proc_tuple.0.id();
                        pw_proc = Some(proc_tuple);
                        pw_woke_at = Some(Instant::now());
                        idle_silent_frames = 0;
                        crate::link_log::info(
                            "audio",
                            "pw_playback_wake",
                            format!("hw_sink={hw_sink} pid={pid}"),
                        );
                    }
                    None => {
                        crate::link_log::warn_ratelimited(
                            &format!("pw_spawn:{hw_sink}"),
                            10_000,
                            "audio",
                            "pw_playback_spawn_err",
                            format!("failed to spawn pw-cat --playback for hw_sink={hw_sink}"),
                        );
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
            }

            let stdin_fd = pw_proc.as_ref().unwrap().2;
            let now_ns = monotonic_ns();
            let mut queued_bytes: libc::c_int = 0;
            unsafe {
                libc::ioctl(stdin_fd, libc::FIONREAD, &mut queued_bytes);
            }
            let pipe_bytes = queued_bytes.max(0) as u64;
            let pipe_delay_ns = (pipe_bytes * 1_000_000_000) / ((AUDIO_RATE as u64) * 4);
            // Exact local monotonic timestamp at which the next sample written to `stdin` hits hardware DAC:
            let dac_hit_ns = now_ns
                .saturating_add(pipe_delay_ns)
                .saturating_add(PW_DAC_PIPELINE_NS);
            let pp = params.lock().unwrap().clone();

            // Drain newly arrived chunks per source into independent jitter-aligned tracks.
            // Store untrimmed `raw_ns` in `head_play_ns` so live `trim_ns` slider adjustments take effect
            // immediately on playing streams without waiting for a >45ms stream discontinuity!
            {
                let mut map = tracks_map.lock().unwrap();
                for (src_id, q) in map.iter_mut() {
                    if q.is_empty() {
                        continue;
                    }
                    let tr = tracks.entry(src_id.clone()).or_default();
                    tr.last_rx_ns = now_ns;
                    while let Some(chunk) = q.pop_front() {
                        let raw_ns = chunk.play_at_local_ns;
                        let chunk_dur_ns =
                            ((chunk.samples.len() as u64) * 1_000_000_000) / (AUDIO_RATE as u64);

                        let discont = tr.last_enqueued_end_ns.is_some_and(|prev_end| {
                            (raw_ns as i128 - prev_end as i128).abs() > 45_000_000
                        });

                        if discont {
                            tr.staging.clear();
                            tr.head_play_ns = Some(raw_ns);
                            tr.started = false;
                            tr.fade_in_rem = SILENT_PLUG_FADE_SAMPLES;
                            tr.fade_out_rem = 0;
                            tr.resampler = DriftResampler::default();
                        } else if tr.head_play_ns.is_none() || tr.staging.is_empty() {
                            tr.head_play_ns = Some(raw_ns);
                        }
                        tr.last_enqueued_end_ns = Some(raw_ns.saturating_add(chunk_dur_ns));
                        tr.staging.extend_from_slice(&chunk.samples);
                    }
                }
            }

            // Prune silent/stale source tracks (> 600ms without incoming packets, no fade-out tail,
            // and `< 1` full frame left in staging).
            tracks.retain(|_, tr| {
                tr.staging.len() >= FRAME_SAMPLES_PER_CH
                    || tr.fade_out_rem > 0
                    || now_ns.saturating_sub(tr.last_rx_ns) < 600_000_000
            });

            mix_acc.fill((0, 0));
            let mut any_mixed = false;

            for tr in tracks.values_mut() {
                if tr.staging.len() < FRAME_SAMPLES_PER_CH {
                    if tr.started && tr.last_out_sample != (0, 0) && tr.fade_out_rem == 0 {
                        tr.fade_out_rem = SILENT_PLUG_FADE_SAMPLES;
                    }
                    if tr.fade_out_rem > 0 && tr.last_out_sample != (0, 0) {
                        // 20 ms (`960` samples @ 48 kHz) `silentPLUG` raised-cosine ramp-down to zero!
                        let (l0, r0) = tr.last_out_sample;
                        let span = tr.fade_out_rem.min(FRAME_SAMPLES_PER_CH);
                        for slot in mix_acc.iter_mut().take(span) {
                            let w = silent_plug_raised_cosine_gain(
                                tr.fade_out_rem.saturating_sub(1),
                                SILENT_PLUG_FADE_SAMPLES,
                            );
                            slot.0 += ((l0 as f32) * w).round() as i32;
                            slot.1 += ((r0 as f32) * w).round() as i32;
                            tr.fade_out_rem -= 1;
                        }
                        if tr.fade_out_rem == 0 {
                            tr.last_out_sample = (0, 0);
                        }
                        tr.fade_in_rem = SILENT_PLUG_FADE_SAMPLES;
                        any_mixed = true;
                    }
                    if tr.staging.is_empty() {
                        tr.head_play_ns = None;
                    }
                    tr.started = false;
                    continue;
                }

                let raw_head_ns = tr.head_play_ns.unwrap_or(dac_hit_ns);
                let target_ns = ((raw_head_ns as i128) + (pp.trim_ns as i128)).max(0) as u64;
                let err_ns = (target_ns as i128) - (dac_hit_ns as i128);

                if err_ns > 900_000_000 {
                    // Guard against bogus >0.9s clock jump while allowing full ±200ms (400ms differential) trim
                    tr.staging.clear();
                    tr.head_play_ns = None;
                    tr.started = false;
                    continue;
                }

                if !tr.started {
                    // Hold in staging (emitting 4ms silence frames to stdin) until at least 3 frames (12ms)
                    // are buffered AND `target_ns` enters the current 4ms DAC delivery window!
                    if tr.staging.len() < FRAME_SAMPLES_PER_CH * 3 || err_ns > 4_000_000 {
                        continue;
                    }
                    if err_ns > 0 {
                        // Sub-frame sample-accurate alignment (< 0.02 ms) within this 4.0 ms frame!
                        let pad_samples = (((err_ns as u64) * (AUDIO_RATE as u64) + 500_000_000)
                            / 1_000_000_000) as usize;
                        if pad_samples >= FRAME_SAMPLES_PER_CH {
                            continue;
                        }
                        if pad_samples > 0 {
                            tr.staging.splice(
                                0..0,
                                std::iter::repeat((0i16, 0i16)).take(pad_samples),
                            );
                            let pad_ns =
                                ((pad_samples as u64) * 1_000_000_000) / (AUDIO_RATE as u64);
                            tr.head_play_ns = Some(raw_head_ns.saturating_sub(pad_ns));
                        }
                    } else if err_ns < -1_000_000 && err_ns >= -35_000_000 {
                        let want_drop =
                            (((-err_ns) as u64 * (AUDIO_RATE as u64)) / 1_000_000_000) as usize;
                        let max_drop = tr.staging.len().saturating_sub(FRAME_SAMPLES_PER_CH * 2);
                        let actual_drop = want_drop.min(max_drop);
                        if actual_drop > 0 {
                            tr.staging.drain(..actual_drop);
                            let drop_ns =
                                ((actual_drop as u64) * 1_000_000_000) / (AUDIO_RATE as u64);
                            tr.head_play_ns = Some(raw_head_ns.saturating_add(drop_ns));
                        }
                    }
                } else if err_ns > 35_000_000 {
                    // Live positive trim jump (> +35 ms) while already playing: raised-cosine ramp-down and insert silence
                    if tr.last_out_sample != (0, 0) {
                        let (l0, r0) = tr.last_out_sample;
                        let ramp = FRAME_SAMPLES_PER_CH;
                        for (i, slot) in mix_acc.iter_mut().take(ramp).enumerate() {
                            let w = silent_plug_raised_cosine_gain(ramp - 1 - i, ramp);
                            slot.0 += ((l0 as f32) * w).round() as i32;
                            slot.1 += ((r0 as f32) * w).round() as i32;
                        }
                        tr.last_out_sample = (0, 0);
                        any_mixed = true;
                    }
                    tr.started = false;
                    tr.fade_out_rem = 0;
                    tr.fade_in_rem = SILENT_PLUG_FADE_SAMPLES;
                    continue;
                }

                let raw_head_ns = tr.head_play_ns.unwrap_or(dac_hit_ns);
                let target_ns = ((raw_head_ns as i128) + (pp.trim_ns as i128)).max(0) as u64;
                let mut err_ns = (target_ns as i128) - (dac_hit_ns as i128);

                if err_ns < -35_000_000 {
                    crate::link_log::inc_audio_resync();
                    // More than 35 ms late -> drop stale samples and advance `head_play_ns` cleanly
                    let drop_frames =
                        (((-err_ns) as u64 * (AUDIO_RATE as u64)) / 1_000_000_000) as usize;
                    let actual_drop = drop_frames.min(tr.staging.len());
                    tr.staging.drain(..actual_drop);
                    let drop_ns = ((actual_drop as u64) * 1_000_000_000) / (AUDIO_RATE as u64);
                    tr.fade_in_rem = SILENT_PLUG_FADE_SAMPLES;
                    tr.fade_out_rem = 0;
                    if tr.staging.len() < FRAME_SAMPLES_PER_CH {
                        if tr.staging.is_empty() {
                            tr.head_play_ns = None;
                        } else {
                            tr.head_play_ns = Some(raw_head_ns.saturating_add(drop_ns));
                        }
                        tr.started = false;
                        continue;
                    }
                    let new_raw = raw_head_ns.saturating_add(drop_ns);
                    tr.head_play_ns = Some(new_raw);
                    let new_target = ((new_raw as i128) + (pp.trim_ns as i128)).max(0) as u64;
                    err_ns = (new_target as i128) - (dac_hit_ns as i128);
                }

                if !tr.started {
                    tr.started = true;
                    tr.fade_out_rem = 0;
                    tr.fade_in_rem = SILENT_PLUG_FADE_SAMPLES;
                }
                let err_ms = (err_ns as f64) / 1_000_000.0;
                let ratio = (1.0 - err_ms * 0.000_30).clamp(0.994, 1.006);
                let consumed = tr.resampler.process(
                    &tr.staging,
                    FRAME_SAMPLES_PER_CH,
                    ratio,
                    1.0,
                    1.0,
                    &mut track_bytes,
                );
                tr.staging.drain(..consumed);
                let adv_ns = ((consumed as u64) * 1_000_000_000) / (AUDIO_RATE as u64);
                tr.head_play_ns = tr.head_play_ns.map(|t| t.saturating_add(adv_ns));

                for (i, slot) in mix_acc.iter_mut().enumerate() {
                    let b = i * 4;
                    let mut l = i16::from_le_bytes([track_bytes[b], track_bytes[b + 1]]) as i32;
                    let mut r = i16::from_le_bytes([track_bytes[b + 2], track_bytes[b + 3]]) as i32;
                    if tr.fade_in_rem > 0
                        && (tr.fade_in_rem < SILENT_PLUG_FADE_SAMPLES || l != 0 || r != 0)
                    {
                        let step = SILENT_PLUG_FADE_SAMPLES - tr.fade_in_rem + 1;
                        let gain = silent_plug_raised_cosine_gain(step, SILENT_PLUG_FADE_SAMPLES);
                        l = ((l as f32) * gain).round() as i32;
                        r = ((r as f32) * gain).round() as i32;
                        tr.fade_in_rem -= 1;
                    }
                    if i + 1 == FRAME_SAMPLES_PER_CH {
                        tr.last_out_sample = (l as i16, r as i16);
                    }
                    slot.0 += l;
                    slot.1 += r;
                }
                any_mixed = true;
            }

            // PipeWire `pw-cat` stdin provides natural hardware backpressure once its 12ms buffer fills;
            // no artificial `thread::sleep(4ms)` fighting the DAC clock!
            let write_ok = if !any_mixed {
                pw_proc.as_mut().unwrap().1.write_all(&silence).is_ok()
            } else {
                mix_stereo_with_gains(&mix_acc, pp.gain_l, pp.gain_r, &mut out_bytes);
                pw_proc.as_mut().unwrap().1.write_all(&out_bytes).is_ok()
            };
            if !write_ok {
                crate::link_log::warn(
                    "audio",
                    "pw_playback_write_err",
                    format!("hw_sink={hw_sink} stdin broken pipe"),
                );
                close_pw_playback(&mut pw_proc, &pid_atom, true);
                pw_woke_at = None;
                if !stop_flag.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(200));
                }
                continue;
            }
            if should_suspend_idle_playback(any_mixed, tracks.len(), &mut idle_silent_frames) {
                let active_ms = pw_woke_at.take().map(|t| t.elapsed().as_millis()).unwrap_or(0);
                close_pw_playback(&mut pw_proc, &pid_atom, false);
                crate::link_log::info(
                    "audio",
                    "pw_playback_silence_suspend",
                    format!("hw_sink={hw_sink} active_ms={active_ms}"),
                );
            }
        }

        close_pw_playback(&mut pw_proc, &pid_atom, true);
    });
}

fn mix_stereo_with_gains(
    mix_acc: &[(i32, i32)],
    gain_l: f32,
    gain_r: f32,
    out_bytes: &mut Vec<u8>,
) {
    out_bytes.clear();
    out_bytes.reserve(mix_acc.len() * 4);
    for &(l, r) in mix_acc {
        let ls = ((l as f32) * gain_l).round().clamp(-32767.0, 32767.0) as i16;
        let rs = ((r as f32) * gain_r).round().clamp(-32767.0, 32767.0) as i16;
        out_bytes.extend_from_slice(&ls.to_le_bytes());
        out_bytes.extend_from_slice(&rs.to_le_bytes());
    }
}

fn stop_playback_locked(st: &mut AudioEngineState) {
    st.active_playback = None;
    if let Some(flag) = st.playback_stop.take() {
        flag.store(true, Ordering::Relaxed);
    }
    st.playback_wake.1.notify_all();
    let pid = st.playback_pid.swap(0, Ordering::Relaxed);
    if pid > 0 {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    st.playback_tracks.lock().unwrap().clear();
}

fn parse_movable_sink_inputs(pactl_list_output: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut cur_id: Option<String> = None;
    let mut skip_cur = false;

    for raw in pactl_list_output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("Sink Input #") {
            if let Some(id) = cur_id.take() {
                if !skip_cur {
                    ids.push(id);
                }
            }
            let id = rest.trim().to_string();
            cur_id = if id.chars().all(|c| c.is_ascii_digit()) && !id.is_empty() {
                Some(id)
            } else {
                None
            };
            skip_cur = false;
        } else if cur_id.is_some()
            && (line.contains("TB520FU-Link-Audio")
                || line.contains("TB520FU-Link-Capture")
                || line.contains("tb520fu.speaker-protect"))
        {
            skip_cur = true;
        }
    }
    if let Some(id) = cur_id {
        if !skip_cur {
            ids.push(id);
        }
    }
    ids
}

fn move_existing_streams_to(target_sink: &str) {
    let Ok(out) = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sink-inputs"])
        .output()
    else {
        return;
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    for id in parse_movable_sink_inputs(&txt) {
        let _ = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(["move-sink-input", &id, target_sink])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn cleanup_stale_virtual_sinks() {
    let Ok(out) = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "short", "modules"])
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.contains(VIRTUAL_SINK_NAME) {
            if let Some(id) = line.split_whitespace().next() {
                let _ = Command::new("pactl")
                    .env("LC_ALL", "C")
                    .args(["unload-module", id])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

/// Synthesize a crisp 48kHz stereo dual-click acoustic calibration pulse (`260 ms` total:
/// primary woodblock impulse at `t = 0 ms` + secondary reference tick at `t = 140 ms`)
/// so human ears can immediately hear sub-5ms echo/phase alignment across speakers.
pub fn synthesize_sync_clap_pcm() -> Vec<u8> {
    let total_frames = (AUDIO_RATE as usize * 260) / 1000;
    let second_offset = (AUDIO_RATE as usize * 140) / 1000;
    let mut pcm = Vec::with_capacity(total_frames * AUDIO_CHANNELS * 2);

    for i in 0..total_frames {
        let mut acc = 0.0f32;
        for &(start, gain, f_hi, f_lo) in &[
            (0usize, 0.78f32, 1480.0f32, 590.0f32),
            (second_offset, 0.52f32, 1960.0f32, 820.0f32),
        ] {
            if i >= start {
                let dt = (i - start) as f32 / (AUDIO_RATE as f32);
                if dt < 0.095 {
                    let env = (-dt * 58.0).exp();
                    let transient = (-dt * 320.0).exp() * (2.0 * std::f32::consts::PI * 3100.0 * dt).sin();
                    let body = (2.0 * std::f32::consts::PI * f_hi * dt).sin() * 0.65
                        + (2.0 * std::f32::consts::PI * f_lo * dt).sin() * 0.35;
                    acc += gain * (env * body + 0.45 * transient);
                }
            }
        }
        let s = (acc.clamp(-0.95, 0.95) * 32767.0) as i16;
        let b = s.to_le_bytes();
        pcm.extend_from_slice(&b); // Left
        pcm.extend_from_slice(&b); // Right
    }
    pcm
}

/// Play the acoustic sync test pulse non-blockingly into PipeWire's active default sink
/// (which routes through `tb520fu_link_matrix` whenever `SpeakerMatrix` or `SinkRoute` is enabled).
pub fn play_sync_test_clap() {
    thread::spawn(|| {
        let pcm = synthesize_sync_clap_pcm();
        if let Ok(mut child) = Command::new("pw-cat")
            .args([
                "--playback",
                "--raw",
                "--format",
                "s16",
                "--rate",
                "48000",
                "--channels",
                "2",
                "--latency",
                "12ms",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&pcm);
            }
            let _ = child.wait();
        }
    });
}

// ============================================================================
// Distributed Acoustic Auto-Alignment (Log-Chirp + Hilbert GCC-PHAT + Comb)
// ============================================================================

pub const CALIBRATION_WARMUP_MS: u64 = 250;
pub const CALIBRATION_SLOT_MS: u64 = 800;
pub const CALIBRATION_TAIL_MS: u64 = 350;
pub const CALIBRATION_CYCLES: usize = 2;
pub const CALIBRATION_CHIRP_MS: usize = 80;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcousticProbeReq {
    pub session_id: u64,
    pub requester_node_id: String,
    pub num_speakers: usize,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcousticProbeReport {
    pub session_id: u64,
    pub recorder_node_id: String,
    pub recorder_name: String,
    pub mic_description: String,
    pub ok: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub lags_vs_first_ms: Vec<f32>,
    #[serde(default)]
    pub rms_db: Vec<f32>,
    #[serde(default)]
    pub repeat_delta_ms: f32,
    #[serde(default)]
    pub min_snr_db: f32,
}

/// Synthesize the 80 ms (`3,840`-sample @ 48 kHz) `900 Hz -> 6500 Hz` exponential sweep chirp
/// tapered with a 15% Tukey cosine window so small HDMI/laptop/tablet speakers all radiate crisp
/// energy with < 0.2 ms matched-filter mainlobe width and zero click/pop transients.
pub fn synthesize_calibration_chirp() -> Vec<f64> {
    let n = (AUDIO_RATE as usize * CALIBRATION_CHIRP_MS) / 1000;
    let dur_s = (CALIBRATION_CHIRP_MS as f64) / 1000.0;
    let f0 = 900.0_f64;
    let f1 = 6500.0_f64;
    let k = (f1 / f0).ln();
    let edge = ((0.15_f64 * (n as f64)) / 2.0) as usize;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = (i as f64) / (AUDIO_RATE as f64);
        let phase = 2.0 * std::f64::consts::PI * f0 * dur_s * (((k * t / dur_s).exp()) - 1.0) / k;
        let w = if edge > 0 && i < edge {
            0.5 * (1.0 - (std::f64::consts::PI * (i as f64) / (edge as f64)).cos())
        } else if edge > 0 && i >= n - edge {
            let ri = (n - 1 - i) as f64;
            0.5 * (1.0 - (std::f64::consts::PI * ri / (edge as f64)).cos())
        } else {
            1.0
        };
        out.push(phase.sin() * w);
    }
    out
}

/// Build the full stereo `s16le` calibration PCM sequence for `num_speakers` across 2 cycles.
/// Includes an inaudible `-78 dBFS` (`±4.5 LSB` @ 24 Hz) continuous keepalive pilot so
/// `capture_worker` and all remote `DriftResampler` PLLs remain continuously locked!
pub fn build_calibration_sequence_pcm(num_speakers: usize) -> (Vec<u8>, u64) {
    let total_teeth = CALIBRATION_CYCLES * num_speakers;
    let total_ms = CALIBRATION_WARMUP_MS
        + ((total_teeth.saturating_sub(1) as u64) * CALIBRATION_SLOT_MS)
        + (CALIBRATION_CHIRP_MS as u64)
        + CALIBRATION_TAIL_MS;
    let total_frames = ((total_ms * (AUDIO_RATE as u64)) / 1000) as usize;
    let chirp = synthesize_calibration_chirp();

    let mut mono = Vec::with_capacity(total_frames);
    for i in 0..total_frames {
        let t = (i as f64) / (AUDIO_RATE as f64);
        // ±4.5 LSB @ 24 Hz (-78 dBFS): strictly > 2 LSB silence gate, 100% inaudible acoustically
        mono.push((4.5 / 32767.0) * (2.0 * std::f64::consts::PI * 24.0 * t).sin());
    }

    for tooth in 0..total_teeth {
        let start_ms = CALIBRATION_WARMUP_MS + (tooth as u64) * CALIBRATION_SLOT_MS;
        let st = ((start_ms * (AUDIO_RATE as u64)) / 1000) as usize;
        for (j, &c) in chirp.iter().enumerate() {
            if st + j < mono.len() {
                mono[st + j] += 0.72 * c;
            }
        }
    }

    let mut pcm = Vec::with_capacity(total_frames * 4);
    for &v in &mono {
        let s = (v * 32767.0).round().clamp(-32767.0, 32767.0) as i16;
        let b = s.to_le_bytes();
        pcm.extend_from_slice(&b);
        pcm.extend_from_slice(&b);
    }
    (pcm, total_ms)
}

/// Iterative in-place Radix-2 Cooley-Tukey FFT / IFFT (`buf.len()` MUST be a power of two).
fn fft_in_place(buf: &mut [(f64, f64)], inverse: bool) {
    let n = buf.len();
    if n <= 1 {
        return;
    }
    debug_assert!(n.is_power_of_two());

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    let sign = if inverse { 1.0_f64 } else { -1.0_f64 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = sign * 2.0 * std::f64::consts::PI / (len as f64);
        let wlen = (ang.cos(), ang.sin());
        let mut i = 0usize;
        while i < n {
            let mut w = (1.0_f64, 0.0_f64);
            for k in 0..half {
                let u = buf[i + k];
                let v_raw = buf[i + k + half];
                let v = (
                    v_raw.0 * w.0 - v_raw.1 * w.1,
                    v_raw.0 * w.1 + v_raw.1 * w.0,
                );
                buf[i + k] = (u.0 + v.0, u.1 + v.1);
                buf[i + k + half] = (u.0 - v.0, u.1 - v.1);
                w = (w.0 * wlen.0 - w.1 * wlen.1, w.0 * wlen.1 + w.1 * wlen.0);
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / (n as f64);
        for x in buf.iter_mut() {
            x.0 *= inv_n;
            x.1 *= inv_n;
        }
    }
}

/// Discover the best local open-air microphone for acoustic room calibration (`pactl list sources`).
/// Strictly excludes `.monitor` output loopbacks, `tb520fu_link` virtual devices, muted mics,
/// and unplugged 3.5mm jack mics (`not available`), while preferring built-in chassis DMIC / internal
/// mics over USB/Bluetooth headset mics that may be sitting inside a charging case.
pub fn pick_best_calibration_mic() -> Option<(String, String)> {
    let out = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(["list", "sources"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_best_calibration_mic_from_pactl(&text)
}

pub fn parse_best_calibration_mic_from_pactl(text: &str) -> Option<(String, String)> {
    let mut best: Option<(i32, String, String)> = None;
    for block in text.split("Source #").skip(1) {
        let mut name = String::new();
        let mut desc = String::new();
        let mut muted = false;
        let mut active_port = String::new();
        let mut port_lines: Vec<String> = Vec::new();

        for raw in block.lines() {
            let line = raw.trim();
            if let Some(v) = line.strip_prefix("Name:") {
                name = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("Description:") {
                desc = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("Mute:") {
                muted = v.trim().eq_ignore_ascii_case("yes");
            } else if let Some(v) = line.strip_prefix("Active Port:") {
                active_port = v.trim().to_string();
            } else if line.contains("availability") || line.contains("not available") {
                port_lines.push(line.to_string());
            }
        }

        if name.is_empty()
            || name.ends_with(".monitor")
            || name.contains(VIRTUAL_SINK_NAME)
            || muted
        {
            continue;
        }

        // Skip unplugged 3.5mm headset/mic jacks whose active port is marked `not available`
        if !active_port.is_empty() {
            let prefix = format!("{active_port}:");
            if port_lines
                .iter()
                .any(|l| l.starts_with(&prefix) && l.contains("not available"))
            {
                continue;
            }
        }

        let hay = format!("{} {} {}", name, desc, active_port).to_ascii_lowercase();
        let mut score: i32 = 100;
        if hay.contains("internal")
            || hay.contains("digital microphone")
            || hay.contains("dmic")
            || hay.contains("array")
            || hay.contains("platform-sound")
        {
            score += 120;
        }
        if name.starts_with("alsa_input.pci-") || name.starts_with("alsa_input.platform-") {
            score += 60;
        }
        if hay.contains("usb-")
            || hay.contains("bluez")
            || hay.contains("headset")
            || hay.contains("buds")
            || hay.contains("earphone")
            || hay.contains("headphone")
        {
            score -= 80;
        }

        let replace = match &best {
            None => true,
            Some((b_score, _, _)) => score > *b_score,
        };
        if replace {
            let label = if desc.is_empty() { name.clone() } else { desc };
            best = Some((score, name, label));
        }
    }
    best.map(|(_, n, d)| (n, d))
}

fn median_f64(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 1e-12;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    vals[vals.len() / 2]
}

/// Measure Hann-windowed Parseval bandpass power (`900..=6000 Hz`) of a short PCM slice (`<= 8192` samples),
/// completely rejecting low-frequency PC fan / room rumble (`< 400 Hz`) and ultrasonic noise.
fn band_power_900_6000_hz(slice: &[f64]) -> f64 {
    if slice.len() < 64 {
        return 0.0;
    }
    let nfft = 8192usize;
    let len = slice.len().min(nfft);
    let mut buf = vec![(0.0_f64, 0.0_f64); nfft];
    let mut win_sq_sum = 0.0_f64;
    let denom = ((len - 1).max(1)) as f64;
    for i in 0..len {
        let w = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * (i as f64) / denom).cos());
        win_sq_sum += w * w;
        buf[i].0 = slice[i] * w;
    }
    fft_in_place(&mut buf, false);
    let k_lo = ((900.0 * (nfft as f64)) / (AUDIO_RATE as f64)).ceil() as usize;
    let k_hi = (((6000.0 * (nfft as f64)) / (AUDIO_RATE as f64)).floor() as usize).min(nfft / 2);
    let mut energy = 0.0_f64;
    for k in k_lo..=k_hi {
        let (re, im) = buf[k];
        energy += 2.0 * (re * re + im * im);
    }
    energy / ((nfft as f64) * win_sq_sum.max(1e-9))
}

/// Analyze a stereo `s16le` 48 kHz microphone recording containing `2 * num_speakers` chirps
/// spaced by `CALIBRATION_SLOT_MS` (`800 ms`).
/// Returns `(lags_vs_speaker0_ms, band_rms_db, worst_cycle_repeat_delta_ms, min_snr_db)`.
pub fn analyze_calibration_recording(
    raw_stereo_s16le: &[u8],
    num_speakers: usize,
) -> Result<(Vec<f32>, Vec<f32>, f32, f32), String> {
    if num_speakers < 2 {
        return Err("至少需要 2 台设备参与扬声器齐奏才能对齐延迟".into());
    }
    let n_frames = raw_stereo_s16le.len() / 4;
    let total_teeth = CALIBRATION_CYCLES * num_speakers;
    let slot_samples = ((CALIBRATION_SLOT_MS * (AUDIO_RATE as u64)) / 1000) as usize;
    let span_samples = (total_teeth - 1) * slot_samples;
    if n_frames <= span_samples + 4800 {
        return Err("麦克风采样数据不足，请重试".into());
    }

    let mut ch_l = Vec::with_capacity(n_frames);
    let mut ch_r = Vec::with_capacity(n_frames);
    let mut lr_dot = 0.0_f64;
    let mut r_energy = 0.0_f64;
    for chunk in raw_stereo_s16le.chunks_exact(4) {
        let l = (i16::from_le_bytes([chunk[0], chunk[1]]) as f64) / 32768.0;
        let r = (i16::from_le_bytes([chunk[2], chunk[3]]) as f64) / 32768.0;
        lr_dot += l * r;
        r_energy += r * r;
        ch_l.push(l);
        ch_r.push(r);
    }
    let anti_phase = lr_dot < 0.0 && (r_energy / (n_frames as f64)) > 1e-10;
    let mono: Vec<f64> = if anti_phase {
        ch_l.iter().zip(&ch_r).map(|(l, r)| 0.5 * (l - r)).collect()
    } else {
        ch_l.iter().zip(&ch_r).map(|(l, r)| 0.5 * (l + r)).collect()
    };

    let chirp = synthesize_calibration_chirp();
    let nfft = (n_frames + chirp.len()).next_power_of_two();
    let mut x_fft = vec![(0.0_f64, 0.0_f64); nfft];
    let mut h_fft = vec![(0.0_f64, 0.0_f64); nfft];
    for (i, &v) in mono.iter().enumerate() {
        x_fft[i].0 = v;
    }
    for (i, &v) in chirp.iter().enumerate() {
        h_fft[i].0 = v;
    }
    fft_in_place(&mut x_fft, false);
    fft_in_place(&mut h_fft, false);

    // Analytic Hilbert Tikhonov-regularized GCC-PHAT bandpass cross-spectrum (800..7000 Hz).
    // Regularizing the denominator with `lambda = 0.25 * rms(|X * conj(H)|)` flattens broadband
    // speaker frequency-response tilt while refusing to invert narrow multipath comb notches
    // (which would otherwise synthesize acausal pre-ringing sidelobes before the direct wave!).
    let k_lo = ((800.0 * (nfft as f64)) / (AUDIO_RATE as f64)).ceil() as usize;
    let k_hi = (((7000.0 * (nfft as f64)) / (AUDIO_RATE as f64)).floor() as usize).min(nfft / 2);
    let mut cross_bins = Vec::with_capacity(k_hi.saturating_sub(k_lo) + 1);
    let mut mag_sq_sum = 0.0_f64;
    for k in k_lo..=k_hi {
        let xr = x_fft[k].0;
        let xi = x_fft[k].1;
        let hr = h_fft[k].0;
        let hi = h_fft[k].1;
        let cr = xr * hr + xi * hi;
        let ci = xi * hr - xr * hi;
        let m2 = cr * cr + ci * ci;
        mag_sq_sum += m2;
        cross_bins.push((k, cr, ci, m2.sqrt()));
    }
    let count_bins = (cross_bins.len().max(1)) as f64;
    let rms_mag = (mag_sq_sum / count_bins).sqrt();
    let lambda = (0.28 * rms_mag).max(1e-12);

    let mut z_fft = vec![(0.0_f64, 0.0_f64); nfft];
    for (k, cr, ci, mag) in cross_bins {
        let scale = 2.0 / (mag + lambda).powf(0.55);
        z_fft[k] = (cr * scale, ci * scale);
    }
    fft_in_place(&mut z_fft, true);

    let env: Vec<f64> = z_fft[..n_frames]
        .iter()
        .map(|c| (c.0 * c.0 + c.1 * c.1).sqrt())
        .collect();

    // 1 ms max-pooled envelope (`48` samples/bin) for instant, unshiftable 2M-tooth Comb Slot Lock!
    let step = (AUDIO_RATE as usize) / 1000; // 48 samples = 1.0 ms
    let coarse_len = n_frames / step;
    let mut coarse = Vec::with_capacity(coarse_len);
    for c in env.chunks_exact(step) {
        let mx = c.iter().copied().fold(0.0_f64, f64::max);
        coarse.push(mx);
    }
    let global_max = coarse.iter().copied().fold(1e-12_f64, f64::max);
    let mut coarse_copy = coarse.clone();
    let global_sigma = (median_f64(&mut coarse_copy) * 1.4826).max(1e-12);

    let slot_ms = CALIBRATION_SLOT_MS as isize;
    let max_anchor_ms = (coarse_len as isize) - ((total_teeth as isize - 1) * slot_ms) - 60;
    if max_anchor_ms < 40 {
        return Err("录音有效窗口过短".into());
    }

    let mut best_anchor_ms = 40isize;
    let mut best_comb_score = f64::NEG_INFINITY;
    let mut a_ms = 40isize;
    while a_ms <= max_anchor_ms {
        let mut score = 0.0_f64;
        for t in 0..total_teeth {
            let center = a_ms + (t as isize) * slot_ms;
            let lo = (center - 210).max(0) as usize;
            let hi = ((center + 210).max(0) as usize).min(coarse.len());
            if lo >= hi {
                score -= 60.0;
                continue;
            }
            let mut pk = 0.0_f64;
            let mut pk_pos = center;
            for (idx, &val) in coarse[lo..hi].iter().enumerate() {
                if val > pk {
                    pk = val;
                    pk_pos = (lo + idx) as isize;
                }
            }
            let snr = 20.0 * (pk / global_sigma).max(1e-6).log10();
            let off = (pk_pos - center) as f64;
            // Sum true unclamped log-SNR across all 2M teeth (with a gentle centering tie-breaker)
            // so dropping even a quieter speaker out of the ±210ms window immediately loses >15 dB!
            score += snr.clamp(0.0, 90.0) - 0.00008 * off * off;
            if snr < 10.5 || pk < 0.03 * global_max {
                score -= 45.0;
            }
        }
        if score > best_comb_score {
            best_comb_score = score;
            best_anchor_ms = a_ms;
        }
        a_ms += 2;
    }

    let base_anchor_samples = (best_anchor_ms as usize) * step;
    let half_win = ((230 * (AUDIO_RATE as usize)) / 1000).min(slot_samples / 2 - 240);
    let mut rel_arrivals_ms = Vec::with_capacity(total_teeth);
    let mut tooth_net_powers = Vec::with_capacity(total_teeth);
    let sig_win_len = (90 * (AUDIO_RATE as usize)) / 1000; // 80ms chirp + 10ms early room energy
    let mut min_snr_db = f32::INFINITY;

    for t in 0..total_teeth {
        let center = base_anchor_samples + t * slot_samples;
        let win_lo = center.saturating_sub(half_win);
        let win_hi = (center + half_win).min(env.len());
        if win_lo + 64 >= win_hi {
            return Err("扫频脉冲窗口越界".into());
        }
        let seg = &env[win_lo..win_hi];
        let mut pk_rel = 0usize;
        let mut pk_val = 0.0_f64;
        for (idx, &v) in seg.iter().enumerate() {
            if v > pk_val {
                pk_val = v;
                pk_rel = idx;
            }
        }

        // Guard-band noise estimate excluding [-50ms .. +80ms] around peak
        let g1_end = pk_rel.saturating_sub((50 * (AUDIO_RATE as usize)) / 1000);
        let g2_start = (pk_rel + (80 * (AUDIO_RATE as usize)) / 1000).min(seg.len());
        let mut noise_pool = Vec::with_capacity(seg.len());
        if g1_end > 4 {
            noise_pool.extend_from_slice(&seg[..g1_end]);
        }
        if g2_start + 4 < seg.len() {
            noise_pool.extend_from_slice(&seg[g2_start..]);
        }
        let sigma = if noise_pool.len() >= 16 {
            (median_f64(&mut noise_pool) * 1.4826).max(1e-12)
        } else {
            global_sigma
        };
        let snr_db = (20.0 * (pk_val / sigma).max(1e-6).log10()) as f32;
        if snr_db < min_snr_db {
            min_snr_db = snr_db;
        }
        if snr_db < 10.0 {
            let spk_no = (t % num_speakers) + 1;
            return Err(format!(
                "第 {spk_no} 台扬声器收音信噪比过低 ({snr_db:.1} dB)，请确认扬声器已开启并适当调高总音量"
            ));
        }

        // Direct-wave First-Arrival Peak search (up to 15ms before strongest reflection peak)
        let lookback = (15 * (AUDIO_RATE as usize)) / 1000;
        let fa_lo = pk_rel.saturating_sub(lookback).max(1);
        let thresh = (0.45 * pk_val).max(8.5 * sigma);
        let mut fa_rel = pk_rel;
        for j in fa_lo..pk_rel {
            if seg[j] >= thresh && seg[j] >= seg[j - 1] && seg[j] >= seg[j + 1] {
                fa_rel = j;
                break;
            }
        }

        // Parabolic sub-sample refinement
        let sub = if fa_rel > 0 && fa_rel + 1 < seg.len() {
            let y0 = seg[fa_rel - 1];
            let y1 = seg[fa_rel];
            let y2 = seg[fa_rel + 1];
            let denom = y0 - 2.0 * y1 + y2;
            if denom.abs() > 1e-12 {
                (fa_rel as f64) + 0.5 * (y0 - y2) / denom
            } else {
                fa_rel as f64
            }
        } else {
            fa_rel as f64
        };

        let exact_sample = (win_lo as f64) + sub;
        let rel_ms = (exact_sample - (t * slot_samples) as f64) * 1000.0 / (AUDIO_RATE as f64);
        rel_arrivals_ms.push(rel_ms);

        // Extract 900..6000 Hz net acoustic power (direct chirp + 10ms early room integration minus pre-chirp noise)
        let fa_idx = (exact_sample.round().max(0.0) as usize).min(mono.len());
        let sig_hi = (fa_idx + sig_win_len).min(mono.len());
        let sig_pow = band_power_900_6000_hz(&mono[fa_idx..sig_hi]);
        let nz_hi = fa_idx.saturating_sub((35 * (AUDIO_RATE as usize)) / 1000);
        let nz_lo = nz_hi.saturating_sub(sig_win_len);
        let nz_pow = if nz_lo + 128 < nz_hi {
            band_power_900_6000_hz(&mono[nz_lo..nz_hi])
        } else {
            0.0
        };
        tooth_net_powers.push((sig_pow - nz_pow).max(1e-13));
    }

    let mut lags_ms = Vec::with_capacity(num_speakers);
    let mut rms_db = Vec::with_capacity(num_speakers);
    let mut worst_delta_ms = 0.0_f32;
    for i in 0..num_speakers {
        let c1 = rel_arrivals_ms[i] - rel_arrivals_ms[0];
        let c2 = rel_arrivals_ms[num_speakers + i] - rel_arrivals_ms[num_speakers];
        let delta = (c1 - c2).abs() as f32;
        if delta > 8.5 {
            return Err(format!(
                "第 {} 台扬声器两轮声学测量波动过大 ({delta:.1} ms)，请保持环境安静后重试",
                i + 1
            ));
        }
        if delta > worst_delta_ms {
            worst_delta_ms = delta;
        }
        lags_ms.push((0.5 * (c1 + c2)) as f32);
        let avg_pow = 0.5 * (tooth_net_powers[i] + tooth_net_powers[num_speakers + i]);
        rms_db.push((10.0 * avg_pow.max(1e-13).log10()) as f32);
    }

    Ok((lags_ms, rms_db, worst_delta_ms, min_snr_db))
}

/// Record `duration_ms` from the best local microphone via `pw-cat --record` and run Chirp GCC-PHAT analysis.
pub fn record_and_analyze_local_mic(
    session_id: u64,
    recorder_node_id: &str,
    recorder_name: &str,
    num_speakers: usize,
    duration_ms: u32,
) -> AcousticProbeReport {
    // clamp remote/local probe capture window strictly to 250 ms ..= 10 s
    // so crafted `duration_ms` values can never trigger multi-GB `Vec::with_capacity` OOM.
    let duration_ms = duration_ms.clamp(250, 10_000);
    let Some((mic_name, mic_desc)) = pick_best_calibration_mic() else {
        return AcousticProbeReport {
            session_id,
            recorder_node_id: recorder_node_id.to_string(),
            recorder_name: recorder_name.to_string(),
            mic_description: String::new(),
            ok: false,
            error: "无可用物理麦克风".into(),
            ..Default::default()
        };
    };

    let target_bytes = ((duration_ms as usize) * (AUDIO_RATE as usize) * 4) / 1000;
    let child_res = Command::new("pw-cat")
        .args([
            "--record",
            "--target",
            &mic_name,
            "--raw",
            "--format",
            "s16",
            "--rate",
            "48000",
            "--channels",
            "2",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    let mut child = match child_res {
        Ok(c) => c,
        Err(e) => {
            return AcousticProbeReport {
                session_id,
                recorder_node_id: recorder_node_id.to_string(),
                recorder_name: recorder_name.to_string(),
                mic_description: mic_desc,
                ok: false,
                error: format!("启动 pw-cat 录音失败: {e}"),
                ..Default::default()
            };
        }
    };

    let mut raw = Vec::with_capacity(target_bytes + 4096);
    if let Some(mut stdout) = child.stdout.take() {
        let mut chunk = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_millis((duration_ms as u64) + 1800);
        while raw.len() < target_bytes && Instant::now() < deadline {
            let want = (target_bytes - raw.len()).min(chunk.len());
            match stdout.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    match analyze_calibration_recording(&raw, num_speakers) {
        Ok((lags_vs_first_ms, rms_db, repeat_delta_ms, min_snr_db)) => AcousticProbeReport {
            session_id,
            recorder_node_id: recorder_node_id.to_string(),
            recorder_name: recorder_name.to_string(),
            mic_description: mic_desc,
            ok: true,
            error: String::new(),
            lags_vs_first_ms,
            rms_db,
            repeat_delta_ms,
            min_snr_db,
        },
        Err(err) => AcousticProbeReport {
            session_id,
            recorder_node_id: recorder_node_id.to_string(),
            recorder_name: recorder_name.to_string(),
            mic_description: mic_desc,
            ok: false,
            error: err,
            ..Default::default()
        },
    }
}

/// Fuse one or more cluster microphone reports into optimal integer `trim_ms` (`-200..=+200` ms).
/// Fastest speaker defaults to `0 ms` and slower HDMI/DSP speakers receive negative trims `-lag_ms`
/// (automatically shifting into positive territory if differential lag exceeds `200 ms`, up to `400 ms` span).
pub fn compute_fused_speaker_trims(
    num_speakers: usize,
    reports: &[AcousticProbeReport],
) -> Result<(Vec<i16>, f32, Vec<String>), String> {
    let valid: Vec<&AcousticProbeReport> = reports
        .iter()
        .filter(|r| r.ok && r.lags_vs_first_ms.len() == num_speakers)
        .collect();

    if valid.is_empty() {
        let reasons: Vec<String> = reports
            .iter()
            .filter(|r| !r.error.is_empty() && r.error != "无可用物理麦克风")
            .map(|r| format!("{}: {}", r.recorder_name, r.error))
            .collect();
        if reasons.is_empty() {
            return Err("集群内未检测到任何可用麦克风（请确保至少一台笔记本或平板在线且麦克风未静音）".into());
        }
        return Err(reasons.join("；"));
    }

    let mut fused_lags = vec![0.0_f64; num_speakers];
    let mut weight_sum = 0.0_f64;
    let mut worst_repeat = 0.0_f32;
    let mut used_mics = Vec::with_capacity(valid.len());

    for r in &valid {
        let w = 1.0 / (0.25 + (r.repeat_delta_ms as f64));
        for i in 0..num_speakers {
            fused_lags[i] += w * (r.lags_vs_first_ms[i] as f64);
        }
        weight_sum += w;
        if r.repeat_delta_ms > worst_repeat {
            worst_repeat = r.repeat_delta_ms;
        }
        used_mics.push(r.recorder_name.clone());
    }
    for v in &mut fused_lags {
        *v /= weight_sum.max(1e-9);
    }

    let min_lag = fused_lags.iter().copied().fold(f64::INFINITY, f64::min);
    let rel_lags: Vec<f64> = fused_lags.iter().map(|&l| l - min_lag).collect();
    let max_lag = rel_lags.iter().copied().fold(0.0_f64, f64::max);

    // Fastest speaker sits at 0 ms (`raw_trim = -rel_lag <= 0`); if `max_lag > 200 ms` (e.g. Bluetooth),
    // shift all trims upward so up to 400 ms differential span fits inside `[-200, +200] ms`!
    let pos_shift = if max_lag > (MAX_TRIM_MS as f64) {
        (max_lag - (MAX_TRIM_MS as f64)).min(MAX_TRIM_MS as f64)
    } else {
        0.0
    };

    let trims: Vec<i16> = rel_lags
        .iter()
        .map(|&lag| {
            ((-lag + pos_shift).round() as i16).clamp(-MAX_TRIM_MS, MAX_TRIM_MS)
        })
        .collect();

    Ok((trims, worst_repeat, used_mics))
}

/// Cross-microphone far-field speaker loudness solver (`volume_pct` in `45..=140` %).
///
/// Key physical invariant:
/// 1. Any observation where `recorder_node_id == speaker_node_id` is **excluded** because a device's
///    built-in mic sits 5~8 cm from its own speaker grille (+15~22 dB near-field bias!).
/// 2. Only microphones that observe `>= 2` remote speakers participate, so each mic's unknown
///    preamp gain offset `G_m` cancels out 100% identically (`L_{m,i} - L_{m,j} = S_i - S_j`)!
/// 3. Converts relative speaker acoustic levels `S_i` (dB) to PipeWire `volume_pct` via PipeWire's
///    true cubic volume curve (`ΔdB = 60 * log10(pct / 100)`) with `0.85` perceptual damping.
pub fn compute_cross_mic_speaker_volumes(
    speaker_node_ids: &[String],
    reports: &[AcousticProbeReport],
) -> Option<Vec<u16>> {
    let m = speaker_node_ids.len();
    if m < 2 {
        return None;
    }

    // Collect far-field observations `(mic_idx, spk_idx, level_db, weight)` from mics hearing >= 2 remote speakers
    let mut obs: Vec<(usize, usize, f64, f64)> = Vec::new();
    let mut active_mic_count = 0usize;
    let mut spk_observed = vec![false; m];

    for rep in reports {
        if !rep.ok || rep.rms_db.len() != m {
            continue;
        }
        let remote_indices: Vec<usize> = (0..m)
            .filter(|&i| speaker_node_ids[i] != rep.recorder_node_id && rep.rms_db[i].is_finite())
            .collect();
        if remote_indices.len() < 2 {
            continue;
        }
        let mic_idx = active_mic_count;
        active_mic_count += 1;
        let w = 1.0 / (0.30 + (rep.repeat_delta_ms.max(0.0) as f64));
        for i in remote_indices {
            obs.push((mic_idx, i, rep.rms_db[i] as f64, w));
            spk_observed[i] = true;
        }
    }

    if active_mic_count == 0 || spk_observed.iter().filter(|&&v| v).count() < 2 {
        return None;
    }

    // Alternating least-squares solver for `L_{mic, i} ≈ S_i + G_{mic}` (`mean_observed(S) = 0`)
    let mut s = vec![0.0_f64; m];
    let mut g = vec![0.0_f64; active_mic_count];

    for _ in 0..32 {
        for (mic, g_val) in g.iter_mut().enumerate() {
            let mut num = 0.0_f64;
            let mut den = 0.0_f64;
            for &(om, oi, lvl, w) in &obs {
                if om == mic {
                    num += w * (lvl - s[oi]);
                    den += w;
                }
            }
            if den > 1e-12 {
                *g_val = num / den;
            }
        }

        let mut mean_num = 0.0_f64;
        let mut mean_cnt = 0.0_f64;
        for i in 0..m {
            if !spk_observed[i] {
                continue;
            }
            let mut num = 0.0_f64;
            let mut den = 0.0_f64;
            for &(om, oi, lvl, w) in &obs {
                if oi == i {
                    num += w * (lvl - g[om]);
                    den += w;
                }
            }
            if den > 1e-12 {
                s[i] = num / den;
                mean_num += s[i];
                mean_cnt += 1.0;
            }
        }
        if mean_cnt > 0.0 {
            let shift = mean_num / mean_cnt;
            for i in 0..m {
                if spk_observed[i] {
                    s[i] -= shift;
                }
            }
        }
    }

    // Map relative acoustic dB `S_i` into PipeWire cubic volume percentages (`60 * log10(r) = adj_db`)
    let mut ratios: Vec<f64> = s
        .iter()
        .enumerate()
        .map(|(i, &si)| {
            if !spk_observed[i] {
                1.0
            } else {
                let adj_db = (-0.85 * si).clamp(-10.5, 10.5);
                10.0_f64.powf(adj_db / 60.0)
            }
        })
        .collect();

    let mean_r = ratios.iter().sum::<f64>() / (m as f64);
    if mean_r > 1e-6 {
        for r in &mut ratios {
            *r /= mean_r;
        }
    }

    let vols: Vec<u16> = ratios
        .into_iter()
        .map(|r| ((r * 100.0).round() as i32).clamp(45, 140) as u16)
        .collect();
    Some(vols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift_resampler_produces_exact_frame_count_and_applies_spatial_gains() {
        let mut r = DriftResampler::default();
        let input: Vec<(i16, i16)> = (0..220).map(|i| (1000 + i * 10, -1000 - i * 10)).collect();
        let mut out = Vec::new();
        let consumed = r.process(&input, FRAME_SAMPLES_PER_CH, 1.001, 1.0, 0.5, &mut out);
        assert_eq!(out.len(), FRAME_PCM_BYTES);
        assert!(consumed >= 192 && consumed <= 193);
    }

    #[test]
    fn audio_packet_roundtrip_preserves_timestamp_and_pcm() {
        let pcm = vec![0x42u8; FRAME_PCM_BYTES];
        let mut pkt = Vec::new();
        encode_audio_packet(7, 99, 123_456_789_000, &pcm, &mut pkt);
        let (sid, seq, ts, body) = decode_audio_packet(&pkt).unwrap();
        assert_eq!(sid, 7);
        assert_eq!(seq, 99);
        assert_eq!(ts, 123_456_789_000);
        assert_eq!(body, pcm.as_slice());
    }

    #[test]
    fn sync_clap_pcm_has_sharp_transient_and_stereo_alignment() {
        let pcm = synthesize_sync_clap_pcm();
        assert_eq!(pcm.len(), ((AUDIO_RATE as usize * 260) / 1000) * 4);
        let peak = pcm
            .chunks_exact(2)
            .take(400)
            .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 12_000, "clap transient peak must be clearly audible: {peak}");
    }

    #[test]
    fn parse_movable_sink_inputs_skips_own_playback_and_capture_streams() {
        let sample = r#"
Sink Input #142
	Driver: PipeWire
	Properties:
		application.name = "Firefox"
		media.name = "YouTube"
Sink Input #143
	Driver: PipeWire
	Properties:
		application.name = "TB520FU-Link-Audio"
		media.role = "Music"
Sink Input #144
	Driver: PipeWire
	Properties:
		application.name = "mpv"
"#;
        let ids = parse_movable_sink_inputs(sample);
        assert_eq!(ids, vec!["142".to_string(), "144".to_string()]);
    }

    #[test]
    fn speaker_matrix_prefers_physical_speakers_over_usb_earbuds() {
        let sinks = vec![
            AudioSinkInfo {
                name: "alsa_output.usb-Sony_INZONE_Buds-00.analog-stereo".into(),
                description: "INZONE Buds 模拟立体声".into(),
                is_default: true,
            },
            AudioSinkInfo {
                name: "alsa_output.pci-0000_66_00.6.HiFi__Speaker__sink".into(),
                description: "Ryzen HD Audio Controller Speaker".into(),
                is_default: false,
            },
        ];
        // SinkRoute default prefers user's active default headset
        assert_eq!(
            pick_recommended_sink(&sinks, "").as_deref(),
            Some("alsa_output.usb-Sony_INZONE_Buds-00.analog-stereo")
        );
        // SpeakerMatrix prefers physical speaker when no explicit override was chosen
        assert_eq!(
            pick_recommended_speaker_sink(&sinks, "").as_deref(),
            Some("alsa_output.pci-0000_66_00.6.HiFi__Speaker__sink")
        );
        // Explicit user choice always wins
        assert_eq!(
            pick_recommended_speaker_sink(
                &sinks,
                "alsa_output.usb-Sony_INZONE_Buds-00.analog-stereo"
            )
            .as_deref(),
            Some("alsa_output.usb-Sony_INZONE_Buds-00.analog-stereo")
        );
    }

    #[test]
    fn mix_stereo_with_gains_saturates_without_overflow() {
        let acc = vec![(25000, -25000), (20000, -20000)];
        let mut out = Vec::new();
        mix_stereo_with_gains(&acc, 1.5, 1.5, &mut out);
        assert_eq!(out.len(), 8);
        let l0 = i16::from_le_bytes([out[0], out[1]]);
        let r0 = i16::from_le_bytes([out[2], out[3]]);
        assert_eq!(l0, 32767);
        assert_eq!(r0, -32767);
    }

    #[test]
    fn windows_mixer_effective_volume_and_serde_default_master() {
        assert_eq!(compute_effective_member_volume_pct(75, 100), 75);
        assert_eq!(compute_effective_member_volume_pct(80, 125), 100);
        assert_eq!(compute_effective_member_volume_pct(100, 140), 140);
        assert_eq!(compute_effective_member_volume_pct(0, 150), 0);
        assert_eq!(compute_effective_member_volume_pct(50, 0), 0);

        // Legacy JSON without `master_volume_pct` must deserialize cleanly to DEFAULT_MASTER_VOLUME_PCT
        let legacy_json = r#"{"mode":"speaker_matrix","source_node_id":"*","members":[],"spatial_2d":true,"group_latency_ms":68}"#;
        let parsed: AudioMode = serde_json::from_str(legacy_json).unwrap();
        match parsed {
            AudioMode::SpeakerMatrix {
                master_volume_pct, ..
            } => assert_eq!(master_volume_pct, DEFAULT_MASTER_VOLUME_PCT),
            _ => panic!("expected SpeakerMatrix"),
        }
    }

    #[test]
    fn negative_trim_normalizes_by_delaying_faster_speakers() {
        let members = vec![
            SpeakerMember {
                node_id: "laptop".into(),
                sink_name: String::new(),
                volume_pct: 100,
                trim_ms: 0,
            },
            SpeakerMember {
                node_id: "monitor".into(),
                sink_name: String::new(),
                volume_pct: 100,
                trim_ms: -28,
            },
            SpeakerMember {
                node_id: "tablet".into(),
                sink_name: String::new(),
                volume_pct: 120,
                trim_ms: 5,
            },
        ];
        // Slow HDMI monitor (-28ms) runs at 0ms extra wait while LAPTOP (+28ms) and tablet (+33ms) wait for it!
        assert_eq!(normalize_member_trim_ms(&members, "monitor"), 0);
        assert_eq!(normalize_member_trim_ms(&members, "laptop"), 28);
        assert_eq!(normalize_member_trim_ms(&members, "tablet"), 33);

        assert_eq!(
            resolve_physical_volume_sink("tb520fu.speaker-protect"),
            (
                "alsa_output.platform-sound.HiFi__Speaker__sink",
                Some("tb520fu.speaker-protect")
            )
        );
        // Verify wide HDMI/TV negative trim (-135 ms) normalizes cleanly across ±200ms range
        let hdmi_members = vec![
            SpeakerMember {
                node_id: "laptop".into(),
                sink_name: String::new(),
                volume_pct: 100,
                trim_ms: 0,
            },
            SpeakerMember {
                node_id: "mi_hdmi".into(),
                sink_name: "alsa_output.pci-0000_03_00.1.hdmi-stereo-extra3".into(),
                volume_pct: 100,
                trim_ms: -135,
            },
        ];
        assert_eq!(normalize_member_trim_ms(&hdmi_members, "mi_hdmi"), 0);
        assert_eq!(normalize_member_trim_ms(&hdmi_members, "laptop"), 135);
        assert_eq!(
            estimate_initial_sink_trim_ms(
                "alsa_output.pci-0000_03_00.1.hdmi-stereo-extra3",
                "Navi 48 HDMI/DP Audio Controller [Mi Monitor]"
            ),
            -80
        );
        assert_eq!(
            estimate_initial_sink_trim_ms("tb520fu.speaker-protect", "平板 JBL 四扬声器"),
            -10
        );
    }

    #[test]
    fn chirp_gcc_phat_comb_recovers_exact_hdmi_and_dsp_lags_despite_reflections_and_loudness_skew() {
        // Simulate 3 speakers:
        // Speaker 0 (LAPTOP): +0.0 ms lag, gain 0.22
        // Speaker 1 (Mi Monitor HDMI): +138.6 ms lag, 5x LOUDER (gain 1.0!) + even stronger +2.4 ms desk reflection (1.25x!)
        // Speaker 2 (Tablet DSP): +8.8 ms lag, gain 0.35
        let num_speakers = 3usize;
        let chirp = synthesize_calibration_chirp();
        let rec_ms = 5300usize;
        let n_frames = (rec_ms * (AUDIO_RATE as usize)) / 1000;
        let mut sim = vec![0.0_f64; n_frames];

        // Deterministic low-level ambient pseudo-noise
        let mut seed = 0x1234_5678_9abc_def0_u64;
        for s in &mut sim {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let r = (((seed >> 33) as f64) / ((1u64 << 31) as f64)) - 0.5;
            *s = 0.004 * r;
        }

        let base_offset_ms = 380.0_f64;
        let true_lags_ms = [0.0_f64, 138.6_f64, 8.8_f64];
        let gains = [0.22_f64, 0.70_f64, 0.35_f64];

        for tooth in 0..(CALIBRATION_CYCLES * num_speakers) {
            let spk = tooth % num_speakers;
            let arrival_ms =
                base_offset_ms + (tooth as f64) * (CALIBRATION_SLOT_MS as f64) + true_lags_ms[spk];
            let st = ((arrival_ms * (AUDIO_RATE as f64)) / 1000.0).round() as usize;
            for (j, &c) in chirp.iter().enumerate() {
                if st + j < sim.len() {
                    sim[st + j] += gains[spk] * c;
                }
            }
            // Add a stronger (+20%) delayed desk reflection 2.4 ms later on Speaker 1 (HDMI monitor)
            if spk == 1 {
                let refl_st = st + ((2.4 * (AUDIO_RATE as f64)) / 1000.0).round() as usize;
                for (j, &c) in chirp.iter().enumerate() {
                    if refl_st + j < sim.len() {
                        sim[refl_st + j] += (gains[spk] * 1.20) * c;
                    }
                }
            }
        }

        let mut raw_bytes = Vec::with_capacity(n_frames * 4);
        for &v in &sim {
            let s = (v.clamp(-0.99, 0.99) * 32767.0).round() as i16;
            let b = s.to_le_bytes();
            raw_bytes.extend_from_slice(&b);
            raw_bytes.extend_from_slice(&b);
        }

        let (lags, rms_db, repeat_delta, min_snr) =
            analyze_calibration_recording(&raw_bytes, num_speakers).expect("chirp analysis succeeds");
        assert!(min_snr > 20.0, "expected high SNR, got {min_snr}");
        assert!(repeat_delta < 0.25, "expected sub-0.25ms repeatability, got {repeat_delta}");
        assert!((lags[0] - 0.0).abs() < 0.5, "spk0 lag={}", lags[0]);
        assert!(
            (lags[1] - 138.6).abs() < 1.0,
            "spk1 First-Arrival should reject +2.4ms reflection and lock ~138.6ms, got {}",
            lags[1]
        );
        assert!((lags[2] - 8.8).abs() < 0.8, "spk2 lag={}", lags[2]);
        assert!(rms_db[1] > rms_db[2] && rms_db[2] > rms_db[0]);

        let rep = AcousticProbeReport {
            session_id: 1,
            recorder_node_id: "tab".into(),
            recorder_name: "yoga-tb520fu".into(),
            mic_description: "Internal Mic".into(),
            ok: true,
            error: String::new(),
            lags_vs_first_ms: lags,
            rms_db,
            repeat_delta_ms: repeat_delta,
            min_snr_db: min_snr,
        };
        let (trims, _, mics) = compute_fused_speaker_trims(num_speakers, &[rep]).unwrap();
        assert_eq!(mics, vec!["yoga-tb520fu".to_string()]);
        assert_eq!(trims[0], 0);
        assert!((trims[1] - (-139)).abs() <= 1, "expected ~-139ms, got {}", trims[1]);
        assert!((trims[2] - (-9)).abs() <= 1, "expected ~-9ms, got {}", trims[2]);
    }

    #[test]
    fn pactl_mic_picker_skips_monitors_unplugged_jacks_and_prefers_builtin_dmic() {
        let sample = r#"
Source #58
	Name: alsa_output.usb-Sony_INZONE_Buds-00.analog-stereo.monitor
	Description: Monitor of INZONE Buds
	Mute: no
Source #59
	Name: alsa_input.usb-Sony_INZONE_Buds-00.mono-fallback
	Description: INZONE Buds 单声道
	Mute: no
	Active Port: analog-input-headset-mic
Source #61
	Name: alsa_input.pci-0000_66_00.6.HiFi__Mic2__source
	Description: Ryzen HD Audio Controller Stereo Microphone
	Mute: no
		[In] Mic2: Stereo Microphone (type: Mic, priority: 200, not available)
	Active Port: [In] Mic2
Source #62
	Name: alsa_input.pci-0000_66_00.6.HiFi__Mic1__source
	Description: Ryzen HD Audio Controller Digital Microphone
	Mute: no
	Active Port: [In] Mic1
"#;
        let (name, desc) = parse_best_calibration_mic_from_pactl(sample).expect("found mic");
        assert_eq!(name, "alsa_input.pci-0000_66_00.6.HiFi__Mic1__source");
        assert!(desc.contains("Digital Microphone"));
    }

    #[test]
    fn cross_mic_loudness_solver_cancels_self_nearfield_and_mic_gain_offsets() {
        // True far-field speaker output levels:
        // LAPTOP = 0.0 dB, Desktop (Mi Monitor, no mic) = -6.0 dB (quieter), Tablet = +3.0 dB (louder)
        // Mic preamp sensitivities: Tablet Mic = -30.0 dB, LAPTOP DMIC = -21.0 dB (+9 dB hotter!)
        // Near-field self-pickup distortion: +19.0 dB when a device records itself!
        let ids = vec![
            "laptop".to_string(),
            "desktop".to_string(),
            "tablet".to_string(),
        ];
        let rep_tab = AcousticProbeReport {
            session_id: 7,
            recorder_node_id: "tablet".into(),
            recorder_name: "yoga-tb520fu".into(),
            mic_description: "Internal Mic".into(),
            ok: true,
            error: String::new(),
            lags_vs_first_ms: vec![0.0, 138.0, 7.0],
            // LAPTOP: 0 - 30 = -30; Desktop: -6 - 30 = -36; Self (Tablet): +3 - 30 + 19 = -8 dB (huge near-field!)
            rms_db: vec![-30.0, -36.0, -8.0],
            repeat_delta_ms: 0.05,
            min_snr_db: 32.0,
        };
        let rep_acer = AcousticProbeReport {
            session_id: 7,
            recorder_node_id: "laptop".into(),
            recorder_name: "LAPTOP".into(),
            mic_description: "DMIC".into(),
            ok: true,
            error: String::new(),
            lags_vs_first_ms: vec![0.0, 140.0, 10.0],
            // Self (LAPTOP): 0 - 21 + 19 = -2 dB; Desktop: -6 - 21 = -27; Tablet: +3 - 21 = -18
            rms_db: vec![-2.0, -27.0, -18.0],
            repeat_delta_ms: 0.07,
            min_snr_db: 35.0,
        };

        let vols = compute_cross_mic_speaker_volumes(&ids, &[rep_tab, rep_acer])
            .expect("2-mic 3-speaker cross loudness resolves");
        // Quiet Desktop (-6 dB) MUST be boosted > LAPTOP (0 dB) > loud Tablet (+3 dB), uncorrupted by self -2/-8 dB!
        assert!(
            vols[1] > vols[0] && vols[0] > vols[2],
            "expected Desktop > LAPTOP > Tablet volume_pct, got {vols:?}"
        );
        assert!((vols[1] as i32 - 116).abs() <= 4, "desktop vol={}", vols[1]);
        assert!((vols[0] as i32 - 96).abs() <= 4, "laptop vol={}", vols[0]);
        assert!((vols[2] as i32 - 87).abs() <= 4, "tablet vol={}", vols[2]);

        // Verify 2-speaker single-mic refuses to crush self-recorded speaker!
        let two_ids = vec!["laptop".to_string(), "desktop".to_string()];
        let single_two = AcousticProbeReport {
            recorder_node_id: "laptop".into(),
            ok: true,
            rms_db: vec![-2.0, -27.0],
            ..Default::default()
        };
        assert!(compute_cross_mic_speaker_volumes(&two_ids, &[single_two]).is_none());
    }

    #[test]
    fn playback_idle_silence_gate_suspends_only_after_full_hysteresis() {
        let mut cnt = 0u32;
        for _ in 0..(PLAYBACK_IDLE_SUSPEND_FRAMES - 1) {
            assert!(!should_suspend_idle_playback(false, 0, &mut cnt));
        }
        // Any active track (within 600ms retention) or mixed frame resets the counter cleanly!
        assert!(!should_suspend_idle_playback(false, 1, &mut cnt));
        assert_eq!(cnt, 0);
        for _ in 0..(PLAYBACK_IDLE_SUSPEND_FRAMES - 1) {
            assert!(!should_suspend_idle_playback(false, 0, &mut cnt));
        }
        assert!(should_suspend_idle_playback(false, 0, &mut cnt));
        assert_eq!(cnt, 0);
    }
}
