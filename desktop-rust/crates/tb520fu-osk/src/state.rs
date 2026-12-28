// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::asr_client::{AsrClient, AsrClientMsg};

use serde::{Deserialize, Serialize};
use tb520fu_ui::canvas::RectF;
use tb520fu_ui::color::{AccentColor, Palette, Skin};
use tb520fu_ui::haptics::{HapticEngine, HapticKind};
use tb520fu_ui::pinyin::lookup_pinyin_candidates;
use tb520fu_ui::spring::Spring1D;
use unicode_segmentation::UnicodeSegmentation;

use crate::fcitx::{lookup_evdev_code, FcitxCmd};
use crate::layouts::{
    alternates_for, build_keys, hint_for, layout_picker_rects, toolbox_cell_geom,
    ClipboardPanelGeom, DockCandidatesGeom, DockEmojiGeom, DockSymbolsGeom, FeedbackPanelGeom,
    KbLayout, KbMetrics, KbMode, KeyDef, KeyKind, Lang, SideCandidatesGeom, SideEmojiGeom,
    SideSymbolsGeom, TextEditPanelGeom, EMOJI_CATS, NUM_LIST, SYM_CATS,
};
use crate::sound::{ClickKind, SoundEngine, SoundStyle};

fn default_haptic_level() -> u8 {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OskPrefs {
    pub skin: Skin,
    #[serde(default)]
    pub accent: AccentColor,
    /// Active keyboard mode persisted in `config.toml` `[osk].mode` via `ConfigStore`.
    pub mode: KbMode,
    pub hadj: f32,
    pub vol: u8,
    #[serde(default = "default_haptic_level")]
    pub haptic_level: u8,
    pub sound: String,
    pub sound_on: bool,
    pub bubble: bool,
    pub flick: bool,
    pub cursor_swipe: bool,
    pub tap_glow: bool,
    pub sym_lock: bool,
    pub float_x: i32,
    pub float_y: i32,
    pub pinned: Vec<String>,
    pub recent_emoji: Vec<String>,
}

impl Default for OskPrefs {
    fn default() -> Self {
        Self {
            skin: Skin::GlassDark,
            accent: AccentColor::Blue,
            mode: KbMode::Dock,
            hadj: 1.0,
            vol: 5,
            haptic_level: 3,
            sound: "std".into(),
            sound_on: true,
            bubble: true,
            flick: true,
            cursor_swipe: true,
            tap_glow: true,
            sym_lock: false,
            float_x: 560,
            float_y: 360,
            pinned: Vec::new(),
            recent_emoji: Vec::new(),
        }
    }
}

impl OskPrefs {
    pub fn config_path() -> PathBuf {
        tb520fu_sys::config::config_path()
    }

    pub fn from_unified(cfg: &tb520fu_sys::config::UnifiedConfig) -> Self {
        Self {
            skin: Skin::from_name(&cfg.appearance.skin),
            accent: AccentColor::from_name(&cfg.appearance.accent),
            mode: KbMode::from_name(&cfg.osk.mode),
            hadj: cfg.osk.height_scale,
            vol: cfg.osk.sound_volume,
            haptic_level: cfg.osk.haptic_level,
            sound: cfg.osk.sound.clone(),
            sound_on: cfg.osk.sound_on,
            bubble: cfg.osk.bubble,
            flick: cfg.osk.flick,
            cursor_swipe: cfg.osk.cursor_swipe,
            tap_glow: cfg.osk.tap_glow,
            sym_lock: cfg.osk.sym_lock,
            float_x: cfg.osk.float_x,
            float_y: cfg.osk.float_y,
            pinned: cfg.osk.pinned.clone(),
            recent_emoji: cfg.osk.recent_emoji.clone(),
        }
    }

    pub fn load() -> Self {
        let cfg = tb520fu_sys::config::ConfigStore::global().snapshot();
        Self::from_unified(&cfg)
    }

    pub fn save(&self) {
        let _ = tb520fu_sys::config::ConfigStore::global().update(|c| {
            c.appearance.skin = self.skin.as_str().into();
            c.appearance.accent = self.accent.as_str().into();
            c.osk.mode = self.mode.as_str().into();
            c.osk.height_scale = self.hadj;
            c.osk.sound_volume = self.vol;
            c.osk.haptic_level = self.haptic_level;
            c.osk.sound = self.sound.clone();
            c.osk.sound_on = self.sound_on;
            c.osk.bubble = self.bubble;
            c.osk.flick = self.flick;
            c.osk.cursor_swipe = self.cursor_swipe;
            c.osk.tap_glow = self.tap_glow;
            c.osk.sym_lock = self.sym_lock;
            c.osk.float_x = self.float_x;
            c.osk.float_y = self.float_y;
            c.osk.pinned = self.pinned.clone();
            c.osk.recent_emoji = self.recent_emoji.clone();
        });
    }
}

/// Exclusive destination for composition drawing and selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOwner {
    Suppressed,
    Keyboard,
    SidePopup,
    PhysicalPopup,
}

