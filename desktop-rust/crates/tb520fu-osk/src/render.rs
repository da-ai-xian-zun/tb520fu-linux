// SPDX-License-Identifier: MIT
use std::time::Instant;

use cosmic_text::Align;
use tb520fu_ui::canvas::{Canvas, RectF};
use tb520fu_ui::color::{Rgba, Skin};
use tb520fu_ui::svg_icons::IconSet;
use tb520fu_ui::text::{FontWeight, TextEngine};
use tb520fu_ui::widgets::draw_origin_pill_slider;

use crate::layouts::{
    hint_for, layout_picker_rects, toolbox_cell_geom, ClipboardPanelGeom, DockCandidatesGeom,
    DockEmojiGeom, DockSymbolsGeom, FeedbackPanelGeom, KbLayout, KbMode, KeyDef, KeyKind, Lang,
    SideCandidatesGeom, SideEmojiGeom, SideSymbolsGeom, TextEditPanelGeom, EMOJI_CATS, NUM_LIST,
    SYM_CATS,
};
use crate::state::{OskState, PanelKind, SideDigitRole};

pub struct OskRenderer {
    pub icons: IconSet,
    pub text: TextEngine,
}

impl Default for OskRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl OskRenderer {
    pub fn new() -> Self {
        Self {
            icons: IconSet::new(),
            text: TextEngine::new(),
        }
    }

    /// Render the complete OSK frame onto its own transparent Wayland surface.
    pub fn render(&mut self, state: &mut OskState, canvas: &mut Canvas) {
        canvas.clear(Rgba::TRANSPARENT);
        self.render_overlay(state, canvas);
    }

    /// Composite the OSK onto an existing `canvas` without clearing it (for unified Shell embedding & headless PNGs).
    pub fn render_overlay(&mut self, state: &mut OskState, canvas: &mut Canvas) {
        canvas.set_clip_round_rect(None);

        let m = state.metrics;
        let u = m.u;
        let slide = state.current_slide_offset();
        let (ox, oy) = if state.is_side_active() {
            let sx = slide * (m.kb_w / m.kb_h.max(1.0));
            (m.fpad + sx, m.fpad)
        } else {
            (m.fpad, m.fpad + slide)
        };
        if oy >= canvas.logical_height() + 4.0 || ox >= canvas.logical_width() + 4.0 {
            return;
        }

        // 1. Backdrop 300px Dual-Kawase Liquid Glass / matte surface
        self.render_backdrop(state, canvas, ox, oy);

        // 2. Top band (toolbar, composing candidate bar, or sub-panel header)
        self.render_band(state, canvas, ox, oy);

        // 3. Body: active sub-panel OR main/num key grid
        if state.panel != PanelKind::None {
            self.render_panel(state, canvas, ox, oy);
        } else {
            self.render_keys(state, canvas, ox, oy);
        }

        // 4. Floating mode bottom drag handle
        if state.prefs.mode == KbMode::Float {
            let hw = 44.0 * u;
            let hh = 4.5 * u;
            let hx = ox + (m.kb_w - hw) * 0.5;
            let hy = oy + m.kb_h - (m.bot_h + hh) * 0.5;
            canvas.fill_round_rect(RectF::new(hx, hy, hw, hh), hh * 0.5, state.pal.ink2);
        }

        // 5. Popups & overlays (key bubbles, long-press alternates, slide-up clear pill, toast)
        self.render_overlays(state, canvas, ox, oy);
    }

    fn render_backdrop(&self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let osk_tint = match pal.skin {
            Skin::GlassDark => Rgba::rgba_f(22, 24, 30, 0.64),
            Skin::GlassLight => Rgba::rgba_f(231, 234, 240, 0.66),
            Skin::SolidDark => Rgba::hex(0x232323),
            Skin::SolidLight => Rgba::hex(0xebedf1),
        };
        let osk_hair = match pal.skin {
            Skin::GlassDark => Rgba::rgba_f(255, 255, 255, 0.11),
            Skin::GlassLight => Rgba::rgba_f(255, 255, 255, 0.58),
            _ => pal.hair,
        };

        if state.prefs.mode == KbMode::Float {
            let body = RectF::new(ox, oy, m.kb_w, m.kb_h);
            let rad = 18.0 * u;
            canvas.draw_soft_shadow(body, rad, 16.0 * u, 6.0 * u, 0.36);
            canvas.fill_glass_corners_styled(body, [rad; 4], pal, osk_tint, osk_hair, 0.0, 1.0);
        } else if state.split_glass_active() {
            let half_w = (m.kb_w * m.split_half_frac).ceil();
            let top_r = 16.0 * u;
            let band_rect = RectF::new(ox, oy, m.kb_w, m.band_h);
            canvas.fill_glass_corners_styled(
                band_rect,
                [top_r, top_r, 0.0, 0.0],
                pal,
                osk_tint,
                Rgba::TRANSPARENT,
                0.0,
                1.0,
            );
            canvas.draw_line(ox + top_r * 0.5, oy + 0.5, ox + m.kb_w - top_r * 0.5, oy + 0.5, 1.0, osk_hair);

            let pad_h = m.kb_h - m.band_h;
            let left_pad = RectF::new(ox, oy + m.band_h, half_w, pad_h);
            let right_pad = RectF::new(ox + m.kb_w - half_w, oy + m.band_h, half_w, pad_h);
            canvas.fill_glass_corners_styled(
                left_pad,
                [0.0, 0.0, 14.0 * u, 0.0],
                pal,
                osk_tint,
                Rgba::TRANSPARENT,
                0.0,
                1.0,
            );
            canvas.fill_glass_corners_styled(
                right_pad,
                [0.0, 0.0, 0.0, 14.0 * u],
                pal,
                osk_tint,
                Rgba::TRANSPARENT,
                0.0,
                1.0,
            );
        } else {
            let body = RectF::new(ox, oy, m.kb_w, m.kb_h);
            let top_r = 16.0 * u;
            canvas.fill_glass_corners_styled(
                body,
                [top_r, top_r, 0.0, 0.0],
                pal,
                osk_tint,
                Rgba::TRANSPARENT,
                0.0,
                1.0,
            );
            canvas.draw_line(ox + top_r * 0.5, oy + 0.5, ox + m.kb_w - top_r * 0.5, oy + 0.5, 1.0, osk_hair);
        }
    }

