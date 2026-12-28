// SPDX-License-Identifier: MIT
use super::*;

pub(super) fn buttons(ui: &mut Scope<'_>, area: RectF, t: f32, active: bool) -> RectF {
    let full = RectF { h: 50.0, ..area };
    ui.with_clip(area, [17.0; 4], |ui| {
        for (i, (icon, label, hit)) in [
            ("restart", "重启", CcHit::PowerReboot),
            ("rotate", "进安卓", CcHit::PowerRebootAndroid),
            ("power", "关机", CcHit::PowerShutdown),
        ]
        .into_iter()
        .enumerate()
        {
            let button = full.grid_cell(3, 1, i, 0, 8.0, 0.0);
            let (bg, fg) = if hit == CcHit::PowerShutdown {
                (ui.pal.danger, ui.pal.pill_fill)
            } else {
                (ui.pal.card, ui.pal.ink)
            };
            ui.canvas.fill_round_rect(button, 17.0, bg.with_alpha(t));
            let mut body = button.align_box(if i == 1 { 66.0 } else { 54.0 }, button.h, 0.5, 0.5);
            let icon_rect = body.cut_left(18.0, 5.0).align_box(18.0, 18.0, 0.5, 0.5);
            ui.icons
                .draw(ui.canvas, icon, icon_rect, fg.with_alpha(t), 2.0);
            ui.text.draw_in_rect(
                ui.canvas,
                label,
                body,
                13.0,
                FontWeight::SemiBold,
                fg.with_alpha(t),
                Align::Left,
            );
            if active && t > 0.75 {
                ui.register_hit(button, hit);
            }
        }
    });
    full.grid_cell(3, 1, 1, 0, 8.0, 0.0)
}

pub(super) fn confirm(ui: &mut Scope<'_>, panel: RectF, anchor: RectF) {
    let items = [
        ListRowItem::new("确认进安卓", Some(CcHit::ConfirmAndroid)),
        ListRowItem::new("取消", Some(CcHit::CancelAndroid)),
    ];
    ui.popover_card(
        panel,
        PopoverCard {
            anchor,
            width: 184.0,
            items: &items,
        },
    );
}
