// SPDX-License-Identifier: MIT
use std::fs;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioNode {
    pub id: u32,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultAudioLevels {
    pub out_vol_pct: Option<u8>,
    pub out_muted: Option<bool>,
    pub mic_vol_pct: Option<u8>,
    pub mic_muted: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct AudioState {
    pub out_vol_pct: u8,
    pub out_muted: bool,
    pub mic_vol_pct: u8,
    pub mic_muted: bool,
    pub sinks: Vec<AudioNode>,
    pub sources: Vec<AudioNode>,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            out_vol_pct: 55,
            out_muted: false,
            mic_vol_pct: 80,
            mic_muted: false,
            sinks: Vec::new(),
            sources: Vec::new(),
        }
    }
}

pub fn parse_wpctl_volume(raw: &str) -> Option<(u8, bool)> {
    // Example: "Volume: 0.60" or "Volume: 0.45 [MUTED]"
    let mut parts = raw.split_whitespace();
    if parts.next()? != "Volume:" {
        return None;
    }
    let val_str = parts.next()?;
    let v: f32 = val_str.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let muted = parts.any(|p| p.contains("MUTED"));
    let pct = (v * 100.0).round().clamp(0.0, 100.0) as u8;
    Some((pct, muted))
}

/// Match hardware/master sink, source, and server events from `pactl subscribe` while ignoring
/// high-frequency per-stream `sink-input` / `source-output` / `client` playback churn.
pub fn is_relevant_pactl_event(line: &str) -> bool {
    line.contains("on sink ") || line.contains("on source ") || line.contains("on server ")
}

/// Map a Pogo LED class name to the LED state implied by PipeWire mute flags.
pub fn pogo_led_target(name: &str, sink_muted: bool, source_muted: bool) -> Option<bool> {
    if name.ends_with("::mute") {
        Some(sink_muted)
    } else if name.ends_with("::misc") || name.ends_with("::micmute") {
        Some(source_muted)
    } else {
        None
    }
}

/// Synchronize the Lenovo Yoga Tab Pogo Keyboard mute (`::mute`) and mic-mute (`::misc`/`::micmute`) LEDs.
pub fn sync_pogo_keyboard_leds(sink_muted: bool, source_muted: bool) {
    let Ok(entries) = fs::read_dir("/sys/class/leds") else {
        return;
    };
    for e in entries.flatten() {
        let dir_name = e.file_name();
        let name = dir_name.to_string_lossy();
        let target = pogo_led_target(&name, sink_muted, source_muted);
        let Some(on) = target else { continue };
        let dev_name = fs::read_to_string(e.path().join("device/name")).unwrap_or_default();
        if dev_name.trim() != "Lenovo Keyboard Pack For Yoga Tab" {
            continue;
        }
        let want = if on { "1" } else { "0" };
        let bpath = e.path().join("brightness");
        if fs::read_to_string(&bpath)
            .map(|s| s.trim() == want)
            .unwrap_or(false)
        {
            continue;
        }
        let _ = fs::write(&bpath, format!("{want}\n"));
    }
}

/// Parses `wpctl status` strictly inside the `Audio -> Sinks` and `Audio -> Sources` trees,
/// stopping before `Filters` / `Streams` / `Video` so internal speaker-protection filter nodes
/// (`tb520fu.speaker-protect`) are never exposed as selectable user outputs.
pub fn parse_wpctl_status_nodes(raw: &str) -> (Vec<AudioNode>, Vec<AudioNode>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sec {
        None,
        Sinks,
        Sources,
    }

    let mut in_audio = false;
    let mut sec = Sec::None;
    let mut sinks = Vec::new();
    let mut sources = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "Audio" {
            in_audio = true;
            sec = Sec::None;
            continue;
        }
        if trimmed == "Video" || trimmed == "Settings" {
            in_audio = false;
            sec = Sec::None;
            continue;
        }
        if !in_audio {
            continue;
        }
        if trimmed.contains("Sinks:") {
            sec = Sec::Sinks;
            continue;
        }
        if trimmed.contains("Sources:") {
            sec = Sec::Sources;
            continue;
        }
        if trimmed.contains("Filters:")
            || trimmed.contains("Streams:")
            || trimmed.contains("Devices:")
            || trimmed.contains("Sink endpoints:")
            || trimmed.contains("Source endpoints:")
        {
            sec = Sec::None;
            continue;
        }
        if sec == Sec::None {
            continue;
        }

        // Strip box-drawing prefixes: "│  *   54. Built-in Audio Speakers             [vol: 0.60]"
        let body = line
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
            })
            .trim();
        if body.is_empty() {
            continue;
        }
        let (is_default, rest) = if let Some(r) = body.strip_prefix('*') {
            (true, r.trim_start())
        } else {
            (false, body)
        };
        let Some((id_part, after_dot)) = rest.split_once('.') else {
            continue;
        };
        let Ok(id) = id_part.trim().parse::<u32>() else {
            continue;
        };
        let name_part = match after_dot.rfind('[') {
            Some(idx) => &after_dot[..idx],
            None => after_dot,
        };
        let name = name_part.trim().to_string();
        if name.is_empty()
            || name.contains("speaker-protect")
            || name.contains("dolby-frontend")
        {
            continue;
        }
        let node = AudioNode {
            id,
            name,
            is_default,
        };
        match sec {
            Sec::Sinks => sinks.push(node),
            Sec::Sources => sources.push(node),
            Sec::None => {}
        }
    }

    (sinks, sources)
}

