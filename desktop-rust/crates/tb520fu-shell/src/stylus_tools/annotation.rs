// SPDX-License-Identifier: MIT
use super::*;
#[derive(Debug, Clone, Copy)]
pub struct StrokePt {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[derive(Debug, Clone)]
pub struct InkStroke {
    pub color: Rgba,
    pub base_width: f32,
    pub pts: Vec<StrokePt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotTool {
    Pen,
    Highlighter,
    Arrow,
    Rect,
    Mosaic,
}

#[derive(Debug, Clone)]
pub enum AnnotItem {
    Pen(InkStroke),
    Highlighter(InkStroke),
    Arrow {
        color: Rgba,
        width: f32,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    },
    Rect {
        color: Rgba,
        width: f32,
        rect: RectF,
    },
    Mosaic {
        rect: RectF,
        cells: Vec<(RectF, Rgba)>,
    },
}

const INK_COLORS: [Rgba; 5] = [
    Rgba::hex(0xff453a),
    Rgba::hex(0xff9f0a),
    Rgba::hex(0x32d74b),
    Rgba::hex(0x3b82f6),
    Rgba::WHITE,
];

const INK_WIDTHS: [f32; 3] = [2.6, 5.0, 9.0];

#[derive(Debug, Clone, Copy)]
pub struct OneEuro1D {
    x_hat: f32,
    dx_hat: f32,
    initialized: bool,
}

impl OneEuro1D {
    /// TB520FU 12.7" 273.36 PPI (`scale = 2.0` -> `136.68 logical px/in`, `5.381 logical px/mm`)
    /// Casiez et al. (CHI 2012) zero-overshoot adaptive low-pass parameters:
    /// `min_cutoff = 1.0 Hz`, `d_cutoff = 1.0 Hz`, `beta = 0.030 s/mm = 0.00558 s/logical_px`.
    const MIN_CUTOFF_HZ: f32 = 1.0;
    const D_CUTOFF_HZ: f32 = 1.0;
    const BETA_LOGICAL_PX: f32 = 0.00558;

    #[inline]
    pub const fn new(x0: f32) -> Self {
        Self {
            x_hat: x0,
            dx_hat: 0.0,
            initialized: true,
        }
    }

    #[inline]
    fn smoothing_alpha(dt: f32, cutoff_hz: f32) -> f32 {
        let tau = 1.0 / (std::f32::consts::TAU * cutoff_hz.max(1e-3));
        1.0 / (1.0 + tau / dt.max(1e-4))
    }

