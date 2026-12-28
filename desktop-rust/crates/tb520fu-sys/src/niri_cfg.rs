// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config;

const FRAG_KDL_NAME: &str = "tb520fu-settings.kdl";
static NIRI_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_true() -> bool {
    true
}

fn default_hdr_peak() -> u16 {
    900
}

fn default_width_presets() -> Vec<u8> {
    vec![33, 50, 67, 100]
}

fn default_center_col() -> String {
    "never".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NiriManagedPrefs {
    pub dsi_scale: f64,
    #[serde(default = "default_true")]
    pub dsi_hdr: bool,
    #[serde(default = "default_hdr_peak")]
    pub dsi_hdr_peak: u16,
    #[serde(default = "default_true")]
    pub dsi_high_refresh: bool,
    pub tp_tap: bool,
    pub tp_natural_scroll: bool,
    pub tp_speed_pct: u8,
    #[serde(default)]
    pub kb_caps_ctrl: bool,
    pub ext_name: Option<String>,
    pub ext_enabled: bool,
    pub ext_mode: Option<String>,
    /// `"left"` | `"above"` | `"right"`
    pub ext_pos: String,
    #[serde(default = "default_width_presets")]
    pub width_presets: Vec<u8>,
    #[serde(default = "default_true")]
    pub aspect_locked_presets: bool,
    #[serde(default = "default_center_col")]
    pub center_focused_column: String,
    #[serde(default = "default_gaps")]
    pub gaps: u16,
    #[serde(default = "default_true")]
    pub outer_flush: bool,
    #[serde(default = "default_corner_radius")]
    pub corner_radius: u16,
    #[serde(default = "default_true")]
    pub focus_ring: bool,
    #[serde(default = "default_border_width")]
    pub border_width: u16,
    #[serde(default = "default_border_color")]
    pub border_color: String,
    #[serde(default = "default_animation_speed")]
    pub animation_speed: f32,
    #[serde(default)]
    pub shortcut_overrides: std::collections::HashMap<String, String>,
}

fn default_gaps() -> u16 {
    0
}
fn default_corner_radius() -> u16 {
    0
}
fn default_border_width() -> u16 {
    1
}
fn default_border_color() -> String {
    "#3b82f6".into()
}
fn default_animation_speed() -> f32 {
    1.0
}

impl Default for NiriManagedPrefs {
    fn default() -> Self {
        Self {
            dsi_scale: 2.0,
            dsi_hdr: true,
            dsi_hdr_peak: 900,
            dsi_high_refresh: true,
            tp_tap: true,
            tp_natural_scroll: true,
            tp_speed_pct: 55,
            kb_caps_ctrl: false,
            ext_name: None,
            ext_enabled: true,
            ext_mode: None,
            ext_pos: "right".into(),
            width_presets: default_width_presets(),
            aspect_locked_presets: true,
            center_focused_column: default_center_col(),
            gaps: default_gaps(),
            outer_flush: true,
            corner_radius: default_corner_radius(),
            focus_ring: true,
            border_width: default_border_width(),
            border_color: default_border_color(),
            animation_speed: default_animation_speed(),
            shortcut_overrides: std::collections::HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalOutputInfo {
    pub name: String,
    pub enabled: bool,
    pub current_mode: String,
    pub available_modes: Vec<String>,
    pub pos: String,
}

#[derive(Debug, Clone)]
pub struct NiriDisplaySnapshot {
    pub dsi_scale: f64,
    pub dsi_refresh_hz: Option<f64>,
    pub dsi_current_mode: Option<String>,
    pub external: Option<ExternalOutputInfo>,
}

#[derive(Deserialize)]
struct RawMode {
    width: u32,
    height: u32,
    refresh_rate: u32,
}

#[derive(Deserialize)]
struct RawLogical {
    x: i32,
    y: i32,
    #[allow(dead_code)]
    width: u32,
    #[allow(dead_code)]
    height: u32,
    scale: f64,
}

#[derive(Deserialize)]
struct RawOutput {
    name: String,
    modes: Vec<RawMode>,
    current_mode: Option<usize>,
    logical: Option<RawLogical>,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/debian"))
}

fn niri_dir() -> PathBuf {
    home_dir().join(".config/niri")
}

pub fn load_managed_prefs() -> NiriManagedPrefs {
    config::load_or_migrate().to_niri_prefs()
}

pub fn find_niri_socket() -> Option<String> {
    if let Ok(s) = std::env::var("NIRI_SOCKET") {
        if !s.is_empty() && Path::new(&s).exists() {
            return Some(s);
        }
    }
    let uid = unsafe { libc::getuid() };
    let run_dir = format!("/run/user/{uid}");
    let entries = fs::read_dir(run_dir).ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("niri.") && name.ends_with(".sock") {
            return Some(e.path().to_string_lossy().to_string());
        }
    }
    None
}

/// Send a single JSON request line directly over `$NIRI_SOCKET` (`0` subprocess forks).
pub fn send_niri_request(json_line: &str) -> Option<String> {
    let sock = find_niri_socket()?;
    let mut stream = UnixStream::connect(sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(600)));
    let mut line = json_line.trim().to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply).ok()?;
    if reply.is_empty() {
        None
    } else {
        Some(reply)
    }
}

fn niri_cmd() -> Command {
    let mut c = Command::new("niri");
    if let Some(sock) = find_niri_socket() {
        c.env("NIRI_SOCKET", sock);
    }
    c
}

pub fn focus_window_by_app_id(app_id: &str) {
    let windows_arr = send_niri_request("\"Windows\"")
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("Ok")?.get("Windows")?.as_array().cloned());
    let Some(arr) = windows_arr else {
        return;
    };
    for w in arr {
        if w.get("app_id").and_then(|v| v.as_str()) == Some(app_id) {
            if let Some(id) = w.get("id").and_then(|v| v.as_u64()) {
                let _ = send_niri_request(&format!(
                    "{{\"Action\":{{\"FocusWindow\":{{\"id\":{id}}}}}}}"
                ));
                break;
            }
        }
    }
}

