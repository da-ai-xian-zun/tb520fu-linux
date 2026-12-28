// SPDX-License-Identifier: MIT
use super::*;
use tb520fu_ui::widgets::SegmentedTabs;
impl CompanionTools {
    pub fn has_any_popover(&self) -> bool {
        self.island_open
            || self.win_menu.is_some()
            || self.tray_menu.is_some()
            || self.clip_popup.open
    }

    /// Close all 4 mutually-exclusive topbar popovers (`island_open`, `win_menu`, `tray_menu`,
    /// `clip_popup`). Returns `Some(item_id)` if an SNI `TrayMenuState` was open so the caller
    /// can emit `TrayCmd::CloseMenu`.
    pub fn close_all_popovers(&mut self) -> Option<String> {
        self.on_touch_cancel();
        self.island_open = false;
        self.win_menu = None;
        self.clip_popup.close();
        self.tray_menu.take().map(|tm| tm.item_id)
    }

    pub fn toggle_island_pop(&mut self, has_media: bool) -> Option<String> {
        if self.island_open {
            self.island_open = false;
            return None;
        }
        let closed_tray = self.close_all_popovers();
        self.island_open = has_media;
        closed_tray
    }

    pub fn open_tray_menu(&mut self, menu: crate::tray::TrayMenuState) -> Option<String> {
        let next_id = menu.item_id.clone();
        let prev_tray = self.close_all_popovers();
        self.tray_menu = Some(menu);
        prev_tray.filter(|id| id != &next_id)
    }

    pub fn toggle_clip_popup(&mut self) -> Option<String> {
        if self.annotation_active() {
            return None;
        }
        if self.clip_popup.open {
            self.clip_popup.close();
            return None;
        }
        let closed_tray = self.close_all_popovers();
        self.clip_popup.toggle();
        closed_tray
    }

    pub fn toggle_window_menu(
        &mut self,
        win_id: u64,
        cx: f32,
        ty: f32,
        is_floating: bool,
    ) -> Option<String> {
        if self.win_menu.is_some_and(|m| m.win_id == win_id) {
            self.win_menu = None;
            return None;
        }
        let closed_tray = self.close_all_popovers();
        HapticEngine::global().pulse_norm(
            HapticKind::Tick,
            (cx / self.last_screen_w.max(1.0)).clamp(0.0, 1.0),
        );
        self.win_menu = Some(WinMenuState {
            win_id,
            cx,
            ty,
            is_floating,
        });
        closed_tray
    }

    pub fn open_window_menu(&mut self, win_id: u64, cx: f32, ty: f32, is_floating: bool) {
        let _ = self.toggle_window_menu(win_id, cx, ty, is_floating);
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
            .set_target(if self.island_open && has_media {
                1.0
            } else {
                0.0
            });
    }