    /// Returns `(filtered_pos, filtered_velocity)`. Strictly convex (`alpha in (0, 1)`), zero overshoot.
    #[inline]
    pub fn filter(&mut self, x: f32, dt: f32) -> (f32, f32) {
        if !self.initialized {
            self.x_hat = x;
            self.dx_hat = 0.0;
            self.initialized = true;
            return (x, 0.0);
        }
        let raw_dx = (x - self.x_hat) / dt.max(1e-4);
        let a_d = Self::smoothing_alpha(dt, Self::D_CUTOFF_HZ);
        self.dx_hat += a_d * (raw_dx - self.dx_hat);
        let cutoff = Self::MIN_CUTOFF_HZ + Self::BETA_LOGICAL_PX * self.dx_hat.abs();
        let a_x = Self::smoothing_alpha(dt, cutoff);
        self.x_hat += a_x * (x - self.x_hat);
        (self.x_hat, self.dx_hat)
    }
}

/// Kim et al. (PRL 2011) capillary entry taper + wet-ink meniscus speed modulation.
/// `arc_len` and `speed` are in logical pixels (`1 logical px = 0.1858 mm` at `scale = 2.0`).
#[inline]
pub(super) fn kim_capillary_pen_pressure(arc_len: f32, speed: f32) -> f32 {
    // Characteristic capillary entry length L_c = 1.77 mm = 9.5 logical px (`19.0` physical px @ 273.36 PPI).
    let entry_taper = (0.25 + 0.75 * (arc_len.max(0.0) / 9.5).sqrt()).min(1.0);
    // Wet-ink meniscus factor: 1 + min(0.45, u0 / (u + uc)) with u0 = 18 mm/s (96.9 px/s), uc = 25 mm/s (134.5 px/s).
    let wet_meniscus = 1.0 + (96.9 / (speed.max(0.0) + 134.5)).min(0.45);
    (entry_taper * (wet_meniscus / 1.35)).clamp(0.22, 1.08)
}

impl CompanionTools {
    pub(super) fn begin_stroke(&mut self, slot: i32, x: f32, y: f32) {
        let col = INK_COLORS
            .get(self.annot_color_idx)
            .copied()
            .unwrap_or(INK_COLORS[0]);
        let bw = INK_WIDTHS
            .get(self.annot_width_idx)
            .copied()
            .unwrap_or(INK_WIDTHS[1]);
        match self.annot_tool {
            AnnotTool::Pen | AnnotTool::Highlighter => {
                let is_hl = self.annot_tool == AnnotTool::Highlighter;
                let stroke = InkStroke {
                    color: col,
                    base_width: bw,
                    pts: vec![StrokePt {
                        x,
                        y,
                        pressure: if is_hl {
                            1.0
                        } else {
                            kim_capillary_pen_pressure(0.0, 0.0)
                        },
                    }],
                };
                if is_hl {
                    self.annot_items.push(AnnotItem::Highlighter(stroke));
                } else {
                    self.annot_items.push(AnnotItem::Pen(stroke));
                }
                self.annot_predicted.clear();
                self.drag = GutterDrag::AnnotDraw {
                    slot,
                    last_t: Instant::now(),
                    fx: OneEuro1D::new(x),
                    fy: OneEuro1D::new(y),
                    arc_len: 0.0,
                };
            }
            AnnotTool::Arrow => {
                self.annot_items.push(AnnotItem::Arrow {
                    color: col,
                    width: bw.max(3.2),
                    x0: x,
                    y0: y,
                    x1: x,
                    y1: y,
                });
                self.drag = GutterDrag::AnnotShape {
                    slot,
                    tool: AnnotTool::Arrow,
                    x0: x,
                    y0: y,
                };
            }
            AnnotTool::Rect => {
                self.annot_items.push(AnnotItem::Rect {
                    color: col,
                    width: bw.max(2.6),
                    rect: RectF::new(x, y, 0.0, 0.0),
                });
                self.drag = GutterDrag::AnnotShape {
                    slot,
                    tool: AnnotTool::Rect,
                    x0: x,
                    y0: y,
                };
            }
            AnnotTool::Mosaic => {
                self.annot_items.push(AnnotItem::Mosaic {
                    rect: RectF::new(x, y, 0.0, 0.0),
                    cells: Vec::new(),
                });
                self.drag = GutterDrag::AnnotShape {
                    slot,
                    tool: AnnotTool::Mosaic,
                    x0: x,
                    y0: y,
                };
            }
        }
    }

