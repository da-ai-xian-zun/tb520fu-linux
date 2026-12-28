// SPDX-License-Identifier: MIT
//! Adaptive color temperature → Bradford chromatic adaptation → 3×3 CRTC `CTM`.
//!
//! Input: correlated color temperature (CCT, Kelvin) derived from the tcs3408
//! RGBC sensor (see `libssc-decoder` CCT formula) plus optional ambient
//! illuminance. Output: a 3×3 row-major linear-sRGB matrix compatible with the
//! Niri `0003` CTM interface (the same 3×3 matrix can be packed as DRM
//! `drm_color_ctm` `s31.32` fixed point values via
//! [`CtmMatrix::to_drm_ctm_s31_32`]).
//!
//! Pipeline:
//!   CCT → Planckian locus xy (Kang et al. 2002) → XYZ target white
//!   D65 source white → Bradford cone response adaptation matrix
//!   `CTM = M_srgb⁻¹ · A_bradford · M_srgb`
//!
//! All values are finite: non-finite input is rejected/clamped and matrices
//! never contain NaN/Inf. Out-of-range CCT is clamped to
//! `[AutoColorTempConfig::min_cct_k, AutoColorTempConfig::max_cct_k]`.
//!
//! Note: the sRGB primaries are used as the linear-RGB working space because
//! the TB520FU DSI panel is driven in sRGB primaries by Niri. The Bradford
//! adaptation itself is independent of display calibration; panel-specific
//! correction would be a downstream multiply.

use serde::{Deserialize, Serialize};

/// Default minimum CCT (Kelvin). Below this the matrix gets strongly tinted.
pub const CCT_MIN_DEFAULT_K: f32 = 2500.0;
/// Default maximum CCT (Kelvin).
pub const CCT_MAX_DEFAULT_K: f32 = 10000.0;

/// CIE 1931 D65 white point (x, y).
pub const D65_XY: [f64; 2] = [0.3127, 0.3290];

/// Bradford cone response matrix (XYZ -> LMS).
pub const BRADFORD_MATRIX: [[f64; 3]; 3] = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];

/// Inverse Bradford cone response matrix (LMS -> XYZ).
const BRADFORD_INV: [[f64; 3]; 3] = [
    [0.9869929, -0.1470543, 0.1599627],
    [0.4323053, 0.5183603, 0.0492912],
    [-0.0085287, 0.0400428, 0.9684867],
];

/// Linear sRGB -> CIE XYZ (D65), IEC 61966-2-1.
const SRGB_TO_XYZ: [[f64; 3]; 3] = [
    [0.4124564, 0.3575761, 0.1804375],
    [0.2126729, 0.7151522, 0.0721750],
    [0.0193339, 0.1191920, 0.9503041],
];

/// CIE XYZ -> linear sRGB (D65), inverse of [`SRGB_TO_XYZ`].
const XYZ_TO_SRGB: [[f64; 3]; 3] = [
    [3.2404542, -1.5371385, -0.4985314],
    [-0.9692660, 1.8760108, 0.0415560],
    [0.0556434, -0.2040259, 1.0572252],
];

fn mat3_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