    fn render_band(&mut self, state: &mut OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = state.pal;

        // Panel title bar for full-screen sub-panels
        if !matches!(
            state.panel,
            PanelKind::None | PanelKind::Toolbox | PanelKind::LayoutPicker
        ) {
            let back_ic = RectF::new(ox + 16.0 * u, oy + (m.band_h - 22.0 * u) * 0.5, 22.0 * u, 22.0 * u);
            self.icons.draw(canvas, "back", back_ic, pal.icon, 2.1);
            self.text.draw_in_rect(
                canvas,
                "返回",
                RectF::new(ox + 40.0 * u, oy, 56.0 * u, m.band_h),
                15.0 * u,
                FontWeight::Medium,
                pal.ink3,
                Align::Left,
            );

            let title = match state.panel {
                PanelKind::Feedback => "按键音效",
                PanelKind::Clipboard => "剪贴板",
                PanelKind::TextEdit => "文本编辑与触控板",
                PanelKind::Emoji => "表情",
                PanelKind::Symbols => "符号",
                PanelKind::Candidates => "全部候选词",
                _ => "",
            };
            self.text.draw_in_rect(
                canvas,
                title,
                RectF::new(ox + 110.0 * u, oy, m.kb_w - 220.0 * u, m.band_h),
                16.0 * u,
                FontWeight::SemiBold,
                pal.ink,
                Align::Center,
            );

            if state.panel == PanelKind::Clipboard {
                let armed = state
                    .clip_clear_armed_until
                    .is_some_and(|exp| Instant::now() < exp);
                let btn_r = RectF::new(
                    ox + m.kb_w - 104.0 * u,
                    oy + (m.band_h - 34.0 * u) * 0.5,
                    90.0 * u,
                    34.0 * u,
                );
                let bg = if armed { pal.danger.with_alpha(0.20) } else { pal.chip };
                let fg = if armed { pal.danger } else { pal.ink3 };
                canvas.fill_round_rect(btn_r, 17.0 * u, bg);
                self.text.draw_in_rect(
                    canvas,
                    if armed { "再点清空" } else { "清空" },
                    btn_r,
                    13.5 * u,
                    FontWeight::Medium,
                    fg,
                    Align::Center,
                );
            }
            canvas.draw_line(ox + 12.0 * u, oy + m.band_h - 1.0, ox + m.kb_w - 12.0 * u, oy + m.band_h - 1.0, 1.0, pal.sep);
            return;
        }

        // Composing mode: preedit + horizontal candidate strip (suppressed in `KbMode::Side`,
        // which delegates the candidate strip to the input-box `tb520fu-ime-popup`).
        if state.uses_top_band_candidates() {
            state.cand_rects.clear();
            if !state.preedit.is_empty() {
                self.text.draw_in_rect(
                    canvas,
                    &state.preedit,
                    RectF::new(ox + 18.0 * u, oy + 4.0 * u, m.kb_w - 84.0 * u, 20.0 * u),
                    13.5 * u,
                    FontWeight::Medium,
                    pal.acc_ink,
                    Align::Left,
                );
            }

            let c_top = if state.preedit.is_empty() { 8.0 * u } else { 24.0 * u };
            let c_h = m.band_h - c_top - 4.0 * u;
            let viewport_x = 12.0 * u;
            let viewport_w = (m.kb_w - 76.0 * u).max(60.0 * u);

            canvas.set_clip_round_rect(Some((
                RectF::new(ox + viewport_x, oy + c_top, viewport_w, c_h),
                [8.0 * u; 4],
            )));

            let mut cur_x = 16.0 * u;
            for (idx, cand) in state.candidates.iter().enumerate() {
                let (tw, _) = self.text.measure(cand, 18.0 * u * m.fs, FontWeight::Medium, canvas.scale);
                let item_w = (tw + 26.0 * u).max(46.0 * u);
                let vis_x = cur_x - state.cand_scroll_x;
                let local_r = RectF::new(vis_x, c_top, item_w, c_h);

                if vis_x + item_w >= viewport_x - 8.0 * u && vis_x <= viewport_x + viewport_w + 8.0 * u {
                    let is_primary = idx as i32 == state.cand_cursor.max(0);
                    let draw_r = RectF::new(ox + local_r.x, oy + local_r.y + 3.0 * u, local_r.w, local_r.h - 6.0 * u);
                    if is_primary {
                        canvas.fill_round_rect(draw_r, 10.0 * u, pal.acc_soft);
                    }
                    self.text.draw_in_rect(
                        canvas,
                        cand,
                        draw_r,
                        18.0 * u * m.fs,
                        if is_primary { FontWeight::SemiBold } else { FontWeight::Normal },
                        if is_primary { pal.acc_ink } else { pal.ink },
                        Align::Center,
                    );
                    state.cand_rects.push((idx, local_r));
                }
                cur_x += item_w + 6.0 * u;
            }
            state.cand_content_w = cur_x;
            canvas.set_clip_round_rect(None);

            // Expand candidates button (`⌄`) on the right
            let sep_x = ox + m.kb_w - 60.0 * u;
            canvas.draw_line(sep_x, oy + c_top + 8.0 * u, sep_x, oy + m.band_h - 10.0 * u, 1.0, pal.sep);
            let exp_ic = RectF::new(
                ox + m.kb_w - 42.0 * u,
                oy + c_top + (c_h - 22.0 * u) * 0.5,
                22.0 * u,
                22.0 * u,
            );
            self.icons.draw(canvas, "candidate_more", exp_ic, pal.icon2, 2.0);
            return;
        }

        // Voice dictation live preview strip (keeps "voice" & "collapse" toolbar buttons interactive)
        if state.voice_active {
            let btns = state.toolbar_buttons();
            let mut voice_btn_r = None;
            let mut collapse_btn_r = None;
            for (id, icon_name, local_r) in btns {
                if id == "voice" {
                    let r = RectF::new(ox + local_r.x, oy + local_r.y, local_r.w, local_r.h);
                    canvas.fill_round_rect(r.inset(3.0 * u, 3.0 * u), 13.0 * u, pal.danger.with_alpha(0.22));
                    let ic_sz = 23.0 * u * m.fs.max(0.90);
                    let ic_r = RectF::new(r.x + (r.w - ic_sz) * 0.5, r.y + (r.h - ic_sz) * 0.5, ic_sz, ic_sz);
                    self.icons.draw(canvas, icon_name, ic_r, pal.danger, 2.0);
                    voice_btn_r = Some(local_r);
                } else if id == "collapse" {
                    let r = RectF::new(ox + local_r.x, oy + local_r.y, local_r.w, local_r.h);
                    let ic_sz = 23.0 * u * m.fs.max(0.90);
                    let ic_r = RectF::new(r.x + (r.w - ic_sz) * 0.5, r.y + (r.h - ic_sz) * 0.5, ic_sz, ic_sz);
                    self.icons.draw(canvas, icon_name, ic_r, pal.icon2, 1.9);
                    collapse_btn_r = Some(local_r);
                }
            }
            let pill_left = voice_btn_r.map_or(16.0 * u, |vr| vr.x + vr.w + 8.0 * u);
            let pill_right = collapse_btn_r.map_or(m.kb_w - 16.0 * u, |cr| cr.x - 8.0 * u);
            if pill_right > pill_left + 44.0 * u {
                let pr = RectF::new(
                    ox + pill_left,
                    oy + 7.0 * u,
                    pill_right - pill_left,
                    m.band_h - 14.0 * u,
                );
                canvas.fill_round_rect(pr, 12.0 * u, pal.acc_soft);
                let dot_r = RectF::new(pr.x + 10.0 * u, oy + (m.band_h - 8.0 * u) * 0.5, 8.0 * u, 8.0 * u);
                canvas.fill_round_rect(dot_r, 4.0 * u, pal.danger);
                let preview = if state.voice_partial.is_empty() {
                    if pr.w < 150.0 * u {
                        "聆听中…"
                    } else {
                        "正在聆听语音…（再次轻触麦克风结束）"
                    }
                } else {
                    state.voice_partial.as_str()
                };
                self.text.draw_in_rect(
                    canvas,
                    preview,
                    RectF::new(pr.x + 26.0 * u, pr.y, (pr.w - 34.0 * u).max(10.0), pr.h),
                    14.5 * u,
                    FontWeight::Medium,
                    if state.voice_partial.is_empty() { pal.acc_ink } else { pal.ink },
                    Align::Left,
                );
            }
            return;
        }

        // Idle toolbar buttons
        let btns = state.toolbar_buttons();
        for (id, icon_name, local_r) in btns {
            let active = (id == "toolbox" && state.panel == PanelKind::Toolbox)
                || (id == "emoji" && state.panel == PanelKind::Emoji)
                || (id == "layout" && state.panel == PanelKind::LayoutPicker)
                || (id == "voice" && state.voice_active)
                || (id == "clip" && state.panel == PanelKind::Clipboard)
                || (id == "edit" && state.panel == PanelKind::TextEdit)
                || (id == "toggle_split" && state.prefs.mode == KbMode::Split);
            let r = RectF::new(ox + local_r.x, oy + local_r.y, local_r.w, local_r.h);
            if active {
                canvas.fill_round_rect(r.inset(4.0 * u, 4.0 * u), 12.0 * u, pal.acc_soft);
            }
            let ic_sz = 23.0 * u * m.fs.max(0.90);
            let ic_r = RectF::new(
                r.x + (r.w - ic_sz) * 0.5,
                r.y + (r.h - ic_sz) * 0.5,
                ic_sz,
                ic_sz,
            );
            let fg = if active { pal.acc_ink } else { pal.icon2 };
            self.icons.draw(canvas, icon_name, ic_r, fg, 1.9);
        }
    }