pub fn parse_niri_outputs_json(raw: &str) -> Option<NiriDisplaySnapshot> {
    let map: HashMap<String, RawOutput> = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("Ok")?.get("Outputs").cloned())
        .and_then(|o| serde_json::from_value::<HashMap<String, RawOutput>>(o).ok())?;

    let dsi_out = map.get("DSI-1");
    let dsi_scale = dsi_out.and_then(|o| o.logical.as_ref()).map(|l| l.scale).unwrap_or(2.0);
    let dsi_x = dsi_out.and_then(|o| o.logical.as_ref()).map(|l| l.x).unwrap_or(0);
    let dsi_mode_obj = dsi_out.and_then(|o| o.current_mode.and_then(|idx| o.modes.get(idx)));
    let dsi_refresh_hz = dsi_mode_obj.map(|m| ((m.refresh_rate as f64) / 10.0).round() / 100.0);
    let dsi_current_mode = dsi_mode_obj.map(|m| {
        format!("{}x{}@{:.3}", m.width, m.height, (m.refresh_rate as f64) / 1000.0)
    });

    let mut external = None;
    for (k, o) in &map {
        if k == "DSI-1" {
            continue;
        }
        let mut seen = Vec::new();
        for m in &o.modes {
            let hz = (m.refresh_rate as f64) / 1000.0;
            let tag = format!("{}x{}@{:.3}", m.width, m.height, hz);
            if !seen.contains(&tag) && seen.len() < 8 {
                seen.push(tag);
            }
        }
        let current_mode = o
            .current_mode
            .and_then(|idx| o.modes.get(idx))
            .map(|m| format!("{}x{}@{:.3}", m.width, m.height, (m.refresh_rate as f64) / 1000.0))
            .or_else(|| seen.first().cloned())
            .unwrap_or_else(|| "3840x2160@144.000".into());

        let pos = match &o.logical {
            Some(l) if l.y < 0 => "above".into(),
            Some(l) if l.x < dsi_x => "left".into(),
            _ => "right".into(),
        };

        external = Some(ExternalOutputInfo {
            name: o.name.clone(),
            enabled: o.logical.is_some(),
            current_mode,
            available_modes: seen,
            pos,
        });
        break;
    }

    Some(NiriDisplaySnapshot {
        dsi_scale,
        dsi_refresh_hz,
        dsi_current_mode,
        external,
    })
}

pub fn query_niri_outputs() -> NiriDisplaySnapshot {
    send_niri_request("\"Outputs\"")
        .and_then(|raw| parse_niri_outputs_json(&raw))
        .unwrap_or(NiriDisplaySnapshot {
            dsi_scale: 2.0,
            dsi_refresh_hz: None,
            dsi_current_mode: None,
            external: None,
        })
}

/// Strictly validate a Wayland output mode string (`WxH` or `WxH@Hz`, e.g. `2560x1440@60.000`)
/// so untrusted JSON cannot break out of KDL quotes and inject arbitrary Niri directives.
pub fn is_valid_ext_mode(mode: &str) -> bool {
    let (wh, hz_opt) = match mode.split_once('@') {
        Some((wh, hz)) => (wh, Some(hz)),
        None => (mode, None),
    };
    let Some((w, h)) = wh.split_once('x') else {
        return false;
    };
    let ok_dim = |s: &str| {
        !s.is_empty()
            && s.len() <= 5
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u32>().is_ok_and(|v| (1..=16384).contains(&v))
    };
    if !ok_dim(w) || !ok_dim(h) {
        return false;
    }
    if let Some(hz) = hz_opt {
        if hz.is_empty() || hz.len() > 10 {
            return false;
        }
        let mut dots = 0u8;
        for b in hz.bytes() {
            if b == b'.' {
                dots += 1;
            } else if !b.is_ascii_digit() {
                return false;
            }
        }
        if dots > 1 || hz.starts_with('.') || hz.ends_with('.') {
            return false;
        }
        if !hz
            .parse::<f64>()
            .is_ok_and(|v| v.is_finite() && (1.0..=1000.0).contains(&v))
        {
            return false;
        }
    }
    true
}

/// Strictly validate an output name (e.g. `DP-1`, `HDMI-A-1`, `DSI-1`) to block KDL control-char
/// or quote breakout injection.
pub fn is_valid_ext_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 64
        && name.bytes().any(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b' '))
}