/// Check whether WirePlumber's persisted `default-nodes` state text pins a smart-filter virtual
/// sink (`tb520fu.speaker-protect` or `tb520fu.dolby-frontend`) as `default.configured.audio.sink`,
/// which would decouple `@DEFAULT_AUDIO_SINK@` volume from `alsa_output.platform-sound.HiFi__Speaker__sink`.
pub fn wireplumber_default_nodes_pins_smart_filter(state_text: &str) -> bool {
    state_text.lines().any(|line| {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("default.configured.audio.sink=") {
            let v = val.trim();
            v == "tb520fu.speaker-protect" || v == "tb520fu.dolby-frontend"
        } else {
            false
        }
    })
}

/// Zero-subprocess fast check on `~/.local/state/wireplumber/default-nodes`: if a smart-filter
/// node was accidentally persisted as `default.configured.audio.sink`, restore it to unity/unmuted
/// and clear the override (`wpctl clear-default 0`) so `@DEFAULT_AUDIO_SINK@` snaps back to the
/// physical speaker (or active BT/USB-C) sink while smart filters remain in series at unity.
pub fn heal_smart_filter_default_sink_if_needed() {
    let state_base = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state"))
        });
    let Some(base) = state_base else { return };
    let path = base.join("wireplumber/default-nodes");
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    if !wireplumber_default_nodes_pins_smart_filter(&raw) {
        return;
    }
    let _ = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "0"])
        .status();
    let _ = Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", "100%"])
        .status();
    let _ = Command::new("wpctl").args(["clear-default", "0"]).status();
}

fn read_wpctl_vol(target: &str) -> Option<(u8, bool)> {
    if target == "@DEFAULT_AUDIO_SINK@" {
        heal_smart_filter_default_sink_if_needed();
    }
    let out = Command::new("wpctl")
        .args(["get-volume", target])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))
}

async fn read_wpctl_vol_async(target: &str) -> Option<(u8, bool)> {
    if target == "@DEFAULT_AUDIO_SINK@" {
        heal_smart_filter_default_sink_if_needed();
    }
    let out = tokio::process::Command::new("wpctl")
        .args(["get-volume", target])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))
}

/// Synchronously read default sink & source volumes + mute flags via `wpctl`.
pub fn read_default_levels() -> DefaultAudioLevels {
    let sink = read_wpctl_vol("@DEFAULT_AUDIO_SINK@");
    let src = read_wpctl_vol("@DEFAULT_AUDIO_SOURCE@");
    DefaultAudioLevels {
        out_vol_pct: sink.map(|(p, _)| p),
        out_muted: sink.map(|(_, m)| m),
        mic_vol_pct: src.map(|(p, _)| p),
        mic_muted: src.map(|(_, m)| m),
    }
}

/// Asynchronously read default sink & source volumes + mute flags via `wpctl`.
pub async fn read_default_levels_async() -> DefaultAudioLevels {
    let (sink, src) = tokio::join!(
        read_wpctl_vol_async("@DEFAULT_AUDIO_SINK@"),
        read_wpctl_vol_async("@DEFAULT_AUDIO_SOURCE@"),
    );
    DefaultAudioLevels {
        out_vol_pct: sink.map(|(p, _)| p),
        out_muted: sink.map(|(_, m)| m),
        mic_vol_pct: src.map(|(p, _)| p),
        mic_muted: src.map(|(_, m)| m),
    }
}

