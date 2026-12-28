// SPDX-License-Identifier: MIT
//! OriginOS frosted-glass caret-following IME candidate bar (`tb520fu-ime-popup`).
//!
//! Receives physical-keyboard Pinyin/Rime preedit & candidate tables via `fcitx5`'s
//! `kimpanel` D-Bus protocol (`org.kde.impanel` / `org.kde.impanel2`) and tracks the live
//! text caret at 120 Hz using:
//!   1. `tb520fu-shell`'s own text-field caret rect (App Search / Quick Note),
//!   2. Niri `0008` `TouchGateShm::ime_caret` (output-relative logical `zwp_text_input_v3` rect),
//!   3. `kimpanel` `SetSpotRect` / `UpdateSpotLocation` (XWayland fallback),
//!   4. Bottom-center screen fallback when an application reports no caret rectangle.

use cosmic_text::Align;
use tb520fu_osk::fcitx::{FcitxCmd, KimpanelEvent};
use tb520fu_osk::state::{CandidateOwner, OskState};
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Palette, Rgba};
use tb520fu_ui::spring::Spring1D;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::touch_gate::ImeCaretRect;
use tb520fu_ui::wayland::{KbFocus, LayerConfig, LayerKind};

const SHADOW_PAD: f32 = 14.0;
const CARD_RADIUS: f32 = 16.0;
const PAD_X: f32 = 10.0;
const PAD_Y: f32 = 7.0;
const PREEDIT_ROW_H: f32 = 26.0;
const CAND_ROW_H: f32 = 34.0;
const ROW_GAP: f32 = 5.0;
const CARET_GAP: f32 = 8.0;
const TOP_BAR_SAFE_Y: f32 = 52.0;
const EDGE_MARGIN: f32 = 14.0;
const MAX_CARD_W: f32 = 760.0;
const MIN_CARD_W: f32 = 168.0;

#[derive(Debug, Clone)]
pub enum ImeTapAction {
    Fcitx(FcitxCmd),
    SideOskSelect(usize),
    SideOskPage { next: bool },
}

#[derive(Debug, Clone)]
struct MeasuredCand {
    idx: usize,
    label: String,
    text: String,
    label_w: f32,
    text_w: f32,
    item_w: f32,
}

pub struct ImePopupState {
    pub enabled: bool,
    pub show_preedit: bool,
    pub show_aux: bool,
    pub show_lookup: bool,
    pub preedit: String,
    pub preedit_caret: i32,
    pub aux: String,
    pub labels: Vec<String>,
    pub candidates: Vec<String>,
    pub has_prev: bool,
    pub has_next: bool,
    pub cursor: i32,
    pub layout: i32,
    pub kimpanel_spot: Option<(i32, i32, i32, i32)>,
    owner: CandidateOwner,
    pub osk_page_start: usize,
    /// Horizontal space reserved on the right edge (e.g. `kb_w + 8` when `KbMode::Side` is open).
    pub right_reserved_w: f32,

    pub reveal: Spring1D,
    pos_x: f32,
    pos_y: f32,
    pos_inited: bool,
    placed_above: bool,

    pub card_w: f32,
    pub card_h: f32,
    pub surf_w: u32,
    pub surf_h: u32,
    pub margin_left: i32,
    pub margin_top: i32,
    last_cfg_key: Option<(i32, i32, u32, u32)>,

    measured_cands: Vec<MeasuredCand>,
    cand_hits: Vec<(usize, RectF)>,
    prev_hit: Option<RectF>,
    next_hit: Option<RectF>,
    pub dirty: bool,
}

impl Default for ImePopupState {
    fn default() -> Self {
        Self::new()
    }
}

impl ImePopupState {
    pub fn new() -> Self {
        let mut reveal = Spring1D::normalized(0.0, 34.0, 1.0);
        reveal.snap(0.0);
        Self {
            enabled: false,
            show_preedit: false,
            show_aux: false,
            show_lookup: false,
            preedit: String::new(),
            preedit_caret: -1,
            aux: String::new(),
            labels: Vec::new(),
            candidates: Vec::new(),
            has_prev: false,
            has_next: false,
            cursor: 0,
            layout: 0,
            kimpanel_spot: None,
            owner: CandidateOwner::PhysicalPopup,
            osk_page_start: 0,
            right_reserved_w: 0.0,
            reveal,
            pos_x: 0.0,
            pos_y: 0.0,
            pos_inited: false,
            placed_above: false,
            card_w: MIN_CARD_W,
            card_h: CAND_ROW_H + PAD_Y * 2.0,
            surf_w: (MIN_CARD_W + SHADOW_PAD * 2.0) as u32,
            surf_h: (CAND_ROW_H + PAD_Y * 2.0 + SHADOW_PAD * 2.0) as u32,
            margin_left: 24,
            margin_top: 80,
            last_cfg_key: None,
            measured_cands: Vec::new(),
            cand_hits: Vec::new(),
            prev_hit: None,
            next_hit: None,
            dirty: false,
        }
    }

    fn invalidate_hits(&mut self) {
        self.cand_hits.clear();
        self.prev_hit = None;
        self.next_hit = None;
    }

    pub fn clear(&mut self) {
        self.show_preedit = false;
        self.show_aux = false;
        self.show_lookup = false;
        self.preedit.clear();
        self.preedit_caret = -1;
        self.aux.clear();
        self.labels.clear();
        self.candidates.clear();
        self.has_prev = false;
        self.has_next = false;
        self.cursor = 0;
        self.invalidate_hits();
        self.measured_cands.clear();
        self.osk_page_start = 0;
        self.right_reserved_w = 0.0;
        self.kimpanel_spot = None;
        self.pos_inited = false;
        self.placed_above = false;
        self.last_cfg_key = None;
        self.reveal.snap(0.0);
        self.dirty = true;
    }

