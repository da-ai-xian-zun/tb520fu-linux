// SPDX-License-Identifier: MIT
use crate::canvas::RectF;
use crate::spring::Spring1D;

const PAUSE_MS: u64 = 80;
const FRICTION: f32 = 5.5;
const RUBBER: f32 = 0.35;

#[derive(Debug, Clone, Copy)]
enum Motion {
    Idle,
    Touch {
        start: f32,
        base: f32,
        dragging: bool,
        interrupted: bool,
    },
    Coast,
    Return(Spring1D),
}

/// Vertical scrolling in logical pixels. Offsets grow towards the end of the content.
/// Touch positions use screen coordinates and timestamps use monotonic milliseconds.
#[derive(Debug, Clone)]
pub struct KineticScroll {
    offset: f32,
    vel: f32,
    content_len: f32,
    viewport_len: f32,
    pub touch_slop: f32,
    motion: Motion,
    samples: [(u64, f32); 6],
    count: usize,
}

impl KineticScroll {
    pub fn new(content_len: f32, viewport_len: f32, u: f32) -> Self {
        Self {
            offset: 0.0,
            vel: 0.0,
            content_len: content_len.max(0.0),
            viewport_len: viewport_len.max(0.0),
            touch_slop: 8.0 * u.max(0.0),
            motion: Motion::Idle,
            samples: [(0, 0.0); 6],
            count: 0,
        }
    }

    pub fn offset(&self) -> f32 {
        self.offset
    }
    pub fn velocity(&self) -> f32 {
        self.vel
    }
    pub fn max_offset(&self) -> f32 {
        (self.content_len - self.viewport_len).max(0.0)
    }

    pub fn set_lengths(&mut self, content_len: f32, viewport_len: f32) {
        if self.content_len == content_len && self.viewport_len == viewport_len {
            return;
        }
        self.content_len = content_len.max(0.0);
        self.viewport_len = viewport_len.max(0.0);
        if self.edge_distance(self.offset) != 0.0
            || self.max_offset() == 0.0
            || matches!(self.motion, Motion::Return(_))
        {
            self.jump(self.offset);
        }
    }

    pub fn is_dragging(&self) -> bool {
        matches!(self.motion, Motion::Touch { dragging: true, .. })
    }

    pub fn is_animating(&self) -> bool {
        matches!(self.motion, Motion::Coast | Motion::Return(_))
    }

    /// Drop touch samples and momentum on cancellation or removal of the viewport.
    pub fn stop(&mut self) {
        self.jump(self.offset);
    }

    fn jump(&mut self, value: f32) {
        self.motion = Motion::Idle;
        self.vel = 0.0;
        self.offset = value.clamp(0.0, self.max_offset());
    }

    fn edge_distance(&self, pos: f32) -> f32 {
        pos - pos.clamp(0.0, self.max_offset())
    }

    fn rubber_limit(&self) -> f32 {
        (self.viewport_len * 0.5).max(1.0)
    }

    fn rubber(&self, pos: f32) -> f32 {
        let excess = self.edge_distance(pos);
        let damped = RUBBER * excess;
        pos - excess + damped / (1.0 + damped.abs() / self.rubber_limit())
    }

    pub fn on_touch_down(&mut self, pos: f32, time_ms: u64) {
        if !pos.is_finite() {
            return;
        }
        // Undo rubber compression so grabbing a returning list doesn't jump.
        let excess = self.edge_distance(self.offset);
        let base = self.offset - excess
            + excess / (RUBBER * (1.0 - excess.abs() / self.rubber_limit()).max(0.001));
        self.motion = Motion::Touch {
            start: pos,
            base,
            dragging: false,
            interrupted: matches!(self.motion, Motion::Coast | Motion::Return(_)),
        };
        self.vel = 0.0;
        self.samples[0] = (time_ms, pos);
        self.count = 1;
    }