pub fn render_fragment_kdl(p: &NiriManagedPrefs) -> String {
    render_fragment_kdl_inner(p, true)
}

fn render_fragment_kdl_inner(p: &NiriManagedPrefs, allow_hdr_node: bool) -> String {
    let raw_scale = if p.dsi_scale.is_finite() {
        p.dsi_scale
    } else {
        2.0
    };
    let scale = raw_scale.clamp(1.0, 3.0);
    let dsi_logical_w = ((2944.0 / scale).round() as i32).max(640);
    let dsi_logical_h = ((1840.0 / scale).round() as i32).max(400);
    let raw_speed = (p.tp_speed_pct.min(100) as f64 / 50.0) - 1.0;
    let speed = if raw_speed.is_finite() {
        raw_speed.clamp(-1.0, 1.0)
    } else {
        0.10
    };

    let mut s = String::new();
    s.push_str("// Managed from ~/.config/tb520fu/config.toml — validated via `niri validate`.\n");
    s.push_str(&format!(
        "output \"DSI-1\" {{\n    scale {:.2}\n    position x=0 y=0\n",
        scale
    ));
    // NOTE: must precede the nested `hdr { }` block — sched.rs niri_dsi_mode_pinned()
    // stops at the first '}' (the hdr close), so a mode line after hdr is never seen.
    if !p.dsi_high_refresh {
        // Pin 60Hz so the daemon's 120/30 governor yields. high_refresh=true omits it,
        // freeing 120/30 seamless VFP.
        s.push_str("    mode \"2944x1840@60.000\"\n");
    }
    if allow_hdr_node && p.dsi_hdr {
        let peak = p.dsi_hdr_peak.clamp(650, 950);
        s.push_str(&format!(
            "    hdr {{\n        panel-peak-luminance {peak}\n    }}\n"
        ));
    }
    s.push_str("}\n\n");

    if let Some(ext) = p.ext_name.as_deref().filter(|n| is_valid_ext_name(n)) {
        s.push_str(&format!("output \"{ext}\" {{\n"));
        if !p.ext_enabled {
            s.push_str("    off\n");
        } else {
            if let Some(mode) = p.ext_mode.as_deref().filter(|m| is_valid_ext_mode(m)) {
                s.push_str(&format!("    mode \"{mode}\"\n"));
            }
            match p.ext_pos.as_str() {
                "left" => s.push_str("    position x=-2560 y=0\n"),
                "above" => s.push_str("    position x=0 y=-1440\n"),
                _ => s.push_str(&format!("    position x={dsi_logical_w} y=0\n")),
            }
        }
        s.push_str("}\n\n");
    }

    let presets = config::normalize_width_presets(&p.width_presets);
    let center_col = config::normalize_center_col(&p.center_focused_column);
    let sw_f = dsi_logical_w as f64;
    let sh_f = dsi_logical_h as f64;
    let default_base = if presets.contains(&50) {
        50
    } else {
        presets.first().copied().unwrap_or(50)
    };
    let clamped_gaps = p.gaps.min(64);
    let default_prop = (config::effective_preset_pct_with_gaps(
        default_base,
        p.aspect_locked_presets,
        sw_f,
        sh_f,
        clamped_gaps,
        p.outer_flush,
    ) / 100.0)
        .clamp(0.18, 1.0);

    s.push_str("layout {\n");
    s.push_str(&format!("    center-focused-column \"{center_col}\"\n"));
    s.push_str(&format!("    gaps {clamped_gaps}\n"));
    if p.outer_flush && clamped_gaps > 0 {
        s.push_str(&format!(
            "    struts {{\n        left -{clamped_gaps}\n        right -{clamped_gaps}\n        top -{clamped_gaps}\n        bottom -{clamped_gaps}\n    }}\n"
        ));
    }
    let ring_w = if p.focus_ring { p.border_width.min(12) } else { 0 };
    let ring_color = if config::is_hex_color(&p.border_color) {
        p.border_color.as_str()
    } else {
        "#3b82f6"
    };
    let inactive_ring_color = if p.outer_flush {
        "#0f172a66"
    } else {
        "#ffffff1a"
    };
    if clamped_gaps == 0 {
        s.push_str("    focus-ring {\n        off\n    }\n");
        if ring_w > 0 {
            s.push_str(&format!(
                "    border {{\n        width {ring_w}\n        active-color \"{ring_color}\"\n        inactive-color \"#1e293b\"\n    }}\n"
            ));
        } else {
            s.push_str("    border {\n        off\n    }\n");
        }
    } else {
        s.push_str(&format!(
            "    focus-ring {{\n        width {ring_w}\n        active-color \"{ring_color}\"\n        inactive-color \"{inactive_ring_color}\"\n    }}\n"
        ));
    }
    s.push_str("    preset-column-widths {\n");
    for &pct in &presets {
        let prop = (config::effective_preset_pct_with_gaps(
            pct,
            p.aspect_locked_presets,
            sw_f,
            sh_f,
            clamped_gaps,
            p.outer_flush,
        ) / 100.0)
            .clamp(0.18, 1.0);
        s.push_str(&format!("        proportion {prop:.5}\n"));
    }
    s.push_str("    }\n");
    s.push_str(&format!(
        "    default-column-width {{\n        proportion {default_prop:.5}\n    }}\n"
    ));
    s.push_str("}\n\n");

    // Global corner radius; the Chrome-specific square rule lives AFTER the include
    // in config.kdl and keeps its fast path. radius 0 disables SDF clipping entirely.
    let rad = p.corner_radius.min(48);
    s.push_str(&format!(
        "window-rule {{\n    geometry-corner-radius {rad}\n    clip-to-geometry {}\n}}\n\n",
        if rad > 0 { "true" } else { "false" }
    ));
    let raw_anim = if p.animation_speed.is_finite() {
        p.animation_speed
    } else {
        default_animation_speed()
    };
    let slowdown = 1.0 / raw_anim.clamp(0.25, 3.0);
    s.push_str(&format!("animations {{\n    slowdown {slowdown:.3}\n}}\n\n"));

    s.push_str("input {\n");
    s.push_str("    keyboard {\n        xkb {\n");
    if p.kb_caps_ctrl {
        s.push_str("            options \"ctrl:nocaps\"\n");
    } else {
        s.push_str("            options \"\"\n");
    }
    s.push_str("        }\n        numlock\n    }\n");
    s.push_str("    touchpad {\n");
    if p.tp_tap {
        s.push_str("        tap\n");
    }
    if p.tp_natural_scroll {
        s.push_str("        natural-scroll\n");
    }
    s.push_str(&format!("        accel-speed {:.2}\n", speed));
    s.push_str("    }\n}\n\n");

    // Full managed binds block (migrated out of config.kdl once). Overrides remap a
    // bind id to a new combo; an empty override disables it. `niri validate` gates syntax.
    s.push_str("binds {\n");
    for b in config::SHORTCUT_CATALOG {
        let combo = p
            .shortcut_overrides
            .get(b.id)
            .map(|s| s.as_str())
            .unwrap_or(b.default_combo);
        if combo.is_empty() || !config::is_valid_combo(combo) {
            continue;
        }
        if b.overlay_title.is_empty() {
            s.push_str(&format!("    {} {}{{ {} }}\n", combo, b.props, b.body));
        } else {
            s.push_str(&format!(
                "    {} {}hotkey-overlay-title=\"{}\" {{ {} }}\n",
                combo, b.props, b.overlay_title, b.body
            ));
        }
    }
    s.push_str("}\n");
    s
}