    pub(super) fn render_window(
        &mut self,
        ui: &mut UiScope<ToolHit>,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
    ) {
        let (sw, sh) = (self.last_screen_w, self.last_screen_h);
        let pal = ui.pal;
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
            let min_inner_w = if is_floating { 216.0_f32 } else { 196.0_f32 };
            let raw_row1_w = n * 54.0 + (n - 1.0) * pill_gap;
            let inner_w = raw_row1_w.max(min_inner_w).min((sw - 48.0).max(0.0));
            let mw = pad_x * 2.0 + inner_w;
            let mh = pad_y * 2.0 + pill_h * 2.0 + row_gap; // 93.0 >= MIN_BLUR_SIDE (40.0)
            let rad = 22.0_f32;

            let mx = (wm.cx - mw * 0.5).clamp(14.0, (sw - mw - 14.0).max(14.0));
            let target_my = if wm.ty <= (BAR_HEIGHT as f32) + 2.0 {
                (BAR_HEIGHT as f32) + 6.0
            } else {
                wm.ty + 14.0
            };
            let my = target_my.clamp((BAR_HEIGHT as f32) + 6.0, (sh - mh - 18.0).max(60.0));
            let card = RectF::new(mx, my, mw, mh);
            self.win_menu_rect = card;

            ui.canvas
                .draw_glass_shadow(card, rad, 16.0, 5.0, if pal.light { 0.18 } else { 0.30 });
            ui.canvas.fill_glass_panel(card, rad, pal, 1.0);
            ui.hits.push_barrier(card);
            let (first, second) = card.pad(pad_x, pad_y).split_v(0.5, row_gap);
            let active_idx = win_opt.filter(|w| !w.is_floating).and_then(|w| {
                prefs
                    .active_or_display_pct(w.tile_width, sw as f64, sh as f64)
                    .0
            });

            let labels: Vec<_> = presets.iter().map(|pct| format!("{pct}%")).collect();
            let segments: Vec<_> = labels
                .iter()
                .zip(&presets)
                .map(|(label, &pct)| {
                    (
                        label.as_str(),
                        ToolHit::WinSplitPreset {
                            win_id: wm.win_id,
                            pct,
                        },
                    )
                })
                .collect();
            if let Some(idx) = active_idx.filter(|_| (2..=6).contains(&segments.len())) {
                ui.segmented_tabs(
                    first,
                    SegmentedTabs {
                        segments: &segments,
                        active_pos: idx as f32,
                    },
                );
            } else {
                for (idx, &(label, hit)) in segments.iter().enumerate() {
                    pill(
                        ui,
                        first.grid_cell(segments.len(), 1, idx, 0, pill_gap, 0.0),
                        label,
                        hit,
                    );
                }
            }
            let actions = [
                ("贴回", ToolHit::WinMoveToTiling(wm.win_id)),
                ("居中", ToolHit::WinCenter(wm.win_id)),
                ("关闭", ToolHit::WinClose(wm.win_id)),
            ];
            let actions = &actions[usize::from(!is_floating)..];
            for (idx, &(label, hit)) in actions.iter().enumerate() {
                pill(
                    ui,
                    second.grid_cell(actions.len(), 1, idx, 0, pill_gap, 0.0),
                    label,
                    hit,
                );
            }
        }
    }

    pub(super) fn render_island(
        &mut self,
        ui: &mut UiScope<ToolHit>,
        sys: &SysSnapshot,
        has_media: bool,
        regions: &mut Vec<RectF>,
    ) {
        let (sw, sh) = (self.last_screen_w, self.last_screen_h);
        let pal = ui.pal;
        let ir = self.island_reveal.pos.clamp(0.0, 1.0);
        if ir > 0.004 {
            let ease = 1.0 - (1.0 - ir).powi(2);
            let alpha = (ir * ir * (3.0 - 2.0 * ir)).clamp(0.0, 1.0);
            let iw = 248.0_f32 + 124.0_f32 * ease; // >= MIN_BLUR_SIDE (40.0) throughout close
            let ih = 52.0_f32 + 24.0_f32 * ease; // >= MIN_BLUR_SIDE (40.0) throughout close
            let rad = (ih * 0.342).clamp(18.0, 26.0);
            let iy = (BAR_HEIGHT as f32) - 6.0 + 14.0 * ease;
            let card = RectF::new((sw - iw) * 0.5, iy, iw, ih);
            let interactive_island = self.island_open && has_media;
            if interactive_island {
                self.island_rect = card;
            }

            let monet = tb520fu_ui::vk_renderer::active_wallpaper_monet();
            ui.canvas.draw_glass_shadow(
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
                ui.canvas.fill_glass_corners_styled(
                    card, [rad; 4], pal, glass_tint, glass_rim, sheen, alpha,
                );
            } else {
                ui.canvas
                    .fill_round_rect(card, rad, pal.card.with_alpha(alpha));
                ui.canvas
                    .stroke_round_rect(card, rad, 1.0, pal.hair.with_alpha(alpha));
            }
            if interactive_island {
                regions.push(RectF::new(0.0, 0.0, sw, sh));
            }

            let content_alpha = (((ir - 0.14) / 0.86).clamp(0.0, 1.0) * alpha).clamp(0.0, 1.0);
            if content_alpha > 0.01 {
                ui.with_clip(card.inset(2.0, 1.0), [rad; 4], |ui| {
                    let art_sz = 36.0_f32 + 12.0_f32 * ease;
                    let art_rad = art_sz * 0.3125;
                    let art_pad_x = 10.0 + 4.0 * ease;
                    let art_r = RectF::new(
                        card.x + art_pad_x,
                        card.y + (ih - art_sz) * 0.5,
                        art_sz,
                        art_sz,
                    );
                    ui.canvas.fill_v_gradient(
                        art_r,
                        art_rad,
                        Rgba::hex(0x6366f1).with_alpha(content_alpha),
                        Rgba::hex(0xec4899).with_alpha(content_alpha),
                    );
                    ui.canvas.fill_radial_glow(
                        art_r,
                        art_rad,
                        art_r.x + art_r.w * 0.85,
                        art_r.y + art_r.h * 0.88,
                        art_r.w * 0.85,
                        Rgba::hex(0xfb923c).with_alpha(0.70 * content_alpha),
                    );
                    let ic_inset = art_sz * 0.28;
                    ui.icons.draw(
                        ui.canvas,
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
                        ui.text.draw_ellipsized(
                            ui.canvas,
                            m_title,
                            RectF::new(text_x, cy_mid - 20.0, text_w, 21.0),
                            14.0,
                            FontWeight::SemiBold,
                            pal.ink.with_alpha(content_alpha),
                            Align::Left,
                        );
                        ui.text.draw_ellipsized(
                            ui.canvas,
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
                            ui.canvas.fill_round_rect(
                                br,
                                bsz * 0.5,
                                pal.acc.with_alpha(0.92 * content_alpha),
                            );
                            ui.canvas.stroke_round_rect(
                                br,
                                bsz * 0.5,
                                1.0,
                                Rgba::rgba_f(255, 255, 255, 0.32 * content_alpha),
                            );
                        } else {
                            ui.canvas.fill_round_rect(br, bsz * 0.5, pill_well);
                            if pill_rim.a > 0 {
                                ui.canvas.stroke_round_rect(br, bsz * 0.5, 1.0, pill_rim);
                            }
                        }
                        let btn_inset = bsz * 0.258;
                        ui.icons.draw(
                            ui.canvas,
                            ic,
                            br.inset(btn_inset, btn_inset),
                            (if is_main { Rgba::WHITE } else { pal.ink }).with_alpha(content_alpha),
                            1.95,
                        );
                        if interactive_island {
                            ui.register_hit(br, hit);
                        }
                        bx += bsz + btn_gap;
                    }
                });
            }
        }
    }
}
fn pill(ui: &mut UiScope<ToolHit>, rect: RectF, label: &str, hit: ToolHit) {
    let p = ui.pal;
    ui.canvas.fill_round_rect(rect, rect.h * 0.5, p.chip);
    ui.text.draw_ellipsized(
        ui.canvas,
        label,
        rect.pad(3.0, 0.0),
        13.0,
        FontWeight::SemiBold,
        if matches!(hit, ToolHit::WinClose(_)) {
            p.danger
        } else {
            p.ink
        },
        Align::Center,
    );
    ui.register_hit(rect, hit);
}