    fn render_keys(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let fs = m.fs;
        let pal = &state.pal;
        let zh = state.lang.is_cjk();
        let rad = 7.0 * u * fs.max(0.88);

        for (idx, kd) in state.keys.iter().enumerate() {
            if kd.kind == KeyKind::List {
                self.render_num_list_key(state, canvas, kd, ox, oy);
                continue;
            }

            let down = state.is_key_down(idx);
            let sink = if down && pal.press_sinks { 1.0 * u } else { 0.0 };
            let r = RectF::new(ox + kd.rect.x, oy + kd.rect.y + sink, kd.rect.w, kd.rect.h);

            let side_role = state.side_digit_slot_role(kd.id);
            let (bg, lip_col) = if let Some(role) = side_role {
                match role {
                    SideDigitRole::Candidate { primary: true, .. } => (
                        if down { pal.acc.with_alpha(0.32) } else { pal.acc_soft },
                        pal.lip,
                    ),
                    SideDigitRole::Candidate { primary: false, .. }
                    | SideDigitRole::PagePrev { enabled: true }
                    | SideDigitRole::PageNext { enabled: true } => (
                        if down { pal.key_p } else { pal.key },
                        if down { pal.lip_p } else { pal.lip },
                    ),
                    SideDigitRole::InactiveSlot(_)
                    | SideDigitRole::PagePrev { enabled: false }
                    | SideDigitRole::PageNext { enabled: false } => (
                        pal.fn_key.with_alpha(0.55),
                        Rgba::TRANSPARENT,
                    ),
                }
            } else if kd.kind == KeyKind::Enter && kd.send {
                (if down { pal.acc_p } else { pal.acc }, pal.acc_lip)
            } else if kd.kind == KeyKind::Shift && state.shift > 0 {
                (if down { pal.key_p } else { pal.key }, pal.lip)
            } else if kd.fn_tint {
                (if down { pal.fn_key_p } else { pal.fn_key }, if down { pal.lip_p } else { pal.lip })
            } else {
                (if down { pal.key_p } else { pal.key }, if down { pal.lip_p } else { pal.lip })
            };

            // Bottom 1px tactile lip
            if lip_col.a > 0 {
                let lip_r = RectF::new(r.x, r.y + 1.2 * u, r.w, r.h);
                canvas.fill_round_rect(lip_r, rad, lip_col);
            }
            // Main key cap
            canvas.fill_round_rect(r, rad, bg);
            if pal.edge.a > 0 {
                canvas.stroke_round_rect(r, rad, 1.0, pal.edge);
            }

            // Radial tap glow (`Theme.tap`)
            if let Some((g_idx, gx, gy, t0)) = state.glow {
                if g_idx == idx {
                    let frac = (t0.elapsed().as_secs_f32() / 0.18).clamp(0.0, 1.0);
                    let alpha = (1.0 - frac) * 0.28;
                    canvas.fill_radial_glow(
                        r,
                        rad,
                        ox + gx,
                        oy + gy,
                        r.w.max(r.h) * (0.55 + 0.45 * frac),
                        pal.acc.with_alpha(alpha),
                    );
                }
            }

            // Key face content
            match kd.kind {
                KeyKind::Char => {
                    let has_hint = if let Some(hint) = hint_for(kd.k, zh) {
                        let hr = RectF::new(r.x, r.y + 4.0 * u * fs, r.w, 14.5 * u * fs);
                        self.text.draw_in_rect(
                            canvas,
                            hint,
                            hr,
                            11.5 * u * fs,
                            FontWeight::Normal,
                            pal.ink2,
                            Align::Center,
                        );
                        true
                    } else {
                        false
                    };
                    let cap = state.display_cap_of(kd.k);
                    let dy = if has_hint { 6.0 * u * fs } else { 0.0 };
                    let cr = RectF::new(r.x, r.y + dy, r.w, r.h - dy);
                    self.text.draw_in_rect(
                        canvas,
                        &cap,
                        cr,
                        21.5 * u * fs,
                        FontWeight::Medium,
                        pal.ink,
                        Align::Center,
                    );
                }
                KeyKind::Digit => {
                    if let Some(role) = side_role {
                        let (glyph, fsz, wt, col) = match role {
                            SideDigitRole::Candidate { primary, .. } => (
                                kd.ch,
                                20.5 * u * fs,
                                if primary { FontWeight::SemiBold } else { FontWeight::Medium },
                                if primary { pal.acc_ink } else { pal.ink },
                            ),
                            SideDigitRole::PagePrev { enabled } => (
                                "▲",
                                15.0 * u * fs,
                                FontWeight::SemiBold,
                                if enabled { pal.acc_ink } else { pal.ink3.with_alpha(0.35) },
                            ),
                            SideDigitRole::PageNext { enabled } => (
                                "▼",
                                15.0 * u * fs,
                                FontWeight::SemiBold,
                                if enabled { pal.acc_ink } else { pal.ink3.with_alpha(0.35) },
                            ),
                            SideDigitRole::InactiveSlot(_) => (
                                kd.ch,
                                17.5 * u * fs,
                                FontWeight::Normal,
                                pal.ink3.with_alpha(0.32),
                            ),
                        };
                        self.text.draw_in_rect(canvas, glyph, r, fsz, wt, col, Align::Center);
                    } else {
                        let fsz = if kd.id.starts_with("sd") {
                            19.5 * u * fs
                        } else {
                            23.5 * u * fs
                        };
                        self.text.draw_in_rect(
                            canvas,
                            kd.ch,
                            r,
                            fsz,
                            FontWeight::Medium,
                            pal.ink,
                            Align::Center,
                        );
                    }
                }
                KeyKind::Punct => {
                    self.text.draw_in_rect(
                        canvas,
                        kd.ch,
                        r,
                        20.0 * u * fs,
                        FontWeight::Normal,
                        pal.ink,
                        Align::Center,
                    );
                }
                KeyKind::Sep => {
                    if state.composing() {
                        self.text.draw_in_rect(
                            canvas,
                            "分词",
                            r,
                            15.0 * u * fs,
                            FontWeight::Medium,
                            pal.ink,
                            Align::Center,
                        );
                    } else {
                        let sz = 22.0 * u * fs;
                        let ir = RectF::new(r.x + (r.w - sz) * 0.5, r.y + (r.h - sz) * 0.5, sz, sz);
                        let (ic, fg) = match state.shift {
                            2 => ("shift_lock", pal.acc_ink),
                            1 => ("shift_once", pal.acc_ink),
                            _ => ("shift", pal.icon),
                        };
                        self.icons.draw(canvas, ic, ir, fg, 2.0);
                    }
                }
                KeyKind::Sym => {
                    self.text.draw_in_rect(
                        canvas,
                        "符",
                        r,
                        16.5 * u * fs,
                        FontWeight::Medium,
                        pal.ink,
                        Align::Center,
                    );
                }
                KeyKind::Num => {
                    self.text.draw_in_rect(
                        canvas,
                        "123",
                        r,
                        15.5 * u * fs,
                        FontWeight::Medium,
                        pal.ink,
                        Align::Center,
                    );
                }
                KeyKind::Back => {
                    self.text.draw_in_rect(
                        canvas,
                        "返回",
                        r,
                        15.5 * u * fs,
                        FontWeight::Medium,
                        pal.ink,
                        Align::Center,
                    );
                }
                KeyKind::Del => {
                    let sz = 23.0 * u * fs;
                    let ir = RectF::new(r.x + (r.w - sz) * 0.5, r.y + (r.h - sz) * 0.5, sz, sz);
                    self.icons.draw(canvas, "backspace", ir, pal.icon, 1.9);
                }
                KeyKind::Enter => {
                    if kd.send {
                        let lbl = state.enter_label.unwrap_or("发送");
                        self.text.draw_in_rect(
                            canvas,
                            lbl,
                            r,
                            17.5 * u * fs,
                            FontWeight::Medium,
                            Rgba::WHITE,
                            Align::Center,
                        );
                    } else {
                        let sz = 23.0 * u * fs;
                        let ir = RectF::new(r.x + (r.w - sz) * 0.5, r.y + (r.h - sz) * 0.5, sz, sz);
                        self.icons.draw(canvas, "enter", ir, pal.icon, 2.1);
                    }
                }
                KeyKind::Shift => {
                    let sz = 22.0 * u * fs;
                    let ir = RectF::new(r.x + (r.w - sz) * 0.5, r.y + (r.h - sz) * 0.5, sz, sz);
                    let (ic, fg) = match state.shift {
                        2 => ("shift_lock", pal.acc_ink),
                        1 => ("shift_once", pal.acc_ink),
                        _ => ("shift", pal.icon),
                    };
                    self.icons.draw(canvas, ic, ir, fg, 2.0);
                }
                KeyKind::Space => {
                    if state.cursor_mode {
                        let sz = 22.0 * u * fs;
                        let ir = RectF::new(r.x + (r.w - sz) * 0.5, r.y + (r.h - sz) * 0.5, sz, sz);
                        self.icons.draw(canvas, "space_swipe", ir, pal.acc_ink, 2.0);
                    } else if state.layout == KbLayout::Num {
                        self.text.draw_in_rect(
                            canvas,
                            "空格",
                            r,
                            15.0 * u * fs,
                            FontWeight::Normal,
                            pal.ink,
                            Align::Center,
                        );
                    } else {
                        let sw = (68.0 * u * fs).min(r.w - 10.0 * u);
                        let sh = sw * 0.5;
                        let ir = RectF::new(r.x + (r.w - sw) * 0.5, r.y + (r.h - sh) * 0.5, sw, sh);
                        self.icons.draw(canvas, "__space", ir, pal.ink, 1.45);
                    }
                }
                KeyKind::Lang => {
                    let (big, sub) = match state.lang {
                        Lang::Zh => ("中", "/英"),
                        Lang::En => ("英", "/中"),
                        Lang::Ja => ("日", "/中"),
                    };
                    let cx = r.x + r.w * 0.5;
                    self.text.draw_in_rect(
                        canvas,
                        big,
                        RectF::new(cx - 22.0 * u * fs, r.y, 24.0 * u * fs, r.h),
                        16.5 * u * fs,
                        FontWeight::SemiBold,
                        pal.ink,
                        Align::Right,
                    );
                    self.text.draw_in_rect(
                        canvas,
                        sub,
                        RectF::new(cx + 2.0 * u * fs, r.y + 3.0 * u * fs, 24.0 * u * fs, r.h - 3.0 * u * fs),
                        11.5 * u * fs,
                        FontWeight::Normal,
                        pal.ink2,
                        Align::Left,
                    );
                }
                KeyKind::List => {}
            }
        }
    }

