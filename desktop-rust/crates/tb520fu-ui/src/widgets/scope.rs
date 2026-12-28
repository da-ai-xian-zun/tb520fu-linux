// SPDX-License-Identifier: MIT
use crate::canvas::{Canvas, RectF};
use crate::color::Palette;
use crate::svg_icons::IconSet;
use crate::text::TextEngine;

struct HitEntry<H> {
    rect: RectF,
    // None consumes the hit without dispatching an action.
    action: Option<H>,
}

/// Entries follow paint order. Retain the table between frames and call clear before drawing.
pub struct HitTable<H: Copy + Eq> {
    entries: Vec<HitEntry<H>>,
}

impl<H: Copy + Eq> Default for HitTable<H> {
    fn default() -> Self {
        Self::with_capacity(64)
    }
}

impl<H: Copy + Eq> HitTable<H> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push(&mut self, rect: RectF, id: H) {
        self.entries.push(HitEntry {
            rect,
            action: Some(id),
        });
    }

    pub fn push_barrier(&mut self, rect: RectF) {
        self.entries.push(HitEntry { rect, action: None });
    }

    /// Inspect registered action rectangles in paint order, excluding barriers.
    pub fn regions(&self) -> impl Iterator<Item = (&RectF, &H)> {
        self.entries
            .iter()
            .filter_map(|e| Some((&e.rect, e.action.as_ref()?)))
    }

    pub fn hit_test(&self, px: f32, py: f32) -> Option<H> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.rect.contains(px, py))?
            .action
    }
}

/// A short-lived borrow of the frame's drawing and input targets, in logical pixels.
pub struct UiScope<'a, H: Copy + Eq> {
    pub canvas: &'a mut Canvas,
    pub icons: &'a IconSet,
    pub text: &'a mut TextEngine,
    pub pal: &'a Palette,
    pub hits: &'a mut HitTable<H>,
    pub u: f32,
    pub(super) labels: Option<&'a mut super::WidgetTextCache>,
}

impl<'a, H: Copy + Eq> UiScope<'a, H> {
    pub fn new(
        canvas: &'a mut Canvas,
        icons: &'a IconSet,
        text: &'a mut TextEngine,
        pal: &'a Palette,
        hits: &'a mut HitTable<H>,
        u: f32,
    ) -> Self {
        Self {
            canvas,
            icons,
            text,
            pal,
            hits,
            u,
            labels: None,
        }
    }

    pub(super) fn visible(&self, rect: RectF) -> Option<RectF> {
        if !(rect.w > 0.0 && rect.h > 0.0) {
            return None;
        }
        match self.canvas.current_clip_rect() {
            Some(clip) => rect.intersect(clip),
            None => Some(rect),
        }
    }

    pub fn register_hit(&mut self, rect: RectF, id: H) -> Option<RectF> {
        let visible = self.visible(rect)?;
        self.hits.push(visible, id);
        Some(visible)
    }

    /// Nest rectangular viewports. Keep radii only where a source corner survives.
    pub fn with_clip<R>(
        &mut self,
        rect: RectF,
        radii: [f32; 4],
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let saved = self.canvas.save_clip();
        let clip = self.visible(rect).unwrap_or_default();
        let mut corners = surviving_corners(clip, rect, radii);
        if let (Some(parent), Some((_, physical))) = (self.canvas.current_clip_rect(), saved) {
            let outer = surviving_corners(clip, parent, physical.map(|v| v / self.canvas.scale));
            for (inner, outer) in corners.iter_mut().zip(outer) {
                *inner = inner.max(outer);
            }
        }
        self.canvas.set_clip_round_rect(Some((clip, corners)));
        let discard = (clip.w <= 0.0 || clip.h <= 0.0).then_some((
            self.canvas.instances.len(),
            self.canvas.blur_rects.len(),
            self.hits.len(),
        ));
        let guard = ClipGuard {
            scope: self,
            saved,
            discard,
        };
        f(guard.scope)
    }
}

fn surviving_corners(clip: RectF, src: RectF, radii: [f32; 4]) -> [f32; 4] {
    let left = clip.x <= src.x;
    let top = clip.y <= src.y;
    let right = clip.x + clip.w >= src.x + src.w;
    let bottom = clip.y + clip.h >= src.y + src.h;
    let keep = [left && top, right && top, right && bottom, left && bottom];
    let limit = clip.w.min(clip.h) * 0.5;
    std::array::from_fn(|i| {
        if keep[i] {
            radii[i].max(0.0).min(limit)
        } else {
            0.0
        }
    })
}

struct ClipGuard<'s, 'a, H: Copy + Eq> {
    scope: &'s mut UiScope<'a, H>,
    saved: Option<([f32; 4], [f32; 4])>,
    discard: Option<(usize, usize, usize)>,
}

impl<H: Copy + Eq> Drop for ClipGuard<'_, '_, H> {
    fn drop(&mut self) {
        // A zero-sized shader clip disables clipping. Discard the commands while
        // still letting an empty scope return its callback's result.
        if let Some((instances, blurs, hits)) = self.discard {
            self.scope.canvas.instances.truncate(instances);
            self.scope.canvas.blur_rects.truncate(blurs);
            self.scope.hits.entries.truncate(hits);
        }
        self.scope.canvas.restore_clip(self.saved);
    }
}

#[test]
fn clear_reuses_storage_across_frames() {
    let mut hits = HitTable::with_capacity(16);
    let start = hits.entries.as_ptr();
    for _ in 0..120 {
        for i in 0..16 {
            hits.push(RectF::new(0.0, 0.0, 10.0, 20.0), i);
        }
        assert_eq!(hits.entries.as_ptr(), start);
        hits.clear();
        assert!(hits.is_empty());
    }
}
