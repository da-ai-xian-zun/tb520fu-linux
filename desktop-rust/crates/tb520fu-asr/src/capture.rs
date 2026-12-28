// SPDX-License-Identifier: MIT
//! Live audio capture sources (`mic` and `system` pre-speaker-protect monitor) via PipeWire.

use std::fmt;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde::{Deserialize, Serialize};

pub const CAPTURE_SAMPLE_RATE: u32 = 16_000;
pub const CAPTURE_CHANNELS: u16 = 1;
pub const SPEAKER_PROTECT_NODE: &str = "tb520fu.speaker-protect";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioSource {
    Mic,
    System,
}

impl AudioSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }
}

impl fmt::Display for AudioSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved PipeWire monitor target for `AudioSource::System`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemCaptureTarget {
    /// Default output is built-in speakers protected by `tb520fu.speaker-protect`:
    /// capture the monitor of `tb520fu.speaker-protect` (unfiltered full-band input
    /// before the 200 Hz 2nd-order Butterworth high-pass filter).
    PreSpeakerProtect,
    /// Default output is an external sink (Bluetooth / USB-C DAC) bypassing speaker-protect:
    /// capture the active default sink's monitor.
    DefaultSinkMonitor {
        sink_id: Option<u32>,
        sink_name: String,
    },
}

/// Inspects `wpctl status` (and optional `pactl get-default-sink` node name) to select the
/// pre-filter monitor when built-in speakers are active, or the external sink monitor otherwise.
pub fn resolve_system_capture_target(
    wpctl_raw: &str,
    pactl_default_sink: Option<&str>,
) -> SystemCaptureTarget {
    let mut in_audio = false;
    let mut in_sinks = false;
    let mut in_filters = false;
    let mut default_sink: Option<(u32, String)> = None;
    let mut has_speaker_protect = false;

    for line in wpctl_raw.lines() {
        let trimmed = line.trim();
        if trimmed == "Audio" {
            in_audio = true;
            in_sinks = false;
            in_filters = false;
            continue;
        }
        if trimmed == "Video" || trimmed == "Settings" {
            in_audio = false;
            continue;
        }
        if !in_audio {
            continue;
        }
        if trimmed.contains("Sinks:") {
            in_sinks = true;
            in_filters = false;
            continue;
        }
        if trimmed.contains("Filters:") {
            in_sinks = false;
            in_filters = true;
            continue;
        }
        if trimmed.contains("Sources:")
            || trimmed.contains("Streams:")
            || trimmed.contains("Devices:")
            || trimmed.contains("Sink endpoints:")
            || trimmed.contains("Source endpoints:")
        {
            in_sinks = false;
            in_filters = false;
            continue;
        }

        if in_filters && trimmed.contains(SPEAKER_PROTECT_NODE) {
            has_speaker_protect = true;
            continue;
        }
        if in_sinks {
            let body = line
                .trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
                })
                .trim();
            if let Some(rest) = body.strip_prefix('*') {
                if let Some((id_str, after_dot)) = rest.trim_start().split_once('.') {
                    if let Ok(id) = id_str.trim().parse::<u32>() {
                        let name = after_dot
                            .split('[')
                            .next()
                            .unwrap_or(after_dot)
                            .trim()
                            .to_string();
                        default_sink = Some((id, name));
                    }
                }
            }
        }
    }

    let pactl_is_builtin = pactl_default_sink.is_some_and(|s| {
        let sl = s.trim().to_ascii_lowercase();
        sl.contains("hifi__speaker__sink")
            || sl.contains(SPEAKER_PROTECT_NODE)
            || sl.contains("tb520fu_link_matrix")
    });

    if let Some((sink_id, sink_name)) = default_sink {
        let nl = sink_name.to_ascii_lowercase();
        let is_builtin = (nl.contains("built-in") && nl.contains("speaker"))
            || nl.contains(SPEAKER_PROTECT_NODE)
            || nl.contains("tb520fu_link_matrix")
            || pactl_is_builtin;
        if is_builtin && has_speaker_protect {
            return SystemCaptureTarget::PreSpeakerProtect;
        }
        return SystemCaptureTarget::DefaultSinkMonitor {
            sink_id: Some(sink_id),
            sink_name,
        };
    }

    if has_speaker_protect || pactl_is_builtin {
        SystemCaptureTarget::PreSpeakerProtect
    } else {
        SystemCaptureTarget::DefaultSinkMonitor {
            sink_id: None,
            sink_name: String::new(),
        }
    }
}

