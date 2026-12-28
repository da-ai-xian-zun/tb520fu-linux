// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

use cosmic_text::Align;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::{BitmapIcon, HitTable, UiScope};

use crate::asr_client::{AsrClient, AsrClientMsg};
use crate::niri_ipc::{
    apply_split_preset_for_window, center_window_id, close_window, focus_trailing_empty_workspace,
    move_window_to_tiling_id, NiriSnapshot,
};
use crate::statusbar::BAR_HEIGHT;
use crate::sys_state::{media_cmd, ShellPrefs, SysSnapshot};

mod annotation;
mod background;
mod captions;
mod gestures;
mod note;
mod popovers;
#[cfg(test)]
mod tests;

pub use annotation::{AnnotItem, AnnotTool, InkStroke, OneEuro1D, StrokePt};
use background::ToolIo;
pub use gestures::CornerAction;
use gestures::GutterDrag;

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
    /// Tray menu leaf activated; the shell forwards the DBusMenu `clicked` event.
    TrayMenuLeaf {
        item_id: String,
        menu_id: i32,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAnnotExport {
    None,
    SaveFile,
    CopyClipboard,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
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
    // Window TopBar Liquid Glass Popover (2-Row: Presets + Center/Close)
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
    io: Option<ToolIo>,
    capture_pending: bool,
    exporting: bool,
    pub export_result: Option<Result<Option<Vec<u8>>, ()>>,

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

    hits: HitTable<ToolHit>,
    pressed: Option<(i32, ToolHit)>,
    note_header_rect: RectF,
    annot_bar_rect: RectF,
    last_screen_w: f32,
    last_screen_h: f32,
    last_aspect_locked: bool,
    last_gaps: u16,
    last_outer_flush: bool,
    drag: GutterDrag,
}

impl Default for CompanionTools {
    fn default() -> Self {
        Self::new()
    }
}

impl CompanionTools {
    pub fn new() -> Self {
        Self::with_wakeup(None)
    }

    pub fn with_wakeup(wakeup: Option<i32>) -> Self {
        let mut state = Self::in_memory();
        state.io = Some(ToolIo::start(wakeup));
        state.asr.set_wakeup_fd(wakeup);
        state.clip_popup = crate::clip_popup::ClipboardHistoryState::with_wakeup(wakeup);
        state
    }

    pub(crate) fn in_memory() -> Self {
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
            note_text: String::new(),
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
            io: None,
            capture_pending: false,
            exporting: false,
            export_result: None,
            orb_expanded: false,
            orb_pos: (1404.0, 460.0),
            asr: AsrClient::new(None).with_background_stop(),
            captions_enabled_prev: false,
            captions_paused: false,
            caption_history: VecDeque::with_capacity(2),
            caption_partial: String::new(),
            caption_status: None,
            win_menu: None,
            win_menu_rect: RectF::default(),
            tray_menu: None,
            tray_tx: None,
            clip_popup: crate::clip_popup::ClipboardHistoryState::new_in_memory(),
            hits: HitTable::with_capacity(32),
            pressed: None,
            note_header_rect: RectF::default(),
            annot_bar_rect: RectF::default(),
            last_screen_w: 1472.0,
            last_screen_h: 920.0,
            last_aspect_locked: true,
            last_gaps: 0,
            last_outer_flush: true,
            drag: GutterDrag::None,
        }
    }

    /// Automatic summon when the stylus is lifted out of its magnetic slot (`hall-keys`
    /// `SW_PEN_INSERTED`). Wired into existing shell/tool-orb entry points without duplicating
    /// Quick Note or orb UI logic. `pen_orb` is surfaced in-memory on demand (the persistent
    /// action choice lives in `prefs.pen_slot_action`).
    pub fn summon_pen_slot_action(
        &mut self,
        action: tb520fu_link::pen_slot::PenSlotAction,
        prefs: &mut ShellPrefs,
    ) -> ToolEffect {
        use tb520fu_link::pen_slot::PenSlotAction;
        match action {
            PenSlotAction::None => ToolEffect::None,
            PenSlotAction::QuickNote => {
                self.note_open = true;
                self.note_focused = true;
                self.island_open = false;
                self.clip_popup.close();
                self.win_menu = None;
                ToolEffect::FocusQuickNoteOsk
            }
            PenSlotAction::PenOrb => {
                prefs.pen_orb = true;
                self.orb_expanded = true;
                self.note_focused = false;
                ToolEffect::None
            }
        }
    }

    pub fn is_animating(&self) -> bool {
        self.island_reveal.is_animating() || self.clip_popup.is_animating()
    }

    pub fn has_visible_layer(&self, prefs: &ShellPrefs, _niri: &NiriSnapshot) -> bool {
        self.annot_open
            || self.win_menu.is_some()
            || self.tray_menu.is_some()
            || self.clip_popup.open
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
        rd |= self.clip_popup.tick(dt);
        if self.island_reveal.pos <= 0.002 && self.island_reveal.target == 0.0 && !self.island_open
        {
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
        // Keep the allocation between frames while letting each component borrow the rest of the state.
        let mut hits = std::mem::replace(&mut self.hits, HitTable::with_capacity(0));
        hits.clear();
        let mut ui = UiScope::new(canvas, icons, text, pal, &mut hits, 1.0);
        let regions = self.paint(&mut ui, sys, niri, prefs);
        self.hits = hits;
        regions
    }

    fn paint(
        &mut self,
        ui: &mut UiScope<ToolHit>,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
    ) -> Vec<RectF> {
        self.note_caret_rect = None;
        self.win_menu_rect = RectF::default();
        self.island_rect = RectF::default();

        let sw = ui.canvas.logical_width();
        let sh = ui.canvas.logical_height();
        self.last_screen_w = sw.max(1.0);
        self.last_screen_h = sh.max(1.0);
        self.last_aspect_locked = prefs.aspect_locked_presets;
        self.last_gaps = prefs.gaps;
        self.last_outer_flush = prefs.outer_flush;

        let has_media = !sys.media_title.is_empty() || sys.media_playing;
        if self.island_open
            && has_media
            && self.island_reveal.pos == 0.0
            && self.island_reveal.target == 0.0
        {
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

        if self.annot_open {
            self.render_annotation(ui, sw, sh);
            return vec![RectF::new(0.0, 0.0, sw, sh)];
        }
        ui.canvas.clear(Rgba::TRANSPARENT);
        let mut regions = Vec::with_capacity(12);
        self.render_window(ui, niri, prefs);
        self.render_island(ui, sys, has_media, &mut regions);
        if self.note_open {
            regions.push(self.render_note(ui));
        }
        if prefs.live_captions {
            regions.push(self.render_captions(ui));
        }
        self.render_pen_controls(ui, prefs, &mut regions);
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
                tm.render(ui.canvas, ui.icons, ui.text, ui.pal, sw, sh);
                return vec![RectF::new(0.0, 0.0, sw, sh)];
            }
        }

        // 7b. Clipboard History floating overlay (text + image history, modal dismiss on outside tap)
        if self.clip_popup.open {
            if niri.overview {
                self.clip_popup.close();
            } else {
                self.clip_popup
                    .render(ui.canvas, ui.icons, ui.text, ui.pal, sw, sh);
                return vec![RectF::new(0.0, 0.0, sw, sh)];
            }
        }

        if self.win_menu.is_some() {
            return vec![RectF::new(0.0, 0.0, sw, sh)];
        }

        regions
    }
}

fn icon_button(ui: &mut UiScope<ToolHit>, rect: RectF, icon: &str, selected: bool, hit: ToolHit) {
    let p = ui.pal;
    let side = rect.w.min(rect.h);
    let disc = rect.align_box(side, side, 0.5, 0.5);
    ui.canvas
        .fill_round_rect(disc, side * 0.5, if selected { p.acc } else { p.chip });
    ui.icons.draw(
        ui.canvas,
        icon,
        disc.pad(side * 0.24, side * 0.24),
        if selected { p.pill_fill } else { p.icon2 },
        2.0,
    );
    ui.register_hit(rect, hit);
}