fn mat3_vec(m: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

/// Map xy chromaticity to XYZ with Y = 1.
pub fn xy_to_xyz(x: f64, y: f64) -> [f64; 3] {
    if !(x.is_finite() && y.is_finite()) || y.abs() < 1e-9 {
        return [1.0, 1.0, 1.0];
    }
    [x / y, 1.0, (1.0 - x - y) / y]
}

/// Planckian locus approximation: CCT (Kelvin) → CIE 1931 xy.
///
/// Kang et al. (2002) / Hernández-Andrés cubic fits, valid for 1667 K–25000 K.
/// Input is clamped to `[1667, 25000]` internally; non-finite input returns D65.
pub fn cct_to_xy_planckian(cct_k: f64) -> [f64; 2] {
    if !cct_k.is_finite() {
        return D65_XY;
    }
    let t = cct_k.clamp(1667.0, 25000.0);
    let t2 = t * t;
    let t3 = t2 * t;

    let x = if t <= 4000.0 {
        -0.2661239e9 / t3 - 0.2343589e6 / t2 + 0.8776956e3 / t + 0.179910
    } else {
        -3.0258469e9 / t3 + 2.1070379e6 / t2 + 0.2226347e3 / t + 0.240390
    };

    let y = if t <= 2222.0 {
        -1.1063814 * x * x * x - 1.34811020 * x * x + 2.18555832 * x - 0.20219683
    } else if t <= 4000.0 {
        -0.9549476 * x * x * x - 1.37418593 * x * x + 2.09137015 * x - 0.16748867
    } else {
        3.0817580 * x * x * x - 5.87338670 * x * x + 3.75112997 * x - 0.37001483
    };

    [x, y]
}

/// McCamy approximation: CIE 1931 xy → CCT (Kelvin).
///
/// Mirrors `ssc_rgbc_cct_from_rgb()` in `libssc-decoder` (same constants) so
/// the libssc CCT and the desktop CTM agree on the reference CCT scale.
pub fn xy_to_cct_mccamy(x: f64, y: f64) -> f64 {
    if !(x.is_finite() && y.is_finite()) {
        return 6504.0;
    }
    let denom = 0.1858 - y;
    if denom.abs() < 1e-6 {
        return 6504.0;
    }
    let n = (x - 0.3320) / denom;
    let cct = 449.0 * n * n * n + 3525.0 * n * n + 6823.3 * n + 5520.33;
    if cct.is_finite() {
        cct
    } else {
        6504.0
    }
}

/// Row-major 3×3 linear-RGB color transform matrix (CRTC `CTM`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CtmMatrix {
    /// Row-major 9 values: `[r0,g0,b0, r1,g1,b1, r2,g2,b2]` where
    /// `out_rgb = M * in_rgb`.
    pub m: [f32; 9],
}

impl CtmMatrix {
    /// Identity matrix.
    pub fn identity() -> Self {
        Self {
            m: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        }
    }

    /// Build a CTM that adapts D65 (sRGB white) to the white point of `cct_k`
    /// using Bradford chromatic adaptation.
    ///
    /// `cct_k` must already be validated/clamped; non-finite values fall back to
    /// the D65 identity matrix.
    pub fn from_cct(cct_k: f32) -> Self {
        if !cct_k.is_finite() || cct_k <= 0.0 {
            return Self::identity();
        }
        let target_xy = cct_to_xy_planckian(cct_k as f64);
        Self::from_target_xy(target_xy)
    }

    /// Build a CTM that adapts D65 to an arbitrary target white point xy.
    pub fn from_target_xy(target_xy: [f64; 2]) -> Self {
        let src_xyz = xy_to_xyz(D65_XY[0], D65_XY[1]);
        let dst_xyz = xy_to_xyz(target_xy[0], target_xy[1]);

        let src_lms = mat3_vec(BRADFORD_MATRIX, src_xyz);
        let dst_lms = mat3_vec(BRADFORD_MATRIX, dst_xyz);

        // diag(dst_lms / src_lms) in LMS space
        let gain = [
            ratio_or_one(dst_lms[0], src_lms[0]),
            ratio_or_one(dst_lms[1], src_lms[1]),
            ratio_or_one(dst_lms[2], src_lms[2]),
        ];

        // A = M_bradford⁻¹ · diag(gain) · M_bradford
        let mut diag = [[0.0f64; 3]; 3];
        for i in 0..3 {
            diag[i][i] = gain[i];
        }
        let adapt = mat3_mul(BRADFORD_INV, mat3_mul(diag, BRADFORD_MATRIX));
        let ctm = mat3_mul(XYZ_TO_SRGB, mat3_mul(adapt, SRGB_TO_XYZ));
        Self::from_f64_matrix(ctm)
    }