pub fn get_audio_state() -> AudioState {
    let levels = read_default_levels();
    let (sinks, sources) = Command::new("wpctl")
        .arg("status")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_wpctl_status_nodes(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();

    AudioState {
        out_vol_pct: levels.out_vol_pct.unwrap_or(55),
        out_muted: levels.out_muted.unwrap_or(false),
        mic_vol_pct: levels.mic_vol_pct.unwrap_or(80),
        mic_muted: levels.mic_muted.unwrap_or(false),
        sinks,
        sources,
    }
}

pub fn set_output_volume(pct: u8) {
    heal_smart_filter_default_sink_if_needed();
    let p = pct.min(100);
    let _ = Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{p}%")])
        .status();
    if p > 0 {
        let _ = Command::new("wpctl")
            .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "0"])
            .status();
    }
}

pub fn set_output_volume_raw(pct: u8) {
    heal_smart_filter_default_sink_if_needed();
    let p = pct.min(100);
    let _ = Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{p}%")])
        .status();
}

pub async fn set_output_volume_raw_async(pct: u8) {
    heal_smart_filter_default_sink_if_needed();
    let p = pct.min(100);
    let _ = tokio::process::Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{p}%")])
        .status()
        .await;
}

pub fn set_output_mute(muted: bool) {
    let _ = Command::new("wpctl")
        .args([
            "set-mute",
            "@DEFAULT_AUDIO_SINK@",
            if muted { "1" } else { "0" },
        ])
        .status();
    let mic_muted = read_wpctl_vol("@DEFAULT_AUDIO_SOURCE@")
        .map(|(_, m)| m)
        .unwrap_or(false);
    sync_pogo_keyboard_leds(muted, mic_muted);
}

pub fn toggle_output_mute() {
    let _ = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
        .status();
    let mic_muted = read_wpctl_vol("@DEFAULT_AUDIO_SOURCE@")
        .map(|(_, m)| m)
        .unwrap_or(false);
    if let Some((_, sink_muted)) = read_wpctl_vol("@DEFAULT_AUDIO_SINK@") {
        sync_pogo_keyboard_leds(sink_muted, mic_muted);
    }
}

pub async fn toggle_output_mute_async() {
    let _ = tokio::process::Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
        .status()
        .await;
    let levels = read_default_levels_async().await;
    if let (Some(sink), Some(src)) = (levels.out_muted, levels.mic_muted) {
        sync_pogo_keyboard_leds(sink, src);
    }
}

pub fn set_mic_volume(pct: u8) {
    let p = pct.min(100);
    let _ = Command::new("wpctl")
        .args(["set-volume", "@DEFAULT_AUDIO_SOURCE@", &format!("{p}%")])
        .status();
}

pub fn set_mic_mute(muted: bool) {
    let _ = Command::new("wpctl")
        .args([
            "set-mute",
            "@DEFAULT_AUDIO_SOURCE@",
            if muted { "1" } else { "0" },
        ])
        .status();
    let out_muted = read_wpctl_vol("@DEFAULT_AUDIO_SINK@")
        .map(|(_, m)| m)
        .unwrap_or(false);
    sync_pogo_keyboard_leds(out_muted, muted);
}

pub fn toggle_mic_mute() {
    let _ = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
        .status();
    let out_muted = read_wpctl_vol("@DEFAULT_AUDIO_SINK@")
        .map(|(_, m)| m)
        .unwrap_or(false);
    if let Some((_, mic_muted)) = read_wpctl_vol("@DEFAULT_AUDIO_SOURCE@") {
        sync_pogo_keyboard_leds(out_muted, mic_muted);
    }
}

pub async fn toggle_mic_mute_async() {
    let _ = tokio::process::Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"])
        .status()
        .await;
    let levels = read_default_levels_async().await;
    if let (Some(sink), Some(src)) = (levels.out_muted, levels.mic_muted) {
        sync_pogo_keyboard_leds(sink, src);
    }
}