    fn render_num_list_key(&mut self, state: &OskState, canvas: &mut Canvas, kd: &KeyDef, ox: f32, oy: f32) {
        let u = state.metrics.u;
        let fs = state.metrics.fs;
        let pal = &state.pal;
        let rad = 10.0 * u;
        let r = RectF::new(ox + kd.rect.x, oy + kd.rect.y, kd.rect.w, kd.rect.h);

        canvas.fill_round_rect(r, rad, pal.fn_key);
        if pal.edge.a > 0 {
            canvas.stroke_round_rect(r, rad, 1.0, pal.edge);
        }

        canvas.set_clip_round_rect(Some((r, [rad; 4])));
        let item_h = 52.0 * u * fs;
        for (i, &sym) in NUM_LIST.iter().enumerate() {
            let iy = r.y + 6.0 * u + (i as f32) * item_h - state.num_list_scroll_y;
            if iy + item_h < r.y || iy > r.y + r.h {
                continue;
            }
            let ir = RectF::new(r.x + 6.0 * u, iy, r.w - 12.0 * u, item_h);
            if state.num_list_hot == Some(i) {
                canvas.fill_round_rect(ir.inset(2.0 * u, 3.0 * u), 8.0 * u, pal.key_p);
            }
            self.text.draw_in_rect(
                canvas,
                sym,
                ir,
                19.0 * u * fs,
                FontWeight::Normal,
                pal.ink,
                Align::Center,
            );
            if i + 1 < NUM_LIST.len() {
                canvas.draw_line(
                    r.x + 20.0 * u,
                    iy + item_h,
                    r.x + r.w - 20.0 * u,
                    iy + item_h,
                    1.0,
                    pal.sep,
                );
            }
        }
        canvas.set_clip_round_rect(None);
    }

    // ---------------- Sub-Panels ----------------

    fn render_panel(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        match state.panel {
            PanelKind::Toolbox => self.render_toolbox(state, canvas, ox, oy),
            PanelKind::LayoutPicker => self.render_layout_picker(state, canvas, ox, oy),
            PanelKind::Feedback => self.render_feedback(state, canvas, ox, oy),
            PanelKind::TextEdit => self.render_text_edit(state, canvas, ox, oy),
            PanelKind::Symbols => self.render_symbols(state, canvas, ox, oy),
            PanelKind::Emoji => self.render_emoji(state, canvas, ox, oy),
            PanelKind::Candidates => self.render_candidates_panel(state, canvas, ox, oy),
            PanelKind::Clipboard => self.render_clipboard(state, canvas, ox, oy),
            PanelKind::None => {}
        }
    }

    fn render_toolbox(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let tiles = OskState::toolbox_tiles();
        let (inset, gap, top_y, cols, cw, ch) = toolbox_cell_geom(
            &m,
            state.prefs.mode == KbMode::Float,
            state.is_side_active(),
            tiles.len(),
        );

        for (i, &(id, icon, label, is_toggle)) in tiles.iter().enumerate() {
            let c = i % cols;
            let r = i / cols;
            let rect = RectF::new(
                ox + inset + (c as f32) * (cw + gap),
                oy + top_y + (r as f32) * (ch + gap),
                cw,
                ch,
            );
            let on = is_toggle && state.is_toolbox_tile_on(id);
            let bg = if on { pal.acc_soft } else { pal.card };
            let fg = if on { pal.acc_ink } else { pal.ink };
            canvas.fill_round_rect(rect, 14.0 * u, bg);
            if on {
                canvas.stroke_round_rect(rect, 14.0 * u, 1.2, pal.acc.with_alpha(0.55));
            }
            let ic_sz = (24.0 * u).min(ch * 0.36);
            let ic_r = RectF::new(
                rect.x + (rect.w - ic_sz) * 0.5,
                rect.y + ch * 0.20,
                ic_sz,
                ic_sz,
            );
            self.icons.draw(canvas, icon, ic_r, fg, 1.9);
            self.text.draw_in_rect(
                canvas,
                label,
                RectF::new(rect.x + 4.0 * u, rect.y + ch * 0.56, rect.w - 8.0 * u, ch * 0.36),
                12.5 * u,
                if on { FontWeight::SemiBold } else { FontWeight::Normal },
                fg,
                Align::Center,
            );
        }
    }

