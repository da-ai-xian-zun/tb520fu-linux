// SPDX-License-Identifier: MIT
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickToggleId {
    AutoRotate,
    AutoBrightness,
    KeepAwake,
    HighRefresh,
    BypassPower,
    Dnd,
    Torch,
    VirtualKeyboard,
    LiveCaptions,
    NightLight,
    ReadingMode,
    DarkMode,
    Hdr,
    AspectScale,
    Mute,
    ScreenshotAnnot,
    ScreenRecord,
    QuickNote,
    PenOrb,
    PenCorners,
    Clipboard,
    LinkEdgeLock,
    ExtDisplay,
    LockScreen,
}

impl QuickToggleId {
    pub const ALL: [Self; 24] = [
        Self::AutoRotate,
        Self::AutoBrightness,
        Self::KeepAwake,
        Self::HighRefresh,
        Self::BypassPower,
        Self::Dnd,
        Self::Torch,
        Self::VirtualKeyboard,
        Self::LiveCaptions,
        Self::NightLight,
        Self::ReadingMode,
        Self::DarkMode,
        Self::Hdr,
        Self::AspectScale,
        Self::Mute,
        Self::ScreenshotAnnot,
        Self::ScreenRecord,
        Self::QuickNote,
        Self::PenOrb,
        Self::PenCorners,
        Self::Clipboard,
        Self::LinkEdgeLock,
        Self::ExtDisplay,
        Self::LockScreen,
    ];

    pub fn as_id(self) -> &'static str {
        match self {
            Self::AutoRotate => "auto_rotate",
            Self::AutoBrightness => "auto_brightness",
            Self::KeepAwake => "keep_awake",
            Self::HighRefresh => "high_refresh",
            Self::BypassPower => "bypass_power",
            Self::Dnd => "dnd",
            Self::Torch => "torch",
            Self::VirtualKeyboard => "virtual_keyboard",
            Self::LiveCaptions => "live_captions",
            Self::NightLight => "night_light",
            Self::ReadingMode => "reading_mode",
            Self::DarkMode => "dark_mode",
            Self::Hdr => "hdr",
            Self::AspectScale => "aspect_scale",
            Self::Mute => "mute",
            Self::ScreenshotAnnot => "screenshot_annot",
            Self::ScreenRecord => "screen_record",
            Self::QuickNote => "quick_note",
            Self::PenOrb => "pen_orb",
            Self::PenCorners => "pen_corners",
            Self::Clipboard => "clipboard",
            Self::LinkEdgeLock => "link_edge_lock",
            Self::ExtDisplay => "ext_display",
            Self::LockScreen => "lock_screen",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|q| q.as_id() == s.trim())
    }

    pub fn meta(self, sys: &SysSnapshot, prefs: &ShellPrefs) -> (&'static str, &'static str, bool) {
        match self {
            Self::AutoRotate => ("rotate", "自动旋转", prefs.auto_rotate),
            Self::AutoBrightness => ("auto_brightness", "自动亮度", sys.autobright),
            Self::KeepAwake => ("coffee", "屏幕常亮", prefs.keep_awake),
            Self::HighRefresh => ("refresh_hz", "高刷新率", prefs.high_refresh),
            Self::BypassPower => ("bypass_power", "旁路供电", sys.charge_limit < 100),
            Self::Dnd => ("moon_dnd", "勿扰模式", prefs.dnd),
            Self::Torch => ("torch", "手电筒", sys.torch),
            Self::VirtualKeyboard => ("keyboard", "虚拟键盘", false),
            Self::LiveCaptions => ("captions", "实时字幕", prefs.live_captions),
            Self::NightLight => ("eye", "护眼模式", prefs.night_light),
            Self::ReadingMode => ("book", "阅读模式", prefs.reading_mode),
            Self::DarkMode => ("theme", "深色模式", !prefs.skin.is_light()),
            Self::Hdr => ("hdr", "HDR 显示", prefs.dsi_hdr),
            Self::AspectScale => ("expand", "等比窗口", prefs.aspect_locked_presets),
            Self::Mute => ("volume_off", "静音", sys.muted),
            Self::ScreenshotAnnot => ("screenshot", "截屏批注", false),
            Self::ScreenRecord => ("record", "屏幕录制", sys.screen_recording),
            Self::QuickNote => ("note", "快速便签", false),
            Self::PenOrb => ("stylus_orb", "手写笔球", prefs.pen_orb),
            Self::PenCorners => ("corner_swipe", "角落手势", prefs.pen_corners),
            Self::Clipboard => ("clipboard", "剪贴板", false),
            Self::LinkEdgeLock => ("lock", "并肩锁边", sys.link_edge_locked),
            Self::ExtDisplay => (
                "monitor_dp",
                "有线副屏",
                crate::sys_state::ext_display_state().active,
            ),
            Self::LockScreen => ("lock", "锁屏", false),
        }
    }

    pub fn subtitle(self, ext: &crate::sys_state::ExtDisplayTileState) -> Option<String> {
        match self {
            Self::ExtDisplay => Some(crate::sys_state::ext_display_subtitle(ext)),
            _ => None,
        }
    }
}