    fn from_f64_matrix(m: [[f64; 3]; 3]) -> Self {
        let mut out = [0.0f32; 9];
        for r in 0..3 {
            for c in 0..3 {
                let v = m[r][c];
                let v = if v.is_finite() {
                    v.clamp(-16.0, 16.0) as f32
                } else {
                    0.0
                };
                out[r * 3 + c] = v;
            }
        }
        Self { m: out }
    }

    /// Apply the matrix to a linear RGB triple.
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let m = &self.m;
        [
            m[0] * rgb[0] + m[1] * rgb[1] + m[2] * rgb[2],
            m[3] * rgb[0] + m[4] * rgb[1] + m[5] * rgb[2],
            m[6] * rgb[0] + m[7] * rgb[1] + m[8] * rgb[2],
        ]
    }

    /// Transform white [1,1,1] and derive its CIE xy / McCamy CCT.
    /// Returns `None` if the transformed white is degenerate.
    pub fn white_point_cct(&self) -> Option<f64> {
        let w = self.apply([1.0, 1.0, 1.0]);
        if w.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let rgb = [
            w[0].max(0.0) as f64,
            w[1].max(0.0) as f64,
            w[2].max(0.0) as f64,
        ];
        if rgb.iter().sum::<f64>() <= 1e-6 {
            return None;
        }
        let xyz = mat3_vec(SRGB_TO_XYZ, rgb);
        let sum = xyz[0] + xyz[1] + xyz[2];
        if sum.abs() < 1e-9 {
            return None;
        }
        let x = xyz[0] / sum;
        let y = xyz[1] / sum;
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        Some(xy_to_cct_mccamy(x, y))
    }

    /// Determinant (validity proxy; positive for a physically plausible matrix).
    pub fn determinant(&self) -> f32 {
        let m = &self.m;
        m[0] * (m[4] * m[8] - m[5] * m[7])
            - m[1] * (m[3] * m[8] - m[5] * m[6])
            + m[2] * (m[3] * m[7] - m[4] * m[6])
    }

    /// True if every matrix entry is finite.
    pub fn is_finite(&self) -> bool {
        self.m.iter().all(|v| v.is_finite())
    }

    /// 3×3 nested representation for Niri `0003` CTM consumers that expect
    /// `[[f32; 3]; 3]` row-major.
    pub fn to_rows(&self) -> [[f32; 3]; 3] {
        [
            [self.m[0], self.m[1], self.m[2]],
            [self.m[3], self.m[4], self.m[5]],
            [self.m[6], self.m[7], self.m[8]],
        ]
    }

    /// Pack into DRM `drm_color_ctm` `matrix[9]` `s31.32` fixed point values
    /// (row-major, **sign-magnitude**, 1.0 == `1 << 32`; see `include/uapi/drm/drm_mode.h`:
    /// "Conversion matrix in S31.32 sign-magnitude (not two's complement!) format").
    /// Bit 63 is the sign and bits 0..62 hold the magnitude.
    pub fn to_drm_ctm_s31_32(&self) -> [u64; 9] {
        const SIGN_BIT: u64 = 1u64 << 63;
        const MAG_MASK: u64 = SIGN_BIT - 1;
        let mut out = [0u64; 9];
        for (i, v) in self.m.iter().enumerate() {
            let fixed = ((*v as f64) * 4294967296.0).round();
            let clamped = fixed.clamp(-(1i64 << 62) as f64, (1i64 << 62) as f64);
            let mag = (clamped.abs() as u64) & MAG_MASK;
            out[i] = if clamped < 0.0 { SIGN_BIT | mag } else { mag };
        }
        out
    }

    /// Stable JSON payload for Niri `0003` / daemon IPC (row-major matrix).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "interface": "niri-0003-ctm",
            "layout": "row-major-3x3-linear-rgb",
            "matrix": self.m,
            "matrix_rows": self.to_rows(),
            "drm_ctm_s31_32": self.to_drm_ctm_s31_32(),
        })
    }

    /// Max absolute element-wise difference against another matrix.
    pub fn max_abs_diff(&self, other: &Self) -> f32 {
        self.m
            .iter()
            .zip(other.m.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max)
    }
}