    fn render_layout_picker(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let is_side = state.is_side_active();
        let inset = if is_side { 10.0 * u } else { 16.0 * u };
        let w = m.kb_w - 2.0 * inset;
        let (lang_rects, mode_title_y, mode_rects) = layout_picker_rects(&m, is_side);

        self.text.draw_in_rect(
            canvas,
            "输入语言与布局",
            RectF::new(ox + inset, oy + m.band_h + 6.0 * u, w, 26.0 * u),
            13.0 * u,
            FontWeight::Medium,
            pal.ink3,
            Align::Left,
        );

        let row1 = [
            ("zh", "中文全键", state.layout == KbLayout::Main && state.lang == Lang::Zh),
            ("en", "English", state.layout == KbLayout::Main && state.lang == Lang::En),
            ("ja", "日本語", state.layout == KbLayout::Main && state.lang == Lang::Ja),
            ("num", "数字九键", state.layout == KbLayout::Num),
            ("sym", "符号面板", false),
        ];
        for (i, &(_, lbl, sel)) in row1.iter().enumerate() {
            let lr = lang_rects[i];
            let r = RectF::new(ox + lr.x, oy + lr.y, lr.w, lr.h);
            canvas.fill_round_rect(r, 14.0 * u, if sel { pal.acc_soft } else { pal.card });
            if sel {
                canvas.stroke_round_rect(r, 14.0 * u, 1.5, pal.acc);
            }
            self.text.draw_in_rect(
                canvas,
                lbl,
                r,
                if r.w < 78.0 * u { 12.2 * u } else { 14.5 * u },
                if sel { FontWeight::SemiBold } else { FontWeight::Medium },
                if sel { pal.acc_ink } else { pal.ink },
                Align::Center,
            );
        }

        self.text.draw_in_rect(
            canvas,
            "键盘形态",
            RectF::new(ox + inset, oy + mode_title_y, w, 24.0 * u),
            13.0 * u,
            FontWeight::Medium,
            pal.ink3,
            Align::Left,
        );

        let row2 = [
            ("dock", "标准停靠", KbMode::Dock),
            ("split", "拇指分离", KbMode::Split),
            ("float", "自由悬浮", KbMode::Float),
            ("split", "右侧竖列", KbMode::Side),
        ];
        for (i, &(ic, lbl, mode)) in row2.iter().enumerate() {
            let sel = state.prefs.mode == mode;
            let mr = mode_rects[i];
            let r = RectF::new(ox + mr.x, oy + mr.y, mr.w, mr.h);
            canvas.fill_round_rect(r, 14.0 * u, if sel { pal.acc_soft } else { pal.card });
            if sel {
                canvas.stroke_round_rect(r, 14.0 * u, 1.5, pal.acc);
            }
            let fg = if sel { pal.acc_ink } else { pal.ink };
            if r.w < 120.0 * u {
                let ic_sz = 20.0 * u;
                let ic_r = RectF::new(r.x + (r.w - ic_sz) * 0.5, r.y + 11.0 * u, ic_sz, ic_sz);
                self.icons.draw(canvas, ic, ic_r, fg, 1.9);
                self.text.draw_in_rect(
                    canvas,
                    lbl,
                    RectF::new(r.x + 2.0 * u, r.y + 36.0 * u, r.w - 4.0 * u, r.h - 40.0 * u),
                    11.8 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Medium },
                    fg,
                    Align::Center,
                );
            } else {
                let ic_r = RectF::new(r.x + 20.0 * u, r.y + (r.h - 24.0 * u) * 0.5, 24.0 * u, 24.0 * u);
                self.icons.draw(canvas, ic, ic_r, fg, 2.0);
                self.text.draw_in_rect(
                    canvas,
                    lbl,
                    RectF::new(r.x + 52.0 * u, r.y, r.w - 60.0 * u, r.h),
                    15.0 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Medium },
                    fg,
                    Align::Left,
                );
            }
        }
    }

    fn render_feedback(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let fg = FeedbackPanelGeom::compute(&m);

        self.text.draw_in_rect(
            canvas,
            "按键音量",
            RectF::new(
                ox + fg.vol_title_rect.x,
                oy + fg.vol_title_rect.y,
                fg.vol_title_rect.w,
                fg.vol_title_rect.h,
            ),
            13.5 * u,
            FontWeight::Medium,
            pal.ink3,
            Align::Left,
        );

        let vol_r = RectF::new(ox + fg.vol_rect.x, oy + fg.vol_rect.y, fg.vol_rect.w, fg.vol_rect.h);
        let frac = (state.prefs.vol as f32) / 10.0;
        let right_txt = if state.prefs.vol == 0 {
            "静音".to_string()
        } else {
            format!("{} / 10", state.prefs.vol)
        };
        let ic = if state.prefs.vol == 0 { "volume_off" } else { "sound" };
        draw_origin_pill_slider(
            canvas,
            &self.icons,
            &mut self.text,
            pal,
            vol_r,
            frac,
            ic,
            "按键音",
            &right_txt,
            u,
        );

        self.text.draw_in_rect(
            canvas,
            "音效风格",
            RectF::new(
                ox + fg.style_title_rect.x,
                oy + fg.style_title_rect.y,
                fg.style_title_rect.w,
                fg.style_title_rect.h,
            ),
            13.5 * u,
            FontWeight::Medium,
            pal.ink3,
            Align::Left,
        );

        let track_r = RectF::new(
            ox + fg.style_track_rect.x,
            oy + fg.style_track_rect.y,
            fg.style_track_rect.w,
            fg.style_track_rect.h,
        );
        canvas.fill_round_rect(track_r, 14.0 * u, pal.card);

        for (i, &(code, lbl)) in [("std", "标准"), ("soft", "柔和"), ("mech", "机械")].iter().enumerate() {
            let sel = state.prefs.sound == code;
            let sl = fg.style_rects[i];
            let sr = RectF::new(ox + sl.x, oy + sl.y, sl.w, sl.h);
            if sel {
                canvas.fill_round_rect(sr, 11.0 * u, pal.acc_soft);
                canvas.stroke_round_rect(sr, 11.0 * u, 1.2, pal.acc);
            }
            self.text.draw_in_rect(
                canvas,
                lbl,
                sr,
                14.5 * u,
                if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                if sel { pal.acc_ink } else { pal.ink },
                Align::Center,
            );
        }
    }

    fn render_text_edit(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let eg = TextEditPanelGeom::compute(
            &m,
            state.prefs.mode == KbMode::Float || state.is_side_active(),
        );

        // 1. Trackpad card
        let pad_local = eg.pad_rect;
        let pad_r = RectF::new(ox + pad_local.x, oy + pad_local.y, pad_local.w, pad_local.h);
        canvas.fill_round_rect(pad_r, 16.0 * u, pal.card);
        canvas.stroke_round_rect(pad_r, 16.0 * u, 1.0, pal.hair);
        let mark_sz = 30.0 * u;
        self.icons.draw(
            canvas,
            "cursor_edit",
            RectF::new(
                pad_r.x + (pad_r.w - mark_sz) * 0.5,
                pad_r.y + (pad_r.h - mark_sz) * 0.5,
                mark_sz,
                mark_sz,
            ),
            pal.ink2.with_alpha(0.34),
            1.8,
        );
        if let Some((dx, dy)) = state.edit_pad_dot {
            let cx = (ox + dx).clamp(pad_r.x + 14.0 * u, pad_r.x + pad_r.w - 14.0 * u);
            let cy = (oy + dy).clamp(pad_r.y + 14.0 * u, pad_r.y + pad_r.h - 14.0 * u);
            canvas.fill_round_rect(
                RectF::new(cx - 12.0 * u, cy - 12.0 * u, 24.0 * u, 24.0 * u),
                12.0 * u,
                pal.acc.with_alpha(0.45),
            );
        }

        // 2. 3x3 Navigation cross
        let cells: &[(&str, Option<&str>)] = &[
            ("行首", Some("home")),
            ("", Some("arrow_up")),
            ("行尾", Some("end")),
            ("", Some("arrow_left")),
            ("选取", None),
            ("", Some("arrow_right")),
            ("", Some("arrow_down")),
        ];
        for (i, &(lbl, ic_opt)) in cells.iter().enumerate() {
            let cl = eg.cross_rects[i];
            let rect = RectF::new(ox + cl.x, oy + cl.y, cl.w, cl.h);
            let is_sel = lbl == "选取" && state.edit_selecting;
            canvas.fill_round_rect(rect, 12.0 * u, if is_sel { pal.acc } else { pal.key });
            let fg = if is_sel { Rgba::WHITE } else { pal.ink };
            if let Some(ic) = ic_opt {
                if lbl.is_empty() {
                    let sz = 22.0 * u;
                    self.icons.draw(
                        canvas,
                        ic,
                        RectF::new(rect.x + (rect.w - sz) * 0.5, rect.y + (rect.h - sz) * 0.5, sz, sz),
                        fg,
                        2.0,
                    );
                } else {
                    self.text.draw_in_rect(canvas, lbl, rect, 14.0 * u, FontWeight::Medium, fg, Align::Center);
                }
            } else {
                self.text.draw_in_rect(canvas, lbl, rect, 14.5 * u, FontWeight::SemiBold, fg, Align::Center);
            }
        }

        // 3. Bottom action row (`全选 / 剪切 / 复制 / 粘贴 / 退格`)
        let acts = [
            ("select_all", "全选"),
            ("cut", "剪切"),
            ("copy", "复制"),
            ("paste", "粘贴"),
            ("backspace", "退格"),
        ];
        for (i, &(ic, lbl)) in acts.iter().enumerate() {
            let bl = eg.bot_rects[i];
            let rect = RectF::new(ox + bl.x, oy + bl.y, bl.w, bl.h);
            canvas.fill_round_rect(rect, 12.0 * u, pal.fn_key);
            if rect.w < 96.0 * u {
                let ic_sz = 17.5 * u;
                self.icons.draw(
                    canvas,
                    ic,
                    RectF::new(rect.x + (rect.w - ic_sz) * 0.5, rect.y + 8.0 * u, ic_sz, ic_sz),
                    pal.icon,
                    1.85,
                );
                self.text.draw_in_rect(
                    canvas,
                    lbl,
                    RectF::new(rect.x + 2.0 * u, rect.y + 28.0 * u, rect.w - 4.0 * u, rect.h - 30.0 * u),
                    11.5 * u,
                    FontWeight::Medium,
                    pal.ink,
                    Align::Center,
                );
            } else {
                let ic_sz = 20.0 * u;
                self.icons.draw(
                    canvas,
                    ic,
                    RectF::new(rect.x + 18.0 * u, rect.y + (rect.h - ic_sz) * 0.5, ic_sz, ic_sz),
                    pal.icon,
                    1.9,
                );
                self.text.draw_in_rect(
                    canvas,
                    lbl,
                    RectF::new(rect.x + 42.0 * u, rect.y, rect.w - 48.0 * u, rect.h),
                    14.5 * u,
                    FontWeight::Medium,
                    pal.ink,
                    Align::Left,
                );
            }
        }
    }

    fn render_symbols(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        if state.is_side_active() {
            let sg = SideSymbolsGeom::compute(&m, state.sym_cat);
            let syms = SYM_CATS[state.sym_cat.min(SYM_CATS.len() - 1)].1;

            // 1. Top 4×2 category pills + lock toggle (`~74 × 30 px` each, zero CJK overlap)
            for (i, &(name, _)) in SYM_CATS.iter().enumerate() {
                let lr = sg.cat_rects[i];
                let cr = RectF::new(ox + lr.x, oy + lr.y, lr.w, lr.h);
                let sel = i == state.sym_cat;
                canvas.fill_round_rect(cr, 9.0 * u, if sel { pal.acc_soft } else { pal.card });
                if sel {
                    canvas.stroke_round_rect(cr, 9.0 * u, 1.2, pal.acc.with_alpha(0.55));
                }
                self.text.draw_in_rect(
                    canvas,
                    name,
                    cr,
                    12.8 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                    if sel { pal.acc_ink } else { pal.ink2 },
                    Align::Center,
                );
            }
            let lock_local = sg.cat_rects[7];
            let lock_r = RectF::new(ox + lock_local.x, oy + lock_local.y, lock_local.w, lock_local.h);
            let locked = state.prefs.sym_lock;
            canvas.fill_round_rect(lock_r, 9.0 * u, if locked { pal.acc_soft } else { pal.fn_key });
            if locked {
                canvas.stroke_round_rect(lock_r, 9.0 * u, 1.2, pal.acc.with_alpha(0.55));
            }
            let l_fg = if locked { pal.acc_ink } else { pal.icon2 };
            let l_ic = RectF::new(
                lock_r.x + 10.0 * u,
                lock_r.y + (lock_r.h - 15.0 * u) * 0.5,
                15.0 * u,
                15.0 * u,
            );
            self.icons.draw(canvas, "lock", l_ic, l_fg, 1.85);
            self.text.draw_in_rect(
                canvas,
                "锁定",
                RectF::new(lock_r.x + 27.0 * u, lock_r.y, lock_r.w - 30.0 * u, lock_r.h),
                12.4 * u,
                FontWeight::Medium,
                l_fg,
                Align::Left,
            );

            // 2. Full-width natural-proportioned symbol grid (`~57 × 42 px` keys, ~70 symbols visible at once)
            let grid_r = RectF::new(
                ox + sg.grid_rect.x,
                oy + sg.grid_rect.y,
                sg.grid_rect.w,
                sg.grid_rect.h,
            );
            canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
            for (idx, &s) in syms.iter().enumerate() {
                let c = idx % sg.cols;
                let r = idx / sg.cols;
                let cy = grid_r.y + (r as f32) * sg.ch - state.panel_scroll_y;
                if cy + sg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                    continue;
                }
                let cell = RectF::new(
                    grid_r.x + (c as f32) * sg.cw + 2.5 * u,
                    cy + 2.5 * u,
                    sg.cw - 5.0 * u,
                    sg.ch - 5.0 * u,
                );
                canvas.fill_round_rect(cell, 9.0 * u, pal.key);
                let fsz = if s.len() > 6 {
                    12.2 * u
                } else if s.len() > 3 {
                    13.8 * u
                } else {
                    17.5 * u
                };
                self.text
                    .draw_in_rect(canvas, s, cell, fsz, FontWeight::Normal, pal.ink, Align::Center);
            }
            canvas.set_clip_round_rect(None);

            // 3. Bottom compact horizontal action bar (`返回 | 空格 | 退格 | 回车`)
            let b0 = sg.bot_rects[0];
            let back_r = RectF::new(ox + b0.x, oy + b0.y, b0.w, b0.h);
            canvas.fill_round_rect(back_r, 11.0 * u, pal.fn_key);
            self.text.draw_in_rect(
                canvas,
                "返回",
                back_r,
                13.8 * u,
                FontWeight::Medium,
                pal.ink,
                Align::Center,
            );

            for (bi, ic) in [(1usize, "__space"), (2, "backspace"), (3, "enter")] {
                let bl = sg.bot_rects[bi];
                let br = RectF::new(ox + bl.x, oy + bl.y, bl.w, bl.h);
                let is_enter = bi == 3;
                canvas.fill_round_rect(br, 11.0 * u, if is_enter { pal.acc } else { pal.fn_key });
                let sz = 20.0 * u;
                let iw = if ic == "__space" { sz * 1.8 } else { sz };
                self.icons.draw(
                    canvas,
                    ic,
                    RectF::new(br.x + (br.w - iw) * 0.5, br.y + (br.h - sz) * 0.5, iw, sz),
                    if is_enter { Rgba::WHITE } else { pal.icon },
                    2.0,
                );
            }
            return;
        }

        let sg = DockSymbolsGeom::compute(&m, state.prefs.mode == KbMode::Float, state.sym_cat);

        // Symbol grid
        let grid_r = RectF::new(
            ox + sg.grid_rect.x,
            oy + sg.grid_rect.y,
            sg.grid_rect.w,
            sg.grid_rect.h,
        );
        canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
        let syms = SYM_CATS[state.sym_cat.min(SYM_CATS.len() - 1)].1;
        for (idx, &s) in syms.iter().enumerate() {
            let c = idx % sg.cols;
            let r = idx / sg.cols;
            let cy = grid_r.y + (r as f32) * sg.ch - state.panel_scroll_y;
            if cy + sg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                continue;
            }
            let cell = RectF::new(
                grid_r.x + (c as f32) * sg.cw + 3.0 * u,
                cy + 3.0 * u,
                sg.cw - 6.0 * u,
                sg.ch - 6.0 * u,
            );
            canvas.fill_round_rect(cell, 9.0 * u, pal.key);
            let fsz = if s.len() > 4 { 12.5 * u } else { 18.0 * u };
            self.text.draw_in_rect(canvas, s, cell, fsz, FontWeight::Normal, pal.ink, Align::Center);
        }
        canvas.set_clip_round_rect(None);

        // Right column (`退格 / 空格 / 回车`)
        for (i, ic) in ["backspace", "__space", "enter"].iter().enumerate() {
            let rl = sg.right_rects[i];
            let rr = RectF::new(ox + rl.x, oy + rl.y, rl.w, rl.h);
            let is_enter = i == 2;
            canvas.fill_round_rect(rr, 10.0 * u, if is_enter { pal.acc } else { pal.fn_key });
            let sz = 22.0 * u;
            let iw = if *ic == "__space" { sz * 1.8 } else { sz };
            self.icons.draw(
                canvas,
                ic,
                RectF::new(rr.x + (rr.w - iw) * 0.5, rr.y + (rr.h - sz) * 0.5, iw, sz),
                if is_enter { Rgba::WHITE } else { pal.icon },
                2.0,
            );
        }

        // Bottom category bar (`返回` + 7 categories + `锁定`)
        let back_r = RectF::new(
            ox + sg.back_rect.x,
            oy + sg.back_rect.y,
            sg.back_rect.w,
            sg.back_rect.h,
        );
        canvas.fill_round_rect(back_r, 12.0 * u, pal.fn_key);
        self.text.draw_in_rect(canvas, "返回", back_r, 14.5 * u, FontWeight::Medium, pal.ink, Align::Center);

        let ct = RectF::new(
            ox + sg.cat_track_rect.x,
            oy + sg.cat_track_rect.y,
            sg.cat_track_rect.w,
            sg.cat_track_rect.h,
        );
        canvas.fill_round_rect(ct, 12.0 * u, pal.card);
        for (i, &(name, _)) in SYM_CATS.iter().enumerate() {
            let cr = RectF::new(ct.x + (i as f32) * sg.cat_w, ct.y, sg.cat_w, ct.h);
            let sel = i == state.sym_cat;
            if sel {
                canvas.fill_round_rect(cr.inset(3.0 * u, 5.0 * u), 9.0 * u, pal.acc_soft);
            }
            self.text.draw_in_rect(
                canvas,
                name,
                cr,
                13.5 * u,
                if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                if sel { pal.acc_ink } else { pal.ink3 },
                Align::Center,
            );
        }

        let lock_r = RectF::new(
            ox + sg.lock_rect.x,
            oy + sg.lock_rect.y,
            sg.lock_rect.w,
            sg.lock_rect.h,
        );
        let locked = state.prefs.sym_lock;
        canvas.fill_round_rect(lock_r, 12.0 * u, if locked { pal.acc_soft } else { pal.fn_key });
        let l_ic = RectF::new(
            lock_r.x + 14.0 * u,
            lock_r.y + (lock_r.h - 18.0 * u) * 0.5,
            18.0 * u,
            18.0 * u,
        );
        let l_fg = if locked { pal.acc_ink } else { pal.icon2 };
        self.icons.draw(canvas, "lock", l_ic, l_fg, 1.9);
        self.text.draw_in_rect(
            canvas,
            "锁定",
            RectF::new(lock_r.x + 34.0 * u, lock_r.y, lock_r.w - 40.0 * u, lock_r.h),
            13.5 * u,
            FontWeight::Medium,
            l_fg,
            Align::Left,
        );
    }

    fn render_emoji(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        if state.is_side_active() {
            let eg = SideEmojiGeom::compute(&m);
            let grid_r = RectF::new(
                ox + eg.grid_rect.x,
                oy + eg.grid_rect.y,
                eg.grid_rect.w,
                eg.grid_rect.h,
            );
            canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
            let items = state.emoji_items(state.emo_cat);
            for (idx, em) in items.iter().enumerate() {
                let c = idx % eg.cols;
                let r = idx / eg.cols;
                let cy = grid_r.y + (r as f32) * eg.ch - state.panel_scroll_y;
                if cy + eg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                    continue;
                }
                let cell = RectF::new(grid_r.x + (c as f32) * eg.cw, cy, eg.cw, eg.ch);
                self.text.draw_in_rect(
                    canvas,
                    em,
                    cell,
                    26.0 * u,
                    FontWeight::Normal,
                    Rgba::WHITE,
                    Align::Center,
                );
            }
            canvas.set_clip_round_rect(None);

            let ct = RectF::new(
                ox + eg.cat_track_rect.x,
                oy + eg.cat_track_rect.y,
                eg.cat_track_rect.w,
                eg.cat_track_rect.h,
            );
            canvas.fill_round_rect(ct, 10.0 * u, pal.card);
            for (i, &(name, _)) in EMOJI_CATS.iter().enumerate() {
                let cr = RectF::new(ct.x + (i as f32) * eg.cat_w, ct.y, eg.cat_w, ct.h);
                let sel = i == state.emo_cat;
                if sel {
                    canvas.fill_round_rect(cr.inset(2.0 * u, 3.0 * u), 8.0 * u, pal.acc_soft);
                }
                self.text.draw_in_rect(
                    canvas,
                    name,
                    cr,
                    12.5 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                    if sel { pal.acc_ink } else { pal.ink3 },
                    Align::Center,
                );
            }

            let back_r = RectF::new(
                ox + eg.back_rect.x,
                oy + eg.back_rect.y,
                eg.back_rect.w,
                eg.back_rect.h,
            );
            canvas.fill_round_rect(back_r, 11.0 * u, pal.fn_key);
            self.text.draw_in_rect(
                canvas,
                "ABC",
                back_r,
                14.0 * u,
                FontWeight::SemiBold,
                pal.ink,
                Align::Center,
            );

            let del_r = RectF::new(
                ox + eg.del_rect.x,
                oy + eg.del_rect.y,
                eg.del_rect.w,
                eg.del_rect.h,
            );
            canvas.fill_round_rect(del_r, 11.0 * u, pal.fn_key);
            let sz = 20.0 * u;
            self.icons.draw(
                canvas,
                "backspace",
                RectF::new(del_r.x + (del_r.w - sz) * 0.5, del_r.y + (del_r.h - sz) * 0.5, sz, sz),
                pal.icon,
                1.9,
            );
            return;
        }
        let eg = DockEmojiGeom::compute(&m, state.prefs.mode == KbMode::Float);
        let grid_r = RectF::new(
            ox + eg.grid_rect.x,
            oy + eg.grid_rect.y,
            eg.grid_rect.w,
            eg.grid_rect.h,
        );
        canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
        let items = state.emoji_items(state.emo_cat);
        for (idx, em) in items.iter().enumerate() {
            let c = idx % eg.cols;
            let r = idx / eg.cols;
            let cy = grid_r.y + (r as f32) * eg.ch - state.panel_scroll_y;
            if cy + eg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                continue;
            }
            let cell = RectF::new(grid_r.x + (c as f32) * eg.cw, cy, eg.cw, eg.ch);
            self.text.draw_in_rect(canvas, em, cell, 28.0 * u, FontWeight::Normal, Rgba::WHITE, Align::Center);
        }
        canvas.set_clip_round_rect(None);

        let back_r = RectF::new(
            ox + eg.back_rect.x,
            oy + eg.back_rect.y,
            eg.back_rect.w,
            eg.back_rect.h,
        );
        canvas.fill_round_rect(back_r, 12.0 * u, pal.fn_key);
        self.text.draw_in_rect(canvas, "ABC", back_r, 14.5 * u, FontWeight::SemiBold, pal.ink, Align::Center);

        let ct = RectF::new(
            ox + eg.cat_track_rect.x,
            oy + eg.cat_track_rect.y,
            eg.cat_track_rect.w,
            eg.cat_track_rect.h,
        );
        canvas.fill_round_rect(ct, 12.0 * u, pal.card);
        for (i, &(name, _)) in EMOJI_CATS.iter().enumerate() {
            let cr = RectF::new(ct.x + (i as f32) * eg.cat_w, ct.y, eg.cat_w, ct.h);
            let sel = i == state.emo_cat;
            if sel {
                canvas.fill_round_rect(cr.inset(3.0 * u, 5.0 * u), 9.0 * u, pal.acc_soft);
            }
            self.text.draw_in_rect(
                canvas,
                name,
                cr,
                13.5 * u,
                if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                if sel { pal.acc_ink } else { pal.ink3 },
                Align::Center,
            );
        }

        let del_r = RectF::new(
            ox + eg.del_rect.x,
            oy + eg.del_rect.y,
            eg.del_rect.w,
            eg.del_rect.h,
        );
        canvas.fill_round_rect(del_r, 12.0 * u, pal.fn_key);
        let sz = 22.0 * u;
        self.icons.draw(
            canvas,
            "backspace",
            RectF::new(del_r.x + (del_r.w - sz) * 0.5, del_r.y + (del_r.h - sz) * 0.5, sz, sz),
            pal.icon,
            1.9,
        );
    }

    fn render_candidates_panel(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        if state.is_side_active() {
            let cg = SideCandidatesGeom::compute(&m);
            let grid_r = RectF::new(
                ox + cg.grid_rect.x,
                oy + cg.grid_rect.y,
                cg.grid_rect.w,
                cg.grid_rect.h,
            );
            canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
            for (idx, cand) in state.candidates.iter().enumerate() {
                let c = idx % cg.cols;
                let r = idx / cg.cols;
                let cy = grid_r.y + (r as f32) * cg.ch - state.panel_scroll_y;
                if cy + cg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                    continue;
                }
                let cell = RectF::new(
                    grid_r.x + (c as f32) * cg.cw + 2.5 * u,
                    cy + 2.5 * u,
                    cg.cw - 5.0 * u,
                    cg.ch - 5.0 * u,
                );
                let sel = idx as i32 == state.cand_cursor.max(0);
                canvas.fill_round_rect(cell, 10.0 * u, if sel { pal.acc_soft } else { pal.card });
                self.text.draw_in_rect(
                    canvas,
                    cand,
                    cell,
                    16.5 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                    if sel { pal.acc_ink } else { pal.ink },
                    Align::Center,
                );
            }
            canvas.set_clip_round_rect(None);

            for (i, lbl) in ["收起", "退格", "重输"].iter().enumerate() {
                let bl = cg.bot_rects[i];
                let br = RectF::new(ox + bl.x, oy + bl.y, bl.w, bl.h);
                canvas.fill_round_rect(br, 10.0 * u, pal.fn_key);
                self.text
                    .draw_in_rect(canvas, lbl, br, 14.0 * u, FontWeight::Medium, pal.ink, Align::Center);
            }
            return;
        }
        let cg = DockCandidatesGeom::compute(&m, state.prefs.mode == KbMode::Float);
        let grid_r = RectF::new(
            ox + cg.grid_rect.x,
            oy + cg.grid_rect.y,
            cg.grid_rect.w,
            cg.grid_rect.h,
        );
        canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
        for (idx, cand) in state.candidates.iter().enumerate() {
            let c = idx % cg.cols;
            let r = idx / cg.cols;
            let cy = grid_r.y + (r as f32) * cg.ch - state.panel_scroll_y;
            if cy + cg.ch < grid_r.y || cy > grid_r.y + grid_r.h {
                continue;
            }
            let cell = RectF::new(
                grid_r.x + (c as f32) * cg.cw + 3.0 * u,
                cy + 3.0 * u,
                cg.cw - 6.0 * u,
                cg.ch - 6.0 * u,
            );
            let sel = idx as i32 == state.cand_cursor.max(0);
            canvas.fill_round_rect(cell, 10.0 * u, if sel { pal.acc_soft } else { pal.card });
            self.text.draw_in_rect(
                canvas,
                cand,
                cell,
                17.5 * u,
                if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                if sel { pal.acc_ink } else { pal.ink },
                Align::Center,
            );
        }
        canvas.set_clip_round_rect(None);

        for (i, lbl) in ["收起", "退格", "重输"].iter().enumerate() {
            let rl = cg.right_rects[i];
            let rr = RectF::new(ox + rl.x, oy + rl.y, rl.w, rl.h);
            canvas.fill_round_rect(rr, 10.0 * u, pal.fn_key);
            self.text.draw_in_rect(canvas, lbl, rr, 15.0 * u, FontWeight::Medium, pal.ink, Align::Center);
        }
    }

    fn render_clipboard(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let m = state.metrics;
        let u = m.u;
        let pal = &state.pal;
        let cg = ClipboardPanelGeom::compute(
            &m,
            state.prefs.mode == KbMode::Float || state.is_side_active(),
        );

        let cats = ["全部", "链接", "号码", "邮箱"];
        for (i, &c_lbl) in cats.iter().enumerate() {
            let cl = cg.cat_rects[i];
            let r = RectF::new(ox + cl.x, oy + cl.y, cl.w, cl.h);
            let sel = i == state.clip_cat;
            canvas.fill_round_rect(r, 18.0 * u, if sel { pal.acc_soft } else { pal.chip });
            self.text.draw_in_rect(
                canvas,
                c_lbl,
                r,
                13.5 * u,
                if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                if sel { pal.acc_ink } else { pal.ink3 },
                Align::Center,
            );
        }

        let grid_r = RectF::new(
            ox + cg.grid_rect.x,
            oy + cg.grid_rect.y,
            cg.grid_rect.w,
            cg.grid_rect.h,
        );
        let items = state.filtered_clipboard();
        if items.is_empty() {
            self.text.draw_in_rect(
                canvas,
                "暂无内容",
                grid_r,
                14.0 * u,
                FontWeight::Normal,
                pal.ink2,
                Align::Center,
            );
            return;
        }

        canvas.set_clip_round_rect(Some((grid_r, [12.0 * u; 4])));
        for (idx, (txt, pinned)) in items.iter().enumerate() {
            let local_card = cg.card_local_rect(idx, state.panel_scroll_y);
            let card = RectF::new(
                ox + local_card.x,
                oy + local_card.y,
                local_card.w,
                local_card.h,
            );
            if card.y + card.h < grid_r.y || card.y > grid_r.y + grid_r.h {
                continue;
            }
            canvas.fill_round_rect(card, 12.0 * u, pal.card);
            if *pinned {
                canvas.stroke_round_rect(card, 12.0 * u, 1.2, pal.acc.with_alpha(0.55));
            }
            self.text.draw_wrapped(
                canvas,
                txt,
                RectF::new(card.x + 12.0 * u, card.y + 10.0 * u, card.w - 52.0 * u, card.h - 20.0 * u),
                13.5 * u,
                FontWeight::Normal,
                pal.ink,
                3,
            );
            let pin_ic = RectF::new(card.x + card.w - 32.0 * u, card.y + 12.0 * u, 18.0 * u, 18.0 * u);
            self.icons.draw(
                canvas,
                "pin",
                pin_ic,
                if *pinned { pal.acc_ink } else { pal.ink2 },
                1.9,
            );
        }
        canvas.set_clip_round_rect(None);
    }

    // ---------------- Popups & Overlays ----------------

    fn render_overlays(&mut self, state: &OskState, canvas: &mut Canvas, ox: f32, oy: f32) {
        let u = state.metrics.u;
        let pal = &state.pal;

        // 1. Key press bubbles
        for b in state.bubbles.values() {
            let br = RectF::new(ox + b.rect.x, oy + b.rect.y, b.rect.w, b.rect.h);
            canvas.draw_soft_shadow(br, 14.0 * u, 8.0 * u, 3.0 * u, 0.28);
            canvas.fill_round_rect(br, 14.0 * u, pal.pop);
            canvas.stroke_round_rect(br, 14.0 * u, 1.0, pal.pop_line);
            if b.sub.is_empty() {
                self.text.draw_in_rect(
                    canvas,
                    &b.main,
                    br,
                    28.0 * u,
                    FontWeight::SemiBold,
                    pal.ink,
                    Align::Center,
                );
            } else {
                self.text.draw_in_rect(
                    canvas,
                    &b.main,
                    RectF::new(br.x, br.y + 6.0 * u, br.w, br.h * 0.58),
                    25.0 * u,
                    FontWeight::SemiBold,
                    pal.acc_ink,
                    Align::Center,
                );
                self.text.draw_in_rect(
                    canvas,
                    &b.sub,
                    RectF::new(br.x, br.y + br.h * 0.58, br.w, br.h * 0.36),
                    12.5 * u,
                    FontWeight::Normal,
                    pal.ink3,
                    Align::Center,
                );
            }
        }

        // 2. Long-press alternates strip
        if let Some(popup) = &state.alts {
            let cell_w = 64.0 * u;
            let box_w = (popup.items.len() as f32) * cell_w + 12.0 * u;
            let box_h = 68.0 * u;
            let bx = (popup.key_rect.x + popup.key_rect.w * 0.5 - box_w * 0.5)
                .clamp(6.0 * u, (state.metrics.kb_w - box_w - 6.0 * u).max(6.0 * u));
            let by = (popup.key_rect.y - box_h - 8.0 * u).max(4.0 * u);
            let ar = RectF::new(ox + bx, oy + by, box_w, box_h);
            canvas.draw_soft_shadow(ar, 14.0 * u, 10.0 * u, 3.0 * u, 0.30);
            canvas.fill_round_rect(ar, 14.0 * u, pal.pop);
            canvas.stroke_round_rect(ar, 14.0 * u, 1.0, pal.pop_line);
            for (i, item) in popup.items.iter().enumerate() {
                let cr = RectF::new(ar.x + 6.0 * u + (i as f32) * cell_w, ar.y + 6.0 * u, cell_w, box_h - 12.0 * u);
                let sel = i == popup.sel;
                if sel {
                    canvas.fill_round_rect(cr, 10.0 * u, pal.acc);
                }
                self.text.draw_in_rect(
                    canvas,
                    item,
                    cr,
                    20.0 * u,
                    if sel { FontWeight::SemiBold } else { FontWeight::Normal },
                    if sel { Rgba::WHITE } else { pal.ink },
                    Align::Center,
                );
            }
        }

        // 3. Delete slide-up Clear-All pill
        if let Some((pill_local, hot)) = state.clear_pill {
            let pr = RectF::new(ox + pill_local.x, oy + pill_local.y, pill_local.w, pill_local.h);
            canvas.draw_soft_shadow(pr, pr.h * 0.5, 8.0 * u, 3.0 * u, 0.28);
            let bg = if hot { pal.danger } else { pal.pop };
            let fg = if hot { Rgba::WHITE } else { pal.ink };
            canvas.fill_round_rect(pr, pr.h * 0.5, bg);
            canvas.stroke_round_rect(pr, pr.h * 0.5, 1.0, pal.pop_line);
            let lbl = if hot { "松手清空全部" } else { "↑ 上滑至此清空" };
            self.text.draw_in_rect(canvas, lbl, pr, 14.0 * u, FontWeight::SemiBold, fg, Align::Center);
        }

        // 4. Toast banner
        if let Some((msg, _)) = &state.toast {
            let (tw, _) = self.text.measure(msg, 14.0 * u, FontWeight::Medium, canvas.scale);
            let pw = (tw + 36.0 * u).max(110.0 * u);
            let ph = 38.0 * u;
            let tr = RectF::new(
                ox + (state.metrics.kb_w - pw) * 0.5,
                oy + state.metrics.band_h + 14.0 * u,
                pw,
                ph,
            );
            canvas.draw_soft_shadow(tr, ph * 0.5, 8.0 * u, 2.0 * u, 0.25);
            canvas.fill_round_rect(tr, ph * 0.5, pal.pop);
            canvas.stroke_round_rect(tr, ph * 0.5, 1.0, pal.pop_line);
            self.text.draw_in_rect(canvas, msg, tr, 14.0 * u, FontWeight::Medium, pal.ink, Align::Center);
        }
    }
}
