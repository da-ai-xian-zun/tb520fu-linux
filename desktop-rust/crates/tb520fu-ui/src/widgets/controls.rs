// SPDX-License-Identifier: MIT
use super::{Align, FontWeight, RectF, Rgba, UiScope};

#[derive(Debug, Clone, Copy)]
pub struct ToggleSwitch<H> {
    pub on: bool,
    /// Thumb position, from off (0) to on (1).
    pub anim_t: f32,
    pub disabled: bool,
    pub hit: Option<H>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileState {
    Off,
    Active,
    Connecting,
    Disabled,
}

#[derive(Debug, Clone, Copy)]
pub struct QuickTileOrb<'a, H> {
    pub state: TileState,
    pub icon: &'a str,
    pub title: &'a str,
    pub status: Option<&'a str>,
    pub primary_hit: Option<H>,
    pub secondary_hit: Option<H>,
}

#[derive(Debug, Clone, Copy)]
pub struct SegmentedTabs<'a, H> {
    pub segments: &'a [(&'a str, H)],
    /// Fractional segment index, typically supplied by a spring.
    pub active_pos: f32,
}

impl<H: Copy + Eq> UiScope<'_, H> {
    pub(super) fn hit(&mut self, rect: RectF, id: Option<H>) {
        if let Some(id) = id {
            self.register_hit(rect, id);
        }
    }

    pub(super) fn icon(&mut self, name: &str, area: RectF, size: f32, color: Rgba) {
        let side = (size * self.u).min(area.w).min(area.h);
        self.icons.draw(
            self.canvas,
            name,
            area.align_box(side, side, 0.5, 0.5),
            color,
            2.0,
        );
    }

    pub fn toggle_switch(&mut self, rect: RectF, switch: ToggleSwitch<H>) {
        if self.visible(rect).is_none() {
            return;
        }
        let pal = self.pal;
        let t = switch.anim_t.clamp(0.0, 1.0);
        let opacity = if switch.disabled { 0.42 } else { 1.0 };
        let track = rect.align_box(46.0 * self.u, 28.0 * self.u, 0.5, 0.5);
        let rad = track.h.min(track.w) * 0.5;
        let rail = pal.key.lerp(pal.acc, t).with_alpha(opacity);
        self.canvas.fill_round_rect(track, rad, rail);
        let inset = rad * 0.18;
        let d = (rad - inset) * 2.0;
        let thumb = track.pad(inset, inset).align_box(d, d, t, 0.5);
        let knob = if switch.on { pal.pill_fill } else { pal.ink };
        self.canvas
            .fill_round_rect(thumb, d * 0.5, knob.with_alpha(opacity));
        if !switch.disabled {
            self.hit(rect, switch.hit);
        }
    }

    /// A single-action tile in a narrow grid. Reserve space for both lines before
    /// sizing the disc, so a display name never overlaps the following row.
    pub fn compact_tile(&mut self, rect: RectF, tile: QuickTileOrb<'_, H>) {
        if self.visible(rect).is_none() {
            return;
        }
        let p = self.pal;
        let u = self.u;
        let (bg, fg) = match tile.state {
            TileState::Active => (p.acc, p.pill_fill),
            TileState::Connecting => (p.acc_soft, p.acc),
            TileState::Off => (p.chip, p.icon),
            TileState::Disabled => (p.chip, p.ink3),
        };
        let mut top = rect;
        let status = top.cut_bottom(if tile.status.is_some() { 13.0 * u } else { 0.0 }, 0.0);
        let title = top.cut_bottom(18.0 * u, 2.0 * u);
        let size = top.h.min(top.w).min(50.0 * u);
        let disc = top.align_box(size, size, 0.5, 0.5);
        self.canvas.fill_round_rect(disc, size * 0.5, bg);
        self.icon(tile.icon, disc, 22.0, fg);
        self.label(
            tile.title,
            title,
            12.0,
            FontWeight::Medium,
            if tile.state == TileState::Disabled {
                p.ink3
            } else {
                p.ink
            },
            Align::Center,
        );
        if let Some(value) = tile.status {
            self.label(
                value,
                status,
                10.0,
                FontWeight::Normal,
                p.ink2,
                Align::Center,
            );
        }
        if tile.state != TileState::Disabled {
            self.hit(rect, tile.primary_hit);
        }
    }

    pub fn quick_tile_orb(&mut self, rect: RectF, tile: QuickTileOrb<'_, H>) {
        if self.visible(rect).is_none() {
            return;
        }
        let pal = self.pal;
        let u = self.u;
        let disabled = tile.state == TileState::Disabled;
        let (bg, orb, ink, icon) = match tile.state {
            TileState::Active => (
                pal.acc,
                pal.pill_fill.with_alpha(0.16),
                pal.pill_fill,
                pal.pill_fill,
            ),
            TileState::Connecting => (pal.acc_soft, pal.acc, pal.ink, pal.pill_fill),
            TileState::Off => (pal.fn_key, pal.key, pal.ink, pal.icon),
            TileState::Disabled => (
                pal.fn_key.with_alpha(0.65),
                pal.key.with_alpha(0.45),
                pal.ink.with_alpha(0.45),
                pal.icon.with_alpha(0.45),
            ),
        };
        self.canvas
            .fill_round_rect(rect, (22.0 * u).min(rect.h * 0.5), bg);
        let mut body = rect.pad(12.0 * u, 0.0);
        if !disabled {
            self.hit(rect, tile.primary_hit);
        }
        if let Some(id) = tile.secondary_hit {
            let arrow = body.cut_right(20.0 * u, 3.0 * u);
            self.icon("chevron_right", arrow, 17.0, ink.with_alpha(0.8));
            if !disabled {
                let (_, secondary) = rect.split_h(0.5, 0.0);
                self.register_hit(secondary, id);
            }
        }
        let side = (40.0 * u).min(rect.h * 0.70).min(body.w);
        let disc = body
            .cut_left(side, 10.0 * u)
            .align_box(side, side, 0.5, 0.5);
        self.canvas.fill_round_rect(disc, side * 0.5, orb);
        self.icon(tile.icon, disc, 23.0, icon);
        self.caption(body, tile.title, tile.status, ink, ink.with_alpha(0.88));
    }

    pub(super) fn caption(
        &mut self,
        area: RectF,
        title: &str,
        subtitle: Option<&str>,
        ink: Rgba,
        secondary: Rgba,
    ) {
        let mut top = area;
        if let Some(value) = subtitle.filter(|s| !s.is_empty()) {
            let block = area.align_box(area.w, 42.0 * self.u, 0.5, 0.5);
            let (title_rect, value_rect) = block.split_v(0.54, self.u);
            top = title_rect;
            self.label(
                value,
                value_rect,
                12.5,
                FontWeight::Medium,
                secondary,
                Align::Left,
            );
        }
        self.label(title, top, 15.0, FontWeight::SemiBold, ink, Align::Left);
    }

    pub fn segmented_tabs(&mut self, rect: RectF, tabs: SegmentedTabs<'_, H>) {
        let count = tabs.segments.len();
        if !(2..=6).contains(&count) || self.visible(rect).is_none() {
            return;
        }
        let pal = self.pal;
        let t = tabs.active_pos.max(0.0).min((count - 1) as f32);
        self.canvas.fill_round_rect(rect, rect.h * 0.5, pal.fn_key);
        let inset = 3.0 * self.u;
        let mut thumb = rect.grid_cell(count, 1, 0, 0, 0.0, 0.0);
        thumb.x += t * thumb.w;
        let thumb = thumb.pad(inset, inset);
        self.canvas.fill_round_rect(thumb, thumb.h * 0.5, pal.acc);
        for (i, &(label, hit)) in tabs.segments.iter().enumerate() {
            let cell = rect.grid_cell(count, 1, i, 0, 0.0, 0.0);
            self.register_hit(cell, hit);
            let amount = (1.0 - (i as f32 - t).abs()).max(0.0);
            let ink = pal.ink.lerp(pal.pill_fill, amount);
            self.label(
                label,
                cell.pad(inset, 0.0),
                14.0,
                FontWeight::SemiBold,
                ink,
                Align::Center,
            );
        }
    }
}