fn ratio_or_one(num: f64, den: f64) -> f64 {
    if !num.is_finite() || !den.is_finite() || den.abs() < 1e-12 {
        return 1.0;
    }
    let r = num / den;
    if r.is_finite() {
        r
    } else {
        1.0
    }
}

/// Configuration for the adaptive color temperature consumer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoColorTempConfig {
    /// Disabled by default (settings switch).
    pub enabled: bool,
    /// Lower clamp in Kelvin.
    pub min_cct_k: f32,
    /// Upper clamp in Kelvin.
    pub max_cct_k: f32,
    /// Exponential smoothing factor per update, `(0, 1]`; 1.0 = no smoothing.
    pub smoothing_alpha: f32,
    /// Hysteresis deadband in Kelvin: ignore target changes smaller than this.
    pub hysteresis_k: f32,
    /// Maximum target slew per emitted update (Kelvin).
    pub max_step_k: f32,
    /// Ignore ambient readings below this illuminance when `min_lux` gating is
    /// enabled (dark room: keep the last stable CCT instead of chasing noise).
    pub min_lux: f32,
    /// Require ambient illuminance above `min_lux` for updates.
    pub require_min_lux: bool,
}

impl Default for AutoColorTempConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_cct_k: CCT_MIN_DEFAULT_K,
            max_cct_k: CCT_MAX_DEFAULT_K,
            smoothing_alpha: 0.15,
            hysteresis_k: 60.0,
            max_step_k: 400.0,
            min_lux: 5.0,
            require_min_lux: false,
        }
    }
}

impl AutoColorTempConfig {
    /// Sanitize user-provided fields into a safe range.
    pub fn sanitized(&self) -> Self {
        let mut c = self.clone();
        if !c.min_cct_k.is_finite() || c.min_cct_k < 1800.0 {
            c.min_cct_k = 1800.0;
        }
        if !c.max_cct_k.is_finite() || c.max_cct_k > 12000.0 {
            c.max_cct_k = 12000.0;
        }
        if c.max_cct_k <= c.min_cct_k {
            c.min_cct_k = CCT_MIN_DEFAULT_K;
            c.max_cct_k = CCT_MAX_DEFAULT_K;
        }
        if !c.smoothing_alpha.is_finite() || c.smoothing_alpha <= 0.0 {
            c.smoothing_alpha = 0.15;
        }
        c.smoothing_alpha = c.smoothing_alpha.min(1.0);
        if !c.hysteresis_k.is_finite() || c.hysteresis_k < 0.0 {
            c.hysteresis_k = 0.0;
        }
        if !c.max_step_k.is_finite() || c.max_step_k <= 0.0 {
            c.max_step_k = 400.0;
        }
        if !c.min_lux.is_finite() || c.min_lux < 0.0 {
            c.min_lux = 0.0;
        }
        c
    }

    /// Clamp an arbitrary CCT input to the configured range.
    pub fn clamp_cct(&self, cct_k: f32) -> Option<f32> {
        let c = self.sanitized();
        if !cct_k.is_finite() || cct_k <= 0.0 {
            return None;
        }
        Some(cct_k.clamp(c.min_cct_k, c.max_cct_k))
    }
}

/// Result of feeding one CCT sample into the smoother.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CtmUpdate {
    /// Clamped target CCT after this sample.
    pub target_cct_k: f32,
    /// Smoothed/current CCT after this sample.
    pub current_cct_k: f32,
    /// Whether a new matrix should be pushed to the compositor.
    pub changed: bool,
    /// New CTM (present only when `changed`).
    pub ctm: Option<CtmMatrix>,
}