pub(super) fn build_quick_toggles(
    sys: &SysSnapshot,
    prefs: &ShellPrefs,
) -> Vec<(QuickToggleId, &'static str, &'static str, bool)> {
    let ids = tb520fu_sys::config::normalize_cc_tiles(&prefs.cc_tiles);
    let mut out = Vec::with_capacity(ids.len());
    for s in &ids {
        if let Some(qid) = QuickToggleId::from_id(s) {
            let (ic, lbl, active) = qid.meta(sys, prefs);
            out.push((qid, ic, lbl, active));
        }
    }
    if out.is_empty() {
        for &s in &tb520fu_sys::config::DEFAULT_CC_TILES {
            if let Some(qid) = QuickToggleId::from_id(s) {
                let (ic, lbl, active) = qid.meta(sys, prefs);
                out.push((qid, ic, lbl, active));
            }
        }
    }
    out
}

pub(super) fn build_inactive_toggles(
    sys: &SysSnapshot,
    prefs: &ShellPrefs,
) -> Vec<(QuickToggleId, &'static str, &'static str, bool)> {
    let active_ids = tb520fu_sys::config::normalize_cc_tiles(&prefs.cc_tiles);
    let mut out = Vec::new();
    for qid in QuickToggleId::ALL {
        if !active_ids.iter().any(|s| s == qid.as_id()) {
            let (ic, lbl, active) = qid.meta(sys, prefs);
            out.push((qid, ic, lbl, active));
        }
    }
    out
}

