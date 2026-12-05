// SPDX-License-Identifier: MIT
//! Unified declarative TOML configuration (`~/.config/tb520fu/config.toml`) for TB520FU.
//!
//! Designed as the Single Source of Truth shared across `tb520fu-shell`, `tb520fu-osk`,
//! `tb520fu-settings`, CLI scripts, and AI agents:
//! - Human- & agent-friendly commented TOML (`toml_edit` preserves comments on UI mutations).
//! - Directory-level `inotify` (`IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE`) survives atomic
//!   editor renames (`vim`, `sed -i`, `edit_file`, `.tmp -> rename`).
//! - Diff-driven downstream synthesis (`tb520fu-settings.kdl`, `tb520fu-idle.service`,
//!   `fcitx5/config`, and `/run/tb520fu-daemon.sock` hardware state bridge).

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, Table, Value as TomlValue};

use crate::daemon;
use crate::niri_cfg::{self, NiriManagedPrefs};
use crate::osk_ime;
use crate::power_idle::{self, IdleConfig};

pub const TOPBAR_EXCLUSIVE_PX: f64 = 36.0;
pub const NIRI_GAPS_PX: f64 = 12.0;

pub const ALL_CC_TILE_IDS: [&str; 22] = [
    "auto_rotate",
    "auto_brightness",
    "keep_awake",
    "high_refresh",
    "bypass_power",
    "dnd",
    "torch",
    "virtual_keyboard",
    "standby_display",
    "night_light",
    "reading_mode",
    "dark_mode",
    "hdr",
    "aspect_scale",
    "mute",
    "screenshot_annot",
    "screen_record",
    "quick_note",
    "pen_orb",
    "pen_corners",
    "clipboard",
    "lock_screen",
];

pub const DEFAULT_CC_TILES: [&str; 8] = [
    "auto_rotate",
    "auto_brightness",
    "keep_awake",
    "high_refresh",
    "bypass_power",
    "dnd",
    "torch",
    "virtual_keyboard",
];

pub const DEFAULT_COMMENTED_TOML: &str = r#"# TB520FU 桌面统一配置文件 (`~/.config/tb520fu/config.toml`)
# 直接编辑并保存此文件后，顶栏/控制中心 (`tb520fu-shell`)、屏幕键盘 (`tb520fu-osk`)、
# 系统设置 (`tb520fu-settings`) 及 Niri 合成器会自动热重载生效。

[appearance]
# 界面外观: "glass-light" | "glass-dark" | "solid-light" | "solid-dark"
skin = "glass-light"
# 主题强调色: "blue" | "indigo" | "teal" | "amber" | "rose" | "emerald"
accent = "blue"
# 壁纸预设 ("stock" | "warm" | "aurora" | "nebula" | "snow") 或本地图片路径
wallpaper = "stock"

[display]
# 内屏显示缩放倍率: 1.5 | 1.75 | 2.0 | 2.25
scale = 2.0
# 内屏 HDR 高动态范围 (Panel EDR + KTZ8866 HBM)
hdr = true
# HDR 峰值亮度目标 (cd/m², 650..=950)
hdr_peak_nits = 900
# 高刷新率 (true = 120Hz 动态 120/30 无缝调速, false = 锁 60Hz)
high_refresh = true
# 自动旋转屏幕
auto_rotate = true
# 护眼模式
night_light = false
# 阅读模式
reading_mode = false
# 外接显示器配置 (留空表示自动)
ext_name = ""
ext_enabled = true
ext_mode = ""
# 外接显示器排列方向: "left" | "above" | "right"
ext_position = "right"

[window]
# 分栏宽度档位百分比 (2..=5 档, 范围 20..=100)
width_presets = [33, 50, 67, 100]
# 窗口等比缩放: 扣除 36px 顶栏高度后保持原生 16:10 屏幕比例，其余档位同步缩放
aspect_locked_presets = true
# 单列/聚焦列对齐方式: "never" (默认靠左) | "on-overflow" (溢出居中) | "always" (始终居中)
center_focused_column = "never"
# 应用菜单默认启动模式: "new-col" | "stack" | "new-ws"
launch_mode = "new-col"

[control_center]
# 下拉控制中心已启用磁贴顺序 (也可在下拉控制中心点右上角「编辑」自由增删排序)
# 全部可用 ID:
#   "auto_rotate", "auto_brightness", "keep_awake", "high_refresh",
#   "bypass_power", "dnd", "torch", "virtual_keyboard", "standby_display",
#   "night_light", "reading_mode", "dark_mode", "hdr", "aspect_scale",
#   "mute", "screenshot_annot", "quick_note", "pen_orb", "pen_corners",
#   "clipboard", "lock_screen"
tiles = [
    "auto_rotate",
    "auto_brightness",
    "keep_awake",
    "high_refresh",
    "bypass_power",
    "dnd",
    "torch",
    "virtual_keyboard",
]
# 应用抽屉常用列表 (Desktop ID)
favorites = [
    "fyi.tb520fu.Settings",
    "foot",
    "firefox",
    "chromium",
    "org.gnome.Nautilus",
    "mpv",
    "code",
]

[power]
# 性能模式: "power-saver" (省电) | "balanced" (均衡) | "performance" (性能)
profile = "balanced"
# 屏幕常亮开关
keep_awake = false
# 屏幕常亮持久记忆 (true = 锁屏/重启后仍保留常亮状态; false = 锁屏或重启后自动关闭)
keep_awake_persist = true
# 插电待机显示
standby_companion = true
# 空闲自动锁屏秒数 (-1 = 永不, 60, 120, 300, 600)
lock_secs = 600
# 锁屏后自动休眠秒数 (0 = 不自动休眠, 300, 600, 1800)
suspend_secs = 0

[hardware]
# 自动调节屏幕亮度
autobright = true
# 充电保护上限百分比 (90 = 旁路直供保护, 100 = 充满)
charge_limit = 90

[notifications]
dnd = false
dnd_fullscreen = true
dnd_schedule_enabled = false
dnd_start = "23:00"
dnd_end = "07:30"
# 锁屏通知显示: "full" | "redact" | "hide"
lock_notif_mode = "full"
# 横幅停留时长 (毫秒): 3000 | 4200 | 8000
banner_timeout_ms = 4200
seen_apps = ["系统通知", "日历"]
muted_apps = []

[input]
tp_tap = true
tp_natural_scroll = true
tp_speed_pct = 55
kb_caps_ctrl = false
# 输入法切换快捷键: "ctrl-space" | "shift-l" | "super-space"
ime_trigger = "ctrl-space"
pen_corners = false
pen_orb = false