    pub(super) fn move_stroke(&mut self, slot: i32, x: f32, y: f32) -> bool {
        match &mut self.drag {
            GutterDrag::AnnotDraw {
                slot: s,
                last_t,
                fx,
                fy,
                arc_len,
            } if *s == slot => {
                let now = Instant::now();
                let dt = now.duration_since(*last_t).as_secs_f32().clamp(0.001, 0.05);
                *last_t = now;
                let (is_pen, stroke_opt) = match self.annot_items.last_mut() {
                    Some(AnnotItem::Pen(st)) => (true, Some(st)),
                    Some(AnnotItem::Highlighter(st)) => (false, Some(st)),
                    _ => (false, None),
                };
                if let Some(stroke) = stroke_opt {
                    let Some(&prev) = stroke.pts.last() else {
                        return false;
                    };
                    let (sx, vx) = fx.filter(x, dt);
                    let (sy, vy) = fy.filter(y, dt);
                    let seg = (sx - prev.x).hypot(sy - prev.y);
                    if seg < 0.65 {
                        return false;
                    }
                    *arc_len += seg;
                    let speed = vx.hypot(vy);
                    let press = if is_pen {
                        kim_capillary_pen_pressure(*arc_len, speed)
                    } else {
                        1.0
                    };
                    if stroke.pts.len() >= 16_384 {
                        return false;
                    }
                    stroke.pts.push(StrokePt {
                        x: sx,
                        y: sy,
                        pressure: press,
                    });
                    // strictly zero future linear extrapolation (eliminates corner & pen-lift hooks).
                    self.annot_predicted.clear();
                }
                return true;
            }
            GutterDrag::AnnotShape {
                slot: s,
                tool,
                x0,
                y0,
            } if *s == slot => {
                let (sx0, sy0, t) = (*x0, *y0, *tool);
                let sw = self.last_screen_w;
                let sh = self.last_screen_h;
                match (t, self.annot_items.last_mut()) {
                    (AnnotTool::Arrow, Some(AnnotItem::Arrow { x1, y1, .. })) => {
                        *x1 = x;
                        *y1 = y;
                    }
                    (AnnotTool::Rect, Some(AnnotItem::Rect { rect, .. })) => {
                        *rect =
                            RectF::new(sx0.min(x), sy0.min(y), (x - sx0).abs(), (y - sy0).abs());
                    }
                    (AnnotTool::Mosaic, Some(AnnotItem::Mosaic { rect, cells })) => {
                        let r =
                            RectF::new(sx0.min(x), sy0.min(y), (x - sx0).abs(), (y - sy0).abs());
                        *rect = r;
                        *cells = build_mosaic_cells(r, self.annot_bg.as_ref(), sw, sh);
                    }
                    _ => {}
                }
                return true;
            }

            _ => false,
        }
    }

