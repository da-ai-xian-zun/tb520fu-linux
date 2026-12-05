// SPDX-License-Identifier: MIT
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use zbus::zvariant::Value;

use crate::config::{self, UnifiedConfig};

pub const ACCENT_IDS: [&str; 6] = ["blue", "indigo", "teal", "amber", "rose", "emerald"];
pub const ACCENT_LABELS: [&str; 6] = [
    "经典钴蓝",
    "星辰靛紫",
    "青碧湖绿",
    "琥珀暖橙",
    "绯红珊瑚",
    "翡翠森绿",
];

fn default_true() -> bool {
    true
}

fn default_accent() -> String {
    "blue".into()
}

fn default_wallpaper() -> String {
    "stock".into()
}

fn default_dnd_start() -> String {
    "23:00".into()
}

fn default_dnd_end() -> String {
    "07:30".into()
}

fn default_lock_notif_mode() -> String {
    "full".into()
}

fn default_banner_timeout_ms() -> u32 {
    4200
}

fn default_seen_notif_apps() -> Vec<String> {
    vec!["系统通知".into(), "日历".into()]
}

fn default_presets() -> Vec<u8> {
    vec![33, 50, 67, 100]
}

fn default_launch_mode() -> String {
    "new-col".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellPrefsDto {
    #[serde(default)]
    pub skin: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default = "default_wallpaper")]
    pub wallpaper: String,
    #[serde(default = "default_true")]
    pub auto_rotate: bool,
    #[serde(default)]
    pub dnd: bool,
    #[serde(default = "default_true")]
    pub dnd_fullscreen: bool,
    #[serde(default)]
    pub dnd_schedule_enabled: bool,
    #[serde(default = "default_dnd_start")]
    pub dnd_start: String,
    #[serde(default = "default_dnd_end")]
    pub dnd_end: String,
    #[serde(default = "default_lock_notif_mode")]
    pub lock_notif_mode: String,
    #[serde(default = "default_banner_timeout_ms")]
    pub banner_timeout_ms: u32,
    #[serde(default = "default_seen_notif_apps")]
    pub seen_notif_apps: Vec<String>,
    #[serde(default)]
    pub muted_notif_apps: Vec<String>,
    #[serde(default = "default_true")]
    pub standby_companion: bool,
    #[serde(default)]
    pub night_light: bool,
    #[serde(default)]
    pub reading_mode: bool,
    #[serde(default = "default_true")]
    #[serde(alias = "high_refresh_144")]
    pub high_refresh: bool,
    #[serde(default)]
    pub pen_corners: bool,
    #[serde(default)]
    pub pen_orb: bool,
    #[serde(default = "default_corner_left_dto")]
    pub corner_left: String,
    #[serde(default = "default_corner_right_dto")]
    pub corner_right: String,
    #[serde(default = "default_presets")]
    pub win_width_presets: Vec<u8>,
    #[serde(default = "default_true")]
    pub aspect_locked_presets: bool,
    #[serde(default)]
    pub keep_awake: bool,
    #[serde(default = "default_true")]
    pub keep_awake_persist: bool,
    #[serde(default = "default_true")]
    pub dsi_hdr: bool,
    #[serde(default)]
    pub cc_tiles: Vec<String>,
    #[serde(default)]
    pub favorites: Vec<String>,
    #[serde(default = "default_launch_mode")]
    pub launch_mode: String,
    #[serde(default = "default_true")]
    pub show_power_w: bool,
    #[serde(default)]
    pub show_netspeed: bool,
    #[serde(default)]
    pub show_seconds: bool,
    #[serde(default = "default_true")]
    pub show_battery_pct: bool,
    #[serde(default)]
    pub tray_collapse: bool,
    #[serde(default = "default_font_scale_dto")]
    pub font_scale: f32,
    #[serde(default = "default_gaps_dto")]
    pub gaps: u16,
    #[serde(default = "default_corner_radius_dto")]
    pub corner_radius: u16,
    #[serde(default = "default_true")]
    pub focus_ring: bool,
    #[serde(default = "default_border_width_dto")]
    pub border_width: u16,
    #[serde(default = "default_border_color_dto")]
    pub border_color: String,
    #[serde(default = "default_animation_speed_dto")]
    pub animation_speed: f32,
    #[serde(default = "default_charge_limit_dto")]
    pub charge_limit: u8,
}