    /// Returns true once this gesture belongs to the scroll view.
    pub fn on_touch_move(&mut self, pos: f32, time_ms: u64) -> bool {
        let Motion::Touch {
            start,
            base,
            dragging,
            ..
        } = &mut self.motion
        else {
            return false;
        };
        let (last_time, last_pos) = self.samples[self.count - 1];
        if !pos.is_finite() || time_ms < last_time || pos == last_pos {
            return *dragging;
        }
        if time_ms == last_time {
            self.samples[self.count - 1].1 = pos;
        } else {
            if self.count == self.samples.len() {
                self.samples.rotate_left(1);
                self.count -= 1;
            }
            self.samples[self.count] = (time_ms, pos);
            self.count += 1;
        }
        let delta = *start - pos;
        let slop = self.touch_slop.max(0.0);
        if !*dragging && delta.abs() <= slop {
            return false;
        }
        if !*dragging {
            // Subtract slop once. Reversing direction later must not introduce a dead zone.
            *start -= delta.signum() * slop;
            *dragging = true;
        }
        let raw = *base + (*start - pos);
        self.offset = self.rubber(raw);
        true
    }

    fn release_velocity(&self, time_ms: u64) -> f32 {
        let (last, pos) = self.samples[self.count - 1];
        if time_ms < last || time_ms - last > PAUSE_MS {
            return 0.0;
        }
        for &(time, previous) in &self.samples[..self.count - 1] {
            let dt = last - time;
            if dt <= PAUSE_MS {
                return (previous - pos) * 1000.0 / dt as f32;
            }
        }
        0.0
    }

    /// True suppresses child activation, including a tap that stopped a fling.
    pub fn on_touch_up(&mut self, time_ms: u64) -> bool {
        let Motion::Touch {
            dragging,
            interrupted,
            ..
        } = self.motion
        else {
            return false;
        };
        self.motion = Motion::Idle;
        if self.edge_distance(self.offset) != 0.0 {
            self.return_to_edge();
        } else if dragging {
            let speed = self.release_velocity(time_ms);
            if speed.abs() >= 4.0 {
                self.vel = speed;
                self.motion = Motion::Coast;
            } else {
                self.jump(self.offset.round());
            }
        }
        dragging || interrupted
    }

    fn return_to_edge(&mut self) {
        let mut spring = Spring1D::new(self.offset);
        spring.set_target(self.offset.clamp(0.0, self.max_offset()));
        self.motion = Motion::Return(spring);
        self.vel = 0.0;
    }

    pub fn on_wheel(&mut self, delta_px: f32) {
        if delta_px.is_finite() && delta_px != 0.0 {
            self.jump(self.offset + delta_px);
        }
    }

    /// Move only as far as necessary. Align oversized items to their leading edge.
    pub fn scroll_into_view(&mut self, item_top: f32, item_bottom: f32, pad: f32) {
        if !item_top.is_finite() || !item_bottom.is_finite() || item_bottom < item_top {
            return;
        }
        let pad = pad.max(0.0).min(self.viewport_len * 0.5);
        let first = item_top - pad;
        let last = item_bottom + pad - self.viewport_len;
        self.jump(self.offset.max(last).min(first));
    }

    /// Returns false at rest. The final snapped position gets one last paint.
    pub fn step(&mut self, dt_sec: f32) -> bool {
        if !dt_sec.is_finite() || dt_sec <= 0.0 {
            return false;
        }
        match &mut self.motion {
            Motion::Idle | Motion::Touch { .. } => false,
            Motion::Coast => {
                // Integrate v(t) exactly, including the distance covered during the frame.
                let decay = (-FRICTION * dt_sec).exp();
                let next = self.offset + self.vel * (1.0 - decay) / FRICTION;
                if self.edge_distance(next) != 0.0 {
                    self.offset = self.rubber(next);
                    self.return_to_edge();
                } else {
                    self.offset = next;
                    self.vel *= decay;
                    if self.vel.abs() < 4.0 {
                        self.jump(next.round());
                    }
                }
                true
            }
            Motion::Return(spring) => {
                spring.step(dt_sec);
                self.offset = spring.pos;
                self.vel = spring.vel;
                if !spring.is_animating() {
                    self.offset = spring.target;
                    self.vel = 0.0;
                    self.motion = Motion::Idle;
                }
                true
            }
        }
    }