    pub(super) fn render_annotation(&mut self, ui: &mut UiScope<ToolHit>, sw: f32, sh: f32) {
        let canvas = &mut *ui.canvas;
        let full = RectF::new(0.0, 0.0, sw, sh);
        if let Some(bg) = &self.annot_bg {
            canvas.clear(Rgba::BLACK);
            bg.draw_cover(canvas, full, 1.0);
        } else {
            canvas.clear(Rgba::hex(0x0f1626));
            canvas.draw_wallpaper_background(full, 1.0);
        }

        // Render all committed + active annotations (Mosaic -> Highlighter -> Pen -> Shapes)
        for item in &self.annot_items {
            match item {
                AnnotItem::Pen(stroke) => {
                    draw_ink_polyline(canvas, &stroke.pts, stroke.color, stroke.base_width);
                }
                AnnotItem::Highlighter(stroke) => {
                    draw_highlighter_polyline(
                        canvas,
                        &stroke.pts,
                        stroke.color.with_alpha(0.36),
                        stroke.base_width * 2.8,
                    );
                }
                AnnotItem::Arrow {
                    color,
                    width,
                    x0,
                    y0,
                    x1,
                    y1,
                } => {
                    draw_arrow(canvas, *x0, *y0, *x1, *y1, *width, *color);
                }
                AnnotItem::Rect { color, width, rect } => {
                    if rect.w >= 2.0 && rect.h >= 2.0 {
                        canvas.stroke_round_rect(*rect, 8.0, *width, *color);
                    }
                }
                AnnotItem::Mosaic { cells, .. } => {
                    for &(cell_r, col) in cells {
                        canvas.fill_rect(cell_r, col);
                    }
                }
            }
        }
        if let Some(AnnotItem::Pen(cur)) = self.annot_items.last() {
            if !self.annot_predicted.is_empty() {
                if let Some(&last_pt) = cur.pts.last() {
                    let mut chain = Vec::with_capacity(self.annot_predicted.len() + 1);
                    chain.push(last_pt);
                    chain.extend_from_slice(&self.annot_predicted);
                    draw_ink_polyline(canvas, &chain, cur.color, cur.base_width);
                }
            }
        }

        // Snapshot just the artwork before painting the live toolbar.
        if self.pending_annot_export != PendingAnnotExport::None {
            self.submit_export(ui.canvas);
        }
        let width = (sw - 24.0).clamp(0.0, 824.0);
        let cols = if width >= 710.0 {
            18
        } else if width >= 348.0 {
            9
        } else {
            6
        };
        let rows = 18 / cols;
        let height = rows as f32 * 44.0 + 12.0;
        let bar = RectF::new(
            (sw - width) * 0.5,
            (sh - height - 22.0).max(0.0),
            width,
            height,
        );
        self.annot_bar_rect = bar;
        ui.canvas.draw_glass_shadow(bar, 26.0, 18.0, 6.0, 0.36);
        ui.canvas.fill_glass_panel(bar, 26.0, ui.pal, 1.0);
        let slot = |i: usize| {
            bar.pad(10.0, 6.0)
                .grid_cell(cols, rows, i % cols, i / cols, 2.0, 2.0)
                .align_box(38.0, 38.0, 0.5, 0.5)
        };
        let p = ui.pal;
        for (index, (tool, icon)) in [
            (AnnotTool::Pen, "stylus"),
            (AnnotTool::Highlighter, "highlighter"),
            (AnnotTool::Arrow, "arrow_diag"),
            (AnnotTool::Rect, "rect_box"),
            (AnnotTool::Mosaic, "mosaic"),
        ]
        .into_iter()
        .enumerate()
        {
            icon_button(
                ui,
                slot(index),
                icon,
                self.annot_tool == tool,
                ToolHit::AnnotToolSelect(tool),
            );
        }
        for (index, &color) in INK_COLORS.iter().enumerate() {
            let rect = slot(index + 5);
            if index == self.annot_color_idx {
                ui.canvas
                    .stroke_round_rect(rect.pad(2.0, 2.0), 17.0, 2.0, p.ink);
            }
            ui.canvas.fill_round_rect(rect.pad(6.0, 6.0), 13.0, color);
            ui.register_hit(rect, ToolHit::AnnotColor(index));
        }
        for (index, &width) in INK_WIDTHS.iter().enumerate() {
            let rect = slot(index + 10);
            let selected = index == self.annot_width_idx;
            ui.canvas
                .fill_round_rect(rect, 19.0, if selected { p.acc_soft } else { p.chip });
            let (cx, cy) = rect.center();
            ui.canvas.draw_line(
                cx - 7.0,
                cy,
                cx + 7.0,
                cy,
                width,
                if selected { p.active_drawer_ink } else { p.ink },
            );
            ui.register_hit(rect, ToolHit::AnnotWidth(index));
        }
        for (i, icon, hit) in [
            (13, "undo", ToolHit::AnnotUndo),
            (14, "trash", ToolHit::AnnotClear),
            (15, "copy", ToolHit::AnnotCopy),
            (17, "close", ToolHit::AnnotClose),
        ] {
            icon_button(ui, slot(i), icon, false, hit);
        }
        let save = slot(16);
        ui.canvas.fill_round_rect(save, 19.0, p.acc);
        ui.text.draw_in_rect(
            ui.canvas,
            "保存",
            save,
            13.0,
            FontWeight::SemiBold,
            p.pill_fill,
            Align::Center,
        );
        ui.register_hit(save, ToolHit::AnnotSave);
    }

