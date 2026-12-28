// SPDX-License-Identifier: MIT
use super::{Align, FontWeight, RectF, UiScope};

#[derive(Debug, Clone, Copy)]
pub struct InlineTextField<'a, H> {
    pub icon: Option<&'a str>,
    pub placeholder: &'a str,
    pub value: &'a str,
    /// UTF-8 byte position in the committed text.
    pub cursor: usize,
    pub preedit: Option<&'a str>,
    pub focused: bool,
    pub hit: Option<H>,
    pub clear_hit: Option<H>,
}

impl<H: Copy + Eq> UiScope<'_, H> {
    pub fn inline_text_field(&mut self, rect: RectF, field: InlineTextField<'_, H>) {
        self.inline_text_field_with_caret(rect, field);
    }

    /// Return the painted caret in logical pixels for the host input method.
    pub fn inline_text_field_with_caret(
        &mut self,
        rect: RectF,
        field: InlineTextField<'_, H>,
    ) -> Option<RectF> {
        if self.visible(rect).is_none() {
            return None;
        }
        let pal = self.pal;
        let u = self.u;
        let radius = (16.0 * u).min(rect.h * 0.5);
        self.canvas.fill_glass_panel(rect, radius, pal, 1.0);
        if field.focused {
            self.canvas
                .stroke_round_rect(rect, radius, 1.25 * u, pal.acc);
        }
        self.hit(rect, field.hit);
        let mut body = rect.pad(14.0 * u, 0.0);
        if let Some(name) = field.icon {
            let leading = body.cut_left(20.0 * u, 10.0 * u);
            self.icon(name, leading, 20.0, pal.icon2);
        }
        if !field.value.is_empty() {
            if let Some(clear) = field.clear_hit {
                let area = body.cut_right(20.0 * u, 10.0 * u);
                self.canvas.fill_round_rect(
                    area.align_box(20.0 * u, 20.0 * u, 0.5, 0.5),
                    10.0 * u,
                    pal.key,
                );
                self.icon("close", area, 13.0, pal.ink);
                self.register_hit(rect.align_box(44.0 * u, rect.h, 1.0, 0.5), clear);
            }
        }
        let weight = FontWeight::Medium;
        if !field.focused {
            let (label, color) = if field.value.is_empty() {
                (field.placeholder, pal.ink3)
            } else {
                (field.value, pal.ink)
            };
            self.label(label, body, 15.0, weight, color, Align::Left);
            return None;
        }
        if body.w <= 0.0 {
            return None;
        }
        let mut cursor = field.cursor.min(field.value.len());
        while !field.value.is_char_boundary(cursor) {
            cursor -= 1;
        }
        let (before, after) = field.value.split_at(cursor);
        let preedit = field.preedit.unwrap_or_default();
        let prefix_w = self.measure(before, 15.0, weight);
        let preedit_w = self.measure(preedit, 15.0, weight);
        let caret_w = 1.5 * u;
        let caret_x = (body.x + prefix_w + preedit_w).min(body.x + body.w - caret_w);
        let start = caret_x - prefix_w - preedit_w;
        let caret = RectF::new(caret_x, body.center().1 - 10.0 * u, caret_w, 20.0 * u);
        self.with_clip(body, [0.0; 4], |ui| {
            // The viewport clips the run so edits near the end remain visible.
            let run = |x: f32| RectF::new(x, body.y, (body.x + body.w - x).max(0.0), body.h);
            if preedit.is_empty() {
                ui.label(field.value, run(start), 15.0, weight, pal.ink, Align::Left);
            } else {
                ui.label(before, run(start), 15.0, weight, pal.ink, Align::Left);
                ui.label(
                    preedit,
                    run(start + prefix_w),
                    15.0,
                    weight,
                    pal.ink,
                    Align::Left,
                );
                ui.label(after, run(caret_x), 15.0, weight, pal.ink, Align::Left);
                let underline =
                    RectF::new(start + prefix_w, body.center().1 + 11.0 * u, preedit_w, u);
                ui.canvas.fill_rect(underline, pal.acc);
            }

            ui.canvas.fill_round_rect(caret, caret_w * 0.5, pal.acc);
        });
        self.visible(caret)
    }
}