/// Active PCM s16le capture stream; dropping `CaptureStream` immediately terminates capture.
pub struct CaptureStream {
    pub reader: Box<dyn Read + Send>,
    pub sample_rate: u32,
    pub channels: u16,
    _guard: Box<dyn Send>,
}

impl CaptureStream {
    pub fn new(reader: Box<dyn Read + Send>, sample_rate: u32, channels: u16, guard: Box<dyn Send>) -> Self {
        Self { reader, sample_rate, channels, _guard: guard }
    }
}

pub trait AudioCaptureProvider: Send + Sync {
    fn open_source(&self, source: AudioSource) -> Result<CaptureStream, String>;
}

struct ChildKillGuard(Child);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Production PipeWire capture backend using `pw-record` (with `parec` fallback).
#[derive(Debug, Default, Clone, Copy)]
pub struct PipeWireSubprocessCapture;

fn has_executable(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| Path::new(&dir).join(name).is_file())
        })
        .unwrap_or(false)
}

fn query_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn build_pw_record_args(source: AudioSource, sys_target: &SystemCaptureTarget) -> Vec<String> {
    let mut args = vec![
        "--raw".into(),
        "--format".into(),
        "s16".into(),
        "--rate".into(),
        CAPTURE_SAMPLE_RATE.to_string(),
        "--channels".into(),
        CAPTURE_CHANNELS.to_string(),
        "--latency".into(),
        "50ms".into(),
    ];
    if source == AudioSource::System {
        args.push("-P".into());
        args.push("{ stream.capture.sink = true node.passive = true }".into());
        match sys_target {
            SystemCaptureTarget::PreSpeakerProtect => {
                args.push("--target".into());
                args.push(SPEAKER_PROTECT_NODE.into());
            }
            SystemCaptureTarget::DefaultSinkMonitor {
                sink_id: Some(id), ..
            } => {
                args.push("--target".into());
                args.push(id.to_string());
            }
            SystemCaptureTarget::DefaultSinkMonitor { sink_id: None, .. } => {}
        }
    }
    args.push("-".into());
    args
}

fn build_parec_args(source: AudioSource, sys_target: &SystemCaptureTarget) -> Vec<String> {
    let dev = match source {
        AudioSource::Mic => "@DEFAULT_SOURCE@".to_string(),
        AudioSource::System => match sys_target {
            SystemCaptureTarget::PreSpeakerProtect => {
                format!("{SPEAKER_PROTECT_NODE}.monitor")
            }
            SystemCaptureTarget::DefaultSinkMonitor { .. } => "@DEFAULT_MONITOR@".to_string(),
        },
    };
    vec![
        "--raw".into(),
        "--format=s16le".into(),
        format!("--rate={CAPTURE_SAMPLE_RATE}"),
        format!("--channels={CAPTURE_CHANNELS}"),
        "--latency-msec=50".into(),
        format!("--device={dev}"),
    ]
}

fn spawn_pcm_child(program: &str, args: &[String]) -> Result<CaptureStream, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{program} stdout pipe missing"))?;
    // Expand kernel pipe buffer to 256 KiB (~8.2s of 16 kHz mono s16le) so cold-start ONNX
    // loading (~2.3s) never stalls `pw-record` or drops the user's opening words.
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 262_144);
        }
    }
    Ok(CaptureStream {
        reader: Box::new(stdout),
        sample_rate: CAPTURE_SAMPLE_RATE,
        channels: CAPTURE_CHANNELS,
        _guard: Box::new(ChildKillGuard(child)),
    })
}

