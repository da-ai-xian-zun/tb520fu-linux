// SPDX-License-Identifier: MIT
use super::{Align, AtlasBank, FontWeight, RectF, Rgba, SdfInstance, UiScope};

/// Retain one cache per TextEngine and reuse it on successive frames. Entries follow
/// draw order, so the working set is bounded by the busiest frame, not text history.
#[derive(Default)]
pub struct WidgetTextCache {
    slots: Vec<Line>,
    cursor: usize,
}

#[derive(PartialEq)]
struct Style {
    px: f32,
    scale: f32,
    font_scale: f32,
    weight: FontWeight,
    draw: Option<(f32, Align)>,
}

struct Line {
    label: String,
    style: Style,
    width: f32,
    epoch: u64,
    origin: (f32, f32),
    commands: Vec<SdfInstance>,
}

impl WidgetTextCache {
    fn slot(&mut self, label: &str, style: Style) -> (&mut Line, bool) {
        let i = self.cursor;
        self.cursor += 1;
        if i == self.slots.len() {
            self.slots.push(Line {
                label: label.into(),
                style,
                width: 0.0,
                epoch: 0,
                origin: (0.0, 0.0),
                commands: Vec::new(),
            });
            return (&mut self.slots[i], false);
        }
        let slot = &mut self.slots[i];
        if slot.label == label && slot.style == style {
            return (slot, true);
        }
        slot.label.clear();
        slot.label.push_str(label);
        slot.style = style;
        (slot, false)
    }
}

impl<'a, H: Copy + Eq> UiScope<'a, H> {
    /// Attach once per frame. One-off renders can use the TextEngine directly.
    pub fn with_text_cache(mut self, cache: &'a mut WidgetTextCache) -> Self {
        cache.cursor = 0;
        self.labels = Some(cache);
        self
    }

    pub(super) fn measure(&mut self, label: &str, size: f32, weight: FontWeight) -> f32 {
        if label.is_empty() {
            return 0.0;
        }
        let scale = self.canvas.scale;
        let px = size * self.u;
        let Some(cache) = &mut self.labels else {
            return self.text.measure(label, px, weight, scale).0;
        };
        let (line, hit) = cache.slot(
            label,
            Style {
                px,
                scale,
                font_scale: self.text.font_scale,
                weight,
                draw: None,
            },
        );
        if !hit {
            line.width = self.text.measure(label, px, weight, scale).0;
        }
        line.width
    }

    pub(super) fn label(
        &mut self,
        label: &str,
        mut rect: RectF,
        size: f32,
        weight: FontWeight,
        color: Rgba,
        align: Align,
    ) {
        if label.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 || color.a == 0 {
            return;
        }
        let px = size * self.u;
        let scale = self.canvas.scale;
        // Translate whole TextEngine runs on the physical pixel grid.
        let origin = ((rect.x * scale).round(), (rect.center().1 * scale).round());
        rect.x = origin.0 / scale;
        rect.y = origin.1 / scale - rect.h * 0.5;
        let Some(cache) = &mut self.labels else {
            self.text
                .draw_in_rect(self.canvas, label, rect, px, weight, color, align);
            return;
        };
        let (line, hit) = cache.slot(
            label,
            Style {
                px,
                scale,
                font_scale: self.text.font_scale,
                weight,
                draw: Some((rect.w, align)),
            },
        );
        let epoch = AtlasBank::global()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch;
        if hit && line.epoch == epoch {
            for mut cmd in line.commands.iter().copied() {
                cmd.rect[0] += origin.0 - line.origin.0;
                cmd.rect[1] += origin.1 - line.origin.1;
                cmd.color0 = color.to_vec4();
                self.canvas.push_instance(cmd);
            }
            return;
        }
        let first = self.canvas.instances.len();
        self.text
            .draw_in_rect(self.canvas, label, rect, px, weight, color, align);
        line.epoch = epoch;
        line.origin = origin;
        line.commands.clear();
        line.commands
            .extend_from_slice(&self.canvas.instances[first..]);
        // Replay must pick up the new frame's clip, even when it's unbounded.
        for cmd in &mut line.commands {
            cmd.clip_rect = [0.0; 4];
            cmd.clip_radii = [0.0; 4];
        }
    }
}
