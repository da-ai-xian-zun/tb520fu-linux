// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tb520fu_ui::color::{AccentColor, Skin};
use tb520fu_ui::widgets::BitmapIcon;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub use tb520fu_sys::bluetooth::{BtDevKind, BtPeripheral};
pub use tb520fu_sys::daemon::compute_bat_charging;
pub use tb520fu_sys::shell_prefs::{is_hm_in_window, parse_hm_minutes};

use crate::niri_ipc::set_dsi_transform;
use crate::notifications::{HwOsdCmd, ShellBusEvent};


fn default_true() -> bool {
    true
}

fn default_win_width_presets() -> Vec<u8> {
    vec![33, 50, 67, 100]
}

fn default_wallpaper_spec() -> String {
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

fn default_cc_tiles() -> Vec<String> {
    tb520fu_sys::config::DEFAULT_CC_TILES
        .iter()
        .map(|&s| s.to_string())
        .collect()
}

static LIVE_PREFS_SNAP: OnceLock<Mutex<ShellPrefs>> = OnceLock::new();
static EMITTED_PREFS_JSON: OnceLock<Mutex<Option<serde_json::Map<String, serde_json::Value>>>> =
    OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LaunchMode {
    #[default]
    NewCol,
    Stack,
    NewWs,
}

impl LaunchMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::NewCol => "新分栏",
            Self::Stack => "叠放",
            Self::NewWs => "新工作区",
        }
    }

    pub const ALL: [Self; 3] = [Self::NewCol, Self::Stack, Self::NewWs];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppCategory {
    #[default]
    All,
    Fav,
    Dev,
    Office,
    Media,
    System,
}