    /// Apply a `KimpanelEvent` from `fcitx5`. Returns `true` if visible state changed.
    pub fn apply_event(&mut self, ev: KimpanelEvent) -> bool {
        let affects_choices = matches!(ev, KimpanelEvent::LookupTable { .. } | KimpanelEvent::ShowLookupTable(_));
        let mut changed = false;
        match ev {
            KimpanelEvent::Enable(v) => {
                if self.enabled != v {
                    self.enabled = v;
                    changed = true;
                }
                if !v {
                    self.clear();
                    return true;
                }
            }
            KimpanelEvent::ShowPreedit(v) => {
                if self.show_preedit != v {
                    self.show_preedit = v;
                    changed = true;
                }
            }
            KimpanelEvent::ShowAux(v) => {
                if self.show_aux != v {
                    self.show_aux = v;
                    changed = true;
                }
            }
            KimpanelEvent::ShowLookupTable(v) => {
                if self.show_lookup != v {
                    self.show_lookup = v;
                    changed = true;
                }
            }
            KimpanelEvent::Preedit { text, .. } => {
                let capped = cap_utf8(&text, 1024);
                if self.preedit != capped {
                    self.preedit = capped;
                    changed = true;
                }
            }
            KimpanelEvent::PreeditCaret(pos) => {
                if self.preedit_caret != pos {
                    self.preedit_caret = pos;
                    changed = true;
                }
            }
            KimpanelEvent::Aux { text, .. } => {
                let capped = cap_utf8(&text, 512);
                if self.aux != capped {
                    self.aux = capped;
                    changed = true;
                }
            }
            KimpanelEvent::LookupTable {
                labels,
                candidates,
                has_prev,
                has_next,
                cursor,
                layout,
            } => {
                self.labels = labels.into_iter().take(32).map(|s| cap_utf8(&s, 32)).collect();
                self.candidates = candidates.into_iter().take(32).map(|s| cap_utf8(&s, 256)).collect();
                self.has_prev = has_prev;
                self.has_next = has_next;
                self.cursor = cursor;
                self.layout = layout;
                changed = true;
            }
            KimpanelEvent::LookupCursor(c) => {
                if self.cursor != c {
                    self.cursor = c;
                    changed = true;
                }
            }
            KimpanelEvent::SpotRect { x, y, w, h } => {
                let next = if x == 0 && y == 0 && w == 0 && h == 0 {
                    None
                } else {
                    Some((x, y, w.max(1), h.max(18)))
                };
                if self.kimpanel_spot != next {
                    self.kimpanel_spot = next;
                    changed = true;
                }
            }
        }
        if changed {
            if affects_choices {
                self.invalidate_hits();
            }
            self.dirty = true;
        }
        changed
    }

    // Retire the previous source before accepting even the first event of
    // a new composition. A hide event and a physical update can share a frame.
    fn select_owner(&mut self, owner: CandidateOwner) -> bool {
        if self.owner == owner {
            return false;
        }
        self.clear();
        self.owner = owner;
        true
    }

    pub fn route_event(&mut self, owner: CandidateOwner, ev: KimpanelEvent) -> bool {
        let changed = self.select_owner(owner);
        match owner {
            CandidateOwner::Suppressed => changed,
            CandidateOwner::PhysicalPopup => self.apply_event(ev) || changed,
            _ if matches!(ev, KimpanelEvent::SpotRect { .. }) => self.apply_event(ev) || changed,
            _ => changed,
        }
    }

    pub fn route_tap(&self, owner: CandidateOwner, x: f32, y: f32) -> Option<ImeTapAction> {
        if owner != self.owner || !self.is_active(false) || !self.is_visible() {
            return None;
        }
        self.on_tap_action(x, y)
    }

    pub fn sync_candidates(&mut self, osk: &OskState, locked: bool) -> bool {
        let owner = osk.candidate_owner(locked);
        let mut changed = self.select_owner(owner);
        if owner != CandidateOwner::SidePopup {
            return changed;
        }
        let target_reserved = osk.metrics.kb_w + 8.0;
        changed |= (self.right_reserved_w - target_reserved).abs() > 0.5;
        self.right_reserved_w = target_reserved;

        if !osk.composing() {
            if self.show_preedit
                || self.show_lookup
                || !self.preedit.is_empty()
                || !self.candidates.is_empty()
            {
                self.show_preedit = false;
                self.show_aux = false;
                self.show_lookup = false;
                self.preedit.clear();
                self.preedit_caret = -1;
                self.aux.clear();
                self.labels.clear();
                self.candidates.clear();
                self.has_prev = false;
                self.has_next = false;
                self.cursor = 0;
                self.osk_page_start = 0;
                self.dirty = true;
                return true;
            }
            if changed {
                self.dirty = true;
            }
            return changed;
        }

        let (start, end, has_prev, has_next) = osk.side_cand_window();
        let show_pre = !osk.preedit.is_empty();
        let show_lkp = end > start;
        let slice = &osk.candidates[start..end];
        let capped_pre = cap_utf8(&osk.preedit, 1024);
        let cursor = if !show_lkp {
            0
        } else if start == 0 {
            osk.cand_cursor.clamp(0, (end - start) as i32 - 1)
        } else {
            0
        };

        let cands_same = self.candidates.len() == slice.len()
            && self
                .candidates
                .iter()
                .zip(slice.iter())
                .all(|(a, b)| a == &cap_utf8(b, 256));

        if !self.enabled
            || self.show_preedit != show_pre
            || self.show_aux
            || self.show_lookup != show_lkp
            || self.preedit != capped_pre
            || self.osk_page_start != start
            || self.has_prev != has_prev
            || self.has_next != has_next
            || self.cursor != cursor
            || !cands_same
        {
            self.enabled = true;
            self.show_preedit = show_pre;
            self.show_aux = false;
            self.show_lookup = show_lkp;
            self.preedit = capped_pre;
            self.preedit_caret = self.preedit.len() as i32;
            self.aux.clear();
            self.osk_page_start = start;
            self.candidates = slice.iter().map(|s| cap_utf8(s, 256)).collect();
            self.labels = (1..=self.candidates.len())
                .map(|i| format!("{i}."))
                .collect();
            self.has_prev = has_prev;
            self.has_next = has_next;
            self.cursor = cursor;
            changed = true;
        }

        if changed {
            self.invalidate_hits();
            self.dirty = true;
        }
        changed
    }

