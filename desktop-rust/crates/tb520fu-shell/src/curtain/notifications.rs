// SPDX-License-Identifier: MIT
use super::*;

impl Curtain {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_notif_column(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        notifs: &[NotifItem],
        panel: RectF,
        alpha: f32,
    ) {
        if panel.h < 74.0 {
            self.notif_scroll.set_lengths(0.0, 0.0);
            return;
        }
        let mut ui = UiScope::new(canvas, icons, text, pal, &mut self.hits, 1.0);
        let pad = 4.0;
        let ix = panel.x + pad;
        let iw = panel.w - 2.0 * pad;
        let hy = panel.y + 4.0;

        let hdr_lbl = if notifs.is_empty() {
            "通知".to_string()
        } else {
            format!("通知 · {}", notifs.len())
        };
        ui.text.draw_in_rect(
            ui.canvas,
            &hdr_lbl,
            RectF::new(ix + 2.0, hy, 160.0, 30.0),
            14.2,
            FontWeight::SemiBold,
            pal.ink3.with_alpha(alpha),
            Align::Left,
        );
        if !notifs.is_empty() {
            let clr_r = RectF::new(panel.x + panel.w - pad - 58.0, hy + 1.0, 58.0, 28.0);
            ui.canvas
                .fill_round_rect(clr_r, 14.0, pal.chip.with_alpha(alpha));
            ui.text.draw_in_rect(
                ui.canvas,
                "清除",
                clr_r,
                12.5,
                FontWeight::Medium,
                pal.ink.with_alpha(alpha),
                Align::Center,
            );
            ui.register_hit(clr_r, CcHit::ClearAllNotifs);
        }

        let list_y = hy + 40.0;
        let list_h = (panel.y + panel.h - pad - list_y).max(0.0);
        let list_r = RectF::new(ix, list_y, iw, list_h);

        if notifs.is_empty() {
            self.notif_scroll.set_lengths(0.0, list_h);
            ui.text.draw_in_rect(
                ui.canvas,
                "暂无通知",
                RectF::new(ix + 2.0, list_y + 2.0, iw - 4.0, 28.0),
                14.0,
                FontWeight::Normal,
                pal.ink3.with_alpha(0.68 * alpha),
                Align::Left,
            );
            return;
        }

        let item_h = 90.0_f32;
        let item_gap = 10.0_f32;
        let total_h =
            (notifs.len() as f32) * item_h + ((notifs.len().saturating_sub(1)) as f32) * item_gap;
        self.notif_scroll.set_lengths(total_h, list_h);
        let offset = self.notif_scroll.offset();
        ui.with_clip(list_r, [20.0; 4], |ui| {
            for (ni, n) in notifs.iter().rev().enumerate() {
                let ny = list_r.y + (ni as f32) * (item_h + item_gap) - offset;
                if ny + item_h < list_r.y - 2.0 || ny > list_r.y + list_r.h + 2.0 {
                    continue;
                }
                let nr = RectF::new(ix, ny, iw, item_h);
                ui.canvas
                    .fill_round_rect(nr, 20.0, pal.card.with_alpha(alpha));

                // Crafted colorful squircle app icon (`36x36`, `10.5px` radius)
                let (c_top, c_bot, glyph) = notif_app_style(&n.app_name);
                let ico_r = RectF::new(nr.x + 14.0, nr.y + 14.0, 36.0, 36.0);
                ui.canvas.fill_v_gradient(
                    ico_r,
                    10.5,
                    c_top.with_alpha(alpha),
                    c_bot.with_alpha(alpha),
                );
                ui.canvas
                    .stroke_round_rect(ico_r, 10.5, 1.0, Rgba::WHITE.with_alpha(0.24 * alpha));
                icons.draw(
                    ui.canvas,
                    glyph,
                    ico_r.inset(8.5, 8.5),
                    Rgba::WHITE.with_alpha(alpha),
                    2.0,
                );

                let tx = nr.x + 62.0;
                let tw = (nr.w - 77.0).max(60.0);
                ui.text.draw_in_rect(
                    ui.canvas,
                    &n.app_name,
                    RectF::new(tx, nr.y + 11.0, tw - 52.0, 18.0),
                    12.0,
                    FontWeight::Medium,
                    pal.ink3.with_alpha(alpha),
                    Align::Left,
                );
                ui.text.draw_in_rect(
                    ui.canvas,
                    &n.time_hm,
                    RectF::new(nr.x + nr.w - 63.0, nr.y + 11.0, 48.0, 18.0),
                    12.0,
                    FontWeight::Normal,
                    pal.ink3.with_alpha(alpha),
                    Align::Right,
                );
                ui.text.draw_in_rect(
                    ui.canvas,
                    &n.summary,
                    RectF::new(tx, nr.y + 31.0, tw, 22.0),
                    14.2,
                    FontWeight::SemiBold,
                    pal.ink.with_alpha(alpha),
                    Align::Left,
                );
                if !n.body.is_empty() {
                    ui.text.draw_in_rect(
                        ui.canvas,
                        &n.body,
                        RectF::new(tx, nr.y + 54.0, tw, 22.0),
                        12.6,
                        FontWeight::Normal,
                        pal.ink3.with_alpha(alpha),
                        Align::Left,
                    );
                }
                ui.register_hit(nr, CcHit::DismissNotif(n.id));
            }
        });
    }
}
pub(crate) fn notif_app_style(app_name: &str) -> (Rgba, Rgba, &'static str) {
    let low = app_name.to_ascii_lowercase();
    if low.contains("chat")
        || low.contains("telegram")
        || low.contains("wechat")
        || app_name.contains("聊天")
        || app_name.contains("消息")
    {
        (Rgba::hex(0x22c55e), Rgba::hex(0x15803d), "chat")
    } else if low.contains("cal") || app_name.contains("日历") || app_name.contains("提醒") {
        (Rgba::hex(0xf43f5e), Rgba::hex(0xbe123c), "cal")
    } else if low.contains("mail") || app_name.contains("邮件") {
        (Rgba::hex(0x38bdf8), Rgba::hex(0x0284c7), "mail")
    } else if app_name.contains("笔") || low.contains("pen") || app_name.contains("守护") {
        (Rgba::hex(0x3b82f6), Rgba::hex(0x1d4ed8), "stylus")
    } else if app_name.contains("蓝牙") || low.contains("blue") {
        (Rgba::hex(0x6366f1), Rgba::hex(0x4338ca), "bluetooth")
    } else {
        (Rgba::hex(0x14b8a6), Rgba::hex(0x0f766e), "bell")
    }
}