impl CandidateOwner {
    pub fn allows_popup(self) -> bool {
        matches!(self, Self::SidePopup | Self::PhysicalPopup)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelKind {
    None,
    Toolbox,
    Feedback,
    Clipboard,
    TextEdit,
    Emoji,
    Symbols,
    Candidates,
    LayoutPicker,
}

#[derive(Debug, Clone)]
pub struct BubbleInfo {
    pub rect: RectF,
    pub main: String,
    pub sub: String,
}

#[derive(Debug, Clone)]
pub struct AltsPopup {
    pub key_rect: RectF,
    pub items: Vec<String>,
    pub sel: usize,
}

#[derive(Debug, Clone)]
pub enum OutgoingAction {
    Fcitx(FcitxCmd),
    /// Direct text insertion for in-process Shell search bar / Quick Note pad or offline Pinyin fallback!
    DirectText(String),
    DirectBackspace,
    DirectEnter,
    DirectClearAll,
    /// Inject a raw Wayland virtual-keyboard key + XKB modifier mask (`1=Shift`, `4=Ctrl`, `8=Alt`).
    VkCombo { evdev_code: u32, mods: u32 },
    /// Reconfigure layer-shell geometry (mode switch, float drag, height adjust).
    ReconfigureSurface,
    /// Hide Wayland surface once slide-out spring finishes.
    UnmapSurface,
}

#[derive(Debug, Clone)]
struct KeyTouch {
    key_idx: usize,
    x0: f32,
    y0: f32,
    px: f32,
    py: f32,
    t0: Instant,
    done: bool,
    flick: bool,
    alts_open: bool,
    cursor_mode: bool,
    cursor_last_x: f32,
    del_repeating: bool,
    del_last_rep: Instant,
    del_rep_count: u32,
    del_clear_hot: bool,
    moved_far: bool,
    num_list_idx: Option<usize>,
    num_list_scroll_y0: f32,
    num_list_scrolling: bool,
}

#[derive(Debug, Clone)]
enum ActiveGesture {
    Key(KeyTouch),
    BandPull {
        x0: f32,
        y0: f32,
        cand_scroll_x0: f32,
        mode: BandGestureMode,
        tapped_cand: Option<usize>,
        tapped_tool: Option<&'static str>,
    },
    FloatDrag {
        start_sx: f32,
        start_sy: f32,
    },
    EditTrackpad {
        lx: f32,
        ly: f32,
        t0: Instant,
        moved: bool,
        drag_select: bool,
    },
    FeedbackSlider {
        track: RectF,
    },
    PanelScroll {
        y0: f32,
        scroll0: f32,
        moved: bool,
        tap_pos: (f32, f32),
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BandGestureMode {
    Undecided,
    PullHide,
    ScrollCands,
}

/// Page size for `KbMode::Side` candidate pagination when `candidates.len() > 8`
/// (`sd1..sd7` select candidates 1..7 on the current page; `sd9`/`sd0` flip pages `▲`/`▼`).
pub const SIDE_CAND_PAGE_SIZE: usize = 7;
const MAX_FCITX_PREEDIT_BYTES: usize = 1024;
const MAX_FCITX_CANDIDATES: usize = 240;
const MAX_FCITX_CANDIDATE_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideDigitRole {
    Candidate {
        global_idx: usize,
        label_num: u8,
        primary: bool,
    },
    InactiveSlot(u8),
    PagePrev {
        enabled: bool,
    },
    PageNext {
        enabled: bool,
    },
}

pub struct OskState {
    pub prefs: OskPrefs,
    pub pal: Palette,
    pub metrics: KbMetrics,
    pub keys: Vec<KeyDef>,
    pub lang: Lang,
    /// 0 = off, 1 = once, 2 = caps lock
    pub shift: u8,
    pub shift_held: u8,
    shift_used: bool,
    shift_was_once: bool,
    last_shift_tap: Option<Instant>,

    pub layout: KbLayout,
    pub panel: PanelKind,
    pub preedit: String,
    pub candidates: Vec<String>,
    pub cand_rects: Vec<(usize, RectF)>,
    pub cand_scroll_x: f32,
    pub cand_content_w: f32,
    pub has_prev: bool,
    pub has_next: bool,
    pub cand_cursor: i32,
    pub side_cand_page: usize,

    pub sym_cat: usize,
    pub emo_cat: usize,
    pub clip_cat: usize,
    pub clipboard: Vec<String>,
    pub clip_clear_armed_until: Option<Instant>,
    pub panel_scroll_y: f32,
    pub num_list_scroll_y: f32,
    pub num_list_hot: Option<usize>,
    pub edit_selecting: bool,
    pub edit_pad_dot: Option<(f32, f32)>,

    pub shown: bool,
    pub forced_open: bool,
    pub slide_y: Spring1D,
    pub pull_y: f32,
    pub screen_w: u32,
    pub screen_h: u32,

    pub bubbles: HashMap<i32, BubbleInfo>,
    pub alts: Option<AltsPopup>,
    pub clear_pill: Option<(RectF, bool)>,
    pub cursor_mode: bool,
    pub glow: Option<(usize, f32, f32, Instant)>,
    pub toast: Option<(String, Instant)>,

    /// When `true` (e.g. Shell App Menu search bar or Quick Note pad is focused), uses built-in offline Pinyin
    /// and emits `DirectText` / `DirectBackspace` / `DirectEnter` in 0ms without needing `fcitx5`!
    pub direct_text_sink: bool,
    /// When `true` (e.g. Lockscreen / Greeter password entry), locks language to English ASCII and hides clipboard/emoji.
    pub lock_english: bool,
    /// Optional override for the blue action Enter key label (e.g. `"打开"` in App Search, default `"发送"`).
    pub enter_label: Option<&'static str>,
    /// Whether live `fcitx5` D-Bus service is connected (`false` automatically activates offline Pinyin!).
    pub fcitx_online: bool,
    /// Whether `fcitx5` currently holds a focused client `InputContext` (`/y700osk` `HasFocus`).
    /// When `false` (e.g. XWayland, terminals, canvas/Electron windows without Wayland text-input),
    /// `use_internal_ime()` activates built-in offline Pinyin and commits via `zwp_virtual_keyboard_v1`!
    pub fcitx_ic_focused: bool,
    internal_pinyin: String,
    last_enter_osk_at: Option<Instant>,

    touch_pts: HashMap<i32, (f32, f32)>,
    pinch_start_dist: Option<f32>,
    gestures: HashMap<i32, ActiveGesture>,
    pub sound: SoundEngine,
    pub haptics: HapticEngine,
    pub voice_active: bool,
    pub voice_partial: String,
    asr: AsrClient,
    pub outbox: Vec<OutgoingAction>,
}

impl OskState {
    pub fn new(screen_w: u32, screen_h: u32) -> Self {
        let prefs = OskPrefs::load();
        let pal = Palette::for_skin_and_accent(prefs.skin, prefs.accent);
        let metrics = KbMetrics::compute(prefs.mode, prefs.hadj, screen_w, screen_h);
        let keys = build_keys(prefs.mode, KbLayout::Main, Lang::Zh, &metrics);
        let vol = if prefs.sound_on { prefs.vol } else { 0 };
        let sound = SoundEngine::new(vol, SoundStyle::from_name(&prefs.sound));
        let haptics = HapticEngine::new(true);
        if prefs.haptic_level == 0 {
            haptics.set_enabled(false);
        } else {
            haptics.set_enabled(true);
            haptics.set_level(prefs.haptic_level);
        }
        let mut slide_y = Spring1D::with_params(metrics.kb_h + 40.0, 24.0, 1.0);
        slide_y.snap(metrics.kb_h + 40.0);

        Self {
            prefs,
            pal,
            metrics,
            keys,
            lang: Lang::Zh,
            shift: 0,
            shift_held: 0,
            shift_used: false,
            shift_was_once: false,
            last_shift_tap: None,
            layout: KbLayout::Main,
            panel: PanelKind::None,
            preedit: String::new(),
            candidates: Vec::new(),
            cand_rects: Vec::new(),
            cand_scroll_x: 0.0,
            cand_content_w: 0.0,
            has_prev: false,
            has_next: false,
            cand_cursor: 0,
            side_cand_page: 0,
            sym_cat: 0,
            emo_cat: 0,
            clip_cat: 0,
            clipboard: Vec::new(),
            clip_clear_armed_until: None,
            panel_scroll_y: 0.0,
            num_list_scroll_y: 0.0,
            num_list_hot: None,
            edit_selecting: false,
            edit_pad_dot: None,
            shown: false,
            forced_open: false,
            slide_y,
            pull_y: 0.0,
            screen_w,
            screen_h,
            bubbles: HashMap::new(),
            alts: None,
            clear_pill: None,
            cursor_mode: false,
            glow: None,
            toast: None,
            direct_text_sink: false,
            lock_english: false,
            enter_label: None,
            fcitx_online: true,
            fcitx_ic_focused: true,
            internal_pinyin: String::new(),
            last_enter_osk_at: None,
            touch_pts: HashMap::new(),
            pinch_start_dist: None,
            gestures: HashMap::new(),
            sound,
            haptics,
            voice_active: false,
            voice_partial: String::new(),
            asr: AsrClient::new(None),
            outbox: Vec::new(),
        }
    }

    pub fn set_wakeup_fd(&mut self, wakeup_fd: Option<i32>) {
        self.asr.set_wakeup_fd(wakeup_fd);
    }

    pub fn set_asr_socket_path(&mut self, path: Option<std::path::PathBuf>) {
        self.asr.set_socket_path(path);
    }

    pub fn is_voice_connected(&self) -> bool {
        self.asr.is_active()
    }

    pub fn stop_voice_input(&mut self) {
        self.voice_active = false;
        self.voice_partial.clear();
        self.asr.stop();
    }

    /// Cancel active touch gestures and stop any ongoing voice recognition session.
    pub fn cancel(&mut self) {
        self.stop_voice_input();
        let _ = self.on_touch_cancel();
    }

    /// Drain non-blocking ASR events from `tb520fu-asr.sock`; returns `true` when UI or outbox changed.
    pub fn poll_asr(&mut self) -> bool {
        if !self.asr.is_active() && !self.voice_active {
            return false;
        }
        let msgs = self.asr.drain_messages();
        if msgs.is_empty() {
            return false;
        }
        let mut changed = false;
        for msg in msgs {
            match msg {
                AsrClientMsg::Partial { text, .. } => {
                    if self.voice_active && self.voice_partial != text {
                        self.voice_partial = text;
                        changed = true;
                    }
                }
                AsrClientMsg::Final { text, .. } => {
                    if self.voice_active {
                        self.voice_partial.clear();
                        if !text.is_empty() {
                            self.emit_committed_str(&text);
                        }
                        changed = true;
                    }
                }
                AsrClientMsg::State { running, .. } => {
                    if !running && self.voice_active && !self.asr.is_active() {
                        self.voice_active = false;
                        self.voice_partial.clear();
                        changed = true;
                    }
                }
                AsrClientMsg::ConnectFailed(_) => {
                    self.stop_voice_input();
                    self.show_toast("语音服务未就绪");
                    changed = true;
                }
                AsrClientMsg::Error(err) => {
                    self.stop_voice_input();
                    let tip = if err.chars().count() > 28 {
                        "语音识别异常，已停止".to_string()
                    } else {
                        format!("语音识别：{err}")
                    };
                    self.show_toast(tip);
                    changed = true;
                }
                AsrClientMsg::Disconnected => {
                    if self.voice_active {
                        self.stop_voice_input();
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub fn composing(&self) -> bool {
        !self.preedit.is_empty() || !self.candidates.is_empty()
    }

    pub fn candidate_owner(&self, locked: bool) -> CandidateOwner {
        if locked || self.lock_english {
            CandidateOwner::Suppressed
        } else if !self.shown {
            CandidateOwner::PhysicalPopup
        } else if self.is_side_active() {
            CandidateOwner::SidePopup
        } else {
            CandidateOwner::Keyboard
        }
    }

    /// True when the top band inside the OSK body should render/intercept the horizontal candidate strip.
    /// In `KbMode::Side` (landscape vertical right-edge keyboard), candidates appear at the input box caret
    /// via `tb520fu-ime-popup` and are selected via the outer `1..0` column (`sd1..sd0`), keeping the top
    /// band purely as a compact toolbar.
    pub fn uses_top_band_candidates(&self) -> bool {
        self.composing() && self.candidate_owner(false) == CandidateOwner::Keyboard
    }

    pub fn set_fcitx_preedit(&mut self, p: String) -> bool {
        let p = cap_utf8(&p, MAX_FCITX_PREEDIT_BYTES);
        if self.preedit == p {
            return false;
        }
        self.preedit = p;
        self.side_cand_page = 0;
        if self.preedit.is_empty()
            && self.candidates.is_empty()
            && self.panel == PanelKind::Candidates
        {
            self.panel = PanelKind::None;
        }
        true
    }

    pub fn set_fcitx_candidates(
        &mut self,
        list: Vec<String>,
        has_prev: bool,
        has_next: bool,
        cursor: i32,
    ) {
        let truncated = list.len() > MAX_FCITX_CANDIDATES;
        self.candidates = list
            .into_iter()
            .take(MAX_FCITX_CANDIDATES)
            .map(|candidate| cap_utf8(&candidate, MAX_FCITX_CANDIDATE_BYTES))
            .collect();
        self.has_prev = has_prev;
        self.has_next = has_next || truncated;
        let max_cursor = self.candidates.len().saturating_sub(1) as i32;
        self.cand_cursor = cursor.clamp(-1, max_cursor);
        self.cand_scroll_x = 0.0;
        self.side_cand_page = 0;
        if self.candidates.is_empty() && self.panel == PanelKind::Candidates {
            self.panel = PanelKind::None;
        }
    }

    /// Active `(start, end, has_prev, has_next)` candidate slice for `KbMode::Side` + `tb520fu-ime-popup`.
    pub fn side_cand_window(&self) -> (usize, usize, bool, bool) {
        let len = self.candidates.len();
        if len == 0 {
            return (0, 0, false, false);
        }
        if len <= 8 {
            return (0, len, false, false);
        }
        let max_page = (len - 1) / SIDE_CAND_PAGE_SIZE;
        let page = self.side_cand_page.min(max_page);
        let start = page * SIDE_CAND_PAGE_SIZE;
        let end = (start + SIDE_CAND_PAGE_SIZE).min(len);
        (start, end, page > 0, end < len)
    }

    pub fn step_side_cand_page(&mut self, next: bool) -> bool {
        let len = self.candidates.len();
        if len <= 8 {
            return false;
        }
        let max_page = (len - 1) / SIDE_CAND_PAGE_SIZE;
        let cur = self.side_cand_page.min(max_page);
        let target = if next {
            (cur + 1).min(max_page)
        } else {
            cur.saturating_sub(1)
        };
        if target != cur {
            self.side_cand_page = target;
            true
        } else {
            self.side_cand_page = cur;
            false
        }
    }

    pub fn side_digit_slot_role(&self, key_id: &str) -> Option<SideDigitRole> {
        if !self.is_side_active() || !self.composing() || self.candidates.is_empty() {
            return None;
        }
        let slot: usize = match key_id {
            "sd1" => 1,
            "sd2" => 2,
            "sd3" => 3,
            "sd4" => 4,
            "sd5" => 5,
            "sd6" => 6,
            "sd7" => 7,
            "sd8" => 8,
            "sd9" => 9,
            "sd0" => 10,
            _ => return None,
        };
        let (start, end, has_prev, has_next) = self.side_cand_window();
        let count = end.saturating_sub(start);
        let paginated = self.candidates.len() > 8;
        let primary_local = if start == 0 {
            (self.cand_cursor.max(0) as usize).min(count.saturating_sub(1))
        } else {
            0
        };
        if paginated {
            match slot {
                1..=7 => {
                    if slot - 1 < count {
                        Some(SideDigitRole::Candidate {
                            global_idx: start + (slot - 1),
                            label_num: slot as u8,
                            primary: (slot - 1) == primary_local,
                        })
                    } else {
                        Some(SideDigitRole::InactiveSlot(slot as u8))
                    }
                }
                8 => Some(SideDigitRole::InactiveSlot(8)),
                9 => Some(SideDigitRole::PagePrev { enabled: has_prev }),
                _ => Some(SideDigitRole::PageNext { enabled: has_next }),
            }
        } else if slot <= count {
            Some(SideDigitRole::Candidate {
                global_idx: slot - 1,
                label_num: slot as u8,
                primary: (slot - 1) == primary_local,
            })
        } else {
            Some(SideDigitRole::InactiveSlot(if slot == 10 {
                0
            } else {
                slot as u8
            }))
        }
    }

    pub fn reload_prefs_from_disk(&mut self) {
        let cfg = tb520fu_sys::config::ConfigStore::global().reload_from_disk();
        let mut fresh = OskPrefs::from_unified(&cfg);
        if self.lock_english && fresh.mode == KbMode::Float {
            fresh.mode = KbMode::Dock;
        }
        let mode_changed = fresh.mode != self.prefs.mode || (fresh.hadj - self.prefs.hadj).abs() > 0.001;
        self.prefs = fresh;
        self.pal = Palette::for_skin_and_accent(self.prefs.skin, self.prefs.accent);
        let vol = if self.prefs.sound_on { self.prefs.vol } else { 0 };
        self.sound.set_volume(vol);
        self.sound.set_style(SoundStyle::from_name(&self.prefs.sound));
        if mode_changed {
            self.rebuild_geometry();
            self.outbox.push(OutgoingAction::ReconfigureSurface);
        }
    }

    /// Configure this in-process OSK instance for Lockscreen / Greeter password entry:
    /// locked to English ASCII (`Lang::En`), no Pinyin preedit, no clipboard/emoji panels, docked/split only.
    pub fn configure_password_mode(&mut self, enter_label: &'static str) {
        self.stop_voice_input();
        self.lock_english = true;
        self.direct_text_sink = true;
        self.fcitx_online = false;
        self.enter_label = Some(enter_label);
        if self.prefs.mode == KbMode::Float {
            self.prefs.mode = KbMode::Dock;
        }
        self.lang = Lang::En;
        self.layout = KbLayout::Main;
        self.panel = PanelKind::None;
        self.shift = 0;
        self.shift_held = 0;
        self.internal_pinyin.clear();
        self.preedit.clear();
        self.candidates.clear();
        self.side_cand_page = 0;
        self.rebuild_geometry();
        self.outbox.clear();
    }

    pub fn split_glass_active(&self) -> bool {
        self.prefs.mode == KbMode::Split && self.layout == KbLayout::Main && self.panel == PanelKind::None
    }

    pub fn current_slide_offset(&self) -> f32 {
        self.slide_y.pos + self.pull_y
    }

    pub fn rebuild_geometry(&mut self) {
        self.metrics = KbMetrics::compute(self.prefs.mode, self.prefs.hadj, self.screen_w, self.screen_h);
        self.cand_rects.clear();
        if self.panel == PanelKind::Candidates && self.candidate_owner(false) != CandidateOwner::Keyboard {
            self.panel = PanelKind::None;
        }
        self.keys = build_keys(self.prefs.mode, self.layout, self.lang, &self.metrics);
        self.gestures.clear();
        self.shift_held = 0;
        self.touch_pts.clear();
        self.pinch_start_dist = None;
        self.bubbles.clear();
        self.alts = None;
        self.clear_pill = None;
        self.cursor_mode = false;
    }

    pub fn set_screen_size(&mut self, w: u32, h: u32) {
        if w > 0 && h > 0 && (self.screen_w != w || self.screen_h != h) {
            self.screen_w = w;
            self.screen_h = h;
            self.rebuild_geometry();
            if !self.shown {
                self.slide_y.snap(self.metrics.kb_h + 40.0);
            }
        }
    }

    pub fn show(&mut self, forced: bool) {
        if forced {
            self.forced_open = true;
        }
        self.pull_y = 0.0;
        let now = Instant::now();
        if !self.shown {
            self.shown = true;
            self.slide_y.set_target(0.0);
            self.last_enter_osk_at = Some(now);
            self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::EnterOnScreenMode));
            self.outbox.push(OutgoingAction::ReconfigureSurface);
        } else {
            self.slide_y.set_target(0.0);
            if self
                .last_enter_osk_at
                .map_or(true, |t| now.saturating_duration_since(t) >= Duration::from_millis(120))
            {
                self.last_enter_osk_at = Some(now);
                self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::EnterOnScreenMode));
            }
        }
    }

    pub fn hide(&mut self, notify_fcitx: bool) {
        if !self.shown {
            return;
        }
        self.last_enter_osk_at = None;
        if notify_fcitx {
            if self.composing() {
                self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::ClearComposition));
            }
            self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::RequestHide));
        }
        self.stop_voice_input();
        self.shown = false;
        self.forced_open = false;
        self.panel = PanelKind::None;
        // Always clear composition state even when `notify_fcitx == false` (focus-out `HideRequested`)
        // so stale `preedit`/`candidates` never trap `KbMode::Side` `1..0` (`sd1..sd0`), `Space`, or `BackSpace`!
        self.internal_pinyin.clear();
        self.preedit.clear();
        self.candidates.clear();
        self.cand_rects.clear();
        self.has_prev = false;
        self.has_next = false;
        self.cand_cursor = 0;
        self.cand_scroll_x = 0.0;
        self.side_cand_page = 0;
        self.gestures.clear();
        self.shift_held = 0;
        self.touch_pts.clear();
        self.pinch_start_dist = None;
        self.bubbles.clear();
        self.alts = None;
        self.clear_pill = None;
        self.cursor_mode = false;
        self.pull_y = 0.0;
        self.slide_y.set_target(self.metrics.kb_h + 40.0);
        // Immediately drop `exclusive_zone` to `0` while still mapped so Niri restores the
        // bottom working_area right away when dismissing via the OSK collapse button or pull-down!
        self.outbox.push(OutgoingAction::ReconfigureSurface);
    }

    pub fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_millis(1250)));
    }

    pub fn push_clipboard(&mut self, item: String) {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return;
        }
        self.clipboard.retain(|x| x != &item);
        self.clipboard.insert(0, item);
        if self.clipboard.len() > 100 {
            self.clipboard.truncate(100);
        }
    }

    /// Periodic tick (144Hz while animating or holding a key). Returns `(needs_redraw, needs_next_frame)`.
    pub fn tick(&mut self, dt: f32) -> (bool, bool) {
        let mut redraw = self.poll_asr();
        let was_anim = self.slide_y.is_animating();
        let still_anim = self.slide_y.step(dt);
        if was_anim || still_anim {
            redraw = true;
            if !self.shown && !still_anim {
                self.outbox.push(OutgoingAction::UnmapSurface);
            }
        }

        let now = Instant::now();
        if let Some((_, exp)) = &self.toast {
            if now >= *exp {
                self.toast = None;
                redraw = true;
            }
        }
        if let Some((_, _, _, t0)) = self.glow {
            if now.duration_since(t0) > Duration::from_millis(180) {
                self.glow = None;
                redraw = true;
            } else {
                redraw = true;
            }
        }

        // Check long-press timers (400ms alternates, 400ms delete repeat, 450ms edit trackpad select)
        let u = self.metrics.u;
        let mut pending_cmds: Vec<(usize, bool)> = Vec::new(); // (type, clear)
        let mut open_alts_for: Option<(usize, f32)> = None;
        let mut trigger_toast: Option<&'static str> = None;

        for g in self.gestures.values_mut() {
            match g {
                ActiveGesture::Key(kt) => {
                    let Some(kd) = self.keys.get(kt.key_idx) else { continue };
                    let elapsed_ms = now.duration_since(kt.t0).as_millis();
                    if kd.kind == KeyKind::Char && !kt.done && !kt.moved_far && !kt.flick && !kt.alts_open && elapsed_ms >= 400 {
                        kt.alts_open = true;
                        open_alts_for = Some((kt.key_idx, kt.px));
                        redraw = true;
                    } else if kd.kind == KeyKind::Del && !kt.del_repeating && elapsed_ms >= 400 {
                        kt.del_repeating = true;
                        kt.del_last_rep = now;
                        kt.del_rep_count = 1;
                        pending_cmds.push((1, false));
                        redraw = true;
                    } else if kd.kind == KeyKind::Del && kt.del_repeating && !kt.del_clear_hot {
                        let interval_ms = if kt.del_rep_count > 10 { 38 } else { 72 };
                        if now.duration_since(kt.del_last_rep).as_millis() >= interval_ms {
                            kt.del_last_rep = now;
                            kt.del_rep_count += 1;
                            pending_cmds.push((1, false));
                        }
                    }
                }
                ActiveGesture::EditTrackpad {
                    t0,
                    moved,
                    drag_select,
                    ..
                } => {
                    if !*moved && !*drag_select && now.duration_since(*t0).as_millis() >= 450 {
                        *drag_select = true;
                        trigger_toast = Some("拖动选取文本");
                        redraw = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((kidx, px)) = open_alts_for {
            self.bubbles.clear();
            let kd = &self.keys[kidx];
            let items = alternates_for(kd.k, self.lang.is_cjk());
            if !items.is_empty() {
                self.haptics.pulse_at_x(self.screen_x_for(px), self.screen_w as f32, HapticKind::Heavy);
                let mut popup = AltsPopup {
                    key_rect: kd.rect,
                    items,
                    sel: 0,
                };
                Self::update_alts_sel(&mut popup, px, u, self.metrics.kb_w);
                self.alts = Some(popup);
            }
        }
        for (kind, _) in pending_cmds {
            if kind == 1 {
                self.haptics.pulse_at_x(self.screen_w as f32 * 0.90, self.screen_w as f32, HapticKind::Repeat);
                self.do_delete();
                let del_rect = self
                    .keys
                    .iter()
                    .find(|k| k.kind == KeyKind::Del)
                    .map(|k| k.rect)
                    .unwrap_or_default();
                let pw = 210.0 * u;
                let ph = 54.0 * u;
                let px = (del_rect.x + del_rect.w - pw).clamp(8.0 * u, self.metrics.kb_w - pw - 8.0 * u);
                let py = (del_rect.y - ph - 10.0 * u).max(4.0 * u);
                if self.clear_pill.is_none() {
                    self.clear_pill = Some((RectF::new(px, py, pw, ph), false));
                }
            }
        }
        if let Some(msg) = trigger_toast {
            self.show_toast(msg);
        }

        let any_hold = self.gestures.values().any(|g| {
            matches!(
                g,
                ActiveGesture::Key(_) | ActiveGesture::EditTrackpad { .. }
            )
        });
        let needs_frame = still_anim || any_hold || self.glow.is_some() || self.toast.is_some();
        (redraw, needs_frame)
    }

    pub fn is_animating(&self) -> bool {
        let any_hold = self.gestures.values().any(|g| {
            matches!(
                g,
                ActiveGesture::Key(_) | ActiveGesture::EditTrackpad { .. }
            )
        });
        self.slide_y.is_animating() || any_hold || self.glow.is_some() || self.toast.is_some()
    }

    pub fn is_key_down(&self, idx: usize) -> bool {
        self.gestures.values().any(|g| match g {
            ActiveGesture::Key(kt) => kt.key_idx == idx && !kt.done,
            _ => false,
        })
    }

    /// Honor Shift / Caps Lock (`self.shift > 0 || self.shift_held > 0`) in ALL language modes
    /// including Chinese (`Lang::Zh`), fixing Caps Lock / Shift uppercase entry during Chinese IME.
    pub fn cap_of(&self, k: &str) -> String {
        if self.shift > 0 || self.shift_held > 0 {
            k.to_ascii_uppercase()
        } else {
            k.to_string()
        }
    }

    /// Keycap glyph shown on the keyboard face: uppercase in Chinese/Japanese mode (`Q W E R T`)
    /// and whenever Shift is active, matching Y700 ZUI OSK (`index.html` `up = KS.lang === 'zh' || KS.shift > 0`).
    pub fn display_cap_of(&self, k: &str) -> String {
        if self.lang.is_cjk() || self.shift > 0 || self.shift_held > 0 {
            k.to_ascii_uppercase()
        } else {
            k.to_string()
        }
    }

    fn screen_x_for(&self, bx: f32) -> f32 {
        if self.prefs.mode == KbMode::Float {
            self.prefs.float_x as f32 + self.metrics.fpad + bx
        } else if self.is_side_active() {
            (self.screen_w as f32 - self.metrics.kb_w).max(0.0) + bx
        } else {
            self.metrics.fpad + bx
        }
    }

    fn use_internal_ime(&self) -> bool {
        self.direct_text_sink || !self.fcitx_online || !self.fcitx_ic_focused
    }

    /// Update live `fcitx5` `InputContext` focus state. Returns `true` if UI redraw is needed.
    pub fn set_fcitx_ic_focused(&mut self, focused: bool) -> bool {
        if self.fcitx_ic_focused == focused {
            return false;
        }
        self.fcitx_ic_focused = focused;
        if focused && !self.internal_pinyin.is_empty() {
            self.internal_pinyin.clear();
            self.refresh_internal_pinyin();
            return true;
        }
        false
    }

    /// When a `TypeKey` bounced back from `fcitx.rs` because `HasFocus() == false`, feed it into
    /// offline Chinese Pinyin if applicable so even the first letter starts composing instead of dropping!
    pub fn try_consume_unfocused_fallback_key(&mut self, key_name: &str) -> bool {
        self.fcitx_ic_focused = false;
        if self.lang != Lang::Zh || self.lock_english {
            return false;
        }
        if key_name.len() == 1 && key_name.as_bytes()[0].is_ascii_lowercase() {
            self.internal_pinyin.push_str(key_name);
            self.refresh_internal_pinyin();
            return true;
        }
        if !self.internal_pinyin.is_empty() {
            match key_name {
                "space" => {
                    self.select_candidate_idx(0);
                    return true;
                }
                "Return" => {
                    let raw = std::mem::take(&mut self.internal_pinyin);
                    self.refresh_internal_pinyin();
                    self.emit_committed_str(&raw);
                    return true;
                }
                "BackSpace" => {
                    self.internal_pinyin.pop();
                    self.refresh_internal_pinyin();
                    return true;
                }
                "apostrophe" => {
                    self.internal_pinyin.push('\'');
                    self.refresh_internal_pinyin();
                    return true;
                }
                _ => {
                    self.select_candidate_idx(0);
                    return false;
                }
            }
        }
        false
    }

    fn refresh_internal_pinyin(&mut self) {
        self.side_cand_page = 0;
        if self.internal_pinyin.is_empty() {
            self.preedit.clear();
            self.candidates.clear();
            self.cand_cursor = 0;
            self.cand_scroll_x = 0.0;
            if self.panel == PanelKind::Candidates {
                self.panel = PanelKind::None;
            }
        } else {
            let (pre, cands) = lookup_pinyin_candidates(&self.internal_pinyin);
            self.preedit = pre;
            self.candidates = cands;
            self.cand_cursor = 0;
            self.cand_scroll_x = 0.0;
        }
    }

    fn emit_committed_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if self.direct_text_sink {
            self.outbox.push(OutgoingAction::DirectText(s.to_string()));
        } else {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::CommitString(s.to_string())));
        }
    }

    pub fn select_candidate_idx(&mut self, idx: usize) {
        self.side_cand_page = 0;
        if self.use_internal_ime() && !self.internal_pinyin.is_empty() {
            if let Some(chosen) = self.candidates.get(idx).cloned() {
                self.internal_pinyin.clear();
                self.refresh_internal_pinyin();
                self.panel = PanelKind::None;
                self.emit_committed_str(&chosen);
            }
        } else {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::SelectCandidate(idx as i32)));
        }
    }

    // ---------------- Touch Input Dispatch ----------------

    pub fn on_touch_down(&mut self, slot: i32, surf_x: f32, surf_y: f32) -> bool {
        let bx = surf_x - self.metrics.fpad;
        let by = surf_y - self.metrics.fpad - self.current_slide_offset();
        let u = self.metrics.u;

        if bx < 0.0 || bx > self.metrics.kb_w || by < 0.0 || by > self.metrics.kb_h {
            return false;
        }

        // In Split mode, the transparent center gap (`half_w .. kb_w - half_w` below `band_h`)
        // must pass touches through cleanly without capturing the slot!
        if by >= self.metrics.band_h && self.split_glass_active() {
            let half_w = (self.metrics.kb_w * self.metrics.split_half_frac).ceil();
            if bx > half_w && bx < self.metrics.kb_w - half_w {
                return false;
            }
        }

        self.touch_pts.insert(slot, (surf_x, surf_y));
        if self.touch_pts.len() == 2 {
            let mut it = self.touch_pts.values();
            if let (Some(&p0), Some(&p1)) = (it.next(), it.next()) {
                let d0 = (p0.0 - p1.0).hypot(p0.1 - p1.1);
                if d0 > 70.0 * u {
                    self.pinch_start_dist = Some(d0);
                }
            }
        }

        // Floating mode bottom drag bar (`kb_h - bot_h .. kb_h`)
        if self.prefs.mode == KbMode::Float && by >= self.metrics.kb_h - self.metrics.bot_h - 6.0 * u {
            self.gestures.insert(
                slot,
                ActiveGesture::FloatDrag {
                    start_sx: surf_x,
                    start_sy: surf_y,
                },
            );
            return true;
        }

        // Sub-panel active?
        if self.panel != PanelKind::None {
            let _ = self.on_panel_touch_down(slot, bx, by);
            return true;
        }

        // Top band (`0 .. band_h`)
        if by < self.metrics.band_h {
            let _ = self.on_band_touch_down(slot, bx, by);
            return true;
        }

        // Key grid (`band_h .. band_h + key_h`): exact hit first, else snap within `7.0 * u` key gutter,
        // and always swallow touches inside the keyboard's glass body so embedded OSK never leaks taps
        // into underlying Console scrim / widgets!
        if let Some(kidx) = self.keys.iter().position(|k| k.rect.contains(bx, by)) {
            self.begin_key_touch(slot, kidx, bx, by);
            return true;
        }
        let max_gutter_d2 = (7.0 * u) * (7.0 * u);
        let mut best: Option<(usize, f32)> = None;
        for (idx, k) in self.keys.iter().enumerate() {
            let cx = bx.clamp(k.rect.x, k.rect.x + k.rect.w);
            let cy = by.clamp(k.rect.y, k.rect.y + k.rect.h);
            let d2 = (bx - cx) * (bx - cx) + (by - cy) * (by - cy);
            if d2 <= max_gutter_d2 && best.is_none_or(|(_, bd2)| d2 < bd2) {
                best = Some((idx, d2));
            }
        }
        if let Some((kidx, _)) = best {
            self.begin_key_touch(slot, kidx, bx, by);
        }
        true
    }

    pub fn on_touch_motion(&mut self, slot: i32, surf_x: f32, surf_y: f32) -> bool {
        let bx = surf_x - self.metrics.fpad;
        let by = surf_y - self.metrics.fpad - self.slide_y.pos;
        let u = self.metrics.u;

        // Two-finger pinch-in (`Dock/Split -> Float`) & spread (`Float -> Dock`) gesture!
        if self.touch_pts.contains_key(&slot) {
            self.touch_pts.insert(slot, (surf_x, surf_y));
            if self.touch_pts.len() == 2 {
                if let Some(d0) = self.pinch_start_dist {
                    let mut it = self.touch_pts.values();
                    if let (Some(&p0), Some(&p1)) = (it.next(), it.next()) {
                        let d = (p0.0 - p1.0).hypot(p0.1 - p1.1);
                        let thresh = 92.0 * u;
                        if !self.lock_english && self.prefs.mode != KbMode::Float && d < d0 - thresh {
                            self.pinch_start_dist = None;
                            self.touch_pts.clear();
                            self.haptics.pulse_at_x(self.screen_w as f32 * 0.5, self.screen_w as f32, HapticKind::Heavy);
                            self.set_mode(KbMode::Float);
                            self.show_toast("已捏合切换悬浮键盘");
                            return true;
                        } else if self.prefs.mode == KbMode::Float && d > d0 + thresh {
                            self.pinch_start_dist = None;
                            self.touch_pts.clear();
                            self.haptics.pulse_at_x(self.screen_w as f32 * 0.5, self.screen_w as f32, HapticKind::Heavy);
                            self.set_mode(KbMode::Dock);
                            self.show_toast("已张开恢复停靠键盘");
                            return true;
                        }
                    }
                }
            }
        }

        let Some(mut g) = self.gestures.remove(&slot) else {
            return false;
        };
        let mut redraw = false;
        let reinsert = true;

        match &mut g {
            ActiveGesture::FloatDrag { start_sx, start_sy } => {
                let dx = (surf_x - *start_sx).round() as i32;
                let dy = (surf_y - *start_sy).round() as i32;
                if dx.abs() >= 2 || dy.abs() >= 2 {
                    self.prefs.float_x = (self.prefs.float_x + dx)
                        .clamp(0, (self.screen_w as i32 - self.metrics.surf_w as i32).max(0));
                    self.prefs.float_y = (self.prefs.float_y + dy)
                        .clamp(0, (self.screen_h as i32 - self.metrics.surf_h as i32).max(0));
                    self.outbox.push(OutgoingAction::ReconfigureSurface);
                }
            }
            ActiveGesture::BandPull {
                x0,
                y0,
                cand_scroll_x0,
                mode,
                tapped_cand,
                tapped_tool,
            } => {
                let dx = bx - *x0;
                let dy = by - *y0;
                if *mode == BandGestureMode::Undecided && dx.hypot(dy) > 10.0 * u {
                    *tapped_cand = None;
                    *tapped_tool = None;
                    if self.uses_top_band_candidates() && dx.abs() > dy.abs() {
                        *mode = BandGestureMode::ScrollCands;
                    } else if (dy > 0.0 || (self.is_side_active() && dx > 0.0))
                        && self.prefs.mode != KbMode::Float
                    {
                        *mode = BandGestureMode::PullHide;
                    }
                }
                match *mode {
                    BandGestureMode::ScrollCands => {
                        let max_scroll = (self.cand_content_w - (self.metrics.kb_w - 72.0 * u)).max(0.0);
                        self.cand_scroll_x = (*cand_scroll_x0 - dx).clamp(0.0, max_scroll);
                        redraw = true;
                    }
                    BandGestureMode::PullHide => {
                        let pull = if self.is_side_active() { dy.max(dx) } else { dy };
                        if pull >= 70.0 * u {
                            self.pull_y = 0.0;
                            self.hide(true);
                            return true;
                        }
                        self.pull_y = (pull.max(0.0)).min(140.0 * u) * 0.6;
                        redraw = true;
                    }
                    BandGestureMode::Undecided => {}
                }
            }
            ActiveGesture::EditTrackpad {
                lx,
                ly,
                moved,
                drag_select,
                ..
            } => {
                self.edit_pad_dot = Some((bx, by));
                let step = 18.0 * u;
                if (bx - *lx).abs() > 6.0 * u || (by - *ly).abs() > 6.0 * u {
                    *moved = true;
                }
                let sel_mods = if *drag_select || self.edit_selecting { 1u32 } else { 0u32 };
                while (bx - *lx).abs() >= step {
                    let right = bx > *lx;
                    if let Some(ev) = lookup_evdev_code(if right { "Right" } else { "Left" }) {
                        self.outbox.push(OutgoingAction::VkCombo {
                            evdev_code: ev,
                            mods: sel_mods,
                        });
                    }
                    *lx += if right { step } else { -step };
                }
                while (by - *ly).abs() >= step * 1.8 {
                    let down = by > *ly;
                    if let Some(ev) = lookup_evdev_code(if down { "Down" } else { "Up" }) {
                        self.outbox.push(OutgoingAction::VkCombo {
                            evdev_code: ev,
                            mods: sel_mods,
                        });
                    }
                    *ly += if down { step * 1.8 } else { -step * 1.8 };
                }
                redraw = true;
            }
            ActiveGesture::FeedbackSlider { track } => {
                let frac = ((bx - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
                let new_v = (frac * 10.0).round() as u8;
                if new_v != self.prefs.vol {
                    self.prefs.vol = new_v;
                    self.prefs.sound_on = new_v > 0;
                    self.sound.set_volume(new_v);
                    self.sound.play(ClickKind::Char);
                    if !self.lock_english {
                        self.prefs.save();
                    }
                    redraw = true;
                }
            }
            ActiveGesture::PanelScroll {
                y0,
                scroll0,
                moved,
                ..
            } => {
                let dy = by - *y0;
                if dy.abs() > 10.0 * u {
                    *moved = true;
                }
                if *moved {
                    self.panel_scroll_y = (*scroll0 - dy).max(0.0);
                    redraw = true;
                }
            }
            ActiveGesture::Key(kt) => {
                let jump_dist = 48.0 * u;
                let step_jump = (bx - kt.px).hypot(by - kt.py);
                if !kt.done && !kt.alts_open && !kt.del_repeating && !kt.cursor_mode && step_jump >= jump_dist {
                    if let Some(new_idx) = self.keys.iter().position(|k| k.rect.contains(bx, by)) {
                        if new_idx != kt.key_idx {
                            let mut finished = kt.clone();
                            finished.flick = false;
                            self.finish_key_touch(slot, &finished);
                            self.begin_key_touch(slot, new_idx, bx, by);
                            return true;
                        }
                    }
                }

                let dx = bx - kt.x0;
                let dy = by - kt.y0;
                kt.px = bx;
                kt.py = by;
                if !kt.moved_far && dx.hypot(dy) > 16.0 * u {
                    kt.moved_far = true;
                }
                let kind = self.keys[kt.key_idx].kind;
                let key_k = self.keys[kt.key_idx].k;
                let key_rect = self.keys[kt.key_idx].rect;

                match kind {
                    KeyKind::Char if !kt.done => {
                        if kt.alts_open {
                            if let Some(popup) = &mut self.alts {
                                Self::update_alts_sel(popup, bx, u, self.metrics.kb_w);
                            }
                            redraw = true;
                        } else if self.prefs.flick {
                            if let Some(hint) = hint_for(key_k, self.lang.is_cjk()) {
                                let flick_dy = 24.0 * u;
                                let half_w = key_rect.w * 0.65;
                                if !kt.flick && dy <= -flick_dy && dx.abs() <= half_w {
                                    kt.flick = true;
                                    let sub = self.display_cap_of(key_k);
                                    self.set_bubble(slot, key_rect, hint.to_string(), sub);
                                    redraw = true;
                                } else if kt.flick && (dy > -flick_dy * 0.55 || dx.abs() > half_w) {
                                    kt.flick = false;
                                    let main = self.display_cap_of(key_k);
                                    self.set_bubble(slot, key_rect, main, String::new());
                                    redraw = true;
                                }
                            }
                        }
                    }
                    KeyKind::Space => {
                        if kt.cursor_mode {
                            let step = 14.0 * u;
                            while (bx - kt.cursor_last_x).abs() >= step {
                                let right = bx > kt.cursor_last_x;
                                self.haptics.pulse_at_x(self.screen_x_for(bx), self.screen_w as f32, HapticKind::Repeat);
                                if let Some(ev) = lookup_evdev_code(if right { "Right" } else { "Left" }) {
                                    self.outbox.push(OutgoingAction::VkCombo { evdev_code: ev, mods: 0 });
                                }
                                kt.cursor_last_x += if right { step } else { -step };
                            }
                        } else if self.prefs.cursor_swipe && dx.abs() >= 26.0 * u {
                            kt.cursor_mode = true;
                            kt.cursor_last_x = bx;
                            self.cursor_mode = true;
                            self.haptics.pulse_at_x(self.screen_x_for(bx), self.screen_w as f32, HapticKind::Tool);
                            redraw = true;
                        }
                    }
                    KeyKind::Del => {
                        if dy <= -24.0 * u && !kt.del_repeating {
                            kt.del_repeating = true;
                            kt.del_last_rep = Instant::now();
                            let pw = 210.0 * u;
                            let ph = 54.0 * u;
                            let px = (key_rect.x + key_rect.w - pw).clamp(8.0 * u, self.metrics.kb_w - pw - 8.0 * u);
                            let py = (key_rect.y - ph - 10.0 * u).max(4.0 * u);
                            self.clear_pill = Some((RectF::new(px, py, pw, ph), false));
                            redraw = true;
                        }
                        if let Some((pill_r, ref mut hot)) = self.clear_pill {
                            let now_hot = pill_r.inset(-10.0 * u, -10.0 * u).contains(bx, by);
                            if now_hot != *hot {
                                *hot = now_hot;
                                kt.del_clear_hot = now_hot;
                                redraw = true;
                            }
                        }
                    }
                    KeyKind::List => {
                        if !kt.num_list_scrolling && dy.abs() > 8.0 * u {
                            kt.num_list_scrolling = true;
                            kt.num_list_idx = None;
                            self.num_list_hot = None;
                        }
                        if kt.num_list_scrolling {
                            let item_h = 52.0 * u * self.metrics.fs;
                            let max_s = ((NUM_LIST.len() as f32) * item_h - key_rect.h + 12.0 * u).max(0.0);
                            self.num_list_scroll_y = (kt.num_list_scroll_y0 - dy).clamp(0.0, max_s);
                            redraw = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if reinsert {
            self.gestures.insert(slot, g);
        }
        redraw
    }

    pub fn on_touch_up(&mut self, slot: i32) -> bool {
        self.touch_pts.remove(&slot);
        if self.touch_pts.len() < 2 {
            self.pinch_start_dist = None;
        }
        let Some(g) = self.gestures.remove(&slot) else {
            return false;
        };
        match g {
            ActiveGesture::FloatDrag { .. } => {
                self.prefs.save();
                true
            }
            ActiveGesture::BandPull {
                mode,
                tapped_cand,
                tapped_tool,
                x0,
                ..
            } => {
                self.pull_y = 0.0;
                if mode == BandGestureMode::Undecided {
                    if let Some(idx) = tapped_cand {
                        self.sound.play(ClickKind::Char);
                        self.haptics.pulse_at_x(self.screen_x_for(x0), self.screen_w as f32, HapticKind::Char);
                        self.select_candidate_idx(idx);
                    } else if let Some(tool) = tapped_tool {
                        self.haptics.pulse_at_x(self.screen_x_for(x0), self.screen_w as f32, HapticKind::Tool);
                        self.activate_toolbar_btn(tool);
                    }
                }
                true
            }
            ActiveGesture::EditTrackpad { .. } => {
                self.edit_pad_dot = None;
                true
            }
            ActiveGesture::FeedbackSlider { .. } => true,
            ActiveGesture::PanelScroll {
                moved,
                tap_pos: (tx, ty),
                ..
            } => {
                if !moved {
                    self.handle_panel_tap(tx, ty);
                }
                true
            }
            ActiveGesture::Key(kt) => {
                self.finish_key_touch(slot, &kt);
                true
            }
        }
    }

    pub fn on_touch_cancel(&mut self) -> bool {
        self.touch_pts.clear();
        self.pinch_start_dist = None;
        self.gestures.clear();
        self.bubbles.clear();
        self.alts = None;
        self.clear_pill = None;
        self.cursor_mode = false;
        self.pull_y = 0.0;
        self.shift_held = 0;
        true
    }

    // ---------------- Key Press / Release Helpers ----------------

    fn begin_key_touch(&mut self, slot: i32, kidx: usize, bx: f32, by: f32) {
        let kind = self.keys[kidx].kind;
        let key_k = self.keys[kidx].k;
        let key_rect = self.keys[kidx].rect;

        // Two-thumb rollover: commit any pending earlier letter immediately
        let acts_as_shift =
            kind == KeyKind::Shift || (kind == KeyKind::Sep && !self.composing());
        self.commit_pending_letters(acts_as_shift);

        let (click, hap) = match kind {
            KeyKind::Space => (ClickKind::Space, HapticKind::Space),
            KeyKind::Del => (ClickKind::Del, HapticKind::Del),
            KeyKind::Enter => (ClickKind::Enter, HapticKind::Enter),
            _ => (ClickKind::Char, HapticKind::Char),
        };
        self.sound.play(click);
        self.haptics.pulse_at_x(self.screen_x_for(bx), self.screen_w as f32, hap);

        if self.prefs.tap_glow {
            self.glow = Some((kidx, bx, by, Instant::now()));
        }

        let mut num_list_idx = None;
        match kind {
            KeyKind::Char => {
                if self.prefs.bubble {
                    let main = self.display_cap_of(key_k);
                    self.set_bubble(slot, key_rect, main, String::new());
                }
            }
            KeyKind::Del => {
                self.do_delete();
            }
            KeyKind::Shift => {
                self.shift_held = self.shift_held.saturating_add(1);
                self.shift_was_once = self.shift == 1;
                self.shift_used = false;
            }
            KeyKind::Sep if !self.composing() => {
                self.shift_held = self.shift_held.saturating_add(1);
                self.shift_was_once = self.shift == 1;
                self.shift_used = false;
            }
            KeyKind::List => {
                let u = self.metrics.u;
                let item_h = 52.0 * u * self.metrics.fs;
                let rel_y = by - key_rect.y - 6.0 * u + self.num_list_scroll_y;
                let idx = (rel_y / item_h).floor() as isize;
                if idx >= 0 && (idx as usize) < NUM_LIST.len() {
                    num_list_idx = Some(idx as usize);
                    self.num_list_hot = num_list_idx;
                }
            }
            _ => {}
        }

        self.gestures.insert(
            slot,
            ActiveGesture::Key(KeyTouch {
                key_idx: kidx,
                x0: bx,
                y0: by,
                px: bx,
                py: by,
                t0: Instant::now(),
                done: false,
                flick: false,
                alts_open: false,
                cursor_mode: false,
                cursor_last_x: bx,
                del_repeating: false,
                del_last_rep: Instant::now(),
                del_rep_count: 0,
                del_clear_hot: false,
                moved_far: false,
                num_list_idx,
                num_list_scroll_y0: self.num_list_scroll_y,
                num_list_scrolling: false,
            }),
        );
    }

    fn commit_pending_letters(&mut self, incoming_is_shift: bool) {
        let now = Instant::now();
        let mut to_commit: Vec<(i32, usize, bool)> = Vec::new();
        for (&s_id, g) in &mut self.gestures {
            if let ActiveGesture::Key(kt) = g {
                if kt.done || kt.alts_open {
                    continue;
                }
                let kd = &self.keys[kt.key_idx];
                if kd.kind != KeyKind::Char {
                    continue;
                }
                if incoming_is_shift && self.shift == 0 && now.duration_since(kt.t0).as_millis() <= 100 {
                    continue;
                }
                kt.done = true;
                to_commit.push((s_id, kt.key_idx, kt.flick));
            }
        }
        for (s_id, kidx, flick) in to_commit {
            self.bubbles.remove(&s_id);
            let k = self.keys[kidx].k;
            if flick {
                if let Some(h) = hint_for(k, self.lang.is_cjk()) {
                    self.type_text(h);
                    continue;
                }
            }
            self.type_letter(k);
        }
    }

    fn finish_key_touch(&mut self, slot: i32, kt: &KeyTouch) {
        self.bubbles.remove(&slot);
        let Some(kd) = self.keys.get(kt.key_idx).cloned() else {
            return;
        };
        match kd.kind {
            KeyKind::Char => {
                if kt.alts_open {
                    if let Some(popup) = self.alts.take() {
                        if let Some(picked) = popup.items.get(popup.sel) {
                            self.type_alternate(picked);
                        }
                    }
                } else if !kt.done {
                    if kt.flick {
                        if let Some(h) = hint_for(kd.k, self.lang.is_cjk()) {
                            self.type_text(h);
                        } else {
                            self.type_letter(kd.k);
                        }
                    } else {
                        self.type_letter(kd.k);
                    }
                }
            }
            KeyKind::Punct => {
                self.type_text(kd.ch);
            }
            KeyKind::Digit => {
                if let Some(role) = self.side_digit_slot_role(kd.id) {
                    match role {
                        SideDigitRole::Candidate { global_idx, .. } => {
                            self.select_candidate_idx(global_idx);
                        }
                        SideDigitRole::PagePrev { enabled } => {
                            if enabled {
                                self.step_side_cand_page(false);
                            }
                        }
                        SideDigitRole::PageNext { enabled } => {
                            if enabled {
                                self.step_side_cand_page(true);
                            }
                        }
                        SideDigitRole::InactiveSlot(_) => {}
                    }
                } else {
                    self.type_text(kd.ch);
                }
            }
            KeyKind::List => {
                self.num_list_hot = None;
                if !kt.num_list_scrolling {
                    if let Some(i) = kt.num_list_idx {
                        if let Some(&sym) = NUM_LIST.get(i) {
                            self.type_text(sym);
                        }
                    }
                }
            }
            KeyKind::Space => {
                if kt.cursor_mode {
                    self.cursor_mode = false;
                } else if self.is_side_active()
                    && !self.candidates.is_empty()
                    && self.side_cand_page > 0
                {
                    let (start, _, _, _) = self.side_cand_window();
                    self.select_candidate_idx(start);
                } else if self.use_internal_ime() {
                    if !self.internal_pinyin.is_empty() {
                        self.select_candidate_idx(0);
                    } else {
                        self.emit_committed_str(" ");
                    }
                } else {
                    self.outbox
                        .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey("space".into())));
                }
            }
            KeyKind::Del => {
                if kt.del_clear_hot {
                    self.clear_all();
                }
                self.clear_pill = None;
            }
            KeyKind::Enter => {
                if self.use_internal_ime() && !self.internal_pinyin.is_empty() {
                    let raw = std::mem::take(&mut self.internal_pinyin);
                    self.refresh_internal_pinyin();
                    self.emit_committed_str(&raw);
                } else {
                    self.emit_enter_key();
                }
            }
            KeyKind::Sep if self.composing() => {
                if self.use_internal_ime() && !self.internal_pinyin.is_empty() {
                    self.internal_pinyin.push('\'');
                    self.refresh_internal_pinyin();
                } else {
                    self.outbox
                        .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey("apostrophe".into())));
                }
            }
            KeyKind::Shift | KeyKind::Sep => {
                self.commit_pending_letters(false);
                self.shift_held = self.shift_held.saturating_sub(1);
                let now = Instant::now();
                if self.shift_used {
                    if self.shift == 1 {
                        self.shift = 0;
                    }
                } else if self.shift == 2 {
                    self.shift = 0;
                } else if self
                    .last_shift_tap
                    .is_some_and(|t| now.duration_since(t).as_millis() <= 400)
                {
                    self.shift = 2;
                    self.last_shift_tap = None;
                } else if self.shift_was_once {
                    self.shift = 0;
                    self.last_shift_tap = Some(now);
                } else {
                    self.shift = 1;
                    self.last_shift_tap = Some(now);
                }
            }
            KeyKind::Lang => {
                let next = self.lang.next();
                self.set_lang(next);
            }
            KeyKind::Sym => {
                self.sym_cat = if self.lang.is_cjk() { 0 } else { 1 };
                self.open_panel(PanelKind::Symbols);
            }
            KeyKind::Num => {
                self.layout = KbLayout::Num;
                self.rebuild_geometry();
            }
            KeyKind::Back => {
                self.layout = KbLayout::Main;
                self.rebuild_geometry();
            }
        }
    }

    fn type_letter(&mut self, k: &str) {
        let was_shifted = self.shift > 0 || self.shift_held > 0;
        let ch = self.cap_of(k);
        if self.shift_held > 0 {
            self.shift_used = true;
        } else if self.shift == 1 {
            self.shift = 0;
            self.last_shift_tap = None;
        }
        // Only bypass live `fcitx5` when `direct_text_sink` is active, `fcitx5` is offline,
        // or an offline `internal_pinyin` buffer is already mid-composition.
        // Never trap `KbMode::Side` permanently in `fcitx_ic_focused == false` after a transient
        // window resize on ZUI (`zwp_text_input_v3 -> zui-wm -> BridgeIME`)!
        let force_offline =
            self.direct_text_sink || !self.fcitx_online || !self.internal_pinyin.is_empty();
        if force_offline {
            if self.lang == Lang::Zh
                && ch.len() == 1
                && ch.as_bytes()[0].is_ascii_lowercase()
                && !was_shifted
            {
                self.internal_pinyin.push_str(&ch);
                self.refresh_internal_pinyin();
                return;
            }
            if !self.internal_pinyin.is_empty() {
                self.select_candidate_idx(0);
            }
            self.emit_committed_str(&ch);
            return;
        }
        self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::TypeKey(ch)));
    }

    fn type_alternate(&mut self, s: &str) {
        if !self.use_internal_ime() && s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic() {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey(s.to_string())));
        } else {
            self.type_text(s);
        }
    }

    pub fn type_text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if self.use_internal_ime() {
            if !self.internal_pinyin.is_empty() {
                self.select_candidate_idx(0);
            }
            self.emit_committed_str(s);
            return;
        }
        let mapped = match s {
            " " => Some("space"),
            "," => if !self.lang.is_cjk() { Some("comma") } else { None },
            "." => if !self.lang.is_cjk() { Some("period") } else { None },
            "/" => if !self.composing() && !self.lang.is_cjk() { Some("slash") } else { None },
            "-" => if !self.composing() && !self.lang.is_cjk() { Some("minus") } else { None },
            "@" => if !self.composing() && !self.lang.is_cjk() { Some("at") } else { None },
            _ if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() && !self.composing() => Some(s),
            _ => None,
        };
        if let Some(key_name) = mapped {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey(key_name.into())));
        } else {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::CommitString(s.to_string())));
        }
    }

    fn emit_enter_key(&mut self) {
        if self.direct_text_sink {
            self.outbox.push(OutgoingAction::DirectEnter);
        } else if self.composing() {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey("Return".into())));
        } else {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::ForwardKey("Return".into())));
        }
    }

    pub fn do_delete(&mut self) {
        if self.use_internal_ime() {
            if !self.internal_pinyin.is_empty() {
                self.internal_pinyin.pop();
                self.refresh_internal_pinyin();
                return;
            }
            if self.direct_text_sink {
                self.outbox.push(OutgoingAction::DirectBackspace);
                return;
            }
        }
        if self.composing() {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::TypeKey("BackSpace".into())));
        } else {
            self.outbox
                .push(OutgoingAction::Fcitx(FcitxCmd::ForwardKey("BackSpace".into())));
        }
    }

    pub fn clear_all(&mut self) {
        if !self.internal_pinyin.is_empty() {
            self.internal_pinyin.clear();
            self.refresh_internal_pinyin();
            return;
        }
        if self.direct_text_sink {
            self.outbox.push(OutgoingAction::DirectClearAll);
            return;
        }
        if self.composing() {
            self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::ClearComposition));
            return;
        }
        // Ctrl+A (`evdev 30`, `Ctrl = 4`) then BackSpace (`evdev 14`) via direct Wayland virtual keyboard!
        if let (Some(a_code), Some(bs_code)) = (lookup_evdev_code("a"), lookup_evdev_code("BackSpace")) {
            self.outbox.push(OutgoingAction::VkCombo {
                evdev_code: a_code,
                mods: 4,
            });
            self.outbox.push(OutgoingAction::VkCombo {
                evdev_code: bs_code,
                mods: 0,
            });
        }
    }

    pub fn set_lang(&mut self, lang: Lang) {
        if self.lock_english && lang != Lang::En {
            self.show_toast("密码输入固定为英文键盘");
            return;
        }
        self.lang = lang;
        if self.shift != 2 {
            self.shift = 0;
        }
        self.shift_held = 0;
        self.internal_pinyin.clear();
        if self.use_internal_ime() {
            self.refresh_internal_pinyin();
        }
        self.rebuild_geometry();
        self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::SetLang(lang)));
    }

    pub fn set_mode(&mut self, mode: KbMode) {
        if self.lock_english && mode == KbMode::Float {
            self.show_toast("密码键盘支持停靠或分离形态");
            return;
        }
        if self.prefs.mode == mode {
            return;
        }
        self.prefs.mode = mode;
        if !self.lock_english {
            self.prefs.save();
        }
        self.rebuild_geometry();
        self.outbox.push(OutgoingAction::ReconfigureSurface);
    }

    pub fn open_panel(&mut self, p: PanelKind) {
        self.sound.play(ClickKind::Tool);
        self.panel = if self.panel == p { PanelKind::None } else { p };
        self.panel_scroll_y = 0.0;
    }

    fn set_bubble(&mut self, slot: i32, key_r: RectF, main: String, sub: String) {
        let u = self.metrics.u;
        let bw = key_r.w.max(66.0 * u);
        let bh = 82.0 * u;
        let bx = (key_r.x + (key_r.w - bw) * 0.5).clamp(4.0 * u, self.metrics.kb_w - bw - 4.0 * u);
        let by = (key_r.y - bh - 6.0 * u).max(2.0 * u);
        self.bubbles.insert(
            slot,
            BubbleInfo {
                rect: RectF::new(bx, by, bw, bh),
                main,
                sub,
            },
        );
    }

    fn update_alts_sel(popup: &mut AltsPopup, px: f32, u: f32, kb_w: f32) {
        let cell_w = 64.0 * u;
        let total_w = (popup.items.len() as f32) * cell_w + 12.0 * u;
        let box_x = (popup.key_rect.x + popup.key_rect.w * 0.5 - total_w * 0.5)
            .clamp(6.0 * u, (kb_w - total_w - 6.0 * u).max(6.0 * u));
        let idx = ((px - (box_x + 6.0 * u)) / cell_w).floor() as isize;
        popup.sel = idx.clamp(0, (popup.items.len() as isize) - 1) as usize;
    }

    // ---------------- Top Band & Panels Hit-Testing ----------------

    pub fn toolbar_buttons(&self) -> Vec<(&'static str, &'static str, RectF)> {
        let u = self.metrics.u;
        if self.is_side_active() {
            let items: &[(&str, &str)] = &[
                ("toolbox", "expand"),
                ("emoji", "emoji"),
                ("layout", "keyboard"),
                ("voice", "mic"),
                ("clip", "clipboard"),
                ("collapse", "collapse"),
            ];
            let pad = (5.0 * u).round();
            let btn_sz = (38.0 * u).round().min((self.metrics.band_h - 4.0).max(24.0));
            let y = (self.metrics.band_h - btn_sz) * 0.5;
            let avail = (self.metrics.kb_w - 2.0 * pad).max(120.0);
            let step = avail / (items.len() as f32);
            return items
                .iter()
                .enumerate()
                .map(|(i, &(id, ic))| {
                    let x = pad + (i as f32) * step + (step - btn_sz) * 0.5;
                    (id, ic, RectF::new(x, y, btn_sz, btn_sz))
                })
                .collect();
        }
        let fl = self.prefs.mode == KbMode::Float;
        let sp = self.prefs.mode == KbMode::Split;
        let pad = if fl { 6.0 * u } else { 20.0 * u };
        let pitch = if fl {
            48.0 * u
        } else if sp {
            64.0 * u
        } else {
            108.0 * u
        };
        let btn_sz = if fl { 44.0 * u } else { 48.0 * u };
        let y = (self.metrics.band_h - btn_sz) * 0.5;
        let right_start = self.metrics.kb_w - pad - 2.0 * 54.0 * u - 8.0 * u;

        let items: &[(&str, &str)] = &[
            ("toolbox", "expand"),
            ("emoji", "emoji"),
            ("layout", "keyboard"),
            ("voice", "mic"),
            ("clip", "clipboard"),
            ("edit", "cursor_edit"),
        ];
        let mut out = Vec::new();
        for (i, &(id, ic)) in items.iter().enumerate() {
            let x = if sp && i >= 3 {
                right_start - ((items.len() - i) as f32) * pitch
            } else {
                pad + (i as f32) * pitch
            };
            out.push((id, ic, RectF::new(x, y, btn_sz, btn_sz)));
        }
        if !fl {
            let split_ic = if sp { "dock" } else { "split" };
            out.push((
                "toggle_split",
                split_ic,
                RectF::new(self.metrics.kb_w - pad - 2.0 * 54.0 * u, y, btn_sz, btn_sz),
            ));
        }
        out.push((
            "collapse",
            "collapse",
            RectF::new(self.metrics.kb_w - pad - btn_sz - 4.0 * u, y, btn_sz, btn_sz),
        ));
        out
    }

    fn on_band_touch_down(&mut self, slot: i32, bx: f32, by: f32) -> bool {
        let u = self.metrics.u;
        let mut tapped_cand = None;
        let mut tapped_tool = None;

        if self.uses_top_band_candidates() {
            // Rightmost expand button (`60 * u`)
            if bx >= self.metrics.kb_w - 62.0 * u && by >= 22.0 * u {
                tapped_tool = Some("expand_cands");
            } else {
                for &(idx, r) in &self.cand_rects {
                    if r.contains(bx, by) {
                        tapped_cand = Some(idx);
                        break;
                    }
                }
            }
        } else {
            for (id, _, r) in self.toolbar_buttons() {
                if r.contains(bx, by) {
                    tapped_tool = Some(id);
                    break;
                }
            }
        }

        self.gestures.insert(
            slot,
            ActiveGesture::BandPull {
                x0: bx,
                y0: by,
                cand_scroll_x0: self.cand_scroll_x,
                mode: BandGestureMode::Undecided,
                tapped_cand,
                tapped_tool,
            },
        );
        true
    }

    fn activate_toolbar_btn(&mut self, id: &str) {
        if self.lock_english && matches!(id, "emoji" | "clip" | "voice") {
            self.sound.play(ClickKind::Tool);
            self.show_toast("锁屏状态已隐藏此面板");
            return;
        }
        match id {
            "toolbox" => self.open_panel(PanelKind::Toolbox),
            "emoji" => self.open_panel(PanelKind::Emoji),
            "layout" => self.open_panel(PanelKind::LayoutPicker),
            "voice" => {
                self.sound.play(ClickKind::Tool);
                if self.voice_active {
                    self.stop_voice_input();
                } else {
                    self.panel = PanelKind::None;
                    self.voice_active = true;
                    self.voice_partial.clear();
                    self.asr.start("mic");
                }
            }
            "clip" => self.open_panel(PanelKind::Clipboard),
            "edit" => self.open_panel(PanelKind::TextEdit),
            "expand_cands" => {
                self.sound.play(ClickKind::Expand);
                self.panel = PanelKind::Candidates;
                self.panel_scroll_y = 0.0;
            }
            "toggle_split" => {
                self.sound.play(ClickKind::Tool);
                let next = if self.prefs.mode == KbMode::Split {
                    KbMode::Dock
                } else {
                    KbMode::Split
                };
                self.set_mode(next);
            }
            "collapse" => {
                self.sound.play(ClickKind::Tool);
                self.hide(!self.direct_text_sink);
            }
            _ => {}
        }
    }

    fn on_panel_touch_down(&mut self, slot: i32, bx: f32, by: f32) -> bool {
        let u = self.metrics.u;
        // Top band stays live while Toolbox or LayoutPicker is open!
        if matches!(self.panel, PanelKind::Toolbox | PanelKind::LayoutPicker) && by < self.metrics.band_h {
            return self.on_band_touch_down(slot, bx, by);
        }

        // Special interactive regions inside TextEdit & Feedback
        if self.panel == PanelKind::TextEdit && by >= self.metrics.band_h {
            let pad_r = self.edit_trackpad_rect();
            if pad_r.contains(bx, by) {
                self.edit_pad_dot = Some((bx, by));
                self.gestures.insert(
                    slot,
                    ActiveGesture::EditTrackpad {
                        lx: bx,
                        ly: by,
                        t0: Instant::now(),
                        moved: false,
                        drag_select: false,
                    },
                );
                return true;
            }
        } else if self.panel == PanelKind::Feedback && by >= self.metrics.band_h {
            let vol_r = self.feedback_vol_rect();
            if vol_r.inset(-4.0 * u, -6.0 * u).contains(bx, by) {
                let frac = ((bx - vol_r.x) / vol_r.w.max(1.0)).clamp(0.0, 1.0);
                let nv = (frac * 10.0).round() as u8;
                self.prefs.vol = nv;
                self.prefs.sound_on = nv > 0;
                self.sound.set_volume(nv);
                self.sound.play(ClickKind::Char);
                if !self.lock_english {
                    self.prefs.save();
                }
                self.gestures
                    .insert(slot, ActiveGesture::FeedbackSlider { track: vol_r });
                return true;
            }
        }

        self.gestures.insert(
            slot,
            ActiveGesture::PanelScroll {
                y0: by,
                scroll0: self.panel_scroll_y,
                moved: false,
                tap_pos: (bx, by),
            },
        );
        true
    }

    pub fn edit_trackpad_rect(&self) -> RectF {
        TextEditPanelGeom::compute(
            &self.metrics,
            self.prefs.mode == KbMode::Float || self.is_side_active(),
        )
        .pad_rect
    }

    pub fn feedback_vol_rect(&self) -> RectF {
        FeedbackPanelGeom::compute(&self.metrics).vol_rect
    }

    fn handle_panel_tap(&mut self, bx: f32, by: f32) {
        let u = self.metrics.u;
        // Title bar back button (`0 .. 84*u`, `0 .. band_h`) for panels with PanelTitle
        if !matches!(self.panel, PanelKind::Toolbox | PanelKind::LayoutPicker)
            && by < self.metrics.band_h
            && bx < 96.0 * u
        {
            self.sound.play(ClickKind::Tool);
            self.panel = PanelKind::None;
            return;
        }

        match self.panel {
            PanelKind::Toolbox => self.tap_toolbox(bx, by),
            PanelKind::LayoutPicker => self.tap_layout_picker(bx, by),
            PanelKind::Feedback => self.tap_feedback(bx, by),
            PanelKind::TextEdit => self.tap_text_edit(bx, by),
            PanelKind::Symbols => self.tap_symbols(bx, by),
            PanelKind::Emoji => self.tap_emoji(bx, by),
            PanelKind::Candidates => self.tap_candidates(bx, by),
            PanelKind::Clipboard => self.tap_clipboard(bx, by),
            PanelKind::None => {}
        }
    }

    pub fn toolbox_tiles() -> &'static [(&'static str, &'static str, &'static str, bool)] {
        &[
            ("clip", "clipboard", "剪贴板", false),
            ("edit", "cursor_edit", "文本编辑", false),
            ("feedback", "sound", "按键音效", false),
            ("split", "split", "分离键盘", true),
            ("float", "float", "悬浮键盘", true),
            ("night", "theme", "浅/深色", true),
            ("flick", "arrow_up", "上滑输入", true),
            ("bubble", "bubble", "按键气泡", true),
            ("swipe", "space_swipe", "滑动光标", true),
            ("glow", "glow", "点触光感", true),
            ("tall", "height_adjust", "增高键盘", false),
            ("short", "height_adjust", "调低键盘", false),
        ]
    }

    pub fn is_toolbox_tile_on(&self, id: &str) -> bool {
        match id {
            "split" => self.prefs.mode == KbMode::Split,
            "float" => self.prefs.mode == KbMode::Float,
            "night" => !self.prefs.skin.is_light(),
            "flick" => self.prefs.flick,
            "bubble" => self.prefs.bubble,
            "swipe" => self.prefs.cursor_swipe,
            "glow" => self.prefs.tap_glow,
            _ => false,
        }
    }

    fn tap_toolbox(&mut self, bx: f32, by: f32) {
        let tiles = Self::toolbox_tiles();
        let (inset, gap, top_y, cols, cw, ch) = toolbox_cell_geom(
            &self.metrics,
            self.prefs.mode == KbMode::Float,
            self.is_side_active(),
            tiles.len(),
        );

        for (i, &(id, _, _, _)) in tiles.iter().enumerate() {
            let c = i % cols;
            let r = i / cols;
            let rect = RectF::new(inset + (c as f32) * (cw + gap), top_y + (r as f32) * (ch + gap), cw, ch);
            if rect.contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                if self.lock_english && id == "clip" {
                    self.show_toast("锁屏状态已隐藏剪贴板");
                    return;
                }
                match id {
                    "clip" => self.panel = PanelKind::Clipboard,
                    "edit" => self.panel = PanelKind::TextEdit,
                    "feedback" => self.panel = PanelKind::Feedback,
                    "split" => {
                        let m = if self.prefs.mode == KbMode::Split { KbMode::Dock } else { KbMode::Split };
                        self.set_mode(m);
                    }
                    "float" => {
                        let m = if self.prefs.mode == KbMode::Float { KbMode::Dock } else { KbMode::Float };
                        self.set_mode(m);
                    }
                    "night" => {
                        self.prefs.skin = self.prefs.skin.toggle_night();
                        self.pal = Palette::for_skin(self.prefs.skin);
                        self.prefs.save();
                        self.show_toast(if self.prefs.skin.is_light() { "已切换浅色主题" } else { "已切换深色主题" });
                    }
                    "flick" => {
                        self.prefs.flick = !self.prefs.flick;
                        self.prefs.save();
                    }
                    "bubble" => {
                        self.prefs.bubble = !self.prefs.bubble;
                        self.prefs.save();
                    }
                    "swipe" => {
                        self.prefs.cursor_swipe = !self.prefs.cursor_swipe;
                        self.prefs.save();
                    }
                    "glow" => {
                        self.prefs.tap_glow = !self.prefs.tap_glow;
                        self.prefs.save();
                    }
                    "tall" => {
                        self.prefs.hadj = (self.prefs.hadj + 0.08).clamp(0.80, 1.24);
                        self.prefs.save();
                        self.rebuild_geometry();
                        self.outbox.push(OutgoingAction::ReconfigureSurface);
                        self.show_toast(format!("键盘高度 {:.0}%", self.prefs.hadj * 100.0));
                    }
                    "short" => {
                        self.prefs.hadj = (self.prefs.hadj - 0.08).clamp(0.80, 1.24);
                        self.prefs.save();
                        self.rebuild_geometry();
                        self.outbox.push(OutgoingAction::ReconfigureSurface);
                        self.show_toast(format!("键盘高度 {:.0}%", self.prefs.hadj * 100.0));
                    }
                    _ => {}
                }
                return;
            }
        }
    }

    fn tap_layout_picker(&mut self, bx: f32, by: f32) {
        let (lang_rects, _, mode_rects) =
            layout_picker_rects(&self.metrics, self.is_side_active());
        let row1 = ["zh", "en", "ja", "num", "sym"];
        for (i, &id) in row1.iter().enumerate() {
            if lang_rects[i].contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                self.panel = PanelKind::None;
                match id {
                    "zh" => {
                        self.layout = KbLayout::Main;
                        self.set_lang(Lang::Zh);
                    }
                    "en" => {
                        self.layout = KbLayout::Main;
                        self.set_lang(Lang::En);
                    }
                    "ja" => {
                        self.layout = KbLayout::Main;
                        self.set_lang(Lang::Ja);
                    }
                    "num" => {
                        self.layout = KbLayout::Num;
                        self.rebuild_geometry();
                    }
                    "sym" => {
                        self.panel = PanelKind::Symbols;
                    }
                    _ => {}
                }
                return;
            }
        }
        let row2 = [
            ("dock", KbMode::Dock),
            ("split", KbMode::Split),
            ("float", KbMode::Float),
            ("side", KbMode::Side),
        ];
        for (i, &(_, mode)) in row2.iter().enumerate() {
            if mode_rects[i].contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                self.panel = PanelKind::None;
                self.set_mode(mode);
                return;
            }
        }
    }

    fn tap_feedback(&mut self, bx: f32, by: f32) {
        let fg = FeedbackPanelGeom::compute(&self.metrics);
        for (i, &(code, _)) in [("std", "标准"), ("soft", "柔和"), ("mech", "机械")].iter().enumerate() {
            if fg.style_rects[i].contains(bx, by) {
                self.prefs.sound = code.into();
                self.sound.set_style(SoundStyle::from_name(code));
                self.sound.play(ClickKind::Char);
                self.prefs.save();
                return;
            }
        }
    }

    fn tap_text_edit(&mut self, bx: f32, by: f32) {
        let eg = TextEditPanelGeom::compute(
            &self.metrics,
            self.prefs.mode == KbMode::Float || self.is_side_active(),
        );
        let cross_acts = ["Home", "Up", "End", "Left", "SELECT", "Right", "Down"];
        for (i, &act) in cross_acts.iter().enumerate() {
            if eg.cross_rects[i].contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                if act == "SELECT" {
                    self.edit_selecting = !self.edit_selecting;
                } else if let Some(ev) = lookup_evdev_code(act) {
                    let mods = if self.edit_selecting { 1 } else { 0 };
                    self.outbox.push(OutgoingAction::VkCombo { evdev_code: ev, mods });
                }
                return;
            }
        }

        let bot_acts: &[(&str, u32, Option<&str>)] = &[
            ("a", 4, None),
            ("x", 4, Some("已剪切")),
            ("c", 4, Some("已复制")),
            ("v", 4, None),
            ("BackSpace", 0, None),
        ];
        for (i, &(kname, mods, toast)) in bot_acts.iter().enumerate() {
            if eg.bot_rects[i].contains(bx, by) {
                self.sound.play(ClickKind::Char);
                if let Some(ev) = lookup_evdev_code(kname) {
                    self.outbox.push(OutgoingAction::VkCombo { evdev_code: ev, mods });
                }
                if let Some(msg) = toast {
                    self.show_toast(msg);
                }
                return;
            }
        }
    }

    fn tap_symbols(&mut self, bx: f32, by: f32) {
        if self.is_side_active() {
            let sg = SideSymbolsGeom::compute(&self.metrics, self.sym_cat);
            for (i, cr) in sg.cat_rects.iter().enumerate() {
                if cr.contains(bx, by) {
                    self.sound.play(ClickKind::Tool);
                    if i < SYM_CATS.len() {
                        self.sym_cat = i;
                        self.panel_scroll_y = 0.0;
                    } else {
                        self.prefs.sym_lock = !self.prefs.sym_lock;
                        self.prefs.save();
                    }
                    return;
                }
            }
            for (bi, br) in sg.bot_rects.iter().enumerate() {
                if br.contains(bx, by) {
                    match bi {
                        0 => {
                            self.sound.play(ClickKind::Tool);
                            self.panel = PanelKind::None;
                        }
                        1 => {
                            self.sound.play(ClickKind::Char);
                            self.type_text(" ");
                        }
                        2 => {
                            self.sound.play(ClickKind::Del);
                            self.do_delete();
                        }
                        _ => {
                            self.sound.play(ClickKind::Char);
                            self.panel = PanelKind::None;
                            self.emit_enter_key();
                        }
                    }
                    return;
                }
            }
            if sg.grid_rect.contains(bx, by) {
                let syms = SYM_CATS[self.sym_cat.min(SYM_CATS.len() - 1)].1;
                let c = ((bx - sg.grid_rect.x) / sg.cw).floor() as usize;
                let r = ((by - sg.grid_rect.y + self.panel_scroll_y) / sg.ch).floor() as usize;
                let idx = r * sg.cols + c;
                if c < sg.cols && idx < syms.len() {
                    self.sound.play(ClickKind::Char);
                    self.type_text(syms[idx]);
                    if !self.prefs.sym_lock {
                        self.panel = PanelKind::None;
                    }
                }
            }
            return;
        }

        let sg = DockSymbolsGeom::compute(
            &self.metrics,
            self.prefs.mode == KbMode::Float,
            self.sym_cat,
        );
        if sg.back_rect.contains(bx, by) {
            self.sound.play(ClickKind::Tool);
            self.panel = PanelKind::None;
            return;
        }
        if sg.lock_rect.contains(bx, by) {
            self.sound.play(ClickKind::Tool);
            self.prefs.sym_lock = !self.prefs.sym_lock;
            self.prefs.save();
            return;
        }
        if sg.cat_track_rect.contains(bx, by) {
            let idx = ((bx - sg.cat_track_rect.x) / sg.cat_w).floor() as isize;
            if idx >= 0 && (idx as usize) < SYM_CATS.len() {
                self.sound.play(ClickKind::Tool);
                self.sym_cat = idx as usize;
                self.panel_scroll_y = 0.0;
            }
            return;
        }
        for (i, rr) in sg.right_rects.iter().enumerate() {
            if rr.contains(bx, by) {
                self.sound.play(ClickKind::Char);
                match i {
                    0 => self.do_delete(),
                    1 => self.type_text(" "),
                    _ => {
                        self.panel = PanelKind::None;
                        self.emit_enter_key();
                    }
                }
                return;
            }
        }
        if sg.grid_rect.contains(bx, by) {
            let syms = SYM_CATS[self.sym_cat.min(SYM_CATS.len() - 1)].1;
            let c = ((bx - sg.grid_rect.x) / sg.cw).floor() as usize;
            let r = ((by - sg.grid_rect.y + self.panel_scroll_y) / sg.ch).floor() as usize;
            let idx = r * sg.cols + c;
            if c < sg.cols && idx < syms.len() {
                self.sound.play(ClickKind::Char);
                self.type_text(syms[idx]);
                if !self.prefs.sym_lock {
                    self.panel = PanelKind::None;
                }
            }
        }
    }

    pub fn emoji_items(&self, cat: usize) -> Vec<String> {
        if cat == 0 && !self.prefs.recent_emoji.is_empty() {
            return self.prefs.recent_emoji.clone();
        }
        let raw = EMOJI_CATS[cat.min(EMOJI_CATS.len() - 1)].1;
        raw.graphemes(true).map(|g| g.to_string()).collect()
    }

    fn tap_emoji(&mut self, bx: f32, by: f32) {
        if self.is_side_active() {
            let eg = SideEmojiGeom::compute(&self.metrics);
            if eg.back_rect.contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                self.panel = PanelKind::None;
                return;
            }
            if eg.del_rect.contains(bx, by) {
                self.sound.play(ClickKind::Del);
                self.do_delete();
                return;
            }
            if eg.cat_track_rect.contains(bx, by) {
                let idx = ((bx - eg.cat_track_rect.x) / eg.cat_w).floor() as isize;
                if idx >= 0 && (idx as usize) < EMOJI_CATS.len() {
                    self.sound.play(ClickKind::Tool);
                    self.emo_cat = idx as usize;
                    self.panel_scroll_y = 0.0;
                }
                return;
            }
            if eg.grid_rect.contains(bx, by) {
                let items = self.emoji_items(self.emo_cat);
                let c = ((bx - eg.grid_rect.x) / eg.cw).floor() as usize;
                let r = ((by - eg.grid_rect.y + self.panel_scroll_y) / eg.ch).floor() as usize;
                let idx = r * eg.cols + c;
                if c < eg.cols && idx < items.len() {
                    self.sound.play(ClickKind::Char);
                    let em = items[idx].clone();
                    self.prefs.recent_emoji.retain(|e| e != &em);
                    self.prefs.recent_emoji.insert(0, em.clone());
                    if self.prefs.recent_emoji.len() > 28 {
                        self.prefs.recent_emoji.truncate(28);
                    }
                    self.prefs.save();
                    self.type_text(&em);
                }
            }
            return;
        }
        let eg = DockEmojiGeom::compute(&self.metrics, self.prefs.mode == KbMode::Float);
        if eg.back_rect.contains(bx, by) {
            self.sound.play(ClickKind::Tool);
            self.panel = PanelKind::None;
            return;
        }
        if eg.del_rect.contains(bx, by) {
            self.sound.play(ClickKind::Del);
            self.do_delete();
            return;
        }
        if eg.cat_track_rect.contains(bx, by) {
            let idx = ((bx - eg.cat_track_rect.x) / eg.cat_w).floor() as isize;
            if idx >= 0 && (idx as usize) < EMOJI_CATS.len() {
                self.sound.play(ClickKind::Tool);
                self.emo_cat = idx as usize;
                self.panel_scroll_y = 0.0;
            }
            return;
        }
        if eg.grid_rect.contains(bx, by) {
            let items = self.emoji_items(self.emo_cat);
            let c = ((bx - eg.grid_rect.x) / eg.cw).floor() as usize;
            let r = ((by - eg.grid_rect.y + self.panel_scroll_y) / eg.ch).floor() as usize;
            let idx = r * eg.cols + c;
            if c < eg.cols && idx < items.len() {
                self.sound.play(ClickKind::Char);
                let em = items[idx].clone();
                self.prefs.recent_emoji.retain(|e| e != &em);
                self.prefs.recent_emoji.insert(0, em.clone());
                if self.prefs.recent_emoji.len() > 28 {
                    self.prefs.recent_emoji.truncate(28);
                }
                self.prefs.save();
                self.type_text(&em);
            }
        }
    }

    fn tap_candidates(&mut self, bx: f32, by: f32) {
        if self.is_side_active() {
            let cg = SideCandidatesGeom::compute(&self.metrics);
            for (bi, br) in cg.bot_rects.iter().enumerate() {
                if br.contains(bx, by) {
                    self.sound.play(ClickKind::Tool);
                    match bi {
                        0 => self.panel = PanelKind::None,
                        1 => self.do_delete(),
                        _ => {
                            self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::ClearComposition));
                            self.panel = PanelKind::None;
                        }
                    }
                    return;
                }
            }
            if cg.grid_rect.contains(bx, by) {
                let c = ((bx - cg.grid_rect.x) / cg.cw).floor() as usize;
                let r = ((by - cg.grid_rect.y + self.panel_scroll_y) / cg.ch).floor() as usize;
                let idx = r * cg.cols + c;
                if c < cg.cols && idx < self.candidates.len() {
                    self.sound.play(ClickKind::Char);
                    self.haptics
                        .pulse_at_x(self.screen_x_for(bx), self.screen_w as f32, HapticKind::Char);
                    self.select_candidate_idx(idx);
                }
            }
            return;
        }
        let cg = DockCandidatesGeom::compute(&self.metrics, self.prefs.mode == KbMode::Float);
        for (i, rr) in cg.right_rects.iter().enumerate() {
            if rr.contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                match i {
                    0 => self.panel = PanelKind::None,
                    1 => self.do_delete(),
                    _ => {
                        self.outbox.push(OutgoingAction::Fcitx(FcitxCmd::ClearComposition));
                        self.panel = PanelKind::None;
                    }
                }
                return;
            }
        }
        if cg.grid_rect.contains(bx, by) {
            let c = ((bx - cg.grid_rect.x) / cg.cw).floor() as usize;
            let r = ((by - cg.grid_rect.y + self.panel_scroll_y) / cg.ch).floor() as usize;
            let idx = r * cg.cols + c;
            if c < cg.cols && idx < self.candidates.len() {
                self.sound.play(ClickKind::Char);
                self.haptics.pulse_at_x(self.screen_x_for(bx), self.screen_w as f32, HapticKind::Char);
                self.select_candidate_idx(idx);
            }
        }
    }

    pub fn filtered_clipboard(&self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        let mut push_unique = |s: &str, pin: bool| {
            if s.trim().is_empty() || out.iter().any(|(x, _)| x == s) {
                return;
            }
            let keep = match self.clip_cat {
                1 => s.contains("http://") || s.contains("https://") || s.contains("www."),
                2 => s.chars().filter(|c| c.is_ascii_digit()).count() >= 7,
                3 => s.contains('@') && s.contains('.'),
                _ => true,
            };
            if keep {
                out.push((s.to_string(), pin));
            }
        };
        for p in &self.prefs.pinned {
            push_unique(p, true);
        }
        for h in &self.clipboard {
            push_unique(h, false);
        }
        out
    }

    fn tap_clipboard(&mut self, bx: f32, by: f32) {
        let cg = ClipboardPanelGeom::compute(
            &self.metrics,
            self.prefs.mode == KbMode::Float || self.is_side_active(),
        );
        let now = Instant::now();

        // Top-right Clear button
        if cg.clear_hit_rect.contains(bx, by) {
            self.sound.play(ClickKind::Tool);
            if self.clip_clear_armed_until.is_some_and(|t| now < t) {
                self.clip_clear_armed_until = None;
                self.clipboard.clear();
                self.show_toast("已清空未锁定剪贴板");
            } else {
                self.clip_clear_armed_until = Some(now + Duration::from_secs(5));
            }
            return;
        }

        // Category pills
        for (i, cr) in cg.cat_rects.iter().enumerate() {
            if cr.contains(bx, by) {
                self.sound.play(ClickKind::Tool);
                self.clip_cat = i;
                self.panel_scroll_y = 0.0;
                return;
            }
        }

        if cg.grid_rect.contains(bx, by) {
            let items = self.filtered_clipboard();
            let c = ((bx - cg.grid_rect.x) / (cg.cw + cg.gap)).floor() as usize;
            let r = ((by - cg.grid_rect.y + self.panel_scroll_y) / (cg.ch + cg.gap)).floor() as usize;
            let idx = r * cg.cols + c;
            if c < cg.cols && idx < items.len() {
                let card = cg.card_local_rect(idx, self.panel_scroll_y);
                if !card.contains(bx, by) {
                    return;
                }
                let (txt, pinned) = &items[idx];
                if bx >= card.x + card.w - cg.pin_hit_w {
                    self.sound.play(ClickKind::Tool);
                    if *pinned {
                        self.prefs.pinned.retain(|x| x != txt);
                        self.show_toast("已解锁");
                    } else {
                        self.prefs.pinned.insert(0, txt.clone());
                        self.show_toast("已锁定，清空时保留");
                    }
                    self.prefs.save();
                } else {
                    self.sound.play(ClickKind::Char);
                    let t = txt.clone();
                    self.type_text(&t);
                    self.show_toast("已粘贴");
                }
            }
        }
    }

    /// True when the side-docked vertical-column keyboard is active (landscape only).
    pub fn is_side_active(&self) -> bool {
        self.prefs.mode.is_side_landscape(self.metrics.portrait)
    }

    /// Compute the `zwlr_layer_shell_v1` configuration for hosting this OSK as an Overlay surface.
    pub fn layer_cfg(&self) -> tb520fu_ui::wayland::LayerConfig {
        use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind};
        if self.prefs.mode == KbMode::Float {
            LayerConfig {
                layer: LayerKind::Overlay,
                anchor_top: true,
                anchor_bottom: false,
                anchor_left: true,
                anchor_right: false,
                width: self.metrics.surf_w,
                height: self.metrics.surf_h,
                exclusive_zone: -1,
                margin_top: self.prefs.float_y,
                margin_right: 0,
                margin_bottom: 0,
                margin_left: self.prefs.float_x,
                kb_focus: KbFocus::None,
            }
        } else if self.is_side_active() {
            let excl = if self.shown {
                self.metrics.kb_w.round() as i32
            } else {
                0
            };
            LayerConfig {
                layer: LayerKind::Overlay,
                anchor_top: true,
                anchor_bottom: true,
                anchor_left: false,
                anchor_right: true,
                width: self.metrics.surf_w,
                height: 0,
                exclusive_zone: excl,
                margin_top: 0,
                margin_right: 0,
                margin_bottom: 0,
                margin_left: 0,
                kb_focus: KbFocus::None,
            }
        } else {
            let excl = if self.shown && matches!(self.prefs.mode, KbMode::Dock | KbMode::Side) {
                self.metrics.kb_h.round() as i32
            } else {
                0
            };
            LayerConfig {
                layer: LayerKind::Overlay,
                anchor_top: false,
                anchor_bottom: true,
                anchor_left: true,
                anchor_right: true,
                width: 0,
                height: self.metrics.surf_h,
                exclusive_zone: excl,
                margin_top: 0,
                margin_right: 0,
                margin_bottom: 0,
                margin_left: 0,
                kb_focus: KbFocus::None,
            }
        }
    }
}

