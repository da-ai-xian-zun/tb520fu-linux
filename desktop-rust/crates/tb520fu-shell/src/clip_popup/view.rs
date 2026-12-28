// SPDX-License-Identifier: MIT
use super::*;
use tb520fu_ui::widgets::ListRowItem;

pub(super) fn format_rel_time(ts: i64, now: i64) -> String {
    let d = now.saturating_sub(ts).max(0);
    if d < 45 {
        "刚刚".into()
    } else if d < 3600 {
        format!("{} 分钟前", (d / 60).max(1))
    } else if d < 86400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86400)
    }
}

pub(super) fn format_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KB", (n + 512) / 1024)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

impl ClipEntry {
    fn height(&self) -> f32 {
        match self.kind {
            ClipKind::Text(_) => TEXT_ROW_H,
            ClipKind::Image { .. } => IMG_ROW_H,
        }
    }

    fn render(&self, ui: &mut UiScope<ClipHit>, row: RectF, now: i64) {
        let pal = ui.pal;
        ui.canvas
            .fill_round_rect(row, 15.0, if self.pinned { pal.acc_soft } else { pal.card });
        ui.register_hit(row, ClipHit::Select(self.id));
        let mut body = row;
        let del = body.cut_right(44.0, 0.0);
        let pin = body.cut_right(40.0, 0.0);
        let (title, size) = match &self.kind {
            ClipKind::Text(t) => (
                t.chars()
                    .take(120)
                    .collect::<String>()
                    .replace('\r', "")
                    .replace('\n', " ↵ "),
                format!("{} 字", t.chars().count()),
            ),
            ClipKind::Image {
                png,
                thumb,
                width,
                height,
                ..
            } => {
                let preview = body.cut_left(94.0, 0.0).pad_edges(10.0, 0.0, 10.0, 12.0);
                if let Some(bmp) = thumb {
                    bmp.draw_rounded(ui.canvas, preview, 9.0, 1.0, true);
                } else {
                    ui.canvas.fill_round_rect(preview, 9.0, pal.chip);
                    ui.icons.draw(
                        ui.canvas,
                        "image",
                        preview.align_box(24.0, 24.0, 0.5, 0.5),
                        pal.icon2,
                        1.9,
                    );
                }
                (format!("图片 {width}×{height}"), format_bytes(png.len()))
            }
        };
        let meta = format!(
            "{}{size} · {}",
            if self.from_clipd { "跨设备 · " } else { "" },
            format_rel_time(self.ts_epoch, now)
        );
        let mut item = ListRowItem::new(&title, None);
        item.subtitle = Some(&meta);
        ui.list_row_item(body, item);
        for (rect, icon, hit, active) in [
            (pin, "pin", ClipHit::TogglePin(self.id), self.pinned),
            (del, "trash", ClipHit::Delete(self.id), false),
        ] {
            let button = rect.align_box(32.0, 32.0, 0.5, 0.5);
            ui.canvas
                .fill_round_rect(button, 16.0, if active { pal.acc } else { pal.chip });
            ui.icons.draw(
                ui.canvas,
                icon,
                button.inset(8.0, 8.0),
                if active { pal.pill_fill } else { pal.icon2 },
                1.9,
            );
            ui.register_hit(rect, hit);
        }
    }
}

impl ClipboardHistoryState {
    pub fn render(
        &mut self,
        canvas: &mut Canvas,
        icons: &IconSet,
        text: &mut TextEngine,
        pal: &Palette,
        sw: f32,
        sh: f32,
    ) {
        self.hits.clear();
        self.last_screen_w = sw.max(1.0);
        if !self.open {
            self.card_rect = RectF::default();
            return;
        }
        let screen = RectF::new(0.0, 0.0, sw, sh);
        let card = screen.pad(16.0, 42.0).align_box(468.0, 568.0, 0.5, 0.5);
        self.card_rect = card;
        let mut ui = UiScope::new(canvas, icons, text, pal, &mut self.hits, 1.0);
        ui.canvas.fill_rect(
            screen,
            Rgba::BLACK.with_alpha(if pal.light { 0.14 } else { 0.30 }),
        );
        ui.canvas
            .draw_glass_shadow(card, 24.0, 22.0, 8.0, if pal.light { 0.22 } else { 0.38 });
        ui.canvas.fill_glass_panel(card, 24.0, pal, 1.0);
        let mut list = card.pad(18.0, 16.0);
        let mut header = list.cut_top(36.0, 16.0);
        let close = header.cut_right(36.0, 8.0);
        ui.canvas.fill_round_rect(close, 18.0, pal.chip);
        ui.icons
            .draw(ui.canvas, "close", close.inset(10.0, 10.0), pal.icon2, 2.0);
        ui.register_hit(close, ClipHit::Close);
        if self.entries.iter().any(|e| !e.pinned) {
            let clear = header.cut_right(60.0, 8.0);
            ui.canvas.fill_round_rect(clear, 18.0, pal.chip);
            ui.text.draw_in_rect(
                ui.canvas,
                "清空",
                clear,
                13.0,
                FontWeight::SemiBold,
                pal.ink2,
                Align::Center,
            );
            ui.register_hit(clear, ClipHit::ClearUnpinned);
        }
        ui.icons.draw(
            ui.canvas,
            "clipboard",
            header.cut_left(22.0, 9.0).align_box(22.0, 22.0, 0.5, 0.5),
            pal.acc,
            2.0,
        );
        ui.text.draw_ellipsized(
            ui.canvas,
            &format!("剪贴板  {}", self.entries.len()),
            header,
            16.5,
            FontWeight::SemiBold,
            pal.ink,
            Align::Left,
        );
        self.list_clip = list;
        let total = self.entries.iter().map(ClipEntry::height).sum::<f32>()
            + self.entries.len().saturating_sub(1) as f32 * ROW_GAP;
        self.scroll.set_lengths(total, list.h);
        if self.entries.is_empty() {
            ui.text.draw_in_rect(
                ui.canvas,
                "暂无记录",
                list,
                14.0,
                FontWeight::Medium,
                pal.ink3,
                Align::Center,
            );
            return;
        }
        let now = now_epoch();
        let mut y = list.y - self.scroll.offset();
        ui.with_clip(list, [12.0; 4], |ui| {
            for entry in &self.entries {
                let row = RectF::new(list.x, y, list.w, entry.height());
                y += row.h + ROW_GAP;
                if row.intersect(list).is_some() {
                    entry.render(ui, row, now);
                }
            }
        });
        if let Some(thumb) = self
            .scroll
            .thumb_rect(RectF::new(list.x + list.w + 6.0, list.y, 3.0, list.h), 28.0)
        {
            ui.canvas.fill_round_rect(thumb, 1.5, pal.ink3);
        }
    }
}