/// Alias kept for call sites that speak of a CTM decision.
pub type CtmDecision = CtmUpdate;

/// Stateful CCT → CTM smoother with clamp, hysteresis, exponential smoothing
/// and slew-rate limiting.
#[derive(Debug, Clone)]
pub struct CctSmoother {
    cfg: AutoColorTempConfig,
    current_k: f32,
    target_k: f32,
    last_emit_k: f32,
    primed: bool,
}

impl CctSmoother {
    pub fn new(cfg: AutoColorTempConfig) -> Self {
        let cfg = cfg.sanitized();
        let start = 6500.0f32.clamp(cfg.min_cct_k, cfg.max_cct_k);
        Self {
            cfg,
            current_k: start,
            target_k: start,
            last_emit_k: start,
            primed: false,
        }
    }

    pub fn config(&self) -> &AutoColorTempConfig {
        &self.cfg
    }

    pub fn current_cct_k(&self) -> f32 {
        self.current_k
    }

    pub fn target_cct_k(&self) -> f32 {
        self.target_k
    }

    /// Reset to neutral D65 (6500 K clamped) and forget smoothing state.
    pub fn reset(&mut self) {
        let start = 6500.0f32.clamp(self.cfg.min_cct_k, self.cfg.max_cct_k);
        self.current_k = start;
        self.target_k = start;
        self.last_emit_k = start;
        self.primed = false;
    }

    /// Current CTM derived from the smoothed CCT. Identity when disabled.
    pub fn current_matrix(&self) -> CtmMatrix {
        if self.cfg.enabled {
            CtmMatrix::from_cct(self.current_k)
        } else {
            CtmMatrix::identity()
        }
    }

    /// Feed a raw CCT sample (Kelvin) and optional ambient illuminance.
    ///
    /// * non-finite / non-positive CCT is ignored (returns `changed: false`);
    /// * disabled config returns identity CTM and `changed: false`;
    /// * `require_min_lux` holds the previous CCT in dark environments.
    pub fn push(&mut self, cct_k: f32, lux: Option<f32>) -> CtmUpdate {
        let unchanged = CtmUpdate {
            target_cct_k: self.target_k,
            current_cct_k: self.current_k,
            changed: false,
            ctm: None,
        };

        if !self.cfg.enabled {
            return unchanged;
        }
        if let Some(lx) = lux {
            if self.cfg.require_min_lux && lx.is_finite() && lx < self.cfg.min_lux {
                return unchanged;
            }
        }
        let Some(clamped) = self.cfg.clamp_cct(cct_k) else {
            return unchanged;
        };

        // Hysteresis: ignore target changes smaller than the deadband once
        // primed, but keep slewing toward the already accepted target.
        let first = !self.primed;
        if first || (clamped - self.target_k).abs() >= self.cfg.hysteresis_k {
            self.target_k = clamped;
        }
        let prev_emit = self.last_emit_k;

        if first {
            self.primed = true;
            self.current_k = self.target_k;
        } else {
            // Slew-limit the step, then apply exponential smoothing.
            let delta =
                (self.target_k - self.current_k).clamp(-self.cfg.max_step_k, self.cfg.max_step_k);
            let step = delta * self.cfg.smoothing_alpha;
            let next = self.current_k + step;
            self.current_k = if next.is_finite() {
                next.clamp(self.cfg.min_cct_k, self.cfg.max_cct_k)
            } else {
                self.current_k
            };
        }

        // Emit only when the smoothed value moved noticeably (>= 1 K) or on
        // the very first accepted sample.
        let emit_delta = (self.current_k - prev_emit).abs();
        if first || emit_delta >= 1.0 {
            self.last_emit_k = self.current_k;
            return CtmUpdate {
                target_cct_k: self.target_k,
                current_cct_k: self.current_k,
                changed: true,
                ctm: Some(CtmMatrix::from_cct(self.current_k)),
            };
        }
        CtmUpdate {
            target_cct_k: self.target_k,
            current_cct_k: self.current_k,
            changed: false,
            ctm: None,
        }
    }