    #[inline]
    pub fn has_preedit_row(&self) -> bool {
        (self.show_preedit && !self.preedit.is_empty()) || (self.show_aux && !self.aux.is_empty())
    }

    #[inline]
    pub fn has_cand_row(&self) -> bool {
        self.show_lookup && !self.candidates.is_empty()
    }

    /// True when the floating candidate bar should be shown.
    /// Automatically suppressed whenever the on-screen touch keyboard is open (OSK has its own strip).
    #[inline]
    pub fn is_active(&self, touch_osk_shown: bool) -> bool {
        self.owner.allows_popup() && !touch_osk_shown && (self.has_cand_row() || self.has_preedit_row())
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        self.reveal.target > 0.01 || self.reveal.pos > 0.02
    }

    #[inline]
    pub fn is_animating(&self) -> bool {
        self.reveal.is_animating()
    }

    /// Measure dynamic card width/height for current preedit & candidates.
    pub fn measure_layout(&mut self, text: &mut TextEngine, scale: f32, screen_w: f32) {
        let eff_w = (screen_w - self.right_reserved_w)
            .max(MIN_CARD_W + EDGE_MARGIN * 2.0 + SHADOW_PAD * 2.0);
        let max_w = (eff_w - EDGE_MARGIN * 2.0 - SHADOW_PAD * 2.0)
            .clamp(MIN_CARD_W, MAX_CARD_W);
        let max_inner_w = (max_w - PAD_X * 2.0).max(120.0);

        let has_pre = self.has_preedit_row();
        let has_cand = self.has_cand_row();

        let mut pre_row_w = 0.0_f32;
        if has_pre {
            // Badge ("拼", 22px) + gap (7px) + preedit text + optional aux
            pre_row_w = 22.0 + 7.0;
            if self.show_preedit && !self.preedit.is_empty() {
                let (pw, _) = text.measure(&self.preedit, 13.6, FontWeight::Medium, scale);
                pre_row_w += pw + 10.0;
            }
            if self.show_aux && !self.aux.is_empty() {
                let (aw, _) = text.measure(&self.aux, 12.4, FontWeight::Normal, scale);
                pre_row_w += aw + 8.0;
            }
        }

        self.measured_cands.clear();
        let mut cand_row_w = 0.0_f32;
        if has_cand {
            let nav_w = if self.has_prev || self.has_next {
                56.0
            } else {
                0.0
            };
            let budget = (max_inner_w - nav_w).max(120.0);
            let mut x = 0.0_f32;
            for (idx, word) in self.candidates.iter().enumerate() {
                let lbl = self
                    .labels
                    .get(idx)
                    .map(|s| s.trim().trim_end_matches('.').to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| (idx + 1).to_string());
                let (lw, _) = text.measure(&lbl, 11.4, FontWeight::SemiBold, scale);
                let (tw, _) = text.measure(word, 15.2, FontWeight::Medium, scale);
                let raw_item_w = (9.0 + lw + 4.5 + tw + 9.5).ceil();
                let gap = if self.measured_cands.is_empty() { 0.0 } else { 4.0 };
                if !self.measured_cands.is_empty() && x + gap + raw_item_w > budget {
                    break;
                }
                let item_w = raw_item_w.min(budget);
                x += gap + item_w;
                self.measured_cands.push(MeasuredCand {
                    idx,
                    label: lbl,
                    text: word.clone(),
                    label_w: lw,
                    text_w: tw,
                    item_w,
                });
            }
            cand_row_w = x + nav_w;
        }

        let inner_w = pre_row_w.max(cand_row_w).clamp(MIN_CARD_W - PAD_X * 2.0, max_inner_w);
        let card_w = (inner_w + PAD_X * 2.0).ceil();
        let mut card_h = PAD_Y * 2.0;
        if has_pre {
            card_h += PREEDIT_ROW_H;
        }
        if has_pre && has_cand {
            card_h += ROW_GAP + 1.0;
        }
        if has_cand {
            card_h += CAND_ROW_H;
        }
        if !has_pre && !has_cand {
            card_h = CAND_ROW_H + PAD_Y * 2.0;
        }

        self.card_w = card_w;
        self.card_h = card_h.ceil();
        self.surf_w = (self.card_w + SHADOW_PAD * 2.0).ceil() as u32;
        self.surf_h = (self.card_h + SHADOW_PAD * 2.0).ceil() as u32;
    }