impl AppCategory {
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Fav,
        Self::Dev,
        Self::Office,
        Self::Media,
        Self::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Fav => "常用",
            Self::Dev => "开发与终端",
            Self::Office => "办公与笔记",
            Self::Media => "影音与创作",
            Self::System => "系统工具",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellPrefs {
    pub skin: Skin,
    #[serde(default)]
    pub accent: AccentColor,
    #[serde(default = "default_wallpaper_spec")]
    pub wallpaper: String,
    pub auto_rotate: bool,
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
    /// Bottom corner stylus/touch hotkeys — OFF by default per user spec!
    #[serde(default)]
    pub pen_corners: bool,
    /// Stylus floating quick-action orb — OFF by default per user spec!
    #[serde(default)]
    pub pen_orb: bool,
    #[serde(default = "default_corner_left_pref")]
    pub corner_left: String,
    #[serde(default = "default_corner_right_pref")]
    pub corner_right: String,
    #[serde(default)]
    pub live_captions: bool,
    #[serde(default)]
    pub launch_mode: LaunchMode,
    #[serde(default = "default_win_width_presets")]
    pub win_width_presets: Vec<u8>,
    #[serde(default = "default_true")]
    pub aspect_locked_presets: bool,
    #[serde(default)]
    pub keep_awake: bool,
    #[serde(default = "default_true")]
    pub keep_awake_persist: bool,
    #[serde(default = "default_true")]
    pub dsi_hdr: bool,
    #[serde(default = "default_cc_tiles")]
    pub cc_tiles: Vec<String>,
    pub favorites: Vec<String>,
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
    #[serde(default = "default_font_scale")]
    pub font_scale: f32,
}

fn default_font_scale() -> f32 {
    1.0
}
fn default_corner_left_pref() -> String {
    "quick_note".into()
}
fn default_corner_right_pref() -> String {
    "screenshot_annot".into()
}

impl Default for ShellPrefs {
    fn default() -> Self {
        Self {
            skin: Skin::GlassLight,
            accent: AccentColor::Blue,
            wallpaper: default_wallpaper_spec(),
            auto_rotate: true,
            dnd: false,
            dnd_fullscreen: true,
            dnd_schedule_enabled: false,
            dnd_start: default_dnd_start(),
            dnd_end: default_dnd_end(),
            lock_notif_mode: default_lock_notif_mode(),
            banner_timeout_ms: default_banner_timeout_ms(),
            seen_notif_apps: default_seen_notif_apps(),
            muted_notif_apps: Vec::new(),
            standby_companion: true,
            night_light: false,
            reading_mode: false,
            high_refresh: true,
            pen_corners: false,
            pen_orb: false,
            corner_left: default_corner_left_pref(),
            corner_right: default_corner_right_pref(),
            live_captions: false,
            launch_mode: LaunchMode::NewCol,
            win_width_presets: default_win_width_presets(),
            aspect_locked_presets: true,
            keep_awake: false,
            keep_awake_persist: true,
            dsi_hdr: true,
            cc_tiles: default_cc_tiles(),
            favorites: vec![
                "fyi.tb520fu.Settings".into(),
                "foot".into(),
                "firefox".into(),
                "chromium".into(),
                "org.gnome.Nautilus".into(),
                "mpv".into(),
                "code".into(),
            ],
            show_power_w: true,
            show_netspeed: false,
            show_seconds: false,
            show_battery_pct: true,
            tray_collapse: false,
            font_scale: 1.0,
        }
    }
}

pub fn cached_prefs_json() -> String {
    let guard = LIVE_PREFS_SNAP
        .get_or_init(|| Mutex::new(ShellPrefs::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    serde_json::to_string(&*guard).unwrap_or_else(|_| "{}".into())
}

pub fn current_lock_notif_mode() -> String {
    LIVE_PREFS_SNAP
        .get_or_init(|| Mutex::new(ShellPrefs::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lock_notif_mode
        .clone()
}

pub fn current_accent() -> AccentColor {
    LIVE_PREFS_SNAP
        .get_or_init(|| Mutex::new(ShellPrefs::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .accent
}

/// `(show_seconds, show_netspeed)` from the live prefs snapshot (sys poll thread).
pub fn live_topbar_flags() -> (bool, bool) {
    let g = LIVE_PREFS_SNAP
        .get_or_init(|| Mutex::new(ShellPrefs::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (g.show_seconds, g.show_netspeed)
}

/// HH:MM:SS variant of `format_local_clock` for the opt-in seconds display.
pub fn format_local_clock_hms() -> String {
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Combined rx+tx bytes/s across non-loopback interfaces from `/proc/net/dev`.
/// Single-flight state lives in a static: the sys poll thread is the only caller.
fn sample_net_speed_bps() -> u64 {
    static PREV: OnceLock<Mutex<(u64, u64)>> = OnceLock::new();
    let Ok(txt) = std::fs::read_to_string("/proc/net/dev") else {
        return 0;
    };
    let mut total: u64 = 0;
    for line in txt.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() >= 9 {
            total += f[0].parse::<u64>().unwrap_or(0) + f[8].parse::<u64>().unwrap_or(0);
        }
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut g = PREV
        .get_or_init(|| Mutex::new((total, now_ms)))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (prev_total, prev_ms) = *g;
    *g = (total, now_ms);
    let dt_ms = now_ms.saturating_sub(prev_ms);
    if dt_ms < 200 {
        return 0;
    }
    total.saturating_sub(prev_total) * 1000 / dt_ms
}

pub fn local_minutes_of_day() -> u16 {
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
    (tm.tm_hour.clamp(0, 23) as u16) * 60 + (tm.tm_min.clamp(0, 59) as u16)
}

pub fn validate_and_stage_set_pref(key: &str, value_json: &str) -> bool {
    let slot = LIVE_PREFS_SNAP.get_or_init(|| Mutex::new(ShellPrefs::default()));
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let mut candidate = guard.clone();
    if !candidate.apply_set_pref(key, value_json) {
        return false;
    }
    *guard = candidate;
    true
}

impl ShellPrefs {
    pub fn path() -> PathBuf {
        tb520fu_sys::config::config_path()
    }

    pub fn from_unified(c: &tb520fu_sys::config::UnifiedConfig) -> Self {
        let launch_mode = match c.window.launch_mode.as_str() {
            "stack" => LaunchMode::Stack,
            "new-ws" => LaunchMode::NewWs,
            _ => LaunchMode::NewCol,
        };
        Self {
            skin: Skin::from_name(&c.appearance.skin),
            accent: AccentColor::from_name(&c.appearance.accent),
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
            live_captions: false,
            launch_mode,
            win_width_presets: tb520fu_sys::config::normalize_width_presets(&c.window.width_presets),
            aspect_locked_presets: c.window.aspect_locked_presets,
            keep_awake: c.power.keep_awake,
            keep_awake_persist: c.power.keep_awake_persist,
            dsi_hdr: c.display.hdr,
            cc_tiles: tb520fu_sys::config::normalize_cc_tiles(&c.control_center.tiles),
            favorites: c.control_center.favorites.clone(),
            show_power_w: c.topbar.show_power_w,
            show_netspeed: c.topbar.show_netspeed,
            show_seconds: c.topbar.show_seconds,
            show_battery_pct: c.topbar.show_battery_pct,
            tray_collapse: c.topbar.tray_collapse,
            font_scale: c.appearance.font_scale,
        }
    }

    pub fn apply_to_unified(&self, c: &mut tb520fu_sys::config::UnifiedConfig) {
        c.appearance.skin = self.skin.as_str().into();
        c.appearance.accent = self.accent.as_str().into();
        c.appearance.wallpaper = self.wallpaper.clone();
        c.display.auto_rotate = self.auto_rotate;
        c.display.night_light = self.night_light;
        c.display.reading_mode = self.reading_mode;
        c.display.high_refresh = self.high_refresh;
        c.display.hdr = self.dsi_hdr;
        c.notifications.dnd = self.dnd;
        c.notifications.dnd_fullscreen = self.dnd_fullscreen;
        c.notifications.dnd_schedule_enabled = self.dnd_schedule_enabled;
        c.notifications.dnd_start = self.dnd_start.clone();
        c.notifications.dnd_end = self.dnd_end.clone();
        c.notifications.lock_notif_mode = self.lock_notif_mode.clone();
        c.notifications.banner_timeout_ms = self.banner_timeout_ms;
        c.notifications.seen_apps = self.seen_notif_apps.clone();
        c.notifications.muted_apps = self.muted_notif_apps.clone();
        c.power.standby_companion = self.standby_companion;
        c.power.keep_awake = self.keep_awake;
        c.power.keep_awake_persist = self.keep_awake_persist;
        c.input.pen_corners = self.pen_corners;
        c.input.pen_orb = self.pen_orb;
        c.input.corner_left = self.corner_left.clone();
        c.input.corner_right = self.corner_right.clone();
        c.window.launch_mode = match self.launch_mode {
            LaunchMode::NewCol => "new-col".into(),
            LaunchMode::Stack => "stack".into(),
            LaunchMode::NewWs => "new-ws".into(),
        };
        c.window.width_presets = self.normalized_width_presets();
        c.window.aspect_locked_presets = self.aspect_locked_presets;
        c.control_center.tiles = tb520fu_sys::config::normalize_cc_tiles(&self.cc_tiles);
        c.control_center.favorites = self.favorites.clone();
        c.topbar.show_power_w = self.show_power_w;
        c.topbar.show_netspeed = self.show_netspeed;
        c.topbar.show_seconds = self.show_seconds;
        c.topbar.show_battery_pct = self.show_battery_pct;
        c.topbar.tray_collapse = self.tray_collapse;
        c.appearance.font_scale = self.font_scale;
    }

    pub fn normalized_width_presets(&self) -> Vec<u8> {
        tb520fu_sys::config::normalize_width_presets(&self.win_width_presets)
    }

    pub fn preset_pct_to_proportion(pct: u8) -> f64 {
        tb520fu_sys::config::base_pct_to_proportion_100(pct)
    }

    pub fn effective_preset_proportion(&self, pct: u8, sw: f64, sh: f64) -> f64 {
        tb520fu_sys::config::effective_preset_pct(pct, self.aspect_locked_presets, sw, sh)
    }

    pub fn apply_set_pref(&mut self, key: &str, value_json: &str) -> bool {
        // Shell-only field not stored in UnifiedConfig — handle locally.
        if key.trim() == "live_captions" {
            return tb520fu_sys::shell_prefs::parse_bool_pref(value_json)
                .map(|v| self.live_captions = v)
                .is_some();
        }
        // Delegate to the shared strict validator (single source in tb520fu-sys),
        // round-tripping through UnifiedConfig; preserve shell-only live_captions.
        let saved_live_captions = self.live_captions;
        let mut c = tb520fu_sys::config::UnifiedConfig::default();
        self.apply_to_unified(&mut c);
        if !tb520fu_sys::shell_prefs::apply_pref_kv(&mut c, key, value_json) {
            return false;
        }
        *self = ShellPrefs::from_unified(&c);
        self.live_captions = saved_live_captions;
        true
    }

    pub fn is_app_muted(&self, app_name: &str) -> bool {
        let target = app_name.trim();
        !target.is_empty()
            && self
                .muted_notif_apps
                .iter()
                .any(|m| m.eq_ignore_ascii_case(target) || m == target)
    }

    pub fn record_seen_notif_app(&mut self, app_name: &str) -> bool {
        let clean = app_name.trim();
        if clean.is_empty() || self.seen_notif_apps.iter().any(|s| s == clean) {
            return false;
        }
        self.seen_notif_apps.push(clean.to_string());
        if self.seen_notif_apps.len() > 32 {
            self.seen_notif_apps.remove(0);
        }
        true
    }

    pub fn should_suppress_banner(
        &self,
        now_mins: u16,
        focused_fullscreen: bool,
        app_name: &str,
    ) -> bool {
        if self.dnd || self.is_app_muted(app_name) {
            return true;
        }
        if self.dnd_fullscreen && focused_fullscreen {
            return true;
        }
        if self.dnd_schedule_enabled && is_hm_in_window(now_mins, &self.dnd_start, &self.dnd_end) {
            return true;
        }
        false
    }

    pub fn sync_in_memory_snapshot(&self) {
        *LIVE_PREFS_SNAP
            .get_or_init(|| Mutex::new(self.clone()))
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.clone();
        if let Ok(serde_json::Value::Object(new_map)) = serde_json::to_value(self) {
            let mut prev_guard = EMITTED_PREFS_JSON
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut diffs: Vec<(String, String)> = Vec::new();
            if let Some(ref prev_map) = *prev_guard {
                for (k, v) in &new_map {
                    if prev_map.get(k) != Some(v) {
                        diffs.push((k.clone(), v.to_string()));
                    }
                }
            } else {
                for (k, v) in &new_map {
                    diffs.push((k.clone(), v.to_string()));
                }
            }
            *prev_guard = Some(new_map);
            drop(prev_guard);

            for (key, value_json) in diffs {
                let _ = send_async_bus_cmd(AsyncBusCmd::EmitPrefsChanged { key, value_json });
            }
        }
    }

    pub fn load() -> Self {
        let mut cfg = tb520fu_sys::config::load_or_migrate();
        if !cfg.power.keep_awake_persist && cfg.power.keep_awake {
            cfg.power.keep_awake = false;
            let _ = tb520fu_sys::config::mutate(|c| c.power.keep_awake = false);
        }
        let loaded = Self::from_unified(&cfg);
        *LIVE_PREFS_SNAP
            .get_or_init(|| Mutex::new(loaded.clone()))
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = loaded.clone();
        if let Ok(serde_json::Value::Object(map)) = serde_json::to_value(&loaded) {
            *EMITTED_PREFS_JSON
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(map);
        }
        loaded
    }

    pub fn save(&self) {
        let mut normalized = self.clone();
        normalized.win_width_presets = normalized.normalized_width_presets();
        normalized.cc_tiles = tb520fu_sys::config::normalize_cc_tiles(&normalized.cc_tiles);

        let _ = tb520fu_sys::config::mutate(|c| normalized.apply_to_unified(c));
        normalized.sync_in_memory_snapshot();
    }
}

#[derive(Clone)]
pub struct DesktopApp {
    pub id: String,
    pub name: String,
    pub exec_argv: Vec<String>,
    pub icon_name: String,
    pub categories: Vec<String>,
    pub icon: Option<BitmapIcon>,
}

impl std::fmt::Debug for DesktopApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopApp")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("exec_argv", &self.exec_argv)
            .field("icon_name", &self.icon_name)
            .field("categories", &self.categories)
            .field("icon", &self.icon.as_ref().map(|i| i.id))
            .finish()
    }
}

impl DesktopApp {
    pub fn matches_category(&self, cat: AppCategory, favs: &[String]) -> bool {
        match cat {
            AppCategory::All => true,
            AppCategory::Fav => favs.iter().any(|f| {
                self.id.eq_ignore_ascii_case(f)
                    || self.id.to_ascii_lowercase().contains(&f.to_ascii_lowercase())
            }),
            AppCategory::Dev => {
                self.categories.iter().any(|c| {
                    matches!(
                        c.as_str(),
                        "Development" | "IDE" | "TerminalEmulator" | "Engineering"
                    )
                }) || self.id.contains("foot")
                    || self.id.contains("code")
                    || self.id.contains("term")
            }
            AppCategory::Office => self.categories.iter().any(|c| {
                matches!(
                    c.as_str(),
                    "Office" | "Network" | "WebBrowser" | "TextEditor" | "Education"
                )
            }),
            AppCategory::Media => self.categories.iter().any(|c| {
                matches!(
                    c.as_str(),
                    "AudioVideo" | "Audio" | "Video" | "Graphics" | "Photography" | "Game"
                )
            }),
            AppCategory::System => self.categories.iter().any(|c| {
                matches!(
                    c.as_str(),
                    "System" | "Settings" | "Utility" | "FileTools" | "FileManager"
                )
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    pub signal: u8,
    pub active: bool,
    pub secured: bool,
    pub saved: bool,
}

pub const BYPASS_CHARGE_LIMIT_PCT: u8 = 90;

#[derive(Debug, Clone, PartialEq)]
pub struct SysSnapshot {
    pub time_hm: String,
    /// HH:MM:SS — only refreshed while `show_seconds` is on (avoids 1 Hz redraws otherwise).
    pub time_hms: String,
    /// Combined rx+tx rate, bytes/s — only refreshed while `show_netspeed` is on.
    pub net_speed_bps: u64,
    pub date_short: String,
    pub date_long: String,

    pub bat_pct: u8,
    pub bat_charging: bool,
    pub usb_online: bool,
    pub bat_watts: f32,
    pub bat_temp_c: f32,

    pub pen_docked: bool,
    pub pen_charging: bool,
    pub pen_pct: i32,
    pub pen_hover: bool,
    pub pen_action_seq: u64,
    pub pen_action_code: u16,

    pub brightness_pct: u8,
    pub autobright: bool,
    pub lux: f32,
    pub torch: bool,
    pub charge_limit: u8,

    pub volume_pct: u8,
    pub muted: bool,
    pub mic_muted: bool,

    pub wifi_on: bool,
    pub wifi_ssid: String,
    pub wifi_signal: u8,
    pub wifi_list: Vec<WifiNetwork>,

    pub bt_on: bool,
    pub bt_device: String,
    pub bt_peripherals: Vec<BtPeripheral>,

    pub power_profile: String, // "power-saver" | "balanced" | "performance"
    pub media_playing: bool,
    pub media_title: String,
    pub media_artist: String,
    pub screen_recording: bool,
}

impl Default for SysSnapshot {
    fn default() -> Self {
        Self {
            time_hm: "12:00".into(),
            time_hms: "12:00:00".into(),
            net_speed_bps: 0,
            date_short: "11月13日 周五".into(),
            date_long: "11月13日 星期五".into(),
            bat_pct: 86,
            bat_charging: false,
            usb_online: false,
            bat_watts: 4.2,
            bat_temp_c: 31.0,
            pen_docked: false,
            pen_charging: false,
            pen_pct: -1,
            pen_hover: false,
            pen_action_seq: 0,
            pen_action_code: 0,
            brightness_pct: 65,
            autobright: true,
            lux: 180.0,
            torch: false,
            charge_limit: 100,
            volume_pct: 55,
            muted: false,
            mic_muted: false,
            wifi_on: true,
            wifi_ssid: "Wi-Fi".into(),
            wifi_signal: 80,
            wifi_list: Vec::new(),
            bt_on: true,
            bt_device: String::new(),
            bt_peripherals: Vec::new(),
            power_profile: "balanced".into(),
            media_playing: false,
            media_title: String::new(),
            media_artist: String::new(),
            screen_recording: false,
        }
    }
}

impl SysSnapshot {
    /// Compare only fields that actually affect `StatusBar`, `Curtain`, or `Lockscreen` visuals,
    /// ignoring invisible sensor drift (`lux`, `bat_temp_c`, `pen_hover`, `pen_action_*`).
    pub fn ui_visible_eq(&self, other: &Self) -> bool {
        self.time_hm == other.time_hm
            && self.time_hms == other.time_hms
            && self.net_speed_bps / 1024 == other.net_speed_bps / 1024
            && self.date_short == other.date_short
            && self.date_long == other.date_long
            && self.bat_pct == other.bat_pct
            && self.bat_charging == other.bat_charging
            && self.usb_online == other.usb_online
            && {
                let w1 = if self.bat_watts.is_finite() { (self.bat_watts * 10.0).round() as i32 } else { i32::MIN };
                let w2 = if other.bat_watts.is_finite() { (other.bat_watts * 10.0).round() as i32 } else { i32::MIN };
                w1 == w2
            }
            && self.pen_docked == other.pen_docked
            && self.pen_charging == other.pen_charging
            && self.pen_pct == other.pen_pct
            && self.brightness_pct == other.brightness_pct
            && self.autobright == other.autobright
            && self.torch == other.torch
            && self.charge_limit == other.charge_limit
            && self.volume_pct == other.volume_pct
            && self.muted == other.muted
            && self.mic_muted == other.mic_muted
            && self.wifi_on == other.wifi_on
            && self.wifi_ssid == other.wifi_ssid
            && self.wifi_signal == other.wifi_signal
            && self.wifi_list == other.wifi_list
            && self.bt_on == other.bt_on
            && self.bt_device == other.bt_device
            && self.bt_peripherals == other.bt_peripherals
            && self.power_profile == other.power_profile
            && self.media_playing == other.media_playing
            && self.media_title == other.media_title
            && self.media_artist == other.media_artist
            && self.screen_recording == other.screen_recording
    }

    /// Returns connected peripherals ordered strictly per user spec:
    /// 1. Official Stylus (`Lenovo Tab Pen Plus`, Qi docked or BLE connected) ALWAYS #1.
    /// 2. Other connected Bluetooth peripherals sorted by ascending remaining battery `%`
    ///    (`None` after known percentages), tie-broken by `BtDevKind` then `name`.
    pub fn sorted_topbar_peripherals(&self) -> Vec<BtPeripheral> {
        tb520fu_sys::bluetooth::sort_topbar_peripherals(
            self.bt_on,
            &self.bt_peripherals,
            self.pen_docked,
            self.pen_charging,
            self.pen_pct,
        )
    }
}

pub fn format_local_clock() -> (String, String, String) {
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
    let wday_short = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"]
        .get(tm.tm_wday.clamp(0, 6) as usize)
        .copied()
        .unwrap_or("周一");
    let wday_long = [
        "星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六",
    ]
    .get(tm.tm_wday.clamp(0, 6) as usize)
    .copied()
    .unwrap_or("星期一");
    let hm = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
    let ds = format!("{}月{}日 {}", tm.tm_mon + 1, tm.tm_mday, wday_short);
    let dl = format!("{}月{}日 {}", tm.tm_mon + 1, tm.tm_mday, wday_long);
    (hm, ds, dl)
}

/// Write `/run/user/$UID/tb520fu-display-ctl` for Niri's DRM CRTC CTM hook (Night Light + Grayscale Reading Mode)
/// and sync `DSI-1` refresh rate (`120Hz` high-refresh vs `60Hz` power-save).
pub fn sync_display_ctm_and_hz(prefs: &ShellPrefs, pen_hover: bool) {
    let uid = unsafe { libc::getuid() };
    let ctl_path = format!("/run/user/{uid}/tb520fu-display-ctl");
    let tmp_path = format!("{ctl_path}.tmp");
    let content = format!(
        "night_light={}\nreading_mode={}\n",
        if prefs.night_light { 1 } else { 0 },
        if prefs.reading_mode { 1 } else { 0 },
    );
    if fs::write(&tmp_path, content).is_ok() {
        let _ = fs::rename(&tmp_path, &ctl_path);
    }

    // high_refresh ON -> dynamic 120/60/30 Hz in tb520fu-tuned; OFF -> pinned 60 Hz.
    // tb520fu-tuned is the single runtime refresh-rate arbiter (avoids racing Niri Mode IPC).
    let high_refresh = prefs.high_refresh;
    let _ = pen_hover;
    std::thread::spawn(move || {
        let _ = tb520fu_sys::daemon::set_high_refresh(high_refresh);
    });
}

static PENDING_VOL_PCT: std::sync::atomic::AtomicI16 = std::sync::atomic::AtomicI16::new(-1);
static PENDING_BRI_PCT: std::sync::atomic::AtomicI16 = std::sync::atomic::AtomicI16::new(-1);
static LAST_VOL_DRAG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_BRI_DRAG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_GPU_BOOST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn mono_millis() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn is_vol_drag_recent() -> bool {
    PENDING_VOL_PCT.load(std::sync::atomic::Ordering::Relaxed) >= 0
        || mono_millis().saturating_sub(LAST_VOL_DRAG_MS.load(std::sync::atomic::Ordering::Relaxed))
            < 450
}

pub fn is_bri_drag_recent() -> bool {
    PENDING_BRI_PCT.load(std::sync::atomic::Ordering::Relaxed) >= 0
        || mono_millis().saturating_sub(LAST_BRI_DRAG_MS.load(std::sync::atomic::Ordering::Relaxed))
            < 450
}

pub fn set_brightness_pct(pct: u8) {
    let p = pct.clamp(1, 100);
    LAST_BRI_DRAG_MS.store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
    let prev = PENDING_BRI_PCT.swap(p as i16, std::sync::atomic::Ordering::AcqRel);
    if ASYNC_BUS_TX.get().is_some() {
        if prev < 0 {
            let _ = send_async_bus_cmd(AsyncBusCmd::FlushSliders);
        }
    } else {
        let _ = PENDING_BRI_PCT.swap(-1, std::sync::atomic::Ordering::AcqRel);
        std::thread::spawn(move || tb520fu_sys::daemon::set_brightness_with_fallback(p));
    }
}

pub fn set_autobright(on: bool) {
    LAST_BRI_DRAG_MS.store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
    let _ = tb520fu_sys::config::mutate(|c| c.hardware.autobright = on);
    if !send_async_bus_cmd(AsyncBusCmd::SetAutobright(on)) {
        std::thread::spawn(move || tb520fu_sys::daemon::set_autobright_fast(on));
    }
}

pub fn toggle_torch() {
    if !send_async_bus_cmd(AsyncBusCmd::ToggleTorch) {
        std::thread::spawn(tb520fu_sys::daemon::toggle_torch_fast);
    }
}

pub fn set_charge_limit(limit: u8) {
    let _ = tb520fu_sys::config::mutate(|c| c.hardware.charge_limit = limit.clamp(50, 100));
    if !send_async_bus_cmd(AsyncBusCmd::SetChargeLimit(limit)) {
        std::thread::spawn(move || tb520fu_sys::daemon::set_charge_limit_fast(limit));
    }
}

pub fn set_volume_pct(pct: u8) {
    let p = pct.min(100);
    LAST_VOL_DRAG_MS.store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
    let prev = PENDING_VOL_PCT.swap(p as i16, std::sync::atomic::Ordering::AcqRel);
    if ASYNC_BUS_TX.get().is_some() {
        if prev < 0 {
            let _ = send_async_bus_cmd(AsyncBusCmd::FlushSliders);
        }
    } else {
        let _ = PENDING_VOL_PCT.swap(-1, std::sync::atomic::Ordering::AcqRel);
        std::thread::spawn(move || tb520fu_sys::audio::set_output_volume_raw(p));
    }
}

pub fn toggle_mute() {
    LAST_VOL_DRAG_MS.store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
    if !send_async_bus_cmd(AsyncBusCmd::ToggleMute) {
        std::thread::spawn(tb520fu_sys::audio::toggle_output_mute);
    }
}

pub fn toggle_mic_mute() {
    LAST_VOL_DRAG_MS.store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
    if !send_async_bus_cmd(AsyncBusCmd::ToggleMicMute) {
        std::thread::spawn(tb520fu_sys::audio::toggle_mic_mute);
    }
}

pub fn shell_ctrl_sock_path() -> String {
    if let Ok(rdir) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = rdir.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{trimmed}/tb520fu-shell.sock");
        }
    }
    let uid = unsafe { libc::getuid() };
    format!("/run/user/{uid}/tb520fu-shell.sock")
}

pub fn send_shell_ctrl_sock(cmd_line: &str) -> bool {
    let path = shell_ctrl_sock_path();
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(40)));
    let mut msg = cmd_line.trim().to_string();
    msg.push('\n');
    stream.write_all(msg.as_bytes()).is_ok()
}

pub(crate) fn parse_shell_ctrl_line(line: &str) -> Option<ShellBusEvent> {
    let mut parts = line.split_whitespace();
    let verb = parts.next()?;
    match verb {
        "vol" => {
            let delta = parts.next()?.parse::<i8>().ok()?;
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::VolumeDelta(delta)))
        }
        "mute" => Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::ToggleMute)),
        "mic-mute" => Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::ToggleMicMute)),
        "bri" => {
            let delta = parts.next()?.parse::<i8>().ok()?;
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::BrightnessDelta(
                delta,
            )))
        }
        "lock" => Some(ShellBusEvent::LockRequested),
        // No unauthenticated `"unlock"` over user ctrl socket: unlock only via PAM or system logind.
        "standby" => Some(ShellBusEvent::StartStandby),
        "console" | "control-center" => Some(ShellBusEvent::ToggleControlCenter),
        "notifications" => Some(ShellBusEvent::ToggleNotifications),
        "close" | "dismiss" => Some(ShellBusEvent::DismissOverlays),
        "annot" => Some(ShellBusEvent::StartAnnot),
        "quicknote" => Some(ShellBusEvent::ToggleQuickNote),
        "clipboard" => Some(ShellBusEvent::ToggleClipboard),
        "record" | "screen-record" => Some(ShellBusEvent::ToggleScreenRecord),
        "win-menu" => {
            let win_id = parts.next()?.parse::<u64>().ok()?;
            let cx = parts.next()?.parse::<f32>().ok().filter(|v| v.is_finite())?;
            let ty = parts.next()?.parse::<f32>().ok().filter(|v| v.is_finite())?;
            let is_floating = parts
                .next()
                .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            Some(ShellBusEvent::OpenWindowMenu {
                win_id,
                cx,
                ty,
                is_floating,
            })
        }
        "curtain-swipe-begin" => Some(ShellBusEvent::CurtainSwipeBegin),
        "curtain-swipe" => {
            let dy = parts.next()?.parse::<f32>().ok().filter(|v| v.is_finite())?;
            Some(ShellBusEvent::CurtainSwipeUpdate(dy))
        }
        "curtain-swipe-end" => Some(ShellBusEvent::CurtainSwipeEnd),
        "width-presets" => {
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                return None;
            }
            let val = rest.join(",");
            tb520fu_sys::shell_prefs::parse_width_presets_input(&val)?;
            Some(ShellBusEvent::SetPref {
                key: "win_width_presets".into(),
                value_json: val,
            })
        }
        "set-pref" => {
            let key = parts.next()?.to_string();
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                return None;
            }
            Some(ShellBusEvent::SetPref {
                key,
                value_json: rest.join(" "),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod g30_fix_02_ctrl_tests {
    use super::*;

    #[test]
    fn ctrl_parser_rejects_nan_infinity_and_ui_visible_tracks_recording() {
        assert!(parse_shell_ctrl_line("curtain-swipe NaN").is_none());
        assert!(parse_shell_ctrl_line("curtain-swipe inf").is_none());
        assert!(parse_shell_ctrl_line("win-menu 7 NaN 20.0 1").is_none());
        assert!(parse_shell_ctrl_line("win-menu 7 10.0 -inf 0").is_none());

        let a = SysSnapshot::default();
        let mut b = a.clone();
        b.screen_recording = true;
        assert!(!a.ui_visible_eq(&b));
    }
}

/// ZUI 18.5-native Pogo touchpad physical top-edge 2-finger pull-down watcher:
/// Opens `/dev/input/by-path/platform-888000.serial-event-mouse` read-only (no `EVIOCGRAB`,
/// hot-plug resilient across Pogo dock/undock) and emits 1:1 `TouchpadEdgePull` events
/// whenever 2 fingers touch down in the top strip (`ABS_MT_POSITION_Y <= 295`, top ~11.5mm)
/// and pull downward — regardless of where the cursor currently sits on screen!
fn spawn_pogo_touchpad_edge_listener(
    bus_tx: mpsc::Sender<ShellBusEvent>,
    wakeup_fd: Option<i32>,
) {
    let _ = std::thread::Builder::new()
        .name("tb520fu-pogo-edge".into())
        .spawn(move || {
            use crate::statusbar::PullWing;
            use std::os::unix::io::AsRawFd;

            const DEV_PATH: &str = "/dev/input/by-path/platform-888000.serial-event-mouse";
            const EV_SYN: u16 = 0x00;
            const SYN_REPORT: u16 = 0x00;
            const EV_KEY: u16 = 0x01;
            const BTN_LEFT: u16 = 0x110;
            const EV_ABS: u16 = 0x03;
            const ABS_MT_SLOT: u16 = 0x2f;
            const ABS_MT_POSITION_X: u16 = 0x35;
            const ABS_MT_POSITION_Y: u16 = 0x36;
            const ABS_MT_TRACKING_ID: u16 = 0x39;
            // `0..3211` X (`1605` midpoint), `0..1879` Y (`<= 295` = top ~11.8mm edge below spacebar).
            const TOP_EDGE_MAX_Y: i32 = 295;
            const X_MIDPOINT: i32 = 1605;

            #[derive(Clone, Copy, Default)]
            struct MtSlot {
                active: bool,
                has_start_x: bool,
                has_start_y: bool,
                x: i32,
                y: i32,
                start_x: i32,
                start_y: i32,
            }

            #[repr(C)]
            #[derive(Default)]
            struct InputAbsInfo {
                value: i32,
                minimum: i32,
                maximum: i32,
                fuzz: i32,
                flat: i32,
                resolution: i32,
            }

            loop {
                let Ok(file) = fs::File::open(DEV_PATH) else {
                    std::thread::sleep(Duration::from_millis(2500));
                    continue;
                };
                let fd = file.as_raw_fd();

                // Query current kernel MT slot so opening mid-touch never misattributes slot 0.
                let mut cur_slot: usize = 0;
                let mut abs_info = InputAbsInfo::default();
                let eviocgabs_slot: libc::c_ulong = ((2usize << 30)
                    | (std::mem::size_of::<InputAbsInfo>() << 16)
                    | ((b'E' as usize) << 8)
                    | (0x40usize + ABS_MT_SLOT as usize))
                    as libc::c_ulong;
                if unsafe { libc::ioctl(fd, eviocgabs_slot, &mut abs_info) } >= 0 {
                    cur_slot = (abs_info.value.clamp(0, 3)) as usize;
                }

                let mut slots = [MtSlot::default(); 4];
                let mut disarmed = false;
                let mut engaged = false;
                let mut swipe3_fired = false;
                let mut btn_down = false;
                let mut wing = PullWing::Right;
                let mut last_frac: f32 = 0.0;
                let mut last_vel: f32 = 0.0;
                let mut last_t = Instant::now();
                let mut buf = [0u8; std::mem::size_of::<libc::input_event>() * 16];

                loop {
                    let n = unsafe {
                        libc::read(
                            fd,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if n <= 0 {
                        if n < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                        }
                        break;
                    }
                    let ev_size = std::mem::size_of::<libc::input_event>();
                    let count = (n as usize) / ev_size;
                    for i in 0..count {
                        let ev: libc::input_event = unsafe {
                            std::ptr::read_unaligned(
                                buf.as_ptr().add(i * ev_size) as *const libc::input_event
                            )
                        };
                        match (ev.type_, ev.code) {
                            (EV_ABS, ABS_MT_SLOT) => {
                                cur_slot = (ev.value.clamp(0, 3)) as usize;
                            }
                            (EV_ABS, ABS_MT_TRACKING_ID) => {
                                if ev.value >= 0 {
                                    slots[cur_slot] = MtSlot {
                                        active: true,
                                        ..MtSlot::default()
                                    };
                                } else {
                                    slots[cur_slot].active = false;
                                }
                            }
                            (EV_ABS, ABS_MT_POSITION_X) => {
                                let s = &mut slots[cur_slot];
                                s.x = ev.value;
                                if s.active && !s.has_start_x {
                                    s.start_x = ev.value;
                                    s.has_start_x = true;
                                }
                            }
                            (EV_ABS, ABS_MT_POSITION_Y) => {
                                let s = &mut slots[cur_slot];
                                s.y = ev.value;
                                if s.active && !s.has_start_y {
                                    s.start_y = ev.value;
                                    s.has_start_y = true;
                                }
                            }
                            (EV_KEY, BTN_LEFT) => {
                                if ev.value == 1 {
                                    btn_down = true;
                                } else if ev.value == 0 && btn_down {
                                    btn_down = false;
                                    let _ = bus_tx.send(ShellBusEvent::TouchpadLockWake);
                                    wake_fd(wakeup_fd);
                                }
                            }
                            (EV_SYN, SYN_REPORT) => {
                                let mut active_idxs = [0usize; 4];
                                let mut active_n = 0usize;
                                for (si, s) in slots.iter().enumerate() {
                                    if s.active && s.has_start_x && s.has_start_y {
                                        active_idxs[active_n] = si;
                                        active_n += 1;
                                    }
                                }
                                let raw_active = slots.iter().filter(|s| s.active).count();

                                if raw_active == 0 {
                                    if engaged {
                                        let _ = bus_tx.send(ShellBusEvent::TouchpadEdgePull {
                                            wing,
                                            frac: last_frac,
                                            velocity: last_vel,
                                            finished: true,
                                        });
                                        wake_fd(wakeup_fd);
                                    }
                                    engaged = false;
                                    disarmed = false;
                                    swipe3_fired = false;
                                    last_frac = 0.0;
                                    last_vel = 0.0;
                                    continue;
                                }

                                if raw_active >= 3 {
                                    if engaged {
                                        let _ = bus_tx.send(ShellBusEvent::TouchpadEdgePull {
                                            wing,
                                            frac: last_frac,
                                            velocity: last_vel,
                                            finished: true,
                                        });
                                        wake_fd(wakeup_fd);
                                        engaged = false;
                                    }
                                    if !swipe3_fired && active_n >= 3 {
                                        let mut dy_sum = 0i32;
                                        for &idx in &active_idxs[..active_n] {
                                            dy_sum += slots[idx].y - slots[idx].start_y;
                                        }
                                        let avg_dy = (dy_sum as f32) / (active_n as f32);
                                        if avg_dy <= -110.0 {
                                            swipe3_fired = true;
                                            let _ = bus_tx.send(ShellBusEvent::TouchpadLockWake);
                                            wake_fd(wakeup_fd);
                                        }
                                    }
                                    disarmed = true;
                                    continue;
                                }

                                if engaged && active_n < 2 {
                                    let _ = bus_tx.send(ShellBusEvent::TouchpadEdgePull {
                                        wing,
                                        frac: last_frac,
                                        velocity: last_vel,
                                        finished: true,
                                    });
                                    wake_fd(wakeup_fd);
                                    engaged = false;
                                    disarmed = true;
                                    continue;
                                }

                                if !disarmed && active_n == 2 {
                                    let a = slots[active_idxs[0]];
                                    let b = slots[active_idxs[1]];
                                    let both_top =
                                        a.start_y <= TOP_EDGE_MAX_Y && b.start_y <= TOP_EDGE_MAX_Y;
                                    if !both_top {
                                        disarmed = true;
                                        continue;
                                    }
                                    let avg_dy =
                                        ((a.y - a.start_y) + (b.y - b.start_y)) as f32 * 0.5;
                                    let avg_dx =
                                        ((a.x - a.start_x) + (b.x - b.start_x)) as f32 * 0.5;
                                    if !engaged {
                                        if avg_dx.abs() > 140.0 && avg_dx.abs() > avg_dy.abs() * 1.15
                                        {
                                            disarmed = true;
                                            continue;
                                        }
                                        if avg_dy >= 95.0 && avg_dy >= avg_dx.abs() {
                                            engaged = true;
                                            let avg_x0 = (a.start_x + b.start_x) / 2;
                                            wing = if avg_x0 < X_MIDPOINT {
                                                PullWing::Left
                                            } else {
                                                PullWing::Right
                                            };
                                            last_frac = ((avg_dy - 65.0) / 1120.0).clamp(0.02, 1.0);
                                            last_vel = 420.0;
                                            last_t = Instant::now();
                                            let _ = bus_tx.send(ShellBusEvent::TouchpadEdgePull {
                                                wing,
                                                frac: last_frac,
                                                velocity: last_vel,
                                                finished: false,
                                            });
                                            wake_fd(wakeup_fd);
                                        }
                                    } else {
                                        let now = Instant::now();
                                        let dt = now
                                            .duration_since(last_t)
                                            .as_secs_f32()
                                            .clamp(0.001, 0.08);
                                        last_t = now;
                                        let frac = ((avg_dy - 65.0) / 1120.0).clamp(0.015, 1.0);
                                        let inst_vel = ((frac - last_frac) * 920.0) / dt;
                                        last_vel = last_vel * 0.45 + inst_vel * 0.55;
                                        last_frac = frac;
                                        let _ = bus_tx.send(ShellBusEvent::TouchpadEdgePull {
                                            wing,
                                            frac,
                                            velocity: last_vel,
                                            finished: false,
                                        });
                                        wake_fd(wakeup_fd);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                std::thread::sleep(Duration::from_millis(2000));
            }
        });
}

pub fn set_logind_locked_hint(locked: bool) {
    let _ = send_async_bus_cmd(AsyncBusCmd::SetLogindLockedHint(locked, None));
}

/// Synchronously flush `org.freedesktop.login1.Session.SetLockedHint(locked)` (up to 350 ms)
/// so isolated `tb520fu-lock` reliably updates logind before exiting.
pub fn set_logind_locked_hint_sync(locked: bool) {
    let (tx, rx) = mpsc::sync_channel(1);
    if send_async_bus_cmd(AsyncBusCmd::SetLogindLockedHint(locked, Some(tx))) {
        let _ = rx.recv_timeout(Duration::from_millis(350));
    }
}

pub fn unlock_logind_session() {
    if !send_async_bus_cmd(AsyncBusCmd::UnlockLogindSession) {
        std::thread::spawn(|| {
            let _ = Command::new("loginctl").arg("unlock-session").status();
        });
    }
}

/// Request a transient `422 MHz` Adreno 750 floor boost during interactive shell/overview animations
/// (rate-limited on the UI thread to `<= 1` async send per `240 ms`; `0.0 ms` UI wait).
pub fn request_gpu_boost(duration_ms: u16) {
    let now = mono_millis();
    let last = LAST_GPU_BOOST_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < 240 {
        return;
    }
    LAST_GPU_BOOST_MS.store(now, std::sync::atomic::Ordering::Relaxed);
    let _ = send_async_bus_cmd(AsyncBusCmd::GpuBoost(duration_ms));
}

pub fn set_waydroid_active(active: bool) {
    if !send_async_bus_cmd(AsyncBusCmd::SetWaydroidActive(active)) {
        std::thread::spawn(move || tb520fu_sys::daemon::set_waydroid_active_fast(active));
    }
}

#[derive(Debug, Clone)]
pub enum AsyncBusCmd {
    SetWifiEnabled(bool),
    TriggerWifiScan,
    ConnectWifi {
        ssid: String,
        password: Option<String>,
    },
    SetBtEnabled(bool),
    SetBtDiscovery(bool),
    ToggleBtDevice {
        mac: String,
        disconnect: bool,
        paired: bool,
    },
    MediaCmd(&'static str),
    FlushSliders,
    SetAutobright(bool),
    ToggleTorch,
    SetChargeLimit(u8),
    ToggleMute,
    ToggleMicMute,
    SetLogindLockedHint(bool, Option<mpsc::SyncSender<bool>>),
    UnlockLogindSession,
    GpuBoost(u16),
    SetWaydroidActive(bool),
    EmitPrefsChanged { key: String, value_json: String },
}

static ASYNC_BUS_TX: OnceLock<tokio::sync::mpsc::UnboundedSender<AsyncBusCmd>> = OnceLock::new();
static BT_DISCOVERING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn send_async_bus_cmd(cmd: AsyncBusCmd) -> bool {
    if let Some(tx) = ASYNC_BUS_TX.get() {
        tx.send(cmd).is_ok()
    } else {
        false
    }
}

pub fn set_wifi_enabled(on: bool) {
    if !send_async_bus_cmd(AsyncBusCmd::SetWifiEnabled(on)) {
        std::thread::spawn(move || tb520fu_sys::wifi::set_wifi_enabled(on));
    }
}

pub fn trigger_wifi_scan() {
    if !send_async_bus_cmd(AsyncBusCmd::TriggerWifiScan) {
        std::thread::spawn(tb520fu_sys::wifi::trigger_wifi_scan);
    }
}

pub fn connect_wifi_ssid(ssid: String) {
    if !send_async_bus_cmd(AsyncBusCmd::ConnectWifi {
        ssid: ssid.clone(),
        password: None,
    }) {
        std::thread::spawn(move || {
            tb520fu_sys::wifi::connect_wifi(&ssid, None);
        });
    }
}

pub fn connect_wifi_with_password(ssid: String, password: String) {
    if !send_async_bus_cmd(AsyncBusCmd::ConnectWifi {
        ssid: ssid.clone(),
        password: Some(password.clone()),
    }) {
        std::thread::spawn(move || {
            tb520fu_sys::wifi::connect_wifi(&ssid, Some(&password));
        });
    }
}

pub fn set_bt_enabled(on: bool) {
    if !on {
        BT_DISCOVERING.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    if !send_async_bus_cmd(AsyncBusCmd::SetBtEnabled(on)) {
        let arg = if on { "on" } else { "off" };
        std::thread::spawn(move || {
            let _ = Command::new("bluetoothctl").args(["power", arg]).status();
        });
    }
}

pub fn set_bt_discovery(active: bool) {
    let prev = BT_DISCOVERING.swap(active, std::sync::atomic::Ordering::Relaxed);
    if prev != active || active {
        let _ = send_async_bus_cmd(AsyncBusCmd::SetBtDiscovery(active));
    }
}

pub fn is_bt_discovering() -> bool {
    BT_DISCOVERING.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn toggle_bt_device_mac(mac: String, currently_connected: bool, paired: bool) {
    if mac.is_empty() || mac == "QI:PEN" {
        return;
    }
    if !send_async_bus_cmd(AsyncBusCmd::ToggleBtDevice {
        mac: mac.clone(),
        disconnect: currently_connected,
        paired,
    }) {
        std::thread::spawn(move || {
            if currently_connected {
                let _ = Command::new("bluetoothctl")
                    .args(["disconnect", &mac])
                    .status();
            } else {
                if !paired {
                    let _ = Command::new("bluetoothctl").args(["pair", &mac]).status();
                    let _ = Command::new("bluetoothctl").args(["trust", &mac]).status();
                }
                let _ = Command::new("bluetoothctl")
                    .args(["connect", &mac])
                    .status();
            }
        });
    }
}

pub fn system_poweroff() {
    std::thread::spawn(|| {
        if !tb520fu_sys::daemon::power_off_fast() {
            let _ = Command::new("systemctl").arg("poweroff").status();
        }
    });
}

pub fn system_reboot() {
    std::thread::spawn(|| {
        if !tb520fu_sys::daemon::reboot_fast() {
            let _ = Command::new("systemctl").arg("reboot").status();
        }
    });
}

pub fn system_reboot_android() {
    std::thread::spawn(|| {
        if !tb520fu_sys::daemon::reboot_android_fast() {
            let _ = Command::new("/usr/local/sbin/reboot-to-android").status();
        }
    });
}

pub fn adjust_brightness_via_daemon(delta: i8) -> bool {
    tb520fu_sys::daemon::adjust_brightness_delta_fast(delta)
}

pub fn media_cmd(cmd: &'static str) {
    if !send_async_bus_cmd(AsyncBusCmd::MediaCmd(cmd)) {
        std::thread::spawn(move || {
            let _ = Command::new("playerctl").arg(cmd).status();
        });
    }
}

pub fn open_system_settings() {
    open_system_settings_page(None);
}

pub fn open_system_settings_page(page: Option<&'static str>) {
    std::thread::spawn(move || {
        if std::path::Path::new("/usr/local/bin/tb520fu-settings").exists() {
            let mut cmd = Command::new("taskset");
            cmd.args(["-c", "2-7", "/usr/local/bin/tb520fu-settings"]);
            if let Some(p) = page {
                cmd.args(["--page", p]);
            }
            if cmd.spawn().is_ok() {
                return;
            }
        }
        for bin in ["tb520fu-settings", "gnome-control-center", "nm-connection-editor", "pavucontrol", "foot"] {
            let mut cmd = Command::new(bin);
            if bin == "tb520fu-settings" {
                if let Some(p) = page {
                    cmd.args(["--page", p]);
                }
            }
            if cmd.spawn().is_ok() {
                break;
            }
        }
    });
}

#[inline]
fn wake_fd(wakeup_fd: Option<i32>) {
    if let Some(fd) = wakeup_fd {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
        }
    }
}

fn update_shared_sys(
    shared: &Arc<Mutex<SysSnapshot>>,
    wakeup_fd: Option<i32>,
    mutate: impl FnOnce(&mut SysSnapshot),
) {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    let before = guard.clone();
    mutate(&mut guard);
    let changed = *guard != before;
    drop(guard);
    if changed {
        wake_fd(wakeup_fd);
    }
}

/// Pure in-process clock + sysfs battery + `/run/tb520fu-daemon.sock` Unix socket read (`0` child processes!),
/// delegating all hardware/battery/bypass math to `tb520fu-sys::daemon`.
fn poll_inprocess_hw_and_clock(prev: &mut SysSnapshot) {
    let (hm, ds, dl) = format_local_clock();
    prev.time_hm = hm;
    prev.date_short = ds;
    prev.date_long = dl;
    let (want_secs, want_net) = live_topbar_flags();
    if want_secs {
        prev.time_hms = format_local_clock_hms();
    }
    if want_net {
        prev.net_speed_bps = sample_net_speed_bps();
    }

    // 1. Hardware daemon (`autobright`, `brightness`, `torch`, `charge_limit`, `pen`, `pen_hover`, `pen_action`)
    if let Some(st) = tb520fu_sys::daemon::get_status_fast() {
        if !is_bri_drag_recent() {
            prev.autobright = st.autobright;
            prev.brightness_pct = st.brightness_pct;
        }
        prev.lux = if st.lux.is_finite() { (st.lux as f32).max(0.0).round() } else { 0.0 };
        prev.torch = st.torch;
        prev.charge_limit = st.charge_limit;
        prev.pen_docked = st.pen_docked;
        if prev.pen_docked {
            prev.pen_pct = st.pen_level;
            prev.pen_charging = st.pen_charging
                || (st.pen_tx && !(prev.pen_pct >= 100 && st.pen_iin_ma <= 5));
        } else {
            prev.pen_charging = false;
            prev.pen_pct = -1;
        }
        prev.pen_hover = st.pen_hover;
        prev.pen_action_seq = st.pen_action_seq;
        prev.pen_action_code = st.pen_action_code;
    } else {
        if !is_bri_drag_recent() {
            if let Some(pct) = tb520fu_sys::daemon::read_backlight_pct_sysfs() {
                prev.brightness_pct = pct;
            }
        }
        let (docked, pct) = tb520fu_sys::daemon::read_pen_qi_sysfs();
        prev.pen_docked = docked;
        prev.pen_pct = pct;
        if !docked {
            prev.pen_charging = false;
        }
    }

    // 2. Battery (`qcom-battmgr-bat` + UCSI USB + ADSP 90%/85% bypass hysteresis)
    let bat = tb520fu_sys::daemon::read_battery_snapshot(prev.charge_limit);
    prev.bat_pct = bat.percent;
    prev.usb_online = bat.usb_online;
    prev.bat_watts = if bat.watts.is_finite() { bat.watts } else { 0.0 };
    prev.bat_temp_c = if bat.temp_c.is_finite() { (bat.temp_c * 2.0).round() * 0.5 } else { 0.0 };
    prev.bat_charging = bat.charging;
}

async fn refresh_audio_wpctl(shared: &Arc<Mutex<SysSnapshot>>, wakeup_fd: Option<i32>) {
    let levels = tb520fu_sys::audio::read_default_levels_async().await;
    let (sm, srcm) = {
        let cur = shared.lock().unwrap_or_else(|e| e.into_inner());
        (
            levels.out_muted.unwrap_or(cur.muted),
            levels.mic_muted.unwrap_or(cur.mic_muted),
        )
    };
    tb520fu_sys::audio::sync_pogo_keyboard_leds(sm, srcm);

    update_shared_sys(shared, wakeup_fd, |sys| {
        if !is_vol_drag_recent() {
            if let Some(p) = levels.out_vol_pct {
                sys.volume_pct = p;
            }
            if let Some(m) = levels.out_muted {
                sys.muted = m;
            }
        }
        if let Some(mm) = levels.mic_muted {
            sys.mic_muted = mm;
        }
    });
}

async fn next_bus_msg(stream: &mut zbus::MessageStream) -> Option<zbus::Message> {
    loop {
        let item = std::future::poll_fn(|cx| {
            zbus::export::futures_core::Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)
        })
        .await?;
        if let Ok(msg) = item {
            return Some(msg);
        }
    }
}

async fn dbus_get_prop(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    iface: &str,
    prop: &str,
) -> Option<OwnedValue> {
    let reply = conn
        .call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        )
        .await
        .ok()?;
    reply.body().deserialize::<OwnedValue>().ok()
}

async fn dbus_get_all_props(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    iface: &str,
) -> Option<HashMap<String, OwnedValue>> {
    let reply = conn
        .call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(iface,),
        )
        .await
        .ok()?;
    reply.body().deserialize::<HashMap<String, OwnedValue>>().ok()
}

async fn refresh_nm_dbus(
    conn: &zbus::Connection,
    cached_wifi_dev: &mut Option<OwnedObjectPath>,
    shared: &Arc<Mutex<SysSnapshot>>,
    wakeup_fd: Option<i32>,
) {
    let state = tb520fu_sys::wifi::get_wifi_state_cached(conn, cached_wifi_dev, false).await;
    if !state.enabled {
        update_shared_sys(shared, wakeup_fd, |sys| {
            sys.wifi_on = false;
            sys.wifi_ssid.clear();
            sys.wifi_list.clear();
        });
        return;
    }

    let (active_ssid, active_sig) = state
        .active
        .as_ref()
        .map(|a| (a.ssid.clone(), a.signal))
        .unwrap_or_default();
    let nets: Vec<WifiNetwork> = state
        .shell_networks(18)
        .into_iter()
        .map(|ap| WifiNetwork {
            ssid: ap.ssid,
            signal: ap.strength,
            active: ap.in_use,
            secured: ap.secure,
            saved: ap.saved,
        })
        .collect();

    update_shared_sys(shared, wakeup_fd, |sys| {
        sys.wifi_on = true;
        sys.wifi_ssid = active_ssid;
        sys.wifi_signal = active_sig;
        sys.wifi_list = nets;
    });
}

async fn refresh_bluez_dbus(
    conn: &zbus::Connection,
    bt_tracker: &Arc<tokio::sync::Mutex<tb520fu_sys::bluetooth::BtPenTracker>>,
    shared: &Arc<Mutex<SysSnapshot>>,
    wakeup_fd: Option<i32>,
) -> bool {
    let discovering = BT_DISCOVERING.load(std::sync::atomic::Ordering::Relaxed);
    let snap = {
        let mut tracker = bt_tracker.lock().await;
        tb520fu_sys::bluetooth::query_bt_snapshot(conn, discovering, &mut tracker).await
    };
    let Some(snap) = snap else {
        return false;
    };
    if !snap.enabled {
        update_shared_sys(shared, wakeup_fd, |sys| {
            sys.bt_on = false;
            sys.bt_device.clear();
            sys.bt_peripherals.clear();
        });
        return false;
    }

    let bt_device = snap
        .peripherals
        .iter()
        .find(|d| d.connected)
        .map(|d| d.name.clone())
        .unwrap_or_default();

    update_shared_sys(shared, wakeup_fd, |sys| {
        sys.bt_on = true;
        sys.bt_device = bt_device;
        sys.bt_peripherals = snap.peripherals;
    });
    snap.pending_pen_recheck
}

async fn refresh_power_profile_dbus(
    conn: &zbus::Connection,
    shared: &Arc<Mutex<SysSnapshot>>,
    wakeup_fd: Option<i32>,
) {
    if let Some(p) = tb520fu_sys::power_idle::get_power_profile_dbus(conn).await {
        update_shared_sys(shared, wakeup_fd, |sys| {
            sys.power_profile = p;
        });
    }
}

fn extract_mpris_metadata(meta_val: &OwnedValue) -> (String, String) {
    let mut title = String::new();
    let mut artist = String::new();
    let v_ref: &Value<'_> = meta_val;
    if let Value::Dict(dict) = v_ref {
        for (k, v) in dict.iter() {
            let Ok(key) = <&str>::try_from(k) else {
                continue;
            };
            let inner = match v {
                Value::Value(boxed) => boxed.as_ref(),
                other => other,
            };
            match key {
                "xesam:title" => {
                    if let Ok(s) = <&str>::try_from(inner) {
                        title = s.trim().to_string();
                    }
                }
                "xesam:artist" => {
                    if let Value::Array(arr) = inner {
                        let parts: Vec<&str> = arr
                            .iter()
                            .filter_map(|e| <&str>::try_from(e).ok())
                            .filter(|s| !s.trim().is_empty())
                            .collect();
                        artist = parts.join(" / ");
                    } else if let Ok(s) = <&str>::try_from(inner) {
                        artist = s.trim().to_string();
                    }
                }
                _ => {}
            }
        }
    }
    (title, artist)
}

async fn refresh_mpris_dbus(
    conn: &zbus::Connection,
    active_player: &Arc<Mutex<Option<String>>>,
    shared: &Arc<Mutex<SysSnapshot>>,
    wakeup_fd: Option<i32>,
) {
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await
    else {
        return;
    };
    let Ok(names) = reply.body().deserialize::<Vec<String>>() else {
        return;
    };
    let players: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();

    let mut chosen_dest: Option<String> = None;
    let mut chosen_playing = false;
    let mut chosen_title = String::new();
    let mut chosen_artist = String::new();

    for dest in players {
        let Some(props) = dbus_get_all_props(
            conn,
            &dest,
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        else {
            continue;
        };
        let playing = props
            .get("PlaybackStatus")
            .and_then(|v| <&str>::try_from(v).ok())
            == Some("Playing");
        let (title, artist) = props
            .get("Metadata")
            .map(extract_mpris_metadata)
            .unwrap_or_default();

        if chosen_dest.is_none() || (playing && !chosen_playing) {
            chosen_dest = Some(dest);
            chosen_playing = playing;
            chosen_title = title;
            chosen_artist = artist;
            if playing {
                break;
            }
        }
    }

    *active_player.lock().unwrap_or_else(|e| e.into_inner()) = chosen_dest;
    update_shared_sys(shared, wakeup_fd, |sys| {
        sys.media_playing = chosen_playing;
        sys.media_title = chosen_title;
        sys.media_artist = chosen_artist;
    });
}

async fn acquire_mpris_sleep_inhibitor(conn: &zbus::Connection) -> Option<zbus::zvariant::OwnedFd> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(
                "sleep",
                "tb520fu-shell",
                "Pause active MPRIS media before suspend",
                "delay",
            ),
        )
        .await
        .ok()?;
    reply.body().deserialize::<zbus::zvariant::OwnedFd>().ok()
}

/// Pauses all actively playing `org.mpris.MediaPlayer2.*` players over session D-Bus
/// (0 forks, bounded by a short timeout) so media does not blast behind the lockscreen
/// on S3 wake. Hardware ALSA/Q6APM S3 teardown is handled natively in the kernel.
async fn pause_active_mpris_before_sleep(ses_conn: &zbus::Connection) {
    let _ = tokio::time::timeout(Duration::from_millis(800), async {
        let Ok(reply) = ses_conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "ListNames",
                &(),
            )
            .await
        else {
            return;
        };
        let Ok(names) = reply.body().deserialize::<Vec<String>>() else {
            return;
        };
        for dest in names
            .into_iter()
            .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        {
            let playing = tokio::time::timeout(
                Duration::from_millis(200),
                dbus_get_prop(
                    ses_conn,
                    &dest,
                    "/org/mpris/MediaPlayer2",
                    "org.mpris.MediaPlayer2.Player",
                    "PlaybackStatus",
                ),
            )
            .await
            .ok()
            .flatten()
            .and_then(|v| String::try_from(v).ok())
            .as_deref()
            == Some("Playing");

            if playing {
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    ses_conn.call_method(
                        Some(dest.as_str()),
                        "/org/mpris/MediaPlayer2",
                        Some("org.mpris.MediaPlayer2.Player"),
                        "Pause",
                        &(),
                    ),
                )
                .await;
            }
        }
    })
    .await;
}

fn apply_sensor_orientation(orient: &str, last_orient: &mut String) {
    if orient.is_empty() || orient == "undefined" || orient == last_orient.as_str() {
        return;
    }
    let tr = match orient {
        "normal" => Some("Normal"),
        "bottom-up" => Some("_180"),
        "left-up" => Some("_90"),
        "right-up" => Some("_270"),
        _ => None,
    };
    if let Some(t) = tr {
        set_dsi_transform(t);
        *last_orient = orient.to_string();
    }
}

/// Unified single-thread Tokio runtime driving ALL shell D-Bus services, signal subscriptions
/// (`NetworkManager`, `BlueZ`, `PowerProfiles`, `logind`, `SensorProxy`, `MPRIS`), outgoing D-Bus
/// commands (`Osk`, Wi-Fi/BT/Media), debounced `pactl subscribe` audio watcher, and `2000ms`
/// pure-in-process sysfs/socket telemetry (`0` child processes at idle!).
pub fn spawn_shell_async_runtime(
    shared: Arc<Mutex<SysSnapshot>>,
    auto_rotate_flag: Arc<std::sync::atomic::AtomicBool>,
    wakeup_fd: Option<i32>,
    session_daemon: bool,
) -> mpsc::Receiver<ShellBusEvent> {
    let (bus_tx, bus_rx) = mpsc::channel::<ShellBusEvent>();
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<AsyncBusCmd>();
    let _ = ASYNC_BUS_TX.set(cmd_tx);

    if session_daemon {
        let cfg_bus_tx = bus_tx.clone();
        let cfg_wake = wakeup_fd;
        let _ = std::thread::Builder::new()
            .name("tb520fu-cfg-watch".into())
            .spawn(move || {
                let mut prev_cfg = tb520fu_sys::config::load_or_migrate();
                tb520fu_sys::config::reconcile_downstream(None, &prev_cfg);
                let Some(mut watcher) = tb520fu_sys::config::ConfigWatcher::new(true) else {
                    return;
                };
                loop {
                    if let Some(next_cfg) = watcher.read_next_change() {
                        if next_cfg != prev_cfg {
                            tb520fu_sys::config::reconcile_downstream(Some(&prev_cfg), &next_cfg);
                            prev_cfg = next_cfg.clone();
                            let _ = cfg_bus_tx.send(ShellBusEvent::ConfigReloaded(Box::new(next_cfg)));
                            if let Some(fd) = cfg_wake {
                                let one: u64 = 1;
                                unsafe {
                                    libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
                                }
                            }
                        }
                    }
                }
            });
        // App-menu hot refresh: newly installed/removed .desktop entries appear
        // without a shell restart (same bus + eventfd wakeup pattern).
        crate::app_watch::spawn_app_menu_watcher(bus_tx.clone(), wakeup_fd);
    }

    // Seed initial sysfs/clock/PipeWire snapshot synchronously so frame 1 already shows accurate clock, battery & volume
    {
        let mut init = shared.lock().unwrap_or_else(|e| e.into_inner());
        poll_inprocess_hw_and_clock(&mut init);
        if session_daemon {
            let levels = tb520fu_sys::audio::read_default_levels();
            if let Some(v) = levels.out_vol_pct {
                init.volume_pct = v;
            }
            if let Some(m) = levels.out_muted {
                init.muted = m;
            }
            if let Some(mm) = levels.mic_muted {
                init.mic_muted = mm;
            }
        }
    }

    std::thread::Builder::new()
        .name("tb520fu-async-bus".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio");
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                let sys_conn = zbus::Connection::system().await.ok();
                let ses_conn = if session_daemon {
                    zbus::Connection::session().await.ok()
                } else {
                    None
                };

                if let Some(ref sc) = ses_conn {
                    crate::notifications::register_session_objects(sc, bus_tx.clone(), wakeup_fd)
                        .await;
                }

                // 0. Sub-millisecond Unix control socket (`/run/user/$UID/tb520fu-shell.sock`)
                //    for zero-lag hardware volume / brightness / mute OSD & shell triggers!
                if session_daemon {
                    spawn_pogo_touchpad_edge_listener(bus_tx.clone(), wakeup_fd);

                    let sock_path = shell_ctrl_sock_path();
                    let can_bind = match fs::symlink_metadata(&sock_path) {
                        Ok(meta) => {
                            use std::os::unix::fs::FileTypeExt;
                            meta.file_type().is_socket() && fs::remove_file(&sock_path).is_ok()
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                        Err(_) => false,
                    };
                    let bind_res = if can_bind {
                        let prev_umask = unsafe { libc::umask(0o077) };
                        let r = tokio::net::UnixListener::bind(&sock_path);
                        unsafe {
                            libc::umask(prev_umask);
                        }
                        r.ok()
                    } else {
                        None
                    };
                    if let Some(listener) = bind_res {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(
                            &sock_path,
                            fs::Permissions::from_mode(0o600),
                        );
                        let tx_ctrl = bus_tx.clone();
                        let my_uid = unsafe { libc::getuid() };
                        let active_peers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        tokio::task::spawn_local(async move {
                            const MAX_CTRL_LINE: usize = 4096;
                            const MAX_CTRL_PEERS: usize = 16;
                            while let Ok((stream, _)) = listener.accept().await {
                                if stream.peer_cred().ok().map(|c| c.uid()) != Some(my_uid) {
                                    continue;
                                }
                                if active_peers.load(std::sync::atomic::Ordering::Relaxed) >= MAX_CTRL_PEERS {
                                    continue;
                                }
                                active_peers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let peers_ref = active_peers.clone();
                                let tx_conn = tx_ctrl.clone();
                                tokio::task::spawn_local(async move {
                                    struct PeerGuard(Arc<std::sync::atomic::AtomicUsize>);
                                    impl Drop for PeerGuard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                        }
                                    }
                                    let _guard = PeerGuard(peers_ref);
                                    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
                                    let mut reader = tokio::io::BufReader::new(stream);
                                    loop {
                                        let mut raw = Vec::new();
                                        let mut limited =
                                            (&mut reader).take((MAX_CTRL_LINE + 1) as u64);
                                        let res = tokio::time::timeout(
                                            Duration::from_secs(2),
                                            limited.read_until(b'\n', &mut raw),
                                        )
                                        .await;
                                        let Ok(Ok(n)) = res else {
                                            break;
                                        };
                                        if n == 0 || raw.len() > MAX_CTRL_LINE {
                                            break;
                                        }
                                        if let Ok(line) = std::str::from_utf8(&raw) {
                                            if let Some(ev) = parse_shell_ctrl_line(line) {
                                                let _ = tx_conn.send(ev);
                                                wake_fd(wakeup_fd);
                                            }
                                        }
                                    }
                                });
                            }
                        });
                    }
                }

                // 1. Calm `1500ms` pure in-process sysfs + persistent daemon Unix socket + clock task (`0` forks, `<2s` keepalive!)
                {
                    let shared_hw = shared.clone();
                    tokio::task::spawn_local(async move {
                        let mut ticker = tokio::time::interval(Duration::from_millis(1500));
                        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            ticker.tick().await;
                            update_shared_sys(&shared_hw, wakeup_fd, poll_inprocess_hw_and_clock);
                        }
                    });
                }

                // 2. Persistent `pactl subscribe` audio watcher with `50ms` debounce (`0` forks at idle!)
                if session_daemon {
                    let shared_aud = shared.clone();
                    tokio::task::spawn_local(async move {
                        refresh_audio_wpctl(&shared_aud, wakeup_fd).await;
                        loop {
                            // Bind child lifetime to `tb520fu-shell` via `PR_SET_PDEATHSIG` so
                            // `KillMode=process` (kept for app-launcher children) never leaks
                            // orphan `pactl subscribe` processes across shell restarts.
                            let parent_pid = unsafe { libc::getpid() };
                            let mut cmd = tokio::process::Command::new("pactl");
                            cmd.arg("subscribe")
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null())
                                .kill_on_drop(true);
                            unsafe {
                                cmd.pre_exec(move || {
                                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                                    if libc::getppid() != parent_pid {
                                        libc::_exit(0);
                                    }
                                    Ok(())
                                });
                            }
                            let Ok(mut child) = cmd.spawn() else {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                continue;
                            };
                            let Some(stdout) = child.stdout.take() else {
                                let _ = child.wait().await;
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                continue;
                            };
                            let mut lines = tokio::io::AsyncBufReadExt::lines(
                                tokio::io::BufReader::new(stdout),
                            );
                            loop {
                                let Ok(Some(line)) = lines.next_line().await else {
                                    break;
                                };
                                if !tb520fu_sys::audio::is_relevant_pactl_event(&line) {
                                    continue;
                                }
                                // 28ms debounce window coalescing volume-slider bursts
                                let deadline =
                                    tokio::time::Instant::now() + Duration::from_millis(28);
                                while let Ok(Ok(Some(_))) =
                                    tokio::time::timeout_at(deadline, lines.next_line()).await
                                {}
                                refresh_audio_wpctl(&shared_aud, wakeup_fd).await;
                            }
                            let _ = child.wait().await;
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    });
                }

                // 3. System D-Bus tasks (`NetworkManager`, `BlueZ`, `PowerProfiles`, `logind`, `SensorProxy`)
                let shared_bt_tracker = Arc::new(tokio::sync::Mutex::new(
                    tb520fu_sys::bluetooth::BtPenTracker::new(),
                ));
                if let Some(ref sc) = sys_conn {
                    // 3a. NetworkManager
                    let sc_nm = sc.clone();
                    let shared_nm = shared.clone();
                    tokio::task::spawn_local(async move {
                        let mut cached_dev: Option<OwnedObjectPath> = None;
                        refresh_nm_dbus(&sc_nm, &mut cached_dev, &shared_nm, wakeup_fd).await;
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .path_namespace("/org/freedesktop/NetworkManager")
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &sc_nm, Some(32)).await
                        else {
                            return;
                        };
                        let mut last_ap_refresh = Instant::now();
                        while let Some(msg) = next_bus_msg(&mut stream).await {
                            let is_ap = msg
                                .header()
                                .path()
                                .map(|p| p.as_str().starts_with("/org/freedesktop/NetworkManager/AccessPoint/"))
                                .unwrap_or(false);
                            if is_ap && last_ap_refresh.elapsed() < Duration::from_millis(900) {
                                continue;
                            }
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_millis(120);
                            while tokio::time::timeout_at(deadline, next_bus_msg(&mut stream))
                                .await
                                .is_ok()
                            {}
                            last_ap_refresh = Instant::now();
                            refresh_nm_dbus(&sc_nm, &mut cached_dev, &shared_nm, wakeup_fd).await;
                        }
                    });

                    // 3b. BlueZ (`GetManagedObjects` via `tb520fu-sys::bluetooth`)
                    let sc_bz = sc.clone();
                    let shared_bz = shared.clone();
                    let bt_tracker_watch = shared_bt_tracker.clone();
                    tokio::task::spawn_local(async move {
                        let mut pending_recheck = refresh_bluez_dbus(
                            &sc_bz,
                            &bt_tracker_watch,
                            &shared_bz,
                            wakeup_fd,
                        )
                        .await;
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .path_namespace("/org/bluez")
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &sc_bz, Some(32)).await
                        else {
                            return;
                        };
                        let mut last_bz_refresh = Instant::now();
                        loop {
                            let woke = if pending_recheck {
                                match tokio::time::timeout(
                                    Duration::from_millis(2900),
                                    next_bus_msg(&mut stream),
                                )
                                .await
                                {
                                    Ok(Some(_)) => true,
                                    Ok(None) => break,
                                    Err(_) => false,
                                }
                            } else {
                                match next_bus_msg(&mut stream).await {
                                    Some(_) => true,
                                    None => break,
                                }
                            };
                            if woke {
                                let discovering =
                                    BT_DISCOVERING.load(std::sync::atomic::Ordering::Relaxed);
                                let min_gap = if discovering {
                                    Duration::from_millis(650)
                                } else {
                                    Duration::from_millis(1800)
                                };
                                let since = last_bz_refresh.elapsed();
                                let wait = if since < min_gap {
                                    (min_gap - since).max(Duration::from_millis(250))
                                } else {
                                    Duration::from_millis(250)
                                };
                                let deadline = tokio::time::Instant::now() + wait;
                                while matches!(
                                    tokio::time::timeout_at(deadline, next_bus_msg(&mut stream))
                                        .await,
                                    Ok(Some(_))
                                ) {}
                            }
                            last_bz_refresh = Instant::now();
                            pending_recheck = refresh_bluez_dbus(
                                &sc_bz,
                                &bt_tracker_watch,
                                &shared_bz,
                                wakeup_fd,
                            )
                            .await;
                        }
                    });

                    // 3c. PowerProfiles (`UPower.PowerProfiles` / `hadess.PowerProfiles`)
                    let sc_pp = sc.clone();
                    let shared_pp = shared.clone();
                    tokio::task::spawn_local(async move {
                        refresh_power_profile_dbus(&sc_pp, &shared_pp, wakeup_fd).await;
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .interface("org.freedesktop.DBus.Properties")
                            .and_then(|b| b.member("PropertiesChanged"))
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &sc_pp, Some(16)).await
                        else {
                            return;
                        };
                        while let Some(msg) = next_bus_msg(&mut stream).await {
                            let is_pp = msg
                                .header()
                                .path()
                                .map(|x| x.as_str().contains("PowerProfiles"))
                                .unwrap_or(false);
                            if is_pp {
                                refresh_power_profile_dbus(&sc_pp, &shared_pp, wakeup_fd).await;
                            }
                        }
                    });

                    // 3d. systemd-logind (`Lock` / `Unlock` + startup LockedHint takeover)
                    let sc_lg = sc.clone();
                    let tx_lg = bus_tx.clone();
                    tokio::task::spawn_local(async move {
                        let mut seat0_path = find_seat0_session_path(&sc_lg).await;
                        if session_daemon {
                            if let Some(ref path) = seat0_path {
                                if let Ok(prop) = sc_lg
                                    .call_method(
                                        Some("org.freedesktop.login1"),
                                        path.as_str(),
                                        Some("org.freedesktop.DBus.Properties"),
                                        "Get",
                                        &("org.freedesktop.login1.Session", "LockedHint"),
                                    )
                                    .await
                                {
                                    if let Ok(val) = prop
                                        .body()
                                        .deserialize::<zbus::zvariant::OwnedValue>()
                                    {
                                        if bool::try_from(val).unwrap_or(false) {
                                            let _ = tx_lg.send(
                                                crate::notifications::ShellBusEvent::LockRequested,
                                            );
                                            wake_fd(wakeup_fd);
                                        }
                                    }
                                }
                            }
                        }

                        let Some(rule) = build_logind_session_match_rule(
                            seat0_path.as_ref().map(|p| p.as_str()),
                        ) else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &sc_lg, Some(16)).await
                        else {
                            return;
                        };
                        while let Some(msg) = next_bus_msg(&mut stream).await {
                            // Defense-in-depth: require signal path to match our own seat0 session
                            // and sender to be the UID-0 owner of `org.freedesktop.login1`.
                            if seat0_path.is_none() {
                                seat0_path = find_seat0_session_path(&sc_lg).await;
                            }
                            let expected_path = match seat0_path.as_ref() {
                                Some(p) => p.as_str(),
                                None => continue,
                            };
                            let (msg_path, sender, ev_opt) = {
                                let hdr = msg.header();
                                (
                                    hdr.path().map(|p| p.as_str().to_string()),
                                    hdr.sender().map(|s| s.as_str().to_string()),
                                    hdr.member().and_then(|m| {
                                        crate::notifications::decode_logind_signal(m.as_str())
                                    }),
                                )
                            };
                            if msg_path.as_deref() != Some(expected_path) {
                                continue;
                            }
                            let Some(sender) = sender else {
                                continue;
                            };
                            if !sender_is_root_login1(&sc_lg, &sender).await {
                                continue;
                            }
                            if let Some(ev) = ev_opt {
                                let _ = tx_lg.send(ev);
                                wake_fd(wakeup_fd);
                            }
                        }
                    });

                    // 3d-ii. `PrepareForSleep`:
                    //   - `true` (entering S3): pause active MPRIS players over session D-Bus
                    //     (0 forks) and immediately drop our `sleep` delay inhibitor;
                    //   - `false` (S3 resume): re-arm delay inhibitor + instant clock/battery/DPMS sync.
                    let sc_resume = sc.clone();
                    let ses_sleep = ses_conn.clone();
                    let shared_resume = shared.clone();
                    let tx_resume = bus_tx.clone();
                    tokio::task::spawn_local(async move {
                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .interface("org.freedesktop.login1.Manager")
                            .and_then(|b| b.member("PrepareForSleep"))
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &sc_resume, Some(8)).await
                        else {
                            return;
                        };
                        let mut sleep_inhibit = if ses_sleep.is_some() {
                            acquire_mpris_sleep_inhibitor(&sc_resume).await
                        } else {
                            None
                        };
                        while let Some(msg) = next_bus_msg(&mut stream).await {
                            match msg.body().deserialize::<bool>() {
                                Ok(true) => {
                                    if let Some(ref ses) = ses_sleep {
                                        pause_active_mpris_before_sleep(ses).await;
                                    }
                                    // Always release the delay lock so logind proceeds into S3.
                                    sleep_inhibit = None;
                                }
                                Ok(false) => {
                                    if ses_sleep.is_some() && sleep_inhibit.is_none() {
                                        sleep_inhibit =
                                            acquire_mpris_sleep_inhibitor(&sc_resume).await;
                                    }
                                    update_shared_sys(
                                        &shared_resume,
                                        wakeup_fd,
                                        poll_inprocess_hw_and_clock,
                                    );
                                    let _ = tx_resume
                                        .send(crate::notifications::ShellBusEvent::SystemResumed);
                                    wake_fd(wakeup_fd);
                                }
                                Err(_) => {}
                            }
                        }
                    });

                    // 3e. `iio-sensor-proxy` accelerometer auto-rotate (event-driven `PropertiesChanged` + 2s claim sync)
                    let sc_rot = sc.clone();
                    tokio::task::spawn_local(async move {
                        let mut claimed = false;
                        let mut last_orient = String::new();
                        let mut stream_opt = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .path("/net/hadess/SensorProxy")
                            .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
                            .and_then(|b| b.member("PropertiesChanged"))
                            .ok()
                            .map(|b| b.build());
                        let mut prop_stream = match stream_opt.take() {
                            Some(r) => zbus::MessageStream::for_match_rule(r, &sc_rot, Some(8))
                                .await
                                .ok(),
                            None => None,
                        };

                        loop {
                            let panel_on =
                                tb520fu_sys::daemon::read_dsi_panel_dpms_on().unwrap_or(true);
                            let want = auto_rotate_flag.load(std::sync::atomic::Ordering::Relaxed)
                                && panel_on;
                            if want != claimed {
                                let m = if want {
                                    "ClaimAccelerometer"
                                } else {
                                    "ReleaseAccelerometer"
                                };
                                if sc_rot
                                    .call_method(
                                        Some("net.hadess.SensorProxy"),
                                        "/net/hadess/SensorProxy",
                                        Some("net.hadess.SensorProxy"),
                                        m,
                                        &(),
                                    )
                                    .await
                                    .is_ok()
                                {
                                    claimed = want;
                                    if claimed {
                                        if let Some(val) = dbus_get_prop(
                                            &sc_rot,
                                            "net.hadess.SensorProxy",
                                            "/net/hadess/SensorProxy",
                                            "net.hadess.SensorProxy",
                                            "AccelerometerOrientation",
                                        )
                                        .await
                                        {
                                            if let Ok(orient) = String::try_from(val) {
                                                apply_sensor_orientation(&orient, &mut last_orient);
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(ref mut st) = prop_stream {
                                if tokio::time::timeout(
                                    Duration::from_millis(2000),
                                    next_bus_msg(st),
                                )
                                .await
                                .is_ok()
                                    && claimed
                                {
                                    if let Some(val) = dbus_get_prop(
                                        &sc_rot,
                                        "net.hadess.SensorProxy",
                                        "/net/hadess/SensorProxy",
                                        "net.hadess.SensorProxy",
                                        "AccelerometerOrientation",
                                    )
                                    .await
                                    {
                                        if let Ok(orient) = String::try_from(val) {
                                            apply_sensor_orientation(&orient, &mut last_orient);
                                        }
                                    }
                                }
                            } else {
                                tokio::time::sleep(Duration::from_millis(2000)).await;
                            }
                        }
                    });
                }

                // 4. Session D-Bus MPRIS media watcher (`0` forks!)
                let active_mpris = Arc::new(Mutex::new(None::<String>));
                if let Some(ref ses) = ses_conn {
                    let ses_mp = ses.clone();
                    let shared_mp = shared.clone();
                    let act_mp = active_mpris.clone();
                    tokio::task::spawn_local(async move {
                        refresh_mpris_dbus(&ses_mp, &act_mp, &shared_mp, wakeup_fd).await;

                        let ses_owner = ses_mp.clone();
                        let shared_owner = shared_mp.clone();
                        let act_owner = act_mp.clone();
                        tokio::task::spawn_local(async move {
                            let Ok(rule) = zbus::MatchRule::builder()
                                .msg_type(zbus::message::Type::Signal)
                                .interface("org.freedesktop.DBus")
                                .and_then(|b| b.member("NameOwnerChanged"))
                                .map(|b| b.build())
                            else {
                                return;
                            };
                            let Ok(mut stream) =
                                zbus::MessageStream::for_match_rule(rule, &ses_owner, Some(16))
                                    .await
                            else {
                                return;
                            };
                            while let Some(msg) = next_bus_msg(&mut stream).await {
                                if let Ok((name, _, _)) =
                                    msg.body().deserialize::<(String, String, String)>()
                                {
                                    if name.starts_with("org.mpris.MediaPlayer2.") {
                                        refresh_mpris_dbus(
                                            &ses_owner,
                                            &act_owner,
                                            &shared_owner,
                                            wakeup_fd,
                                        )
                                        .await;
                                    }
                                }
                            }
                        });

                        let Ok(rule) = zbus::MatchRule::builder()
                            .msg_type(zbus::message::Type::Signal)
                            .path("/org/mpris/MediaPlayer2")
                            .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
                            .and_then(|b| b.member("PropertiesChanged"))
                            .map(|b| b.build())
                        else {
                            return;
                        };
                        let Ok(mut stream) =
                            zbus::MessageStream::for_match_rule(rule, &ses_mp, Some(16)).await
                        else {
                            return;
                        };
                        while next_bus_msg(&mut stream).await.is_some() {
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_millis(80);
                            while tokio::time::timeout_at(deadline, next_bus_msg(&mut stream))
                                .await
                                .is_ok()
                            {}
                            refresh_mpris_dbus(&ses_mp, &act_mp, &shared_mp, wakeup_fd).await;
                        }
                    });
                }

                // 5. Outgoing command dispatcher reusing the existing `sys_conn` & `ses_conn`!
                let vol_flushing = std::rc::Rc::new(std::cell::Cell::new(false));
                let bri_flushing = std::rc::Rc::new(std::cell::Cell::new(false));
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        AsyncBusCmd::SetWifiEnabled(on) => {
                            let ok = match sys_conn {
                                Some(ref sc) => tb520fu_sys::wifi::set_wifi_enabled_dbus(sc, on).await,
                                None => false,
                            };
                            if !ok {
                                let _ = tokio::task::spawn_blocking(move || {
                                    tb520fu_sys::wifi::set_wifi_enabled(on);
                                })
                                .await;
                            }
                        }
                        AsyncBusCmd::TriggerWifiScan => {
                            if let Some(ref sc) = sys_conn {
                                let sc_scan = sc.clone();
                                let shared_scan = shared.clone();
                                tokio::task::spawn_local(async move {
                                    if !tb520fu_sys::wifi::trigger_wifi_scan_dbus(&sc_scan).await {
                                        let _ = tokio::task::spawn_blocking(
                                            tb520fu_sys::wifi::trigger_wifi_scan,
                                        )
                                        .await;
                                    }
                                    let mut dev_cache: Option<OwnedObjectPath> = None;
                                    for delay_ms in [1200u64, 1500, 1600] {
                                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                        refresh_nm_dbus(
                                            &sc_scan,
                                            &mut dev_cache,
                                            &shared_scan,
                                            wakeup_fd,
                                        )
                                        .await;
                                    }
                                });
                            } else {
                                let _ = tokio::task::spawn_blocking(
                                    tb520fu_sys::wifi::trigger_wifi_scan,
                                );
                            }
                        }
                        AsyncBusCmd::ConnectWifi { ssid, password } => {
                            let sc_opt = sys_conn.clone();
                            let shared_cw = shared.clone();
                            tokio::task::spawn_local(async move {
                                let dbus_ok = if let Some(ref sc) = sc_opt {
                                    tb520fu_sys::wifi::connect_wifi_dbus(
                                        sc,
                                        &ssid,
                                        password.as_deref(),
                                    )
                                    .await
                                } else {
                                    false
                                };
                                if !dbus_ok {
                                    let s_cl = ssid.clone();
                                    let pw_cl = password.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        tb520fu_sys::wifi::connect_wifi(&s_cl, pw_cl.as_deref());
                                    })
                                    .await;
                                }
                                if let Some(sc) = sc_opt {
                                    let mut dev_cache: Option<OwnedObjectPath> = None;
                                    refresh_nm_dbus(&sc, &mut dev_cache, &shared_cw, wakeup_fd)
                                        .await;
                                    tokio::time::sleep(Duration::from_millis(2200)).await;
                                    refresh_nm_dbus(&sc, &mut dev_cache, &shared_cw, wakeup_fd)
                                        .await;
                                }
                            });
                        }
                        AsyncBusCmd::SetBtEnabled(on) => {
                            let ok = match sys_conn {
                                Some(ref sc) => tb520fu_sys::bluetooth::set_bt_enabled(sc, on).await,
                                None => false,
                            };
                            if !ok {
                                let arg = if on { "on" } else { "off" };
                                let _ = tokio::process::Command::new("bluetoothctl")
                                    .args(["power", arg])
                                    .status()
                                    .await;
                            }
                        }
                        AsyncBusCmd::SetBtDiscovery(active) => {
                            if let Some(ref sc) = sys_conn {
                                let _ = tb520fu_sys::bluetooth::set_bt_discovery(sc, active).await;
                                let sc_ref = sc.clone();
                                let shared_ref = shared.clone();
                                let tracker_ref = shared_bt_tracker.clone();
                                tokio::task::spawn_local(async move {
                                    let _ = refresh_bluez_dbus(
                                        &sc_ref,
                                        &tracker_ref,
                                        &shared_ref,
                                        wakeup_fd,
                                    )
                                    .await;
                                    if active {
                                        for delay_ms in [1800u64, 3800] {
                                            if !BT_DISCOVERING
                                                .load(std::sync::atomic::Ordering::Relaxed)
                                            {
                                                break;
                                            }
                                            tokio::time::sleep(Duration::from_millis(delay_ms))
                                                .await;
                                            let _ = refresh_bluez_dbus(
                                                &sc_ref,
                                                &tracker_ref,
                                                &shared_ref,
                                                wakeup_fd,
                                            )
                                            .await;
                                        }
                                    }
                                });
                            }
                        }
                        AsyncBusCmd::ToggleBtDevice {
                            mac,
                            disconnect,
                            paired,
                        } => {
                            let sc_opt = sys_conn.clone();
                            let shared_bt = shared.clone();
                            let tracker_ref = shared_bt_tracker.clone();
                            tokio::task::spawn_local(async move {
                                let ok = match sc_opt {
                                    Some(ref sc) => {
                                        tb520fu_sys::bluetooth::toggle_bt_device_by_mac(
                                            sc,
                                            &mac,
                                            disconnect,
                                            paired,
                                        )
                                        .await
                                    }
                                    None => false,
                                };
                                if !ok {
                                    if disconnect {
                                        let _ = tokio::process::Command::new("bluetoothctl")
                                            .args(["disconnect", &mac])
                                            .status()
                                            .await;
                                    } else {
                                        if !paired {
                                            let _ = tokio::process::Command::new("bluetoothctl")
                                                .args(["pair", &mac])
                                                .status()
                                                .await;
                                            let _ = tokio::process::Command::new("bluetoothctl")
                                                .args(["trust", &mac])
                                                .status()
                                                .await;
                                        }
                                        let _ = tokio::process::Command::new("bluetoothctl")
                                            .args(["connect", &mac])
                                            .status()
                                            .await;
                                    }
                                }
                                if let Some(ref sc) = sc_opt {
                                    let _ = refresh_bluez_dbus(
                                        sc,
                                        &tracker_ref,
                                        &shared_bt,
                                        wakeup_fd,
                                    )
                                    .await;
                                }
                            });
                        }
                        AsyncBusCmd::MediaCmd(mc) => {
                            let method = match mc {
                                "previous" => "Previous",
                                "next" => "Next",
                                _ => "PlayPause",
                            };
                            let dest = active_mpris
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            let mut ok = false;
                            if let (Some(ref ses), Some(ref player)) = (&ses_conn, &dest) {
                                ok = ses
                                    .call_method(
                                        Some(player.as_str()),
                                        "/org/mpris/MediaPlayer2",
                                        Some("org.mpris.MediaPlayer2.Player"),
                                        method,
                                        &(),
                                    )
                                    .await
                                    .is_ok();
                            }
                            if !ok {
                                let _ = tokio::process::Command::new("playerctl")
                                    .arg(mc)
                                    .status()
                                    .await;
                            }
                        }
                        AsyncBusCmd::FlushSliders => {
                            if !vol_flushing.get()
                                && PENDING_VOL_PCT.load(std::sync::atomic::Ordering::Acquire) >= 0
                            {
                                vol_flushing.set(true);
                                let vf = vol_flushing.clone();
                                let shared_vol = shared.clone();
                                tokio::task::spawn_local(async move {
                                    loop {
                                        let v = PENDING_VOL_PCT
                                            .swap(-1, std::sync::atomic::Ordering::AcqRel);
                                        if v < 0 {
                                            break;
                                        }
                                        let v_u8 = (v as u8).min(100);
                                        shared_vol
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .volume_pct = v_u8;
                                        LAST_VOL_DRAG_MS.store(
                                            mono_millis(),
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        tb520fu_sys::audio::set_output_volume_raw_async(v_u8).await;
                                        LAST_VOL_DRAG_MS.store(
                                            mono_millis(),
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                    vf.set(false);
                                });
                            }
                            if !bri_flushing.get()
                                && PENDING_BRI_PCT.load(std::sync::atomic::Ordering::Acquire) >= 0
                            {
                                bri_flushing.set(true);
                                let bf = bri_flushing.clone();
                                let shared_bri = shared.clone();
                                tokio::task::spawn_local(async move {
                                    loop {
                                        let b = PENDING_BRI_PCT
                                            .swap(-1, std::sync::atomic::Ordering::AcqRel);
                                        if b < 0 {
                                            break;
                                        }
                                        let b_u8 = (b as u8).clamp(1, 100);
                                        shared_bri
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .brightness_pct = b_u8;
                                        LAST_BRI_DRAG_MS.store(
                                            mono_millis(),
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                        let _ = tokio::task::spawn_blocking(move || {
                                            tb520fu_sys::daemon::set_brightness_with_fallback(b_u8);
                                        })
                                        .await;
                                        LAST_BRI_DRAG_MS.store(
                                            mono_millis(),
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                    bf.set(false);
                                });
                            }
                        }
                        AsyncBusCmd::SetAutobright(on) => {
                            shared.lock().unwrap_or_else(|e| e.into_inner()).autobright = on;
                            LAST_BRI_DRAG_MS
                                .store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
                            let _ = tokio::task::spawn_blocking(move || {
                                tb520fu_sys::daemon::set_autobright_fast(on);
                            })
                            .await;
                            LAST_BRI_DRAG_MS
                                .store(mono_millis(), std::sync::atomic::Ordering::Relaxed);
                        }
                        AsyncBusCmd::ToggleTorch => {
                            let _ = tokio::task::spawn_blocking(
                                tb520fu_sys::daemon::toggle_torch_fast,
                            )
                            .await;
                        }
                        AsyncBusCmd::SetChargeLimit(limit) => {
                            let _ = tokio::task::spawn_blocking(move || {
                                tb520fu_sys::daemon::set_charge_limit_fast(limit);
                            })
                            .await;
                        }
                        AsyncBusCmd::ToggleMute => {
                            tb520fu_sys::audio::toggle_output_mute_async().await;
                            refresh_audio_wpctl(&shared, wakeup_fd).await;
                        }
                        AsyncBusCmd::ToggleMicMute => {
                            tb520fu_sys::audio::toggle_mic_mute_async().await;
                            refresh_audio_wpctl(&shared, wakeup_fd).await;
                        }
                        AsyncBusCmd::SetLogindLockedHint(locked, ack) => {
                            let ok = match sys_conn {
                                Some(ref sc) => set_seat0_locked_hint(sc, locked).await,
                                None => false,
                            };
                            if let Some(tx) = ack {
                                let _ = tx.send(ok);
                            }
                        }
                        AsyncBusCmd::UnlockLogindSession => {
                            let dbus_ok = match sys_conn {
                                Some(ref sc) => set_seat0_locked_hint(sc, false).await,
                                None => false,
                            };
                            if !dbus_ok {
                                let _ = tokio::process::Command::new("loginctl")
                                    .arg("unlock-session")
                                    .status()
                                    .await;
                            }
                        }
                        AsyncBusCmd::GpuBoost(ms) => {
                            let _ = tokio::task::spawn_blocking(move || {
                                tb520fu_sys::daemon::boost_now(ms);
                            });
                        }
                        AsyncBusCmd::SetWaydroidActive(active) => {
                            let _ = tokio::task::spawn_blocking(move || {
                                tb520fu_sys::daemon::set_waydroid_active_fast(active);
                            });
                        }
                        AsyncBusCmd::EmitPrefsChanged { key, value_json } => {
                            if let Some(ref ses) = ses_conn {
                                let _ = ses
                                    .emit_signal(
                                        None::<&str>,
                                        "/Shell",
                                        "fyi.tb520fu.Shell",
                                        "PrefsChanged",
                                        &(key.as_str(), value_json.as_str()),
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }));
        })
        .ok();

    bus_rx
}

// ---------------- Desktop App Scanner ----------------

/// XDG applications dirs scanned for the app menu (also watched by `app_watch`).
pub fn desktop_app_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/share/applications")];
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    dirs
}

pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    let dirs = desktop_app_dirs();

    let mut apps: Vec<DesktopApp> = Vec::new();
    // XDG：用户目录优先，同一个 desktop id 只认优先级最高的那份——
    // 用户目录里 NoDisplay 的副本要能把系统那份藏掉（如 ~/.local 的 Waydroid.desktop）。
    let mut seen_ids: std::collections::HashSet<std::ffi::OsString> = Default::default();
    for dir in dirs.iter().rev() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("desktop") {
                continue;
            }
            if !seen_ids.insert(e.file_name()) {
                continue;
            }
            if let Some(app) = parse_desktop_file(&p) {
                if !apps.iter().any(|a| {
                    a.id == app.id || a.name == app.name || a.exec_argv == app.exec_argv
                }) {
                    apps.push(app);
                }
            }
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

fn is_hidden_desktop_id(id: &str) -> bool {
    let low = id.to_ascii_lowercase();
    const EXACT_HIDDEN: &[&str] = &[
        "footclient",
        "foot-server",
        "org.fcitx.fcitx5",
        "org.fcitx.fcitx5-migrator",
        "fcitx5-migrator",
        "fcitx5-wayland-launcher",
        "kbd-layout-viewer5",
        "org.quickshell",
        "sm.puri.osk0",
        "onboard",
        "onboard-settings",
        "im-config",
        "nm-applet",
        "vim",
        "nvim",
    ];
    if EXACT_HIDDEN.contains(&low.as_str()) {
        return true;
    }
    low.starts_with("python3")
        || low.starts_with("xdg-desktop-portal")
        || low.starts_with("waydroid.")
}

/// Parse an XDG Desktop Entry `Exec=` command string per the FreeDesktop specification:
/// - Preserves spaces inside double quotes (`"/opt/My App/bin"` -> single argv token);
/// - Unescapes `\"`, `\\`, `\$`, and `` \` `` inside double quotes, and `\<char>` outside quotes;
/// - Expands `%%` to a literal `%` without dropping the token;
/// - Strips `%<alpha>` field codes (`%f`, `%F`, `%u`, `%U`, `%i`, `%c`, `%k`, etc.), omitting
///   arguments that consisted solely of field codes (even when quoted like `"%u"` or `"%F"`);
/// - Rejects NUL bytes, unclosed quotes, empty argv, or leading-dash `argv[0]`.
pub(crate) fn parse_xdg_exec_argv(exec: &str) -> Vec<String> {
    if exec.contains('\0') {
        return Vec::new();
    }
    let mut argv: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut saw_quote_in_tok = false;
    let mut saw_field_code = false;
    let mut chars = exec.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    in_quotes = false;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        return Vec::new();
                    }
                }
                '%' => match chars.peek().copied() {
                    Some('%') => {
                        let _ = chars.next();
                        cur.push('%');
                    }
                    Some(code) if code.is_ascii_alphabetic() => {
                        let _ = chars.next();
                        saw_field_code = true;
                    }
                    _ => cur.push('%'),
                },
                other => cur.push(other),
            }
        } else {
            match ch {
                c if c.is_ascii_whitespace() => {
                    if in_token {
                        let pure_placeholder = cur.is_empty() && saw_field_code;
                        if !pure_placeholder && (!cur.is_empty() || saw_quote_in_tok) {
                            argv.push(std::mem::take(&mut cur));
                        } else {
                            cur.clear();
                        }
                        in_token = false;
                        saw_quote_in_tok = false;
                        saw_field_code = false;
                    }
                }
                '"' => {
                    in_token = true;
                    in_quotes = true;
                    saw_quote_in_tok = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        return Vec::new();
                    }
                }
                '%' => {
                    in_token = true;
                    match chars.peek().copied() {
                        Some('%') => {
                            let _ = chars.next();
                            cur.push('%');
                        }
                        Some(code) if code.is_ascii_alphabetic() => {
                            let _ = chars.next();
                            saw_field_code = true;
                        }
                        _ => cur.push('%'),
                    }
                }
                other => {
                    in_token = true;
                    cur.push(other);
                }
            }
        }
    }