    /// Force the display back to identity (e.g. feature toggled off).
    pub fn disable(&mut self) -> CtmMatrix {
        self.cfg.enabled = false;
        self.reset();
        CtmMatrix::identity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_finite_matrix(m: &CtmMatrix) {
        assert!(m.is_finite(), "matrix contains non-finite values: {:?}", m.m);
    }

    #[test]
    fn planckian_d65_roundtrip_is_consistent() {
        let xy = cct_to_xy_planckian(6500.0);
        assert!((xy[0] - 0.3135).abs() < 0.01, "x={}", xy[0]);
        assert!((xy[1] - 0.3237).abs() < 0.02, "y={}", xy[1]);
        // McCamy of the D65 standard xy is ~6504 K
        let cct = xy_to_cct_mccamy(D65_XY[0], D65_XY[1]);
        assert!((cct - 6504.0).abs() < 80.0, "cct={cct}");
    }

    #[test]
    fn ctm_reference_temperatures_are_well_formed() {
        for cct in [3800.0f32, 5000.0, 6500.0, 9300.0] {
            let m = CtmMatrix::from_cct(cct);
            assert_finite_matrix(&m);
            let det = m.determinant();
            assert!(det > 0.0, "det={det} at {cct}K");
            assert!(det < 4.0, "det={det} suspiciously large at {cct}K");

            // White [1,1,1] transformed must stay near neutral luminance
            let w = m.apply([1.0, 1.0, 1.0]);
            assert!(w.iter().all(|v| v.is_finite()));
            let lum = 0.2126 * w[0] + 0.7152 * w[1] + 0.0722 * w[2];
            assert!((lum - 1.0).abs() < 0.12, "luminance {lum} at {cct}K");

            // The white point's derived CCT must agree with the requested CCT
            // (cross-check between Kang locus and McCamy approximation).
            let derived = m.white_point_cct().expect("finite white point");
            let tol = 0.12 * (cct as f64).max(6500.0);
            assert!(
                (derived - cct as f64).abs() < tol,
                "requested {cct}K, white point derived {derived}K (tol {tol})"
            );
        }
    }

    #[test]
    fn warm_cools_down_red_and_up_blue() {
        let warm = CtmMatrix::from_cct(3800.0).apply([1.0, 1.0, 1.0]);
        let neutral = CtmMatrix::from_cct(6500.0).apply([1.0, 1.0, 1.0]);
        let cool = CtmMatrix::from_cct(9300.0).apply([1.0, 1.0, 1.0]);
        // Warm: blue attenuated relative to red; cool: blue boosted relative.
        assert!(warm[2] < warm[0], "warm white must be redder: {warm:?}");
        assert!(cool[2] > cool[0], "cool white must be bluer: {cool:?}");
        assert!(warm[2] / warm[0] < neutral[2] / neutral[0]);
        assert!(cool[2] / cool[0] > neutral[2] / neutral[0]);
    }

    #[test]
    fn neutral_6500k_is_near_identity() {
        let m = CtmMatrix::from_cct(6500.0);
        let id = CtmMatrix::identity();
        // Planckian 6500K differs slightly from D65 (D65 ≈ 6504 K, xy locus
        // approximation), so allow a few percent.
        assert!(
            m.max_abs_diff(&id) < 0.05,
            "6500K CTM too far from identity: {:?}",
            m.m
        );
    }

    #[test]
    fn extreme_and_invalid_inputs_are_clamped_or_rejected() {
        let cfg = AutoColorTempConfig::default().sanitized();
        assert_eq!(cfg.clamp_cct(100.0), Some(cfg.min_cct_k));
        assert_eq!(cfg.clamp_cct(1_000_000.0), Some(cfg.max_cct_k));
        assert_eq!(cfg.clamp_cct(0.0), None);
        assert_eq!(cfg.clamp_cct(-3800.0), None);
        assert_eq!(cfg.clamp_cct(f32::NAN), None);
        assert_eq!(cfg.clamp_cct(f32::INFINITY), None);

        // CtmMatrix handles nonsense without NaN
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.0] {
            let m = CtmMatrix::from_cct(bad);
            assert_finite_matrix(&m);
            assert_eq!(
                m,
                CtmMatrix::identity(),
                "non-finite/non-positive CCT must yield identity"
            );
        }
        // Dangerous config gets sanitized to safe bounds
        let hostile = AutoColorTempConfig {
            enabled: true,
            min_cct_k: f32::NAN,
            max_cct_k: 999_999.0,
            smoothing_alpha: -3.0,
            hysteresis_k: -1.0,
            max_step_k: f32::NAN,
            min_lux: -5.0,
            require_min_lux: true,
        }
        .sanitized();
        assert!(hostile.min_cct_k >= 1800.0);
        assert!(hostile.max_cct_k <= 12000.0);
        assert!(hostile.smoothing_alpha > 0.0 && hostile.smoothing_alpha <= 1.0);
        assert!(hostile.hysteresis_k >= 0.0);
        assert!(hostile.max_step_k > 0.0);
        assert!(hostile.min_lux >= 0.0);
    }