    /// Resolve anchor position and advance reveal/glide animations.
    /// Returns `(needs_reconfigure, needs_redraw, should_unmap)`.
    pub fn tick(
        &mut self,
        dt: f32,
        touch_osk_shown: bool,
        screen_w: f32,
        screen_h: f32,
        shell_caret: Option<(i32, i32, i32, i32)>,
        shm_caret: Option<ImeCaretRect>,
    ) -> (bool, bool, bool) {
        let active = self.is_active(touch_osk_shown);
        if !active {
            // Dismiss immediately on candidate commit / focus loss instead of fading out an empty
            // 168x48 glass card + full-strength compositor blur region for ~170ms.
            let was_shown = self.reveal.pos > 0.0
                || self.reveal.target > 0.0
                || self.last_cfg_key.is_some()
                || self.dirty;
            self.invalidate_hits();
            self.reveal.snap(0.0);
            self.pos_inited = false;
            self.placed_above = false;
            self.last_cfg_key = None;
            self.dirty = false;
            return (false, false, was_shown);
        }

        if (self.reveal.target - 1.0).abs() > 0.01 {
            self.reveal.set_target(1.0);
            self.dirty = true;
        }

        let was_anim = self.reveal.is_animating();
        let still_anim = self.reveal.step(dt);
        let mut redraw = self.dirty || was_anim || still_anim;
        let mut reconfig = false;

        let (tx, ty) =
            self.compute_target_card_pos(screen_w, screen_h, shell_caret, shm_caret);
        let jump = if self.pos_inited {
            (tx - self.pos_x).hypot(ty - self.pos_y)
        } else {
            f32::MAX
        };
        if !self.pos_inited || jump > 220.0 {
            self.pos_x = tx;
            self.pos_y = ty;
            self.pos_inited = true;
        } else if jump > 0.5 {
            let k = 1.0 - (-26.0 * dt).exp();
            self.pos_x += (tx - self.pos_x) * k;
            self.pos_y += (ty - self.pos_y) * k;
            if (tx - self.pos_x).hypot(ty - self.pos_y) <= 0.6 {
                self.pos_x = tx;
                self.pos_y = ty;
            }
            redraw = true;
        }

        let next_ml = (self.pos_x - SHADOW_PAD).round().max(0.0) as i32;
        let next_mt = (self.pos_y - SHADOW_PAD).round().max(0.0) as i32;
        let key = (next_ml, next_mt, self.surf_w, self.surf_h);
        if self.last_cfg_key != Some(key) {
            self.margin_left = next_ml;
            self.margin_top = next_mt;
            self.last_cfg_key = Some(key);
            reconfig = true;
            redraw = true;
        }

        self.dirty = false;
        (reconfig, redraw, false)
    }

    fn compute_target_card_pos(
        &mut self,
        screen_w: f32,
        screen_h: f32,
        shell_caret: Option<(i32, i32, i32, i32)>,
        shm_caret: Option<ImeCaretRect>,
    ) -> (f32, f32) {
        let eff_w = (screen_w - self.right_reserved_w).max(self.card_w + SHADOW_PAD * 2.0 + 8.0);
        let min_x = SHADOW_PAD + 4.0;
        let max_x = (eff_w - self.card_w - SHADOW_PAD - 4.0).max(min_x);
        let min_y = TOP_BAR_SAFE_Y;
        let max_y = (screen_h - self.card_h - SHADOW_PAD - 6.0).max(min_y);

        let anchor = shell_caret
            .or_else(|| shm_caret.map(|c| (c.x, c.y, c.w, c.h)))
            .or_else(|| self.kimpanel_spot.filter(|&(x, y, _, _)| x > 0 || y > 0));

        if let Some((cx, cy, _cw, ch)) = anchor {
            let line_h = (ch.max(20) as f32).min(64.0);
            let below_y = (cy as f32) + line_h + CARET_GAP;
            let above_y = (cy as f32) - self.card_h - CARET_GAP;

            if !self.placed_above && below_y + self.card_h > screen_h - EDGE_MARGIN && above_y >= min_y
            {
                self.placed_above = true;
            } else if self.placed_above && above_y < min_y {
                self.placed_above = false;
            }

            let y = if self.placed_above { above_y } else { below_y };
            let x = (cx as f32 - 12.0).clamp(min_x, max_x);
            (x, y.clamp(min_y, max_y))
        } else {
            self.placed_above = false;
            let x = ((eff_w - self.card_w) * 0.5).clamp(min_x, max_x);
            let y = (screen_h - self.card_h - 46.0).clamp(min_y, max_y);
            (x, y)
        }
    }

    pub fn layer_cfg(&self) -> LayerConfig {
        LayerConfig {
            layer: LayerKind::Overlay,
            anchor_top: true,
            anchor_bottom: false,
            anchor_left: true,
            anchor_right: false,
            width: self.surf_w.max(64),
            height: self.surf_h.max(48),
            exclusive_zone: -1,
            margin_top: self.margin_top.max(0),
            margin_right: 0,
            margin_bottom: 0,
            margin_left: self.margin_left.max(0),
            kb_focus: KbFocus::None,
        }
    }