fn default_font_scale_dto() -> f32 {
    1.0
}
fn default_gaps_dto() -> u16 {
    12
}
fn default_corner_radius_dto() -> u16 {
    8
}
fn default_border_width_dto() -> u16 {
    2
}
fn default_border_color_dto() -> String {
    "#3b82f6".into()
}
fn default_animation_speed_dto() -> f32 {
    1.0
}
fn default_charge_limit_dto() -> u8 {
    90
}
fn default_corner_left_dto() -> String {
    "quick_note".into()
}
fn default_corner_right_dto() -> String {
    "screenshot_annot".into()
}

impl Default for ShellPrefsDto {
    fn default() -> Self {
        Self::from_unified(&UnifiedConfig::default())
    }
}

impl ShellPrefsDto {
    pub fn from_unified(c: &UnifiedConfig) -> Self {
        Self {
            skin: c.appearance.skin.clone(),
            accent: c.appearance.accent.clone(),
            wallpaper: c.appearance.wallpaper.clone(),
            auto_rotate: c.display.auto_rotate,
            dnd: c.notifications.dnd,
            dnd_fullscreen: c.notifications.dnd_fullscreen,
            dnd_schedule_enabled: c.notifications.dnd_schedule_enabled,
            dnd_start: c.notifications.dnd_start.clone(),
            dnd_end: c.notifications.dnd_end.clone(),
            lock_notif_mode: c.notifications.lock_notif_mode.clone(),
            banner_timeout_ms: c.notifications.banner_timeout_ms,
            seen_notif_apps: c.notifications.seen_apps.clone(),
            muted_notif_apps: c.notifications.muted_apps.clone(),
            standby_companion: c.power.standby_companion,
            night_light: c.display.night_light,
            reading_mode: c.display.reading_mode,
            high_refresh: c.display.high_refresh,
            pen_corners: c.input.pen_corners,
            pen_orb: c.input.pen_orb,
            corner_left: c.input.corner_left.clone(),
            corner_right: c.input.corner_right.clone(),
            win_width_presets: c.window.width_presets.clone(),
            aspect_locked_presets: c.window.aspect_locked_presets,
            keep_awake: c.power.keep_awake,
            keep_awake_persist: c.power.keep_awake_persist,
            dsi_hdr: c.display.hdr,
            cc_tiles: c.control_center.tiles.clone(),
            favorites: c.control_center.favorites.clone(),
            launch_mode: c.window.launch_mode.clone(),
            show_power_w: c.topbar.show_power_w,
            show_netspeed: c.topbar.show_netspeed,
            show_seconds: c.topbar.show_seconds,
            show_battery_pct: c.topbar.show_battery_pct,
            tray_collapse: c.topbar.tray_collapse,
            font_scale: c.appearance.font_scale,
            gaps: c.window.gaps,
            corner_radius: c.window.corner_radius,
            focus_ring: c.window.focus_ring,
            border_width: c.window.border_width,
            border_color: c.window.border_color.clone(),
            animation_speed: c.window.animation_speed,
            charge_limit: c.hardware.charge_limit,
        }
    }
    pub fn is_light_skin(&self) -> bool {
        matches!(self.skin.as_str(), "glass-light" | "solid-light")
    }

    pub fn accent_idx(&self) -> usize {
        ACCENT_IDS
            .iter()
            .position(|&id| id == self.accent.trim())
            .unwrap_or(0)
    }

