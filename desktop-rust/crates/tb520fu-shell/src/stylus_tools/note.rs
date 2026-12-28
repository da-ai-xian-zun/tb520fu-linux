// SPDX-License-Identifier: MIT
use super::*;
use tb520fu_ui::widgets::InlineTextField;
impl CompanionTools {
    pub(super) fn render_note(&mut self, ui: &mut UiScope<ToolHit>) -> RectF {
        let (sw, sh) = (self.last_screen_w, self.last_screen_h);
        let pal = ui.pal;
        let nw = 368.0_f32.min((sw - 32.0).max(0.0));
        let nh = 264.0_f32.min((sh - 72.0).max(0.0));
        let nx = self.note_pos.0.clamp(16.0, (sw - nw - 16.0).max(16.0));
        let ny = self
            .note_pos
            .1
            .clamp((BAR_HEIGHT as f32) + 12.0, (sh - nh - 16.0).max(60.0));
        let card = RectF::new(nx, ny, nw, nh);
        self.note_header_rect = RectF::new(nx, ny, nw - 84.0, 44.0);

        self.note_pos = (nx, ny);
        ui.canvas
            .draw_glass_shadow(card, 24.0, 18.0, 6.0, if pal.light { 0.18 } else { 0.32 });
        ui.canvas.fill_glass_panel(card, 24.0, pal, 1.0);
        ui.hits.push_barrier(card);
        ui.icons.draw(
            ui.canvas,
            "note",
            RectF::new(nx + 16.0, ny + 13.0, 18.0, 18.0),
            pal.active_drawer_ink,
            2.0,
        );
        ui.text.draw_in_rect(
            ui.canvas,
            "便签",
            RectF::new(nx + 40.0, ny + 10.0, 120.0, 24.0),
            14.5,
            FontWeight::SemiBold,
            pal.ink,
            Align::Left,
        );

        icon_button(
            ui,
            RectF::new(nx + nw - 80.0, ny + 7.0, 32.0, 32.0),
            "trash",
            false,
            ToolHit::NoteClear,
        );
        icon_button(
            ui,
            RectF::new(nx + nw - 42.0, ny + 7.0, 32.0, 32.0),
            "close",
            false,
            ToolHit::NoteClose,
        );
        let mut body = card.pad_edges(48.0, 14.0, 14.0, 14.0);
        ui.register_hit(body, ToolHit::NoteFocusInput);
        let mut lines = self.note_text.rsplit('\n');
        let current = lines.next().unwrap_or_default();
        if self.note_focused {
            let field = body.cut_bottom(40.0, 8.0);
            let caret = ui.inline_text_field_with_caret(
                field,
                InlineTextField {
                    value: current,
                    cursor: current.len(),
                    preedit: Some(&self.note_ime_preedit),
                    focused: true,
                    hit: None,
                    clear_hit: None,
                    placeholder: "便签",
                    icon: None,
                },
            );
            self.note_caret_rect = caret.map(|r| (r.x.round() as i32, r.y.round() as i32, 2, 20));
        } else {
            lines = self.note_text.rsplit('\n');
        }
        let count = (body.h / 22.0) as usize;
        let visible: Vec<_> = lines.take(count).collect();
        for line in visible.into_iter().rev() {
            let row = body.cut_top(22.0, 0.0);
            ui.text.draw_ellipsized(
                ui.canvas,
                line,
                row,
                14.0,
                FontWeight::Medium,
                pal.ink,
                Align::Left,
            );
        }
        card
    }
}