    /// Render the OriginOS frosted-glass candidate bar into `canvas`.
    /// Returns the interactive input-region rectangle in surface-local logical coordinates.
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextEngine,
        pal: &Palette,
    ) -> Vec<RectF> {
        self.invalidate_hits();
        canvas.clear(Rgba::TRANSPARENT);

        let alpha = self.reveal.pos.clamp(0.0, 1.0);
        let has_pre = self.has_preedit_row();
        let has_cand = self.has_cand_row();
        if alpha <= 0.01 || (!has_pre && !has_cand) {
            return Vec::new();
        }

        let y_shift = (1.0 - alpha) * if self.placed_above { 6.0 } else { -6.0 };
        let card = RectF::new(SHADOW_PAD, SHADOW_PAD + y_shift, self.card_w, self.card_h);

        canvas.draw_glass_shadow(card, CARD_RADIUS, 11.0, 4.0, 0.32 * alpha);
        if pal.glass {
            canvas.fill_glass_corners_styled(
                card,
                [CARD_RADIUS; 4],
                pal,
                pal.glass_tint,
                pal.glass_rim,
                pal.glass_sheen,
                alpha,
            );
        } else {
            canvas.fill_round_rect(card, CARD_RADIUS, pal.card.with_alpha(alpha));
            canvas.stroke_round_rect(card, CARD_RADIUS, 1.0, pal.hair.with_alpha(alpha));
        }

        let mut cy = card.y + PAD_Y;
        let inner_x = card.x + PAD_X;
        let inner_w = (card.w - PAD_X * 2.0).max(40.0);

        if has_pre {
            // Compact "拼" badge pill
            let badge = RectF::new(inner_x, cy + (PREEDIT_ROW_H - 18.0) * 0.5, 22.0, 18.0);
            canvas.fill_round_rect(badge, 6.0, pal.acc_soft.with_alpha(alpha));
            text.draw_in_rect(
                canvas,
                "拼",
                badge,
                11.0,
                FontWeight::SemiBold,
                pal.acc_ink.with_alpha(alpha),
                Align::Center,
            );

            let mut px = badge.x + badge.w + 7.0;
            if self.show_preedit && !self.preedit.is_empty() {
                let avail_w = (inner_x + inner_w - px).max(20.0);
                let (pw, _) = text.measure(&self.preedit, 13.6, FontWeight::Medium, canvas.scale);
                text.draw_ellipsized(
                    canvas,
                    &self.preedit,
                    RectF::new(px, cy, avail_w, PREEDIT_ROW_H),
                    13.6,
                    FontWeight::Medium,
                    pal.ink.with_alpha(alpha),
                    Align::Left,
                );
                // Draw live accent caret bar at `preedit_caret` byte offset
                let caret_x = if self.preedit_caret >= 0 {
                    let mut byte_idx = (self.preedit_caret as usize).min(self.preedit.len());
                    while byte_idx > 0 && !self.preedit.is_char_boundary(byte_idx) {
                        byte_idx -= 1;
                    }
                    let prefix = &self.preedit[..byte_idx];
                    let (pre_w, _) = text.measure(prefix, 13.6, FontWeight::Medium, canvas.scale);
                    (px + pre_w + 1.0).min(inner_x + inner_w - 2.0)
                } else {
                    (px + pw + 1.5).min(inner_x + inner_w - 2.0)
                };
                canvas.fill_round_rect(
                    RectF::new(caret_x, cy + 5.0, 1.8, PREEDIT_ROW_H - 10.0),
                    0.9,
                    pal.acc.with_alpha(0.92 * alpha),
                );
                px += pw + 10.0;
            }

            if self.show_aux && !self.aux.is_empty() {
                let avail_w = (inner_x + inner_w - px).max(0.0);
                if avail_w > 14.0 {
                    text.draw_ellipsized(
                        canvas,
                        &self.aux,
                        RectF::new(px, cy, avail_w, PREEDIT_ROW_H),
                        12.2,
                        FontWeight::Normal,
                        pal.ink3.with_alpha(alpha),
                        Align::Left,
                    );
                }
            }

            cy += PREEDIT_ROW_H;
            if has_cand {
                let sep_y = cy + ROW_GAP * 0.5;
                canvas.fill_rect(
                    RectF::new(inner_x, sep_y, inner_w, 1.0),
                    pal.sep.with_alpha(0.65 * alpha),
                );
                cy += ROW_GAP + 1.0;
            }
        }

        if has_cand {
            let mut x = inner_x;
            let pill_h = 30.0;
            let pill_y = cy + (CAND_ROW_H - pill_h) * 0.5;
            for item in &self.measured_cands {
                let is_active = self.cursor >= 0 && item.idx == self.cursor as usize;
                let r = RectF::new(x, pill_y, item.item_w, pill_h);
                if is_active {
                    canvas.fill_round_rect(r, 10.0, pal.acc.with_alpha(alpha));
                    // Subtle glass top lip on the active highlight pill
                    canvas.stroke_round_rect(
                        r,
                        10.0,
                        1.0,
                        Rgba::WHITE.with_alpha(if pal.light { 0.25 } else { 0.18 } * alpha),
                    );
                }
                let lbl_col = if is_active {
                    Rgba::WHITE.with_alpha(0.80 * alpha)
                } else {
                    pal.ink3.with_alpha(alpha)
                };
                let txt_col = if is_active {
                    Rgba::WHITE.with_alpha(alpha)
                } else {
                    pal.ink.with_alpha(alpha)
                };
                text.draw_in_rect(
                    canvas,
                    &item.label,
                    RectF::new(r.x + 8.5, r.y + 0.5, item.label_w + 2.0, r.h),
                    11.4,
                    FontWeight::SemiBold,
                    lbl_col,
                    Align::Left,
                );
                let text_avail_w = (item.text_w + 4.0).min((r.w - (8.5 + item.label_w + 4.5 + 7.5)).max(16.0));
                text.draw_ellipsized(
                    canvas,
                    &item.text,
                    RectF::new(
                        r.x + 8.5 + item.label_w + 4.5,
                        r.y,
                        text_avail_w,
                        r.h,
                    ),
                    15.2,
                    if is_active {
                        FontWeight::SemiBold
                    } else {
                        FontWeight::Medium
                    },
                    txt_col,
                    Align::Left,
                );
                self.cand_hits.push((item.idx, r));
                x += item.item_w + 4.0;
            }

            if self.has_prev || self.has_next {
                let btn_s = 24.0;
                let btn_y = cy + (CAND_ROW_H - btn_s) * 0.5;
                let next_r = RectF::new(inner_x + inner_w - btn_s, btn_y, btn_s, btn_s);
                let prev_r = RectF::new(next_r.x - btn_s - 4.0, btn_y, btn_s, btn_s);

                for (r, enabled, glyph, slot) in [
                    (prev_r, self.has_prev, "‹", &mut self.prev_hit),
                    (next_r, self.has_next, "›", &mut self.next_hit),
                ] {
                    if enabled {
                        canvas.fill_round_rect(r, 8.0, pal.chip.with_alpha(0.75 * alpha));
                        *slot = Some(r);
                    }
                    text.draw_in_rect(
                        canvas,
                        glyph,
                        r,
                        16.0,
                        FontWeight::SemiBold,
                        if enabled {
                            pal.ink.with_alpha(0.90 * alpha)
                        } else {
                            pal.ink3.with_alpha(0.35 * alpha)
                        },
                        Align::Center,
                    );
                }
            }
        }

        vec![card]
    }

    /// Hit-test a touch/pointer tap inside the candidate bar surface, distinguishing
    /// physical-keyboard `Kimpanel` mode vs. `KbMode::Side` touch OSK bridge mode.
    pub fn on_tap_action(&self, x: f32, y: f32) -> Option<ImeTapAction> {
        if self.prev_hit.is_some_and(|r| r.contains(x, y)) {
            return Some(if self.owner == CandidateOwner::SidePopup {
                ImeTapAction::SideOskPage { next: false }
            } else {
                ImeTapAction::Fcitx(FcitxCmd::KimpanelPage { next: false })
            });
        }
        if self.next_hit.is_some_and(|r| r.contains(x, y)) {
            return Some(if self.owner == CandidateOwner::SidePopup {
                ImeTapAction::SideOskPage { next: true }
            } else {
                ImeTapAction::Fcitx(FcitxCmd::KimpanelPage { next: true })
            });
        }
        for &(idx, r) in &self.cand_hits {
            if r.contains(x, y) {
                return Some(if self.owner == CandidateOwner::SidePopup {
                    ImeTapAction::SideOskSelect(self.osk_page_start + idx)
                } else {
                    ImeTapAction::Fcitx(FcitxCmd::KimpanelSelect(idx as i32))
                });
            }
        }
        None
    }

    /// Hit-test a touch/pointer tap inside the candidate bar surface (Kimpanel mode).
    pub fn on_tap(&self, x: f32, y: f32) -> Option<FcitxCmd> {
        match self.on_tap_action(x, y) {
            Some(ImeTapAction::Fcitx(cmd)) => Some(cmd),
            _ => None,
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
mod g25_fix_05_tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    #[test]
    fn ultra_wide_first_candidate_never_hijacks_next_page_button() {
        let mut p = ImePopupState::new();
        p.apply_event(KimpanelEvent::Enable(true));
        p.apply_event(KimpanelEvent::ShowLookupTable(true));
        p.apply_event(KimpanelEvent::LookupTable {
            labels: vec!["1.".into()],
            candidates: vec!["这是一条长度超过整个候选栏宽度的超长整句拼音候选词条目用于回归测试".into()],
            has_prev: false,
            has_next: true,
            cursor: 0,
            layout: 0,
        });
        p.reveal.snap(1.0);
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 640.0);
        let pal = Palette::for_skin(Skin::GlassDark);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        let _ = p.render(&mut canvas, &mut text, &pal);

        let (nx, ny) = p.next_hit.expect("next button").center();
        assert!(matches!(p.on_tap(nx, ny), Some(FcitxCmd::KimpanelPage { next: true })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb520fu_ui::color::Skin;

    fn sample_popup() -> ImePopupState {
        let mut p = ImePopupState::new();
        p.apply_event(KimpanelEvent::Enable(true));
        p.apply_event(KimpanelEvent::ShowPreedit(true));
        p.apply_event(KimpanelEvent::ShowLookupTable(true));
        p.apply_event(KimpanelEvent::Preedit {
            text: "ni'hao".into(),
            attr: String::new(),
        });
        p.apply_event(KimpanelEvent::PreeditCaret(6));
        p.apply_event(KimpanelEvent::LookupTable {
            labels: vec!["1.".into(), "2.".into(), "3.".into(), "4.".into(), "5.".into()],
            candidates: vec![
                "你好".into(),
                "拟好".into(),
                "尼豪".into(),
                "霓虹".into(),
                "逆行".into(),
            ],
            has_prev: false,
            has_next: true,
            cursor: 0,
            layout: 2,
        });
        p
    }

    #[test]
    fn suppresses_when_touch_osk_is_shown() {
        let p = sample_popup();
        assert!(p.is_active(false));
        assert!(!p.is_active(true));
    }

    #[test]
    fn places_below_caret_and_flips_above_near_bottom_edge() {
        let mut p = sample_popup();
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);

        // Caret in upper-middle area -> placed below caret
        let caret_mid = ImeCaretRect {
            x: 320,
            y: 260,
            w: 2,
            h: 24,
            seq: 1,
        };
        let (reconf, _, _) = p.tick(0.016, false, 1472.0, 920.0, None, Some(caret_mid));
        assert!(reconf);
        assert!(!p.placed_above);
        assert!(p.margin_top as f32 + SHADOW_PAD > (caret_mid.y + caret_mid.h) as f32);

        // Caret near bottom edge -> flips cleanly above caret
        let caret_bot = ImeCaretRect {
            x: 1380,
            y: 880,
            w: 2,
            h: 24,
            seq: 2,
        };
        let (reconf2, _, _) = p.tick(0.016, false, 1472.0, 920.0, None, Some(caret_bot));
        assert!(reconf2);
        assert!(p.placed_above);
        // Clamped within right screen edge
        assert!((p.margin_left as f32) + (p.surf_w as f32) <= 1472.0);
        // Above caret
        assert!((p.margin_top as f32) + SHADOW_PAD + p.card_h <= caret_bot.y as f32);
    }

    #[test]
    fn hit_tests_candidates_and_pagination() {
        let mut p = sample_popup();
        p.reveal.snap(1.0);
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        let pal = Palette::for_skin(Skin::GlassDark);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        let regions = p.render(&mut canvas, &mut text, &pal);
        assert_eq!(regions.len(), 1);
        assert_eq!(p.cand_hits.len(), 5);

        let (_, second_rect) = p.cand_hits[1];
        let (cx, cy) = second_rect.center();
        assert!(matches!(p.on_tap(cx, cy), Some(FcitxCmd::KimpanelSelect(1))));

        let next_r = p.next_hit.expect("next button should exist");
        let (nx, ny) = next_r.center();
        assert!(matches!(
            p.on_tap(nx, ny),
            Some(FcitxCmd::KimpanelPage { next: true })
        ));
        assert!(p.prev_hit.is_none());
    }

    #[test]
    fn commit_unmaps_immediately_without_empty_ghost_card() {
        let mut p = sample_popup();
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        let (reconf, rd, unmap) = p.tick(0.016, false, 1472.0, 920.0, None, None);
        assert!(reconf && rd && !unmap);
        p.reveal.snap(1.0);

        // Simulate fcitx5 committing the chosen candidate
        p.apply_event(KimpanelEvent::ShowAux(false));
        p.apply_event(KimpanelEvent::ShowPreedit(false));
        p.apply_event(KimpanelEvent::LookupTable {
            labels: Vec::new(),
            candidates: Vec::new(),
            has_prev: false,
            has_next: false,
            cursor: -1,
            layout: 0,
        });
        p.apply_event(KimpanelEvent::ShowLookupTable(false));

        let (reconf2, rd2, unmap2) = p.tick(0.008, false, 1472.0, 920.0, None, None);
        assert!(!reconf2);
        assert!(!rd2);
        assert!(unmap2, "commit must trigger immediate unmap on the same tick");
        assert!(!p.is_visible());
        assert!(!p.is_animating());

        // Subsequent idle tick must be a no-op
        let (reconf3, rd3, unmap3) = p.tick(0.008, false, 1472.0, 920.0, None, None);
        assert!(!reconf3 && !rd3 && !unmap3);

        // Defense-in-depth: even if render() were forced with alpha > 0, empty content draws nothing
        p.reveal.snap(0.8);
        let pal = Palette::for_skin(Skin::GlassLight);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        let regions = p.render(&mut canvas, &mut text, &pal);
        assert!(regions.is_empty());
        assert!(canvas.instances.is_empty());
        assert!(canvas.blur_rects.is_empty());
    }

    #[test]
    fn preedit_caret_clamps_multibyte_utf8_mid_codepoint_offsets() {
        let mut p = ImePopupState::new();
        p.apply_event(KimpanelEvent::Enable(true));
        p.apply_event(KimpanelEvent::ShowPreedit(true));
        p.apply_event(KimpanelEvent::Preedit { text: "你好🦀ni".into(), attr: String::new() });
        p.reveal.snap(1.0);
        let mut text = TextEngine::new();
        let pal = Palette::for_skin(Skin::GlassDark);
        p.measure_layout(&mut text, 2.0, 1472.0);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        for bad_offset in [-5, 0, 1, 2, 4, 7, 8, 9, 999] {
            p.apply_event(KimpanelEvent::PreeditCaret(bad_offset));
            assert_eq!(p.render(&mut canvas, &mut text, &pal).len(), 1);
        }
    }

    #[test]
    fn side_osk_bridge_syncs_pages_clamps_clear_of_right_keyboard_and_dispatches_taps() {
        use tb520fu_osk::layouts::KbMode;
        let mut osk = OskState::new(1472, 920);
        osk.prefs.mode = KbMode::Side;
        osk.rebuild_geometry();
        osk.show(true);
        osk.set_fcitx_preedit("zhong'wen".into());
        osk.set_fcitx_candidates(
            (1..=10).map(|i| format!("候选{i}")).collect(),
            false,
            false,
            0,
        );
        assert!(osk.step_side_cand_page(true)); // page 1 -> indices 7..10

        let mut p = ImePopupState::new();
        assert!(p.sync_candidates(&osk, false));
        assert_eq!(p.owner, CandidateOwner::SidePopup);
        assert_eq!(p.osk_page_start, 7);
        assert_eq!(p.candidates.len(), 3);
        assert!(p.has_prev && !p.has_next);

        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        // Caret right next to the right-docked vertical OSK (`x = 1120`) must stay strictly left of `1472 - kb_w`
        let caret = ImeCaretRect {
            x: 1120,
            y: 300,
            w: 2,
            h: 24,
            seq: 1,
        };
        let (reconf, _, unmap) = p.tick(0.016, false, 1472.0, 920.0, None, Some(caret));
        assert!(reconf && !unmap);
        let card_right = (p.margin_left as f32) + SHADOW_PAD + p.card_w;
        assert!(
            card_right <= 1472.0 - osk.metrics.kb_w + 1.0,
            "card_right={card_right} must not overlap side OSK left={}",
            1472.0 - osk.metrics.kb_w
        );

        p.reveal.snap(1.0);
        let pal = Palette::for_skin(Skin::GlassDark);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        let _ = p.render(&mut canvas, &mut text, &pal);
        let (_, second_r) = p.cand_hits[1];
        let (cx, cy) = second_r.center();
        assert!(matches!(
            p.on_tap_action(cx, cy),
            Some(ImeTapAction::SideOskSelect(8))
        ));
        let (px, py) = p.prev_hit.expect("prev button").center();
        assert!(matches!(
            p.on_tap_action(px, py),
            Some(ImeTapAction::SideOskPage { next: false })
        ));
    }

    #[test]
    fn narrow_screen_truncates_excess_candidates_within_max_card_width() {
        let mut p = sample_popup();
        p.apply_event(KimpanelEvent::LookupTable {
            labels: (1..=12).map(|i| format!("{i}.")).collect(),
            candidates: (1..=12).map(|i| format!("超长候选词组测试条目第{i}项")).collect(),
            has_prev: true,
            has_next: true,
            cursor: 0,
            layout: 0,
        });
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 480.0);
        assert!(!p.measured_cands.is_empty() && p.measured_cands.len() < 12);
        assert!(p.card_w <= MAX_CARD_W);
    }

    #[test]
    fn spot_rect_zero_clears_anchor_and_shell_caret_takes_priority() {
        let mut p = sample_popup();
        assert!(p.apply_event(KimpanelEvent::SpotRect { x: 400, y: 300, w: 0, h: 4 }));
        assert_eq!(p.kimpanel_spot, Some((400, 300, 1, 18)));
        assert!(p.apply_event(KimpanelEvent::SpotRect { x: 0, y: 0, w: 0, h: 0 }));
        assert_eq!(p.kimpanel_spot, None);

        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        p.apply_event(KimpanelEvent::SpotRect { x: 900, y: 500, w: 2, h: 24 });
        let shm = ImeCaretRect { x: 600, y: 400, w: 2, h: 24, seq: 1 };
        let _ = p.tick(0.016, false, 1472.0, 920.0, Some((120, 160, 2, 24)), Some(shm));
        assert!(p.margin_left < 200);
    }

    #[test]
    fn enable_false_clears_all_state_and_disabled_prev_button_ignores_tap() {
        let mut p = sample_popup();
        p.reveal.snap(1.0);
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        let pal = Palette::for_skin(Skin::GlassLight);
        let mut canvas = Canvas::new(p.surf_w * 2, p.surf_h * 2, 2.0);
        let _ = p.render(&mut canvas, &mut text, &pal);

        let next_r = p.next_hit.expect("next_hit");
        assert!(p.on_tap(next_r.x - 14.0, next_r.y + 12.0).is_none());
        assert!(p.apply_event(KimpanelEvent::Enable(false)));
        assert!(!p.enabled && p.preedit.is_empty() && p.candidates.is_empty() && !p.is_visible());
    }

    #[test]
    fn large_caret_jump_snaps_immediately_while_small_move_glides() {
        let mut p = sample_popup();
        let mut text = TextEngine::new();
        p.measure_layout(&mut text, 2.0, 1472.0);
        let _ = p.tick(0.016, false, 1472.0, 920.0, Some((200, 200, 2, 24)), None);
        let x0 = p.pos_x;
        let _ = p.tick(0.016, false, 1472.0, 920.0, Some((240, 200, 2, 24)), None);
        assert!(p.pos_x > x0 && p.pos_x < x0 + 39.5);
        let _ = p.tick(0.016, false, 1472.0, 920.0, Some((900, 200, 2, 24)), None);
        assert!((p.pos_x - (900.0 - 12.0)).abs() < 1.0);
    }

}

#[cfg(test)]
mod owner_tests {
    use super::*;
    use tb520fu_osk::layouts::KbMode;
    use tb520fu_osk::state::PanelKind;

    fn typing(mode: KbMode) -> OskState {
        let mut osk = OskState::new(1472, 920);
        osk.prefs.mode = mode;
        osk.rebuild_geometry();
        osk.show(true);
        osk.set_fcitx_preedit("wen".into());
        osk.set_fcitx_candidates(vec!["文".into()], false, false, 0);
        osk
    }

    #[test]
    fn embedded_candidates_exclude_physical_and_side_popups() {
        for mode in [KbMode::Dock, KbMode::Split, KbMode::Float] {
            let osk = typing(mode);
            let mut popup = ImePopupState::new();
            assert!(osk.uses_top_band_candidates());
            let owner = osk.candidate_owner(false);
            popup.route_event(owner, KimpanelEvent::ShowLookupTable(true));
            popup.sync_candidates(&osk, false);
            assert!(!popup.is_active(false));
            assert!(!popup.show_lookup);
            assert!(popup.candidates.is_empty());
        }
    }

    #[test]
    fn rotating_side_composition_changes_owner_without_losing_text() {
        let mut osk = typing(KbMode::Side);
        let mut popup = ImePopupState::new();
        popup.sync_candidates(&osk, false);
        assert!(popup.is_active(false) && !osk.uses_top_band_candidates());
        osk.set_screen_size(920, 1472);
        popup.sync_candidates(&osk, false);
        assert!(!popup.is_active(false) && osk.uses_top_band_candidates());
        assert_eq!(popup.right_reserved_w, 0.0);
        osk.panel = PanelKind::Candidates;
        osk.set_screen_size(1472, 920);
        popup.sync_candidates(&osk, false);
        assert_eq!(osk.panel, PanelKind::None);
        assert_eq!(popup.candidates, ["文"]);
        assert!(popup.is_active(false) && !osk.uses_top_band_candidates());
    }

    #[test]
    fn physical_update_in_the_same_frame_as_side_hide_survives() {
        let mut osk = typing(KbMode::Side);
        let mut popup = ImePopupState::new();
        popup.sync_candidates(&osk, false);
        osk.hide(false);
        let owner = osk.candidate_owner(false);
        popup.route_event(owner, KimpanelEvent::ShowPreedit(true));
        popup.route_event(owner, KimpanelEvent::Preedit { text: "pin".into(), attr: String::new() });
        popup.sync_candidates(&osk, false);
        assert_eq!(popup.preedit, "pin");
        assert!(popup.candidates.is_empty() && popup.is_active(false));
    }

    #[test]
    fn suppressed_owner_revokes_old_input_and_ignores_new_events() {
        let osk = typing(KbMode::Side);
        let mut popup = ImePopupState::new();
        popup.sync_candidates(&osk, false);
        popup.reveal.snap(1.0);
        popup.cand_hits.push((0, RectF::new(0.0, 0.0, 20.0, 20.0)));
        let owner = osk.candidate_owner(true);
        assert!(popup.route_tap(owner, 5.0, 5.0).is_none());
        popup.sync_candidates(&osk, true);
        popup.route_event(owner, KimpanelEvent::ShowLookupTable(true));
        assert!(!popup.is_visible() && popup.candidates.is_empty());
        assert!(popup.on_tap_action(5.0, 5.0).is_none());
        assert!(!popup.show_lookup);
    }

    #[test]
    fn owner_change_revokes_stale_physical_spot_anchor() {
        let mut popup = ImePopupState::new();
        popup.apply_event(KimpanelEvent::SpotRect {
            x: 900,
            y: 300,
            w: 2,
            h: 24,
        });
        assert!(popup.kimpanel_spot.is_some());

        let osk = typing(KbMode::Side);
        assert!(popup.sync_candidates(&osk, false));
        assert_eq!(popup.owner, CandidateOwner::SidePopup);
        assert_eq!(popup.kimpanel_spot, None);
    }

    #[test]
    fn replacing_a_lookup_table_revokes_old_hits_before_the_next_frame() {
        let mut popup = ImePopupState::new();
        popup.show_lookup = true;
        popup.candidates.push("文".into());
        popup.reveal.snap(1.0);
        popup.cand_hits.push((0, RectF::new(0.0, 0.0, 20.0, 20.0)));
        let owner = CandidateOwner::PhysicalPopup;
        assert!(popup.route_tap(owner, 5.0, 5.0).is_some());
        popup.route_event(owner, KimpanelEvent::LookupTable {
            labels: Vec::new(), candidates: vec!["字".into()],
            has_prev: false, has_next: false, cursor: 0, layout: 0,
        });
        assert!(popup.route_tap(owner, 5.0, 5.0).is_none());
    }
}