    pub fn presets_csv(&self) -> String {
        self.win_width_presets
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn is_app_muted(&self, app_name: &str) -> bool {
        let target = app_name.trim();
        !target.is_empty()
            && self
                .muted_notif_apps
                .iter()
                .any(|m| m.eq_ignore_ascii_case(target) || m == target)
    }
}

pub async fn get_shell_prefs(_conn: &zbus::Connection) -> Option<ShellPrefsDto> {
    Some(ShellPrefsDto::from_unified(&config::load_or_migrate()))
}

pub fn parse_bool_pref(s: &str) -> Option<bool> {
    match s.trim() {
        "true" | "1" | "\"true\"" => Some(true),
        "false" | "0" | "\"false\"" => Some(false),
        _ => None,
    }
}

fn parse_b(s: &str) -> Option<bool> {
    parse_bool_pref(s)
}

fn parse_s(s: &str) -> String {
    serde_json::from_str::<String>(s).unwrap_or_else(|_| s.trim_matches('"').to_string())
}

fn parse_preset_tokens_str(s: &str) -> Option<Vec<u16>> {
    let inner = s.trim();
    let body = if inner.starts_with('[') || inner.ends_with(']') {
        let stripped = inner.strip_prefix('[')?.strip_suffix(']')?;
        if stripped.contains('[') || stripped.contains(']') {
            return None;
        }
        stripped
    } else {
        if inner.contains('[') || inner.contains(']') {
            return None;
        }
        inner
    };
    body.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .map(|t| {
            let num_part = t.strip_suffix('%').unwrap_or(t);
            if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            num_part.parse::<u16>().ok()
        })
        .collect()
}

pub fn parse_width_presets_input(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    let nums: Vec<u16> = if let Ok(v) = serde_json::from_str::<Vec<u16>>(trimmed) {
        v
    } else if let Ok(s) = serde_json::from_str::<String>(trimmed) {
        parse_preset_tokens_str(&s)?
    } else {
        parse_preset_tokens_str(trimmed)?
    };
    let mut cleaned: Vec<u8> = nums.into_iter().map(|n| n.clamp(20, 100) as u8).collect();
    cleaned.sort_unstable();
    cleaned.dedup();
    if !(2..=5).contains(&cleaned.len()) {
        return None;
    }
    Some(cleaned)
}

pub fn parse_hm_minutes(hm: &str) -> Option<u16> {
    let (h_s, m_s) = hm.trim().split_once(':')?;
    if h_s.len() != 2
        || m_s.len() != 2
        || !h_s.bytes().all(|b| b.is_ascii_digit())
        || !m_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let h: u16 = h_s.parse().ok()?;
    let m: u16 = m_s.parse().ok()?;
    if h >= 24 || m >= 60 {
        return None;
    }
    Some(h * 60 + m)
}

pub fn is_hm_in_window(now_mins: u16, start_hm: &str, end_hm: &str) -> bool {
    if now_mins >= 24 * 60 {
        return false;
    }
    let Some(s) = parse_hm_minutes(start_hm) else {
        return false;
    };
    let Some(e) = parse_hm_minutes(end_hm) else {
        return false;
    };
    if s == e {
        return false;
    }
    if s < e {
        now_mins >= s && now_mins < e
    } else {
        // Overnight span (e.g., 23:00 -> 07:30)
        now_mins >= s || now_mins < e
    }
}

/// Single source of truth for shell-pref key/value validation + `UnifiedConfig` update.
/// Shared by the shell (`ShellPrefs::apply_set_pref`) and settings (`set_shell_pref`).
/// Returns `false` (no mutation) on unknown key or invalid value. Strict rules mirror
/// the shell's original validator (reject, don't silently normalize, bad input).
pub fn apply_pref_kv(c: &mut UnifiedConfig, key: &str, value_json: &str) -> bool {
    let t = value_json.trim();
    match key.trim() {
        "skin" => {
            let s = parse_s(t);
            if !matches!(s.trim(), "glass-light" | "glass-dark" | "solid-light" | "solid-dark") {
                return false;
            }
            c.appearance.skin = s.trim().to_string();
        }
        "accent" => {
            let s = parse_s(t);
            if !ACCENT_IDS.contains(&s.trim()) {
                return false;
            }
            c.appearance.accent = s.trim().to_string();
        }
        "wallpaper" => {
            let s = parse_s(t);
            let clean = s.trim();
            if clean.is_empty() || clean.len() > 512 {
                return false;
            }
            c.appearance.wallpaper = clean.to_string();
        }
        "auto_rotate" => { let Some(b) = parse_b(t) else { return false; }; c.display.auto_rotate = b; }
        "night_light" => { let Some(b) = parse_b(t) else { return false; }; c.display.night_light = b; }
        "reading_mode" => { let Some(b) = parse_b(t) else { return false; }; c.display.reading_mode = b; }
        "high_refresh" | "high_refresh_144" => { let Some(b) = parse_b(t) else { return false; }; c.display.high_refresh = b; }
        "dsi_hdr" | "hdr" => { let Some(b) = parse_b(t) else { return false; }; c.display.hdr = b; }
        "standby_companion" => { let Some(b) = parse_b(t) else { return false; }; c.power.standby_companion = b; }
        "keep_awake" => { let Some(b) = parse_b(t) else { return false; }; c.power.keep_awake = b; }
        "keep_awake_persist" => { let Some(b) = parse_b(t) else { return false; }; c.power.keep_awake_persist = b; }
        "dnd" => { let Some(b) = parse_b(t) else { return false; }; c.notifications.dnd = b; }
        "dnd_fullscreen" => { let Some(b) = parse_b(t) else { return false; }; c.notifications.dnd_fullscreen = b; }
        "dnd_schedule_enabled" => { let Some(b) = parse_b(t) else { return false; }; c.notifications.dnd_schedule_enabled = b; }
        "pen_corners" => { let Some(b) = parse_b(t) else { return false; }; c.input.pen_corners = b; }
        "pen_orb" => { let Some(b) = parse_b(t) else { return false; }; c.input.pen_orb = b; }
        "aspect_locked_presets" => { let Some(b) = parse_b(t) else { return false; }; c.window.aspect_locked_presets = b; }
        "launch_mode" => {
            let s = parse_s(t);
            if !matches!(s.trim(), "new-col" | "stack" | "new-ws") {
                return false;
            }
            c.window.launch_mode = s.trim().to_string();
        }
        "win_width_presets" | "width_presets" => {
            let Some(p) = parse_width_presets_input(t) else { return false; };
            c.window.width_presets = p;
        }
        "cc_tiles" => {
            let Ok(v) = serde_json::from_str::<Vec<String>>(t) else { return false; };
            c.control_center.tiles = config::normalize_cc_tiles(&v);
        }
        "favorites" => {
            let Ok(v) = serde_json::from_str::<Vec<String>>(t) else { return false; };
            c.control_center.favorites = v;
        }
        "dnd_start" => {
            let s = parse_s(t);
            if parse_hm_minutes(&s).is_none() {
                return false;
            }
            c.notifications.dnd_start = s.trim().to_string();
        }
        "dnd_end" => {
            let s = parse_s(t);
            if parse_hm_minutes(&s).is_none() {
                return false;
            }
            c.notifications.dnd_end = s.trim().to_string();
        }
        "lock_notif_mode" => {
            let s = parse_s(t);
            if !matches!(s.trim(), "full" | "redact" | "hide") {
                return false;
            }
            c.notifications.lock_notif_mode = s.trim().to_string();
        }
        "banner_timeout_ms" => {
            let Ok(ms) = t.trim_matches('"').parse::<u32>() else { return false; };
            c.notifications.banner_timeout_ms = ms.clamp(1500, 15000);
        }
        "muted_notif_apps" => {
            let Ok(v) = serde_json::from_str::<Vec<String>>(t) else { return false; };
            c.notifications.muted_apps = v;
        }
        "seen_notif_apps" => {
            let Ok(v) = serde_json::from_str::<Vec<String>>(t) else { return false; };
            c.notifications.seen_apps = v;
        }
        "show_power_w" => { let Some(b) = parse_b(t) else { return false; }; c.topbar.show_power_w = b; }
        "show_netspeed" => { let Some(b) = parse_b(t) else { return false; }; c.topbar.show_netspeed = b; }
        "show_seconds" => { let Some(b) = parse_b(t) else { return false; }; c.topbar.show_seconds = b; }
        "show_battery_pct" => { let Some(b) = parse_b(t) else { return false; }; c.topbar.show_battery_pct = b; }
        "tray_collapse" => { let Some(b) = parse_b(t) else { return false; }; c.topbar.tray_collapse = b; }
        "font_scale" => {
            let Ok(v) = t.trim_matches('"').parse::<f32>() else { return false; };
            if !v.is_finite() { return false; }
            c.appearance.font_scale = v.clamp(0.8, 1.4);
        }
        "gaps" => {
            let Ok(v) = t.trim_matches('"').parse::<u16>() else { return false; };
            c.window.gaps = v.min(64);
        }
        "corner_radius" => {
            let Ok(v) = t.trim_matches('"').parse::<u16>() else { return false; };
            c.window.corner_radius = v.min(48);
        }
        "focus_ring" => { let Some(b) = parse_b(t) else { return false; }; c.window.focus_ring = b; }
        "border_width" => {
            let Ok(v) = t.trim_matches('"').parse::<u16>() else { return false; };
            c.window.border_width = v.min(12);
        }
        "border_color" => {
            let s = parse_s(t);
            if !config::is_hex_color(s.trim()) { return false; }
            c.window.border_color = s.trim().to_string();
        }
        "animation_speed" => {
            let Ok(v) = t.trim_matches('"').parse::<f32>() else { return false; };
            if !v.is_finite() { return false; }
            c.window.animation_speed = v.clamp(0.25, 3.0);
        }
        "charge_limit" => {
            let Ok(v) = t.trim_matches('"').parse::<u8>() else { return false; };
            if !(60..=100).contains(&v) { return false; }
            c.hardware.charge_limit = v;
        }
        "shortcuts" => {
            let Ok(v) = serde_json::from_str::<std::collections::HashMap<String, String>>(t)
            else {
                return false;
            };
            c.shortcuts.overrides = v;
        }
        "corner_left" => {
            let s = parse_s(t);
            if !config::CORNER_ACTIONS.iter().any(|&(id, _)| id == s.trim()) { return false; }
            c.input.corner_left = s.trim().to_string();
        }
        "corner_right" => {
            let s = parse_s(t);
            if !config::CORNER_ACTIONS.iter().any(|&(id, _)| id == s.trim()) { return false; }
            c.input.corner_right = s.trim().to_string();
        }
        _ => return false,
    }
    true
}

pub async fn set_shell_pref(conn: &zbus::Connection, key: &str, value_json: &str) -> bool {
    if key.trim() == "skin" {
        let s = parse_s(value_json.trim());
        if matches!(
            s.trim(),
            "glass-light" | "glass-dark" | "solid-light" | "solid-dark"
        ) {
            config::sync_desktop_color_scheme(s.trim());
        }
    }
    let mut handled = true;
    let res = config::mutate(|c| {
        handled = apply_pref_kv(c, key, value_json);
    });
    if handled && res.is_ok() {
        return true;
    }
    let Ok(reply) = conn
        .call_method(
            Some("fyi.tb520fu.Shell"),
            "/Shell",
            Some("fyi.tb520fu.Shell"),
            "SetPref",
            &(key, value_json),
        )
        .await
    else {
        return false;
    };
    reply.body().deserialize::<bool>().unwrap_or(false)
}

pub async fn send_test_notification(conn: &zbus::Connection) -> bool {
    let hints: HashMap<&str, Value<'_>> = HashMap::new();
    let actions: Vec<&str> = Vec::new();
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "系统设置",
            0u32,
            "preferences-system",
            "通知与专注测试",
            "桌面顶部横幅、通知中心与锁屏通知隐私均已正常联通。",
            actions,
            hints,
            4000i32,
        ),
    )
    .await
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_CONFIG_TOML: &str = include_str!("testdata/config.toml");

    #[test]
    fn parse_bool_pref_covers_valid_whitespace_and_invalid() {
        // 构造样例：合法布尔字面量、JSON 引号包裹与首尾空白
        for t in ["true", "1", "\"true\"", "  true \n", "\t1 "] {
            assert_eq!(parse_bool_pref(t), Some(true), "expected true for {t:?}");
        }
        for f in ["false", "0", "\"false\"", " false\n", " 0 "] {
            assert_eq!(parse_bool_pref(f), Some(false), "expected false for {f:?}");
        }
        // 构造样例：大小写变体、引号数字与非法文本
        for bad in ["", "   ", "TRUE", "False", "\"1\"", "\"0\"", "\" true \"", "yes", "no", "2", "-1"] {
            assert_eq!(parse_bool_pref(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn parse_width_presets_input_covers_formats_clamping_and_suspects() {
        // 平板真实样本：config.toml 默认列宽档位转 CSV 后可无损往返解析
        let real_dto = ShellPrefsDto::from_unified(&config::parse_config_str(REAL_CONFIG_TOML).unwrap());
        assert_eq!(parse_width_presets_input(&real_dto.presets_csv()), Some(vec![33, 50, 67, 100]));

        // 构造样例：JSON 数组、JSON 百分比字符串、乱序去重、2..=5 数量边界与 20..=100 限幅
        assert_eq!(parse_width_presets_input("[100, 50, 33, 50]"), Some(vec![33, 50, 100]));
        assert_eq!(parse_width_presets_input("\"25%, 50%, 75%, 100%\""), Some(vec![25, 50, 75, 100]));
        assert_eq!(parse_width_presets_input("20 100"), Some(vec![20, 100]));
        assert_eq!(parse_width_presets_input("5, 40, 60, 80, 500"), Some(vec![20, 40, 60, 80, 100]));

        // 构造样例：不足 2 档（含限幅后合并为 1 档）、超 5 档、负数/小数/溢出/非数字
        for bad in ["", "[]", "[50]", "[10, 15]", "20,30,40,50,60,70", "-20,50", "33.5,50", "70000,50", "abc,50"] {
            assert_eq!(parse_width_presets_input(bad), None, "expected None for {bad:?}");
        }

        // 构造样例：JSON 字符串内的成对方括号可正常解析，非对称/多重括号与多重百分号严格拒绝
        assert_eq!(parse_width_presets_input("\"[33, 50]\""), Some(vec![33, 50]));
        assert_eq!(parse_width_presets_input("[[[33%%%, 50"), None);
        assert_eq!(parse_width_presets_input("[33, 50"), None);
    }

    #[test]
    fn hm_minutes_and_window_cover_overnight_real_config_and_suspects() {
        // 平板真实样本：config.toml 勿扰时段 23:00 -> 07:30 跨午夜判定
        let real_cfg = config::parse_config_str(REAL_CONFIG_TOML).unwrap();
        let (s, e) = (&real_cfg.notifications.dnd_start, &real_cfg.notifications.dnd_end);
        assert_eq!(parse_hm_minutes(s), Some(23 * 60));
        assert_eq!(parse_hm_minutes(e), Some(7 * 60 + 30));
        assert!(!is_hm_in_window(22 * 60 + 59, s, e));
        assert!(is_hm_in_window(23 * 60, s, e));
        assert!(is_hm_in_window(0, s, e));
        assert!(is_hm_in_window(7 * 60 + 29, s, e));
        assert!(!is_hm_in_window(7 * 60 + 30, s, e));

        // 构造样例：22:00-07:00 跨午夜窗、日间窗、起止相等、边界 00:00/23:59 与非法时间（含 24:00）
        assert_eq!(parse_hm_minutes("00:00"), Some(0));
        assert_eq!(parse_hm_minutes("23:59"), Some(1439));
        for bad in ["", "24:00", "24:01", "12:60", "-1:00", "12:-5", "1200", "12:30:00", "12: 30"] {
            assert_eq!(parse_hm_minutes(bad), None, "expected None for {bad:?}");
        }
        assert!(is_hm_in_window(22 * 60, "22:00", "07:00"));
        assert!(is_hm_in_window(6 * 60 + 59, "22:00", "07:00"));
        assert!(!is_hm_in_window(7 * 60, "22:00", "07:00"));
        assert!(is_hm_in_window(9 * 60, "09:00", "17:00"));
        assert!(!is_hm_in_window(17 * 60, "09:00", "17:00"));
        assert!(!is_hm_in_window(22 * 60, "22:00", "22:00"));
        assert!(!is_hm_in_window(100, "24:00", "07:00"));
        assert!(!is_hm_in_window(100, "22:00", "24:00"));

        // 构造样例：严格要求两位无符号 HH:MM，并对 now_mins >= 1440 越界分钟数返回 false
        assert_eq!(parse_hm_minutes("7:5"), None);
        assert_eq!(parse_hm_minutes("+7:+5"), None);
        assert!(!is_hm_in_window(1440, "22:00", "07:00"));
        assert!(!is_hm_in_window(u16::MAX, "22:00", "07:00"));
    }
}