impl Curtain {
    pub(super) fn activate_quick_toggle(
        &mut self,
        qid: QuickToggleId,
        sys: &SysSnapshot,
        prefs: &mut ShellPrefs,
        auto_rotate_flag: &AtomicBool,
    ) -> CurtainEffect {
        match qid {
            QuickToggleId::AutoRotate => {
                prefs.auto_rotate = !prefs.auto_rotate;
                auto_rotate_flag.store(prefs.auto_rotate, Ordering::Relaxed);
                crate::sys_state::notify_auto_rotate_changed();
                BackendIntent::Set("auto_rotate", prefs.auto_rotate.to_string()).send();
            }
            QuickToggleId::AutoBrightness => {
                BackendIntent::AutoBrightness(!sys.autobright).send();
            }
            QuickToggleId::KeepAwake => {
                prefs.keep_awake = !prefs.keep_awake;
                BackendIntent::Set("keep_awake", prefs.keep_awake.to_string()).send();
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::HighRefresh => {
                prefs.high_refresh = !prefs.high_refresh;
                BackendIntent::Set("high_refresh", prefs.high_refresh.to_string()).send();
            }
            QuickToggleId::BypassPower => {
                let next = if sys.charge_limit < 100 {
                    100
                } else {
                    crate::sys_state::BYPASS_CHARGE_LIMIT_PCT
                };
                BackendIntent::ChargeLimit(next).send();
            }
            QuickToggleId::Dnd => {
                prefs.dnd = !prefs.dnd;
                BackendIntent::Set("dnd", prefs.dnd.to_string()).send();
            }
            QuickToggleId::Torch => {
                toggle_torch();
            }
            QuickToggleId::VirtualKeyboard => {
                self.close();
                return CurtainEffect::ToggleOsk;
            }
            QuickToggleId::LiveCaptions => {
                prefs.live_captions = !prefs.live_captions;
                prefs.sync_in_memory_snapshot();
                if prefs.live_captions {
                    self.close();
                }
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::NightLight => {
                prefs.night_light = !prefs.night_light;
                BackendIntent::Set("night_light", prefs.night_light.to_string()).send();
            }
            QuickToggleId::ReadingMode => {
                prefs.reading_mode = !prefs.reading_mode;
                BackendIntent::Set("reading_mode", prefs.reading_mode.to_string()).send();
            }
            QuickToggleId::DarkMode => {
                prefs.skin = prefs.skin.toggle_night();
                BackendIntent::Set("skin", prefs.skin.as_str().to_owned()).send();
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::Hdr => {
                prefs.dsi_hdr = !prefs.dsi_hdr;
                BackendIntent::Set("dsi_hdr", prefs.dsi_hdr.to_string()).send();
            }
            QuickToggleId::AspectScale => {
                prefs.aspect_locked_presets = !prefs.aspect_locked_presets;
                BackendIntent::Set(
                    "aspect_locked_presets",
                    prefs.aspect_locked_presets.to_string(),
                )
                .send();
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::Mute => {
                toggle_mute();
            }
            QuickToggleId::ScreenshotAnnot => {
                self.close();
                return CurtainEffect::StartScreenshotAnnot;
            }
            QuickToggleId::ScreenRecord => {
                self.close();
                return CurtainEffect::ToggleScreenRecord;
            }
            QuickToggleId::QuickNote => {
                self.close();
                return CurtainEffect::ToggleQuickNote;
            }
            QuickToggleId::PenOrb => {
                prefs.pen_orb = !prefs.pen_orb;
                BackendIntent::Set("pen_orb", prefs.pen_orb.to_string()).send();
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::PenCorners => {
                prefs.pen_corners = !prefs.pen_corners;
                BackendIntent::Set("pen_corners", prefs.pen_corners.to_string()).send();
                return CurtainEffect::PrefsVisualChanged;
            }
            QuickToggleId::Clipboard => {
                self.close();
                return CurtainEffect::OpenOskClipboard;
            }
            QuickToggleId::LinkEdgeLock => {
                set_link_edge_locked(!sys.link_edge_locked);
            }
            QuickToggleId::ExtDisplay => {
                let target_enabled = !crate::sys_state::ext_display_state().active;
                return CurtainEffect::ToggleExtDisplay {
                    enabled: target_enabled,
                };
            }
            QuickToggleId::LockScreen => {
                self.close();
                return CurtainEffect::LockScreen;
            }
        }
        CurtainEffect::None
    }
}

type Tile = (QuickToggleId, &'static str, &'static str, bool);
pub(super) fn grid_height(count: usize) -> f32 {
    26.0 + count.div_ceil(4).max(1) as f32 * 76.0 - 6.0
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Normal,
    Edit(Option<usize>),
    Add,
}

pub(super) fn grid(ui: &mut Scope<'_>, mut area: RectF, tiles: &[Tile], mode: Mode, alpha: f32) {
    let pal = ui.pal;
    ui.canvas
        .fill_round_rect(area, 24.0, pal.card.with_alpha(alpha));
    if !matches!(mode, Mode::Normal) {
        let title = area.cut_top(36.0, 0.0).pad(16.0, 0.0);
        ui.text.draw_in_rect(
            ui.canvas,
            if matches!(mode, Mode::Add) {
                "可添加"
            } else {
                "已启用"
            },
            title,
            13.0,
            FontWeight::Medium,
            pal.ink2,
            Align::Left,
        );
    }
    let grid = area.pad(10.0, 13.0);
    let ext = crate::sys_state::ext_display_state();
    for (i, &(id, icon, title, active)) in tiles.iter().enumerate() {
        let cell = grid.grid_cell(4, tiles.len().div_ceil(4), i % 4, i / 4, 0.0, 6.0);
        let hit = match mode {
            Mode::Normal => CcHit::QuickToggle(id),
            Mode::Add => CcHit::TileEditAdd(id),
            Mode::Edit(selected) => {
                if selected == Some(i) {
                    ui.canvas.fill_round_rect(cell, 16.0, pal.acc_soft);
                }
                CcHit::TileEditSelectOrSwap(i)
            }
        };
        let status = id.subtitle(&ext);
        ui.compact_tile(
            cell,
            QuickTileOrb {
                state: if active {
                    TileState::Active
                } else {
                    TileState::Off
                },
                title,
                icon,
                status: status.as_deref(),
                primary_hit: Some(hit),
                secondary_hit: None,
            },
        );
        if matches!(mode, Mode::Edit(_)) && tiles.len() > 1 {
            let remove = cell.align_box(28.0, 28.0, 1.0, 0.0);
            let badge = remove.pad(4.0, 4.0);
            ui.canvas.fill_round_rect(badge, 10.0, pal.danger);
            ui.canvas
                .fill_round_rect(badge.align_box(10.0, 2.0, 0.5, 0.5), 1.0, pal.pill_fill);
            ui.register_hit(remove, CcHit::TileEditRemove(id));
        }
    }
}

pub(super) fn editor(ui: &mut Scope<'_>, mut bar: RectF) {
    for (label, id) in [
        ("完成", CcHit::HeaderTileEditToggle),
        ("重置", CcHit::TileEditReset),
    ] {
        let button = bar.cut_right(66.0, 8.0);
        ui.canvas.fill_round_rect(button, 17.0, ui.pal.chip);
        ui.text.draw_in_rect(
            ui.canvas,
            label,
            button,
            13.0,
            FontWeight::SemiBold,
            ui.pal.ink,
            Align::Center,
        );
        ui.register_hit(button, id);
    }
    ui.text.draw_in_rect(
        ui.canvas,
        "编辑",
        bar,
        16.0,
        FontWeight::Bold,
        ui.pal.ink,
        Align::Left,
    );
}
