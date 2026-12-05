// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use cosmic_text::Align;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::BitmapIcon;

use crate::niri_ipc::{
    apply_split_preset_for_window, center_window_id, close_window, focus_trailing_empty_workspace,
    move_window_to_tiling_id, NiriSnapshot,
};
use crate::asr_client::{AsrClient, AsrClientMsg};
use crate::statusbar::BAR_HEIGHT;
use crate::sys_state::{media_cmd, ShellPrefs, SysSnapshot};

#[derive(Debug, Clone, Copy)]
pub struct WinMenuState {
    pub win_id: u64,
    pub cx: f32,
    pub ty: f32,
    pub is_floating: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolEffect {
    None,
    FocusQuickNoteOsk,
    SavedToast(&'static str),
    /// Tray menu leaf activated; the shell forwards the DBusMenu `clicked` event.
    TrayMenuLeaf { item_id: String, menu_id: i32 },
    /// Polkit dialog password field tapped: focus + inline OSK.
    PolkitFocusOsk,
    PolkitCancel,
    PolkitSubmit,
    /// Bottom-corner gesture mapped to opening the pull-down console (left wing).
    OpenConsole,
    /// Bottom-corner gesture mapped to opening the control center (right wing).
    OpenControlCenter,
    /// Clipboard history entry selected -> publish text to Wayland selection.
    CopyText(String),
    /// Clipboard history entry selected -> publish PNG to Wayland selection.
    CopyPng(Vec<u8>),
    /// Live Captions close button tapped on the floating glass bar.
    CloseLiveCaptions,
}

/// Selectable bottom-corner swipe-up action (`input.corner_left` / `corner_right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CornerAction {
    None,
    QuickNote,
    ScreenshotAnnot,
    Console,
    ControlCenter,
}

impl CornerAction {
    pub fn parse(s: &str) -> Self {
        match s {
            "quick_note" => Self::QuickNote,
            "screenshot_annot" => Self::ScreenshotAnnot,
            "console" => Self::Console,
            "control_center" => Self::ControlCenter,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StrokePt {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[derive(Debug, Clone)]
pub struct InkStroke {
    pub color: Rgba,
    pub base_width: f32,
    pub pts: Vec<StrokePt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotTool {
    Pen,
    Highlighter,
    Arrow,
    Rect,
    Mosaic,
}

#[derive(Debug, Clone)]
pub enum AnnotItem {
    Pen(InkStroke),
    Highlighter(InkStroke),
    Arrow {
        color: Rgba,
        width: f32,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Rect {
        color: Rgba,
        width: f32,
        rect: RectF,
    },
    Mosaic {
        rect: RectF,
        cells: Vec<(RectF, Rgba)>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAnnotExport {
    None,
    SaveFile,
    CopyClipboard,
}

const INK_COLORS: [Rgba; 5] = [
    Rgba::hex(0xff453a),
    Rgba::hex(0xff9f0a),
    Rgba::hex(0x32d74b),
    Rgba::hex(0x3b82f6),
    Rgba::WHITE,
];

const INK_WIDTHS: [f32; 3] = [2.6, 5.0, 9.0];

#[derive(Debug, Clone, Copy)]
enum ToolHit {
    // Media IslandPop
    IslandPrev,
    IslandPlayPause,
    IslandNext,
    // Quick Note
    NoteFocusInput,
    NoteClear,
    NoteClose,
    // Pen Orb
    OrbToggleMenu,
    OrbAnnot,
    OrbNote,
    OrbNewWs,
    // Window Top-Pill Liquid Glass Capsule (2-Row: Presets + Center/Close)
    WinSplitPreset { win_id: u64, pct: u8 },
    WinMoveToTiling(u64),
    WinCenter(u64),
    WinClose(u64),
    // Annotation Toolbar
    AnnotToolSelect(AnnotTool),
    AnnotColor(usize),
    AnnotWidth(usize),
    AnnotUndo,
    AnnotClear,
    AnnotCopy,
    AnnotSave,
    AnnotClose,
    // Live Captions Bar
    CaptionsTogglePause,
    CaptionsClose,
}

#[derive(Debug, Clone, Copy)]
enum GutterDrag {
    None,
    NoteMove {
        slot: i32,
        dx: f32,
        dy: f32,
    },
    CornerSwipe {
        slot: i32,
        left_corner: bool,
        x0: f32,
        y0: f32,
        fired: bool,
    },
    AnnotDraw {
        slot: i32,
        last_t: Instant,
        vx: f32,
        vy: f32,
        max_press: f32,
    },
    AnnotShape {
        slot: i32,
        tool: AnnotTool,
        x0: f32,
        y0: f32,
    },
}

pub struct CompanionTools {
    // 1. Live Media Controller Popup
    pub island_open: bool,
    pub island_reveal: Spring1D,
    cached_media_title: String,
    cached_media_artist: String,
    cached_media_playing: bool,
    island_rect: RectF,

    // Bottom-corner gesture mapping, refreshed from prefs every tick.
    corner_left: CornerAction,
    corner_right: CornerAction,
    corner_pending: Option<CornerAction>,

    // 2. Quick Note Pad
    pub note_open: bool,
    pub note_focused: bool,
    pub note_text: String,
    pub note_ime_preedit: String,
    pub note_caret_rect: Option<(i32, i32, i32, i32)>,
    pub note_pos: (f32, f32),

    // 3. Screenshot + Stylus Annotation (Pen / Highlighter / Arrow / Rect / Mosaic)
    pub annot_open: bool,
    pub annot_bg: Option<BitmapIcon>,
    pub annot_items: Vec<AnnotItem>,
    pub annot_predicted: Vec<StrokePt>,
    pub annot_tool: AnnotTool,
    pub annot_color_idx: usize,
    pub annot_width_idx: usize,
    pending_annot_export: PendingAnnotExport,
    /// Encoded PNG produced by `AnnotCopy`, drained by the shell main loop into `ClipboardCtl`.
    pub copied_annot_png: Option<Vec<u8>>,

    // 4. Optional Pen Orb
    pub orb_expanded: bool,
    pub orb_pos: (f32, f32),

    // 5. Live Captions streaming ASR state (`source: "system"`)
    asr: AsrClient,
    captions_enabled_prev: bool,
    pub captions_paused: bool,
    pub caption_history: VecDeque<String>,
    pub caption_partial: String,
    pub caption_status: Option<String>,

    // 6. Window Top-Pill Liquid Glass Menu Popover
    pub win_menu: Option<WinMenuState>,
    win_menu_rect: RectF,
    /// SNI tray DBusMenu popup (anchored liquid glass, tools layer).
    pub tray_menu: Option<crate::tray::TrayMenuState>,
    /// Cmd channel into the tray D-Bus thread (close-on-dismiss etc.).
    pub tray_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::tray::TrayCmd>>,
    /// Clipboard History liquid-glass overlay (text + image history).
    pub clip_popup: crate::clip_popup::ClipboardHistoryState,
    /// Polkit authentication dialog (modal liquid-glass password card).
    pub polkit: Option<crate::polkit_agent::PolkitDialog>,
    /// Cmd channel into the polkit agent thread.
    pub polkit_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::polkit_agent::PolkitCmd>>,

    hits: Vec<(RectF, ToolHit)>,
    note_header_rect: RectF,
    annot_bar_rect: RectF,
    last_screen_w: f32,
    last_screen_h: f32,
    last_aspect_locked: bool,
    drag: GutterDrag,
}

impl Default for CompanionTools {
    fn default() -> Self {
        Self::new()
    }
}

impl CompanionTools {
    pub fn new() -> Self {
        let note_text = Self::note_path().and_then(|p| load_note_bounded(&p)).unwrap_or_default();
        Self {
            island_open: false,
            island_reveal: Spring1D::normalized(0.0, 22.0, 1.0),
            cached_media_title: String::new(),
            cached_media_artist: String::new(),
            cached_media_playing: false,
            island_rect: RectF::default(),
            corner_left: CornerAction::QuickNote,
            corner_right: CornerAction::ScreenshotAnnot,
            corner_pending: None,
            note_open: false,
            note_focused: false,
            note_text,
            note_ime_preedit: String::new(),
            note_caret_rect: None,
            note_pos: (1060.0, 88.0),
            annot_open: false,
            annot_bg: None,
            annot_items: Vec::new(),
            annot_predicted: Vec::new(),
            annot_tool: AnnotTool::Pen,
            annot_color_idx: 0,
            annot_width_idx: 1,
            pending_annot_export: PendingAnnotExport::None,
            copied_annot_png: None,
            orb_expanded: false,
            orb_pos: (1404.0, 460.0),
            asr: AsrClient::new(None),
            captions_enabled_prev: false,
            captions_paused: false,
            caption_history: VecDeque::with_capacity(2),
            caption_partial: String::new(),
            caption_status: None,
            win_menu: None,
            win_menu_rect: RectF::default(),
            tray_menu: None,
            tray_tx: None,
            clip_popup: crate::clip_popup::ClipboardHistoryState::new(),
            polkit: None,
            polkit_tx: None,
            hits: Vec::with_capacity(32),
            note_header_rect: RectF::default(),
            annot_bar_rect: RectF::default(),
            last_screen_w: 1472.0,
            last_screen_h: 920.0,
            last_aspect_locked: true,
            drag: GutterDrag::None,
        }
    }

    pub fn open_window_menu(&mut self, win_id: u64, cx: f32, ty: f32, is_floating: bool) {
        if self.win_menu.is_some_and(|m| m.win_id == win_id) {
            self.win_menu = None;
            return;
        }
        HapticEngine::global().pulse_norm(HapticKind::Tick, (cx / self.last_screen_w.max(1.0)).clamp(0.0, 1.0));
        self.win_menu = Some(WinMenuState {
            win_id,
            cx,
            ty,
            is_floating,
        });
    }

    fn note_path() -> Option<PathBuf> {
        safe_user_home().map(|h| h.join(".config/tb520fu/quick_note.txt"))
    }

    pub fn save_note(&self) {
        if let Some(p) = Self::note_path() {
            save_note_atomic(&p, &self.note_text);
        }
    }

    pub fn start_screenshot_annotation(&mut self) {
        let Some(capture_dir) = safe_runtime_dir() else {
            self.annot_bg = None;
            self.annot_open = true;
            return;
        };
        let tmp_png = capture_dir.join(format!("tb520fu_annot_capture_{}.png", std::process::id()));
        let _ = fs::remove_file(&tmp_png);
        let ok = Command::new("grim")
            .arg(&tmp_png)
            .status()
            .is_ok_and(|s| s.success());
        self.annot_bg = if ok {
            BitmapIcon::from_photo_file(&tmp_png, 2944)
        } else {
            None
        };
        let _ = fs::remove_file(&tmp_png);
        self.annot_items.clear();
        self.annot_predicted.clear();
        self.pending_annot_export = PendingAnnotExport::None;
        self.copied_annot_png = None;
        self.annot_open = true;
        self.island_open = false;
        self.clip_popup.close();
    }

    pub fn sync_island(&mut self, sys: &SysSnapshot) {
        let has_media = !sys.media_title.is_empty() || sys.media_playing;
        if !has_media {
            self.island_open = false;
        } else {
            self.cached_media_title = if sys.media_title.is_empty() {
                "正在播放".into()
            } else {
                sys.media_title.clone()
            };
            self.cached_media_artist = sys.media_artist.clone();
            self.cached_media_playing = sys.media_playing;
        }
        self.island_reveal
            .set_target(if self.island_open && has_media { 1.0 } else { 0.0 });
    }

    pub fn set_wakeup_fd(&mut self, wakeup_fd: Option<i32>) {
        self.asr.set_wakeup_fd(wakeup_fd);
    }

    pub fn set_asr_socket_path(&mut self, path: Option<PathBuf>) {
        self.asr.set_socket_path(path);
    }

    /// Synchronize `prefs.live_captions` state transitions and drain non-blocking ASR events.
    /// When `live_captions == false`, maintains zero connections, zero threads, and zero redraws.
    pub fn poll_asr(&mut self, prefs: &ShellPrefs) -> bool {
        let mut changed = false;
        if !prefs.live_captions {
            if self.captions_enabled_prev || self.asr.is_active() {
                self.asr.stop();
                self.captions_enabled_prev = false;
                self.captions_paused = false;
                self.caption_history.clear();
                self.caption_partial.clear();
                self.caption_status = None;
                return true;
            }
            return false;
        }

        if !self.captions_enabled_prev {
            self.captions_enabled_prev = true;
            self.captions_paused = false;
            self.caption_history.clear();
            self.caption_partial.clear();
            self.caption_status = None;
            self.asr.start("system");
            changed = true;
        }

        for msg in self.asr.drain_messages() {
            match msg {
                AsrClientMsg::Partial { text, .. } => {
                    if !self.captions_paused && self.caption_partial != text {
                        self.caption_partial = text;
                        self.caption_status = None;
                        changed = true;
                    }
                }
                AsrClientMsg::Final { text, .. } => {
                    if !self.captions_paused {
                        self.caption_partial.clear();
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            if self.caption_history.len() >= 2 {
                                self.caption_history.pop_front();
                            }
                            self.caption_history.push_back(trimmed.to_string());
                        }
                        self.caption_status = None;
                        changed = true;
                    }
                }
                AsrClientMsg::State { .. } => {}
                AsrClientMsg::ConnectFailed(_) => {
                    self.caption_partial.clear();
                    self.caption_status = Some("实时字幕：语音识别服务未运行".into());
                    changed = true;
                }
                AsrClientMsg::Error(err) => {
                    self.caption_partial.clear();
                    let tip = if err.chars().count() > 36 {
                        "实时字幕：识别流异常已停止".to_string()
                    } else {
                        format!("实时字幕：{err}")
                    };
                    self.caption_status = Some(tip);
                    changed = true;
                }
                AsrClientMsg::Disconnected => {
                    if !self.captions_paused && self.caption_status.is_none() {
                        self.caption_status = Some("实时字幕连接已断开".into());
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub fn is_animating(&self) -> bool {
        self.island_reveal.is_animating()
    }

    pub fn has_visible_layer(&self, prefs: &ShellPrefs, _niri: &NiriSnapshot) -> bool {
        self.annot_open
            || self.win_menu.is_some()
            || self.tray_menu.is_some()
            || self.clip_popup.open
            || self.polkit.is_some()
            || self.island_open
            || self.island_reveal.pos > 0.004
            || self.note_open
            || prefs.live_captions
            || prefs.pen_orb
            || prefs.pen_corners
    }

    pub fn tick(&mut self, dt: f32, sys: &SysSnapshot, prefs: &ShellPrefs) -> bool {
        self.corner_left = CornerAction::parse(&prefs.corner_left);
        self.corner_right = CornerAction::parse(&prefs.corner_right);
        self.sync_island(sys);
        let mut rd = self.island_reveal.step(dt);
        if self.island_reveal.pos <= 0.002 && self.island_reveal.target == 0.0 && !self.island_open {
            self.cached_media_title.clear();
            self.cached_media_artist.clear();
            self.cached_media_playing = false;
        }
        if self.poll_asr(prefs) {
            rd = true;
        }
        rd
    }

    /// Renders active desktop overlays & returns exact `wl_region` input rectangles
    /// so clicks outside handles/popups pass straight through to Niri tiled windows!
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
    ) -> Vec<RectF> {
        self.hits.clear();
        self.win_menu_rect = RectF::default();
        self.island_rect = RectF::default();

        let sw = canvas.logical_width();
        let sh = canvas.logical_height();
        self.last_screen_w = sw.max(1.0);
        self.last_screen_h = sh.max(1.0);
        self.last_aspect_locked = prefs.aspect_locked_presets;

        let has_media = !sys.media_title.is_empty() || sys.media_playing;
        if self.island_open && has_media && self.island_reveal.pos == 0.0 && self.island_reveal.target == 0.0 {
            self.sync_island(sys);
            self.island_reveal.snap(1.0);
        } else {
            self.sync_island(sys);
        }

        // Auto-close window menu if target window closed or Overview opened
        if let Some(wm) = self.win_menu {
            if niri.overview || !niri.windows.iter().any(|w| w.id == wm.win_id) {
                self.win_menu = None;
            }
        }

        // Full-screen Screenshot + Stylus Annotation mode takes exclusive full-screen input
        if self.annot_open {
            self.render_annotation_mode(canvas, icons, text, pal, sw, sh);
            match self.pending_annot_export {
                PendingAnnotExport::None => {}
                PendingAnnotExport::SaveFile => {
                    self.pending_annot_export = PendingAnnotExport::None;
                    save_annotated_canvas(canvas);
                    self.annot_open = false;
                    self.annot_items.clear();
                    self.annot_predicted.clear();
                    self.annot_bg = None;
                }
                PendingAnnotExport::CopyClipboard => {
                    self.pending_annot_export = PendingAnnotExport::None;
                    if let Ok(png_bytes) = canvas.encode_png_bytes() {
                        self.copied_annot_png = Some(png_bytes);
                    }
                    self.annot_open = false;
                    self.annot_items.clear();
                    self.annot_predicted.clear();
                    self.annot_bg = None;
                }
            }
            return vec![RectF::new(0.0, 0.0, sw, sh)];
        }

        canvas.clear(Rgba::TRANSPARENT);
        let mut regions: Vec<RectF> = Vec::with_capacity(12);

        // 1. Window Top-Pill 2-Row Liquid Glass Capsule (Row 1: Width Presets; Row 2: Center + Close)
        if let Some(wm) = self.win_menu {
            let win_opt = niri.windows.iter().find(|w| w.id == wm.win_id);
            let is_floating = win_opt.map(|w| w.is_floating).unwrap_or(wm.is_floating);
            let presets = prefs.normalized_width_presets();
            let pad_x = 10.0_f32;
            let pad_y = 9.0_f32;
            let pill_h = 34.0_f32;
            let row_gap = 7.0_f32;
            let pill_gap = 6.0_f32;
            let n = presets.len().max(2) as f32;
            let min_inner_w = if is_floating { 216.0_f32 } else { 184.0_f32 };
            let raw_row1_w = n * 52.0 + (n - 1.0) * pill_gap;
            let inner_w = raw_row1_w.max(min_inner_w);
            let pill_w = (inner_w - (n - 1.0) * pill_gap) / n;
            let mw = pad_x * 2.0 + inner_w;
            let mh = pad_y * 2.0 + pill_h * 2.0 + row_gap; // 93.0 >= MIN_BLUR_SIDE (40.0)
            let rad = 22.0_f32;

            let mx = (wm.cx - mw * 0.5).clamp(14.0, (sw - mw - 14.0).max(14.0));
            let my = (wm.ty + 14.0).clamp((BAR_HEIGHT as f32) + 8.0, (sh - mh - 18.0).max(60.0));
            let card = RectF::new(mx, my, mw, mh);
            self.win_menu_rect = card;

            let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
            canvas.draw_glass_shadow(card, rad, 16.0, 5.0, if pal.light { 0.18 } else { 0.30 });
            if pal.glass {
                let (glass_tint, glass_rim, sheen) = if pal.light {
                    (
                        Rgba::rgb(244, 247, 255)
                            .lerp(monet.accent, 0.14)
                            .with_alpha(0.56),
                        Rgba::rgba_f(255, 255, 255, 0.82),
                        0.065,
                    )
                } else {
                    (
                        Rgba::rgb(64, 72, 92)
                            .lerp(monet.accent, 0.18)
                            .with_alpha(0.48),
                        Rgba::WHITE.lerp(monet.accent, 0.22).with_alpha(0.38),
                        0.085,
                    )
                };
                canvas.fill_glass_corners_styled(
                    card,
                    [rad; 4],
                    pal,
                    glass_tint,
                    glass_rim,
                    sheen,
                    1.0,
                );
            } else {
                canvas.fill_round_rect(card, rad, pal.card);
                canvas.stroke_round_rect(card, rad, 1.0, pal.hair);
            }
            regions.push(card);

            let pill_well = if !pal.glass {
                pal.chip
            } else if pal.light {
                Rgba::rgba_f(255, 255, 255, 0.50)
            } else {
                Rgba::rgba_f(18, 24, 38, 0.36)
            };
            let pill_rim = if !pal.glass {
                Rgba::TRANSPARENT
            } else if pal.light {
                Rgba::rgba_f(255, 255, 255, 0.66)
            } else {
                Rgba::rgba_f(255, 255, 255, 0.18)
            };

            // Row 1: Proportional Column Width Presets (`[ 33% ] [ 50% ] [ 67% ] [ 100% ]`)
            let row1_y = my + pad_y;
            let cur_prop = win_opt
                .filter(|w| !w.is_floating)
                .map(|w| ((w.tile_width as f32 + 12.0) / (sw - 12.0).max(1.0)).clamp(0.15, 1.0));
            let active_idx = cur_prop.and_then(|cp| {
                presets
                    .iter()
                    .enumerate()
                    .map(|(i, &p)| {
                        let rf = (prefs.effective_preset_proportion(p, sw as f64, sh as f64) / 100.0)
                            as f32;
                        (i, (cp - rf).abs())
                    })
                    .filter(|&(_, diff)| diff <= 0.035)
                    .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(i, _)| i)
            });

            let mut bx = mx + pad_x;
            for (bi, &pct) in presets.iter().enumerate() {
                let br = RectF::new(bx, row1_y, pill_w, pill_h);
                let active = active_idx == Some(bi);
                if active {
                    canvas.fill_round_rect(br, 17.0, pal.acc.with_alpha(0.92));
                    canvas.stroke_round_rect(br, 17.0, 1.0, Rgba::rgba_f(255, 255, 255, 0.34));
                } else {
                    canvas.fill_round_rect(br, 17.0, pill_well);
                    if pill_rim.a > 0 {
                        canvas.stroke_round_rect(br, 17.0, 1.0, pill_rim);
                    }
                }
                let lbl = format!("{pct}%");
                text.draw_in_rect(
                    canvas,
                    &lbl,
                    br,
                    12.8,
                    FontWeight::SemiBold,
                    if active { Rgba::WHITE } else { pal.ink },
                    Align::Center,
                );
                self.hits.push((
                    br,
                    ToolHit::WinSplitPreset {
                        win_id: wm.win_id,
                        pct,
                    },
                ));
                bx += pill_w + pill_gap;
            }

            // Row 2: `[ 居中 ] [ 关闭 ]` (plus `[ 贴回分栏 ]` when currently floating)
            let row2_y = row1_y + pill_h + row_gap;
            let close_bg = if pal.light {
                Rgba::hex(0xef4444).with_alpha(0.14)
            } else {
                Rgba::hex(0xef4444).with_alpha(0.24)
            };
            let close_rim = Rgba::hex(0xef4444).with_alpha(if pal.light { 0.32 } else { 0.42 });
            let close_fg = if pal.light {
                Rgba::hex(0xdc2626)
            } else {
                Rgba::hex(0xfca5a5)
            };

            if is_floating {
                let w3 = (inner_w - 2.0 * pill_gap) / 3.0;
                let tile_r = RectF::new(mx + pad_x, row2_y, w3, pill_h);
                let center_r = RectF::new(tile_r.x + w3 + pill_gap, row2_y, w3, pill_h);
                let close_r = RectF::new(center_r.x + w3 + pill_gap, row2_y, w3, pill_h);

                for (r, lbl, hit) in [
                    (tile_r, "贴回", ToolHit::WinMoveToTiling(wm.win_id)),
                    (center_r, "居中", ToolHit::WinCenter(wm.win_id)),
                ] {
                    canvas.fill_round_rect(r, 17.0, pill_well);
                    if pill_rim.a > 0 {
                        canvas.stroke_round_rect(r, 17.0, 1.0, pill_rim);
                    }
                    text.draw_in_rect(
                        canvas,
                        lbl,
                        r,
                        12.8,
                        FontWeight::SemiBold,
                        pal.ink,
                        Align::Center,
                    );
                    self.hits.push((r, hit));
                }

                canvas.fill_round_rect(close_r, 17.0, close_bg);
                canvas.stroke_round_rect(close_r, 17.0, 1.0, close_rim);
                text.draw_in_rect(
                    canvas,
                    "关闭",
                    close_r,
                    12.8,
                    FontWeight::SemiBold,
                    close_fg,
                    Align::Center,
                );
                self.hits.push((close_r, ToolHit::WinClose(wm.win_id)));
            } else {
                let w2 = (inner_w - pill_gap) * 0.5;
                let center_r = RectF::new(mx + pad_x, row2_y, w2, pill_h);
                let close_r = RectF::new(center_r.x + w2 + pill_gap, row2_y, w2, pill_h);

                canvas.fill_round_rect(center_r, 17.0, pill_well);
                if pill_rim.a > 0 {
                    canvas.stroke_round_rect(center_r, 17.0, 1.0, pill_rim);
                }
                text.draw_in_rect(
                    canvas,
                    "居中",
                    center_r,
                    12.8,
                    FontWeight::SemiBold,
                    pal.ink,
                    Align::Center,
                );
                self.hits.push((center_r, ToolHit::WinCenter(wm.win_id)));

                canvas.fill_round_rect(close_r, 17.0, close_bg);
                canvas.stroke_round_rect(close_r, 17.0, 1.0, close_rim);
                icons.draw(
                    canvas,
                    "close",
                    RectF::new(
                        close_r.x + close_r.w * 0.5 - 24.0,
                        close_r.y + (pill_h - 14.0) * 0.5,
                        14.0,
                        14.0,
                    ),
                    close_fg,
                    2.1,
                );
                text.draw_in_rect(
                    canvas,
                    "关闭",
                    RectF::new(close_r.x + close_r.w * 0.5 - 6.0, close_r.y, 38.0, pill_h),
                    12.8,
                    FontWeight::SemiBold,
                    close_fg,
                    Align::Left,
                );
                self.hits.push((close_r, ToolHit::WinClose(wm.win_id)));
            }
        }

        // 2. Luminous Monet Liquid Glass Media Controller Card (smoothly scales & fades on open/close)
        let ir = self.island_reveal.pos.clamp(0.0, 1.0);
        if ir > 0.004 {
            let ease = 1.0 - (1.0 - ir).powi(2);
            let alpha = (ir * ir * (3.0 - 2.0 * ir)).clamp(0.0, 1.0);
            let iw = 248.0_f32 + 124.0_f32 * ease; // >= MIN_BLUR_SIDE (40.0) throughout close
            let ih = 52.0_f32 + 24.0_f32 * ease;   // >= MIN_BLUR_SIDE (40.0) throughout close
            let rad = (ih * 0.342).clamp(18.0, 26.0);
            let iy = (BAR_HEIGHT as f32) - 6.0 + 14.0 * ease;
            let card = RectF::new((sw - iw) * 0.5, iy, iw, ih);
            let interactive_island = self.island_open && has_media;
            if interactive_island {
                self.island_rect = card;
            }

            let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
            canvas.draw_glass_shadow(
                card,
                rad,
                18.0 * ease.max(0.45),
                5.0 * ease,
                (if pal.light { 0.18 } else { 0.30 }) * alpha,
            );
            if pal.glass {
                let (glass_tint, glass_rim, sheen) = if pal.light {
                    (
                        Rgba::rgb(244, 247, 255)
                            .lerp(monet.accent, 0.14)
                            .with_alpha(0.56),
                        Rgba::rgba_f(255, 255, 255, 0.82),
                        0.065,
                    )
                } else {
                    (
                        Rgba::rgb(64, 72, 92)
                            .lerp(monet.accent, 0.18)
                            .with_alpha(0.46),
                        Rgba::WHITE.lerp(monet.accent, 0.22).with_alpha(0.38),
                        0.085,
                    )
                };
                canvas.fill_glass_corners_styled(
                    card,
                    [rad; 4],
                    pal,
                    glass_tint,
                    glass_rim,
                    sheen,
                    alpha,
                );
            } else {
                canvas.fill_round_rect(card, rad, pal.card.with_alpha(alpha));
                canvas.stroke_round_rect(card, rad, 1.0, pal.hair.with_alpha(alpha));
            }
            if interactive_island {
                regions.push(RectF::new(0.0, 0.0, sw, sh));
            }

            let content_alpha = (((ir - 0.14) / 0.86).clamp(0.0, 1.0) * alpha).clamp(0.0, 1.0);
            if content_alpha > 0.01 {
                canvas.set_clip_round_rect(Some((card.inset(2.0, 1.0), [rad; 4])));

                let art_sz = 36.0_f32 + 12.0_f32 * ease;
                let art_rad = art_sz * 0.3125;
                let art_pad_x = 10.0 + 4.0 * ease;
                let art_r = RectF::new(card.x + art_pad_x, card.y + (ih - art_sz) * 0.5, art_sz, art_sz);
                canvas.fill_v_gradient(
                    art_r,
                    art_rad,
                    Rgba::hex(0x6366f1).with_alpha(content_alpha),
                    Rgba::hex(0xec4899).with_alpha(content_alpha),
                );
                canvas.fill_radial_glow(
                    art_r,
                    art_rad,
                    art_r.x + art_r.w * 0.85,
                    art_r.y + art_r.h * 0.88,
                    art_r.w * 0.85,
                    Rgba::hex(0xfb923c).with_alpha(0.70 * content_alpha),
                );
                let ic_inset = art_sz * 0.28;
                icons.draw(
                    canvas,
                    "music",
                    art_r.inset(ic_inset, ic_inset),
                    Rgba::WHITE.with_alpha(0.95 * content_alpha),
                    1.95,
                );

                let is_playing = if has_media {
                    sys.media_playing
                } else {
                    self.cached_media_playing
                };
                let m_title = if !sys.media_title.is_empty() {
                    sys.media_title.as_str()
                } else if !self.cached_media_title.is_empty() {
                    self.cached_media_title.as_str()
                } else {
                    "正在播放"
                };
                let m_sub = if !sys.media_artist.is_empty() {
                    sys.media_artist.as_str()
                } else if !self.cached_media_artist.is_empty() {
                    self.cached_media_artist.as_str()
                } else if is_playing {
                    "正在播放"
                } else {
                    "已暂停"
                };

                let bsz_main = 30.0_f32 + 8.0_f32 * ease;
                let bsz_sub = 26.0_f32 + 8.0_f32 * ease;
                let btn_gap = 4.0 + 1.0 * ease;
                let btns_total_w = bsz_sub * 2.0 + bsz_main + btn_gap * 2.0;
                let btns_right_pad = 10.0 + 4.0 * ease;
                let btns_x0 = card.x + card.w - btns_right_pad - btns_total_w;

                let text_x = art_r.x + art_r.w + 10.0 + 2.0 * ease;
                let text_w = (btns_x0 - 8.0 - text_x).max(0.0);
                if text_w > 24.0 {
                    let cy_mid = card.y + ih * 0.5;
                    text.draw_ellipsized(
                        canvas,
                        m_title,
                        RectF::new(text_x, cy_mid - 20.0, text_w, 21.0),
                        14.0,
                        FontWeight::SemiBold,
                        pal.ink.with_alpha(content_alpha),
                        Align::Left,
                    );
                    text.draw_ellipsized(
                        canvas,
                        m_sub,
                        RectF::new(text_x, cy_mid + 2.0, text_w, 18.0),
                        12.2,
                        FontWeight::Normal,
                        pal.ink2.with_alpha(content_alpha),
                        Align::Left,
                    );
                }

                let pill_well = if !pal.glass {
                    pal.chip
                } else if pal.light {
                    Rgba::rgba_f(255, 255, 255, 0.48)
                } else {
                    Rgba::rgba_f(18, 24, 38, 0.34)
                }
                .with_alpha(content_alpha);
                let pill_rim = if !pal.glass {
                    Rgba::TRANSPARENT
                } else if pal.light {
                    Rgba::rgba_f(255, 255, 255, 0.64)
                } else {
                    Rgba::rgba_f(255, 255, 255, 0.18)
                }
                .with_alpha(content_alpha);

                let mut bx = btns_x0;
                for (ic, hit, is_main) in [
                    ("skip_prev", ToolHit::IslandPrev, false),
                    (
                        if is_playing { "pause" } else { "play" },
                        ToolHit::IslandPlayPause,
                        true,
                    ),
                    ("skip_next", ToolHit::IslandNext, false),
                ] {
                    let bsz = if is_main { bsz_main } else { bsz_sub };
                    let br = RectF::new(bx, card.y + (ih - bsz) * 0.5, bsz, bsz);
                    if is_main {
                        canvas.fill_round_rect(
                            br,
                            bsz * 0.5,
                            pal.acc.with_alpha(0.92 * content_alpha),
                        );
                        canvas.stroke_round_rect(
                            br,
                            bsz * 0.5,
                            1.0,
                            Rgba::rgba_f(255, 255, 255, 0.32 * content_alpha),
                        );
                    } else {
                        canvas.fill_round_rect(br, bsz * 0.5, pill_well);
                        if pill_rim.a > 0 {
                            canvas.stroke_round_rect(br, bsz * 0.5, 1.0, pill_rim);
                        }
                    }
                    let btn_inset = bsz * 0.258;
                    icons.draw(
                        canvas,
                        ic,
                        br.inset(btn_inset, btn_inset),
                        (if is_main { Rgba::WHITE } else { pal.ink }).with_alpha(content_alpha),
                        1.95,
                    );
                    if interactive_island {
                        self.hits.push((br, hit));
                    }
                    bx += bsz + btn_gap;
                }

                canvas.set_clip_round_rect(None);
            }
        }

        // 3. Quick Note Floating Liquid Glass Pad
        if self.note_open {
            let nw = 368.0_f32;
            let nh = 264.0_f32;
            let nx = self.note_pos.0.clamp(16.0, (sw - nw - 16.0).max(16.0));
            let ny = self.note_pos.1.clamp((BAR_HEIGHT as f32) + 12.0, (sh - nh - 16.0).max(60.0));
            let card = RectF::new(nx, ny, nw, nh);
            self.note_header_rect = RectF::new(nx, ny, nw - 84.0, 44.0);

            let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
            canvas.draw_glass_shadow(card, 24.0, 18.0, 6.0, if pal.light { 0.18 } else { 0.32 });
            if pal.glass {
                let (glass_tint, glass_rim, sheen) = if pal.light {
                    (
                        Rgba::rgb(244, 247, 255)
                            .lerp(monet.accent, 0.14)
                            .with_alpha(0.58),
                        Rgba::rgba_f(255, 255, 255, 0.82),
                        0.065,
                    )
                } else {
                    (
                        Rgba::rgb(64, 72, 92)
                            .lerp(monet.accent, 0.18)
                            .with_alpha(0.48),
                        Rgba::WHITE.lerp(monet.accent, 0.22).with_alpha(0.38),
                        0.085,
                    )
                };
                canvas.fill_glass_corners_styled(
                    card,
                    [24.0; 4],
                    pal,
                    glass_tint,
                    glass_rim,
                    sheen,
                    1.0,
                );
            } else {
                canvas.fill_round_rect(card, 24.0, pal.card);
                canvas.stroke_round_rect(card, 24.0, 1.0, pal.hair);
            }
            regions.push(card);

            icons.draw(
                canvas,
                "note",
                RectF::new(nx + 16.0, ny + 13.0, 18.0, 18.0),
                pal.active_drawer_ink,
                2.0,
            );
            text.draw_in_rect(
                canvas,
                "便签",
                RectF::new(nx + 40.0, ny + 10.0, 120.0, 24.0),
                14.5,
                FontWeight::SemiBold,
                pal.ink,
                Align::Left,
            );

            let clr_r = RectF::new(nx + nw - 74.0, ny + 9.0, 28.0, 28.0);
            icons.draw(canvas, "trash", clr_r.inset(6.0, 6.0), pal.ink3, 1.9);
            self.hits.push((clr_r, ToolHit::NoteClear));

            let cls_r = RectF::new(nx + nw - 38.0, ny + 9.0, 28.0, 28.0);
            icons.draw(canvas, "close", cls_r.inset(6.0, 6.0), pal.ink3, 1.9);
            self.hits.push((cls_r, ToolHit::NoteClose));

            let body_r = RectF::new(nx + 14.0, ny + 46.0, nw - 28.0, nh - 60.0);
            canvas.fill_round_rect(body_r, 14.0, pal.card);
            canvas.stroke_round_rect(
                body_r,
                14.0,
                if self.note_focused { 1.4 } else { 1.0 },
                if self.note_focused { pal.acc } else { pal.hair },
            );
            let combined = if self.note_ime_preedit.is_empty() {
                self.note_text.clone()
            } else {
                format!("{}{}", self.note_text, self.note_ime_preedit)
            };
            let disp = if combined.is_empty() && !self.note_focused {
                "轻触记录便签…".to_string()
            } else if self.note_focused {
                format!("{combined}|")
            } else {
                combined.clone()
            };
            let note_ink = if combined.is_empty() && !self.note_focused {
                pal.ink2
            } else {
                pal.ink
            };
            let inner_note = body_r.inset(12.0, 10.0);
            let mut last_line_y = inner_note.y;
            let mut last_line_str = "";
            for (li, line) in disp.split('\n').take(7).enumerate() {
                let ly = inner_note.y + (li as f32) * 21.0;
                if ly + 18.0 > inner_note.y + inner_note.h + 4.0 {
                    break;
                }
                last_line_y = ly;
                last_line_str = line;
                text.draw_in_rect(
                    canvas,
                    line,
                    RectF::new(inner_note.x, ly, inner_note.w, 20.0),
                    13.8,
                    FontWeight::Normal,
                    note_ink,
                    Align::Left,
                );
            }
            if self.note_focused {
                let line_no_bar = last_line_str.strip_suffix('|').unwrap_or(last_line_str);
                let (lw, _) =
                    text.measure(line_no_bar, 13.8, FontWeight::Normal, canvas.scale);
                let cx = (inner_note.x + lw).min(inner_note.x + inner_note.w - 4.0).round() as i32;
                self.note_caret_rect = Some((cx, last_line_y.round() as i32, 2, 20));
            } else {
                self.note_caret_rect = None;
            }
            self.hits.push((body_r, ToolHit::NoteFocusInput));
        }

        // 4. Live Captions Bar (bottom centered Liquid Glass capsule, 2-line history + active partial)
        if prefs.live_captions {
            let cw = 680.0_f32.min(sw - 64.0);
            let mut lines: Vec<(&str, bool)> = self
                .caption_history
                .iter()
                .map(|s| (s.as_str(), false))
                .collect();
            if !self.caption_partial.is_empty() {
                lines.push((self.caption_partial.as_str(), true));
            }
            let ch = match lines.len() {
                0 | 1 => 50.0_f32,
                2 => 68.0_f32,
                _ => 86.0_f32,
            };
            let cr = RectF::new((sw - cw) * 0.5, sh - ch - 18.0, cw, ch);
            let rad = (ch * 0.5).min(24.0);
            canvas.draw_glass_shadow(cr, rad, 12.0, 4.0, 0.30);
            canvas.fill_glass_panel(cr, rad, pal, 0.96);
            icons.draw(
                canvas,
                "captions",
                RectF::new(cr.x + 16.0, cr.y + (ch - 20.0) * 0.5, 20.0, 20.0),
                if self.captions_paused { pal.ink3 } else { pal.active_drawer_ink },
                2.0,
            );

            let pause_r = RectF::new(cr.x + cw - 74.0, cr.y + (ch - 30.0) * 0.5, 30.0, 30.0);
            canvas.fill_round_rect(pause_r, 15.0, pal.chip);
            icons.draw(
                canvas,
                if self.captions_paused { "play" } else { "pause" },
                pause_r.inset(7.0, 7.0),
                pal.icon2,
                1.9,
            );
            self.hits.push((pause_r, ToolHit::CaptionsTogglePause));

            let close_r = RectF::new(cr.x + cw - 38.0, cr.y + (ch - 30.0) * 0.5, 30.0, 30.0);
            canvas.fill_round_rect(close_r, 15.0, pal.chip);
            icons.draw(canvas, "close", close_r.inset(7.0, 7.0), pal.icon2, 1.9);
            self.hits.push((close_r, ToolHit::CaptionsClose));
            regions.push(RectF::new(pause_r.x - 4.0, cr.y, cw - (pause_r.x - cr.x) + 4.0, ch));

            let txt_w = (cw - 128.0).max(80.0);
            if lines.is_empty() {
                let placeholder = if self.captions_paused {
                    "实时字幕已暂停"
                } else if let Some(ref st_msg) = self.caption_status {
                    st_msg.as_str()
                } else {
                    "实时字幕已开启，正在聆听系统音频…"
                };
                text.draw_in_rect(
                    canvas,
                    placeholder,
                    RectF::new(cr.x + 44.0, cr.y, txt_w, ch),
                    14.2,
                    FontWeight::Medium,
                    pal.ink2,
                    Align::Left,
                );
            } else {
                let line_h = 22.0_f32;
                let total_h = (lines.len() as f32) * line_h;
                let start_y = cr.y + (ch - total_h) * 0.5;
                for (i, (ln, is_partial)) in lines.iter().enumerate() {
                    let is_latest = i + 1 == lines.len();
                    text.draw_in_rect(
                        canvas,
                        ln,
                        RectF::new(cr.x + 44.0, start_y + (i as f32) * line_h, txt_w, line_h),
                        14.2,
                        if is_latest { FontWeight::Medium } else { FontWeight::Normal },
                        if *is_partial {
                            pal.acc_ink
                        } else if is_latest {
                            pal.ink
                        } else {
                            pal.ink2
                        },
                        Align::Left,
                    );
                }
            }
        }

        // 5. Optional Stylus Floating Orb (`prefs.pen_orb` — OFF by default)
        if prefs.pen_orb {
            let ox = self.orb_pos.0.clamp(14.0, sw - 58.0);
            let oy = self.orb_pos.1.clamp(72.0, sh - 80.0);
            let orb = RectF::new(ox, oy, 44.0, 44.0);
            canvas.draw_glass_shadow(orb, 22.0, 12.0, 4.0, 0.34);
            canvas.fill_glass_panel(orb, 22.0, pal, 1.0);
            icons.draw(
                canvas,
                "stylus",
                orb.inset(11.0, 11.0),
                pal.active_drawer_ink,
                2.0,
            );
            self.hits.push((orb, ToolHit::OrbToggleMenu));
            regions.push(orb);

            if self.orb_expanded {
                let menu = RectF::new((ox - 162.0).max(16.0), oy - 4.0, 154.0, 52.0);
                canvas.fill_glass_panel(menu, 26.0, pal, 1.0);
                regions.push(menu);
                for (bi, (ic, hit)) in [
                    ("screenshot", ToolHit::OrbAnnot),
                    ("note", ToolHit::OrbNote),
                    ("plus_ws", ToolHit::OrbNewWs),
                ]
                .into_iter()
                .enumerate()
                {
                    let br = RectF::new(menu.x + 9.0 + (bi as f32) * 47.0, menu.y + 6.0, 40.0, 40.0);
                    canvas.fill_round_rect(br, 20.0, pal.chip);
                    icons.draw(canvas, ic, br.inset(10.0, 10.0), pal.icon2, 2.0);
                    self.hits.push((br, hit));
                }
            }
        }

        // 6. Optional Bottom Corner Gestures (`prefs.pen_corners` — OFF by default)
        if prefs.pen_corners {
            let l_zone = RectF::new(0.0, sh - 34.0, 56.0, 34.0);
            let r_zone = RectF::new(sw - 56.0, sh - 34.0, 56.0, 34.0);
            regions.push(l_zone);
            regions.push(r_zone);
        }

        // 7. SNI tray DBusMenu popup: full-screen input capture like win_menu so
        //    an outside tap dismisses it; auto-close when Overview opens.
        if let Some(tm) = &mut self.tray_menu {
            if niri.overview {
                let id = tm.item_id.clone();
                self.tray_menu = None;
                if let Some(tx) = &self.tray_tx {
                    let _ = tx.send(crate::tray::TrayCmd::CloseMenu { item_id: id });
                }
            } else {
                tm.render(canvas, icons, text, pal, sw, sh);
                return vec![RectF::new(0.0, 0.0, sw, sh)];
            }
        }

        // 7b. Clipboard History floating overlay (text + image history, modal dismiss on outside tap)
        if self.clip_popup.open {
            if niri.overview {
                self.clip_popup.close();
            } else {
                self.clip_popup.render(canvas, icons, text, pal, sw, sh);
                return vec![RectF::new(0.0, 0.0, sw, sh)];
            }
        }

        // 8. Polkit modal password dialog: topmost, swallows all input.
        if let Some(pd) = &mut self.polkit {
            pd.render(canvas, icons, text, pal, sw, sh);
            return vec![RectF::new(0.0, 0.0, sw, sh)];
        }

        if self.win_menu.is_some() {
            return vec![RectF::new(0.0, 0.0, sw, sh)];
        }

        regions
    }

    fn render_annotation_mode(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sw: f32,
        sh: f32,
    ) {
        let full = RectF::new(0.0, 0.0, sw, sh);
        if let Some(bg) = &self.annot_bg {
            canvas.clear(Rgba::BLACK);
            bg.draw_cover(canvas, full, 1.0);
        } else {
            canvas.clear(Rgba::hex(0x0f1626));
            canvas.draw_wallpaper_background(full, 1.0);
        }

        // Render all committed + active annotations (Mosaic -> Highlighter -> Pen -> Shapes)
        for item in &self.annot_items {
            match item {
                AnnotItem::Pen(stroke) => {
                    draw_ink_polyline(canvas, &stroke.pts, stroke.color, stroke.base_width);
                }
                AnnotItem::Highlighter(stroke) => {
                    draw_highlighter_polyline(
                        canvas,
                        &stroke.pts,
                        stroke.color.with_alpha(0.36),
                        stroke.base_width * 2.8,
                    );
                }
                AnnotItem::Arrow {
                    color,
                    width,
                    x0,
                    y0,
                    x1,
                    y1,
                } => {
                    draw_arrow(canvas, *x0, *y0, *x1, *y1, *width, *color);
                }
                AnnotItem::Rect { color, width, rect } => {
                    if rect.w >= 2.0 && rect.h >= 2.0 {
                        canvas.stroke_round_rect(*rect, 8.0, *width, *color);
                    }
                }
                AnnotItem::Mosaic { cells, .. } => {
                    for &(cell_r, col) in cells {
                        canvas.fill_rect(cell_r, col);
                    }
                }
            }
        }
        if let Some(AnnotItem::Pen(cur)) = self.annot_items.last() {
            if !self.annot_predicted.is_empty() {
                if let Some(&last_pt) = cur.pts.last() {
                    let mut chain = Vec::with_capacity(self.annot_predicted.len() + 1);
                    chain.push(last_pt);
                    chain.extend_from_slice(&self.annot_predicted);
                    draw_ink_polyline(canvas, &chain, cur.color, cur.base_width);
                }
            }
        }

        // Floating Liquid Glass Annotation Toolbar (skipped on the single export frame!)
        if self.pending_annot_export != PendingAnnotExport::None {
            return;
        }
        let bw = 824.0_f32.min(sw - 24.0);
        let bh = 54.0_f32;
        let bar = RectF::new((sw - bw) * 0.5, sh - bh - 22.0, bw, bh);
        self.annot_bar_rect = bar;

        canvas.draw_glass_shadow(bar, 27.0, 18.0, 6.0, 0.42);
        canvas.fill_glass_panel(bar, 27.0, pal, 1.0);

        let mut x = bar.x + 14.0;
        let cy = bar.y + bh * 0.5;

        // 1. Five annotation tools: Pen / Highlighter / Arrow / Rect / Mosaic
        for (tool, ic_name) in [
            (AnnotTool::Pen, "stylus"),
            (AnnotTool::Highlighter, "highlighter"),
            (AnnotTool::Arrow, "arrow_diag"),
            (AnnotTool::Rect, "rect_box"),
            (AnnotTool::Mosaic, "mosaic"),
        ] {
            let tr = RectF::new(x, cy - 17.0, 34.0, 34.0);
            let active = self.annot_tool == tool;
            canvas.fill_round_rect(tr, 17.0, if active { pal.acc } else { pal.chip });
            icons.draw(
                canvas,
                ic_name,
                tr.inset(8.0, 8.0),
                if active { Rgba::WHITE } else { pal.icon2 },
                2.0,
            );
            self.hits.push((tr, ToolHit::AnnotToolSelect(tool)));
            x += 38.0;
        }

        // Hairline separator
        x += 4.0;
        canvas.fill_rect(RectF::new(x, cy - 13.0, 1.0, 26.0), pal.sep);
        x += 10.0;

        // 2. Five ink colors
        for (ci, &col) in INK_COLORS.iter().enumerate() {
            let cr = RectF::new(x, cy - 12.0, 24.0, 24.0);
            canvas.fill_round_rect(cr, 12.0, col);
            if self.annot_color_idx == ci {
                canvas.stroke_round_rect(cr.inset(-3.0, -3.0), 15.0, 2.0, Rgba::WHITE);
            }
            self.hits.push((cr.inset(-4.0, -4.0), ToolHit::AnnotColor(ci)));
            x += 31.0;
        }

        x += 6.0;
        // 3. Three stroke widths
        for (wi, &w_px) in INK_WIDTHS.iter().enumerate() {
            let wr = RectF::new(x, cy - 15.0, 28.0, 30.0);
            if self.annot_width_idx == wi {
                canvas.fill_round_rect(wr, 14.0, pal.acc_soft);
            }
            let dot = (w_px * 1.5).clamp(5.0, 14.0);
            canvas.fill_round_rect(
                RectF::new(wr.x + (28.0 - dot) * 0.5, wr.y + (30.0 - dot) * 0.5, dot, dot),
                dot * 0.5,
                pal.ink,
            );
            self.hits.push((wr, ToolHit::AnnotWidth(wi)));
            x += 31.0;
        }

        x += 6.0;
        canvas.fill_rect(RectF::new(x, cy - 13.0, 1.0, 26.0), pal.sep);
        x += 10.0;

        // 4. Undo / Clear / Copy to Clipboard / Save PNG / Close
        for (ic, lbl, hit, accent) in [
            (Some("undo"), "", ToolHit::AnnotUndo, false),
            (Some("trash"), "", ToolHit::AnnotClear, false),
            (Some("copy"), "复制", ToolHit::AnnotCopy, false),
            (None, "保存", ToolHit::AnnotSave, true),
            (Some("close"), "", ToolHit::AnnotClose, false),
        ] {
            let kw = if !lbl.is_empty() && ic.is_some() {
                68.0
            } else if !lbl.is_empty() {
                58.0
            } else {
                34.0
            };
            let kr = RectF::new(x, cy - 18.0, kw, 36.0);
            canvas.fill_round_rect(kr, 18.0, if accent { pal.acc } else { pal.chip });
            if let Some(icon_name) = ic {
                if lbl.is_empty() {
                    icons.draw(canvas, icon_name, kr.inset(8.5, 8.5), pal.icon2, 2.0);
                } else {
                    icons.draw(
                        canvas,
                        icon_name,
                        RectF::new(kr.x + 9.0, kr.y + 10.0, 16.0, 16.0),
                        pal.icon2,
                        1.9,
                    );
                    text.draw_in_rect(
                        canvas,
                        lbl,
                        RectF::new(kr.x + 26.0, kr.y, kw - 32.0, kr.h),
                        12.8,
                        FontWeight::SemiBold,
                        pal.ink,
                        Align::Center,
                    );
                }
            } else {
                text.draw_in_rect(
                    canvas,
                    lbl,
                    kr,
                    13.0,
                    FontWeight::SemiBold,
                    Rgba::WHITE,
                    Align::Center,
                );
            }
            self.hits.push((kr, hit));
            x += kw + 7.0;
        }
    }

    pub fn on_scroll(&mut self, dy: f32) -> bool {
        if self.clip_popup.open {
            return self.clip_popup.scroll_by(dy);
        }
        false
    }

    pub fn on_touch_down(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        sw: f32,
        sh: f32,
        prefs: &ShellPrefs,
    ) -> bool {
        if let Some(pd) = &mut self.polkit {
            return pd.on_touch_down(slot, x, y);
        }
        if self.clip_popup.open {
            return self.clip_popup.on_touch_down(slot, x, y);
        }
        if let Some(tm) = &mut self.tray_menu {
            if tm.contains(x, y) {
                return tm.on_touch_down(slot, x, y);
            }
            let id = tm.item_id.clone();
            self.tray_menu = None;
            if let Some(tx) = &self.tray_tx {
                let _ = tx.send(crate::tray::TrayCmd::CloseMenu { item_id: id });
            }
            return false;
        }
        if self.annot_open {
            if self.annot_bar_rect.contains(x, y) {
                return true;
            }
            let col = INK_COLORS.get(self.annot_color_idx).copied().unwrap_or(INK_COLORS[0]);
            let bw = INK_WIDTHS.get(self.annot_width_idx).copied().unwrap_or(INK_WIDTHS[1]);
            match self.annot_tool {
                AnnotTool::Pen | AnnotTool::Highlighter => {
                    let stroke = InkStroke {
                        color: col,
                        base_width: bw,
                        pts: vec![StrokePt {
                            x,
                            y,
                            pressure: 0.75,
                        }],
                    };
                    if self.annot_tool == AnnotTool::Highlighter {
                        self.annot_items.push(AnnotItem::Highlighter(stroke));
                    } else {
                        self.annot_items.push(AnnotItem::Pen(stroke));
                    }
                    self.annot_predicted.clear();
                    self.drag = GutterDrag::AnnotDraw {
                        slot,
                        last_t: Instant::now(),
                        vx: 0.0,
                        vy: 0.0,
                        max_press: 0.75,
                    };
                }
                AnnotTool::Arrow => {
                    self.annot_items.push(AnnotItem::Arrow {
                        color: col,
                        width: bw.max(3.2),
                        x0: x,
                        y0: y,
                        x1: x,
                        y1: y,
                    });
                    self.drag = GutterDrag::AnnotShape {
                        slot,
                        tool: AnnotTool::Arrow,
                        x0: x,
                        y0: y,
                    };
                }
                AnnotTool::Rect => {
                    self.annot_items.push(AnnotItem::Rect {
                        color: col,
                        width: bw.max(2.6),
                        rect: RectF::new(x, y, 0.0, 0.0),
                    });
                    self.drag = GutterDrag::AnnotShape {
                        slot,
                        tool: AnnotTool::Rect,
                        x0: x,
                        y0: y,
                    };
                }
                AnnotTool::Mosaic => {
                    self.annot_items.push(AnnotItem::Mosaic {
                        rect: RectF::new(x, y, 0.0, 0.0),
                        cells: Vec::new(),
                    });
                    self.drag = GutterDrag::AnnotShape {
                        slot,
                        tool: AnnotTool::Mosaic,
                        x0: x,
                        y0: y,
                    };
                }
            }
            return true;
        }

        // Dismiss Media IslandPop on outside tap, or capture inside tap for button release
        if self.island_open {
            if self.island_rect.contains(x, y) {
                return true;
            }
            self.island_open = false;
            if !(self.win_menu.is_some() && self.win_menu_rect.contains(x, y))
                && !(self.note_open && self.note_header_rect.contains(x, y))
                && !self.hits.iter().any(|(r, _)| r.contains(x, y))
            {
                return true;
            }
        }

        // Dismiss Window Pill Menu on outside tap, or capture inside tap for button release
        if self.win_menu.is_some() {
            if self.win_menu_rect.contains(x, y) {
                return true;
            }
            self.win_menu = None;
            if !(self.note_open && self.note_header_rect.contains(x, y))
                && !self.hits.iter().any(|(r, _)| r.contains(x, y))
            {
                return true;
            }
        }

        // Check Quick Note drag header
        if self.note_open && self.note_header_rect.contains(x, y) {
            self.drag = GutterDrag::NoteMove {
                slot,
                dx: x - self.note_pos.0,
                dy: y - self.note_pos.1,
            };
            return true;
        }

        // Check Optional Bottom Corner Gestures
        if prefs.pen_corners && y >= sh - 40.0 && (x <= 60.0 || x >= sw - 60.0) {
            self.drag = GutterDrag::CornerSwipe {
                slot,
                left_corner: x <= 60.0,
                x0: x,
                y0: y,
                fired: false,
            };
            return true;
        }

        self.hits.iter().any(|(r, _)| r.contains(x, y))
    }

    pub fn on_touch_motion(&mut self, slot: i32, x: f32, y: f32) -> bool {
        if self.polkit.is_some() {
            return true;
        }
        if self.clip_popup.open {
            return self.clip_popup.on_touch_motion(slot, x, y);
        }
        if let Some(tm) = &mut self.tray_menu {
            if tm.on_touch_motion(slot, x, y) {
                return true;
            }
        }
        match &mut self.drag {
            GutterDrag::AnnotDraw {
                slot: s,
                last_t,
                vx,
                vy,
                max_press,
            } if *s == slot => {
                let now = Instant::now();
                let dt = now.duration_since(*last_t).as_secs_f32().clamp(0.001, 0.05);
                *last_t = now;
                let (is_pen, stroke_opt) = match self.annot_items.last_mut() {
                    Some(AnnotItem::Pen(st)) => (true, Some(st)),
                    Some(AnnotItem::Highlighter(st)) => (false, Some(st)),
                    _ => (false, None),
                };
                if let Some(stroke) = stroke_opt {
                    let Some(&prev) = stroke.pts.last() else {
                        return false;
                    };
                    let dx = x - prev.x;
                    let dy = y - prev.y;
                    if dx.hypot(dy) < 0.8 {
                        return false;
                    }
                    *vx = *vx * 0.45 + (dx / dt) * 0.55;
                    *vy = *vy * 0.45 + (dy / dt) * 0.55;
                    let speed = vx.hypot(*vy);
                    let press = if is_pen {
                        (0.92 - (speed / 3600.0) * 0.35).clamp(0.35, 1.0)
                    } else {
                        1.0
                    };
                    *max_press = max_press.max(press);
                    if stroke.pts.len() >= 16_384 {
                        return false;
                    }
                    stroke.pts.push(StrokePt {
                        x,
                        y,
                        pressure: press,
                    });

                    // 2-step velocity motion prediction (`8.3ms` lookahead @ 120Hz), guarded against lift-tail hooks!
                    self.annot_predicted.clear();
                    if is_pen && press * 3.0 >= *max_press * 2.0 && speed > 45.0 {
                        for step in 1..=2 {
                            let look_t = (step as f32) * 0.0042;
                            self.annot_predicted.push(StrokePt {
                                x: x + *vx * look_t,
                                y: y + *vy * look_t,
                                pressure: press * 0.9,
                            });
                        }
                    }
                }
                return true;
            }
            GutterDrag::AnnotShape {
                slot: s,
                tool,
                x0,
                y0,
            } if *s == slot => {
                let (sx0, sy0, t) = (*x0, *y0, *tool);
                let sw = self.last_screen_w;
                let sh = self.last_screen_h;
                match (t, self.annot_items.last_mut()) {
                    (AnnotTool::Arrow, Some(AnnotItem::Arrow { x1, y1, .. })) => {
                        *x1 = x;
                        *y1 = y;
                    }
                    (AnnotTool::Rect, Some(AnnotItem::Rect { rect, .. })) => {
                        *rect = RectF::new(sx0.min(x), sy0.min(y), (x - sx0).abs(), (y - sy0).abs());
                    }
                    (AnnotTool::Mosaic, Some(AnnotItem::Mosaic { rect, cells })) => {
                        let r = RectF::new(sx0.min(x), sy0.min(y), (x - sx0).abs(), (y - sy0).abs());
                        *rect = r;
                        *cells = build_mosaic_cells(r, self.annot_bg.as_ref(), sw, sh);
                    }
                    _ => {}
                }
                return true;
            }
            GutterDrag::NoteMove { slot: s, dx, dy } if *s == slot => {
                self.note_pos = (x - *dx, y - *dy);
                return true;
            }
            GutterDrag::CornerSwipe {
                slot: s,
                left_corner,
                x0,
                y0,
                fired,
            } if *s == slot && !*fired => {
                let dy = *y0 - y;
                let dx = if *left_corner { x - *x0 } else { *x0 - x };
                if dy > 36.0 && dx > 24.0 {
                    *fired = true;
                    HapticEngine::global().pulse_norm(HapticKind::Medium, if *left_corner { 0.1 } else { 0.9 });
                    let action = if *left_corner { self.corner_left } else { self.corner_right };
                    match action {
                        CornerAction::QuickNote => {
                            self.note_open = true;
                            self.note_focused = true;
                        }
                        CornerAction::ScreenshotAnnot => self.start_screenshot_annotation(),
                        CornerAction::Console | CornerAction::ControlCenter => {
                            self.corner_pending = Some(action);
                        }
                        CornerAction::None => {}
                    }
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    pub fn on_touch_up(
        &mut self,
        slot: i32,
        x: f32,
        y: f32,
        sys: &mut SysSnapshot,
        niri: &NiriSnapshot,
    ) -> ToolEffect {
        if let Some(pd) = &mut self.polkit {
            return match pd.on_touch_up(slot, x, y) {
                crate::polkit_agent::PolkitTouch::FocusField => ToolEffect::PolkitFocusOsk,
                crate::polkit_agent::PolkitTouch::Cancel => ToolEffect::PolkitCancel,
                crate::polkit_agent::PolkitTouch::Submit => ToolEffect::PolkitSubmit,
                crate::polkit_agent::PolkitTouch::None => ToolEffect::None,
            };
        }
        if self.clip_popup.open {
            return match self.clip_popup.on_touch_up(slot, x, y) {
                crate::clip_popup::ClipPopupAction::SelectText(t) => ToolEffect::CopyText(t),
                crate::clip_popup::ClipPopupAction::SelectPng(p) => ToolEffect::CopyPng(p),
                _ => ToolEffect::None,
            };
        }
        if let Some(tm) = &mut self.tray_menu {
            let act = tm.on_touch_up(slot, x, y);
            let id = tm.item_id.clone();
            match act {
                crate::tray::TrayMenuAction::LeafClick(menu_id) => {
                    return ToolEffect::TrayMenuLeaf { item_id: id, menu_id };
                }
                crate::tray::TrayMenuAction::Dismiss => {
                    self.tray_menu = None;
                    if let Some(tx) = &self.tray_tx {
                        let _ = tx.send(crate::tray::TrayCmd::CloseMenu { item_id: id });
                    }
                    return ToolEffect::None;
                }
                crate::tray::TrayMenuAction::None => return ToolEffect::None,
            }
        }
        let g = std::mem::replace(&mut self.drag, GutterDrag::None);
        match g {
            GutterDrag::AnnotDraw { slot: s, .. } if s == slot => {
                self.annot_predicted.clear();
                return ToolEffect::None;
            }
            GutterDrag::AnnotShape { slot: s, .. } if s == slot => {
                // Drop degenerate zero-size shape clicks
                let is_tiny = match self.annot_items.last() {
                    Some(AnnotItem::Arrow { x0, y0, x1, y1, .. }) => (x1 - x0).hypot(y1 - y0) < 6.0,
                    Some(AnnotItem::Rect { rect, .. }) | Some(AnnotItem::Mosaic { rect, .. }) => {
                        rect.w < 6.0 && rect.h < 6.0
                    }
                    _ => false,
                };
                if is_tiny {
                    self.annot_items.pop();
                }
                return ToolEffect::None;
            }
            GutterDrag::NoteMove { slot: s, .. } if s == slot => {
                return ToolEffect::None;
            }
            GutterDrag::CornerSwipe { slot: s, fired, left_corner, .. } if s == slot => {
                if let Some(a) = self.corner_pending.take() {
                    return match a {
                        CornerAction::Console => ToolEffect::OpenConsole,
                        CornerAction::ControlCenter => ToolEffect::OpenControlCenter,
                        _ => ToolEffect::None,
                    };
                }
                let action = if left_corner { self.corner_left } else { self.corner_right };
                if fired && action == CornerAction::QuickNote {
                    return ToolEffect::FocusQuickNoteOsk;
                }
                return ToolEffect::None;
            }
            _ => {}
        }

        let mut matched: Option<ToolHit> = None;
        for &(r, hit) in self.hits.iter().rev() {
            if r.contains(x, y) {
                matched = Some(hit);
                break;
            }
        }
        let Some(hit) = matched else {
            return ToolEffect::None;
        };
        HapticEngine::global().pulse_norm(HapticKind::Tick, x / self.last_screen_w);

        match hit {
            ToolHit::IslandPrev => media_cmd("previous"),
            ToolHit::IslandPlayPause => {
                sys.media_playing = !sys.media_playing;
                media_cmd("play-pause");
            }
            ToolHit::IslandNext => media_cmd("next"),
            ToolHit::NoteFocusInput => {
                self.note_focused = true;
                return ToolEffect::FocusQuickNoteOsk;
            }
            ToolHit::NoteClear => {
                self.note_text.clear();
                self.save_note();
            }
            ToolHit::NoteClose => {
                self.note_open = false;
                self.note_focused = false;
                self.save_note();
            }
            ToolHit::OrbToggleMenu => {
                self.orb_expanded = !self.orb_expanded;
            }
            ToolHit::OrbAnnot => {
                self.orb_expanded = false;
                self.start_screenshot_annotation();
            }
            ToolHit::OrbNote => {
                self.orb_expanded = false;
                self.note_open = true;
                self.note_focused = true;
                return ToolEffect::FocusQuickNoteOsk;
            }
            ToolHit::OrbNewWs => {
                self.orb_expanded = false;
                focus_trailing_empty_workspace(niri);
            }
            ToolHit::WinSplitPreset { win_id, pct } => {
                self.win_menu = None;
                let prop = tb520fu_sys::config::effective_preset_pct(
                    pct,
                    self.last_aspect_locked,
                    self.last_screen_w as f64,
                    self.last_screen_h as f64,
                );
                apply_split_preset_for_window(niri, win_id, prop);
            }
            ToolHit::WinMoveToTiling(win_id) => {
                self.win_menu = None;
                move_window_to_tiling_id(win_id);
            }
            ToolHit::WinCenter(win_id) => {
                self.win_menu = None;
                center_window_id(win_id);
            }
            ToolHit::WinClose(win_id) => {
                self.win_menu = None;
                close_window(win_id);
            }
            ToolHit::AnnotToolSelect(tool) => {
                self.annot_tool = tool;
            }
            ToolHit::AnnotColor(ci) => {
                self.annot_color_idx = ci;
            }
            ToolHit::AnnotWidth(wi) => {
                self.annot_width_idx = wi;
            }
            ToolHit::AnnotUndo => {
                self.annot_items.pop();
            }
            ToolHit::AnnotClear => {
                self.annot_items.clear();
            }
            ToolHit::AnnotCopy => {
                self.pending_annot_export = PendingAnnotExport::CopyClipboard;
                return ToolEffect::SavedToast("批注已复制到剪贴板");
            }
            ToolHit::AnnotSave => {
                self.pending_annot_export = PendingAnnotExport::SaveFile;
                return ToolEffect::SavedToast("批注已保存至 ~/Pictures");
            }
            ToolHit::CaptionsTogglePause => {
                self.captions_paused = !self.captions_paused;
                if self.captions_paused {
                    self.asr.stop();
                } else if self.captions_enabled_prev {
                    self.caption_status = None;
                    self.asr.start("system");
                }
            }
            ToolHit::CaptionsClose => {
                let off_prefs = ShellPrefs {
                    live_captions: false,
                    ..Default::default()
                };
                let _ = self.poll_asr(&off_prefs);
                return ToolEffect::CloseLiveCaptions;
            }
            ToolHit::AnnotClose => {
                self.annot_open = false;
                self.annot_items.clear();
                self.annot_predicted.clear();
                self.annot_bg = None;
            }
        }
        ToolEffect::None
    }
}

fn draw_ink_polyline(canvas: &mut Canvas, pts: &[StrokePt], color: Rgba, base_w: f32) {
    if pts.is_empty() {
        return;
    }
    if pts.len() == 1 {
        let p = pts[0];
        let r = (base_w * p.pressure).max(1.5);
        canvas.fill_round_rect(RectF::new(p.x - r * 0.5, p.y - r * 0.5, r, r), r * 0.5, color);
        return;
    }
    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let w = (base_w * (a.pressure + b.pressure) * 0.5).max(1.4);
        canvas.draw_line(a.x, a.y, b.x, b.y, w, color);
    }
}

fn draw_highlighter_polyline(canvas: &mut Canvas, pts: &[StrokePt], color: Rgba, width: f32) {
    if pts.is_empty() {
        return;
    }
    let w = width.max(10.0);
    if pts.len() == 1 {
        let p = pts[0];
        canvas.fill_round_rect(RectF::new(p.x - w * 0.5, p.y - w * 0.5, w, w), w * 0.5, color);
        return;
    }
    for pair in pts.windows(2) {
        canvas.draw_line(pair[0].x, pair[0].y, pair[1].x, pair[1].y, w, color);
    }
}

fn draw_arrow(canvas: &mut Canvas, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: Rgba) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = dx.hypot(dy);
    if len < 2.0 {
        return;
    }
    canvas.draw_line(x0, y0, x1, y1, width, color);
    let ang = dy.atan2(dx);
    let head = (width * 3.4).clamp(14.0, 28.0).min(len * 0.45);
    let spread = 0.48_f32; // ~27.5 deg
    let lx = x1 - head * (ang - spread).cos();
    let ly = y1 - head * (ang - spread).sin();
    let rx = x1 - head * (ang + spread).cos();
    let ry = y1 - head * (ang + spread).sin();
    canvas.draw_line(x1, y1, lx, ly, width, color);
    canvas.draw_line(x1, y1, rx, ry, width, color);
}

fn safe_user_home() -> Option<PathBuf> {
    let raw = std::env::var("HOME").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/tmp" || trimmed.starts_with("/tmp/") {
        return None;
    }
    let p = PathBuf::from(trimmed);
    p.is_absolute().then_some(p)
}

fn safe_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let cand = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    if !cand.is_absolute() {
        return None;
    }
    let meta = fs::symlink_metadata(&cand).ok()?;
    if !meta.is_dir() || meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return None;
    }
    Some(cand)
}

fn load_note_bounded(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let mut s = String::new();
    f.take(256 * 1024).read_to_string(&mut s).ok()?;
    Some(s)
}

fn save_note_atomic(path: &std::path::Path, content: &str) {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if content.len() > 256 * 1024 {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(parent);
    }
    let tmp = path.with_extension("txt.tmp");
    if let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
    {
        if f.write_all(content.as_bytes()).is_ok() && f.sync_all().is_ok() {
            let _ = fs::rename(&tmp, path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn build_mosaic_cells(
    rect: RectF,
    bg: Option<&BitmapIcon>,
    sw: f32,
    sh: f32,
) -> Vec<(RectF, Rgba)> {
    const CELL: f32 = 12.0;
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.w.is_finite()
        || !rect.h.is_finite()
        || !sw.is_finite()
        || !sh.is_finite()
        || sw <= 1.0
        || sh <= 1.0
    {
        return Vec::new();
    }
    let Some(clipped) = rect.intersect(RectF::new(0.0, 0.0, sw, sh)) else {
        return Vec::new();
    };
    if clipped.w < 2.0 || clipped.h < 2.0 {
        return Vec::new();
    }
    let cols = ((clipped.w / CELL).ceil() as usize).clamp(1, 140);
    let rows = ((clipped.h / CELL).ceil() as usize).clamp(1, 90);
    let cw = clipped.w / (cols as f32);
    let ch = clipped.h / (rows as f32);
    let (u0, u_span, v0, v_span) = if let Some(bmp) = bg {
        let iw = bmp.pixmap.width() as f32;
        let ih = bmp.pixmap.height() as f32;
        if iw > 0.0 && ih > 0.0 {
            let img_aspect = iw / ih;
            let box_aspect = sw / sh;
            if img_aspect > box_aspect {
                let vis_u = box_aspect / img_aspect;
                ((1.0 - vis_u) * 0.5, vis_u, 0.0, 1.0)
            } else {
                let vis_v = img_aspect / box_aspect;
                (0.0, 1.0, (1.0 - vis_v) * 0.5, vis_v)
            }
        } else {
            (0.0, 1.0, 0.0, 1.0)
        }
    } else {
        (0.0, 1.0, 0.0, 1.0)
    };
    let mut cells = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            let x = clipped.x + (c as f32) * cw;
            let y = clipped.y + (r as f32) * ch;
            let cr = RectF::new(x, y, cw + 0.5, ch + 0.5);
            let col = if let Some(bmp) = bg {
                bmp.sample_avg_rgba(
                    u0 + (x / sw) * u_span,
                    v0 + (y / sh) * v_span,
                    u0 + ((x + cw) / sw) * u_span,
                    v0 + ((y + ch) / sh) * v_span,
                )
            } else if (r + c) % 2 == 0 {
                Rgba::hex(0x64748b)
            } else {
                Rgba::hex(0x475569)
            };
            cells.push((cr, col));
        }
    }
    cells
}

fn save_annotated_canvas(canvas: &Canvas) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(home) = safe_user_home() else { return };
    let Ok(bytes) = canvas.encode_png_bytes() else { return };
    let dir = home.join("Pictures");
    let _ = fs::create_dir_all(&dir);
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::time(&mut now);
        libc::localtime_r(&now, &mut tm);
    }
    let stem = format!(
        "Annot_{:04}{:02}{:02}_{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    for suffix in 0..100u32 {
        let name = if suffix == 0 {
            format!("{stem}.png")
        } else {
            format!("{stem}_{suffix}.png")
        };
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(name))
        {
            let _ = f.write_all(&bytes);
            break;
        }
    }
}

#[cfg(test)]
mod g25_fix_02_tests {
    use super::*;

    #[test]
    fn mosaic_rejects_nan_clips_offscreen_and_note_saves_0600() {
        assert!(build_mosaic_cells(RectF::new(f32::NAN, 0.0, 50.0, 50.0), None, 800.0, 600.0).is_empty());
        let off = build_mosaic_cells(RectF::new(-40.0, -40.0, 64.0, 64.0), None, 800.0, 600.0);
        assert!(!off.is_empty());
        assert!(off.iter().all(|(r, _)| r.x >= 0.0 && r.y >= 0.0));

        let p = std::env::temp_dir().join(format!("tb520fu_note_fix02_{}.txt", std::process::id()));
        let _ = fs::remove_file(&p);
        save_note_atomic(&p, "secret-quick-note");
        assert_eq!(load_note_bounded(&p).as_deref(), Some("secret-quick-note"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&p).expect("meta").permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_file(&p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn tray_menu_keeps_tools_layer_mapped() {
        let mut tools = CompanionTools::new();
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        assert!(!tools.has_visible_layer(&prefs, &niri));
        tools.tray_menu = Some(crate::tray::TrayMenuState::new(
            "x".into(),
            vec![],
            100.0,
            36.0,
        ));
        assert!(tools.has_visible_layer(&prefs, &niri));
    }

    #[test]
    fn island_pop_smoothly_retracts_on_dismiss_while_immediately_releasing_input() {
        let mut tools = CompanionTools::new();
        let mut canvas = Canvas::new(2944, 1840, 2.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassLight);
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();
        let mut sys = SysSnapshot::default();
        sys.media_playing = true;
        sys.media_title = "做文具的得力，也出M.2固态硬盘".into();

        tools.island_open = true;
        tools.sync_island(&sys);
        tools.island_reveal.snap(1.0);
        let open_regions = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert_eq!(open_regions.len(), 1, "open IslandPop captures outside tap");
        assert!(!canvas.blur_rects.is_empty());

        // Dismiss IslandPop: input region must release immediately, while visual card smoothly retracts!
        tools.island_open = false;
        for _ in 0..8 {
            assert!(tools.tick(1.0 / 120.0, &sys, &prefs));
        }
        assert!(tools.has_visible_layer(&prefs, &niri));
        let closing_regions =
            tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(
            closing_regions.is_empty(),
            "closing IslandPop must pass clicks straight through immediately"
        );
        assert!(
            !canvas.blur_rects.is_empty(),
            "blur rect must remain >= MIN_BLUR_SIDE without popping off mid-close"
        );
        let br = canvas.blur_rects[0].rect;
        assert!(br.w > 248.0 && br.w < 372.0, "expected shrinking width, got {}", br.w);
        assert!(br.h >= 52.0 && br.h < 76.0, "expected shrinking height >= 52px, got {}", br.h);

        for _ in 0..100 {
            tools.tick(1.0 / 120.0, &sys, &prefs);
        }
        assert!(!tools.has_visible_layer(&prefs, &niri));
    }

    #[test]
    fn annotation_tools_mosaic_arrow_rect_and_clip_popup_layer() {
        let mut tools = CompanionTools::new();
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        assert!(!tools.has_visible_layer(&prefs, &niri));

        // Clipboard popup keeps tools layer mapped
        tools.clip_popup.toggle();
        assert!(tools.has_visible_layer(&prefs, &niri));
        tools.clip_popup.close();
        assert!(!tools.has_visible_layer(&prefs, &niri));

        // Annotation shapes + mosaic cell generation
        tools.annot_open = true;
        tools.last_screen_w = 1472.0;
        tools.last_screen_h = 920.0;
        let mut sys = SysSnapshot::default();

        tools.annot_tool = AnnotTool::Mosaic;
        assert!(tools.on_touch_down(1, 100.0, 100.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(1, 160.0, 148.0));
        let _ = tools.on_touch_up(1, 160.0, 148.0, &mut sys, &niri);
        assert!(matches!(
            tools.annot_items.last(),
            Some(AnnotItem::Mosaic { cells, .. }) if cells.len() >= 16
        ));

        tools.annot_tool = AnnotTool::Arrow;
        assert!(tools.on_touch_down(2, 200.0, 200.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(2, 340.0, 260.0));
        let _ = tools.on_touch_up(2, 340.0, 260.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 2);
        assert!(matches!(tools.annot_items[1], AnnotItem::Arrow { .. }));
    }
}


#[cfg(test)]
mod live_captions_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    #[test]
    fn live_captions_asr_socket_e2e_rolling_history_pause_and_zero_residue_close() {
        let sock_path = std::env::temp_dir().join(format!(
            "tb520fu_shell_cap_e2e_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);

        let mut tools = CompanionTools::new();
        let mut prefs = ShellPrefs {
            live_captions: false,
            ..Default::default()
        };
        let sys = SysSnapshot::default();

        // 1. Disabled -> zero connections, zero redraws
        assert!(!tools.poll_asr(&prefs));
        assert!(!tools.tick(0.016, &sys, &prefs));

        // 2. Missing socket -> graceful fallback status without panic
        let missing = std::env::temp_dir().join(format!(
            "tb520fu_shell_cap_missing_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        tools.set_asr_socket_path(Some(missing));
        prefs.live_captions = true;
        assert!(tools.poll_asr(&prefs));
        let mut got_err_status = false;
        for _ in 0..80 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_status.is_some() {
                got_err_status = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(got_err_status, "missing socket must populate fallback status");
        prefs.live_captions = false;
        assert!(tools.poll_asr(&prefs));
        assert!(tools.caption_status.is_none());

        // 3. Real UnixListener fake server: start(system) -> 3 finals + 1 partial -> rolling 2 lines -> stop
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept system captions client");
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut rdr = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            rdr.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), r#"{"cmd":"start","source":"system"}"#);

            for msg in [
                r#"{"type":"final","text":"第一句历史字幕","seq":1}"#,
                r#"{"type":"final","text":"第二句历史字幕","seq":2}"#,
                r#"{"type":"final","text":"第三句保留字幕","seq":3}"#,
                r#"{"type":"partial","text":"正在播报第四句…","seq":4}"#,
            ] {
                conn.write_all(msg.as_bytes()).unwrap();
                conn.write_all(b"\n").unwrap();
            }
            conn.flush().unwrap();

            let mut stop_line = String::new();
            let n = rdr.read_line(&mut stop_line).unwrap();
            assert!(n > 0, "expected stop command on live_captions=false");
            assert_eq!(stop_line.trim(), r#"{"cmd":"stop"}"#);
        });

        tools.set_asr_socket_path(Some(sock_path.clone()));
        prefs.live_captions = true;
        assert!(tools.poll_asr(&prefs));

        let mut synced = false;
        for _ in 0..120 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_partial == "正在播报第四句…" && tools.caption_history.len() == 2 {
                synced = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(synced, "expected 2 rolling finals + active partial");
        assert_eq!(
            tools.caption_history.iter().cloned().collect::<Vec<_>>(),
            vec!["第二句历史字幕".to_string(), "第三句保留字幕".to_string()]
        );

        // Toggle off -> sends {"cmd":"stop"}, closes socket, leaves zero residual text
        prefs.live_captions = false;
        assert!(tools.poll_asr(&prefs));
        assert!(tools.caption_history.is_empty());
        assert!(tools.caption_partial.is_empty());
        assert!(!tools.poll_asr(&prefs));

        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn corner_action_parses_all_variants_and_unknown_defaults_to_none() {
        assert_eq!(CornerAction::parse("quick_note"), CornerAction::QuickNote);
        assert_eq!(CornerAction::parse("screenshot_annot"), CornerAction::ScreenshotAnnot);
        assert_eq!(CornerAction::parse("console"), CornerAction::Console);
        assert_eq!(CornerAction::parse("control_center"), CornerAction::ControlCenter);
        assert_eq!(CornerAction::parse("none"), CornerAction::None);
        assert_eq!(CornerAction::parse("QUICK_NOTE"), CornerAction::None);
    }

    #[test]
    fn build_mosaic_cells_degenerate_huge_and_bitmap_sampling() {
        assert!(build_mosaic_cells(RectF::new(0.0, 0.0, 1.5, 40.0), None, 1472.0, 920.0).is_empty());
        assert!(build_mosaic_cells(RectF::new(0.0, 0.0, 40.0, 40.0), None, 0.0, 920.0).is_empty());
        let huge = build_mosaic_cells(RectF::new(0.0, 0.0, 9999.0, 9999.0), None, 4096.0, 4096.0);
        assert_eq!(huge.len(), 140 * 90);

        let mut pm = tiny_skia::Pixmap::new(16, 16).expect("pixmap");
        { let d = pm.data_mut(); for i in (0..d.len()).step_by(4) { d[i..i + 4].copy_from_slice(&[200, 40, 20, 255]); } }
        let bmp = BitmapIcon::from_pixmap(pm);
        let sampled = build_mosaic_cells(RectF::new(20.0, 20.0, 24.0, 24.0), Some(&bmp), 100.0, 100.0);
        assert_eq!((sampled.len(), sampled[0].1), (4, Rgba::rgb(200, 40, 20)));
    }

    #[test]
    fn annotation_pen_highlighter_degenerate_drop_undo_and_clear() {
        let mut tools = CompanionTools::new();
        tools.annot_open = true;
        tools.last_screen_w = 1472.0;
        tools.last_screen_h = 920.0;
        let prefs = ShellPrefs::default();
        let niri = NiriSnapshot::default();
        let mut sys = SysSnapshot::default();

        tools.annot_tool = AnnotTool::Pen;
        assert!(tools.on_touch_down(0, 100.0, 100.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 180.0, 120.0));
        let _ = tools.on_touch_up(0, 180.0, 120.0, &mut sys, &niri);
        assert!(tools.annot_predicted.is_empty() && tools.annot_items.len() == 1);

        tools.annot_tool = AnnotTool::Rect;
        assert!(tools.on_touch_down(0, 300.0, 300.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 302.0, 303.0));
        let _ = tools.on_touch_up(0, 302.0, 303.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 1, "tiny <6px rect must be dropped");

        tools.annot_tool = AnnotTool::Highlighter;
        assert!(tools.on_touch_down(0, 120.0, 220.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, 260.0, 220.0));
        let _ = tools.on_touch_up(0, 260.0, 220.0, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 2);

        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassDark);
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);

        let (ux, uy) = tools.hits.iter().find(|(_, h)| matches!(h, ToolHit::AnnotUndo)).expect("undo").0.center();
        assert!(tools.on_touch_down(1, ux, uy, 1472.0, 920.0, &prefs));
        let _ = tools.on_touch_up(1, ux, uy, &mut sys, &niri);
        assert_eq!(tools.annot_items.len(), 1);

        let (cx, cy) = tools.hits.iter().find(|(_, h)| matches!(h, ToolHit::AnnotClear)).expect("clear").0.center();
        assert!(tools.on_touch_down(1, cx, cy, 1472.0, 920.0, &prefs));
        let _ = tools.on_touch_up(1, cx, cy, &mut sys, &niri);
        assert!(tools.annot_items.is_empty());
    }

    #[test]
    fn draw_primitives_handle_empty_single_point_and_short_arrows() {
        let mut canvas = Canvas::new(400, 300, 1.0);
        draw_ink_polyline(&mut canvas, &[], Rgba::WHITE, 4.0);
        draw_highlighter_polyline(&mut canvas, &[], Rgba::WHITE, 12.0);
        draw_arrow(&mut canvas, 50.0, 50.0, 51.0, 50.5, 4.0, Rgba::WHITE);
        assert!(canvas.instances.is_empty());

        let pt = StrokePt { x: 40.0, y: 40.0, pressure: 0.8 };
        draw_ink_polyline(&mut canvas, &[pt], Rgba::WHITE, 4.0);
        draw_highlighter_polyline(&mut canvas, &[pt], Rgba::WHITE, 12.0);
        assert_eq!(canvas.instances.len(), 2);
        draw_arrow(&mut canvas, 20.0, 20.0, 120.0, 80.0, 4.0, Rgba::WHITE);
        assert_eq!(canvas.instances.len(), 5);
    }

    #[test]
    fn window_pill_menu_toggles_and_auto_closes_on_overview_or_outside_tap() {
        let mut tools = CompanionTools::new();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
        let sys = SysSnapshot::default();
        let prefs = ShellPrefs::default();
        let mut niri = NiriSnapshot {
            windows: vec![crate::niri_ipc::WindowInfo { id: 77, is_floating: true, tile_width: 600.0, tile_height: 480.0, ..Default::default() }],
            ..Default::default()
        };

        tools.open_window_menu(77, 736.0, 48.0, true);
        tools.open_window_menu(77, 736.0, 48.0, true);
        assert!(tools.win_menu.is_none());

        tools.open_window_menu(77, 736.0, 48.0, true);
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools.hits.iter().any(|(_, h)| matches!(h, ToolHit::WinMoveToTiling(77))));
        assert!(tools.on_touch_down(0, 10.0, 800.0, 1472.0, 920.0, &prefs));
        assert!(tools.win_menu.is_none());

        tools.open_window_menu(77, 736.0, 48.0, true);
        niri.overview = true;
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools.win_menu.is_none());
    }

    #[test]
    fn quick_note_drag_focus_and_ime_caret_rect() {
        let mut tools = CompanionTools::new();
        tools.note_open = true;
        tools.note_text = "测试便签".into();
        tools.note_ime_preedit = "ni".into();
        let mut canvas = Canvas::new(1472, 920, 1.0);
        let icons = IconSet::new();
        let mut text = TextEngine::new();
        let pal = tb520fu_ui::color::Palette::for_skin(tb520fu_ui::color::Skin::GlassLight);
        let mut sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let prefs = ShellPrefs::default();

        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        let (hx, hy) = tools.note_header_rect.center();
        assert!(tools.on_touch_down(0, hx, hy, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(0, hx - 120.0, hy + 50.0));
        let _ = tools.on_touch_up(0, hx - 120.0, hy + 50.0, &mut sys, &niri);
        assert!(tools.note_pos.0 < 1000.0);

        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        let (bx, by) = tools.hits.iter().find(|(_, h)| matches!(h, ToolHit::NoteFocusInput)).expect("body").0.center();
        assert!(tools.on_touch_down(1, bx, by, 1472.0, 920.0, &prefs));
        assert_eq!(tools.on_touch_up(1, bx, by, &mut sys, &niri), ToolEffect::FocusQuickNoteOsk);
        let _ = tools.render(&mut canvas, &icons, &mut text, &pal, &sys, &niri, &prefs);
        assert!(tools.note_caret_rect.is_some());
    }

    #[test]
    fn corner_swipe_triggers_configured_actions_once_per_gesture() {
        let mut tools = CompanionTools::new();
        let mut prefs = ShellPrefs {
            pen_corners: true,
            corner_left: "console".into(),
            corner_right: "quick_note".into(),
            ..Default::default()
        };
        let mut sys = SysSnapshot::default();
        let niri = NiriSnapshot::default();
        let _ = tools.tick(0.016, &sys, &prefs);

        assert!(tools.on_touch_down(0, 12.0, 910.0, 1472.0, 920.0, &prefs));
        assert!(!tools.on_touch_motion(0, 20.0, 900.0));
        assert!(tools.on_touch_motion(0, 60.0, 850.0));
        assert!(!tools.on_touch_motion(0, 90.0, 820.0));
        assert_eq!(tools.on_touch_up(0, 90.0, 820.0, &mut sys, &niri), ToolEffect::OpenConsole);

        assert!(tools.on_touch_down(1, 1460.0, 912.0, 1472.0, 920.0, &prefs));
        assert!(tools.on_touch_motion(1, 1410.0, 850.0));
        assert_eq!(tools.on_touch_up(1, 1410.0, 850.0, &mut sys, &niri), ToolEffect::FocusQuickNoteOsk);
        prefs.pen_corners = false;
        assert!(tools.note_open && tools.note_focused);
    }

    #[test]
    fn live_captions_long_error_truncates_cleanly() {
        let sock_path = std::env::temp_dir().join(format!("tb520fu_shell_cap_err_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind");
        let srv = std::thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let _ = conn.write_all(b"{\"type\":\"error\",\"msg\":\"0123456789abcdefghijklmnopqrstuvwxyz0123456789\"}\n");
                let _ = conn.flush();
            }
        });

        let mut tools = CompanionTools::new();
        tools.set_asr_socket_path(Some(sock_path.clone()));
        let mut prefs = ShellPrefs { live_captions: true, ..Default::default() };
        let _ = tools.poll_asr(&prefs);
        for _ in 0..80 {
            let _ = tools.poll_asr(&prefs);
            if tools.caption_status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tools.caption_status.as_deref(), Some("实时字幕：识别流异常已停止"));
        prefs.live_captions = false;
        let _ = tools.poll_asr(&prefs);
        let _ = srv.join();
        let _ = std::fs::remove_file(&sock_path);
    }

}