    if in_quotes {
        return Vec::new();
    }
    if in_token {
        let pure_placeholder = cur.is_empty() && saw_field_code;
        if !pure_placeholder && (!cur.is_empty() || saw_quote_in_tok) {
            argv.push(cur);
        }
    }
    if argv.first().is_none_or(|bin| bin.is_empty() || bin.starts_with('-')) {
        return Vec::new();
    }
    argv
}

fn read_bounded_desktop_file(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_DESKTOP_BYTES: u64 = 256 * 1024;

    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_DESKTOP_BYTES {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = String::new();
    file.take(MAX_DESKTOP_BYTES + 1).read_to_string(&mut buf).ok()?;
    if buf.len() as u64 > MAX_DESKTOP_BYTES {
        return None;
    }
    Some(buf)
}

fn parse_desktop_file(path: &Path) -> Option<DesktopApp> {
    let id = path.file_stem()?.to_string_lossy().into_owned();
    if is_hidden_desktop_id(&id) {
        return None;
    }
    let txt = read_bounded_desktop_file(path)?;
    let mut in_entry = false;
    let mut name = String::new();
    let mut name_zh = String::new();
    let mut exec = String::new();
    let mut icon_name = String::new();
    let mut categories = Vec::new();
    let mut no_display = false;
    let mut terminal = false;
    let mut app_type = String::new();

    for raw in txt.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Type" => app_type = v.trim().to_string(),
            "NoDisplay" | "Hidden" if v.trim() == "true" => no_display = true,
            "Terminal" if v.trim() == "true" => terminal = true,
            "Name" if name.is_empty() => name = v.trim().to_string(),
            "Name[zh_CN]" | "Name[zh]" => name_zh = v.trim().to_string(),
            "Exec" if exec.is_empty() => exec = v.trim().to_string(),
            "Icon" if icon_name.is_empty() => icon_name = v.trim().to_string(),
            "Categories" => {
                categories = v
                    .split(';')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            _ => {}
        }
    }

    if no_display || app_type != "Application" || exec.is_empty() {
        return None;
    }
    if terminal
        && !categories
            .iter()
            .any(|c| matches!(c.as_str(), "TerminalEmulator" | "Monitor"))
        && !matches!(id.as_str(), "btop" | "htop")
    {
        return None;
    }
    let chosen_name = if !name_zh.is_empty() {
        name_zh
    } else if id == "foot" && name == "Foot" {
        "终端".to_string()
    } else {
        name
    };
    if chosen_name.is_empty() {
        return None;
    }

    let exec_argv = parse_xdg_exec_argv(&exec);
    if exec_argv.is_empty() {
        return None;
    }

    let icon = resolve_desktop_icon(&icon_name, &id);
    Some(DesktopApp {
        id,
        name: chosen_name,
        exec_argv,
        icon_name,
        categories,
        icon,
    })
}