impl AudioCaptureProvider for PipeWireSubprocessCapture {
    fn open_source(&self, source: AudioSource) -> Result<CaptureStream, String> {
        let sys_target = if source == AudioSource::System {
            let wpctl = query_cmd_stdout("wpctl", &["status"]).unwrap_or_default();
            let pactl_def = query_cmd_stdout("pactl", &["get-default-sink"]);
            resolve_system_capture_target(&wpctl, pactl_def.as_deref())
        } else {
            SystemCaptureTarget::PreSpeakerProtect
        };

        if has_executable("pw-record") {
            let args = build_pw_record_args(source, &sys_target);
            return spawn_pcm_child("pw-record", &args);
        }
        if has_executable("parec") {
            let args = build_parec_args(source, &sys_target);
            return spawn_pcm_child("parec", &args);
        }
        Err("neither pw-record nor parec found in PATH".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_TABLET_WPCTL: &str = "\
PipeWire 'pipewire-0' [1.6.9, debian@yoga-tb520fu, cookie:668422150]
Audio
 ├─ Devices:
 │      50. Built-in Audio                      [alsa]
 ├─ Sinks:
 │  *   54. Built-in Audio Speakers             [vol: 0.62 MUTED]
 ├─ Sources:
 │  *   55. Built-in Audio Internal Microphones [vol: 1.00]
 ├─ Filters:
 │    - filter-chain-1242-8
 │      36. tb520fu.speaker-protect                                      [Audio/Sink]
 │      37. tb520fu.speaker-protect.out                                  [Stream/Output/Audio]
 └─ Streams:
Video
 ├─ Sources:
 │  *   94. 前置摄像头
";

    #[test]
    fn system_source_targets_pre_speaker_protect_on_builtin_speakers() {
        let target = resolve_system_capture_target(REAL_TABLET_WPCTL, None);
        assert_eq!(target, SystemCaptureTarget::PreSpeakerProtect);

        let pw_args = build_pw_record_args(AudioSource::System, &target);
        assert!(pw_args.windows(2).any(|w| w == ["--target", "tb520fu.speaker-protect"]));
        assert!(pw_args
            .windows(2)
            .any(|w| w[0] == "-P" && w[1].contains("stream.capture.sink") && w[1].contains("node.passive")));

        let pa_args = build_parec_args(AudioSource::System, &target);
        assert!(pa_args.iter().any(|a| a == "--device=tb520fu.speaker-protect.monitor"));
    }

    #[test]
    fn system_source_switches_to_external_sink_monitor_on_bluetooth_or_usb() {
        let bt_wpctl = "\
Audio
 ├─ Sinks:
 │      54. Built-in Audio Speakers             [vol: 0.62]
 │  *   72. Bose QC45                           [vol: 0.45]
 ├─ Filters:
 │      36. tb520fu.speaker-protect                                      [Audio/Sink]
";
        let target = resolve_system_capture_target(bt_wpctl, Some("bluez_output.AA_BB.1"));
        assert_eq!(
            target,
            SystemCaptureTarget::DefaultSinkMonitor {
                sink_id: Some(72),
                sink_name: "Bose QC45".into(),
            }
        );
        let pw_args = build_pw_record_args(AudioSource::System, &target);
        assert!(pw_args.windows(2).any(|w| w == ["--target", "72"]));
    }

    #[test]
    fn system_source_targets_pre_speaker_protect_when_p2p_link_matrix_is_default() {
        let matrix_wpctl = "\
Audio
 ├─ Sinks:
 │      51. Built-in Audio Speakers             [vol: 0.28]
 │  *  109. tb520fu_link_matrix Audio/Sink sink [vol: 1.00]
 ├─ Filters:
 │      41. tb520fu.speaker-protect                                      [Audio/Sink]
";
        let target = resolve_system_capture_target(matrix_wpctl, Some("tb520fu_link_matrix"));
        assert_eq!(target, SystemCaptureTarget::PreSpeakerProtect);
    }
}