    #[test]
    fn disabled_config_yields_identity_and_ignores_input() {
        let mut s = CctSmoother::new(AutoColorTempConfig::default());
        let upd = s.push(3800.0, Some(100.0));
        assert!(!upd.changed);
        assert!(upd.ctm.is_none());
        assert_eq!(s.current_matrix(), CtmMatrix::identity());
    }

    #[test]
    fn smoothing_converges_monotonically_and_hysteresis_holds() {
        let cfg = AutoColorTempConfig {
            enabled: true,
            smoothing_alpha: 0.25,
            hysteresis_k: 50.0,
            max_step_k: 300.0,
            ..Default::default()
        };
        let mut s = CctSmoother::new(cfg);

        // First sample snaps (no cold-start drift from 6500 K)
        let first = s.push(6500.0, Some(100.0));
        assert!(first.changed);
        assert!((s.current_cct_k() - 6500.0).abs() < 1e-3);

        // Step to warm 3800 K: must slew downward monotonically and never
        // overshoot below the target.
        let mut last = s.current_cct_k();
        let mut steps = 0;
        let mut saw_changed = false;
        while (s.current_cct_k() - 3800.0).abs() > 0.5 && steps < 400 {
            // include 1 K noise that hysteresis must absorb after convergence
            let upd = s.push(3800.0, Some(90.0));
            if upd.changed {
                saw_changed = true;
                assert!(upd.ctm.is_some());
                assert_finite_matrix(upd.ctm.as_ref().unwrap());
            }
            let now = s.current_cct_k();
            assert!(now <= last + 1e-3, "CCT moved up while cooling down: {last} -> {now}");
            assert!(now >= 3800.0 - 1e-2, "overshoot below target: {now}");
            // max slew respected (alpha applied to clamped delta)
            assert!(last - now <= 300.0 + 1e-3);
            last = now;
            steps += 1;
        }
        assert!(saw_changed, "smoother never emitted a CTM");
        assert!((s.current_cct_k() - 3800.0).abs() <= 0.5, "did not converge");

        // Hysteresis: a 30 K target change (< 50 K deadband) must be ignored
        let before = s.current_cct_k();
        let tgt_before = s.target_cct_k();
        let upd = s.push(3830.0, Some(90.0));
        assert!(!upd.changed, "sub-deadband target change must not emit a CTM");
        assert!(upd.ctm.is_none());
        // Residual convergence toward the already accepted target may move the
        // internal value by < 1 K, but nothing is emitted and the target holds.
        assert!((s.current_cct_k() - before).abs() < 1.0);
        assert_eq!(s.target_cct_k(), tgt_before);

        // A larger change (> deadband) is accepted
        let upd = s.push(4100.0, Some(90.0));
        assert!(s.target_cct_k() != tgt_before || upd.target_cct_k == 4100.0);
    }