fn cap_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_mode_uses_right_exclusive_zone_in_landscape_and_bottom_in_portrait() {
        let mut st = OskState::new(1472, 920);
        st.prefs.mode = KbMode::Side;
        st.rebuild_geometry();
        assert!(st.is_side_active());
        assert_eq!(st.layer_cfg().exclusive_zone, 0);
        assert!(st.metrics.kb_w >= 240.0 && st.metrics.kb_w <= 340.0);
        assert!(st.keys.len() >= 44);

        // Outer Col 0 (`sd1..sd9, sd0`) sits strictly to the left of `Q..P` (`Col 1`)
        let sd1 = st.keys.iter().find(|k| k.id == "sd1").expect("sd1 key");
        let sd0 = st.keys.iter().find(|k| k.id == "sd0").expect("sd0 key");
        let qk = st.keys.iter().find(|k| k.id == "q").expect("q key");
        let pk = st.keys.iter().find(|k| k.id == "p").expect("p key");
        assert!(sd1.rect.x + sd1.rect.w < qk.rect.x);
        assert!((sd1.rect.y - qk.rect.y).abs() < 1.0);
        assert!((sd0.rect.y - pk.rect.y).abs() < 1.0);

        // Toolbar buttons in `Side` mode must all fit inside `[0, kb_w]` without overlapping
        let btns = st.toolbar_buttons();
        assert_eq!(btns.len(), 6);
        for (i, (_, _, r)) in btns.iter().enumerate() {
            assert!(r.x >= 0.0 && r.x + r.w <= st.metrics.kb_w + 0.5);
            if i > 0 {
                assert!(r.x >= btns[i - 1].2.x + btns[i - 1].2.w - 0.5);
            }
        }

        st.show(true);
        let cfg = st.layer_cfg();
        assert!(cfg.anchor_right && cfg.anchor_top && cfg.anchor_bottom && !cfg.anchor_left);
        assert_eq!(cfg.height, 0);
        assert_eq!(cfg.exclusive_zone, st.metrics.kb_w.round() as i32);
        st.hide(true);
        assert_eq!(st.layer_cfg().exclusive_zone, 0);

        // Portrait automatically falls back to bottom-docked horizontal QWERTY
        let mut st_p = OskState::new(920, 1472);
        st_p.prefs.mode = KbMode::Side;
        st_p.rebuild_geometry();
        assert!(!st_p.is_side_active());
        st_p.show(true);
        let cfg_p = st_p.layer_cfg();
        assert!(cfg_p.anchor_bottom && cfg_p.anchor_left && cfg_p.anchor_right && !cfg_p.anchor_top);
        assert_eq!(cfg_p.exclusive_zone, st_p.metrics.kb_h.round() as i32);
    }

    #[test]
    fn side_mode_suppresses_top_band_candidates_and_selects_via_outer_digit_column() {
        let mut st = OskState::new(1472, 920);
        st.prefs = OskPrefs::default();
        st.prefs.mode = KbMode::Side;
        st.lang = Lang::Zh;
        st.fcitx_online = true;
        st.direct_text_sink = false;
        st.rebuild_geometry();
        st.show(true);
        st.slide_y.snap(0.0);
        st.outbox.clear();

        // 1. Not composing: outer `sd3` types literal digit "3"
        let sd3_c = st.keys.iter().find(|k| k.id == "sd3").unwrap().rect.center();
        assert!(st.on_touch_down(1, sd3_c.0, sd3_c.1));
        assert!(st.on_touch_up(1));
        assert!(st.outbox.iter().any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) if s == "3")));
        st.outbox.clear();

        // 2. Composing 12 candidates: top band stays as toolbar (`!uses_top_band_candidates()`),
        //    `sd0` flips to page 1 (candidates 7..12), `sd2` selects global candidate 8 (`7 + 1`),
        //    and `Space` on page 1 commits candidate 7 (`start = 7`).
        st.set_fcitx_preedit("ni'hao".into());
        let cands: Vec<String> = (0..12).map(|i| format!("词{i}")).collect();
        st.set_fcitx_candidates(cands.clone(), false, false, 0);
        assert!(st.composing());
        assert!(!st.uses_top_band_candidates());
        assert_eq!(st.side_cand_window(), (0, 7, false, true));

        // Top band tap hits toolbar ("collapse"), NOT candidate strip!
        let collapse_c = st
            .toolbar_buttons()
            .into_iter()
            .find(|(id, _, _)| *id == "collapse")
            .unwrap()
            .2
            .center();
        assert!(st.on_touch_down(2, collapse_c.0, collapse_c.1));
        assert!(st.on_touch_up(2));
        assert!(!st.shown);
        st.show(true);
        st.slide_y.snap(0.0);
        st.set_fcitx_preedit("ni'hao".into());
        st.set_fcitx_candidates(cands, false, false, 0);
        st.outbox.clear();

        // Tap `sd0` (`▼` next page) -> page 1 (`7..12`)
        let sd0_c = st.keys.iter().find(|k| k.id == "sd0").unwrap().rect.center();
        assert!(st.on_touch_down(3, sd0_c.0, sd0_c.1));
        assert!(st.on_touch_up(3));
        assert_eq!(st.side_cand_page, 1);
        assert_eq!(st.side_cand_window(), (7, 12, true, false));
        assert!(st.outbox.is_empty());

        // Tap `sd2` on page 1 -> selects global index 8 (`SelectCandidate(8)`) and resets page to 0
        let sd2_c = st.keys.iter().find(|k| k.id == "sd2").unwrap().rect.center();
        assert!(st.on_touch_down(4, sd2_c.0, sd2_c.1));
        assert!(st.on_touch_up(4));
        assert_eq!(st.side_cand_page, 0);
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::SelectCandidate(8)))));
        st.outbox.clear();

        // Flip to page 1 again and press `Space` -> commits primary candidate of page 1 (`SelectCandidate(7)`)
        assert!(st.step_side_cand_page(true));
        let sp_c = st.keys.iter().find(|k| k.id == "space").unwrap().rect.center();
        assert!(st.on_touch_down(5, sp_c.0, sp_c.1));
        assert!(st.on_touch_up(5));
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::SelectCandidate(7)))));
    }

    #[test]
    fn fcitx_composition_inputs_are_utf8_safe_and_bounded() {
        let mut st = OskState::new(1472, 920);
        let huge_preedit = "你".repeat(900);
        assert!(st.set_fcitx_preedit(huge_preedit));
        assert!(st.preedit.len() <= MAX_FCITX_PREEDIT_BYTES);
        assert!(st.preedit.is_char_boundary(st.preedit.len()));

        let huge_candidates: Vec<String> = (0..=MAX_FCITX_CANDIDATES)
            .map(|i| format!("{}-{i}", "字".repeat(180)))
            .collect();
        st.set_fcitx_candidates(huge_candidates, false, false, i32::MAX);
        assert_eq!(st.candidates.len(), MAX_FCITX_CANDIDATES);
        assert!(st.has_next, "truncating candidates must preserve pagination");
        assert!(st.candidates.iter().all(|c| {
            c.len() <= MAX_FCITX_CANDIDATE_BYTES && c.is_char_boundary(c.len())
        }));
        assert_eq!(st.cand_cursor, (MAX_FCITX_CANDIDATES - 1) as i32);
    }

    #[test]
    fn hide_emits_reconfigure_and_clears_dock_exclusive_zone_immediately() {
        let mut st = OskState::new(1472, 920);
        st.prefs.mode = KbMode::Dock;
        st.rebuild_geometry();
        assert_eq!(st.layer_cfg().exclusive_zone, 0);

        st.show(true);
        assert!(st.shown);
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::ReconfigureSurface)));
        assert!(st.layer_cfg().exclusive_zone > 300);
        st.outbox.clear();

        st.hide(true);
        assert!(!st.shown);
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::ReconfigureSurface)));
        assert_eq!(st.layer_cfg().exclusive_zone, 0);
    }

    #[test]
    fn split_osk_swallows_key_gutter_and_passes_center_gap() {
        let mut osk = OskState::new(1682, 1051);
        osk.set_mode(KbMode::Split);
        osk.show(false);
        osk.slide_y.snap(0.0);

        // 1. Transparent Split center gap below top band must return false and NOT capture slot
        let mid_x = osk.metrics.fpad + osk.metrics.kb_w * 0.5;
        let mid_y = osk.metrics.fpad + osk.metrics.band_h + 60.0;
        assert!(!osk.on_touch_down(1, mid_x, mid_y));
        assert!(osk.touch_pts.is_empty());

        // 2. Key gutter between Q and W inside left Split wing pad must be swallowed (returns true)
        let q = osk.keys[0].rect;
        let w = osk.keys[1].rect;
        let gutter_x = osk.metrics.fpad + (q.x + q.w + w.x) * 0.5;
        let gutter_y = osk.metrics.fpad + q.y + q.h * 0.5;
        assert!(!q.contains(gutter_x - osk.metrics.fpad, gutter_y - osk.metrics.fpad));
        assert!(osk.on_touch_down(2, gutter_x, gutter_y));
        let _ = osk.on_touch_up(2);
    }

    fn clean_dock_state(w: u32, h: u32) -> OskState {
        let mut st = OskState::new(w, h);
        st.prefs = OskPrefs::default();
        st.lang = Lang::En;
        st.layout = KbLayout::Main;
        st.fcitx_online = true;
        st.direct_text_sink = false;
        st.rebuild_geometry();
        st.shown = true;
        st.slide_y.snap(0.0);
        st.outbox.clear();
        st
    }

    fn key_surf_center(st: &OskState, id: &str) -> (usize, f32, f32) {
        let idx = st.keys.iter().position(|k| k.id == id).expect(id);
        let (cx, cy) = st.keys[idx].rect.center();
        (idx, st.metrics.fpad + cx, st.metrics.fpad + st.current_slide_offset() + cy)
    }

    fn tap_key(st: &mut OskState, slot: i32, id: &str) {
        let (_, sx, sy) = key_surf_center(st, id);
        assert!(st.on_touch_down(slot, sx, sy));
        assert!(st.on_touch_up(slot));
    }

    #[test]
    fn shift_single_tap_once_double_tap_capslock_and_unlock() {
        let mut st = clean_dock_state(1472, 920);
        assert_eq!(st.shift, 0);

        // Single tap -> one-shot Shift (1), resets to 0 after one letter
        tap_key(&mut st, 0, "shift");
        assert_eq!(st.shift, 1);
        assert_eq!(st.cap_of("a"), "A");
        st.outbox.clear();
        tap_key(&mut st, 0, "a");
        assert_eq!(st.shift, 0);
        assert!(matches!(
            st.outbox.last(),
            Some(OutgoingAction::Fcitx(FcitxCmd::TypeKey(k))) if k == "A"
        ));

        // Consuming one-shot Shift (`1`) in `type_letter` clears `last_shift_tap`, so tapping
        // `Shift -> 'a' -> Shift` within 400ms enters a fresh one-shot Shift (`1`), not CapsLock (`2`).
        tap_key(&mut st, 0, "shift");
        assert_eq!(st.shift, 1);
        tap_key(&mut st, 0, "i");
        assert_eq!(st.shift, 0);

        // Fresh double tap (after 400ms gap) -> 1 -> 2 (CapsLock), persists across multiple letters
        st.last_shift_tap = None;
        tap_key(&mut st, 0, "shift");
        assert_eq!(st.shift, 1);
        tap_key(&mut st, 0, "shift");
        assert_eq!(st.shift, 2);
        st.outbox.clear();
        tap_key(&mut st, 0, "b");
        tap_key(&mut st, 0, "c");
        assert_eq!(st.shift, 2);
        let typed: Vec<String> = st
            .outbox
            .iter()
            .filter_map(|a| match a {
                OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(typed, vec!["B", "C"]);

        // Next tap on Shift exits CapsLock -> 0
        tap_key(&mut st, 0, "shift");
        assert_eq!(st.shift, 0);
    }

    #[test]
    fn shift_chord_hold_types_uppercase_and_releases_cleanly() {
        let mut st = clean_dock_state(1472, 920);
        let (_, sh_x, sh_y) = key_surf_center(&st, "shift");
        let (_, k_x, k_y) = key_surf_center(&st, "k");

        assert!(st.on_touch_down(1, sh_x, sh_y));
        assert_eq!(st.shift_held, 1);
        st.outbox.clear();

        assert!(st.on_touch_down(2, k_x, k_y));
        assert!(st.on_touch_up(2));
        assert!(st.on_touch_up(1));

        assert_eq!(st.shift_held, 0);
        assert_eq!(st.shift, 0, "chorded Shift must not leave one-shot active after release");
        assert!(matches!(
            st.outbox.first(),
            Some(OutgoingAction::Fcitx(FcitxCmd::TypeKey(k))) if k == "K"
        ));
    }

    #[test]
    fn multitouch_two_thumb_rollover_and_concurrent_release_never_sticks_keys() {
        let mut st = clean_dock_state(1472, 920);
        let (h_idx, hx, hy) = key_surf_center(&st, "h");
        let (i_idx, ix, iy) = key_surf_center(&st, "i");

        assert!(st.on_touch_down(0, hx, hy));
        assert!(st.is_key_down(h_idx));

        // Second thumb lands on 'i' before 'h' lifts -> 'h' immediately commits via rollover
        assert!(st.on_touch_down(1, ix, iy));
        assert!(!st.is_key_down(h_idx));
        assert!(st.is_key_down(i_idx));

        assert!(st.on_touch_up(0));
        assert!(st.on_touch_up(1));

        for idx in 0..st.keys.len() {
            assert!(!st.is_key_down(idx), "key {idx} stuck down");
        }
        assert!(st.gestures.is_empty() && st.bubbles.is_empty());

        let typed: Vec<String> = st
            .outbox
            .iter()
            .filter_map(|a| match a {
                OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(typed, vec!["h", "i"]);
    }

    #[test]
    fn flick_up_gesture_commits_top_hint_and_return_cancels_flick() {
        let mut st = clean_dock_state(1472, 920);
        let u = st.metrics.u;
        let (_, qx, qy) = key_surf_center(&st, "q");

        // Flick up past 24*u -> commits "1"
        assert!(st.on_touch_down(0, qx, qy));
        assert!(st.on_touch_motion(0, qx, qy - 30.0 * u));
        assert_eq!(st.bubbles.get(&0).map(|b| b.main.as_str()), Some("1"));
        st.outbox.clear();
        assert!(st.on_touch_up(0));
        assert!(matches!(
            st.outbox.last(),
            Some(OutgoingAction::Fcitx(FcitxCmd::TypeKey(s))) if s == "1"
        ));

        // Flick up then slide back to key center -> cancels flick, commits "w"
        let (_, wx, wy) = key_surf_center(&st, "w");
        assert!(st.on_touch_down(1, wx, wy));
        assert!(st.on_touch_motion(1, wx, wy - 30.0 * u));
        assert!(st.on_touch_motion(1, wx, wy));
        st.outbox.clear();
        assert!(st.on_touch_up(1));
        assert!(matches!(
            st.outbox.last(),
            Some(OutgoingAction::Fcitx(FcitxCmd::TypeKey(s))) if s == "w"
        ));
    }

    #[test]
    fn long_press_char_opens_alternates_and_slide_selects_accent() {
        let mut st = clean_dock_state(1472, 920);
        let (_, ex, ey) = key_surf_center(&st, "e");

        assert!(st.on_touch_down(0, ex, ey));
        if let Some(ActiveGesture::Key(kt)) = st.gestures.get_mut(&0) {
            kt.t0 -= Duration::from_millis(450);
        }
        let (redraw, _) = st.tick(0.016);
        assert!(redraw);
        let popup = st.alts.as_ref().expect("alternates popup opened");
        let e_acute_idx = popup.items.iter().position(|s| s == "é").expect("é in alternates");

        // Slide horizontally to the cell for "é"
        let u = st.metrics.u;
        let cell_w = 64.0 * u;
        let total_w = (popup.items.len() as f32) * cell_w + 12.0 * u;
        let box_x = (popup.key_rect.x + popup.key_rect.w * 0.5 - total_w * 0.5)
            .clamp(6.0 * u, (st.metrics.kb_w - total_w - 6.0 * u).max(6.0 * u));
        let target_bx = box_x + 6.0 * u + (e_acute_idx as f32 + 0.5) * cell_w;
        st.on_touch_motion(0, st.metrics.fpad + target_bx, ey);
        st.outbox.clear();
        assert!(st.on_touch_up(0));
        assert!(st.alts.is_none());
        assert!(matches!(
            st.outbox.last(),
            Some(OutgoingAction::Fcitx(FcitxCmd::CommitString(s))) if s == "é"
        ));
    }

    #[test]
    fn long_press_delete_repeats_and_swipe_up_clear_pill_triggers_clear_all() {
        let mut st = clean_dock_state(1472, 920);
        st.direct_text_sink = true;
        let (_, dx, dy) = key_surf_center(&st, "del");

        assert!(st.on_touch_down(0, dx, dy));
        assert_eq!(
            st.outbox.iter().filter(|a| matches!(a, OutgoingAction::DirectBackspace)).count(),
            1
        );

        // Long-press 450ms spawns clear_pill and emits a repeat delete
        if let Some(ActiveGesture::Key(kt)) = st.gestures.get_mut(&0) {
            kt.t0 -= Duration::from_millis(450);
        }
        st.tick(0.016);
        assert_eq!(
            st.outbox.iter().filter(|a| matches!(a, OutgoingAction::DirectBackspace)).count(),
            2
        );
        let (pill_r, _) = st.clear_pill.expect("clear_pill spawned");
        let (px, py) = pill_r.center();
        st.on_touch_motion(0, st.metrics.fpad + px, st.metrics.fpad + py);
        st.outbox.clear();
        assert!(st.on_touch_up(0));
        assert!(st.clear_pill.is_none());
        assert!(st.outbox.iter().any(|a| matches!(a, OutgoingAction::DirectClearAll)));
    }

    #[test]
    fn spacebar_horizontal_swipe_enters_cursor_mode_and_emits_left_right_combos() {
        let mut st = clean_dock_state(1472, 920);
        let u = st.metrics.u;
        let (_, sx, sy) = key_surf_center(&st, "space");

        assert!(st.on_touch_down(0, sx, sy));
        st.on_touch_motion(0, sx + 30.0 * u, sy);
        assert!(st.cursor_mode);
        st.outbox.clear();

        st.on_touch_motion(0, sx + 62.0 * u, sy);
        let right_ev = lookup_evdev_code("Right").unwrap();
        assert!(st.outbox.iter().any(|a| matches!(
            a,
            OutgoingAction::VkCombo { evdev_code, mods: 0 } if *evdev_code == right_ev
        )));

        st.outbox.clear();
        assert!(st.on_touch_up(0));
        assert!(!st.cursor_mode);
        assert!(st.outbox.is_empty(), "cursor swipe release must not emit a space");
    }

    #[test]
    fn layer_and_panel_transitions_main_num_symbols_emoji_and_toolbar() {
        let mut st = clean_dock_state(1472, 920);

        // Main -> Num -> Main
        tap_key(&mut st, 0, "123");
        assert_eq!(st.layout, KbLayout::Num);
        tap_key(&mut st, 0, "back");
        assert_eq!(st.layout, KbLayout::Main);

        // Sym key opens Symbols panel; tapping a symbol auto-closes when sym_lock == false
        tap_key(&mut st, 0, "sym");
        assert_eq!(st.panel, PanelKind::Symbols);
        let u = st.metrics.u;
        let sym_x = st.metrics.fpad + 30.0 * u;
        let sym_y = st.metrics.fpad + st.metrics.band_h + 24.0 * u;
        assert!(st.on_touch_down(0, sym_x, sym_y));
        assert!(st.on_touch_up(0));
        assert_eq!(st.panel, PanelKind::None);

        // Toolbar buttons: voice -> toggle voice_active, emoji -> PanelKind::Emoji, collapse -> hide
        let btns = st.toolbar_buttons();
        let (_, _, voice_r) = btns.iter().find(|b| b.0 == "voice").copied().unwrap();
        let (vx, vy) = voice_r.center();
        assert!(st.on_touch_down(0, vx, vy));
        assert!(st.on_touch_up(0));
        assert!(st.voice_active);
        assert!(st.on_touch_down(0, vx, vy));
        assert!(st.on_touch_up(0));
        assert!(!st.voice_active);

        let (_, _, emoji_r) = btns.iter().find(|b| b.0 == "emoji").copied().unwrap();
        let (ex, ey) = emoji_r.center();
        assert!(st.on_touch_down(0, ex, ey));
        assert!(st.on_touch_up(0));
        assert_eq!(st.panel, PanelKind::Emoji);

        let (_, _, col_r) = btns.iter().find(|b| b.0 == "collapse").copied().unwrap();
        // Close Emoji via top-left panel back button first, then tap collapse
        assert!(st.on_touch_down(0, 24.0 * u, 20.0 * u));
        assert!(st.on_touch_up(0));
        assert_eq!(st.panel, PanelKind::None);
        let (cx, cy) = col_r.center();
        assert!(st.on_touch_down(0, cx, cy));
        assert!(st.on_touch_up(0));
        assert!(!st.shown);
    }

    #[test]
    fn password_mode_locks_english_blocks_sensitive_panels_and_forbids_float() {
        let mut st = clean_dock_state(1472, 920);
        st.prefs.mode = KbMode::Float;
        st.lang = Lang::Zh;
        st.configure_password_mode("解锁");

        assert!(st.lock_english && st.direct_text_sink && !st.fcitx_online);
        assert_eq!(st.prefs.mode, KbMode::Dock);
        assert_eq!(st.lang, Lang::En);
        assert_eq!(st.enter_label, Some("解锁"));

        st.set_lang(Lang::Zh);
        assert_eq!(st.lang, Lang::En, "password mode must keep Lang::En");

        st.set_mode(KbMode::Float);
        assert_eq!(st.prefs.mode, KbMode::Dock, "password mode must reject Float");
        st.set_mode(KbMode::Split);
        assert_eq!(st.prefs.mode, KbMode::Split, "password mode permits Split");

        for blocked in ["emoji", "clip", "voice"] {
            st.activate_toolbar_btn(blocked);
            assert_eq!(st.panel, PanelKind::None);
        }
    }

    #[test]
    fn offline_internal_pinyin_composition_candidate_selection_and_raw_enter() {
        let mut st = clean_dock_state(1472, 920);
        st.lang = Lang::Zh;
        st.fcitx_online = false;
        st.direct_text_sink = true;
        st.rebuild_geometry();
        st.outbox.clear();

        tap_key(&mut st, 0, "n");
        tap_key(&mut st, 0, "i");
        assert!(st.composing());
        assert!(!st.preedit.is_empty() && !st.candidates.is_empty());
        let first_cand = st.candidates[0].clone();

        tap_key(&mut st, 0, "space");
        assert!(!st.composing());
        assert!(st.outbox.iter().any(|a| matches!(
            a,
            OutgoingAction::DirectText(s) if s == &first_cand
        )));

        // Enter while composing commits raw ASCII letters directly
        st.outbox.clear();
        tap_key(&mut st, 0, "a");
        tap_key(&mut st, 0, "b");
        assert!(st.composing());
        tap_key(&mut st, 0, "enter");
        assert!(!st.composing());
        assert!(st.outbox.iter().any(|a| matches!(
            a,
            OutgoingAction::DirectText(s) if s == "ab"
        )));
    }

    #[test]
    fn hide_and_cancel_clear_pressed_state_and_suspect_shift_held_on_hide() {
        let mut st = clean_dock_state(1472, 920);
        let (a_idx, ax, ay) = key_surf_center(&st, "a");
        let (_, sh_x, sh_y) = key_surf_center(&st, "shift");

        // TouchCancel clears all active state including shift_held and touch_pts
        assert!(st.on_touch_down(1, sh_x, sh_y));
        assert!(st.on_touch_down(2, ax, ay));
        assert!(st.is_key_down(a_idx) && st.shift_held == 1);
        assert!(st.on_touch_cancel());
        assert!(!st.is_key_down(a_idx) && st.shift_held == 0 && st.touch_pts.is_empty());

        // Hide while holding Shift + 'a' clears gestures/bubbles/alts/clear_pill/panel
        st.panel = PanelKind::Toolbox;
        st.panel = PanelKind::None;
        assert!(st.on_touch_down(1, sh_x, sh_y));
        assert!(st.on_touch_down(2, ax, ay));
        st.hide(true);
        assert!(!st.shown);
        assert!(!st.is_key_down(a_idx));
        assert!(st.gestures.is_empty() && st.bubbles.is_empty() && st.alts.is_none());
        assert_eq!(st.shift_held, 0);
        assert!(st.touch_pts.is_empty());
        assert!(!st.on_touch_up(1));
        assert_eq!(st.shift_held, 0);

        // `rebuild_geometry()` while holding Shift also resets `shift_held` & `touch_pts`
        st.show(true);
        assert!(st.on_touch_down(3, sh_x, sh_y));
        assert_eq!(st.shift_held, 1);
        st.rebuild_geometry();
        assert_eq!(st.shift_held, 0);
        assert!(st.touch_pts.is_empty());
    }

    #[test]
    fn clipboard_filtering_and_two_step_clear_preserves_pinned_items() {
        let mut st = clean_dock_state(1472, 920);
        st.prefs.pinned = vec!["https://pinned.example.com".into()];
        st.push_clipboard("   ".into());
        st.push_clipboard("hello world".into());
        st.push_clipboard("user@example.org".into());
        st.push_clipboard("call 13800138000".into());
        st.push_clipboard("hello world".into()); // deduplicate to front
        assert_eq!(st.clipboard.len(), 3);
        assert_eq!(st.clipboard[0], "hello world");

        st.clip_cat = 0;
        assert_eq!(st.filtered_clipboard().len(), 4);
        st.clip_cat = 1; // URLs
        assert_eq!(
            st.filtered_clipboard(),
            vec![("https://pinned.example.com".into(), true)]
        );
        st.clip_cat = 2; // >=7 digits
        assert_eq!(
            st.filtered_clipboard(),
            vec![("call 13800138000".into(), false)]
        );
        st.clip_cat = 3; // email
        assert_eq!(
            st.filtered_clipboard(),
            vec![("user@example.org".into(), false)]
        );

        // Two-step Clear button in Clipboard panel preserves pinned entries
        st.clip_cat = 0;
        st.panel = PanelKind::Clipboard;
        let u = st.metrics.u;
        let clr_x = st.metrics.fpad + st.metrics.kb_w - 40.0 * u;
        let clr_y = st.metrics.fpad + st.metrics.band_h * 0.5;
        assert!(st.on_touch_down(0, clr_x, clr_y));
        assert!(st.on_touch_up(0));
        assert_eq!(st.clipboard.len(), 3, "first tap only arms clear confirmation");
        assert!(st.on_touch_down(0, clr_x, clr_y));
        assert!(st.on_touch_up(0));
        assert!(st.clipboard.is_empty(), "second tap within 5s clears unpinned history");
        assert_eq!(st.prefs.pinned, vec!["https://pinned.example.com"]);
    }

    #[test]
    fn voice_toolbar_e2e_socket_partial_final_password_guard_and_stop() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let sock_path = std::env::temp_dir().join(format!(
            "tb520fu_osk_asr_e2e_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);

        let mut st = clean_dock_state(1472, 920);
        // Idle state: zero connections
        assert!(!st.voice_active && !st.is_voice_connected());

        // 1. Missing socket degrades gracefully with toast and clears voice_active
        let missing = std::env::temp_dir().join(format!(
            "tb520fu_osk_missing_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        st.set_asr_socket_path(Some(missing));
        let (_, _, vr) = st
            .toolbar_buttons()
            .into_iter()
            .find(|(id, _, _)| *id == "voice")
            .unwrap();
        let (vx, vy) = (vr.x + vr.w * 0.5, st.metrics.fpad + st.current_slide_offset() + vr.y + vr.h * 0.5);
        assert!(st.on_touch_down(0, vx, vy));
        assert!(st.on_touch_up(0));
        let mut saw_fallback = false;
        for _ in 0..80 {
            let _ = st.poll_asr();
            if !st.voice_active {
                saw_fallback = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_fallback, "missing socket must clear voice_active");
        assert!(st.toast.as_ref().is_some_and(|(m, _)| m.contains("语音")));

        // 2. Password mode strictly blocks voice key without connecting
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut pw_st = clean_dock_state(1472, 920);
        pw_st.set_asr_socket_path(Some(sock_path.clone()));
        pw_st.configure_password_mode("解锁");
        pw_st.show(true);
        let (_, _, pvr) = pw_st
            .toolbar_buttons()
            .into_iter()
            .find(|(id, _, _)| *id == "voice")
            .unwrap();
        assert!(pw_st.on_touch_down(0, pvr.x + pvr.w * 0.5, pw_st.metrics.fpad + st.current_slide_offset() + pvr.y + pvr.h * 0.5));
        assert!(pw_st.on_touch_up(0));
        assert!(!pw_st.voice_active && !pw_st.is_voice_connected());
        assert!(listener.accept().is_err(), "password mode must not connect to ASR socket");

        // 3. Normal mode e2e: start(mic) -> partial -> final commit -> hide() sends stop & closes
        listener.set_nonblocking(false).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept mic client");
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut rdr = BufReader::new(conn.try_clone().unwrap());
            let mut first_line = String::new();
            rdr.read_line(&mut first_line).unwrap();
            assert_eq!(first_line.trim(), r#"{"cmd":"start","source":"mic"}"#);

            conn.write_all(b"{\"type\":\"state\",\"running\":true,\"source\":\"mic\"}\n")
                .unwrap();
            conn.write_all("{\"type\":\"partial\",\"text\":\"正在输入测试\",\"seq\":1}\n".as_bytes())
                .unwrap();
            conn.flush().unwrap();
            std::thread::sleep(Duration::from_millis(40));
            conn.write_all("{\"type\":\"final\",\"text\":\"正在输入测试成功\",\"seq\":2}\n".as_bytes())
                .unwrap();
            conn.flush().unwrap();

            let mut second_line = String::new();
            let n = rdr.read_line(&mut second_line).unwrap();
            assert!(n > 0, "expected stop command before close");
            assert_eq!(second_line.trim(), r#"{"cmd":"stop"}"#);
        });

        st.set_asr_socket_path(Some(sock_path.clone()));
        st.outbox.clear();
        assert!(st.on_touch_down(0, vx, vy));
        assert!(st.on_touch_up(0));
        assert!(st.voice_active);

        let mut saw_partial = false;
        let mut saw_final = false;
        for _ in 0..120 {
            let _ = st.poll_asr();
            if st.voice_partial == "正在输入测试" {
                saw_partial = true;
            }
            if st.outbox.iter().any(|a| matches!(
                a,
                OutgoingAction::Fcitx(FcitxCmd::CommitString(s)) if s == "正在输入测试成功"
            )) {
                saw_final = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_partial, "expected partial preview update");
        assert!(saw_final, "expected final CommitString in outbox");
        assert!(st.voice_partial.is_empty());

        st.hide(false);
        assert!(!st.voice_active && !st.is_voice_connected());
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn hide_without_notify_clears_stale_composition_and_unfocused_ic_falls_back_to_offline_pinyin() {
        let mut st = OskState::new(1472, 920);
        st.prefs = OskPrefs::default();
        st.prefs.mode = KbMode::Side;
        st.lang = Lang::Zh;
        st.fcitx_online = true;
        st.fcitx_ic_focused = true;
        st.direct_text_sink = false;
        st.rebuild_geometry();
        st.show(true);
        st.slide_y.snap(0.0);

        // Simulate in-flight fcitx5 composition interrupted by focus-out (`hide(false)`):
        let _ = st.set_fcitx_preedit("ni".into());
        st.set_fcitx_candidates(vec!["你".into(), "泥".into()], false, false, 0);
        assert!(st.composing());
        st.hide(false);
        assert!(!st.composing(), "stale preedit/candidates must be cleared on hide(false)");

        // Re-open in Side mode -> outer digit `sd1` must type literal "1" and BackSpace must emit `ForwardKey("BackSpace")`!
        st.show(true);
        st.slide_y.snap(0.0);
        st.outbox.clear();
        let sd1_c = st.keys.iter().find(|k| k.id == "sd1").unwrap().rect.center();
        assert!(st.on_touch_down(1, sd1_c.0, sd1_c.1));
        assert!(st.on_touch_up(1));
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) if s == "1")));
        st.outbox.clear();
        st.do_delete();
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::ForwardKey(s)) if s == "BackSpace")));

        // When `fcitx5` reports no focused IC (`try_consume_unfocused_fallback_key`), Chinese Pinyin
        // seamlessly switches to built-in offline Pinyin and commits via `CommitString`!
        st.outbox.clear();
        assert!(st.try_consume_unfocused_fallback_key("n"));
        assert!(st.try_consume_unfocused_fallback_key("i"));
        assert!(!st.fcitx_ic_focused);
        assert!(st.composing() && !st.candidates.is_empty());
        assert!(st.try_consume_unfocused_fallback_key("space"));
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::CommitString(s)) if !s.is_empty())));
    }

    #[test]
    fn v2_regression_zh_capslock_and_shift_emit_uppercase_and_side_recovers_fcitx_channel() {
        // Bug #1: Caps Lock (`shift == 2`) & one-shot Shift (`shift == 1`) in Chinese mode (`Lang::Zh`)
        let mut st = clean_dock_state(1472, 920);
        st.lang = Lang::Zh;
        st.rebuild_geometry();

        st.last_shift_tap = None;
        tap_key(&mut st, 0, "sep");
        tap_key(&mut st, 0, "sep");
        assert_eq!(st.shift, 2, "double-tap Row-2 lead key in Zh mode (not composing) must engage CapsLock");
        assert_eq!(st.cap_of("a"), "A");
        st.outbox.clear();
        tap_key(&mut st, 0, "a");
        tap_key(&mut st, 0, "z");
        let typed: Vec<String> = st
            .outbox
            .iter()
            .filter_map(|a| match a {
                OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(typed, vec!["A", "Z"]);

        // Bug #3: In `KbMode::Side`, after a transient `fcitx_ic_focused = false` during ZUI window
        // resize, once composition finishes, the next letter MUST re-probe `FcitxCmd::TypeKey`
        // (`zwp_text_input_v3 -> zui-wm -> BridgeIME`) rather than staying trapped in offline XKB fallback.
        st.shift = 0;
        st.prefs.mode = KbMode::Side;
        st.rebuild_geometry();
        let _ = st.set_fcitx_ic_focused(false);
        st.internal_pinyin.clear();
        st.outbox.clear();
        let nk = st.keys.iter().find(|k| k.id == "n").unwrap().rect.center();
        assert!(st.on_touch_down(1, nk.0, nk.1));
        assert!(st.on_touch_up(1));
        assert!(st
            .outbox
            .iter()
            .any(|a| matches!(a, OutgoingAction::Fcitx(FcitxCmd::TypeKey(s)) if s == "n")));
    }

    #[test]
    fn side_symbols_panel_categories_lock_grid_and_bottom_actions_work() {
        let mut st = clean_dock_state(1472, 920);
        st.prefs.mode = KbMode::Side;
        st.prefs.sym_lock = false;
        st.rebuild_geometry();
        st.open_panel(PanelKind::Symbols);
        assert!(st.is_side_active());

        // Tap category 2 ("网络") in the 4×2 header grid and lock toggle (slot 7)
        let sg0 = SideSymbolsGeom::compute(&st.metrics, st.sym_cat);
        let (cx2, cy2) = sg0.cat_rects[2].center();
        assert!(st.on_touch_down(0, cx2, cy2));
        assert!(st.on_touch_up(0));
        assert_eq!(st.sym_cat, 2);

        let (lx, ly) = sg0.cat_rects[7].center();
        assert!(st.on_touch_down(0, lx, ly));
        assert!(st.on_touch_up(0));
        assert!(st.prefs.sym_lock);

        // Tap first symbol cell in category 2 (`https://` / URL prefix, 3-column layout)
        let sg2 = SideSymbolsGeom::compute(&st.metrics, st.sym_cat);
        assert_eq!(sg2.cols, 3);
        st.outbox.clear();
        let sx = sg2.grid_rect.x + sg2.cw * 0.5;
        let sy = sg2.grid_rect.y + sg2.ch * 0.5;
        assert!(st.on_touch_down(0, sx, sy));
        assert!(st.on_touch_up(0));
        assert_eq!(st.panel, PanelKind::Symbols, "sym_lock keeps panel open");
        assert!(!st.outbox.is_empty());

        // Tap bottom Back button (`bot_rects[0]`) -> closes panel
        let (bx, by) = sg2.bot_rects[0].center();
        assert!(st.on_touch_down(0, bx, by));
        assert!(st.on_touch_up(0));
        assert_eq!(st.panel, PanelKind::None);
    }
}
