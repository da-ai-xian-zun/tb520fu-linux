// SPDX-License-Identifier: MIT
/// Critically-damped / slightly-overdamped 1D spring for 144Hz interruptible UI motion.
#[derive(Debug, Clone, Copy)]
pub struct Spring1D {
    pub pos: f32,
    pub vel: f32,
    pub target: f32,
    /// Angular frequency omega_0 (rad/s). ~28.0 gives snappy ~200ms OriginOS feel.
    pub omega: f32,
    /// Damping ratio zeta. 1.0 = critically damped (zero overshoot), 0.88 = slight organic bounce.
    pub zeta: f32,
    pub epsilon: f32,
}

impl Spring1D {
    pub const fn new(initial: f32) -> Self {
        Self {
            pos: initial,
            vel: 0.0,
            target: initial,
            omega: 30.0,
            zeta: 1.0,
            epsilon: 0.35,
        }
    }

    pub const fn with_params(initial: f32, omega: f32, zeta: f32) -> Self {
        Self {
            pos: initial,
            vel: 0.0,
            target: initial,
            omega,
            zeta,
            epsilon: 0.35,
        }
    }

    /// Critically-damped / organic spring for `0.0..=1.0` normalized progress values
    /// (`epsilon = 0.0008`, i.e. `< 1 px` on a `1150 px` screen so the final 35% deceleration tail
    /// never teleports or stalls).
    pub const fn normalized(initial: f32, omega: f32, zeta: f32) -> Self {
        Self {
            pos: initial,
            vel: 0.0,
            target: initial,
            omega,
            zeta,
            epsilon: 0.0008,
        }
    }

    /// Snap immediately without animating (e.g., while tracking a live finger drag).
    pub fn snap(&mut self, value: f32) {
        self.pos = value;
        self.target = value;
        self.vel = 0.0;
    }

    /// Set a new target while preserving existing velocity (smooth interruption).
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Inject release velocity (px/s) and target on gesture lift.
    pub fn fling(&mut self, target: f32, velocity: f32) {
        self.target = target;
        self.vel = velocity;
    }

    pub fn is_animating(&self) -> bool {
        (self.pos - self.target).abs() > self.epsilon || self.vel.abs() > self.epsilon * 4.0
    }