pub fn show_hotkey_overlay() -> bool {
    if send_niri_request("{\"Action\":{\"ShowHotkeyOverlay\":{}}}")
        .is_some_and(|r| r.contains("\"Ok\""))
    {
        return true;
    }
    niri_cmd()
        .args(["msg", "action", "show-hotkey-overlay"])
        .status()
        .is_ok_and(|s| s.success())
}

/// Removes hardcoded `tap`/`natural-scroll` inside `touchpad {}`, `hdr {}` inside `output "DSI-1"`,
/// and `center-focused-column`/`preset-column-widths`/`default-column-width` inside `layout {}`
/// once when `tb520fu-settings.kdl` takes ownership of them.
fn migrate_main_config_once(main_kdl: &str) -> String {
    let mut out = Vec::new();
    let mut in_touchpad = false;
    let mut tp_depth = 0i32;
    let mut in_dsi = false;
    let mut dsi_depth = 0i32;
    let mut skip_hdr_depth = 0i32;
    let mut in_layout = false;
    let mut layout_depth = 0i32;
    let mut skip_layout_child_depth = 0i32;
    let mut in_binds = false;
    let mut binds_depth = 0i32;

    for line in main_kdl.lines() {
        let trimmed = line.trim();
        let brace_delta = |s: &str| -> i32 {
            s.chars()
                .map(|ch| match ch {
                    '{' => 1,
                    '}' => -1,
                    _ => 0,
                })
                .sum()
        };

        // The managed fragment owns the whole `binds {}` block now.
        if in_binds {
            binds_depth += brace_delta(trimmed);
            if binds_depth <= 0 {
                in_binds = false;
            }
            continue;
        }
        if trimmed == "binds {" || (trimmed.starts_with("binds ") && trimmed.ends_with('{')) {
            in_binds = true;
            binds_depth = brace_delta(trimmed);
            continue;
        }

        if skip_hdr_depth > 0 {
            let d = brace_delta(trimmed);
            skip_hdr_depth += d;
            dsi_depth += d;
            if dsi_depth <= 0 {
                in_dsi = false;
            }
            continue;
        }

        if skip_layout_child_depth > 0 {
            let d = brace_delta(trimmed);
            skip_layout_child_depth += d;
            layout_depth += d;
            if layout_depth <= 0 {
                in_layout = false;
            }
            continue;
        }

        if !in_dsi
            && trimmed.starts_with("output")
            && trimmed.contains("\"DSI-1\"")
            && trimmed.ends_with('{')
        {
            in_dsi = true;
            dsi_depth = brace_delta(trimmed);
            out.push(line.to_string());
            continue;
        }
        if in_dsi {
            if (trimmed == "hdr {" || trimmed.starts_with("hdr ")) && trimmed.ends_with('{') {
                let d = brace_delta(trimmed);
                skip_hdr_depth = d;
                dsi_depth += d;
                continue;
            }
            dsi_depth += brace_delta(trimmed);
            if dsi_depth <= 0 {
                in_dsi = false;
            }
            out.push(line.to_string());
            continue;
        }

        if !in_layout && (trimmed == "layout {" || trimmed.starts_with("layout ")) && trimmed.ends_with('{') {
            in_layout = true;
            layout_depth = brace_delta(trimmed);
            out.push(line.to_string());
            continue;
        }
        if in_layout {
            if trimmed.starts_with("center-focused-column") {
                layout_depth += brace_delta(trimmed);
                if layout_depth <= 0 {
                    in_layout = false;
                }
                continue;
            }
            if trimmed.starts_with("preset-column-widths")
                || trimmed.starts_with("default-column-width")
            {
                let d = brace_delta(trimmed);
                if d > 0 {
                    skip_layout_child_depth = d;
                }
                layout_depth += d;
                if layout_depth <= 0 {
                    in_layout = false;
                }
                continue;
            }
            layout_depth += brace_delta(trimmed);
            if layout_depth <= 0 {
                in_layout = false;
            }
            out.push(line.to_string());
            continue;
        }

        if !in_touchpad && trimmed.starts_with("touchpad") && trimmed.ends_with('{') {
            in_touchpad = true;
            tp_depth = 1;
            out.push(line.to_string());
            continue;
        }
        if in_touchpad {
            tp_depth += brace_delta(trimmed);
            if tp_depth <= 0 {
                in_touchpad = false;
                out.push(line.to_string());
                continue;
            }
            if trimmed == "tap" || trimmed == "natural-scroll" {
                continue;
            }
        }
        out.push(line.to_string());
    }
    let mut res = out.join("\n");
    if !res.contains(FRAG_KDL_NAME) {
        res.push_str(&format!("\ninclude \"{FRAG_KDL_NAME}\"\n"));
    } else {
        res.push('\n');
    }
    res
}