pub fn set_default_node(id: u32) {
    let _ = Command::new("wpctl")
        .args(["set-default", &id.to_string()])
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pogo_keyboard_led_names_map_to_pipewire_mute_states() {
        assert_eq!(pogo_led_target("input3::misc", false, true), Some(true));
        assert_eq!(pogo_led_target("input3::micmute", false, false), Some(false));
        assert_eq!(pogo_led_target("input3::mute", true, false), Some(true));
        assert_eq!(pogo_led_target("input3::capslock", true, true), None);
        assert_eq!(pogo_led_target("input3::misc", true, false), Some(false));
    }

    #[test]
    fn parses_wpctl_sinks_and_sources_while_ignoring_speaker_protect_filter() {
        let sample = r#"
Audio
 ├─ Devices:
 │      50. Built-in Audio                      [alsa]
 │
 ├─ Sinks:
 │  *   54. Built-in Audio Speakers             [vol: 0.60]
 │      79. INZONE Buds                         [vol: 0.45]
 │
 ├─ Sources:
 │  *   55. Built-in Audio Internal Microphones [vol: 1.00]
 │
 ├─ Filters:
 │    - filter-chain-950-8
 │      42. tb520fu.speaker-protect                                      [Audio/Sink]
 └─ Streams:
Video
"#;
        let (sinks, sources) = parse_wpctl_status_nodes(sample);
        assert_eq!(sinks.len(), 2);
        assert_eq!(
            sinks[0],
            AudioNode {
                id: 54,
                name: "Built-in Audio Speakers".into(),
                is_default: true
            }
        );
        assert_eq!(
            sinks[1],
            AudioNode {
                id: 79,
                name: "INZONE Buds".into(),
                is_default: false
            }
        );
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, 55);
        assert_eq!(parse_wpctl_volume("Volume: 0.60 [MUTED]\n"), Some((60, true)));
        assert_eq!(parse_wpctl_volume("Volume: 0.40\n"), Some((40, false)));
    }

    #[test]
    fn pactl_filter_matches_master_devices_and_ignores_stream_churn() {
        assert!(is_relevant_pactl_event("Event 'change' on sink #52"));
        assert!(is_relevant_pactl_event("Event 'change' on source #53"));
        assert!(is_relevant_pactl_event("Event 'change' on server #0"));
        assert!(!is_relevant_pactl_event("Event 'change' on sink-input #91"));
        assert!(!is_relevant_pactl_event("Event 'new' on source-output #12"));
        assert!(!is_relevant_pactl_event("Event 'change' on client #44"));
        assert!(wireplumber_default_nodes_pins_smart_filter(
            "[default-nodes]\ndefault.configured.audio.sink=tb520fu.speaker-protect\n"
        ));
        assert!(wireplumber_default_nodes_pins_smart_filter(
            "[default-nodes]\ndefault.configured.audio.sink=tb520fu.dolby-frontend\n"
        ));
        assert!(!wireplumber_default_nodes_pins_smart_filter(
            "[default-nodes]\ndefault.configured.audio.sink=alsa_output.platform-sound.HiFi__Speaker__sink\n"
        ));
    }

    const REAL_WPCTL_VOL: &str = include_str!("testdata/wpctl-get-volume.txt");
    const REAL_WPCTL_STATUS: &str = include_str!("testdata/wpctl-status.txt");
    const REAL_PACTL_SUB: &str = include_str!("testdata/pactl-subscribe.txt");

    #[test]
    fn parse_wpctl_volume_real_sample_boundaries_and_invalid() {
        // 平板真实样本：wpctl-get-volume.txt 两行真实输出
        let lines: Vec<&str> = REAL_WPCTL_VOL.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(parse_wpctl_volume(lines[0]), Some((62, true)));
        assert_eq!(parse_wpctl_volume(lines[1]), Some((100, false)));

        // 构造样例：边界值（0、四舍五入、超 1.0 放大限幅、负数限幅）
        assert_eq!(parse_wpctl_volume("Volume: 0.00\n"), Some((0, false)));
        assert_eq!(parse_wpctl_volume("Volume: 0.00 [MUTED]\n"), Some((0, true)));
        assert_eq!(parse_wpctl_volume("Volume: 0.005"), Some((1, false)));
        assert_eq!(parse_wpctl_volume("Volume: 1.35"), Some((100, false)));
        assert_eq!(parse_wpctl_volume("Volume: 1.50 [MUTED]"), Some((100, true)));
        assert_eq!(parse_wpctl_volume("Volume: -0.20"), None);

        // 构造样例：缺字段与非法数字
        assert_eq!(parse_wpctl_volume(""), None);
        assert_eq!(parse_wpctl_volume("   "), None);
        assert_eq!(parse_wpctl_volume("Volume:"), None);
        assert_eq!(parse_wpctl_volume("Volume: [MUTED]"), None);
        assert_eq!(parse_wpctl_volume("Volume: nope"), None);

        // 构造样例：拒绝非有限浮点、负数及首字段非 "Volume:" 的报错文本
        assert_eq!(parse_wpctl_volume("Volume: NaN"), None);
        assert_eq!(parse_wpctl_volume("Volume: inf"), None);
        assert_eq!(parse_wpctl_volume("Volume: -inf"), None);
        assert_eq!(parse_wpctl_volume("Node 54 missing"), None);
    }

    #[test]
    fn parse_wpctl_status_nodes_real_sample_and_edge_cases() {
        // 平板真实样本：wpctl-status.txt（含 speaker-protect 滤波节点与 Video 摄像头源）
        let (sinks, sources) = parse_wpctl_status_nodes(REAL_WPCTL_STATUS);
        assert_eq!(
            sinks,
            vec![AudioNode {
                id: 54,
                name: "Built-in Audio Speakers".into(),
                is_default: true,
            }]
        );
        assert_eq!(
            sources,
            vec![AudioNode {
                id: 55,
                name: "Built-in Audio Internal Microphones".into(),
                is_default: true,
            }]
        );

        // 构造样例：空输入、仅有 Video 段、Sinks 内直接混入 speaker-protect、无 [vol:] 后缀及缺字段行
        assert_eq!(parse_wpctl_status_nodes(""), (Vec::new(), Vec::new()));
        assert_eq!(
            parse_wpctl_status_nodes("Video\n ├─ Sources:\n │  * 94. 前置摄像头\n"),
            (Vec::new(), Vec::new())
        );
        let crafted = "\
Audio
 ├─ Sinks:
 │      36. tb520fu.speaker-protect             [vol: 1.00]
 │      61. USB-C Audio Adapter
 │      bad_id. Broken Sink                     [vol: 0.50]
 │      62.                                     [vol: 0.50]
 │      no_dot_line
 ├─ Sources:
 │      70. Headset Mic [Mono]                  [vol: 0.80]
Settings
 ├─ Sinks:
 │      99. Ignored After Settings              [vol: 1.00]
";
        let (c_sinks, c_sources) = parse_wpctl_status_nodes(crafted);
        assert_eq!(
            c_sinks,
            vec![AudioNode {
                id: 61,
                name: "USB-C Audio Adapter".into(),
                is_default: false,
            }]
        );
        assert_eq!(
            c_sources,
            vec![AudioNode {
                id: 70,
                name: "Headset Mic [Mono]".into(),
                is_default: false,
            }]
        );

        // 构造样例：Sink endpoints: 与 Source endpoints:（无论前导缩进）均正确终止分段
        let with_endpoints = "\
Audio
 ├─ Sinks:
 │  *   54. Built-in Speakers                   [vol: 0.60]
Sink endpoints:
 │      77. Sink Endpoint Ghost                 [vol: 1.00]
 ├─ Sources:
 │  *   55. Built-in Mic                        [vol: 1.00]
 ├─ Source endpoints:
 │      88. Endpoint Ghost                      [vol: 1.00]
";
        let (ep_sinks, ep_sources) = parse_wpctl_status_nodes(with_endpoints);
        assert_eq!(ep_sinks.len(), 1);
        assert_eq!(ep_sinks[0].id, 54);
        assert_eq!(ep_sources.len(), 1);
        assert_eq!(ep_sources[0].id, 55);
    }

    #[test]
    fn pactl_event_real_sample_and_edge_cases() {
        // 平板真实样本：pactl-subscribe.txt（仅含 client 启停与 SIGINT 退出提示，应全部忽略）
        assert!(!REAL_PACTL_SUB.is_empty());
        for line in REAL_PACTL_SUB.lines() {
            assert!(!is_relevant_pactl_event(line), "unexpected match on {line:?}");
        }

        // 构造样例：new/remove 事件、边界空格与无关对象类型
        assert!(is_relevant_pactl_event("Event 'new' on sink #54"));
        assert!(is_relevant_pactl_event("Event 'remove' on source #55"));
        assert!(is_relevant_pactl_event("Event 'change' on server #0"));
        assert!(!is_relevant_pactl_event(""));
        assert!(!is_relevant_pactl_event("Event 'change' on card #0"));
        assert!(!is_relevant_pactl_event("Event 'change' on sink"));
    }
}