#[cfg(test)]
mod g30_fix_01_exec_tests {
    use super::*;

    #[test]
    fn f_g25_10_xdg_exec_handles_quoted_spaces_quoted_field_codes_and_percent_escapes() {
        assert_eq!(
            parse_xdg_exec_argv(r#""/opt/My App/bin/viewer" --open "%u" "100%%" %F"#),
            vec!["/opt/My App/bin/viewer", "--open", "100%"]
        );
        assert_eq!(
            parse_xdg_exec_argv(r#"/usr/bin/env "MSG=hello \"world\" \\ ok" app --tag=a%%b"#),
            vec!["/usr/bin/env", r#"MSG=hello "world" \ ok"#, "app", "--tag=a%b"]
        );
        assert_eq!(
            parse_xdg_exec_argv(r#"/usr/local/bin/my\ tool "%%" "%F""#),
            vec!["/usr/local/bin/my tool", "%"]
        );
        // Unclosed quotes, leading-dash binary, or pure field-code commands are rejected
        assert!(parse_xdg_exec_argv(r#""/usr/bin/unclosed arg"#).is_empty());
        assert!(parse_xdg_exec_argv("-rf /").is_empty());
        assert!(parse_xdg_exec_argv(r#""%u" %F"#).is_empty());
    }

    #[test]
    fn icon_resolver_and_desktop_reader_reject_traversal_and_oversized_files() {
        assert!(resolve_desktop_icon("../../etc/passwd", "safe.app").is_none());
        let big = std::env::temp_dir().join(format!("tb520fu-g30-big-{}.desktop", std::process::id()));
        let payload = "[Desktop Entry]\nType=Application\nName=Big\nExec=true\n#".to_string()
            + &"x".repeat(300 * 1024);
        fs::write(&big, payload).unwrap();
        assert!(parse_desktop_file(&big).is_none());
        let _ = fs::remove_file(&big);
    }
}

struct GdkPixbufApi {
    _gdk_lib: libloading::Library,
    _gobj_lib: libloading::Library,
    new_from_file_at_scale: unsafe extern "C" fn(
        filename: *const libc::c_char,
        width: libc::c_int,
        height: libc::c_int,
        preserve_aspect_ratio: libc::c_int,
        error: *mut *mut libc::c_void,
    ) -> *mut libc::c_void,
    get_width: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> libc::c_int,
    get_height: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> libc::c_int,
    get_rowstride: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> libc::c_int,
    get_n_channels: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> libc::c_int,
    get_bits_per_sample: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> libc::c_int,
    get_pixels: unsafe extern "C" fn(pixbuf: *const libc::c_void) -> *const u8,
    g_object_unref: unsafe extern "C" fn(object: *mut libc::c_void),
}

fn gdk_pixbuf_api() -> Option<&'static GdkPixbufApi> {
    static API: OnceLock<Option<GdkPixbufApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let gobj_lib = libloading::Library::new("libgobject-2.0.so.0").ok()?;
        let gdk_lib = libloading::Library::new("libgdk_pixbuf-2.0.so.0").ok()?;
        let new_from_file_at_scale = *gdk_lib.get(b"gdk_pixbuf_new_from_file_at_scale\0").ok()?;
        let get_width = *gdk_lib.get(b"gdk_pixbuf_get_width\0").ok()?;
        let get_height = *gdk_lib.get(b"gdk_pixbuf_get_height\0").ok()?;
        let get_rowstride = *gdk_lib.get(b"gdk_pixbuf_get_rowstride\0").ok()?;
        let get_n_channels = *gdk_lib.get(b"gdk_pixbuf_get_n_channels\0").ok()?;
        let get_bits_per_sample = *gdk_lib.get(b"gdk_pixbuf_get_bits_per_sample\0").ok()?;
        let get_pixels = *gdk_lib.get(b"gdk_pixbuf_get_pixels\0").ok()?;
        let g_object_unref = *gobj_lib.get(b"g_object_unref\0").ok()?;
        Some(GdkPixbufApi {
            _gdk_lib: gdk_lib,
            _gobj_lib: gobj_lib,
            new_from_file_at_scale,
            get_width,
            get_height,
            get_rowstride,
            get_n_channels,
            get_bits_per_sample,
            get_pixels,
            g_object_unref,
        })
    })
    .as_ref()
}

fn load_icon_via_gdk_pixbuf(path: &Path, target_px: i32) -> Option<BitmapIcon> {
    use std::os::unix::ffi::OsStrExt;
    let api = gdk_pixbuf_api()?;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    unsafe {
        let pb = (api.new_from_file_at_scale)(
            cpath.as_ptr(),
            target_px,
            target_px,
            1,
            std::ptr::null_mut(),
        );
        if pb.is_null() {
            return None;
        }
        let w = (api.get_width)(pb);
        let h = (api.get_height)(pb);
        let stride = (api.get_rowstride)(pb);
        let n_ch = (api.get_n_channels)(pb);
        let bps = (api.get_bits_per_sample)(pb);
        let pixels = (api.get_pixels)(pb);

        let mut out_pixmap = None;
        if bps == 8
            && w > 0
            && w <= 512
            && h > 0
            && h <= 512
            && (n_ch == 3 || n_ch == 4)
            && stride >= w * n_ch
            && !pixels.is_null()
        {
            if let Some(mut pixmap) = tiny_skia::Pixmap::new(w as u32, h as u32) {
                let total_bytes =
                    ((h - 1) as usize) * (stride as usize) + (w as usize) * (n_ch as usize);
                let src = std::slice::from_raw_parts(pixels, total_bytes);
                let dst = pixmap.data_mut();
                let mut any_visible = false;
                for y in 0..(h as usize) {
                    let row_off = y * (stride as usize);
                    for x in 0..(w as usize) {
                        let si = row_off + x * (n_ch as usize);
                        let di = (y * (w as usize) + x) * 4;
                        let r = src[si];
                        let g = src[si + 1];
                        let b = src[si + 2];
                        if n_ch == 4 {
                            let a = src[si + 3];
                            if a > 8 {
                                any_visible = true;
                            }
                            let au = a as u32;
                            dst[di] = (((r as u32) * au + 127) / 255) as u8;
                            dst[di + 1] = (((g as u32) * au + 127) / 255) as u8;
                            dst[di + 2] = (((b as u32) * au + 127) / 255) as u8;
                            dst[di + 3] = a;
                        } else {
                            any_visible = true;
                            dst[di] = r;
                            dst[di + 1] = g;
                            dst[di + 2] = b;
                            dst[di + 3] = 255;
                        }
                    }
                }
                if any_visible {
                    out_pixmap = Some(BitmapIcon::from_pixmap(pixmap));
                }
            }
        }
        (api.g_object_unref)(pb);
        out_pixmap
    }
}

pub(crate) fn load_icon_file_128(path: &Path) -> Option<BitmapIcon> {
    let p_str = path.to_string_lossy();
    if p_str.contains("-symbolic") || p_str.contains("/symbolic/") {
        return None;
    }
    if let Some(ic) = load_icon_via_gdk_pixbuf(path, 128) {
        return Some(ic);
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        return BitmapIcon::from_png_file_max(path, 128);
    }
    None
}

pub fn resolve_desktop_icon(icon_name: &str, app_id: &str) -> Option<BitmapIcon> {
    let mut roots: Vec<PathBuf> = Vec::with_capacity(5);
    if let Ok(home) = std::env::var("HOME") {
        let hp = PathBuf::from(home);
        roots.push(hp.join(".local/share/icons"));
    }
    roots.push(PathBuf::from("/var/lib/flatpak/exports/share/icons"));
    roots.push(PathBuf::from("/usr/local/share/icons"));
    roots.push(PathBuf::from("/usr/share/icons"));

    const THEMES: &[&str] = &["Papirus", "Papirus-Light", "Papirus-Dark", "hicolor", "breeze", "Adwaita", "gnome", "locolor"];
    const SUBDIRS: &[&str] = &["apps", "devices", "categories", "mimetypes", "places"];
    const SIZES_AND_EXTS: &[(&str, &str)] = &[
        ("scalable", "svg"),
        ("scalable", "svgz"),
        ("64x64", "svg"),
        ("48x48", "svg"),
        ("128x128", "svg"),
        ("512x512", "png"),
        ("256x256@2", "png"),
        ("256x256", "png"),
        ("128x128@2", "png"),
        ("128x128", "png"),
        ("96x96", "png"),
        ("64x64", "png"),
        ("48x48", "png"),
        ("32x32", "svg"),
        ("32x32", "png"),
    ];

    for raw in [icon_name.trim(), app_id.trim()] {
        if raw.is_empty() || raw.ends_with("-symbolic") {
            continue;
        }
        let direct = Path::new(raw);
        if (direct.is_absolute() || raw.contains('/')) && direct.is_file() {
            if let Some(ic) = load_icon_file_128(direct) {
                return Some(ic);
            }
        }
        let stem = direct
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|_| {
                direct.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "png" | "svg" | "svgz" | "xpm" | "ico"
                    )
                })
            })
            .unwrap_or(raw);
        if stem.is_empty()
            || stem.ends_with("-symbolic")
            || stem.contains('/')
            || stem.contains('\\')
            || stem.contains("..")
            || stem.contains('\0')
        {
            continue;
        }

        for root in &roots {
            if !root.is_dir() {
                continue;
            }
            for theme in THEMES {
                let tdir = root.join(theme);
                if !tdir.is_dir() {
                    continue;
                }
                for &(sz, ext) in SIZES_AND_EXTS {
                    for sub in SUBDIRS {
                        let p = tdir.join(sz).join(sub).join(format!("{stem}.{ext}"));
                        if p.is_file() {
                            if let Some(ic) = load_icon_file_128(&p) {
                                return Some(ic);
                            }
                        }
                    }
                }
            }
        }

        for pix_dir in ["/usr/share/pixmaps", "/usr/local/share/pixmaps"] {
            for ext in ["svg", "png", "xpm"] {
                let p = Path::new(pix_dir).join(format!("{stem}.{ext}"));
                if p.is_file() {
                    if let Some(ic) = load_icon_file_128(&p) {
                        return Some(ic);
                    }
                }
            }
        }
    }
    None
}

async fn find_seat0_session_path(
    sc: &zbus::Connection,
) -> Option<zbus::zvariant::OwnedObjectPath> {
    let my_uid = unsafe { libc::getuid() };
    let reply = sc
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "ListSessions",
            &(),
        )
        .await
        .ok()?;
    type SessRow = (
        String,
        u32,
        String,
        String,
        zbus::zvariant::OwnedObjectPath,
    );
    let rows = reply.body().deserialize::<Vec<SessRow>>().ok()?;
    for (_id, uid, _user, seat, path) in rows {
        if uid == my_uid && seat == "seat0" {
            return Some(path);
        }
    }
    None
}