    #[test]
    fn nonfinite_sample_does_not_poison_smoother() {
        let cfg = AutoColorTempConfig {
            enabled: true,
            ..Default::default()
        };
        let mut s = CctSmoother::new(cfg);
        s.push(5000.0, Some(50.0));
        let before = s.current_cct_k();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -1.0] {
            let upd = s.push(bad, Some(f32::NAN));
            assert!(!upd.changed);
            assert!(s.current_cct_k().is_finite());
            assert!((s.current_cct_k() - before).abs() < 1e-6);
        }
    }

    #[test]
    fn min_lux_gating_holds_previous_cct() {
        let cfg = AutoColorTempConfig {
            enabled: true,
            require_min_lux: true,
            min_lux: 10.0,
            smoothing_alpha: 1.0,
            hysteresis_k: 0.0,
            ..Default::default()
        };
        let mut s = CctSmoother::new(cfg);
        s.push(6500.0, Some(100.0));
        let upd = s.push(3800.0, Some(2.0)); // dark room
        assert!(!upd.changed);
        assert!(s.current_cct_k() > 6400.0);
        let upd = s.push(3800.0, Some(50.0)); // bright enough
        assert!(s.target_cct_k() == 3800.0 || s.current_cct_k() < 6500.0);
        assert!(upd.ctm.is_some() || !upd.changed);
    }

    #[test]
    fn drm_fixed_point_and_json_roundtrip() {
        let m = CtmMatrix::from_cct(4200.0);
        let fixed = m.to_drm_ctm_s31_32();
        // Decode exactly like the Linux kernel (drm_color_mgmt.c):
        // sign-magnitude, bit 63 = sign, low 63 bits = magnitude out of 2^32.
        for (i, &raw) in fixed.iter().enumerate() {
            let negative = (raw & (1u64 << 63)) != 0;
            let mag = (raw & !(1u64 << 63)) as f64 / 4294967296.0;
            let decoded = if negative { -mag } else { mag };
            assert!(
                (decoded - m.m[i] as f64).abs() < 1e-6,
                "fixed point mismatch at {i}: {decoded} vs {}",
                m.m[i]
            );
            if m.m[i] < 0.0 {
                assert!(negative, "negative entry {i} must set sign bit");
                assert!(
                    (raw & !(1u64 << 63)) < (1u64 << 32),
                    "negative entry {i} must encode magnitude, not two's complement"
                );
            }
        }
        assert!(m.m.iter().any(|&v| v < 0.0), "expected negative off-diagonal");
        assert!(fixed.iter().any(|&v| v & (1u64 << 63) != 0));

        let json = m.to_json();
        assert_eq!(json["interface"], "niri-0003-ctm");
        assert_eq!(json["layout"], "row-major-3x3-linear-rgb");
        assert_eq!(json["matrix"].as_array().unwrap().len(), 9);
        assert_eq!(json["matrix_rows"].as_array().unwrap().len(), 3);
        assert_eq!(json["drm_ctm_s31_32"].as_array().unwrap().len(), 9);
        // Parse back
        let back: CtmMatrix = serde_json::from_value(serde_json::json!({ "m": m.m })).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn disable_restores_identity() {
        let cfg = AutoColorTempConfig {
            enabled: true,
            ..Default::default()
        };
        let mut s = CctSmoother::new(cfg);
        s.push(3800.0, Some(50.0));
        assert_ne!(s.current_matrix(), CtmMatrix::identity());
        let id = s.disable();
        assert_eq!(id, CtmMatrix::identity());
        assert_eq!(s.current_matrix(), CtmMatrix::identity());
    }
}
