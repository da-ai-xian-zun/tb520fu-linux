// SPDX-License-Identifier: MIT
use super::{Align, FontWeight, RectF, Rgba, ToggleSwitch, UiScope};

#[derive(Debug, Clone, Copy)]
pub enum RowLeading<'a> {
    Icon(&'a str),
    Dot(Rgba),
}

#[derive(Debug, Clone, Copy)]
pub enum RowTrailing<'a, H> {
    None,
    Text(&'a str),
    Chevron {
        value: &'a str,
    },
    Switch {
        on: bool,
        anim_t: f32,
        toggle_hit: Option<H>,
    },
    Check {
        checked: bool,
    },
    PillButton {
        label: &'a str,
        hit: H,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ListRowItem<'a, H> {
    pub leading: Option<RowLeading<'a>>,
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    pub trailing: RowTrailing<'a, H>,
    pub pressed: bool,
    pub hit: Option<H>,
}

impl<'a, H> ListRowItem<'a, H> {
    pub fn new(title: &'a str, hit: Option<H>) -> Self {
        Self {
            leading: None,
            title,
            subtitle: None,
            trailing: RowTrailing::None,
            pressed: false,
            hit,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ExpandableHeroCard<'a, H> {
    pub icon: &'a str,
    pub title: &'a str,
    pub status: &'a str,
    pub switch: Option<ToggleSwitch<H>>,
    pub expand_t: f32,
    pub header_hit: Option<H>,
}

#[derive(Debug, Clone, Copy)]
pub struct PopoverCard<'a, H> {
    pub anchor: RectF,
    pub width: f32,
    pub items: &'a [ListRowItem<'a, H>],
}

/// Shrink oversized popovers first, then translate them into the parent viewport.
pub fn clamp_popover_rect(desired: RectF, viewport: RectF) -> RectF {
    let mut result = viewport.align_box(desired.w, desired.h, 0.0, 0.0);
    result.x = desired
        .x
        .max(viewport.x)
        .min(viewport.x + (viewport.w - result.w).max(0.0));
    result.y = desired
        .y
        .max(viewport.y)
        .min(viewport.y + (viewport.h - result.h).max(0.0));
    result
}

impl<H: Copy + Eq> UiScope<'_, H> {
    fn trailing_value(&mut self, body: &mut RectF, value: &str) {
        if value.is_empty() {
            return;
        }
        let w = self.measure(value, 14.0, FontWeight::Medium) + 2.0 * self.u;
        let area = body.cut_right(w.min(body.w * 0.5), 8.0 * self.u);
        self.label(
            value,
            area,
            14.0,
            FontWeight::Medium,
            self.pal.ink3,
            Align::Right,
        );
    }

    pub fn list_row_item(&mut self, rect: RectF, row: ListRowItem<'_, H>) {
        if self.visible(rect).is_none() {
            return;
        }
        let pal = self.pal;
        let u = self.u;
        if row.pressed {
            self.canvas.fill_round_rect(rect, 15.0 * u, pal.key_p);
        }
        self.hit(rect, row.hit);
        let mut body = rect.pad(14.0 * u, 0.0);
        if let Some(leading) = row.leading {
            let slot = body.cut_left(24.0 * u, 12.0 * u);
            match leading {
                RowLeading::Icon(name) => self.icon(name, slot, 22.0, pal.icon),
                RowLeading::Dot(color) => {
                    let dot = slot.align_box(8.0 * u, 8.0 * u, 0.5, 0.5);
                    self.canvas.fill_round_rect(dot, dot.w * 0.5, color);
                }
            }
        }
        match row.trailing {
            RowTrailing::None => {}
            RowTrailing::Text(value) => self.trailing_value(&mut body, value),
            RowTrailing::Chevron { value } => {
                let end = body.cut_right(16.0 * u, 6.0 * u);
                self.icon("chevron_right", end, 16.0, pal.ink3);
                self.trailing_value(&mut body, value);
            }
            RowTrailing::Switch {
                on,
                anim_t,
                toggle_hit,
            } => {
                let end = body.cut_right(48.0 * u, 10.0 * u);
                self.toggle_switch(
                    end,
                    ToggleSwitch {
                        on,
                        anim_t,
                        disabled: false,
                        hit: toggle_hit,
                    },
                );
            }
            RowTrailing::Check { checked } => {
                let end = body.cut_right(22.0 * u, 8.0 * u);
                if checked {
                    self.icon("check", end, 22.0, pal.active_drawer_ink);
                }
            }
            RowTrailing::PillButton { label, hit } => {
                let w = self.measure(label, 13.0, FontWeight::SemiBold) + 26.0 * u;
                let end = body.cut_right(w.min(body.w * 0.55), 10.0 * u);
                let button = end.align_box(end.w, 32.0 * u, 0.5, 0.5);
                self.canvas
                    .fill_round_rect(button, button.h * 0.5, pal.acc_soft);
                self.label(
                    label,
                    button,
                    13.0,
                    FontWeight::SemiBold,
                    pal.active_drawer_ink,
                    Align::Center,
                );
                self.register_hit(end, hit);
            }
        }
        self.caption(body, row.title, row.subtitle, pal.ink, pal.ink3);
    }

    /// Pass fully expanded bounds. The body keeps its final layout during the reveal.
    /// The returned rect is the space currently occupied by the card.
    pub fn expandable_hero_card(
        &mut self,
        bounds: RectF,
        card: ExpandableHeroCard<'_, H>,
        draw_body: impl FnOnce(&mut Self, RectF),
    ) -> RectF {
        let pal = self.pal;
        let u = self.u;
        let mut body = bounds;
        let header = body.cut_top(68.0 * u, 0.0);
        let t = card.expand_t.max(0.0).min(1.0);
        let open = t * t * (3.0 - 2.0 * t);
        let height = body.h * open;
        let rect = RectF {
            h: header.h + height,
            ..header
        };
        if self.visible(rect).is_none() {
            return rect;
        }
        let radius = (24.0 + 4.0 * open) * u;
        self.canvas.fill_glass_panel(rect, radius, pal, 1.0);
        self.hit(header, card.header_hit);
        let mut line = header.pad(18.0 * u, 0.0);
        let leading = line.cut_left(26.0 * u, 12.0 * u);
        self.icon(card.icon, leading, 25.0, pal.icon);
        if let Some(switch) = card.switch {
            let end = line.cut_right(48.0 * u, 12.0 * u);
            self.toggle_switch(end, switch);
        } else {
            let end = line.cut_right(20.0 * u, 8.0 * u);
            let (x, y) = end.center();
            let rise = (1.0 - 2.0 * open) * 3.0 * u;
            for dx in [-6.0, 6.0] {
                self.canvas
                    .draw_line(x + dx * u, y - rise, x, y + rise, 2.0 * u, pal.ink3);
            }
        }
        self.trailing_value(&mut line, card.status);
        self.label(
            card.title,
            line,
            18.0,
            FontWeight::Bold,
            pal.ink,
            Align::Left,
        );
        if height > 0.0 {
            let viewport = RectF { h: height, ..body };
            self.with_clip(viewport, [0.0, 0.0, radius, radius], |ui| {
                draw_body(ui, body)
            });
        }
        rect
    }

    /// Anchor to the trailing edge, preferring to open below. The modal barrier
    /// covers the visible parent, including gutters between menu items.
    pub fn popover_card(&mut self, viewport: RectF, menu: PopoverCard<'_, H>) -> RectF {
        let Some(parent) = self.visible(viewport) else {
            return RectF::default();
        };
        if menu.items.is_empty() {
            return RectF::default();
        }
        let u = self.u;
        let pal = self.pal;
        let gap = 8.0 * u;
        let row_h = 50.0 * u;
        let height = row_h * menu.items.len() as f32 + 2.0 * gap;
        let below = menu.anchor.y + menu.anchor.h + gap;
        let above = menu.anchor.y - height - gap;
        let y = if below + height > parent.y + parent.h && above >= parent.y {
            above
        } else {
            below
        };
        let desired = RectF::new(
            menu.anchor.x + menu.anchor.w - menu.width,
            y,
            menu.width,
            height,
        );
        let rect = clamp_popover_rect(desired, parent);
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return rect;
        }
        let radius = 22.0 * u;
        self.hits.push_barrier(parent);
        self.with_clip(parent, [0.0; 4], |ui| {
            ui.canvas.draw_glass_shadow(
                rect,
                radius,
                24.0 * u,
                8.0 * u,
                if pal.light { 0.16 } else { 0.30 },
            );
            ui.canvas.fill_glass_corners_styled(
                rect,
                [radius; 4],
                pal,
                pal.sheet,
                pal.glass_rim,
                pal.glass_sheen,
                1.0,
            );
            ui.with_clip(rect, [radius; 4], |ui| {
                let mut rows = rect.pad(gap, gap);
                for &item in menu.items {
                    if rows.h <= 0.0 {
                        break;
                    }
                    let row = rows.cut_top(row_h, 0.0);
                    ui.list_row_item(row, item);
                }
            });
        });
        rect
    }
}