async fn set_seat0_locked_hint(sc: &zbus::Connection, locked: bool) -> bool {
    let Some(path) = find_seat0_session_path(sc).await else {
        return false;
    };
    sc.call_method(
        Some("org.freedesktop.login1"),
        path.as_str(),
        Some("org.freedesktop.login1.Session"),
        "SetLockedHint",
        &(locked,),
    )
    .await
    .is_ok()
}

/// Verify that a System D-Bus signal sender both owns `org.freedesktop.login1`
/// and runs as UID 0 (`systemd-logind`).
async fn sender_is_root_login1(sc: &zbus::Connection, sender: &str) -> bool {
    let Ok(owner_reply) = sc
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &("org.freedesktop.login1",),
        )
        .await
    else {
        return false;
    };
    let Ok(owner) = owner_reply.body().deserialize::<String>() else {
        return false;
    };
    if owner != sender {
        return false;
    }
    let Ok(uid_reply) = sc
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixUser",
            &(sender,),
        )
        .await
    else {
        return false;
    };
    uid_reply.body().deserialize::<u32>().ok() == Some(0)
}

fn build_logind_session_match_rule(
    session_path: Option<&str>,
) -> Option<zbus::MatchRule<'static>> {
    let b = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .ok()?
        .interface("org.freedesktop.login1.Session")
        .ok()?;
    let b = match session_path {
        Some(p) => b.path(p.to_string()).ok()?,
        None => b,
    };
    Some(b.build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_peripherals_puts_official_pen_first_then_ascending_battery() {
        let mut sys = SysSnapshot::default();
        sys.bt_on = true;
        sys.pen_docked = true;
        sys.pen_pct = 98;
        sys.bt_peripherals = vec![
            BtPeripheral {
                name: "Sony WH-1000XM5".into(),
                mac: "AA:11".into(),
                kind: BtDevKind::Audio,
                battery_pct: Some(82),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
            BtPeripheral {
                name: "MX Anywhere 3S".into(),
                mac: "BB:22".into(),
                kind: BtDevKind::Mouse,
                battery_pct: Some(18),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
            BtPeripheral {
                name: "Keychron K3 Pro".into(),
                mac: "CC:33".into(),
                kind: BtDevKind::Keyboard,
                battery_pct: Some(64),
                official_pen: false,
                paired: true,
                connected: true,
                charging: false,
            },
            BtPeripheral {
                name: "Offline Pad".into(),
                mac: "DD:44".into(),
                kind: BtDevKind::Gamepad,
                battery_pct: Some(5),
                official_pen: false,
                paired: true,
                connected: false,
                charging: false,
            },
        ];

        let sorted = sys.sorted_topbar_peripherals();
        assert_eq!(sorted.len(), 4);
        assert!(sorted[0].official_pen);
        assert_eq!(sorted[0].battery_pct, Some(98));
        assert_eq!(sorted[1].name, "MX Anywhere 3S");
        assert_eq!(sorted[1].battery_pct, Some(18));
        assert_eq!(sorted[2].name, "Keychron K3 Pro");
        assert_eq!(sorted[2].battery_pct, Some(64));
        assert_eq!(sorted[3].name, "Sony WH-1000XM5");
        assert_eq!(sorted[3].battery_pct, Some(82));
    }

    #[test]
    fn default_prefs_keep_corners_and_pen_orb_disabled() {
        let p = ShellPrefs::default();
        assert!(!p.pen_corners);
        assert!(!p.pen_orb);
    }

    #[test]
    fn pactl_filter_matches_sink_and_ignores_sink_input_stream_churn() {
        assert!(tb520fu_sys::audio::is_relevant_pactl_event("Event 'change' on sink #52"));
        assert!(tb520fu_sys::audio::is_relevant_pactl_event("Event 'change' on source #53"));
        assert!(tb520fu_sys::audio::is_relevant_pactl_event("Event 'change' on server #0"));
        assert!(!tb520fu_sys::audio::is_relevant_pactl_event("Event 'change' on sink-input #91"));
        assert!(!tb520fu_sys::audio::is_relevant_pactl_event("Event 'new' on source-output #12"));
        assert!(!tb520fu_sys::audio::is_relevant_pactl_event("Event 'change' on client #44"));
    }

    #[test]
    fn wpctl_volume_parser_handles_normal_and_muted() {
        assert_eq!(tb520fu_sys::audio::parse_wpctl_volume("Volume: 0.40\n"), Some((40, false)));
        assert_eq!(
            tb520fu_sys::audio::parse_wpctl_volume("Volume: 0.62 [MUTED]\n"),
            Some((62, true))
        );
    }

    #[test]
    fn shell_ctrl_socket_parser_handles_osd_and_actions() {
        assert!(matches!(
            parse_shell_ctrl_line("vol +5"),
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::VolumeDelta(5)))
        ));
        assert!(matches!(
            parse_shell_ctrl_line("vol -5"),
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::VolumeDelta(-5)))
        ));
        assert!(matches!(
            parse_shell_ctrl_line("mute"),
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::ToggleMute))
        ));
        assert!(matches!(
            parse_shell_ctrl_line("mic-mute"),
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::ToggleMicMute))
        ));
        assert!(matches!(
            parse_shell_ctrl_line("bri +6"),
            Some(ShellBusEvent::HardwareKeyOsd(HwOsdCmd::BrightnessDelta(6)))
        ));
        assert!(matches!(
            parse_shell_ctrl_line("standby"),
            Some(ShellBusEvent::StartStandby)
        ));
        assert!(matches!(
            parse_shell_ctrl_line("win-menu 42 512.5 58.0 1"),
            Some(ShellBusEvent::OpenWindowMenu {
                win_id: 42,
                is_floating: true,
                ..
            })
        ));
        assert!(matches!(
            parse_shell_ctrl_line("curtain-swipe-begin"),
            Some(ShellBusEvent::CurtainSwipeBegin)
        ));
        assert!(matches!(
            parse_shell_ctrl_line("curtain-swipe -18.5"),
            Some(ShellBusEvent::CurtainSwipeUpdate(v)) if (v + 18.5).abs() < 0.01
        ));
        assert!(matches!(
            parse_shell_ctrl_line("curtain-swipe-end"),
            Some(ShellBusEvent::CurtainSwipeEnd)
        ));
        assert!(matches!(
            parse_shell_ctrl_line("width-presets 25,50,75,100"),
            Some(ShellBusEvent::SetPref {
                ref key,
                ref value_json,
            }) if key == "win_width_presets" && value_json == "25,50,75,100"
        ));
        assert!(matches!(
            parse_shell_ctrl_line("set-pref night_light true"),
            Some(ShellBusEvent::SetPref {
                ref key,
                ref value_json,
            }) if key == "night_light" && value_json == "true"
        ));
        assert!(matches!(
            parse_shell_ctrl_line("lock"),
            Some(ShellBusEvent::LockRequested)
        ));
        // Unauthenticated `unlock` over the user ctrl socket must remain permanently rejected.
        assert!(parse_shell_ctrl_line("unlock").is_none());
    }

    #[test]
    fn shell_prefs_width_presets_normalize_and_set_pref_validates() {
        let mut p = ShellPrefs::default();
        assert_eq!(p.normalized_width_presets(), vec![33, 50, 67, 100]);
        assert!((ShellPrefs::preset_pct_to_proportion(33) - 33.3333).abs() < 1e-4);
        assert!((ShellPrefs::preset_pct_to_proportion(67) - 66.6667).abs() < 1e-4);
        assert!((ShellPrefs::preset_pct_to_proportion(25) - 25.0).abs() < 1e-4);

        assert!(p.apply_set_pref("win_width_presets", "[75, 25, 50, 100, 50]"));
        assert_eq!(p.win_width_presets, vec![25, 50, 75, 100]);

        assert!(p.apply_set_pref("win_width_presets", "10, 60, 120"));
        assert_eq!(p.win_width_presets, vec![20, 60, 100]);

        // Reject single-element or >5-element width preset lists
        assert!(!p.apply_set_pref("win_width_presets", "[50]"));
        assert!(!p.apply_set_pref("win_width_presets", "[20,30,40,50,60,70]"));
        assert!(!p.apply_set_pref("unknown_key", "true"));

        assert!(p.apply_set_pref("night_light", "true"));
        assert!(p.night_light);
        assert!(p.apply_set_pref("skin", "\"glass-light\""));
        assert_eq!(p.skin, Skin::GlassLight);
    }

    #[test]
    fn pen_battery_uses_qi_when_docked_and_ble_when_undocked_without_qi_residual() {
        let mut sys = SysSnapshot::default();
        sys.bt_on = true;
        sys.bt_peripherals = vec![BtPeripheral {
            name: "Lenovo Tab Pen Pro".into(),
            mac: "02:00:00:00:4B:9F".into(),
            kind: BtDevKind::Stylus,
            battery_pct: Some(68),
            official_pen: true,
            paired: true,
            connected: true,
            charging: false,
        }];

        // 1. Undocked + BLE online: must report real-time BLE 68%, even if a stale Qi `pen_pct=100` arrived
        sys.pen_docked = false;
        sys.pen_charging = true;
        sys.pen_pct = 100;
        let undocked_ble = sys.sorted_topbar_peripherals();
        assert_eq!(undocked_ble.len(), 1);
        assert_eq!(undocked_ble[0].name, "Lenovo Tab Pen Pro");
        assert_eq!(undocked_ble[0].battery_pct, Some(68));
        assert!(!undocked_ble[0].charging);

        // 2. Docked + Qi active: Qi reading overrides BLE while magnetically attached
        sys.pen_docked = true;
        sys.pen_charging = true;
        sys.pen_pct = 96;
        let docked_both = sys.sorted_topbar_peripherals();
        assert_eq!(docked_both.len(), 1);
        assert_eq!(docked_both[0].battery_pct, Some(96));
        assert!(docked_both[0].charging);

        // 3. Undocked + BLE asleep/disconnected: must NOT synthesize phantom `QI:PEN` from stale `pen_pct`
        sys.bt_peripherals[0].connected = false;
        sys.pen_docked = false;
        sys.pen_pct = 100;
        let undocked_asleep = sys.sorted_topbar_peripherals();
        assert!(undocked_asleep.is_empty());

        // 4. Docked + BLE asleep/disconnected: synthesizes `QI:PEN` reusing paired BLE alias
        sys.pen_docked = true;
        sys.pen_charging = false;
        sys.pen_pct = 100;
        let docked_qi_only = sys.sorted_topbar_peripherals();
        assert_eq!(docked_qi_only.len(), 1);
        assert_eq!(docked_qi_only[0].mac, "QI:PEN");
        assert_eq!(docked_qi_only[0].name, "Lenovo Tab Pen Pro");
        assert_eq!(docked_qi_only[0].battery_pct, Some(100));
    }

    #[test]
    fn bypass_charge_limit_switches_from_charging_to_bypass_at_90_even_with_charging_status() {
        // Actively charging at 78% toward 90% (`current_now = +3.2A`) -> `bat_charging = true`
        assert!(compute_bat_charging("Charging\n", true, 78, 90, Some(3_200_000)));
        // Reaches 90% (`status` still reports `"Charging"`, `current_now = 0`) -> `bat_charging = false` (`旁路供电中`)
        assert!(!compute_bat_charging("Charging\n", true, 90, 90, Some(0)));
        // In 85..89% recharge hysteresis band with 0 mA -> stays in bypass (`bat_charging = false`)
        assert!(!compute_bat_charging("Charging\n", true, 88, 90, Some(0)));
        // Recharging back up from 85% (`current_now = +2.5A`) -> `bat_charging = true`
        assert!(compute_bat_charging("Charging\n", true, 85, 90, Some(2_500_000)));
        // Normal 100% mode (`charge_limit = 100`) at 90% -> `bat_charging = true`
        assert!(compute_bat_charging("Charging\n", true, 90, 100, Some(2_500_000)));
        // Unplugged (`usb_online = false`) -> always `false`
        assert!(!compute_bat_charging("Full\n", false, 100, 100, Some(0)));
    }

    #[test]
    fn focus_dnd_schedule_and_accent_wallpaper_prefs_work() {
        // Overnight schedule: 23:00 -> 07:30
        assert!(is_hm_in_window(23 * 60 + 15, "23:00", "07:30"));
        assert!(is_hm_in_window(2 * 60, "23:00", "07:30"));
        assert!(!is_hm_in_window(8 * 60, "23:00", "07:30"));
        // Same-day schedule: 12:30 -> 14:00
        assert!(is_hm_in_window(13 * 60, "12:30", "14:00"));
        assert!(!is_hm_in_window(15 * 60, "12:30", "14:00"));

        let mut prefs = ShellPrefs::default();
        assert!(prefs.apply_set_pref("accent", "\"teal\""));
        assert_eq!(prefs.accent, AccentColor::Teal);
        assert!(prefs.apply_set_pref("wallpaper", "\"aurora\""));
        assert_eq!(prefs.wallpaper, "aurora");
        assert!(prefs.apply_set_pref("lock_notif_mode", "\"redact\""));
        assert_eq!(prefs.lock_notif_mode, "redact");

        assert!(prefs.record_seen_notif_app("Telegram"));
        assert!(!prefs.record_seen_notif_app("Telegram"));
        assert!(!prefs.should_suppress_banner(10 * 60, false, "Telegram"));
        // Fullscreen auto-DND suppresses banner
        assert!(prefs.should_suppress_banner(10 * 60, true, "Telegram"));
        // Per-app mute suppresses banner
        assert!(prefs.apply_set_pref("muted_notif_apps", "[\"Telegram\"]"));
        assert!(prefs.is_app_muted("Telegram"));
        assert!(prefs.should_suppress_banner(10 * 60, false, "Telegram"));
    }

    #[test]
    fn logind_session_match_rule_pins_sender_interface_and_session_path() {
        let rule = build_logind_session_match_rule(Some("/org/freedesktop/login1/session/_35"))
            .expect("valid match rule");
        let wire = rule.to_string();
        assert!(wire.contains("sender='org.freedesktop.login1'"), "{wire}");
        assert!(
            wire.contains("interface='org.freedesktop.login1.Session'"),
            "{wire}"
        );
        assert!(
            wire.contains("path='/org/freedesktop/login1/session/_35'"),
            "{wire}"
        );

        let fallback = build_logind_session_match_rule(None).expect("fallback match rule");
        let fb_wire = fallback.to_string();
        assert!(
            fb_wire.contains("sender='org.freedesktop.login1'"),
            "{fb_wire}"
        );
        assert!(!fb_wire.contains("path="), "{fb_wire}");
    }

    #[test]
    fn g30_desktop_app_matches_category_across_all_six_tabs() {
        let dev_app = DesktopApp {
            id: "org.kde.kate".into(),
            name: "Kate".into(),
            exec_argv: vec!["kate".into()],
            icon_name: "kate".into(),
            categories: vec!["Development".into(), "TextEditor".into()],
            icon: None,
        };
        let favs = vec!["kate".to_string()];
        assert!(dev_app.matches_category(AppCategory::All, &favs));
        assert!(dev_app.matches_category(AppCategory::Fav, &favs));
        assert!(dev_app.matches_category(AppCategory::Dev, &[]));
        assert!(dev_app.matches_category(AppCategory::Office, &[]));
        assert!(!dev_app.matches_category(AppCategory::Media, &[]));
        assert!(!dev_app.matches_category(AppCategory::System, &[]));
    }

    #[test]
    fn g30_hidden_desktop_id_filters_portals_fcitx_and_waydroid_entries() {
        assert!(is_hidden_desktop_id("org.fcitx.Fcitx5"));
        assert!(is_hidden_desktop_id("xdg-desktop-portal-gnome"));
        assert!(is_hidden_desktop_id("waydroid.com.tencent.mm"));
        assert!(is_hidden_desktop_id("python3.13"));
        assert!(is_hidden_desktop_id("nvim"));
        assert!(!is_hidden_desktop_id("firefox-esr"));
        assert!(!is_hidden_desktop_id("btop"));
    }

    #[test]
    fn g30_sys_snapshot_ui_visible_eq_buckets_netspeed_and_ignores_hidden_sensors() {
        let base = SysSnapshot::default();
        let mut drift = base.clone();
        drift.lux += 45.0;
        drift.bat_temp_c += 1.5;
        drift.pen_hover = !base.pen_hover;
        drift.pen_action_seq = 99;
        drift.net_speed_bps = 500; // still 0 KiB/s bucket
        drift.bat_watts = 4.22; // rounds to same 4.2W tenth
        assert!(base.ui_visible_eq(&drift));

        drift.net_speed_bps = 2048;
        assert!(!base.ui_visible_eq(&drift));
    }

    #[test]
    fn g30_shell_prefs_seen_notif_apps_caps_at_32_fifo() {
        let mut prefs = ShellPrefs::default();
        assert!(!prefs.record_seen_notif_app("   "));
        for i in 0..40 {
            assert!(prefs.record_seen_notif_app(&format!("App-{i:02}")));
        }
        assert_eq!(prefs.seen_notif_apps.len(), 32);
        assert_eq!(prefs.seen_notif_apps.first().map(String::as_str), Some("App-08"));
        assert_eq!(prefs.seen_notif_apps.last().map(String::as_str), Some("App-39"));
        assert!(!prefs.record_seen_notif_app("App-39"));
    }

    #[test]
    fn g30_shell_prefs_live_captions_survives_unified_pref_roundtrip() {
        let mut prefs = ShellPrefs::default();
        assert!(!prefs.live_captions);
        assert!(prefs.apply_set_pref("live_captions", "true"));
        assert!(prefs.live_captions);
        assert!(prefs.apply_set_pref("night_light", "true"));
        assert!(prefs.live_captions && prefs.night_light);
        assert!(!prefs.apply_set_pref("live_captions", "\"not-a-bool\""));
    }

    #[test]
    fn g30_should_suppress_banner_handles_case_insensitive_mute_and_disabled_schedule() {
        let mut prefs = ShellPrefs {
            dnd: false,
            dnd_fullscreen: false,
            dnd_schedule_enabled: false,
            dnd_start: "00:00".into(),
            dnd_end: "23:59".into(),
            ..ShellPrefs::default()
        };
        // Schedule is disabled -> must NOT suppress
        assert!(!prefs.should_suppress_banner(12 * 60, false, "Signal"));

        prefs.muted_notif_apps = vec!["signal".into()];
        assert!(prefs.should_suppress_banner(12 * 60, false, "  SIGNAL "));
    }

    #[test]
    fn g30_parse_shell_ctrl_line_rejects_malformed_and_overflow_inputs() {
        assert!(parse_shell_ctrl_line("").is_none());
        assert!(parse_shell_ctrl_line("   \n").is_none());
        assert!(parse_shell_ctrl_line("vol").is_none());
        assert!(parse_shell_ctrl_line("vol 200").is_none()); // > i8::MAX
        assert!(parse_shell_ctrl_line("bri -200").is_none()); // < i8::MIN
        assert!(parse_shell_ctrl_line("win-menu 42 100.0").is_none());
        assert!(parse_shell_ctrl_line("set-pref only_key").is_none());
        assert!(parse_shell_ctrl_line("width-presets").is_none());
        assert!(parse_shell_ctrl_line("width-presets 50").is_none());
    }

    #[test]
    fn g30_parse_shell_ctrl_line_covers_all_overlay_toggle_verbs() {
        assert!(matches!(parse_shell_ctrl_line("console"), Some(ShellBusEvent::ToggleControlCenter)));
        assert!(matches!(parse_shell_ctrl_line("control-center"), Some(ShellBusEvent::ToggleControlCenter)));
        assert!(matches!(parse_shell_ctrl_line("notifications"), Some(ShellBusEvent::ToggleNotifications)));
        assert!(matches!(parse_shell_ctrl_line("close"), Some(ShellBusEvent::DismissOverlays)));
        assert!(matches!(parse_shell_ctrl_line("dismiss"), Some(ShellBusEvent::DismissOverlays)));
        assert!(matches!(parse_shell_ctrl_line("annot"), Some(ShellBusEvent::StartAnnot)));
        assert!(matches!(parse_shell_ctrl_line("quicknote"), Some(ShellBusEvent::ToggleQuickNote)));
        assert!(matches!(parse_shell_ctrl_line("clipboard"), Some(ShellBusEvent::ToggleClipboard)));
        assert!(matches!(parse_shell_ctrl_line("record"), Some(ShellBusEvent::ToggleScreenRecord)));
        assert!(matches!(parse_shell_ctrl_line("screen-record"), Some(ShellBusEvent::ToggleScreenRecord)));
    }

    #[test]
    fn g30_extract_mpris_metadata_parses_title_and_multi_artist_array() {
        let mut dict = zbus::zvariant::Dict::new(
            <&str as zbus::zvariant::Type>::SIGNATURE,
            <Value<'_> as zbus::zvariant::Type>::SIGNATURE,
        );
        dict.append(Value::from("xesam:title"), Value::Value(Box::new(Value::from("  Blue Bird  "))))
            .unwrap();
        let artists = zbus::zvariant::Array::from(vec!["Ikimonogakari", " ", "Guest"]);
        dict.append(Value::from("xesam:artist"), Value::Value(Box::new(Value::Array(artists))))
            .unwrap();
        let owned = OwnedValue::try_from(Value::Dict(dict)).unwrap();
        let (title, artist) = extract_mpris_metadata(&owned);
        assert_eq!(title, "Blue Bird");
        assert_eq!(artist, "Ikimonogakari / Guest");
    }

    #[test]
    fn g30_toggle_bt_device_mac_ignores_empty_and_qi_pen_without_spawning() {
        toggle_bt_device_mac(String::new(), false, false);
        toggle_bt_device_mac("QI:PEN".into(), true, true);
    }

    #[test]
    fn g30_validate_and_stage_set_pref_rejects_bad_value_and_commits_valid() {
        assert!(!validate_and_stage_set_pref("nonexistent_pref_key", "123"));
        assert!(validate_and_stage_set_pref("show_seconds", "true"));
        assert!(live_topbar_flags().0);
        assert!(validate_and_stage_set_pref("show_seconds", "false"));
    }

    #[test]
    fn g30_parse_desktop_file_filters_nodisplay_cli_and_localizes_zh_name() {
        let dir = std::env::temp_dir().join(format!("tb520fu-g30-desk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let hidden = dir.join("hidden-app.desktop");
        fs::write(&hidden, "[Desktop Entry]\nType=Application\nName=Hidden\nNoDisplay=true\nExec=true\n").unwrap();
        assert!(parse_desktop_file(&hidden).is_none());

        let cli = dir.join("cli-only.desktop");
        fs::write(&cli, "[Desktop Entry]\nType=Application\nName=CLI\nTerminal=true\nCategories=Utility;\nExec=true\n").unwrap();
        assert!(parse_desktop_file(&cli).is_none());

        let mon = dir.join("sys-mon.desktop");
        fs::write(
            &mon,
            "[Desktop Entry]\nType=Application\nName=Monitor\nName[zh_CN]=系统监视器\nTerminal=true\nCategories=System;Monitor;\nExec=htop %U\n[Desktop Action New]\nName=IgnoredAction\nExec=false\n",
        )
        .unwrap();
        let parsed = parse_desktop_file(&mon).expect("valid monitor desktop entry");
        assert_eq!(parsed.name, "系统监视器");
        assert_eq!(parsed.exec_argv, vec!["htop"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