    pub fn thumb_rect(&self, track: RectF, min_thumb_h: f32) -> Option<RectF> {
        let max = self.max_offset();
        if max <= 0.0 || self.viewport_len <= 0.0 || track.h <= 0.0 || track.w <= 0.0 {
            return None;
        }
        let h = (track.h * (self.viewport_len / self.content_len))
            .max(min_thumb_h)
            .min(track.h);
        let progress = (self.offset / max).clamp(0.0, 1.0);
        Some(RectF::new(
            track.x,
            track.y + (track.h - h) * progress,
            track.w,
            h,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const DT: f32 = 1.0 / 120.0;

    fn fling() -> KineticScroll {
        let mut s = KineticScroll::new(3000.0, 300.0, 1.0);
        s.on_touch_down(180.0, 0);
        s.on_touch_move(120.0, 30);
        s.on_touch_move(60.0, 60);
        assert!(s.on_touch_up(60));
        s
    }

    fn settle(s: &mut KineticScroll, dt: f32) {
        for _ in 0..480 {
            if !s.step(dt) {
                assert_eq!(s.velocity(), 0.0);
                assert!(!s.step(dt));
                return;
            }
        }
        panic!("scroll did not settle");
    }

    #[test]
    fn slop_scales_and_preserves_taps() {
        let mut s = KineticScroll::new(600.0, 300.0, 1.5);
        s.on_touch_down(48.0, 0);
        assert!(!s.on_touch_move(36.0, 10));
        assert!(!s.is_dragging());
        assert!(!s.on_touch_up(20));
        assert_eq!(s.offset(), 0.0);
    }

    #[test]
    fn slop_is_consumed_once_even_on_reversal() {
        let mut s = KineticScroll::new(600.0, 300.0, 1.0);
        s.on_wheel(60.0);
        s.on_touch_down(100.0, 0);
        assert!(s.on_touch_move(91.0, 10));
        assert_eq!(s.offset(), 61.0);
        assert!(s.on_touch_move(97.0, 30));
        assert_eq!(s.offset(), 55.0);
        assert!(s.on_touch_up(50));
    }

    #[test]
    fn held_still_for_over_80ms_does_not_fling() {
        let mut s = KineticScroll::new(600.0, 300.0, 1.0);
        s.on_touch_down(160.0, 100);
        s.on_touch_move(30.0, 130);
        s.on_touch_move(30.0, 200);
        assert!(s.on_touch_up(211));
        assert_eq!(s.velocity(), 0.0);
        assert!(!s.step(DT));
        assert_eq!(s.offset(), 122.0);
    }

    #[test]
    fn slow_drag_snaps_to_a_pixel_on_release() {
        let mut s = KineticScroll::new(600.0, 300.0, 1.0);
        s.on_touch_down(160.0, 100);
        assert!(s.on_touch_move(29.5, 130));
        assert_eq!(s.offset(), 122.5);
        assert!(s.on_touch_up(211));
        assert_eq!(s.velocity(), 0.0);
        assert_eq!(s.offset(), 123.0);
        assert!(!s.is_animating());
    }

    #[test]
    fn velocity_uses_recent_samples_and_accepts_80ms() {
        let mut s = KineticScroll::new(800.0, 200.0, 1.0);
        s.on_touch_down(380.0, 0);
        for i in 1..=12 {
            s.on_touch_move(200.0 - i as f32, i * 10);
        }
        assert!(s.on_touch_up(200));
        assert_eq!(s.velocity(), 100.0);
    }

    #[test]
    fn duplicate_and_reversed_timestamps_cannot_create_a_fling() {
        let mut s = KineticScroll::new(800.0, 200.0, 1.0);
        s.on_touch_down(120.0, 22);
        s.on_touch_move(75.0, 22);
        s.on_touch_move(42.0, 19);
        assert!(s.on_touch_up(25));
        assert_eq!(s.velocity(), 0.0);
        assert_eq!(s.offset(), 37.0);
    }

    #[test]
    fn fling_decays_and_snaps_to_a_pixel() {
        let mut s = fling();
        let (start, speed) = (s.offset(), s.velocity());
        assert!(s.step(DT));
        assert!(s.offset() > start && s.velocity() < speed && s.velocity() > 0.0);
        settle(&mut s, DT);
        assert_eq!(s.offset().fract(), 0.0);
    }

    #[test]
    fn coast_distance_is_frame_rate_independent() {
        let mut a = fling();
        let mut b = a.clone();
        for _ in 0..30 {
            a.step(1.0 / 60.0);
            b.step(DT);
            b.step(DT);
        }
        assert!((a.offset() - b.offset()).abs() < 0.01);
        settle(&mut a, 1.0 / 60.0);
        settle(&mut b, DT);
        assert_eq!(a.offset(), b.offset());
    }

    #[test]
    fn top_rubber_damps_and_returns_without_crossing() {
        let mut s = KineticScroll::new(1000.0, 200.0, 1.0);
        s.on_touch_down(0.0, 0);
        s.on_touch_move(108.0, 30);
        assert!(s.offset() < 0.0 && s.offset() > -35.0);
        s.on_touch_move(2008.0, 60);
        assert!(s.offset() > -100.0);
        s.on_touch_up(60);
        for _ in 0..120 {
            let before = s.offset();
            s.step(DT);
            assert!(s.offset() >= before && s.offset() <= 0.0);
        }
        assert_eq!(s.offset(), 0.0);
        assert!(!s.step(DT));
    }

    #[test]
    fn bottom_rubber_has_no_overshoot() {
        let mut s = KineticScroll::new(500.0, 200.0, 1.0);
        s.on_wheel(300.0);
        s.on_touch_down(90.0, 0);
        s.on_touch_move(10.0, 20);
        assert!(s.offset() > 300.0);
        s.on_touch_up(21);
        for _ in 0..120 {
            s.step(DT);
            assert!(s.offset() >= 300.0);
        }
        assert_eq!(s.offset(), 300.0);
    }

    #[test]
    fn inertial_edge_crossing_hands_off_to_spring() {
        let mut s = fling();
        s.set_lengths(420.0, 300.0);
        assert!(s.step(DT));
        assert!(s.offset() > 120.0);
        settle(&mut s, DT);
        assert_eq!(s.offset(), 120.0);
    }

    #[test]
    fn grabbing_a_fling_cancels_child_activation() {
        let mut s = fling();
        s.on_touch_down(140.0, 70);
        assert!(!s.step(DT));
        assert!(s.on_touch_up(100));
        assert!(!s.step(DT));
    }

    #[test]
    fn wheel_and_content_shrink_stop_inertia() {
        let mut s = fling();
        s.on_wheel(4000.0);
        assert_eq!(s.offset(), s.max_offset());
        assert!(!s.step(DT));
        s.set_lengths(100.0, 300.0);
        assert_eq!(s.offset(), 0.0);
        assert_eq!(s.max_offset(), 0.0);
        assert!(s
            .thumb_rect(RectF::new(0.0, 0.0, 4.0, 100.0), 12.0)
            .is_none());
    }

    #[test]
    fn scroll_into_view_uses_minimal_travel_and_padding() {
        let mut s = KineticScroll::new(900.0, 200.0, 1.0);
        s.scroll_into_view(310.0, 360.0, 8.0);
        assert_eq!(s.offset(), 168.0);
        s.scroll_into_view(190.0, 220.0, 8.0);
        assert_eq!(s.offset(), 168.0);
        s.scroll_into_view(40.0, 80.0, 8.0);
        assert_eq!(s.offset(), 32.0);
        s.scroll_into_view(14.0, 422.0, 6.0);
        assert_eq!(s.offset(), 8.0);
        s.scroll_into_view(850.0, 900.0, 16.0);
        assert_eq!(s.offset(), 700.0);
    }

    #[test]
    fn thumb_travels_inside_track_and_respects_minimum() {
        let mut s = KineticScroll::new(1000.0, 200.0, 1.0);
        let track = RectF::new(9.0, 20.0, 4.0, 100.0);
        assert_eq!(s.thumb_rect(track, 0.0).unwrap().h, 20.0);
        s.on_wheel(400.0);
        assert_eq!(
            s.thumb_rect(track, 30.0).unwrap(),
            RectF::new(9.0, 55.0, 4.0, 30.0)
        );
        s.on_wheel(600.0);
        assert_eq!(s.thumb_rect(track, 30.0).unwrap().y, 90.0);
        assert_eq!(s.thumb_rect(track, 300.0), Some(track));
    }

    #[test]
    fn invalid_ticks_do_not_advance_a_live_fling() {
        let mut s = fling();
        let before = s.offset();
        for dt in [0.0, f32::NAN, -0.01, f32::INFINITY] {
            assert!(!s.step(dt));
            assert_eq!(s.offset(), before);
        }
    }
}
