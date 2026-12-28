// SPDX-License-Identifier: MIT
use super::*;

impl Curtain {
    pub(super) fn compute_slide_cache_key(
        &self,
        sw: f32,
        sh: f32,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
        notifs: &[NotifItem],
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sw.to_bits().hash(&mut h);
        sh.to_bits().hash(&mut h);
        (self.wing as u8).hash(&mut h);
        (self.portrait_tab as u8).hash(&mut h);
        self.power_open.hash(&mut h);
        self.android_confirm_until.is_some().hash(&mut h);
        self.edit_tiles_open.hash(&mut h);
        self.edit_selected_idx.hash(&mut h);
        self.wifi_open.hash(&mut h);
        self.bt_open.hash(&mut h);
        self.wifi_pw_ssid.hash(&mut h);
        self.wifi_pw_buf.chars().count().hash(&mut h);
        self.wifi_scan_until.is_some().hash(&mut h);
        (self.wifi_scroll.offset() as i32).hash(&mut h);
        (self.bt_scroll.offset() as i32).hash(&mut h);
        sys.wifi_list.len().hash(&mut h);
        sys.bt_peripherals.len().hash(&mut h);
        sys.time_hm.hash(&mut h);
        sys.date_short.hash(&mut h);
        sys.volume_pct.hash(&mut h);
        sys.muted.hash(&mut h);
        sys.brightness_pct.hash(&mut h);
        sys.autobright.hash(&mut h);
        sys.wifi_on.hash(&mut h);
        sys.wifi_link.hash(&mut h);
        sys.wifi_ssid.hash(&mut h);
        sys.wired_link.hash(&mut h);
        sys.bt_on.hash(&mut h);
        sys.bt_device.hash(&mut h);
        sys.media_playing.hash(&mut h);
        sys.media_title.hash(&mut h);
        notifs.len().hash(&mut h);
        notifs.last().map(|n| n.id).hash(&mut h);
        niri.windows.len().hash(&mut h);
        (prefs.skin as u8).hash(&mut h);
        (prefs.launch_mode as u8).hash(&mut h);
        prefs.auto_rotate.hash(&mut h);
        prefs.dnd.hash(&mut h);
        prefs.keep_awake.hash(&mut h);
        prefs.dsi_hdr.hash(&mut h);
        prefs.aspect_locked_presets.hash(&mut h);
        prefs.pen_orb.hash(&mut h);
        prefs.pen_corners.hash(&mut h);
        prefs.cc_tiles.hash(&mut h);
        prefs.night_light.hash(&mut h);
        prefs.reading_mode.hash(&mut h);
        prefs.high_refresh.hash(&mut h);
        sys.charge_limit.hash(&mut h);
        let ext = crate::sys_state::ext_display_state();
        ext.active.hash(&mut h);
        ext.peer_name.hash(&mut h);
        (self.app_menu.category as u8).hash(&mut h);
        self.app_menu.apps_rev.hash(&mut h);
        self.app_menu.query.hash(&mut h);
        self.app_menu.search_focused.hash(&mut h);
        (self.app_menu.scroll_y as i32).hash(&mut h);
        (self.cc_scroll.offset() as i32).hash(&mut h);
        (self.notif_scroll.offset() as i32).hash(&mut h);
        h.finish() | 1
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_sheet_contents(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
        notifs: &[NotifItem],
        sw: f32,
        sh: f32,
        p: f32,
        osk_bottom_inset: f32,
    ) {
        // A three-column sheet needs two 376px wings, margins, and a 480px menu.
        let portrait = sw < sh || sw < 1312.0;

        // 1. Single Full-Screen `.pull` Liquid Glass Sheet (1 BlurRect, 0 nested glass overdraw!)
        canvas.fill_glass_corners_styled(
            RectF::new(0.0, 0.0, sw, sh),
            [0.0; 4],
            pal,
            pal.glass_tint,
            Rgba::TRANSPARENT,
            0.0,
            p,
        );

        if sh - osk_bottom_inset < 120.0 {
            self.app_panel_rect = RectF::default();
            self.notif_panel_rect = RectF::default();
            self.cc_panel_rect = RectF::default();
            self.stop_lists();
            return;
        }
        let slide_dy = 0.0_f32;

        if portrait {
            self.render_portrait_layout(
                canvas,
                icons,
                text,
                pal,
                sys,
                niri,
                prefs,
                notifs,
                sw,
                sh,
                p,
                slide_dy,
                osk_bottom_inset,
            );
            return;
        }

        // 2. Landscape 3-Column Symmetric Layout (tuned for `1472x920` @ `2.0x` and wider external displays):
        //    - Outer columns (`通知` & `控制中心`) flush-aligned to left and right edges (`edge_pad = 20..24`).
        //    - Center column (`应用菜单`) centered with symmetric `gap` from both outer columns,
        //      stretching all the way to the bottom (`一直到底下`, `sh - 18` or above OSK when typing search!).
        let edge_pad = (sw * 0.0136).clamp(18.0, 24.0).round();
        let side_w = (sw * 0.258).clamp(376.0, 446.0).round();
        let gap = ((sw - 2.0 * edge_pad - 2.0 * side_w - 628.0) * 0.5)
            .clamp(22.0, 54.0)
            .round();
        let app_x = edge_pad + side_w + gap;
        let app_w = sw - 2.0 * app_x;

        let top_y = 20.0 + slide_dy;
        let col_bottom_y = (sh - 18.0 - osk_bottom_inset).max(top_y);

        let left_x = edge_pad;
        let right_x = sw - edge_pad - side_w;

        let (notif_x, cc_x) = match self.wing {
            PullWing::Right => (left_x, right_x),
            PullWing::Left => (right_x, left_x),
        };

        // 2a. Render Outer Notification Column (borderless directly on `.pull`)
        let notif_h = (col_bottom_y - top_y).min(680.0);
        let notif_panel = RectF::new(notif_x, top_y, side_w, notif_h);
        self.notif_panel_rect = notif_panel;
        self.render_notif_column(canvas, icons, text, pal, notifs, notif_panel, p);

        // 2b. Render Center Full-Height App Menu Column (`一直到底下`)
        let app_panel = RectF::new(app_x, top_y, app_w, col_bottom_y - top_y);
        self.app_panel_rect = app_panel;
        self.app_menu
            .render(canvas, icons, text, pal, niri, prefs, app_panel, p);

        // 2c. Render Outer Control Center Column (borderless directly on `.pull`)
        let max_cc_h = col_bottom_y - top_y;
        self.render_cc_column(
            canvas, icons, text, pal, sys, niri, prefs, cc_x, top_y, side_w, max_cc_h, p,
        );

        // Bottom subtle swipe-up pill
        if osk_bottom_inset < 10.0 {
            let pill_w = 54.0;
            let pill_h = 4.5;
            canvas.fill_round_rect(
                RectF::new((sw - pill_w) * 0.5, sh - 10.0, pill_w, pill_h),
                2.25,
                Rgba::WHITE.with_alpha(0.32 * p),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_portrait_layout(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        niri: &NiriSnapshot,
        prefs: &ShellPrefs,
        notifs: &[NotifItem],
        sw: f32,
        sh: f32,
        p: f32,
        slide_dy: f32,
        osk_bottom_inset: f32,
    ) {
        let tab_w = sw.min(260.0);
        let tab_h = 38.0;
        let tab_r = RectF::new((sw - tab_w) * 0.5, 16.0 + slide_dy, tab_w, tab_h);
        UiScope::new(canvas, icons, text, pal, &mut self.hits, 1.0).segmented_tabs(
            tab_r,
            SegmentedTabs {
                segments: &[
                    ("控制与通知", CcHit::PortraitTab(PortraitTab::ControlNotif)),
                    ("应用菜单", CcHit::PortraitTab(PortraitTab::Apps)),
                ],
                active_pos: if self.portrait_tab == PortraitTab::Apps {
                    1.0
                } else {
                    0.0
                },
            },
        );
        let top_y = tab_r.y + tab_h + 14.0;
        if self.portrait_tab == PortraitTab::Apps {
            self.cc_panel_rect = RectF::default();
            self.notif_panel_rect = RectF::default();
            let aw = (sw - 40.0).clamp(0.0, 760.0);
            let panel = RectF::new(
                (sw - aw) * 0.5,
                top_y,
                aw,
                (sh - top_y - 20.0 - osk_bottom_inset).max(0.0),
            );
            self.app_panel_rect = panel;
            self.app_menu
                .render(canvas, icons, text, pal, niri, prefs, panel, p);
        } else {
            self.app_panel_rect = RectF::default();
            let col_w = ((sw - 54.0) * 0.5).clamp(360.0, 480.0);
            if sw >= 780.0 {
                let x0 = (sw - (2.0 * col_w + 18.0)) * 0.5;
                let np = RectF::new(
                    x0,
                    top_y,
                    col_w,
                    (sh - top_y - 24.0 - osk_bottom_inset).clamp(0.0, 780.0),
                );
                self.notif_panel_rect = np;
                self.render_notif_column(canvas, icons, text, pal, notifs, np, p);
                self.render_cc_column(
                    canvas,
                    icons,
                    text,
                    pal,
                    sys,
                    niri,
                    prefs,
                    x0 + col_w + 18.0,
                    top_y,
                    col_w,
                    (sh - top_y - 24.0 - osk_bottom_inset).max(0.0),
                    p,
                );
            } else {
                let cw = (sw - 36.0).clamp(0.0, 480.0);
                let cx = (sw - cw) * 0.5;
                self.notif_panel_rect = RectF::default();
                self.render_cc_column(
                    canvas,
                    icons,
                    text,
                    pal,
                    sys,
                    niri,
                    prefs,
                    cx,
                    top_y,
                    cw,
                    (sh - top_y - 24.0 - osk_bottom_inset).max(0.0),
                    p,
                );
            }
        }
    }
}

fn header(
    ui: &mut Scope<'_>,
    mut area: RectF,
    sys: &SysSnapshot,
    edit: bool,
    power: bool,
    alpha: f32,
) {
    let pal = ui.pal;
    for (icon, active, hit) in [
        ("power", power, CcHit::HeaderPowerToggle),
        (
            if edit { "check" } else { "edit" },
            edit,
            CcHit::HeaderTileEditToggle,
        ),
    ] {
        let rect = area.cut_right(38.0, 8.0).pad_edges(25.0, 0.0, 3.0, 0.0);
        let bg = if !active {
            pal.chip
        } else if hit == CcHit::HeaderPowerToggle {
            pal.danger
        } else {
            pal.acc
        };
        ui.canvas.fill_round_rect(rect, 19.0, bg.with_alpha(alpha));
        ui.icons.draw(
            ui.canvas,
            icon,
            rect.pad(10.0, 10.0),
            if active { pal.pill_fill } else { pal.ink },
            2.0,
        );
        ui.register_hit(rect, hit);
    }
    let time = area.cut_top(43.0, 0.0);
    ui.text.draw_in_rect(
        ui.canvas,
        &sys.time_hm,
        time,
        42.0,
        FontWeight::Normal,
        pal.ink.with_alpha(alpha),
        Align::Left,
    );
    let date = if sys.date_long.is_empty() {
        &sys.date_short
    } else {
        &sys.date_long
    };
    ui.text.draw_in_rect(
        ui.canvas,
        date,
        area.pad(2.0, 0.0),
        13.0,
        FontWeight::Normal,
        pal.ink3.with_alpha(alpha),
        Align::Left,
    );
}

impl Curtain {
    #[allow(clippy::too_many_arguments)]
    fn render_cc_column(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sys: &SysSnapshot,
        _niri: &NiriSnapshot,
        prefs: &ShellPrefs,
        col_x: f32,
        top_y: f32,
        col_w: f32,
        max_h: f32,
        alpha: f32,
    ) {
        use quick_tiles::{grid_height, Mode};
        const GAP: f32 = 16.0;
        let link = sys.effective_wifi_link();
        let indicators = ConnectionIcons::new(sys, &link);
        let pp = self.power_spring.pos.clamp(0.0, 1.0);
        let wp = self.wifi_spring.pos.clamp(0.0, 1.0);
        let bp = self.bt_spring.pos.clamp(0.0, 1.0);
        let password_idx = self
            .wifi_pw_ssid
            .as_ref()
            .filter(|_| sys.wifi_on)
            .and_then(|s| sys.wifi_list.iter().position(|net| net.ssid == *s));
        let wifi = Drawer::new(
            wp,
            if sys.wifi_on { sys.wifi_list.len() } else { 0 },
            password_idx.is_some(),
            &mut self.wifi_scroll,
        );
        let devices = if bp > 0.0 && sys.bt_on {
            build_bt_drawer_items(sys)
        } else {
            Vec::new()
        };
        let bt = Drawer::new(bp, devices.len(), false, &mut self.bt_scroll);
        let toggles = build_quick_toggles(sys, prefs);
        let inactive = if self.edit_tiles_open {
            build_inactive_toggles(sys, prefs)
        } else {
            Vec::new()
        };
        let header_h = 66.0 + pp * (GAP + 50.0) + GAP;
        let grid_h = grid_height(toggles.len());
        let wired_h = if indicators.wired.is_some() {
            38.0
        } else {
            0.0
        };
        let media_h = media::HEIGHT;
        let content_h = header_h
            + grid_h
            + if self.edit_tiles_open {
                34.0 + GAP + 36.0 + GAP + 36.0 + grid_height(inactive.len())
            } else {
                66.0 + wired_h + wifi.height() + bt.height() + media_h + GAP
            };
        let panel = RectF::new(col_x, top_y, col_w, (content_h + 8.0).min(max_h));
        let resized = panel.h != self.cc_panel_rect.h;
        self.cc_panel_rect = panel;
        self.cc_scroll.set_lengths(content_h + 8.0, panel.h);
        if let Some(i) = password_idx.filter(|_| self.reveal_password || resized) {
            let start = i as f32 * connectivity::ROW;
            self.wifi_scroll.scroll_into_view(
                start,
                start + connectivity::ROW + connectivity::PASSWORD,
                0.0,
            );
            let top = header_h + 66.0 + wired_h;
            self.cc_scroll
                .scroll_into_view(top, top + wifi.height(), 4.0);
            self.reveal_password = false;
        }
        let mut stack = RectF::new(
            panel.x + 4.0,
            panel.y + 4.0 - self.cc_scroll.offset(),
            panel.w - 8.0,
            content_h,
        );
        let mut ui = UiScope::new(canvas, icons, text, pal, &mut self.hits, 1.0)
            .with_text_cache(&mut self.labels);
        // The sheet already covers this entire column with a blur region.
        let blur_count = ui.canvas.blur_rects.len();
        ui.with_clip(panel, [0.0; 4], |ui| {
            header(
                ui,
                stack.cut_top(66.0, GAP * pp),
                sys,
                self.edit_tiles_open,
                self.power_open,
                alpha,
            );
            let power = stack.cut_top(50.0 * pp, GAP);
            let anchor = if pp > 0.0 {
                power::buttons(ui, power, pp, self.power_open)
            } else {
                power
            };
            if self.edit_tiles_open {
                quick_tiles::editor(ui, stack.cut_top(34.0, GAP));
                quick_tiles::grid(
                    ui,
                    stack.cut_top(36.0 + grid_h, GAP),
                    &toggles,
                    Mode::Edit(self.edit_selected_idx),
                    alpha,
                );
                quick_tiles::grid(ui, stack, &inactive, Mode::Add, alpha);
            } else {
                let tile_row = stack.cut_top(66.0, 0.0);
                ui.u = 0.90;
                connectivity::tiles(ui, tile_row, sys, &link, &indicators);
                if wired_h > 0.0 {
                    connectivity::wired(ui, stack.cut_top(wired_h, 0.0), &indicators, sys);
                }
                ui.u = 1.0;
                let interactive = self.wifi_open && wp > 0.75;
                let card = connectivity::header(
                    "无线局域网",
                    indicators.wifi,
                    sys.wifi_on,
                    self.wifi_scan_until.is_some(),
                    interactive,
                    CcHit::WifiToggle,
                    CcHit::WifiRescan,
                );
                self.wifi_drawer_rect =
                    wifi.paint(ui, &mut stack, card, sys.wifi_on, |ui, list| {
                        let rows = wifi::WifiRows {
                            sys,
                            link: &link,
                            editing: self.wifi_pw_ssid.as_deref(),
                            password: &self.wifi_pw_buf,
                            interactive,
                        };
                        self.wifi_pw_caret_rect = rows.draw(ui, list, self.wifi_scroll.offset());
                    });
                let interactive = self.bt_open && bp > 0.75;
                let card = connectivity::header(
                    "蓝牙",
                    indicators.bluetooth,
                    sys.bt_on,
                    is_bt_discovering(),
                    interactive,
                    CcHit::BtToggle,
                    CcHit::BtRescan,
                );
                self.bt_drawer_rect = bt.paint(ui, &mut stack, card, sys.bt_on, |ui, list| {
                    bluetooth::rows(ui, list, &devices, self.bt_scroll.offset(), interactive);
                });
                (self.vol_rect, self.bri_rect, self.media_card_rect) =
                    media::render(ui, sys, panel, stack.cut_top(media_h, GAP), alpha);
                quick_tiles::grid(ui, stack, &toggles, Mode::Normal, alpha);
            }
            if self.android_confirm_until.is_some() {
                power::confirm(ui, panel, anchor);
            }
        });
        ui.canvas.blur_rects.truncate(blur_count);
    }
}