[osk]
auto_popup = true
# 键盘布局形态: "dock" | "split" | "float"
mode = "dock"
height_scale = 1.0
sound_on = true
# 按键音色: "std" | "soft" | "mech"
sound = "std"
sound_volume = 5
haptic_level = 3
bubble = true
flick = true
cursor_swipe = true
tap_glow = true
sym_lock = false
float_x = 560
float_y = 360
pinned = []
recent_emoji = []
"#;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_true() -> bool {
    true
}
fn default_skin() -> String {
    "glass-light".into()
}
fn default_accent() -> String {
    "blue".into()
}
fn default_wallpaper() -> String {
    "stock".into()
}
fn default_scale() -> f64 {
    2.0
}
fn default_hdr_peak() -> u16 {
    900
}
fn default_ext_pos() -> String {
    "right".into()
}
fn default_width_presets() -> Vec<u8> {
    vec![33, 50, 67, 100]
}
fn default_center_col() -> String {
    "never".into()
}
fn default_launch_mode() -> String {
    "new-col".into()
}
/// `#RGB`, `#RRGGBB` or `#RRGGBBAA` (niri color syntax).
pub fn is_hex_color(s: &str) -> bool {
    let Some(hex) = s.strip_prefix('#') else {
        return false;
    };
    matches!(hex.len(), 3 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

fn default_gaps() -> u16 {
    12
}
fn default_corner_radius() -> u16 {
    8
}
fn default_border_width() -> u16 {
    2
}
fn default_border_color() -> String {
    "#3b82f6".into()
}
fn default_animation_speed() -> f32 {
    1.0
}
fn default_font_scale() -> f32 {
    1.0
}
fn default_cc_tiles() -> Vec<String> {
    DEFAULT_CC_TILES.iter().map(|&s| s.to_string()).collect()
}
fn default_favorites() -> Vec<String> {
    vec![
        "fyi.tb520fu.Settings".into(),
        "foot".into(),
        "firefox".into(),
        "chromium".into(),
        "org.gnome.Nautilus".into(),
        "mpv".into(),
        "code".into(),
    ]
}
fn default_lock_secs() -> i32 {
    600
}
fn default_charge_limit() -> u8 {
    90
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
fn default_seen_apps() -> Vec<String> {
    vec!["系统通知".into(), "日历".into()]
}
fn default_tp_speed() -> u8 {
    55
}
fn default_ime_trigger() -> String {
    "ctrl-space".into()
}
fn default_osk_mode() -> String {
    "dock".into()
}
fn default_height_scale() -> f32 {
    1.0
}
fn default_osk_sound() -> String {
    "std".into()
}
fn default_sound_vol() -> u8 {
    5
}
fn default_haptic_level() -> u8 {
    3
}
fn default_float_x() -> i32 {
    560
}
fn default_float_y() -> i32 {
    360
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppearanceSection {
    #[serde(default = "default_skin")]
    pub skin: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default = "default_wallpaper")]
    pub wallpaper: String,
    /// Shell-wide font scale multiplier (0.8..=1.4).
    #[serde(default = "default_font_scale")]
    pub font_scale: f32,
}

impl Default for AppearanceSection {
    fn default() -> Self {
        Self {
            skin: default_skin(),
            accent: default_accent(),
            wallpaper: default_wallpaper(),
            font_scale: default_font_scale(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplaySection {
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default = "default_true")]
    pub hdr: bool,
    #[serde(default = "default_hdr_peak")]
    pub hdr_peak_nits: u16,
    #[serde(default = "default_true")]
    pub high_refresh: bool,
    #[serde(default = "default_true")]
    pub auto_rotate: bool,
    #[serde(default)]
    pub night_light: bool,
    #[serde(default)]
    pub reading_mode: bool,
    #[serde(default)]
    pub ext_name: String,
    #[serde(default = "default_true")]
    pub ext_enabled: bool,
    #[serde(default)]
    pub ext_mode: String,
    #[serde(default = "default_ext_pos")]
    pub ext_position: String,
}

impl Default for DisplaySection {
    fn default() -> Self {
        Self {
            scale: default_scale(),
            hdr: true,
            hdr_peak_nits: default_hdr_peak(),
            high_refresh: true,
            auto_rotate: true,
            night_light: false,
            reading_mode: false,
            ext_name: String::new(),
            ext_enabled: true,
            ext_mode: String::new(),
            ext_position: default_ext_pos(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowSection {
    #[serde(default = "default_width_presets")]
    pub width_presets: Vec<u8>,
    #[serde(default = "default_true")]
    pub aspect_locked_presets: bool,
    #[serde(default = "default_center_col")]
    pub center_focused_column: String,
    #[serde(default = "default_launch_mode")]
    pub launch_mode: String,
    /// Tiling gap in logical px (`layout { gaps }`), 0..=64.
    #[serde(default = "default_gaps")]
    pub gaps: u16,
    /// Global window corner radius (`window-rule { geometry-corner-radius }`), 0..=48.
    #[serde(default = "default_corner_radius")]
    pub corner_radius: u16,
    /// Focus ring on/off (off renders `focus-ring { width 0 }`).
    #[serde(default = "default_true")]
    pub focus_ring: bool,
    /// Focus ring width in logical px, 0..=12.
    #[serde(default = "default_border_width")]
    pub border_width: u16,
    /// Focus ring active color, `#RGB` / `#RRGGBB` / `#RRGGBBAA`.
    #[serde(default = "default_border_color")]
    pub border_color: String,
    /// Animation speed multiplier (0.25..=3.0); rendered as `animations { slowdown 1/x }`.
    #[serde(default = "default_animation_speed")]
    pub animation_speed: f32,
}

impl Default for WindowSection {
    fn default() -> Self {
        Self {
            width_presets: default_width_presets(),
            aspect_locked_presets: true,
            center_focused_column: default_center_col(),
            launch_mode: default_launch_mode(),
            gaps: default_gaps(),
            corner_radius: default_corner_radius(),
            focus_ring: true,
            border_width: default_border_width(),
            border_color: default_border_color(),
            animation_speed: default_animation_speed(),
        }
    }
}

/// One managed Niri key binding. The whole `binds {}` block is rendered into the
/// managed fragment from this catalog; `config.toml [shortcuts]` stores only overrides.
#[derive(Debug, Clone, Copy)]
pub struct ShortcutDef {
    pub id: &'static str,
    pub label: &'static str,
    pub default_combo: &'static str,
    /// KDL bind properties prefix, e.g. `"repeat=false "` / `"allow-when-locked=true "`.
    pub props: &'static str,
    /// `hotkey-overlay-title` (empty = none).
    pub overlay_title: &'static str,
    /// KDL action body, e.g. `spawn "foot";`.
    pub body: &'static str,
}

pub const SHORTCUT_CATALOG: &[ShortcutDef] = &[
    ShortcutDef { id: "hotkey_overlay", label: "快捷键总览", default_combo: "Mod+Shift+Slash", props: "", overlay_title: "", body: "show-hotkey-overlay;" },
    ShortcutDef { id: "terminal", label: "打开终端 (foot)", default_combo: "Mod+T", props: "", overlay_title: "打开终端 (foot)", body: "spawn \"foot\";" },
    ShortcutDef { id: "terminal_alt", label: "打开终端（回车键）", default_combo: "Mod+Return", props: "", overlay_title: "打开终端 (foot)", body: "spawn \"foot\";" },
    ShortcutDef { id: "overview", label: "切换总览", default_combo: "Mod+O", props: "repeat=false ", overlay_title: "切换总览", body: "toggle-overview;" },
    ShortcutDef { id: "console", label: "三列控制台与应用菜单", default_combo: "Mod+D", props: "", overlay_title: "打开三列控制台与应用菜单", body: "spawn \"tb520fu-shell\" \"console\";" },
    ShortcutDef { id: "control_center", label: "控制中心", default_combo: "Mod+A", props: "", overlay_title: "打开控制中心", body: "spawn \"tb520fu-shell\" \"control-center\";" },
    ShortcutDef { id: "notifications", label: "通知中心", default_combo: "Mod+N", props: "", overlay_title: "打开通知中心", body: "spawn \"tb520fu-shell\" \"notifications\";" },
    ShortcutDef { id: "annot", label: "截屏手写批注", default_combo: "Mod+Shift+S", props: "", overlay_title: "截屏手写批注", body: "spawn \"tb520fu-shell\" \"annot\";" },
    ShortcutDef { id: "quicknote", label: "快速便签", default_combo: "Mod+Shift+N", props: "", overlay_title: "快速便签", body: "spawn \"tb520fu-shell\" \"quicknote\";" },
    ShortcutDef { id: "osk_toggle", label: "切换屏幕键盘", default_combo: "Mod+K", props: "", overlay_title: "切换屏幕键盘", body: "spawn \"tb520fu-osk\" \"toggle\";" },
    ShortcutDef { id: "settings", label: "打开系统设置", default_combo: "Mod+I", props: "", overlay_title: "打开系统设置", body: "spawn \"tb520fu-settings\";" },
    ShortcutDef { id: "settings_alt", label: "打开系统设置（逗号键）", default_combo: "Mod+Comma", props: "", overlay_title: "打开系统设置", body: "spawn \"tb520fu-settings\";" },
    ShortcutDef { id: "lock", label: "锁定屏幕", default_combo: "Super+L", props: "", overlay_title: "锁定屏幕", body: "spawn \"tb520fu-shell\" \"lock\";" },
    ShortcutDef { id: "lock_alt", label: "锁定屏幕（Alt 组合）", default_combo: "Super+Alt+L", props: "", overlay_title: "锁定屏幕", body: "spawn \"tb520fu-shell\" \"lock\";" },
    ShortcutDef { id: "lock_key", label: "键盘锁屏键", default_combo: "XF86ScreenSaver", props: "", overlay_title: "键盘锁屏键", body: "spawn \"tb520fu-shell\" \"lock\";" },
    ShortcutDef { id: "vol_up", label: "音量 +", default_combo: "XF86AudioRaiseVolume", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"vol\" \"+5\";" },
    ShortcutDef { id: "vol_down", label: "音量 -", default_combo: "XF86AudioLowerVolume", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"vol\" \"-5\";" },
    ShortcutDef { id: "mute", label: "静音", default_combo: "XF86AudioMute", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"mute\";" },
    ShortcutDef { id: "mic_mute", label: "麦克风静音", default_combo: "XF86AudioMicMute", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"mic-mute\";" },
    ShortcutDef { id: "media_play", label: "播放 / 暂停", default_combo: "XF86AudioPlay", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"playerctl\" \"play-pause\";" },
    ShortcutDef { id: "media_stop", label: "停止播放", default_combo: "XF86AudioStop", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"playerctl\" \"stop\";" },
    ShortcutDef { id: "media_prev", label: "上一曲", default_combo: "XF86AudioPrev", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"playerctl\" \"previous\";" },
    ShortcutDef { id: "media_next", label: "下一曲", default_combo: "XF86AudioNext", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"playerctl\" \"next\";" },
    ShortcutDef { id: "bri_up", label: "亮度 +", default_combo: "XF86MonBrightnessUp", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"bri\" \"+6\";" },
    ShortcutDef { id: "bri_down", label: "亮度 -", default_combo: "XF86MonBrightnessDown", props: "allow-when-locked=true ", overlay_title: "", body: "spawn \"tb520fu-shell\" \"bri\" \"-6\";" },
    ShortcutDef { id: "close_window", label: "关闭窗口", default_combo: "Mod+Q", props: "repeat=false ", overlay_title: "", body: "close-window;" },
    ShortcutDef { id: "maximize", label: "最大化列", default_combo: "Mod+F", props: "", overlay_title: "", body: "maximize-column;" },
    ShortcutDef { id: "fullscreen", label: "窗口全屏", default_combo: "Mod+Shift+F", props: "", overlay_title: "", body: "fullscreen-window;" },
    ShortcutDef { id: "preset_width", label: "切换列宽预设", default_combo: "Mod+R", props: "", overlay_title: "", body: "switch-preset-column-width;" },
    ShortcutDef { id: "center_col", label: "居中列", default_combo: "Mod+C", props: "", overlay_title: "", body: "center-column;" },
    ShortcutDef { id: "floating", label: "切换浮动窗口", default_combo: "Mod+V", props: "", overlay_title: "", body: "toggle-window-floating;" },
    ShortcutDef { id: "consume_left", label: "并入 / 移出左侧", default_combo: "Mod+BracketLeft", props: "", overlay_title: "", body: "consume-or-expel-window-left;" },
    ShortcutDef { id: "consume_right", label: "并入 / 移出右侧", default_combo: "Mod+BracketRight", props: "", overlay_title: "", body: "consume-or-expel-window-right;" },
    ShortcutDef { id: "focus_left", label: "聚焦左列", default_combo: "Mod+Left", props: "", overlay_title: "", body: "focus-column-left;" },
    ShortcutDef { id: "focus_right", label: "聚焦右列", default_combo: "Mod+Right", props: "", overlay_title: "", body: "focus-column-right;" },
    ShortcutDef { id: "focus_down", label: "聚焦下方窗口 / 工作区", default_combo: "Mod+Down", props: "", overlay_title: "", body: "focus-window-or-workspace-down;" },
    ShortcutDef { id: "focus_up", label: "聚焦上方窗口 / 工作区", default_combo: "Mod+Up", props: "", overlay_title: "", body: "focus-window-or-workspace-up;" },
    ShortcutDef { id: "move_left", label: "左移列", default_combo: "Mod+Ctrl+Left", props: "", overlay_title: "", body: "move-column-left;" },
    ShortcutDef { id: "move_right", label: "右移列", default_combo: "Mod+Ctrl+Right", props: "", overlay_title: "", body: "move-column-right;" },
    ShortcutDef { id: "move_ws_down", label: "移到下方工作区", default_combo: "Mod+Ctrl+Down", props: "", overlay_title: "", body: "move-window-to-workspace-down;" },
    ShortcutDef { id: "move_ws_up", label: "移到上方工作区", default_combo: "Mod+Ctrl+Up", props: "", overlay_title: "", body: "move-window-to-workspace-up;" },
    ShortcutDef { id: "ws1", label: "工作区 1", default_combo: "Mod+1", props: "", overlay_title: "", body: "focus-workspace 1;" },
    ShortcutDef { id: "ws2", label: "工作区 2", default_combo: "Mod+2", props: "", overlay_title: "", body: "focus-workspace 2;" },
    ShortcutDef { id: "ws3", label: "工作区 3", default_combo: "Mod+3", props: "", overlay_title: "", body: "focus-workspace 3;" },
    ShortcutDef { id: "ws4", label: "工作区 4", default_combo: "Mod+4", props: "", overlay_title: "", body: "focus-workspace 4;" },
    ShortcutDef { id: "ws5", label: "工作区 5", default_combo: "Mod+5", props: "", overlay_title: "", body: "focus-workspace 5;" },
    ShortcutDef { id: "screenshot", label: "截屏", default_combo: "Print", props: "", overlay_title: "", body: "screenshot;" },
    ShortcutDef { id: "screenshot_screen", label: "全屏截图", default_combo: "Ctrl+Print", props: "", overlay_title: "", body: "screenshot-screen;" },
    ShortcutDef { id: "screenshot_window", label: "窗口截图", default_combo: "Alt+Print", props: "", overlay_title: "", body: "screenshot-window;" },
    ShortcutDef { id: "quit", label: "退出 Niri", default_combo: "Mod+Shift+E", props: "", overlay_title: "", body: "quit;" },
];

/// `[shortcuts]` — bind id → custom combo overrides (empty string disables a bind).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutsSection {
    pub overrides: std::collections::HashMap<String, String>,
}

/// Light combo grammar check; `niri validate` is the final gate.
fn is_bare_modifier_token(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "mod"
            | "super"
            | "win"
            | "ctrl"
            | "control"
            | "shift"
            | "alt"
            | "mod3"
            | "mod5"
            | "iso_level3_shift"
            | "iso_level5_shift"
    )
}

pub fn is_valid_combo(s: &str) -> bool {
    if s.is_empty() || s.len() > 48 {
        return false;
    }
    let parts: Vec<&str> = s.split('+').collect();
    if !parts.iter().all(|tok| {
        !tok.is_empty()
            && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && tok.bytes().any(|b| b.is_ascii_alphanumeric())
    }) {
        return false;
    }
    let Some((&key, mods)) = parts.split_last() else {
        return false;
    };
    if is_bare_modifier_token(key) {
        return false;
    }
    if !mods.iter().all(|m| is_bare_modifier_token(m)) {
        return false;
    }
    if mods.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    true
}

/// Top-bar status cluster visibility switches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TopbarSection {
    pub show_power_w: bool,
    pub show_netspeed: bool,
    pub show_seconds: bool,
    pub show_battery_pct: bool,
    /// Collapse SNI tray icons behind a single expander chip.
    pub tray_collapse: bool,
}

impl Default for TopbarSection {
    fn default() -> Self {
        Self {
            show_power_w: true,
            show_netspeed: false,
            show_seconds: false,
            show_battery_pct: true,
            tray_collapse: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlCenterSection {
    #[serde(default = "default_cc_tiles")]
    pub tiles: Vec<String>,
    #[serde(default = "default_favorites")]
    pub favorites: Vec<String>,
}

impl Default for ControlCenterSection {
    fn default() -> Self {
        Self {
            tiles: default_cc_tiles(),
            favorites: default_favorites(),
        }
    }
}

fn default_power_profile() -> String {
    "balanced".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerSection {
    #[serde(default = "default_power_profile")]
    pub profile: String,
    #[serde(default)]
    pub keep_awake: bool,
    #[serde(default = "default_true")]
    pub keep_awake_persist: bool,
    #[serde(default = "default_true")]
    pub standby_companion: bool,
    #[serde(default = "default_lock_secs")]
    pub lock_secs: i32,
    #[serde(default)]
    pub suspend_secs: i32,
}

impl Default for PowerSection {
    fn default() -> Self {
        Self {
            profile: default_power_profile(),
            keep_awake: false,
            keep_awake_persist: true,
            standby_companion: true,
            lock_secs: default_lock_secs(),
            suspend_secs: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HardwareSection {
    #[serde(default = "default_true")]
    pub autobright: bool,
    #[serde(default = "default_charge_limit")]
    pub charge_limit: u8,
}

impl Default for HardwareSection {
    fn default() -> Self {
        Self {
            autobright: true,
            charge_limit: default_charge_limit(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationsSection {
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
    #[serde(default = "default_seen_apps")]
    pub seen_apps: Vec<String>,
    #[serde(default)]
    pub muted_apps: Vec<String>,
}

impl Default for NotificationsSection {
    fn default() -> Self {
        Self {
            dnd: false,
            dnd_fullscreen: true,
            dnd_schedule_enabled: false,
            dnd_start: default_dnd_start(),
            dnd_end: default_dnd_end(),
            lock_notif_mode: default_lock_notif_mode(),
            banner_timeout_ms: default_banner_timeout_ms(),
            seen_apps: default_seen_apps(),
            muted_apps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputSection {
    #[serde(default = "default_true")]
    pub tp_tap: bool,
    #[serde(default = "default_true")]
    pub tp_natural_scroll: bool,
    #[serde(default = "default_tp_speed")]
    pub tp_speed_pct: u8,
    #[serde(default)]
    pub kb_caps_ctrl: bool,
    #[serde(default = "default_ime_trigger")]
    pub ime_trigger: String,
    #[serde(default)]
    pub pen_corners: bool,
    #[serde(default)]
    pub pen_orb: bool,
    /// Bottom-left corner swipe-up action id (see `CORNER_ACTIONS`).
    #[serde(default = "default_corner_left")]
    pub corner_left: String,
    /// Bottom-right corner swipe-up action id.
    #[serde(default = "default_corner_right")]
    pub corner_right: String,
}

fn default_corner_left() -> String {
    "quick_note".into()
}
fn default_corner_right() -> String {
    "screenshot_annot".into()
}

/// Selectable bottom-corner gesture actions (id, 中文标签).
pub const CORNER_ACTIONS: &[(&str, &str)] = &[
    ("none", "无动作"),
    ("quick_note", "快速便签"),
    ("screenshot_annot", "截屏批注"),
    ("console", "三列控制台"),
    ("control_center", "控制中心"),
];

impl Default for InputSection {
    fn default() -> Self {
        Self {
            tp_tap: true,
            tp_natural_scroll: true,
            tp_speed_pct: default_tp_speed(),
            kb_caps_ctrl: false,
            ime_trigger: default_ime_trigger(),
            pen_corners: false,
            pen_orb: false,
            corner_left: default_corner_left(),
            corner_right: default_corner_right(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OskSection {
    #[serde(default = "default_true")]
    pub auto_popup: bool,
    #[serde(default = "default_osk_mode")]
    pub mode: String,
    #[serde(default = "default_height_scale")]
    pub height_scale: f32,
    #[serde(default = "default_true")]
    pub sound_on: bool,
    #[serde(default = "default_osk_sound")]
    pub sound: String,
    #[serde(default = "default_sound_vol")]
    pub sound_volume: u8,
    #[serde(default = "default_haptic_level")]
    pub haptic_level: u8,
    #[serde(default = "default_true")]
    pub bubble: bool,
    #[serde(default = "default_true")]
    pub flick: bool,
    #[serde(default = "default_true")]
    pub cursor_swipe: bool,
    #[serde(default = "default_true")]
    pub tap_glow: bool,
    #[serde(default)]
    pub sym_lock: bool,
    #[serde(default = "default_float_x")]
    pub float_x: i32,
    #[serde(default = "default_float_y")]
    pub float_y: i32,
    #[serde(default)]
    pub pinned: Vec<String>,
    #[serde(default)]
    pub recent_emoji: Vec<String>,
}

impl Default for OskSection {
    fn default() -> Self {
        Self {
            auto_popup: true,
            mode: default_osk_mode(),
            height_scale: default_height_scale(),
            sound_on: true,
            sound: default_osk_sound(),
            sound_volume: default_sound_vol(),
            haptic_level: default_haptic_level(),
            bubble: true,
            flick: true,
            cursor_swipe: true,
            tap_glow: true,
            sym_lock: false,
            float_x: default_float_x(),
            float_y: default_float_y(),
            pinned: Vec::new(),
            recent_emoji: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnifiedConfig {
    #[serde(default)]
    pub appearance: AppearanceSection,
    #[serde(default)]
    pub display: DisplaySection,
    #[serde(default)]
    pub window: WindowSection,
    #[serde(default)]
    pub control_center: ControlCenterSection,
    #[serde(default)]
    pub power: PowerSection,
    #[serde(default)]
    pub hardware: HardwareSection,
    #[serde(default)]
    pub notifications: NotificationsSection,
    #[serde(default)]
    pub input: InputSection,
    #[serde(default)]
    pub osk: OskSection,
    #[serde(default)]
    pub topbar: TopbarSection,
    #[serde(default)]
    pub shortcuts: ShortcutsSection,
}

impl UnifiedConfig {
    pub fn normalize(&mut self) {
        if !matches!(
            self.appearance.skin.as_str(),
            "glass-light" | "glass-dark" | "solid-light" | "solid-dark"
        ) {
            self.appearance.skin = default_skin();
        }
        if !crate::shell_prefs::ACCENT_IDS.contains(&self.appearance.accent.as_str()) {
            self.appearance.accent = default_accent();
        }
        if self.appearance.wallpaper.trim().is_empty() {
            self.appearance.wallpaper = default_wallpaper();
        }

        let raw_scale = if self.display.scale.is_finite() {
            self.display.scale
        } else {
            default_scale()
        };
        self.display.scale = raw_scale.clamp(1.0, 3.0);
        self.display.hdr_peak_nits = self.display.hdr_peak_nits.clamp(650, 950);
        if !matches!(self.display.ext_position.as_str(), "left" | "above" | "right") {
            self.display.ext_position = default_ext_pos();
        }

        self.window.width_presets = normalize_width_presets(&self.window.width_presets);
        self.window.center_focused_column =
            normalize_center_col(&self.window.center_focused_column).to_string();
        if !matches!(
            self.window.launch_mode.as_str(),
            "new-col" | "stack" | "new-ws"
        ) {
            self.window.launch_mode = default_launch_mode();
        }
        self.window.gaps = self.window.gaps.min(64);
        self.window.corner_radius = self.window.corner_radius.min(48);
        self.window.border_width = self.window.border_width.min(12);
        let raw_anim = if self.window.animation_speed.is_finite() {
            self.window.animation_speed
        } else {
            default_animation_speed()
        };
        self.window.animation_speed = raw_anim.clamp(0.25, 3.0);
        if !is_hex_color(&self.window.border_color) {
            self.window.border_color = default_border_color();
        }
        let raw_font = if self.appearance.font_scale.is_finite() {
            self.appearance.font_scale
        } else {
            default_font_scale()
        };
        self.appearance.font_scale = raw_font.clamp(0.8, 1.4);
        self.shortcuts.overrides.retain(|k, v| {
            SHORTCUT_CATALOG.iter().any(|d| d.id == k) && (v.is_empty() || is_valid_combo(v))
        });
        if !CORNER_ACTIONS.iter().any(|&(id, _)| id == self.input.corner_left) {
            self.input.corner_left = default_corner_left();
        }
        if !CORNER_ACTIONS.iter().any(|&(id, _)| id == self.input.corner_right) {
            self.input.corner_right = default_corner_right();
        }

        self.control_center.tiles = normalize_cc_tiles(&self.control_center.tiles);

        self.power.profile = match self.power.profile.trim() {
            "power-saver" | "powersave" => "power-saver".into(),
            "performance" => "performance".into(),
            _ => "balanced".into(),
        };
        self.power.suspend_secs = self.power.suspend_secs.max(0);
        self.hardware.charge_limit = self.hardware.charge_limit.clamp(50, 100);

        if !matches!(
            self.notifications.lock_notif_mode.as_str(),
            "full" | "redact" | "hide"
        ) {
            self.notifications.lock_notif_mode = default_lock_notif_mode();
        }
        self.notifications.banner_timeout_ms =
            self.notifications.banner_timeout_ms.clamp(1500, 15000);

        self.input.tp_speed_pct = self.input.tp_speed_pct.min(100);
        if !matches!(
            self.input.ime_trigger.as_str(),
            "ctrl-space" | "shift-l" | "super-space"
        ) {
            self.input.ime_trigger = default_ime_trigger();
        }

        self.osk.mode = match self.osk.mode.to_ascii_lowercase().as_str() {
            "split" => "split".into(),
            "float" => "float".into(),
            _ => "dock".into(),
        };
        let raw_hscale = if self.osk.height_scale.is_finite() {
            self.osk.height_scale
        } else {
            default_height_scale()
        };
        self.osk.height_scale = raw_hscale.clamp(0.75, 1.35);
        if !matches!(self.osk.sound.as_str(), "std" | "soft" | "mech") {
            self.osk.sound = default_osk_sound();
        }
        self.osk.sound_volume = self.osk.sound_volume.min(10);
        self.osk.haptic_level = self.osk.haptic_level.min(5);
    }

    pub fn to_niri_prefs(&self) -> NiriManagedPrefs {
        NiriManagedPrefs {
            dsi_scale: self.display.scale,
            dsi_hdr: self.display.hdr,
            dsi_hdr_peak: self.display.hdr_peak_nits,
            dsi_high_refresh: self.display.high_refresh,
            tp_tap: self.input.tp_tap,
            tp_natural_scroll: self.input.tp_natural_scroll,
            tp_speed_pct: self.input.tp_speed_pct,
            kb_caps_ctrl: self.input.kb_caps_ctrl,
            ext_name: if self.display.ext_name.trim().is_empty() {
                None
            } else {
                Some(self.display.ext_name.clone())
            },
            ext_enabled: self.display.ext_enabled,
            ext_mode: if self.display.ext_mode.trim().is_empty() {
                None
            } else {
                Some(self.display.ext_mode.clone())
            },
            ext_pos: self.display.ext_position.clone(),
            width_presets: self.window.width_presets.clone(),
            aspect_locked_presets: self.window.aspect_locked_presets,
            center_focused_column: self.window.center_focused_column.clone(),
            gaps: self.window.gaps,
            corner_radius: self.window.corner_radius,
            focus_ring: self.window.focus_ring,
            border_width: self.window.border_width,
            border_color: self.window.border_color.clone(),
            animation_speed: self.window.animation_speed,
            shortcut_overrides: self.shortcuts.overrides.clone(),
        }
    }

    pub fn to_idle_config(&self) -> IdleConfig {
        IdleConfig {
            lock_secs: self.power.lock_secs,
            suspend_secs: self.power.suspend_secs,
        }
    }

    pub fn ime_trigger_idx(&self) -> usize {
        match self.input.ime_trigger.as_str() {
            "shift-l" => 1,
            "super-space" => 2,
            _ => 0,
        }
    }

    pub fn set_ime_trigger_idx(&mut self, idx: usize) {
        self.input.ime_trigger = match idx {
            1 => "shift-l".into(),
            2 => "super-space".into(),
            _ => "ctrl-space".into(),
        };
    }
}

pub fn normalize_width_presets(raw: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = raw.iter().map(|&n| n.clamp(20, 100)).collect();
    out.sort_unstable();
    out.dedup();
    out.truncate(5);
    if out.len() < 2 {
        default_width_presets()
    } else {
        out
    }
}

pub fn normalize_center_col(s: &str) -> &'static str {
    match s.trim() {
        "on-overflow" | "overflow" => "on-overflow",
        "always" | "center" => "always",
        _ => "never",
    }
}

pub fn normalize_cc_tiles(raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let id = item.trim();
        if ALL_CC_TILE_IDS.contains(&id) && !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    if out.is_empty() {
        default_cc_tiles()
    } else {
        out
    }
}

/// 口径 A: Scale factor `k` (`0.5..=1.0`) so a `100%` column's net window content box
/// (`W_tile x H_tile`, after subtracting `36px` TopBar and `2*12px` Niri gaps) preserves
/// exact native screen aspect ratio (`sw / sh`), and multi-column splits (`50%+50%`, `33%+67%`)
/// including inter-column gaps sum to the exact same `W_tile,100` width.
pub fn aspect_preset_scale_factor(sw: f64, sh: f64) -> f64 {
    if sw <= 200.0 || sh <= 200.0 {
        return 1.0;
    }
    let h_tile_usable = (sh - TOPBAR_EXCLUSIVE_PX - 2.0 * NIRI_GAPS_PX).max(80.0);
    let w_tile_100 = h_tile_usable * (sw / sh);
    ((w_tile_100 + NIRI_GAPS_PX) / (sw - NIRI_GAPS_PX).max(1.0)).clamp(0.5, 1.0)
}

pub fn base_pct_to_proportion_100(pct: u8) -> f64 {
    match pct {
        33 => 33.333333,
        67 => 66.666667,
        p => (p.clamp(20, 100)) as f64,
    }
}

pub fn effective_preset_pct(pct: u8, aspect_locked: bool, sw: f64, sh: f64) -> f64 {
    let base = base_pct_to_proportion_100(pct);
    let k = if aspect_locked {
        aspect_preset_scale_factor(sw, sh)
    } else {
        1.0
    };
    (base * k).clamp(18.0, 100.0)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/debian"))
}

pub fn config_path() -> PathBuf {
    if let Ok(override_p) = std::env::var("TB520FU_CONFIG") {
        if !override_p.trim().is_empty() {
            return PathBuf::from(override_p);
        }
    }
    home_dir().join(".config/tb520fu/config.toml")
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

pub fn parse_config_str(raw: &str) -> Result<UnifiedConfig, String> {
    let mut cfg: UnifiedConfig = toml::from_str(raw).map_err(|e| e.to_string())?;
    cfg.normalize();
    Ok(cfg)
}

pub(crate) struct FileLockGuard {
    file: fs::File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Acquire a blocking advisory `flock(LOCK_EX)` on `lock_path`.
/// Opening a distinct file description per call serializes BOTH multi-process AND multi-thread
/// writers safely across atomic `rename()` replacements of the target file.
pub(crate) fn acquire_lock_file(lock_path: &Path) -> Option<FileLockGuard> {
    use std::os::unix::io::AsRawFd;
    if let Some(dir) = lock_path.parent() {
        fs::create_dir_all(dir).ok()?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .ok()?;
    let fd = file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            return Some(FileLockGuard { file });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return None;
    }
}

fn lock_path_for_target(path: &Path) -> PathBuf {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    match path.parent() {
        Some(dir) => dir.join(format!(".{fname}.lock")),
        None => PathBuf::from(format!(".{fname}.lock")),
    }
}

pub(crate) fn acquire_reconcile_lock(tag: &str) -> Option<FileLockGuard> {
    let dir = config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home_dir().join(".config/tb520fu"));
    acquire_lock_file(&dir.join(format!(".reconcile-{tag}.lock")))
}

pub fn load_or_migrate() -> UnifiedConfig {
    load_or_migrate_at(&config_path())
}

pub fn load_or_migrate_at(path: &Path) -> UnifiedConfig {
    // Fast lock-free path: writers always update `path` via atomic `rename()`, so any
    // readable, valid file on disk is already a complete snapshot.
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(cfg) = parse_config_str(&raw) {
            return cfg;
        }
    }

    // Slow migration path: serialize cold-start creation across processes/threads.
    let _lock = acquire_lock_file(&lock_path_for_target(path));
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(cfg) = parse_config_str(&raw) {
            return cfg;
        }
    }

    let mut cfg = UnifiedConfig::default();
    if let Some(dir) = path.parent() {
        migrate_from_legacy_dir(dir, &mut cfg);
    }
    cfg.normalize();

    // Best-effort atomic creation of commented `config.toml` (silently skipped if `$HOME` is read-only like `_greetd`)
    let _ = write_commented_config_unlocked(path, &cfg);
    cfg
}

fn migrate_from_legacy_dir(tb_dir: &Path, cfg: &mut UnifiedConfig) {
    // 1. Legacy `shell.json`
    if let Ok(raw) = fs::read_to_string(tb_dir.join("shell.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(s) = v.get("skin").and_then(|x| x.as_str()) {
                cfg.appearance.skin = s.to_string();
            }
            if let Some(s) = v.get("accent").and_then(|x| x.as_str()) {
                cfg.appearance.accent = s.to_string();
            }
            if let Some(s) = v.get("wallpaper").and_then(|x| x.as_str()) {
                cfg.appearance.wallpaper = s.to_string();
            }
            if let Some(b) = v.get("auto_rotate").and_then(|x| x.as_bool()) {
                cfg.display.auto_rotate = b;
            }
            if let Some(b) = v.get("night_light").and_then(|x| x.as_bool()) {
                cfg.display.night_light = b;
            }
            if let Some(b) = v.get("reading_mode").and_then(|x| x.as_bool()) {
                cfg.display.reading_mode = b;
            }
            if let Some(b) = v.get("high_refresh_144").and_then(|x| x.as_bool()) {
                cfg.display.high_refresh = b;
            }
            if let Some(b) = v.get("standby_companion").and_then(|x| x.as_bool()) {
                cfg.power.standby_companion = b;
            }
            if let Some(b) = v.get("dnd").and_then(|x| x.as_bool()) {
                cfg.notifications.dnd = b;
            }
            if let Some(b) = v.get("dnd_fullscreen").and_then(|x| x.as_bool()) {
                cfg.notifications.dnd_fullscreen = b;
            }
            if let Some(b) = v.get("dnd_schedule_enabled").and_then(|x| x.as_bool()) {
                cfg.notifications.dnd_schedule_enabled = b;
            }
            if let Some(s) = v.get("dnd_start").and_then(|x| x.as_str()) {
                cfg.notifications.dnd_start = s.to_string();
            }
            if let Some(s) = v.get("dnd_end").and_then(|x| x.as_str()) {
                cfg.notifications.dnd_end = s.to_string();
            }
            if let Some(s) = v.get("lock_notif_mode").and_then(|x| x.as_str()) {
                cfg.notifications.lock_notif_mode = s.to_string();
            }
            if let Some(n) = v.get("banner_timeout_ms").and_then(|x| x.as_u64()) {
                cfg.notifications.banner_timeout_ms = n as u32;
            }
            if let Some(arr) = v.get("seen_notif_apps").and_then(|x| x.as_array()) {
                cfg.notifications.seen_apps = arr
                    .iter()
                    .filter_map(|i| i.as_str().map(String::from))
                    .collect();
            }
            if let Some(arr) = v.get("muted_notif_apps").and_then(|x| x.as_array()) {
                cfg.notifications.muted_apps = arr
                    .iter()
                    .filter_map(|i| i.as_str().map(String::from))
                    .collect();
            }
            if let Some(b) = v.get("pen_corners").and_then(|x| x.as_bool()) {
                cfg.input.pen_corners = b;
            }
            if let Some(b) = v.get("pen_orb").and_then(|x| x.as_bool()) {
                cfg.input.pen_orb = b;
            }
            if let Some(s) = v.get("launch_mode").and_then(|x| x.as_str()) {
                cfg.window.launch_mode = s.to_string();
            }
            if let Some(arr) = v.get("win_width_presets").and_then(|x| x.as_array()) {
                let p: Vec<u8> = arr
                    .iter()
                    .filter_map(|i| i.as_u64().map(|n| n.clamp(20, 100) as u8))
                    .collect();
                if p.len() >= 2 {
                    cfg.window.width_presets = p;
                }
            }
            if let Some(arr) = v.get("favorites").and_then(|x| x.as_array()) {
                let favs: Vec<String> = arr
                    .iter()
                    .filter_map(|i| i.as_str().map(String::from))
                    .collect();
                if !favs.is_empty() {
                    cfg.control_center.favorites = favs;
                }
            }
        }
    }

    // 2. Legacy `niri-settings.json`
    if let Ok(raw) = fs::read_to_string(tb_dir.join("niri-settings.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(sc) = v.get("dsi_scale").and_then(|x| x.as_f64()) {
                cfg.display.scale = sc;
            }
            if let Some(b) = v.get("dsi_hdr").and_then(|x| x.as_bool()) {
                cfg.display.hdr = b;
            }
            if let Some(pk) = v.get("dsi_hdr_peak").and_then(|x| x.as_u64()) {
                cfg.display.hdr_peak_nits = pk as u16;
            }
            if let Some(b) = v.get("tp_tap").and_then(|x| x.as_bool()) {
                cfg.input.tp_tap = b;
            }
            if let Some(b) = v.get("tp_natural_scroll").and_then(|x| x.as_bool()) {
                cfg.input.tp_natural_scroll = b;
            }
            if let Some(sp) = v.get("tp_speed_pct").and_then(|x| x.as_u64()) {
                cfg.input.tp_speed_pct = sp as u8;
            }
            if let Some(b) = v.get("kb_caps_ctrl").and_then(|x| x.as_bool()) {
                cfg.input.kb_caps_ctrl = b;
            }
            if let Some(s) = v.get("ext_name").and_then(|x| x.as_str()) {
                cfg.display.ext_name = s.to_string();
            }
            if let Some(b) = v.get("ext_enabled").and_then(|x| x.as_bool()) {
                cfg.display.ext_enabled = b;
            }
            if let Some(s) = v.get("ext_mode").and_then(|x| x.as_str()) {
                cfg.display.ext_mode = s.to_string();
            }
            if let Some(s) = v.get("ext_pos").and_then(|x| x.as_str()) {
                cfg.display.ext_position = s.to_string();
            }
        }
    }

    // 3. Legacy `idle.conf`
    if let Ok(raw) = fs::read_to_string(tb_dir.join("idle.conf")) {
        if let Ok(ic) = serde_json::from_str::<IdleConfig>(&raw) {
            cfg.power.lock_secs = ic.lock_secs;
            cfg.power.suspend_secs = ic.suspend_secs;
        }
    }

    // 4. Legacy `osk.json` + `~/.config/fcitx5/config`
    if let Ok(raw) = fs::read_to_string(tb_dir.join("osk.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(b) = v.get("auto_popup").and_then(|x| x.as_bool()) {
                cfg.osk.auto_popup = b;
            }
            if let Some(s) = v.get("mode").and_then(|x| x.as_str()) {
                cfg.osk.mode = s.to_ascii_lowercase();
            }
            if let Some(h) = v.get("hadj").and_then(|x| x.as_f64()) {
                cfg.osk.height_scale = h as f32;
            }
            if let Some(b) = v.get("sound_on").and_then(|x| x.as_bool()) {
                cfg.osk.sound_on = b;
            }
            if let Some(s) = v.get("sound").and_then(|x| x.as_str()) {
                cfg.osk.sound = s.to_string();
            }
            if let Some(n) = v.get("vol").and_then(|x| x.as_u64()) {
                cfg.osk.sound_volume = n as u8;
            }
            if let Some(n) = v.get("haptic_level").and_then(|x| x.as_u64()) {
                cfg.osk.haptic_level = n as u8;
            }
            if let Some(b) = v.get("bubble").and_then(|x| x.as_bool()) {
                cfg.osk.bubble = b;
            }
            if let Some(b) = v.get("flick").and_then(|x| x.as_bool()) {
                cfg.osk.flick = b;
            }
            if let Some(b) = v.get("cursor_swipe").and_then(|x| x.as_bool()) {
                cfg.osk.cursor_swipe = b;
            }
            if let Some(b) = v.get("tap_glow").and_then(|x| x.as_bool()) {
                cfg.osk.tap_glow = b;
            }
            if let Some(b) = v.get("sym_lock").and_then(|x| x.as_bool()) {
                cfg.osk.sym_lock = b;
            }
            if let Some(x) = v.get("float_x").and_then(|x| x.as_i64()) {
                cfg.osk.float_x = x as i32;
            }
            if let Some(y) = v.get("float_y").and_then(|x| x.as_i64()) {
                cfg.osk.float_y = y as i32;
            }
            if let Some(arr) = v.get("pinned").and_then(|x| x.as_array()) {
                cfg.osk.pinned = arr
                    .iter()
                    .filter_map(|i| i.as_str().map(String::from))
                    .collect();
            }
            if let Some(arr) = v.get("recent_emoji").and_then(|x| x.as_array()) {
                cfg.osk.recent_emoji = arr
                    .iter()
                    .filter_map(|i| i.as_str().map(String::from))
                    .collect();
            }
        }
    }
    if let Some(cfg_root) = tb_dir.parent() {
        if let Ok(fc_raw) = fs::read_to_string(cfg_root.join("fcitx5/config")) {
            cfg.set_ime_trigger_idx(osk_ime::parse_fcitx_trigger_idx(&fc_raw));
        }
    }

    // 5. Live daemon hardware state (only when migrating default `~/.config/tb520fu`)
    if std::env::var("TB520FU_CONFIG").is_err() {
        if let Ok(st) = daemon::get_status() {
            cfg.hardware.autobright = st.autobright;
            cfg.hardware.charge_limit = st.charge_limit.clamp(50, 100);
            cfg.power.profile = st.power_profile;
        }
    }
}

fn ensure_table<'a>(doc: &'a mut DocumentMut, section: &str) -> &'a mut Table {
    if !doc.contains_table(section) {
        doc[section] = Item::Table(Table::new());
    }
    doc[section]
        .as_table_mut()
        .expect("section was just inserted as Table")
}

fn set_str_arr(tbl: &mut Table, key: &str, items: &[String]) {
    let mut arr = Array::new();
    for s in items {
        arr.push(s.as_str());
    }
    tbl[key] = Item::Value(TomlValue::Array(arr));
}

fn set_u8_arr(tbl: &mut Table, key: &str, items: &[u8]) {
    let mut arr = Array::new();
    for &n in items {
        arr.push(n as i64);
    }
    tbl[key] = Item::Value(TomlValue::Array(arr));
}

fn sync_struct_to_doc(cfg: &UnifiedConfig, doc: &mut DocumentMut) {
    {
        let t = ensure_table(doc, "appearance");
        t["skin"] = toml_edit::value(cfg.appearance.skin.as_str());
        t["accent"] = toml_edit::value(cfg.appearance.accent.as_str());
        t["wallpaper"] = toml_edit::value(cfg.appearance.wallpaper.as_str());
    }
    {
        let t = ensure_table(doc, "display");
        t["scale"] = toml_edit::value(cfg.display.scale);
        t["hdr"] = toml_edit::value(cfg.display.hdr);
        t["hdr_peak_nits"] = toml_edit::value(cfg.display.hdr_peak_nits as i64);
        t["high_refresh"] = toml_edit::value(cfg.display.high_refresh);
        t["auto_rotate"] = toml_edit::value(cfg.display.auto_rotate);
        t["night_light"] = toml_edit::value(cfg.display.night_light);
        t["reading_mode"] = toml_edit::value(cfg.display.reading_mode);
        t["ext_name"] = toml_edit::value(cfg.display.ext_name.as_str());
        t["ext_enabled"] = toml_edit::value(cfg.display.ext_enabled);
        t["ext_mode"] = toml_edit::value(cfg.display.ext_mode.as_str());
        t["ext_position"] = toml_edit::value(cfg.display.ext_position.as_str());
    }
    {
        let t = ensure_table(doc, "window");
        set_u8_arr(t, "width_presets", &cfg.window.width_presets);
        t["aspect_locked_presets"] = toml_edit::value(cfg.window.aspect_locked_presets);
        t["center_focused_column"] = toml_edit::value(cfg.window.center_focused_column.as_str());
        t["launch_mode"] = toml_edit::value(cfg.window.launch_mode.as_str());
    }
    {
        let t = ensure_table(doc, "control_center");
        set_str_arr(t, "tiles", &cfg.control_center.tiles);
        set_str_arr(t, "favorites", &cfg.control_center.favorites);
    }
    {
        let t = ensure_table(doc, "power");
        t["profile"] = toml_edit::value(cfg.power.profile.as_str());
        t["keep_awake"] = toml_edit::value(cfg.power.keep_awake);
        t["keep_awake_persist"] = toml_edit::value(cfg.power.keep_awake_persist);
        t["standby_companion"] = toml_edit::value(cfg.power.standby_companion);
        t["lock_secs"] = toml_edit::value(cfg.power.lock_secs as i64);
        t["suspend_secs"] = toml_edit::value(cfg.power.suspend_secs as i64);
    }
    {
        let t = ensure_table(doc, "hardware");
        t["autobright"] = toml_edit::value(cfg.hardware.autobright);
        t["charge_limit"] = toml_edit::value(cfg.hardware.charge_limit as i64);
    }
    {
        let t = ensure_table(doc, "notifications");
        t["dnd"] = toml_edit::value(cfg.notifications.dnd);
        t["dnd_fullscreen"] = toml_edit::value(cfg.notifications.dnd_fullscreen);
        t["dnd_schedule_enabled"] = toml_edit::value(cfg.notifications.dnd_schedule_enabled);
        t["dnd_start"] = toml_edit::value(cfg.notifications.dnd_start.as_str());
        t["dnd_end"] = toml_edit::value(cfg.notifications.dnd_end.as_str());
        t["lock_notif_mode"] = toml_edit::value(cfg.notifications.lock_notif_mode.as_str());
        t["banner_timeout_ms"] = toml_edit::value(cfg.notifications.banner_timeout_ms as i64);
        set_str_arr(t, "seen_apps", &cfg.notifications.seen_apps);
        set_str_arr(t, "muted_apps", &cfg.notifications.muted_apps);
    }
    {
        let t = ensure_table(doc, "input");
        t["tp_tap"] = toml_edit::value(cfg.input.tp_tap);
        t["tp_natural_scroll"] = toml_edit::value(cfg.input.tp_natural_scroll);
        t["tp_speed_pct"] = toml_edit::value(cfg.input.tp_speed_pct as i64);
        t["kb_caps_ctrl"] = toml_edit::value(cfg.input.kb_caps_ctrl);
        t["ime_trigger"] = toml_edit::value(cfg.input.ime_trigger.as_str());
        t["pen_corners"] = toml_edit::value(cfg.input.pen_corners);
        t["pen_orb"] = toml_edit::value(cfg.input.pen_orb);
    }
    {
        let t = ensure_table(doc, "osk");
        t["auto_popup"] = toml_edit::value(cfg.osk.auto_popup);
        t["mode"] = toml_edit::value(cfg.osk.mode.as_str());
        t["height_scale"] = toml_edit::value(cfg.osk.height_scale as f64);
        t["sound_on"] = toml_edit::value(cfg.osk.sound_on);
        t["sound"] = toml_edit::value(cfg.osk.sound.as_str());
        t["sound_volume"] = toml_edit::value(cfg.osk.sound_volume as i64);
        t["haptic_level"] = toml_edit::value(cfg.osk.haptic_level as i64);
        t["bubble"] = toml_edit::value(cfg.osk.bubble);
        t["flick"] = toml_edit::value(cfg.osk.flick);
        t["cursor_swipe"] = toml_edit::value(cfg.osk.cursor_swipe);
        t["tap_glow"] = toml_edit::value(cfg.osk.tap_glow);
        t["sym_lock"] = toml_edit::value(cfg.osk.sym_lock);
        t["float_x"] = toml_edit::value(cfg.osk.float_x as i64);
        t["float_y"] = toml_edit::value(cfg.osk.float_y as i64);
        set_str_arr(t, "pinned", &cfg.osk.pinned);
        set_str_arr(t, "recent_emoji", &cfg.osk.recent_emoji);
    }
}

fn atomic_write_str(path: &Path, text: &str) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "invalid config parent dir".to_string())?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let pid = unsafe { libc::getpid() };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    let tmp = dir.join(format!(".{fname}.tmp.{pid}.{seq}"));
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

fn write_commented_config_unlocked(path: &Path, cfg: &UnifiedConfig) -> Result<(), String> {
    let mut doc: DocumentMut = DEFAULT_COMMENTED_TOML
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let mut clean = cfg.clone();
    clean.normalize();
    sync_struct_to_doc(&clean, &mut doc);
    atomic_write_str(path, &doc.to_string())
}

pub fn write_commented_config_at(path: &Path, cfg: &UnifiedConfig) -> Result<(), String> {
    let _lock = acquire_lock_file(&lock_path_for_target(path));
    write_commented_config_unlocked(path, cfg)
}

/// Losslessly mutate `~/.config/tb520fu/config.toml` while preserving all user/agent `#` comments
/// and serializing concurrent writers across processes and threads via advisory `flock(LOCK_EX)`.
pub fn mutate(f: impl FnOnce(&mut UnifiedConfig)) -> Result<UnifiedConfig, String> {
    mutate_at(&config_path(), f)
}

pub fn mutate_at(path: &Path, f: impl FnOnce(&mut UnifiedConfig)) -> Result<UnifiedConfig, String> {
    let _lock = acquire_lock_file(&lock_path_for_target(path));
    let raw_existing = fs::read_to_string(path).ok();
    let mut cfg = raw_existing
        .as_deref()
        .and_then(|r| parse_config_str(r).ok())
        .unwrap_or_else(|| {
            let mut c = UnifiedConfig::default();
            if let Some(dir) = path.parent() {
                migrate_from_legacy_dir(dir, &mut c);
            }
            c.normalize();
            c
        });
    f(&mut cfg);
    cfg.normalize();

    let mut doc: DocumentMut = raw_existing
        .as_deref()
        .and_then(|r| r.parse::<DocumentMut>().ok())
        .or_else(|| DEFAULT_COMMENTED_TOML.parse::<DocumentMut>().ok())
        .unwrap_or_default();
    sync_struct_to_doc(&cfg, &mut doc);
    atomic_write_str(path, &doc.to_string())?;
    Ok(cfg)
}

/// Synchronize `~/.config/gtk-3.0/settings.ini` and `~/.config/gtk-4.0/settings.ini`
/// so GTK3/GTK4 applications (e.g. Firefox browser tab bar / headerbar chrome) match `is_dark`,
/// preserving any custom user keys such as `gtk-font-name`.
/// Returns `true` if at least one file changed on disk (idempotent no-op when already synced).
pub fn sync_gtk_settings_ini_at(config_root: &Path, is_dark: bool) -> bool {
    let gtk_theme = if is_dark { "Adwaita-dark" } else { "Adwaita" };
    let prefer_dark = if is_dark { "1" } else { "0" };
    let icon_theme = if is_dark {
        "Papirus-Dark"
    } else {
        "Papirus-Light"
    };

    let mut changed = false;
    for sub in ["gtk-3.0", "gtk-4.0"] {
        let ini_path = config_root.join(sub).join("settings.ini");
        let existing = fs::read_to_string(&ini_path).unwrap_or_default();
        let mut extra_kv: Vec<String> = Vec::new();
        let mut has_font = false;
        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('[') || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with("gtk-theme-name=")
                || trimmed.starts_with("gtk-application-prefer-dark-theme=")
                || trimmed.starts_with("gtk-icon-theme-name=")
            {
                continue;
            }
            if trimmed.starts_with("gtk-font-name=") {
                has_font = true;
            }
            extra_kv.push(trimmed.to_string());
        }
        if !has_font {
            extra_kv.push("gtk-font-name=Inter 11".to_string());
        }
        let mut out = format!(
            "[Settings]\ngtk-theme-name={gtk_theme}\ngtk-application-prefer-dark-theme={prefer_dark}\ngtk-icon-theme-name={icon_theme}\n"
        );
        for kv in extra_kv {
            out.push_str(&kv);
            out.push('\n');
        }
        if existing != out && atomic_write_str(&ini_path, &out).is_ok() {
            changed = true;
        }
    }
    changed
}

fn sync_desktop_color_scheme_inner(skin: &str, force_gsettings: bool) {
    let _lock = acquire_reconcile_lock("gtk");
    let is_dark = matches!(skin.trim(), "glass-dark" | "solid-dark");
    let changed = sync_gtk_settings_ini_at(&home_dir().join(".config"), is_dark);

    #[cfg(not(test))]
    if changed || force_gsettings {
        let color_scheme = if is_dark {
            "prefer-dark"
        } else {
            "prefer-light"
        };
        let gtk_theme = if is_dark { "Adwaita-dark" } else { "Adwaita" };
        let icon_theme = if is_dark {
            "Papirus-Dark"
        } else {
            "Papirus-Light"
        };
        for args in [
            ["set", "org.gnome.desktop.interface", "color-scheme", color_scheme],
            ["set", "org.gnome.desktop.interface", "gtk-theme", gtk_theme],
            ["set", "org.gnome.desktop.interface", "icon-theme", icon_theme],
        ] {
            let _ = std::process::Command::new("gsettings")
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    #[cfg(test)]
    let _ = (changed, force_gsettings);
}

/// Synchronize XDG Desktop Portal (`org.gnome.desktop.interface` `color-scheme` -> `prefers-color-scheme`)
/// AND GTK3/GTK4 themes (`gtk-theme`, `icon-theme`, `gtk-{3,4}.0/settings.ini`) with `appearance.skin`.
/// Serialized + idempotent so concurrent calls from `tb520fu-settings` and `tb520fu-shell` never double-apply.
pub fn sync_desktop_color_scheme(skin: &str) {
    sync_desktop_color_scheme_inner(skin, false);
}

/// Diff-driven downstream reconciler: updates `tb520fu-settings.kdl`, `tb520fu-idle.service`,
/// `fcitx5/config`, GTK/Portal color-scheme, and `/run/tb520fu-daemon.sock` strictly for fields that changed.
/// Every leaf applier is locked and idempotent (check-before-write), so edits made by `tb520fu-settings`
/// never cause duplicate downstream writes, restarts, or `config.toml` rewrite feedback loops.
pub fn reconcile_downstream(prev: Option<&UnifiedConfig>, next: &UnifiedConfig) {
    let skin_changed = match prev {
        Some(p) => p.appearance.skin != next.appearance.skin,
        None => true,
    };
    if skin_changed {
        sync_desktop_color_scheme_inner(&next.appearance.skin, prev.is_none());
    }

    let niri_changed = match prev {
        Some(p) => p.to_niri_prefs() != next.to_niri_prefs(),
        None => true,
    };
    if niri_changed {
        let np = next.to_niri_prefs();
        if let Err(e) = niri_cfg::save_and_apply_niri_prefs(&np) {
            eprintln!("[tb520fu-config] niri fragment sync warning: {e}");
        }
    }

    let idle_changed = match prev {
        Some(p) => {
            p.power.lock_secs != next.power.lock_secs
                || p.power.suspend_secs != next.power.suspend_secs
        }
        None => false,
    };
    if idle_changed {
        let ic = next.to_idle_config();
        if let Err(e) = power_idle::sync_idle_unit(&ic) {
            eprintln!("[tb520fu-config] idle unit sync warning: {e}");
        }
    }

    let ime_changed = match prev {
        Some(p) => p.input.ime_trigger != next.input.ime_trigger,
        None => false,
    };
    if ime_changed {
        let _ = osk_ime::sync_fcitx_trigger_ini(next.ime_trigger_idx());
    }

    let ab_changed = match prev {
        Some(p) => p.hardware.autobright != next.hardware.autobright,
        None => false,
    };
    let cl_changed = match prev {
        Some(p) => p.hardware.charge_limit != next.hardware.charge_limit,
        None => false,
    };
    let prof_changed = match prev {
        Some(p) => p.power.profile != next.power.profile,
        None => false,
    };

    if ab_changed || cl_changed || prof_changed {
        let live = daemon::get_status().ok();
        if ab_changed && live.as_ref().is_none_or(|d| d.autobright != next.hardware.autobright) {
            let _ = daemon::set_autobright(next.hardware.autobright);
        }
        if cl_changed && live.as_ref().is_none_or(|d| d.charge_limit != next.hardware.charge_limit)
        {
            let _ = daemon::set_charge_limit(next.hardware.charge_limit);
        }
        if prof_changed && live.as_ref().is_none_or(|d| d.power_profile != next.power.profile) {
            let _ = daemon::set_power_profile(&next.power.profile);
        }
    }

    let hr_changed = match prev {
        Some(p) => p.display.high_refresh != next.display.high_refresh,
        None => true,
    };
    if hr_changed {
        let _ = daemon::set_high_refresh(next.display.high_refresh);
    }
}

/// Directory-level `inotify` watcher for `config.toml` (survives atomic rename & vim/agent edits).
pub struct ConfigWatcher {
    fd: i32,
    wd: i32,
    path: PathBuf,
    file_name: String,
    last_hash: u64,
}

impl ConfigWatcher {
    pub fn new(blocking: bool) -> Option<Self> {
        Self::new_for_path(&config_path(), blocking)
    }

    pub fn new_for_path(path: &Path, blocking: bool) -> Option<Self> {
        let dir = path.parent()?;
        let _ = fs::create_dir_all(dir);
        let file_name = path.file_name()?.to_string_lossy().into_owned();
        let last_hash = fs::read(path).map(|b| hash_bytes(&b)).unwrap_or(0);

        let flags = libc::IN_CLOEXEC | if blocking { 0 } else { libc::IN_NONBLOCK };
        let fd = unsafe { libc::inotify_init1(flags) };
        if fd < 0 {
            return None;
        }
        let Ok(c_dir) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
            unsafe { libc::close(fd) };
            return None;
        };
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;
        let wd = unsafe { libc::inotify_add_watch(fd, c_dir.as_ptr(), mask) };
        if wd < 0 {
            unsafe { libc::close(fd) };
            return None;
        }

        Some(Self {
            fd,
            wd,
            path: path.to_path_buf(),
            file_name,
            last_hash,
        })
    }

    /// Wait (if `blocking == true`) or poll (if `blocking == false`) for valid `config.toml` changes.
    pub fn read_next_change(&mut self) -> Option<UnifiedConfig> {
        let mut buf = [0u8; 4096];
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            return None;
        }
        let mut matched_target = false;
        let mut offset = 0usize;
        let total = n as usize;
        let hdr_sz = std::mem::size_of::<libc::inotify_event>();

        while offset + hdr_sz <= total {
            let ev =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const libc::inotify_event) };
            let name_len = ev.len as usize;
            let name_start = offset + hdr_sz;
            if name_len > 0 && name_start + name_len <= total {
                let raw_name = &buf[name_start..name_start + name_len];
                let end = raw_name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(raw_name.len());
                if let Ok(s) = std::str::from_utf8(&raw_name[..end]) {
                    if s == self.file_name {
                        matched_target = true;
                    }
                }
            }
            offset = name_start + name_len;
        }

        // Drain any coalesced follow-up events if non-blocking
        if !matched_target {
            return None;
        }

        let bytes = fs::read(&self.path).ok()?;
        let h = hash_bytes(&bytes);
        if h == self.last_hash {
            return None;
        }
        let raw = std::str::from_utf8(&bytes).ok()?;
        match parse_config_str(raw) {
            Ok(cfg) => {
                self.last_hash = h;
                Some(cfg)
            }
            Err(e) => {
                eprintln!(
                    "[tb520fu-config] ignoring invalid TOML in {}: {e}",
                    self.path.display()
                );
                None
            }
        }
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            if self.wd >= 0 {
                unsafe {
                    libc::inotify_rm_watch(self.fd, self.wd);
                }
            }
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let pid = unsafe { libc::getpid() };
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tb520fu-cfg-test-{tag}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_commented_toml_parses_and_preserves_comments_on_mutation() {
        let dir = temp_test_dir("comments");
        let path = dir.join("config.toml");

        let custom = format!(
            "# Agent custom header note\n{DEFAULT_COMMENTED_TOML}\n# Trailing custom note\n"
        );
        fs::write(&path, custom).unwrap();

        let updated = mutate_at(&path, |c| {
            c.appearance.skin = "glass-dark".into();
            c.power.keep_awake = true;
            c.power.keep_awake_persist = false;
            c.window.aspect_locked_presets = false;
            c.window.center_focused_column = "always".into();
        })
        .unwrap();

        assert_eq!(updated.appearance.skin, "glass-dark");
        assert!(updated.power.keep_awake);
        assert!(!updated.power.keep_awake_persist);
        assert!(!updated.window.aspect_locked_presets);
        assert_eq!(updated.window.center_focused_column, "always");

        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("# Agent custom header note"));
        assert!(on_disk.contains("# Trailing custom note"));
        assert!(on_disk.contains("# 窗口等比缩放"));
        let reparsed = parse_config_str(&on_disk).unwrap();
        assert_eq!(reparsed, updated);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn aspect_locked_presets_math_matches_exact_16_by_10_and_column_sums() {
        let sw = 1472.0;
        let sh = 920.0;
        let p100 = effective_preset_pct(100, true, sw, sh) / 100.0;
        let p50 = effective_preset_pct(50, true, sw, sh) / 100.0;
        let p33 = effective_preset_pct(33, true, sw, sh) / 100.0;
        let p67 = effective_preset_pct(67, true, sw, sh) / 100.0;

        let w_tile = |prop: f64| prop * (sw - NIRI_GAPS_PX) - NIRI_GAPS_PX;
        let h_tile = sh - TOPBAR_EXCLUSIVE_PX - 2.0 * NIRI_GAPS_PX; // 860.0

        assert!((h_tile - 860.0).abs() < 1e-6);
        assert!((w_tile(p100) - 1376.0).abs() < 1e-4);
        assert!((w_tile(p100) / h_tile - 1.6).abs() < 1e-6);
        assert!((w_tile(p50) * 2.0 + NIRI_GAPS_PX - w_tile(p100)).abs() < 1e-3);
        assert!((w_tile(p33) + NIRI_GAPS_PX + w_tile(p67) - w_tile(p100)).abs() < 1e-2);
    }

    #[test]
    fn migrates_legacy_json_and_watches_atomic_reloads() {
        let dir = temp_test_dir("watch");
        fs::write(
            dir.join("shell.json"),
            r#"{"skin":"glass-dark","accent":"teal","night_light":true,"win_width_presets":[25,50,75,100]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("idle.conf"),
            r#"{"lock_secs":300,"suspend_secs":600}"#,
        )
        .unwrap();

        let path = dir.join("config.toml");
        let cfg = load_or_migrate_at(&path);
        assert_eq!(cfg.appearance.skin, "glass-dark");
        assert_eq!(cfg.appearance.accent, "teal");
        assert!(cfg.display.night_light);
        assert_eq!(cfg.window.width_presets, vec![25, 50, 75, 100]);
        assert!(cfg.window.aspect_locked_presets); // user preferred default
        assert_eq!(cfg.power.lock_secs, 300);
        assert_eq!(cfg.power.suspend_secs, 600);

        let mut watcher = ConfigWatcher::new_for_path(&path, false).unwrap();
        assert!(watcher.read_next_change().is_none());

        // Invalid syntax write must be rejected cleanly
        atomic_write_str(&path, "this is [[[ not valid toml").unwrap();
        assert!(watcher.read_next_change().is_none());

        // Valid atomic edit must be detected immediately
        let mut next = cfg.clone();
        next.control_center.tiles = vec!["keep_awake".into(), "night_light".into(), "dnd".into()];
        write_commented_config_at(&path, &next).unwrap();
        let reloaded = watcher.read_next_change().expect("expected reload event");
        assert_eq!(
            reloaded.control_center.tiles,
            vec!["keep_awake", "night_light", "dnd"]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncs_gtk3_and_gtk4_settings_ini_for_light_and_dark_skins() {
        let dir = temp_test_dir("gtk_ini");
        fs::create_dir_all(dir.join("gtk-3.0")).unwrap();
        fs::write(
            dir.join("gtk-3.0/settings.ini"),
            "[Settings]\ngtk-application-prefer-dark-theme=1\ngtk-icon-theme-name=Papirus-Dark\ngtk-font-name=Inter 12\n",
        )
        .unwrap();

        assert!(sync_gtk_settings_ini_at(&dir, false));
        // Second identical call must be an idempotent no-op (returns false, zero redundant rewrites).
        assert!(!sync_gtk_settings_ini_at(&dir, false));
        let light3 = fs::read_to_string(dir.join("gtk-3.0/settings.ini")).unwrap();
        let light4 = fs::read_to_string(dir.join("gtk-4.0/settings.ini")).unwrap();
        assert!(light3.contains("gtk-theme-name=Adwaita\n"));
        assert!(light3.contains("gtk-application-prefer-dark-theme=0\n"));
        assert!(light3.contains("gtk-icon-theme-name=Papirus-Light\n"));
        assert!(light3.contains("gtk-font-name=Inter 12\n")); // preserved custom font!
        assert!(light4.contains("gtk-application-prefer-dark-theme=0\n"));

        assert!(sync_gtk_settings_ini_at(&dir, true));
        assert!(!sync_gtk_settings_ini_at(&dir, true));
        let dark3 = fs::read_to_string(dir.join("gtk-3.0/settings.ini")).unwrap();
        assert!(dark3.contains("gtk-theme-name=Adwaita-dark\n"));
        assert!(dark3.contains("gtk-application-prefer-dark-theme=1\n"));
        assert!(dark3.contains("gtk-icon-theme-name=Papirus-Dark\n"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_mutate_at_preserves_all_updates_under_flock() {
        let dir = temp_test_dir("flock_race");
        let path = dir.join("config.toml");
        let custom = format!("# Keep this header comment\n{DEFAULT_COMMENTED_TOML}");
        fs::write(&path, custom).unwrap();

        let workers = 8usize;
        let per_worker = 20usize;
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..per_worker {
                    let tag = format!("w{w}-item{i}");
                    mutate_at(&p, |c| {
                        c.osk.pinned.push(tag);
                        if w == 0 {
                            c.display.hdr_peak_nits = 700 + (i as u16) * 5;
                        }
                    })
                    .expect("flocked mutate_at must succeed");
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread must not panic");
        }

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# Keep this header comment"));
        let final_cfg = parse_config_str(&raw).unwrap();
        assert_eq!(final_cfg.osk.pinned.len(), workers * per_worker);
        for w in 0..workers {
            for i in 0..per_worker {
                let tag = format!("w{w}-item{i}");
                assert!(
                    final_cfg.osk.pinned.contains(&tag),
                    "lost concurrent update {tag}"
                );
            }
        }
        assert_eq!(final_cfg.display.hdr_peak_nits, 700 + ((per_worker - 1) as u16) * 5);

        let _ = fs::remove_dir_all(&dir);
    }

    const REAL_CONFIG_TOML: &str = include_str!("testdata/config.toml");

    #[test]
    fn parses_real_tablet_config_toml_and_fills_missing_defaults() {
        // 平板真实样本：config.toml（含部分缺省新键如 font_scale、focus_ring、show_power_w、[shortcuts]）
        let cfg = parse_config_str(REAL_CONFIG_TOML).expect("real config.toml must parse");
        assert_eq!(cfg.appearance.skin, "glass-light");
        assert_eq!(cfg.appearance.accent, "blue");
        assert_eq!(cfg.appearance.font_scale, 1.0);
        assert_eq!(cfg.display.scale, 2.0);
        assert_eq!(cfg.display.hdr_peak_nits, 900);
        assert_eq!(cfg.window.width_presets, vec![33, 50, 67, 100]);
        assert!(cfg.window.focus_ring);
        assert_eq!(cfg.window.border_color, "#3b82f6");
        assert_eq!(cfg.control_center.tiles.len(), 9);
        assert_eq!(cfg.control_center.tiles.last().map(String::as_str), Some("dark_mode"));
        assert_eq!(cfg.notifications.seen_apps.len(), 6);
        assert!(cfg.topbar.show_power_w);
        assert!(cfg.topbar.show_battery_pct);
        assert!(!cfg.topbar.show_seconds);
        assert_eq!(cfg.input.corner_left, "quick_note");
        assert!(cfg.shortcuts.overrides.is_empty());

        // 构造样例：空文本全部回退默认值
        assert_eq!(parse_config_str("").unwrap(), UnifiedConfig::default());
    }

    #[test]
    fn parse_config_str_normalizes_invalid_values_and_rejects_bad_toml() {
        // 构造样例：TOML 语法错误与类型不匹配必须返回 Err
        assert!(parse_config_str("[appearance\nskin = \"glass-dark\"").is_err());
        assert!(parse_config_str("[display]\nscale = \"huge\"").is_err());

        // 构造样例：非法枚举、越界数值、非法颜色/快捷键/磁贴 ID 的归一化清洗
        let dirty = r##"
[appearance]
skin = "neon-cyber"
accent = "magenta"
wallpaper = "   "
font_scale = 9.5

[display]
scale = 99.0
hdr_peak_nits = 100
ext_position = "below"

[window]
width_presets = [10]
center_focused_column = "diagonal"
launch_mode = "floating"
gaps = 999
corner_radius = 999
border_width = 99
border_color = "rgb(1,2,3)"
animation_speed = 0.01

[control_center]
tiles = ["unknown_tile", "dnd", "dnd", "torch"]

[power]
profile = "overclock"
suspend_secs = -120

[hardware]
charge_limit = 20

[notifications]
lock_notif_mode = " leak "
banner_timeout_ms = 10

[input]
tp_speed_pct = 250
ime_trigger = "caps"
corner_left = "hack"
corner_right = "hack"

[osk]
mode = "SPLIT"
height_scale = 9.0
sound = "laser"
sound_volume = 99
haptic_level = 99

[shortcuts.overrides]
terminal = "Mod+Return"
quit = ""
close_window = "Mod+Q; spawn \"evil\""
unknown_id = "Mod+Z"
"##;
        let c = parse_config_str(dirty).unwrap();
        assert_eq!(c.appearance.skin, "glass-light");
        assert_eq!(c.appearance.accent, "blue");
        assert_eq!(c.appearance.wallpaper, "stock");
        assert_eq!(c.appearance.font_scale, 1.4);
        assert_eq!(c.display.scale, 3.0);
        assert_eq!(c.display.hdr_peak_nits, 650);
        assert_eq!(c.display.ext_position, "right");
        assert_eq!(c.window.width_presets, vec![33, 50, 67, 100]);
        assert_eq!(c.window.center_focused_column, "never");
        assert_eq!(c.window.launch_mode, "new-col");
        assert_eq!(c.window.gaps, 64);
        assert_eq!(c.window.corner_radius, 48);
        assert_eq!(c.window.border_width, 12);
        assert_eq!(c.window.border_color, "#3b82f6");
        assert_eq!(c.window.animation_speed, 0.25);
        assert_eq!(c.control_center.tiles, vec!["dnd", "torch"]);
        assert_eq!(c.power.profile, "balanced");
        assert_eq!(c.power.suspend_secs, 0);
        assert_eq!(c.hardware.charge_limit, 50);
        assert_eq!(c.notifications.lock_notif_mode, "full");
        assert_eq!(c.notifications.banner_timeout_ms, 1500);
        assert_eq!(c.input.tp_speed_pct, 100);
        assert_eq!(c.input.ime_trigger, "ctrl-space");
        assert_eq!(c.input.corner_left, "quick_note");
        assert_eq!(c.input.corner_right, "screenshot_annot");
        assert_eq!(c.osk.mode, "split");
        assert_eq!(c.osk.height_scale, 1.35);
        assert_eq!(c.osk.sound, "std");
        assert_eq!(c.osk.sound_volume, 10);
        assert_eq!(c.osk.haptic_level, 5);
        assert_eq!(c.shortcuts.overrides.get("terminal").map(String::as_str), Some("Mod+Return"));
        assert_eq!(c.shortcuts.overrides.get("quit").map(String::as_str), Some(""));
        assert!(!c.shortcuts.overrides.contains_key("close_window"));
        assert!(!c.shortcuts.overrides.contains_key("unknown_id"));

        // 构造样例：全非法磁贴列表回退默认 8 磁贴
        let empty_tiles = parse_config_str("[control_center]\ntiles = [\"bad_id\"]\n").unwrap();
        assert_eq!(empty_tiles.control_center.tiles, DEFAULT_CC_TILES);

        // 构造样例：非有限浮点数（nan / inf / -inf）回退默认值后再限幅
        let nan_cfg = parse_config_str(
            "[display]\nscale = nan\n[window]\nanimation_speed = inf\n[appearance]\nfont_scale = -inf\n[osk]\nheight_scale = nan\n",
        )
        .unwrap();
        assert_eq!(nan_cfg.display.scale, 2.0);
        assert_eq!(nan_cfg.window.animation_speed, 1.0);
        assert_eq!(nan_cfg.appearance.font_scale, 1.0);
        assert_eq!(nan_cfg.osk.height_scale, 1.0);
    }

    #[test]
    fn hex_color_and_shortcut_combo_validation() {
        // 构造样例：is_hex_color 正常（3/6/8 位）、边界与非法输入
        assert!(is_hex_color("#fff"));
        assert!(is_hex_color("#3b82f6"));
        assert!(is_hex_color("#FFFFFF1A"));
        assert!(!is_hex_color(""));
        assert!(!is_hex_color("#"));
        assert!(!is_hex_color("3b82f6"));
        assert!(!is_hex_color("#12"));
        assert!(!is_hex_color("#1234"));
        assert!(!is_hex_color("#12345"));
        assert!(!is_hex_color("#1234567"));
        assert!(!is_hex_color("#123456789"));
        assert!(!is_hex_color("#12345g"));
        assert!(!is_hex_color(" #3b82f6 "));
        assert!(!is_hex_color("#3b82f6\"\n}"));

        // 构造样例：is_valid_combo 目录默认值、48 字符长度边界与注入拦截
        for def in SHORTCUT_CATALOG {
            assert!(is_valid_combo(def.default_combo), "catalog combo {}", def.default_combo);
        }
        assert!(is_valid_combo(&"A".repeat(48)));
        assert!(!is_valid_combo(&"A".repeat(49)));
        assert!(!is_valid_combo(""));
        assert!(!is_valid_combo("+Mod"));
        assert!(!is_valid_combo("Mod+"));
        assert!(!is_valid_combo("Mod++T"));
        assert!(!is_valid_combo("Mod + T"));
        assert!(!is_valid_combo("Mod+T; spawn \"id\""));
        assert!(!is_valid_combo("Mod+T\n}"));
        assert!(!is_valid_combo("Ctrl-Space"));

        // 构造样例：带下划线的标准 XKB 键名放行，裸修饰符与无修饰符纯数字拒绝，Mod+数字工作区快捷键保持放行
        assert!(is_valid_combo("Mod+Shift_L"));
        assert!(is_valid_combo("Mod+KP_Enter"));
        assert!(is_valid_combo("XF86AudioRaiseVolume"));
        assert!(is_valid_combo("Mod+1"));
        assert!(is_valid_combo("Mod+9"));
        assert!(!is_valid_combo("12345"));
        assert!(!is_valid_combo("Mod"));
        assert!(!is_valid_combo("Mod+Shift"));
        assert!(!is_valid_combo("___"));
    }
}
