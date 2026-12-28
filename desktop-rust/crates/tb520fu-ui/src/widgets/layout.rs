// SPDX-License-Identifier: MIT
//! Layout in logical pixels. Padding is signed, lengths and gaps are not.

use crate::canvas::RectF;

fn finite(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

fn unit(value: f32) -> f32 {
    value.max(0.0).min(1.0)
}

/// Consume the requested length first, then as much spacing as still fits.
fn take_axis(start: &mut f32, len: &mut f32, size: f32, gap: f32, end: bool) -> (f32, f32) {
    let size = size.max(0.0).min(*len);
    let spare = *len - size;
    let gap = gap.max(0.0).min(spare);
    *len = spare - gap;
    if end {
        (*start + spare, size)
    } else {
        let origin = *start;
        *start += size + gap;
        (origin, size)
    }
}

fn grid_axis(len: f32, count: usize, index: usize, gap: f32) -> (f32, f32) {
    if count == 1 {
        return (0.0, len);
    }
    let spaces = (count - 1) as f32;
    let gap = gap.max(0.0).min(len / spaces);
    let size = (len - spaces * gap).max(0.0) / count as f32;
    let offset = (index as f32 * (size + gap)).min(len - size);
    (offset, size)
}

impl RectF {
    fn layout_bounds(self) -> Self {
        Self::new(
            finite(self.x),
            finite(self.y),
            finite(self.w).max(0.0),
            finite(self.h).max(0.0),
        )
    }

    /// Signed inset. A negative margin expands the corresponding axis.
    pub fn pad(self, dx: f32, dy: f32) -> Self {
        self.inset(finite(dx), finite(dy)).layout_bounds()
    }

    /// Signed margins in clockwise order starting at the top.
    pub fn pad_edges(self, top: f32, right: f32, bottom: f32, left: f32) -> Self {
        let (top, right, bottom, left) = (finite(top), finite(right), finite(bottom), finite(left));
        Self::new(
            self.x + left,
            self.y + top,
            self.w - (left + right),
            self.h - (top + bottom),
        )
        .layout_bounds()
    }

    pub fn cut_top(&mut self, h: f32, gap: f32) -> Self {
        *self = self.layout_bounds();
        let (y, h) = take_axis(&mut self.y, &mut self.h, h, gap, false);
        Self::new(self.x, y, self.w, h)
    }

    pub fn cut_bottom(&mut self, h: f32, gap: f32) -> Self {
        *self = self.layout_bounds();
        let (y, h) = take_axis(&mut self.y, &mut self.h, h, gap, true);
        Self::new(self.x, y, self.w, h)
    }

    pub fn cut_left(&mut self, w: f32, gap: f32) -> Self {
        *self = self.layout_bounds();
        let (x, w) = take_axis(&mut self.x, &mut self.w, w, gap, false);
        Self::new(x, self.y, w, self.h)
    }

    pub fn cut_right(&mut self, w: f32, gap: f32) -> Self {
        *self = self.layout_bounds();
        let (x, w) = take_axis(&mut self.x, &mut self.w, w, gap, true);
        Self::new(x, self.y, w, self.h)
    }

    /// The ratio applies to the space left after reserving the gap.
    pub fn split_h(mut self, left_ratio: f32, gap: f32) -> (Self, Self) {
        let available = (finite(self.w) - gap.max(0.0)).max(0.0);
        let left = self.cut_left(available * unit(left_ratio), gap);
        (left, self)
    }

    pub fn split_v(mut self, top_ratio: f32, gap: f32) -> (Self, Self) {
        let available = (finite(self.h) - gap.max(0.0)).max(0.0);
        let top = self.cut_top(available * unit(top_ratio), gap);
        (top, self)
    }

    /// Empty grids and out-of-range indices yield an empty cell at the origin.
    pub fn grid_cell(
        self,
        cols: usize,
        rows: usize,
        col: usize,
        row: usize,
        gap_x: f32,
        gap_y: f32,
    ) -> Self {
        let r = self.layout_bounds();
        if col >= cols || row >= rows {
            return Self::new(r.x, r.y, 0.0, 0.0);
        }
        let (dx, w) = grid_axis(r.w, cols, col, gap_x);
        let (dy, h) = grid_axis(r.h, rows, row, gap_y);
        Self::new(r.x + dx, r.y + dy, w, h)
    }

    /// Fit the box before distributing leftover space along each axis.
    pub fn align_box(self, box_w: f32, box_h: f32, align_x: f32, align_y: f32) -> Self {
        let r = self.layout_bounds();
        let w = box_w.max(0.0).min(r.w);
        let h = box_h.max(0.0).min(r.h);
        Self::new(
            r.x + (r.w - w) * unit(align_x),
            r.y + (r.h - h) * unit(align_y),
            w,
            h,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: RectF = RectF::new(-12.0, 8.0, 100.0, 64.0);

    #[test]
    fn symmetric_padding_preserves_inset_semantics() {
        for (x, y) in [(4.5, 9.0), (-2.0, -3.0), (60.0, 40.0)] {
            assert_eq!(R.pad(x, y), R.inset(x, y));
            assert_eq!(R.pad_edges(y, x, y, x), R.pad(x, y));
        }
    }

    #[test]
    fn clockwise_padding_offsets_only_the_leading_edges() {
        assert_eq!(
            R.pad_edges(2.0, 6.0, 4.0, 8.0),
            RectF::new(-4.0, 10.0, 86.0, 58.0)
        );
        assert_eq!(
            R.pad_edges(0.0, 101.0, 68.0, 0.0),
            RectF::new(-12.0, 8.0, 0.0, 0.0)
        );
    }

    #[test]
    fn opposite_vertical_cuts_leave_the_center() {
        let mut body = R;
        assert_eq!(body.cut_top(12.0, 4.0), RectF::new(-12.0, 8.0, 100.0, 12.0));
        assert_eq!(
            body.cut_bottom(18.0, 2.0),
            RectF::new(-12.0, 54.0, 100.0, 18.0)
        );
        assert_eq!(body, RectF::new(-12.0, 24.0, 100.0, 28.0));
    }

    #[test]
    fn opposite_horizontal_cuts_leave_the_center() {
        let mut body = R;
        assert_eq!(body.cut_right(16.0, 3.0), RectF::new(72.0, 8.0, 16.0, 64.0));
        assert_eq!(body.cut_left(20.0, 1.0), RectF::new(-12.0, 8.0, 20.0, 64.0));
        assert_eq!(body, RectF::new(9.0, 8.0, 60.0, 64.0));
    }

    #[test]
    fn oversize_cuts_and_gaps_saturate_at_the_edge() {
        let mut body = R;
        assert_eq!(body.cut_top(80.0, 20.0), R);
        assert_eq!(body.y, R.y + R.h);
        assert_eq!(body.cut_bottom(5.0, 0.0).h, 0.0);
        assert_eq!(body.cut_left(30.0, 300.0).w, 30.0);
        assert_eq!(body, RectF::new(88.0, 72.0, 0.0, 0.0));
    }

    #[test]
    fn negative_sizes_and_spacing_cannot_grow_the_remainder() {
        let mut body = R;
        assert_eq!(body.cut_bottom(-10.0, -4.0).h, 0.0);
        assert_eq!(body, R);
        assert_eq!(body.cut_right(7.0, -2.0).w, 7.0);
        assert_eq!(body.w, 93.0);
    }

    #[test]
    fn ratios_divide_only_usable_space() {
        let (left, right) = R.split_h(0.25, 4.0);
        assert_eq!((left.w, right.x, right.w), (24.0, 16.0, 72.0));
        let (top, bottom) = R.split_v(0.75, 8.0);
        assert_eq!((top.h, bottom.y, bottom.h), (42.0, 58.0, 14.0));
    }

    #[test]
    fn both_splits_conserve_lengths_over_clamped_inputs() {
        for ratio in [-1.0, 0.0, 0.13, 0.5, 0.99, 1.0, 2.0] {
            for gap in [-7.0_f32, 0.0, 8.25, 64.0, 110.0] {
                let (l, r) = R.split_h(ratio, gap);
                let (t, b) = R.split_v(ratio, gap);
                assert!((l.w + r.w + gap.clamp(0.0, R.w) - R.w).abs() < 1e-5);
                assert!((t.h + b.h + gap.clamp(0.0, R.h) - R.h).abs() < 1e-5);
                assert!((r.x + r.w - (R.x + R.w)).abs() < 1e-5);
                assert!((b.y + b.h - (R.y + R.h)).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn grid_cells_share_spacing_and_fill_the_last_corner() {
        assert_eq!(
            R.grid_cell(3, 2, 0, 0, 5.0, 4.0),
            RectF::new(-12.0, 8.0, 30.0, 30.0)
        );
        assert_eq!(
            R.grid_cell(3, 2, 2, 1, 5.0, 4.0),
            RectF::new(58.0, 42.0, 30.0, 30.0)
        );
        assert_eq!(R.grid_cell(1, 1, 0, 0, 700.0, 900.0), R);
    }

    #[test]
    fn invalid_cells_are_empty_and_cannot_steal_input() {
        for (cols, rows, col, row) in [
            (0, 2, 0, 0),
            (1, 0, 0, 0),
            (2, 1, 2, 0),
            (3, 1, 1, usize::MAX),
        ] {
            let cell = R.grid_cell(cols, rows, col, row, 8.0, 8.0);
            assert_eq!((cell.w, cell.h), (0.0, 0.0));
            assert!(!cell.contains(cell.x, cell.y));
        }
        assert_eq!(
            R.grid_cell(3, 2, 2, 1, 200.0, 200.0),
            RectF::new(88.0, 72.0, 0.0, 0.0)
        );
    }

    #[test]
    fn alignment_fits_before_positioning() {
        assert_eq!(R.align_box(40.0, 16.0, 0.5, 0.5).center(), R.center());
        assert_eq!(
            R.align_box(20.0, 10.0, 2.0, -3.0),
            RectF::new(68.0, 8.0, 20.0, 10.0)
        );
        assert_eq!(R.align_box(300.0, 80.0, 1.0, 1.0), R);
    }

    #[test]
    fn malformed_bounds_and_nonfinite_arguments_never_produce_nan() {
        for mut r in [
            R,
            RectF::default(),
            RectF::new(f32::NAN, 0.0, -2.0, f32::INFINITY),
        ] {
            for n in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
                for rect in [
                    r.pad(n, n),
                    r.pad_edges(n, n, n, n),
                    r.split_h(n, n).0,
                    r.split_v(n, n).1,
                    r.grid_cell(2, 2, 1, 1, n, n),
                    r.align_box(n, n, n, n),
                    r.cut_left(n, n),
                    r.cut_bottom(n, n),
                    r,
                ] {
                    assert!(rect.x.is_finite() && rect.y.is_finite());
                    assert!(rect.w.is_finite() && rect.w >= 0.0);
                    assert!(rect.h.is_finite() && rect.h >= 0.0);
                }
            }
        }
    }
}