fn main_config_needs_migration(main_raw: &str) -> bool {
    !main_raw.contains(FRAG_KDL_NAME)
        || main_raw.contains("panel-peak-luminance")
        || main_raw.contains("preset-column-widths")
        || main_raw.contains("\nbinds {")
}

pub fn save_and_apply_niri_prefs(p: &NiriManagedPrefs) -> Result<(), String> {
    let _lock = config::acquire_reconcile_lock("niri");
    let dir = niri_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let frag_path = dir.join(FRAG_KDL_NAME);
    let main_path = dir.join("config.kdl");

    let mut kdl_text = render_fragment_kdl_inner(p, true);
    let kdl_no_hdr = if p.dsi_hdr {
        Some(render_fragment_kdl_inner(p, false))
    } else {
        None
    };

    // Idempotent fast path: if `tb520fu-settings.kdl` already matches the rendered output
    // AND `config.kdl` does not need one-time migration, skip `niri validate` + rewrite completely!
    let main_raw_opt = fs::read_to_string(&main_path).ok();
    let needs_main_migration = main_raw_opt
        .as_deref()
        .is_some_and(main_config_needs_migration);
    if !needs_main_migration {
        if let Ok(existing_frag) = fs::read_to_string(&frag_path) {
            if existing_frag == kdl_text
                || kdl_no_hdr.as_deref() == Some(existing_frag.as_str())
            {
                return Ok(());
            }
        }
    }

    let pid = unsafe { libc::getpid() };
    let seq = NIRI_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_frag = dir.join(format!(".tb520fu-settings.kdl.tmp.{pid}.{seq}"));
    let tmp_validate = dir.join(format!(".tb520fu-validate.kdl.tmp.{pid}.{seq}"));

    fs::write(&tmp_frag, &kdl_text).map_err(|e| e.to_string())?;

    // Validate fragment syntax with `niri validate` before touching live config!
    let val_doc = format!("include \"{}\"\n", tmp_frag.display());
    fs::write(&tmp_validate, &val_doc).map_err(|e| e.to_string())?;
    let mut check = Command::new("niri")
        .args(["validate", "-c", &tmp_validate.to_string_lossy()])
        .output()
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_validate);
            let _ = fs::remove_file(&tmp_frag);
            format!("无法执行 niri validate: {e}")
        })?;
    if !check.status.success() && p.dsi_hdr {
        // Graceful fallback if running on a pre-HDR niri binary without `hdr` node support
        kdl_text = kdl_no_hdr.unwrap_or_else(|| render_fragment_kdl_inner(p, false));
        fs::write(&tmp_frag, &kdl_text).map_err(|e| e.to_string())?;
        check = Command::new("niri")
            .args(["validate", "-c", &tmp_validate.to_string_lossy()])
            .output()
            .map_err(|e| format!("无法执行 niri validate: {e}"))?;
    }
    let _ = fs::remove_file(&tmp_validate);
    if !check.status.success() {
        let _ = fs::remove_file(&tmp_frag);
        return Err(format!(
            "niri validate 未通过: {}",
            String::from_utf8_lossy(&check.stderr).trim()
        ));
    }

    // Land the fragment FIRST: if the main-config migration below fails, the worst
    // case is duplicate binds (fragment wins), never a hotkey-less window.
    fs::rename(&tmp_frag, &frag_path).map_err(|e| e.to_string())?;

    // Ensure main config.kdl includes `tb520fu-settings.kdl` (and migrate managed blocks once)
    if let Some(main_raw) = main_raw_opt {
        if main_config_needs_migration(&main_raw) {
            let migrated = migrate_main_config_once(&main_raw);
            let tmp_main = dir.join(format!(".config.kdl.settings-tmp.{pid}.{seq}"));
            fs::write(&tmp_main, &migrated).map_err(|e| e.to_string())?;
            fs::rename(&tmp_main, &main_path).map_err(|e| e.to_string())?;
        }
    }

    // Also apply live scale immediately via Niri Unix IPC (`0` forks) for instant visual feedback
    let scale = (if p.dsi_scale.is_finite() { p.dsi_scale } else { 2.0 }).clamp(1.0, 3.0);
    let scale_req = format!(
        "{{\"Output\":{{\"output\":\"DSI-1\",\"action\":{{\"Scale\":{{\"scale\":{{\"Fixed\":{scale:.2}}}}}}}}}}}"
    );
    if !send_niri_request(&scale_req).is_some_and(|r| r.contains("\"Ok\"")) {
        let _ = niri_cmd()
            .args(["msg", "output", "DSI-1", "scale", &format!("{scale:.2}")])
            .status();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    #[test]
    fn renders_clean_kdl_and_migrates_touchpad_hdr_and_layout_once() {
        let mut p = NiriManagedPrefs::default();
        p.dsi_scale = 2.0;
        p.tp_tap = false;
        p.tp_natural_scroll = true;
        p.tp_speed_pct = 60;
        p.kb_caps_ctrl = true;
        p.aspect_locked_presets = true;
        p.center_focused_column = "never".into();
        let kdl_flush = render_fragment_kdl(&p);
        assert!(kdl_flush.contains("gaps 0"));
        assert!(!kdl_flush.contains("struts {"));
        assert!(kdl_flush.contains("focus-ring {\n        off\n    }"));
        assert!(kdl_flush.contains("border {\n        width 1\n        active-color \"#3b82f6\"\n        inactive-color \"#1e293b\"\n    }"));
        assert!(kdl_flush.contains("proportion 0.96087"));
        assert!(kdl_flush.contains("proportion 0.48043"));
        assert!(kdl_flush.contains("geometry-corner-radius 0"));
        assert!(kdl_flush.contains("clip-to-geometry false"));
        assert!(!kdl_flush.contains("consume-or-expel"));
        assert!(kdl_flush.contains("Mod+Down { focus-workspace-down; }"));
        assert!(kdl_flush.contains("Mod+Up { focus-workspace-up; }"));

        p.gaps = 2;
        let kdl_g2 = render_fragment_kdl(&p);
        assert!(kdl_g2.contains("gaps 2"));
        assert!(kdl_g2.contains("left -2"));
        assert!(kdl_g2.contains("proportion 0.96092"));
        assert!(kdl_g2.contains("proportion 0.48046"));

        p.gaps = 12;
        p.outer_flush = false;
        p.corner_radius = 8;
        p.border_width = 2;
        let kdl = render_fragment_kdl(&p);
        assert!(kdl.contains("scale 2.00"));
        assert!(!kdl.contains("\n        tap\n"));
        assert!(kdl.contains("natural-scroll"));
        assert!(kdl.contains("accel-speed 0.20"));
        assert!(kdl.contains("options \"ctrl:nocaps\""));
        assert!(kdl.contains("center-focused-column \"never\""));
        assert!(kdl.contains("proportion 0.95068"));
        assert!(kdl.contains("proportion 0.47534"));

        let sample_main = "output \"DSI-1\" {\n    scale 2.0\n    hdr {\n        panel-peak-luminance 650\n    }\n}\nlayout {\n    gaps 12\n    center-focused-column \"never\"\n    preset-column-widths {\n        proportion 0.5\n        proportion 1.0\n    }\n    default-column-width { proportion 0.5; }\n}\ninput {\n    touchpad {\n        tap\n        dwt\n        natural-scroll\n    }\n}\n";
        let migrated = migrate_main_config_once(sample_main);
        assert!(!migrated.contains("\n        tap\n"));
        assert!(!migrated.contains("natural-scroll"));
        assert!(!migrated.contains("panel-peak-luminance"));
        assert!(!migrated.contains("preset-column-widths"));
        assert!(!migrated.contains("default-column-width"));
        assert!(!migrated.contains("center-focused-column"));
        assert!(migrated.contains("gaps 12"));
        assert!(migrated.contains("dwt"));
        assert!(migrated.contains("include \"tb520fu-settings.kdl\""));
        assert!(kdl.contains("panel-peak-luminance 900"));

        // The whole binds block is fragment-managed and migrated out of main once.
        assert!(kdl.contains("binds {"));
        assert!(kdl.contains("spawn \"foot\";"));
        assert!(kdl.contains("XF86AudioRaiseVolume"));
        let sample_binds =
            "binds {\n    Mod+T { spawn \"foot\"; }\n    Mod+Q repeat=false { close-window; }\n}\n";
        let mig_binds = migrate_main_config_once(sample_binds);
        assert!(!mig_binds.contains("Mod+T"));
        assert!(!mig_binds.contains("close-window"));
        assert!(main_config_needs_migration(sample_binds));

        p.dsi_hdr = false;
        p.aspect_locked_presets = false;
        let kdl_off = render_fragment_kdl(&p);
        assert!(!kdl_off.contains("panel-peak-luminance"));
        assert!(kdl_off.contains("proportion 1.00000"));
    }

    #[test]
    fn window_appearance_and_shortcut_overrides_render() {
        let mut p = NiriManagedPrefs::default();
        p.gaps = 0;
        p.corner_radius = 16;
        p.focus_ring = false;
        p.border_width = 4;
        p.border_color = "#ff0000".into();
        p.animation_speed = 2.0;
        p.shortcut_overrides.insert("terminal".into(), "Mod+X".into());
        p.shortcut_overrides.insert("quit".into(), String::new());
        let kdl = render_fragment_kdl(&p);
        assert!(kdl.contains("gaps 0"));
        assert!(kdl.contains("geometry-corner-radius 16"));
        assert!(kdl.contains("clip-to-geometry true"));
        assert!(kdl.contains("focus-ring {\n        off\n    }"));
        assert!(kdl.contains("border {\n        off\n    }"));
        assert!(kdl.contains("slowdown 0.500"));
        assert!(kdl.contains("Mod+X"));
        assert!(!kdl.contains("Mod+T"));
        assert!(!kdl.contains("quit;"));

        p.focus_ring = true;
        let kdl_border = render_fragment_kdl(&p);
        assert!(kdl_border.contains("border {\n        width 4\n        active-color \"#ff0000\""));

        p.corner_radius = 0;
        let kdl0 = render_fragment_kdl(&p);
        assert!(kdl0.contains("geometry-corner-radius 0"));
        assert!(kdl0.contains("clip-to-geometry false"));
    }

    #[test]
    fn ext_mode_and_ext_name_reject_kdl_injection() {
        assert!(is_valid_ext_mode("2560x1440@60.000"));
        assert!(is_valid_ext_mode("1920x1080"));
        assert!(is_valid_ext_mode("3840x2160@120"));
        assert!(!is_valid_ext_mode("1920x1080\"\n}\nbinds { Mod+A { spawn \"id\"; } }"));
        assert!(!is_valid_ext_mode("1920x1080@"));
        assert!(!is_valid_ext_mode("0x1080@60"));
        assert!(!is_valid_ext_mode("1920x1080@60.0.1"));

        let mut p = NiriManagedPrefs::default();
        p.ext_name = Some("DP-1".into());
        p.ext_enabled = true;
        p.ext_mode = Some("1920x1080\"\n}\nbinds { Mod+Z { spawn \"evil\"; } }\n//".into());
        let kdl = render_fragment_kdl(&p);
        assert!(kdl.contains("output \"DP-1\""));
        assert!(!kdl.contains("evil"));
        assert!(!kdl.contains("Mod+Z"));

        p.ext_name = Some("DP-1\"\n}\nbinds { Mod+Z { spawn \"evil\"; } }".into());
        p.ext_mode = Some("1920x1080@60".into());
        let kdl2 = render_fragment_kdl(&p);
        assert!(!kdl2.contains("evil"));
        assert!(!kdl2.contains("Mod+Z"));
    }

    const REAL_CONFIG_TOML: &str = include_str!("testdata/config.toml");
    const REAL_SETTINGS_KDL: &str = include_str!("testdata/tb520fu-settings.kdl");

    #[test]
    fn render_fragment_kdl_matches_real_tablet_kdl_and_handles_edges() {
        // 平板真实样本：由真实 config.toml 渲染出的 KDL 必须与平板上的 tb520fu-settings.kdl 逐字节完全一致
        let real_cfg = config::parse_config_str(REAL_CONFIG_TOML).expect("real config parses");
        let rendered = render_fragment_kdl(&real_cfg.to_niri_prefs());
        assert_eq!(rendered, REAL_SETTINGS_KDL);

        // 构造样例：锁 60Hz（mode 必须在 hdr 块之前）、外接屏关闭与左/上/右摆放及参数极值限幅
        let locked_60 = NiriManagedPrefs {
            dsi_scale: 0.5,
            dsi_hdr: true,
            dsi_hdr_peak: 2000,
            dsi_high_refresh: false,
            tp_speed_pct: 200,
            ext_name: Some("HDMI-A-1".into()),
            ext_enabled: true,
            ext_mode: Some("2560x1440@120.000".into()),
            ext_pos: "above".into(),
            gaps: 999,
            corner_radius: 999,
            border_width: 99,
            border_color: "invalid\"color".into(),
            animation_speed: 10.0,
            ..Default::default()
        };
        let kdl_60 = render_fragment_kdl(&locked_60);
        let mode_pos = kdl_60.find("mode \"2944x1840@60.000\"").expect("60Hz mode line");
        let hdr_pos = kdl_60.find("hdr {").expect("hdr block");
        assert!(mode_pos < hdr_pos);
        assert!(kdl_60.contains("scale 1.00"));
        assert!(kdl_60.contains("panel-peak-luminance 950"));
        assert!(kdl_60.contains("output \"HDMI-A-1\" {\n    mode \"2560x1440@120.000\"\n    position x=0 y=-1440\n}"));
        assert!(kdl_60.contains("gaps 64"));
        assert!(kdl_60.contains("geometry-corner-radius 48"));
        assert!(kdl_60.contains("width 12"));
        assert!(kdl_60.contains("active-color \"#3b82f6\""));
        assert!(kdl_60.contains("slowdown 0.333"));
        assert!(kdl_60.contains("accel-speed 1.00"));

        let ext_off = NiriManagedPrefs {
            ext_name: Some("DP-1".into()),
            ext_enabled: false,
            ..Default::default()
        };
        assert!(render_fragment_kdl(&ext_off).contains("output \"DP-1\" {\n    off\n}"));

        // 构造样例：dsi_scale 或 animation_speed 为 NaN/±Inf 时先回退默认值再限幅，杜绝渲染非法 KDL
        for (bad_scale, bad_anim) in [
            (f64::NAN, f32::NAN),
            (f64::INFINITY, f32::INFINITY),
            (f64::NEG_INFINITY, f32::NEG_INFINITY),
        ] {
            let safe_kdl = render_fragment_kdl(&NiriManagedPrefs {
                dsi_scale: bad_scale,
                animation_speed: bad_anim,
                ..Default::default()
            });
            assert!(safe_kdl.contains("scale 2.00"));
            assert!(safe_kdl.contains("slowdown 1.000"));
            assert!(!safe_kdl.contains("NaN") && !safe_kdl.contains("inf"));
        }
    }

    #[test]
    fn ext_mode_and_ext_name_boundaries_and_suspects() {
        // 构造样例：is_valid_ext_mode 极值边界（1..=16384，1..=1000Hz，长度上限）与非法/注入向量
        assert!(is_valid_ext_mode("1x1@1"));
        assert!(is_valid_ext_mode("16384x16384@1000.000"));
        assert!(is_valid_ext_mode("1920x1080@60.0000000")); // hz 恰好 10 字节
        assert!(!is_valid_ext_mode(""));
        assert!(!is_valid_ext_mode("1920"));
        assert!(!is_valid_ext_mode("16385x1080"));
        assert!(!is_valid_ext_mode("1920x0"));
        assert!(!is_valid_ext_mode("1920X1080"));
        assert!(!is_valid_ext_mode("1920x1080@0.999"));
        assert!(!is_valid_ext_mode("1920x1080@1000.001"));
        assert!(!is_valid_ext_mode("1920x1080@60.00000000")); // hz 超 10 字节
        assert!(!is_valid_ext_mode("1920x1080@.5"));
        assert!(!is_valid_ext_mode("1920x1080@60."));
        assert!(!is_valid_ext_mode("1920x1080{}"));
        assert!(!is_valid_ext_mode("1920x1080 \""));

        // 构造样例：is_valid_ext_name 正常名称、64 字节边界与引号/换行/花括号注入向量
        assert!(is_valid_ext_name("HDMI-A-1"));
        assert!(is_valid_ext_name("Dell Inc. U2723QE:0_1"));
        assert!(is_valid_ext_name(&"D".repeat(64)));
        assert!(!is_valid_ext_name(""));
        assert!(!is_valid_ext_name(&"D".repeat(65)));
        for bad in ["DP-1\"", "DP-1\n", "DP-1\r", "DP-1{", "DP-1}", "DP-1;", "DP-1\\", "DP-1/", "外接屏"] {
            assert!(!is_valid_ext_name(bad), "must reject {bad:?}");
        }

        // 构造样例：纯空白或无字母数字的外接屏名称拒绝通过
        assert!(!is_valid_ext_name("   "));
        assert!(!is_valid_ext_name("---"));
    }

    #[test]
    fn niri_outputs_parser_extracts_dsi_refresh_hz() {
        // 构造样例：模拟 Niri IPC Outputs 返回 DSI-1 (120Hz/30Hz) 与外接 DP-1
        let sample = r#"{"Ok":{"Outputs":{"DSI-1":{"name":"DSI-1","modes":[{"width":2944,"height":1840,"refresh_rate":120000},{"width":2944,"height":1840,"refresh_rate":30000}],"current_mode":0,"logical":{"x":0,"y":0,"width":1472,"height":920,"scale":2.0}},"DP-1":{"name":"DP-1","modes":[{"width":3840,"height":2160,"refresh_rate":120000}],"current_mode":0,"logical":{"x":0,"y":-1440,"width":2560,"height":1440,"scale":1.5}}}}}"#;
        let snap = parse_niri_outputs_json(sample).unwrap();
        assert_eq!(snap.dsi_refresh_hz, Some(120.0));
        assert_eq!(snap.dsi_current_mode.as_deref(), Some("2944x1840@120.000"));
        assert_eq!(snap.external.unwrap().pos, "above");
        assert!(parse_niri_outputs_json("invalid").is_none());
    }
}
