// SPDX-License-Identifier: MIT
//! Declarative page-to-schema bindings for the settings window.
//!
//! Keeping the bindings beside the page modules makes it possible to audit the
//! settings surface against `CONFIG_SCHEMA` without introducing a second
//! persisted preferences type.

use crate::model::{Field, Page};

mod appearance;
mod control_center;
mod devices;
mod display;
mod hardware;
mod input;
mod network;
mod notifications;
mod osk;
mod power;
mod topbar;
mod window;

pub(crate) fn fields(page: Page) -> &'static [Field] {
    match page {
        Page::Appearance => appearance::FIELDS,
        Page::Display => display::FIELDS,
        Page::Window => window::FIELDS,
        Page::ControlCenter => control_center::FIELDS,
        Page::Power => power::FIELDS,
        Page::Hardware => hardware::FIELDS,
        Page::Notifications => notifications::FIELDS,
        Page::Input => input::FIELDS,
        Page::Osk => osk::FIELDS,
        Page::Topbar => topbar::FIELDS,
        Page::Network => network::FIELDS,
        Page::Devices => devices::FIELDS,
    }
}

pub(crate) fn label(field: Field) -> &'static str {
    match (field.0, field.1) {
        ("appearance", "skin") => "主题",
        ("appearance", "accent") => "强调色",
        ("appearance", "wallpaper") => "壁纸",
        ("appearance", "font_scale") => "字体大小",
        ("display", "scale") => "显示缩放",
        ("display", "hdr") => "高动态范围",
        ("display", "hdr_peak_nits") => "峰值亮度",
        ("display", "high_refresh") => "高刷新率",
        ("display", "auto_rotate") => "自动旋转",
        ("display", "night_light") => "护眼模式",
        ("display", "reading_mode") => "阅读模式",
        ("display", "ext_name") => "外接显示器",
        ("display", "ext_enabled") => "外接显示",
        ("display", "ext_mode") => "外接模式",
        ("display", "ext_position") => "排列方向",
        ("window", "width_presets") => "分栏宽度",
        ("window", "aspect_locked_presets") => "等比缩放",
        ("window", "center_focused_column") => "聚焦列对齐",
        ("window", "launch_mode") => "启动模式",
        ("window", "gaps") => "窗口间距",
        ("window", "outer_flush") => "贴边",
        ("window", "corner_radius") => "窗口圆角",
        ("window", "focus_ring") => "聚焦边框",
        ("window", "border_width") => "边框宽度",
        ("window", "border_color") => "边框颜色",
        ("window", "animation_speed") => "动画速度",
        ("control_center", "tiles") => "磁贴",
        ("control_center", "favorites") => "常用应用",
        ("power", "profile") => "性能模式",
        ("power", "keep_awake") => "屏幕常亮",
        ("power", "keep_awake_persist") => "保持常亮设置",
        ("power", "lock_secs") => "自动锁屏",
        ("power", "suspend_secs") => "自动休眠",
        ("hardware", "autobright") => "自动亮度",
        ("hardware", "charge_limit") => "充电上限",
        ("notifications", "dnd") => "勿扰模式",
        ("notifications", "dnd_fullscreen") => "全屏勿扰",
        ("notifications", "dnd_schedule_enabled") => "勿扰时段",
        ("notifications", "dnd_start") => "开始时间",
        ("notifications", "dnd_end") => "结束时间",
        ("notifications", "lock_notif_mode") => "锁屏通知",
        ("notifications", "banner_timeout_ms") => "横幅时长",
        ("notifications", "seen_apps") => "已见应用",
        ("notifications", "muted_apps") => "静音应用",
        ("input", "tp_tap") => "轻触点按",
        ("input", "tp_natural_scroll") => "自然滚动",
        ("input", "tp_speed_pct") => "触控板速度",
        ("input", "kb_caps_ctrl") => "大写锁定",
        ("input", "ime_trigger") => "输入法切换",
        ("input", "pen_corners") => "角落手势",
        ("input", "pen_orb") => "笔悬浮球",
        ("input", "pen_slot_action") => "取笔动作",
        ("input", "corner_left") => "左角动作",
        ("input", "corner_right") => "右角动作",
        ("osk", "mode") => "键盘形态",
        ("osk", "height_scale") => "键盘高度",
        ("osk", "sound_on") => "按键音",
        ("osk", "sound") => "按键音色",
        ("osk", "sound_volume") => "按键音量",
        ("osk", "haptic_level") => "触感强度",
        ("osk", "bubble") => "按键气泡",
        ("osk", "flick") => "滑动输入",
        ("osk", "cursor_swipe") => "滑动光标",
        ("osk", "tap_glow") => "按键高光",
        ("osk", "sym_lock") => "符号锁定",
        ("osk", "float_x") => "悬浮横坐标",
        ("osk", "float_y") => "悬浮纵坐标",
        ("osk", "pinned") => "固定按键",
        ("osk", "recent_emoji") => "最近表情",
        ("topbar", "show_power_w") => "充电功率",
        ("topbar", "show_netspeed") => "网速",
        ("topbar", "show_seconds") => "秒数",
        ("topbar", "show_battery_pct") => "电量百分比",
        ("topbar", "tray_collapse") => "收纳托盘",
        _ => "设置",
    }
}