    pub fn close_annotation(&mut self) {
        self.annot_open = false;
        self.capture_pending = false;
        self.exporting = false;
        self.annot_items.clear();
        self.annot_predicted.clear();
        self.annot_bg = None;
        self.pending_annot_export = PendingAnnotExport::None;
        self.annot_bar_rect = RectF::default();
        self.hits.clear();
        self.pressed = None;
        self.drag = GutterDrag::None;
        if let Some(io) = &mut self.io {
            io.generation = io.generation.wrapping_add(1);
        }
    }
}
pub(super) fn draw_ink_polyline(canvas: &mut Canvas, pts: &[StrokePt], color: Rgba, base_w: f32) {
    if pts.is_empty() {
        return;
    }
    if pts.len() == 1 {
        let p = pts[0];
        let r = (base_w * p.pressure).max(1.5);
        canvas.fill_round_rect(
            RectF::new(p.x - r * 0.5, p.y - r * 0.5, r, r),
            r * 0.5,
            color,
        );
        return;
    }
    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let w = (base_w * (a.pressure + b.pressure) * 0.5).max(1.4);
        canvas.draw_line(a.x, a.y, b.x, b.y, w, color);
    }
}

pub(super) fn draw_highlighter_polyline(
    canvas: &mut Canvas,
    pts: &[StrokePt],
    color: Rgba,
    width: f32,
) {
    if pts.is_empty() {
        return;
    }
    let w = width.max(10.0);
    if pts.len() == 1 {
        let p = pts[0];
        canvas.fill_round_rect(
            RectF::new(p.x - w * 0.5, p.y - w * 0.5, w, w),
            w * 0.5,
            color,
        );
        return;
    }
    for pair in pts.windows(2) {
        canvas.draw_line(pair[0].x, pair[0].y, pair[1].x, pair[1].y, w, color);
    }
}

pub(super) fn draw_arrow(
    canvas: &mut Canvas,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    color: Rgba,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = dx.hypot(dy);
    if len < 2.0 {
        return;
    }
    canvas.draw_line(x0, y0, x1, y1, width, color);
    let ang = dy.atan2(dx);
    let head = (width * 3.4).clamp(14.0, 28.0).min(len * 0.45);
    let spread = 0.48_f32; // ~27.5 deg
    let lx = x1 - head * (ang - spread).cos();
    let ly = y1 - head * (ang - spread).sin();
    let rx = x1 - head * (ang + spread).cos();
    let ry = y1 - head * (ang + spread).sin();
    canvas.draw_line(x1, y1, lx, ly, width, color);
    canvas.draw_line(x1, y1, rx, ry, width, color);
}

pub(super) fn build_mosaic_cells(
    rect: RectF,
    bg: Option<&BitmapIcon>,
    sw: f32,
    sh: f32,
) -> Vec<(RectF, Rgba)> {
    const CELL: f32 = 12.0;
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.w.is_finite()
        || !rect.h.is_finite()
        || !sw.is_finite()
        || !sh.is_finite()
        || sw <= 1.0
        || sh <= 1.0
    {
        return Vec::new();
    }
    let Some(clipped) = rect.intersect(RectF::new(0.0, 0.0, sw, sh)) else {
        return Vec::new();
    };
    if clipped.w < 2.0 || clipped.h < 2.0 {
        return Vec::new();
    }
    let cols = ((clipped.w / CELL).ceil() as usize).clamp(1, 140);
    let rows = ((clipped.h / CELL).ceil() as usize).clamp(1, 90);
    let cw = clipped.w / (cols as f32);
    let ch = clipped.h / (rows as f32);
    let (u0, u_span, v0, v_span) = if let Some(bmp) = bg {
        let iw = bmp.pixmap.width() as f32;
        let ih = bmp.pixmap.height() as f32;
        if iw > 0.0 && ih > 0.0 {
            let img_aspect = iw / ih;
            let box_aspect = sw / sh;
            if img_aspect > box_aspect {
                let vis_u = box_aspect / img_aspect;
                ((1.0 - vis_u) * 0.5, vis_u, 0.0, 1.0)
            } else {
                let vis_v = img_aspect / box_aspect;
                (0.0, 1.0, (1.0 - vis_v) * 0.5, vis_v)
            }
        } else {
            (0.0, 1.0, 0.0, 1.0)
        }
    } else {
        (0.0, 1.0, 0.0, 1.0)
    };
    let mut cells = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            let x = clipped.x + (c as f32) * cw;
            let y = clipped.y + (r as f32) * ch;
            let cr = RectF::new(x, y, cw + 0.5, ch + 0.5);
            let col = if let Some(bmp) = bg {
                bmp.sample_avg_rgba(
                    u0 + (x / sw) * u_span,
                    v0 + (y / sh) * v_span,
                    u0 + ((x + cw) / sw) * u_span,
                    v0 + ((y + ch) / sh) * v_span,
                )
            } else if (r + c) % 2 == 0 {
                Rgba::hex(0x64748b)
            } else {
                Rgba::hex(0x475569)
            };
            cells.push((cr, col));
        }
    }
    cells
}