    /// Advance by `dt` seconds using semi-implicit Euler sub-stepping for unconditional stability.
    /// Returns `true` whenever `pos` moved (including the final settle frame onto `target`), and
    /// `false` once completely at rest on `target`.
    pub fn step(&mut self, dt: f32) -> bool {
        if !dt.is_finite() {
            return false;
        }
        if !self.pos.is_finite() || !self.vel.is_finite() {
            if self.target.is_finite() {
                self.pos = self.target;
            } else {
                self.pos = 0.0;
                self.target = 0.0;
            }
            self.vel = 0.0;
            return true;
        }
        if !self.is_animating() {
            let changed = (self.pos - self.target).abs() > 1e-6 || self.vel.abs() > 1e-6;
            self.pos = self.target;
            self.vel = 0.0;
            return changed;
        }
        let dt = dt.clamp(0.0005, 0.05);
        let k = self.omega * self.omega;

        // design spec (Ruderman 2020, arXiv:2003.05670v3): For non-underdamped springs (`zeta >= 0.99`),
        // use the exact closed-form Gaussian solution of `x2' = -k*x1 - (x2^2 / |x1|)*sign(x2)` in the
        // approaching II/IV quadrants (`x1 * vel < 0`), guaranteeing 0.000000 px overshoot for ANY initial
        // fling velocity `v0` in O(1) with a single `exp()` and C^inf soft landing.
        if self.zeta >= 0.99 {
            let x1 = self.pos - self.target;
            if x1 * self.vel < 0.0 && x1.abs() > 1e-6 {
                let alpha = (self.vel / x1).abs();
                let x1_next = x1 * (-alpha * dt - 0.5 * k * dt * dt).exp();
                self.vel = -(alpha + k * dt) * x1_next;
                self.pos = self.target + x1_next;
                if !self.is_animating() {
                    self.pos = self.target;
                    self.vel = 0.0;
                }
                return true;
            }
        }

        // Sub-step at <= 4ms for receding / stationary start or explicitly underdamped (`zeta < 0.99`) springs.
        let steps = ((dt / 0.004).ceil() as usize).max(1);
        let h = dt / (steps as f32);
        let c = 2.0 * self.zeta * self.omega;
        for _ in 0..steps {
            let disp = self.pos - self.target;
            if self.zeta >= 0.99 && disp * self.vel < 0.0 && disp.abs() > 1e-6 {
                let alpha = (self.vel / disp).abs();
                let disp_next = disp * (-alpha * h - 0.5 * k * h * h).exp();
                self.vel = -(alpha + k * h) * disp_next;
                self.pos = self.target + disp_next;
            } else {
                let acc = -k * disp - c * self.vel;
                self.vel += acc * h;
                self.pos += self.vel * h;
            }
        }
        if !self.is_animating() {
            self.pos = self.target;
            self.vel = 0.0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_converges_cleanly() {
        let mut s = Spring1D::new(0.0);
        s.set_target(400.0);
        let mut ticks = 0;
        while s.step(1.0 / 144.0) {
            ticks += 1;
            assert!(ticks < 200, "spring took too long to settle");
            assert!(s.pos <= 401.0, "critically damped spring must not overshoot");
        }
        assert_eq!(s.pos, 400.0);
    }

    #[test]
    fn normalized_spring_emits_final_target_frame_and_never_stalls_at_90_percent() {
        // 1. Full 0 -> 1 transition preserves smooth deceleration tail above 0.90 (no 0.65 -> 1.0 jump)
        let mut s = Spring1D::normalized(0.0, 19.0, 1.0);
        s.set_target(1.0);
        let mut saw_above_90 = false;
        let mut last_drawn_pos = 0.0;
        let mut ticks = 0;
        while s.step(1.0 / 120.0) {
            ticks += 1;
            if s.pos > 0.90 && s.pos < 0.999 {
                saw_above_90 = true;
            }
            last_drawn_pos = s.pos;
            assert!(ticks < 240);
        }
        assert!(saw_above_90, "normalized spring must smoothly traverse 90%..99.9% tail");
        assert_eq!(last_drawn_pos, 1.0, "final settle frame must return true with exact target 1.0");
        assert!(!s.step(1.0 / 120.0), "subsequent idle ticks must return false");

        // 2. Lifting finger at 90% (`snap(0.90) -> set_target(1.0)`) must animate all the way to 1.0
        s.snap(0.90);
        s.set_target(1.0);
        assert!(s.is_animating(), "90% -> 100% must be recognized as animating");
        let mut steps_90 = 0;
        let mut final_pos = s.pos;
        while s.step(1.0 / 120.0) {
            steps_90 += 1;
            final_pos = s.pos;
            assert!(steps_90 < 180);
        }
        assert!(steps_90 >= 4, "90% -> 100% should glide smoothly over multiple frames");
        assert_eq!(final_pos, 1.0);
    }

    #[test]
    fn spring_extreme_dt_zero_negative_huge_and_nan_stability() {
        let mut s = Spring1D::with_params(0.0, 55.0, 0.75);
        s.set_target(250.0);
        // dt <= 0.0 and huge dt = 10.0 must stay finite and bounded via sub-stepping
        assert!(s.step(0.0));
        assert!(s.pos.is_finite() && s.pos > 0.0);
        assert!(s.step(-5.0));
        assert!(s.pos.is_finite());
        for _ in 0..20 {
            let _ = s.step(10.0);
            assert!(s.pos.is_finite() && s.vel.is_finite() && s.pos.abs() < 1000.0);
        }
        assert_eq!(s.pos, 250.0);

        // Non-finite dt must be ignored without poisoning state or snapping to target.
        let mut s_nan = Spring1D::new(0.0);
        s_nan.set_target(100.0);
        assert!(!s_nan.step(f32::NAN));
        assert!(s_nan.pos.is_finite() && s_nan.vel.is_finite());
        assert_eq!(s_nan.pos, 0.0);
    }

    #[test]
    fn spring_fling_midflight_reversal_and_snap_invariants() {
        let mut s = Spring1D::new(10.0);
        s.fling(300.0, 1800.0);
        assert!(s.is_animating());
        for _ in 0..5 {
            assert!(s.step(1.0 / 120.0));
        }
        // Reverse target mid-flight while velocity is positive -> converges cleanly to -120.0
        s.set_target(-120.0);
        let mut ticks = 0;
        while s.step(1.0 / 120.0) {
            ticks += 1;
            assert!(ticks < 240);
        }
        assert_eq!(s.pos, -120.0);

        s.fling(500.0, -900.0);
        s.snap(42.0);
        assert_eq!((s.pos, s.target, s.vel), (42.0, 42.0, 0.0));
        assert!(!s.is_animating());
        assert!(!s.step(1.0 / 120.0));
    }

    #[test]
    fn g47_ruderman_nonlinear_damping_zero_overshoot_up_to_50000_px_s() {
        for &v0 in &[0.0_f32, 6_000.0, 10_000.0, 20_000.0, 50_000.0, -10_000.0] {
            let mut s = Spring1D::new(0.0);
            s.fling(200.0, v0);
            let mut ticks = 0usize;
            while s.step(1.0 / 120.0) {
                ticks += 1;
                assert!(ticks < 240, "v0={v0} failed to settle in 240 frames");
                assert!(
                    s.pos <= 200.0 + 1e-5,
                    "v0={v0} overshot target 200.0 at tick {ticks}: pos={}",
                    s.pos
                );
            }
            assert_eq!(s.pos, 200.0);
            assert_eq!(s.vel, 0.0);
            assert!(!s.step(1.0 / 120.0));
        }
    }
}
