// SPDX-License-Identifier: MIT
//! Dual-tone (cool white + warm yellow) camera flash LED mixer, thermal derate latch
//! and pre-flash sequencer for TB520FU.
//!
//! On-table hardware (2026-12-16 baseline):
//! - `/sys/class/leds/white:flash-1/brightness`  cool-white LED, 0..=255
//! - `/sys/class/leds/yellow:flash-0/brightness` warm-yellow LED, 0..=255
//! - `iio:device0` probe `pm8550_cam_flash_therm` (NTC next to the flash LEDs)
//!
//! Everything in the first half of this module is pure (no I/O, no timers) so it can be
//! unit-tested off-tablet. The sysfs writer lives in [`hardware`](crate::hardware); the
//! daemon only invokes it on explicit IPC requests and on the existing systemd watchdog
//! tick while the lamp is actually lit (so idle sleep keeps its 0 Hz profile).
//!
//! # Thermal latch compatibility with `pve/C7` `thermal.rs`
//! `pve/C7` owns the multi-probe NTC reader (`thermal.rs`) and derives `torch_cap_pct`
//! from the flash probe with `FLASH_POLICY = { warn 45/41, crit 55/50, assert 2,
//! clear 3, fault 4 }` and `torch_cap_for_state()` (`Nominal -> 100`,
//! `Warning|SensorFault -> 50`, `Critical -> 0`). When both branches are merged the
//! daemon should feed [`FlashThermalGuard`] from `thermal::HysteresisGuard` instead of
//! sampling IIO itself; the constants and state transitions below are intentionally
//! identical so both paths produce the same cap.

use std::time::Duration;

/// sysfs LED class device names exposed by the sm8650 PM8550 flash driver.
pub const COOL_LED_NAME: &str = "white:flash-1";
pub const WARM_LED_NAME: &str = "yellow:flash-0";
/// Both LEDs expose `max_brightness == 255`.
pub const LED_MAX_BRIGHTNESS: u8 = 255;

/// Named LED white points used to map a requested colour temperature to a cool/warm mix.
///
/// These are *nominal* LED die colour temperatures, **not** colorimeter measurements:
/// colorimeter calibration remains an optional refinement (see `docs/hw/camera.md`). The mapping is defined
/// in mired (reciprocal megakelvin) space because that is where mixed-white-light
/// inversion is linear.
pub const COOL_LED_CCT_K: f64 = 6500.0;
pub const WARM_LED_CCT_K: f64 = 2900.0;

/// Default mixed colour temperature: matches B2's `awb_initialCCT = 5000 K` (D50) for the
/// GC13A0/GC13A2 rear sensors so the lamp lands on the AWB calibration point.
pub const DEFAULT_CCT_K: u16 = 5000;
/// Requested colour temperature range accepted by the IPC / mixer.
pub const MIN_CCT_K: u16 = 1500;
pub const MAX_CCT_K: u16 = 10000;

/// NTC probe label next to the flash LEDs on `iio:device0` (`spmi-adc5-gen3`).
pub const LABEL_FLASH_THERM: &str = "pm8550_cam_flash_therm";

/// Mired value of a colour temperature (`1e6 / K`), clamped to a sane positive range.
pub fn mired(cct_k: f64) -> f64 {
    1_000_000.0 / cct_k.clamp(MIN_CCT_K as f64, MAX_CCT_K as f64)
}

/// Cool/warm LED duty pair (0..=255 each, directly writable to sysfs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LedDuty {
    pub cool: u8,
    pub warm: u8,
}

impl LedDuty {
    pub const OFF: Self = Self { cool: 0, warm: 0 };

    pub fn is_off(&self) -> bool {
        self.cool == 0 && self.warm == 0
    }

    /// Total drive as a fraction of full scale, 0.0..=2.0 (each LED is rated 0..=255).
    pub fn total_fraction(&self) -> f64 {
        (f64::from(self.cool) + f64::from(self.warm)) / f64::from(LED_MAX_BRIGHTNESS)
    }
}

/// Warm fraction in 0..=1 for a requested colour temperature.
///
/// `t = 0` -> pure cool (at or above [`COOL_LED_CCT_K`]), `t = 1` -> pure warm (at or
/// below [`WARM_LED_CCT_K`]). Linear in mired, i.e. linear in colour temperature
/// *inversion*, which is the mixing law for additive white LEDs.
pub fn warm_fraction(cct_k: u16) -> f64 {
    let cct = (cct_k as f64).clamp(MIN_CCT_K as f64, MAX_CCT_K as f64);
    let m_target = mired(cct);
    let m_cool = mired(COOL_LED_CCT_K);
    let m_warm = mired(WARM_LED_CCT_K);
    ((m_target - m_cool) / (m_warm - m_cool)).clamp(0.0, 1.0)
}

/// Total-level percentage (0..=100) after applying a thermal cap percentage (0..=100).
///
/// `cap = 100` passes the request through, `cap = 50` halves it (C7 `Warning`), `cap = 0`
/// forces the lamp off (C7 `Critical`). Non-zero requests never round down to zero: the
/// caller can always tell "requested on but capped off" from "requested off" because the
/// cap is returned separately in [`MixedLed`].
pub fn effective_level_pct(level_pct: u8, cap_pct: u8) -> u8 {
    let level = u32::from(level_pct.min(100));
    let cap = u32::from(cap_pct.min(100));
    ((level * cap + 50) / 100) as u8
}

/// Full mixer: requested level + colour temperature + thermal cap -> per-LED duty.
///
/// Returns `None` when the request is off (`level_pct == 0`) or thermally forced off
/// (`cap_pct == 0`), so callers never confuse a derated-off lamp with a dim one.
pub fn mix_leds(level_pct: u8, cct_k: u16, cap_pct: u8) -> LedDuty {
    let level = effective_level_pct(level_pct, cap_pct);
    if level == 0 {
        return LedDuty::OFF;
    }
    let full = f64::from(LED_MAX_BRIGHTNESS) * f64::from(level) / 100.0;
    let t = warm_fraction(cct_k);
    let cool = (full * (1.0 - t)).round();
    let warm = (full * t).round();
    // Keep a requested non-zero level lit: a 1% request at an extreme CCT would round the
    // minority LED to 0 but the majority LED must stay >= 1.
    let (cool, warm) = (cool as u32, warm as u32);
    let (mut cool, mut warm) = (cool.min(255) as u8, warm.min(255) as u8);
    if cool == 0 && warm == 0 {
        if t < 0.5 {
            cool = 1;
        } else {
            warm = 1;
        }
    }
    LedDuty { cool, warm }
}

/// A mixed-lamp snapshot suitable for IPC status reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixedLed {
    /// User-requested level (0..=100), unaffected by thermal cap.
    pub level_pct: u8,
    /// User-requested colour temperature in Kelvin.
    pub cct_k: u16,
    /// Thermal cap currently applied (100 = nominal, 50 = derated, 0 = forced off).
    pub cap_pct: u8,
    /// Effective level after the thermal cap.
    pub effective_level_pct: u8,
    /// Duty actually written to the cool-white LED.
    pub cool: u8,
    /// Duty actually written to the warm-yellow LED.
    pub warm: u8,
}

impl Default for MixedLed {
    fn default() -> Self {
        Self {
            level_pct: 0,
            cct_k: DEFAULT_CCT_K,
            cap_pct: 100,
            effective_level_pct: 0,
            cool: 0,
            warm: 0,
        }
    }
}

impl MixedLed {
    /// Recompute the duty pair from level/CCT/cap.
    pub fn recompute(&mut self) {
        self.cap_pct = self.cap_pct.min(100);
        self.effective_level_pct = effective_level_pct(self.level_pct, self.cap_pct);
        let duty = mix_leds(self.level_pct, self.cct_k, self.cap_pct);
        self.cool = duty.cool;
        self.warm = duty.warm;
    }

    pub fn is_lit(&self) -> bool {
        self.cool > 0 || self.warm > 0
    }
}

/* ------------------------------------------------------------------------- */
/* Flash thermal hysteresis latch (mirrors pve/C7 thermal.rs FLASH_POLICY)    */
/* ------------------------------------------------------------------------- */

/// Camera flash thermal latch state, identical to `pve/C7 thermal.rs::ThermalState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashThermalState {
    Nominal,
    Warning,
    Critical,
    SensorFault,
}

impl FlashThermalState {
    /// Stable lowercase label (matches the `pve/C7` `serde(rename_all = "snake_case")` JSON).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Warning => "warning",
            Self::Critical => "critical",
            Self::SensorFault => "sensor_fault",
        }
    }
}

/// Torch derate cap in percent: full -> 50% -> off, sensor fault fails safe to 50%.
///
/// Identical to `pve/C7 thermal.rs::torch_cap_for_state()`.
pub fn torch_cap_for_state(state: FlashThermalState) -> u8 {
    match state {
        FlashThermalState::Nominal => 100,
        FlashThermalState::Warning | FlashThermalState::SensorFault => 50,
        FlashThermalState::Critical => 0,
    }
}

/// Hysteresis policy for the flash NTC. Same numbers as `pve/C7 thermal.rs::FLASH_POLICY`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlashThermalPolicy {
    pub warn_c: f64,
    pub warn_clear_c: f64,
    pub crit_c: f64,
    pub crit_clear_c: f64,
    pub assert_samples: u32,
    pub clear_samples: u32,
    pub fault_samples: u32,
}

/// `pm8550_cam_flash_therm`: warn 45 C -> 50 % torch, critical 55 C -> torch off.
pub const FLASH_POLICY: FlashThermalPolicy = FlashThermalPolicy {
    warn_c: 45.0,
    warn_clear_c: 41.0,
    crit_c: 55.0,
    crit_clear_c: 50.0,
    assert_samples: 2,
    clear_samples: 3,
    fault_samples: 4,
};

/// Plausible NTC temperature window (matches `thermal.rs::TEMP_MIN_C/TEMP_MAX_C`).
pub const TEMP_MIN_C: f64 = -40.0;
pub const TEMP_MAX_C: f64 = 150.0;

/// Parse one IIO `in_temp*_input` reading (millidegrees Celsius) to 0.1 C resolution.
pub fn parse_iio_temp_c(raw: &str) -> Option<f64> {
    let mc: i64 = raw.trim().parse().ok()?;
    let c = (mc as f64) * 0.001;
    if (TEMP_MIN_C..=TEMP_MAX_C).contains(&c) {
        Some((c * 10.0).round() * 0.1)
    } else {
        None
    }
}

/// Pure per-probe hysteresis latch for the flash NTC.
///
/// Same state machine as `pve/C7 thermal.rs::HysteresisGuard`:
/// - escalation needs `assert_samples` consecutive reads above the trip point;
/// - `Critical` only releases after `clear_samples` reads `<= crit_clear_c`;
/// - `Warning` only releases after `clear_samples` reads `<= warn_clear_c`;
/// - missing/invalid samples hold the latch for `fault_samples` reads, then `SensorFault`;
///   the next valid sample re-evaluates `state` from `Nominal`, while the derived
///   action cap (`cap_pct`) stays latched until sustained cooling so a fault cannot
///   fail open and automatically relight an overheated LED.
#[derive(Debug, Clone)]
pub struct FlashThermalGuard {
    policy: FlashThermalPolicy,
    state: FlashThermalState,
    warn_streak: u32,
    crit_streak: u32,
    clear_streak: u32,
    fault_streak: u32,
    warning_latched: bool,
    critical_latched: bool,
    crit_clear_streak: u32,
    warn_clear_streak: u32,
}

impl Default for FlashThermalGuard {
    fn default() -> Self {
        Self::new(FLASH_POLICY)
    }
}

impl FlashThermalGuard {
    pub fn new(policy: FlashThermalPolicy) -> Self {
        Self {
            policy,
            state: FlashThermalState::Nominal,
            warn_streak: 0,
            crit_streak: 0,
            clear_streak: 0,
            fault_streak: 0,
            warning_latched: false,
            critical_latched: false,
            crit_clear_streak: 0,
            warn_clear_streak: 0,
        }
    }

    pub fn policy(&self) -> FlashThermalPolicy {
        self.policy
    }

    pub fn state(&self) -> FlashThermalState {
        self.state
    }

    pub fn cap_pct(&self) -> u8 {
        if self.critical_latched {
            0
        } else if self.warning_latched {
            torch_cap_for_state(self.state).min(50)
        } else {
            torch_cap_for_state(self.state)
        }
    }

    fn update_action_latches(&mut self, temp_c: Option<f64>) {
        let p = self.policy;
        if self.state == FlashThermalState::Critical {
            self.critical_latched = true;
            self.warning_latched = true;
        } else if self.state == FlashThermalState::Warning {
            self.warning_latched = true;
        }
        if self.critical_latched {
            if temp_c.is_some_and(|t| t <= p.crit_clear_c) {
                self.crit_clear_streak = self.crit_clear_streak.saturating_add(1);
                if self.crit_clear_streak >= p.clear_samples
                    && self.state != FlashThermalState::Critical
                {
                    self.critical_latched = false;
                    self.crit_clear_streak = 0;
                }
            } else {
                self.crit_clear_streak = 0;
            }
        }
        if self.warning_latched {
            if temp_c.is_some_and(|t| t <= p.warn_clear_c) {
                self.warn_clear_streak = self.warn_clear_streak.saturating_add(1);
                if self.warn_clear_streak >= p.clear_samples
                    && self.state != FlashThermalState::Warning
                    && self.state != FlashThermalState::Critical
                {
                    self.warning_latched = false;
                    self.warn_clear_streak = 0;
                }
            } else {
                self.warn_clear_streak = 0;
            }
        }
    }

    /// Feed one sample (`None` = missing/invalid/unparseable) and return the latched state.
    pub fn observe(&mut self, temp_c: Option<f64>) -> FlashThermalState {
        let p = self.policy;
        let temp = match temp_c {
            Some(t) if t.is_finite() && (TEMP_MIN_C..=TEMP_MAX_C).contains(&t) => t,
            _ => {
                self.warn_streak = 0;
                self.crit_streak = 0;
                self.clear_streak = 0;
                self.crit_clear_streak = 0;
                self.warn_clear_streak = 0;
                self.fault_streak = self.fault_streak.saturating_add(1);
                if self.fault_streak >= p.fault_samples {
                    self.state = FlashThermalState::SensorFault;
                }
                return self.state;
            }
        };

        self.fault_streak = 0;
        if self.state == FlashThermalState::SensorFault {
            self.state = FlashThermalState::Nominal;
            self.warn_streak = 0;
            self.crit_streak = 0;
            self.clear_streak = 0;
        }

        match self.state {
            FlashThermalState::Critical => {
                if temp <= p.crit_clear_c {
                    self.clear_streak = self.clear_streak.saturating_add(1);
                    if self.clear_streak >= p.clear_samples {
                        self.clear_streak = 0;
                        self.warn_streak = 0;
                        self.crit_streak = 0;
                        self.state = if temp >= p.warn_c {
                            FlashThermalState::Warning
                        } else {
                            FlashThermalState::Nominal
                        };
                    }
                } else {
                    self.clear_streak = 0;
                }
            }
            FlashThermalState::Warning => {
                if temp >= p.crit_c {
                    self.crit_streak = self.crit_streak.saturating_add(1);
                    if self.crit_streak >= p.assert_samples {
                        self.state = FlashThermalState::Critical;
                        self.crit_streak = 0;
                        self.warn_streak = 0;
                        self.clear_streak = 0;
                    }
                } else {
                    self.crit_streak = 0;
                    if temp <= p.warn_clear_c {
                        self.clear_streak = self.clear_streak.saturating_add(1);
                        if self.clear_streak >= p.clear_samples {
                            self.state = FlashThermalState::Nominal;
                            self.clear_streak = 0;
                            self.warn_streak = 0;
                        }
                    } else {
                        self.clear_streak = 0;
                    }
                }
            }
            FlashThermalState::Nominal | FlashThermalState::SensorFault => {
                self.clear_streak = 0;
                if temp >= p.crit_c {
                    self.crit_streak = self.crit_streak.saturating_add(1);
                    self.warn_streak = self.warn_streak.saturating_add(1);
                    if self.crit_streak >= p.assert_samples {
                        self.state = FlashThermalState::Critical;
                        self.crit_streak = 0;
                        self.warn_streak = 0;
                    }
                } else if temp >= p.warn_c {
                    self.crit_streak = 0;
                    self.warn_streak = self.warn_streak.saturating_add(1);
                    if self.warn_streak >= p.assert_samples {
                        self.state = FlashThermalState::Warning;
                        self.warn_streak = 0;
                    }
                } else {
                    self.crit_streak = 0;
                    self.warn_streak = 0;
                    self.state = FlashThermalState::Nominal;
                }
            }
        }
        self.update_action_latches(Some(temp));
        self.state
    }
}

/* ------------------------------------------------------------------------- */
/* Pre-flash sequencer + B2 dual-LED AWB prior                                */
/* ------------------------------------------------------------------------- */

/// Colour gains interpolated from B2 `chromatix-v5/derived/gc13a0.json`
/// `awb.colourGains` (the `MWBGainV1` (R, 1.0, B) table, `ct` 2000..10000 K).
///
/// The rear main camera uses these for grey-world/bayes AWB; a dual-LED pre-flash that
/// lands on a known CCT lets the AWB start from the matching colour-gain point instead
/// of converging from the ambient prior. Values are copied verbatim from B2's derived
/// JSON (`camera-y700/chromatix-v5/derived/summary.json`), rounded to the YAML precision.
pub const B2_AWB_COLOUR_GAINS: &[(u16, f64, f64)] = &[
    (2000, 0.788_648, 3.994_674),
    (2300, 0.988_449, 2.967_481),
    (2850, 1.196_923, 2.521_687),
    (3800, 1.737_699, 2.156_984),
    (4100, 1.799_657, 2.139_998),
    (4500, 1.866_197, 2.123_277),
    (5000, 1.911_786, 1.803_117),
    (6500, 2.181_056, 1.464_883),
    (7500, 2.270_809, 1.406_670),
    (10000, 4.054_516, 0.913_193),
];

/// B2 AWB colour-gain prior interpolated at a lamp colour temperature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AwbFlashPrior {
    pub cct_k: u16,
    pub r_gain: f64,
    pub g_gain: f64,
    pub b_gain: f64,
    /// Warm-LED share of the mixed lamp at this CCT (0..=1), for HAL/AWB logging.
    pub warm_fraction: f64,
}

/// Interpolate the B2 `MWBGainV1` (R, B) table in mired space at `cct_k`.
///
/// Clamped to the table ends (2000 K .. 10000 K): below 2000 K returns the 2000 K point,
/// above 10000 K the 10000 K point. Green is pinned to 1.0 as in the B2 table.
pub fn b2_awb_prior_for_cct(cct_k: u16) -> AwbFlashPrior {
    let cct = cct_k.clamp(MIN_CCT_K, MAX_CCT_K) as f64;
    let m = mired(cct);
    let table = B2_AWB_COLOUR_GAINS;
    // The table is sorted by ascending Kelvin, i.e. *descending* mired: the first row
    // (2000 K, 500 mired) has the largest mired and the last row (10000 K, 100 mired)
    // the smallest.
    let m_low_k = mired(table[0].0 as f64);
    let m_high_k = mired(table[table.len() - 1].0 as f64);
    let (r, b) = if m >= m_low_k {
        (table[0].1, table[0].2)
    } else if m <= m_high_k {
        let last = table[table.len() - 1];
        (last.1, last.2)
    } else {
        let mut out = (table[0].1, table[0].2);
        for w in table.windows(2) {
            let (a, b) = (w[0], w[1]);
            let ma = mired(a.0 as f64); // larger mired (lower Kelvin)
            let mb = mired(b.0 as f64); // smaller mired (higher Kelvin)
            if m <= ma && m >= mb {
                let lam = ((m - ma) / (mb - ma)).clamp(0.0, 1.0);
                out = (a.1 + (b.1 - a.1) * lam, a.2 + (b.2 - a.2) * lam);
                break;
            }
        }
        out
    };
    AwbFlashPrior {
        cct_k,
        r_gain: r,
        g_gain: 1.0,
        b_gain: b,
        warm_fraction: warm_fraction(cct_k),
    }
}

/// Requested pre-flash shape. Defaults: 150 ms pre-flash at full level, 60 ms main pulse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreflashRequest {
    /// Pre-flash (metering pulse) duration in ms; clamped to `1..=MAX_PREFLASH_MS`.
    pub preflash_ms: u32,
    /// Main capture pulse duration in ms; clamped to `0..=MAX_MAINFLASH_MS` (0 = no main).
    pub main_ms: u32,
    pub cct_k: u16,
    pub level_pct: u8,
    /// Main pulse level percentage (`None` = same as `level_pct`).
    pub main_level_pct: Option<u8>,
}

/// Longest accepted pre-flash / main pulses: a stuck caller must never leave the LED on.
pub const MAX_PREFLASH_MS: u32 = 300;
pub const MAX_MAINFLASH_MS: u32 = 200;

impl Default for PreflashRequest {
    fn default() -> Self {
        Self {
            preflash_ms: 150,
            main_ms: 60,
            cct_k: DEFAULT_CCT_K,
            level_pct: 100,
            main_level_pct: Some(100),
        }
    }
}

/// Pre-flash phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflashPhase {
    Idle,
    Preflash,
    Main,
    /// Lamp off, waiting for `cooldown_ms` before the flash hardware may be re-armed.
    Cooldown,
}

impl PreflashPhase {
    /// Stable lowercase label used in the IPC status payload.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Preflash => "preflash",
            Self::Main => "main",
            Self::Cooldown => "cooldown",
        }
    }
}

/// Snapshot of the sequencer used for IPC status + LED saver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreflashSnapshot {
    pub phase: PreflashPhase,
    pub active: bool,
    pub cct_k: u16,
    pub cool: u8,
    pub warm: u8,
    /// Milliseconds remaining in the current phase (0 when idle).
    pub remaining_ms: u32,
}

impl Default for PreflashSnapshot {
    fn default() -> Self {
        Self {
            phase: PreflashPhase::Idle,
            active: false,
            cct_k: DEFAULT_CCT_K,
            cool: 0,
            warm: 0,
            remaining_ms: 0,
        }
    }
}

/// Pure pre-flash / main-flash timing state machine.
///
/// Caller supplies a monotonic millisecond clock (`now_ms`); the state machine never
/// sleeps or spawns threads. `tick(now_ms)` returns the desired LED duty: the caller
/// only touches sysfs when the returned duty differs from the last applied one.
#[derive(Debug, Clone)]
pub struct PreflashSequencer {
    phase: PreflashPhase,
    /// Pre-flash deadline on the caller's monotonic clock.
    pre_deadline_ms: u64,
    /// Main-flash deadline (pre-flash end + main duration).
    main_deadline_ms: u64,
    /// End of the post-main cooldown (lamp must stay off until then).
    cooldown_until_ms: u64,
    /// Main pulse duration armed by `start` (0 = no main pulse).
    main_ms: u32,
    cct_k: u16,
    level_pct: u8,
    main_level_pct: u8,
    cooldown_ms: u32,
    remaining_ms: u32,
}

impl Default for PreflashSequencer {
    fn default() -> Self {
        Self::new(80)
    }
}

impl PreflashSequencer {
    pub fn new(cooldown_ms: u32) -> Self {
        Self {
            phase: PreflashPhase::Idle,
            pre_deadline_ms: 0,
            main_deadline_ms: 0,
            cooldown_until_ms: 0,
            main_ms: 0,
            cct_k: DEFAULT_CCT_K,
            level_pct: 0,
            main_level_pct: 0,
            cooldown_ms,
            remaining_ms: 0,
        }
    }

    pub fn phase(&self) -> PreflashPhase {
        self.phase
    }

    pub fn is_active(&self) -> bool {
        matches!(self.phase, PreflashPhase::Preflash | PreflashPhase::Main)
    }

    /// True when a new `start` would be accepted right now (idle or cooldown expired).
    pub fn ready(&self) -> bool {
        matches!(self.phase, PreflashPhase::Idle | PreflashPhase::Cooldown)
    }

    /// Milliseconds remaining in the current phase as of the last `tick`/`start`
    /// (0 when idle).
    pub fn remaining_ms(&self) -> u32 {
        self.remaining_ms
    }

    /// Arm the sequence at `now_ms`; returns the duty that should be applied immediately.
    /// Refuses to re-arm while a pulse is still running (`Busy`) or when both durations
    /// are zero (`Empty`). Durations are clamped to `MAX_PREFLASH_MS` / `MAX_MAINFLASH_MS`.
    pub fn start(
        &mut self,
        now_ms: u64,
        req: &PreflashRequest,
        cap_pct: u8,
    ) -> Result<LedDuty, PreflashError> {
        if self.is_active() {
            return Err(PreflashError::Busy);
        }
        let pre_ms = req.preflash_ms.min(MAX_PREFLASH_MS);
        let main_ms = req.main_ms.min(MAX_MAINFLASH_MS);
        if pre_ms == 0 && main_ms == 0 {
            return Err(PreflashError::Empty);
        }
        self.cct_k = req.cct_k.clamp(MIN_CCT_K, MAX_CCT_K);
        self.level_pct = req.level_pct;
        self.main_level_pct = req.main_level_pct.unwrap_or(req.level_pct);
        self.main_ms = main_ms;
        self.pre_deadline_ms = now_ms.saturating_add(u64::from(pre_ms));
        self.main_deadline_ms = self.pre_deadline_ms.saturating_add(u64::from(main_ms));
        if pre_ms > 0 {
            self.phase = PreflashPhase::Preflash;
            self.remaining_ms = pre_ms;
            Ok(mix_leds(self.level_pct, self.cct_k, cap_pct))
        } else {
            self.phase = PreflashPhase::Main;
            self.remaining_ms = main_ms;
            Ok(mix_leds(self.main_level_pct, self.cct_k, cap_pct))
        }
    }

    /// Advance to `now_ms` (with the current thermal cap) and return the desired duty.
    ///
    /// Pure: never sleeps. The caller compares with the previously applied duty and only
    /// writes sysfs on change; the next tick after `remaining_ms` expires drops to zero.
    pub fn tick(&mut self, now_ms: u64, cap_pct: u8) -> LedDuty {
        match self.phase {
            PreflashPhase::Idle => {
                self.remaining_ms = 0;
                LedDuty::OFF
            }
            PreflashPhase::Preflash => {
                if now_ms < self.pre_deadline_ms {
                    self.remaining_ms =
                        (self.pre_deadline_ms - now_ms).min(u64::from(u32::MAX)) as u32;
                    mix_leds(self.level_pct, self.cct_k, cap_pct)
                } else {
                    self.advance_to_main_or_finish(now_ms, cap_pct)
                }
            }
            PreflashPhase::Main => {
                if now_ms < self.main_deadline_ms {
                    self.remaining_ms =
                        (self.main_deadline_ms - now_ms).min(u64::from(u32::MAX)) as u32;
                    mix_leds(self.main_level_pct, self.cct_k, cap_pct)
                } else {
                    self.finish(now_ms);
                    LedDuty::OFF
                }
            }
            PreflashPhase::Cooldown => {
                if now_ms >= self.cooldown_until_ms {
                    self.phase = PreflashPhase::Idle;
                    self.remaining_ms = 0;
                } else {
                    self.remaining_ms =
                        (self.cooldown_until_ms - now_ms).min(u64::from(u32::MAX)) as u32;
                }
                LedDuty::OFF
            }
        }
    }

    /// Pre-flash elapsed: emit (or skip) the main pulse.
    fn advance_to_main_or_finish(&mut self, now_ms: u64, cap_pct: u8) -> LedDuty {
        if self.main_ms > 0 && now_ms < self.main_deadline_ms {
            self.phase = PreflashPhase::Main;
            self.remaining_ms = (self.main_deadline_ms - now_ms).min(u64::from(u32::MAX)) as u32;
            mix_leds(self.main_level_pct, self.cct_k, cap_pct)
        } else {
            self.finish(now_ms);
            LedDuty::OFF
        }
    }

    fn finish(&mut self, now_ms: u64) {
        self.remaining_ms = 0;
        if self.cooldown_ms > 0 {
            self.phase = PreflashPhase::Cooldown;
            self.cooldown_until_ms = now_ms.saturating_add(u64::from(self.cooldown_ms));
        } else {
            self.phase = PreflashPhase::Idle;
        }
    }

    /// Cancel immediately: lamp off, next `start` allowed at once.
    pub fn cancel(&mut self) {
        self.phase = PreflashPhase::Idle;
        self.pre_deadline_ms = 0;
        self.main_deadline_ms = 0;
        self.cooldown_until_ms = 0;
        self.main_ms = 0;
        self.remaining_ms = 0;
    }

    pub fn snapshot(&self, cool: u8, warm: u8) -> PreflashSnapshot {
        PreflashSnapshot {
            phase: self.phase,
            active: self.is_active(),
            cct_k: self.cct_k,
            cool,
            warm,
            remaining_ms: self.remaining_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflashError {
    Busy,
    Empty,
}

impl std::fmt::Display for PreflashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(f, "pre-flash already in progress"),
            Self::Empty => write!(f, "pre-flash request has zero duration"),
        }
    }
}

/// Duration of a pulse derived from the request (`preflash_ms` or `main_ms`).
pub fn pulse_duration(preflash_ms: u32, main_ms: u32) -> Duration {
    Duration::from_millis(u64::from(preflash_ms.min(MAX_PREFLASH_MS)))
        .saturating_add(Duration::from_millis(u64::from(main_ms.min(MAX_MAINFLASH_MS))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn mired_and_warm_fraction_endpoints_and_monotonic() {
        approx(mired(5000.0), 200.0);
        approx(mired(2000.0), 500.0);
        // Below the warm LED white point -> pure warm; above the cool one -> pure cool.
        approx(warm_fraction(1500), 1.0);
        approx(warm_fraction(2900), 1.0);
        approx(warm_fraction(6500), 0.0);
        approx(warm_fraction(10000), 0.0);
        // Mired midpoint of the two LED white points is 249.34 mired = 4011 K -> 50 % warm.
        let mid_k = (1_000_000.0 / ((mired(COOL_LED_CCT_K) + mired(WARM_LED_CCT_K)) / 2.0)).round();
        assert!((warm_fraction(mid_k as u16) - 0.5).abs() < 1e-3);
        assert!((warm_fraction(5000) - 0.256).abs() < 0.02);
        // Monotonic: higher CCT never increases warm share.
        let mut prev = 1.0;
        for k in (MIN_CCT_K..=MAX_CCT_K).step_by(100) {
            let t = warm_fraction(k);
            assert!((0.0..=1.0).contains(&t));
            assert!(t <= prev + 1e-12, "warm fraction rose at {k} K");
            prev = t;
        }
    }

    #[test]
    fn mix_leds_endpoints_cap_and_invariants() {
        assert_eq!(mix_leds(0, 5000, 100), LedDuty::OFF);
        assert_eq!(mix_leds(100, 5000, 0), LedDuty::OFF);
        assert_eq!(mix_leds(50, 5000, 0), LedDuty::OFF);

        // Extreme CCTs are single-LED at full level.
        let cool_only = mix_leds(100, 6500, 100);
        assert_eq!((cool_only.cool, cool_only.warm), (255, 0));
        let warm_only = mix_leds(100, 2900, 100);
        assert_eq!((warm_only.cool, warm_only.warm), (0, 255));

        // Mid CCT uses both LEDs and preserves total drive.
        let mixed = mix_leds(100, 4000, 100);
        assert!(mixed.cool > 100 && mixed.warm > 100);
        assert_eq!(mixed.cool as u32 + mixed.warm as u32, 255);

        // Thermal derate halves total drive (rounding +/-1).
        let derated = mix_leds(100, 4000, 50);
        let sum = derated.cool as i32 + derated.warm as i32;
        assert!((sum - 128).abs() <= 1, "derated sum {sum}");

        // A non-zero request never rounds down to an all-off duty pair.
        let dim = mix_leds(1, 6500, 100);
        assert!(dim.cool >= 1 && dim.warm == 0);
        let dim_mid = mix_leds(1, 4000, 100);
        assert!(!dim_mid.is_off());

        // Cool duty increases and warm duty decreases with CCT.
        let mut prev = mix_leds(100, MIN_CCT_K, 100);
        for k in (MIN_CCT_K..=MAX_CCT_K).step_by(100) {
            let d = mix_leds(100, k, 100);
            assert!(d.cool >= prev.cool, "cool fell at {k} K");
            assert!(d.warm <= prev.warm, "warm rose at {k} K");
            assert!(d.cool as u32 + d.warm as u32 <= 255);
            prev = d;
        }
    }

    #[test]
    fn effective_level_applies_cap_rounding() {
        assert_eq!(effective_level_pct(100, 100), 100);
        assert_eq!(effective_level_pct(100, 50), 50);
        assert_eq!(effective_level_pct(100, 0), 0);
        assert_eq!(effective_level_pct(0, 100), 0);
        assert_eq!(effective_level_pct(80, 50), 40);
        assert_eq!(effective_level_pct(250, 250), 100);
        assert_eq!(effective_level_pct(1, 50), 1);
    }

    #[test]
    fn mixed_led_recompute_tracks_cap_and_cct() {
        let mut m = MixedLed {
            level_pct: 100,
            cct_k: 5000,
            cap_pct: 100,
            ..Default::default()
        };
        m.recompute();
        assert!(m.is_lit());
        assert_eq!(m.effective_level_pct, 100);
        let full = (m.cool, m.warm);

        // Warning cap 50 halves the drive and keeps the ratio.
        let mut warn = m;
        warn.cap_pct = 50;
        warn.recompute();
        let warn_sum = warn.cool as u32 + warn.warm as u32;
        assert!((warn_sum as i32 - 128).abs() <= 1, "warn sum {warn_sum}");
        assert!(warn.warm > 0 && warn.cool > 0);

        // Critical cap 0 forces both LEDs off while remembering the request.
        let mut crit = m;
        crit.cap_pct = 0;
        crit.recompute();
        assert_eq!((crit.cool, crit.warm), (0, 0));
        assert_eq!(crit.level_pct, 100);
        assert_eq!(crit.effective_level_pct, 0);
        assert!(!crit.is_lit());

        // Recovery restores exactly the original duty.
        crit.cap_pct = 100;
        crit.recompute();
        assert_eq!((crit.cool, crit.warm), full);
    }

    #[test]
    fn thermal_guard_trips_derates_and_recovers_with_hysteresis() {
        let mut g = FlashThermalGuard::default();
        assert_eq!(g.state(), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 100);

        // Below warn: stays nominal.
        assert_eq!(g.observe(Some(44.9)), FlashThermalState::Nominal);
        // `assert_samples = 2`: one hot read is not enough.
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Nominal);
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Warning);
        assert_eq!(g.cap_pct(), 50);

        // Single read below warn_clear (41) does not release the latch (clear_samples = 3).
        assert_eq!(g.observe(Some(40.5)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(40.5)), FlashThermalState::Warning);
        // Intervening warm read resets the clear streak.
        assert_eq!(g.observe(Some(43.0)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(40.5)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(40.5)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(40.5)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 100);

        // Escalate straight to Critical from Nominal after 2 hot reads.
        assert_eq!(g.observe(Some(56.0)), FlashThermalState::Nominal);
        assert_eq!(g.observe(Some(56.0)), FlashThermalState::Critical);
        assert_eq!(g.cap_pct(), 0);
        // Critical only releases after 3 consecutive reads <= crit_clear (50). 51 C resets
        // the streak, then 50/50 keeps Critical and the 3rd 50.0 C read falls back to
        // Warning (50 >= warn_c 45), never straight to Nominal.
        assert_eq!(g.observe(Some(51.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(50.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(50.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(51.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(50.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(50.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(50.0)), FlashThermalState::Warning);
        assert_eq!(g.cap_pct(), 50);
        // Warning releases to Nominal after 3 reads <= warn_clear (41).
        assert_eq!(g.observe(Some(41.0)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(41.0)), FlashThermalState::Warning);
        assert_eq!(g.observe(Some(41.0)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 100);
        // 46 C (>= warn_c) during Critical clear lands in Warning, not Nominal.
        assert_eq!(g.observe(Some(56.0)), FlashThermalState::Nominal);
        assert_eq!(g.observe(Some(56.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Critical);
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Warning);
        assert_eq!(g.cap_pct(), 50);
    }

    #[test]
    fn thermal_guard_fault_fails_safe_and_recovers() {
        let mut g = FlashThermalGuard::default();
        // 3 invalid reads hold Nominal; the 4th flags SensorFault (cap 50, fails safe).
        for _ in 0..3 {
            assert_eq!(g.observe(None), FlashThermalState::Nominal);
        }
        assert_eq!(g.observe(None), FlashThermalState::SensorFault);
        assert_eq!(g.cap_pct(), 50);
        // Out-of-range values are treated as invalid too.
        assert_eq!(g.observe(Some(f64::NAN)), FlashThermalState::SensorFault);
        assert_eq!(g.observe(Some(-100.0)), FlashThermalState::SensorFault);
        // The fault latch is not sticky: the next valid cool reading re-evaluates to Nominal.
        assert_eq!(g.observe(Some(26.1)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 100);
    }

    #[test]
    fn thermal_guard_critical_cap_survives_sensor_fault_and_hot_recovery() {
        let mut g = FlashThermalGuard::default();
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Nominal);
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Critical);
        assert_eq!(g.cap_pct(), 0);
        for _ in 0..FLASH_POLICY.fault_samples {
            g.observe(None);
        }
        // SensorFault must not rebound the torch cap from 0 to 50.
        assert_eq!(g.state(), FlashThermalState::SensorFault);
        assert_eq!(g.cap_pct(), 0);
        // First valid hot sample re-evaluates state from Nominal but keeps the latched cap.
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 0);
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Critical);
        assert_eq!(g.cap_pct(), 0);
        // Sustained cooling releases it: 3 reads <= crit_clear (50) fall to Nominal and
        // clear both latches, restoring full cap.
        for _ in 0..2 {
            assert_eq!(g.observe(Some(40.0)), FlashThermalState::Critical);
            assert_eq!(g.cap_pct(), 0);
        }
        assert_eq!(g.observe(Some(40.0)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 100);
    }

    #[test]
    fn thermal_guard_warning_cap_survives_sensor_fault_and_hot_recovery() {
        let mut g = FlashThermalGuard::default();
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Nominal);
        assert_eq!(g.observe(Some(46.0)), FlashThermalState::Warning);
        assert_eq!(g.cap_pct(), 50);
        for _ in 0..FLASH_POLICY.fault_samples {
            g.observe(None);
        }
        assert_eq!(g.cap_pct(), 50);
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Nominal);
        assert_eq!(g.cap_pct(), 50);
        assert_eq!(g.observe(Some(60.0)), FlashThermalState::Critical);
        assert_eq!(g.cap_pct(), 0);
    }

    #[test]
    fn thermal_state_labels_match_c7_json() {
        assert_eq!(FlashThermalState::Nominal.as_str(), "nominal");
        assert_eq!(FlashThermalState::Warning.as_str(), "warning");
        assert_eq!(FlashThermalState::Critical.as_str(), "critical");
        assert_eq!(FlashThermalState::SensorFault.as_str(), "sensor_fault");
        // C7 FLASH_POLICY values are mirrored verbatim.
        assert_eq!(FLASH_POLICY.warn_c, 45.0);
        assert_eq!(FLASH_POLICY.warn_clear_c, 41.0);
        assert_eq!(FLASH_POLICY.crit_c, 55.0);
        assert_eq!(FLASH_POLICY.crit_clear_c, 50.0);
        assert_eq!(FLASH_POLICY.assert_samples, 2);
        assert_eq!(FLASH_POLICY.clear_samples, 3);
        assert_eq!(FLASH_POLICY.fault_samples, 4);
    }

    #[test]
    fn parse_iio_temp_millidegrees() {
        approx(parse_iio_temp_c("26100\n").unwrap(), 26.1);
        approx(parse_iio_temp_c("-5250").unwrap(), -5.3);
        assert_eq!(parse_iio_temp_c("not-a-number"), None);
        assert_eq!(parse_iio_temp_c("999999"), None);
        assert_eq!(parse_iio_temp_c(""), None);
    }

    #[test]
    fn preflash_sequence_runs_pre_main_then_cooldown() {
        let mut seq = PreflashSequencer::new(80);
        assert_eq!(seq.phase(), PreflashPhase::Idle);
        let req = PreflashRequest {
            preflash_ms: 100,
            main_ms: 40,
            cct_k: 4500,
            level_pct: 80,
            main_level_pct: Some(100),
        };
        let duty = seq.start(1000, &req, 100).unwrap();
        assert_eq!(seq.phase(), PreflashPhase::Preflash);
        assert_eq!(duty, mix_leds(80, 4500, 100));
        // Still in pre-flash 50 ms later; remaining tracks the deadline.
        assert_eq!(seq.tick(1050, 100), mix_leds(80, 4500, 100));
        assert_eq!(seq.snapshot(duty.cool, duty.warm).remaining_ms, 50);

        // Re-arming while active is refused.
        assert_eq!(seq.start(1050, &req, 100), Err(PreflashError::Busy));

        // Pre-flash expired at 1100 -> main pulse at the requested 100 % level.
        let main_duty = mix_leds(100, 4500, 100);
        assert_eq!(seq.tick(1100, 100), main_duty);
        assert_eq!(seq.phase(), PreflashPhase::Main);
        assert_eq!(seq.tick(1139, 100), main_duty);

        // Main expired at 1140 -> lamp off, cooldown until 1220.
        assert_eq!(seq.tick(1140, 100), LedDuty::OFF);
        assert_eq!(seq.phase(), PreflashPhase::Cooldown);
        assert!(seq.ready());
        assert_eq!(seq.tick(1219, 100), LedDuty::OFF);
        assert_eq!(seq.phase(), PreflashPhase::Cooldown);
        assert_eq!(seq.tick(1220, 100), LedDuty::OFF);
        assert_eq!(seq.phase(), PreflashPhase::Idle);

        // Idle ticks stay off with zero remaining time.
        let snap = seq.snapshot(0, 0);
        assert!(!snap.active);
        assert_eq!(snap.remaining_ms, 0);
    }

    #[test]
    fn preflash_thermal_cap_and_main_override_apply_each_tick() {
        let mut seq = PreflashSequencer::new(0);
        let req = PreflashRequest {
            preflash_ms: 100,
            main_ms: 100,
            cct_k: 3000,
            level_pct: 100,
            main_level_pct: Some(60),
        };
        let _ = seq.start(0, &req, 100).unwrap();
        // Thermal Warning (cap 50) halves the pre-flash duty immediately.
        assert_eq!(seq.tick(10, 50), mix_leds(100, 3000, 50));
        // Pre-flash expired -> main at 60 % * cap 50 = 30 %.
        assert_eq!(seq.tick(100, 50), mix_leds(60, 3000, 50));
        // Thermal Critical (cap 0) forces the main pulse off without ending the sequence.
        assert_eq!(seq.tick(150, 0), LedDuty::OFF);
        assert_eq!(seq.phase(), PreflashPhase::Main);
        // Cooldown 0 -> idle once the main deadline passes.
        assert_eq!(seq.tick(200, 100), LedDuty::OFF);
        assert_eq!(seq.phase(), PreflashPhase::Idle);
    }

    #[test]
    fn preflash_clamps_durations_handles_zero_and_cancel() {
        let mut seq = PreflashSequencer::new(0);
        // Empty request is rejected.
        let empty = PreflashRequest {
            preflash_ms: 0,
            main_ms: 0,
            ..Default::default()
        };
        assert_eq!(seq.start(0, &empty, 100), Err(PreflashError::Empty));
        assert_eq!(seq.phase(), PreflashPhase::Idle);

        // Main-only request skips the pre-flash phase.
        let main_only = PreflashRequest {
            preflash_ms: 0,
            main_ms: 25,
            cct_k: 5000,
            level_pct: 100,
            main_level_pct: None,
        };
        let duty = seq.start(500, &main_only, 100).unwrap();
        assert_eq!(seq.phase(), PreflashPhase::Main);
        assert_eq!(duty, mix_leds(100, 5000, 100));
        assert_eq!(seq.tick(525, 100), LedDuty::OFF);

        // Huge durations are clamped so a buggy caller cannot leave the lamp on.
        let huge = PreflashRequest {
            preflash_ms: 60_000,
            main_ms: 60_000,
            cct_k: 4000,
            level_pct: 50,
            main_level_pct: Some(50),
        };
        let _ = seq.start(0, &huge, 100).unwrap();
        // Clamped pre-flash 300 ms: still lit just before, moves to main at exactly 300.
        assert!(!seq.tick(299, 100).is_off());
        assert!(!seq.tick(300, 100).is_off());
        assert_eq!(seq.phase(), PreflashPhase::Main);
        // Clamped main 200 ms: off by 500 ms.
        assert!(!seq.tick(499, 100).is_off());
        assert_eq!(seq.tick(500, 100), LedDuty::OFF);

        // Cancel drops everything immediately and allows re-arm.
        let _ = seq.start(1000, &huge, 100).unwrap();
        assert!(seq.is_active());
        seq.cancel();
        assert!(!seq.is_active());
        assert_eq!(seq.phase(), PreflashPhase::Idle);
        assert!(seq.start(1001, &huge, 100).is_ok());
        // A single huge jump past both deadlines ends off / idle (no missed-pulse hazard).
        let mut seq2 = PreflashSequencer::new(0);
        let _ = seq2.start(0, &huge, 100).unwrap();
        assert_eq!(seq2.tick(1_000_000, 100), LedDuty::OFF);
        assert_eq!(seq2.phase(), PreflashPhase::Idle);
    }

    #[test]
    fn preflash_snapshot_reports_active_and_remaining() {
        let mut seq = PreflashSequencer::new(0);
        let req = PreflashRequest {
            preflash_ms: 150,
            main_ms: 0,
            cct_k: 5000,
            level_pct: 100,
            main_level_pct: None,
        };
        let duty = seq.start(200, &req, 100).unwrap();
        let snap = seq.snapshot(duty.cool, duty.warm);
        assert!(snap.active);
        assert_eq!(snap.phase, PreflashPhase::Preflash);
        assert_eq!(snap.cct_k, 5000);
        assert_eq!((snap.cool, snap.warm), (duty.cool, duty.warm));
        assert_eq!(snap.remaining_ms, 150);
    }

    #[test]
    fn b2_awb_prior_matches_derived_table_and_interpolates_in_mired() {
        // Exact table points (B2 gc13a0 MWBGainV1 rounded to YAML precision).
        let p = b2_awb_prior_for_cct(5000);
        approx(p.r_gain, 1.911_786);
        approx(p.b_gain, 1.803_117);
        approx(p.g_gain, 1.0);
        assert_eq!(p.cct_k, 5000);
        approx(p.warm_fraction, warm_fraction(5000));

        let low = b2_awb_prior_for_cct(2000);
        approx(low.r_gain, 0.788_648);
        approx(low.b_gain, 3.994_674);

        // Clamping below the table end (1500 K clamps into MIN_CCT_K..; mired above the
        // 2000 K row returns the 2000 K gains) and the exact 10000 K row.
        approx(
            b2_awb_prior_for_cct(1500).r_gain,
            b2_awb_prior_for_cct(2000).r_gain,
        );
        let high = b2_awb_prior_for_cct(10000);
        approx(high.r_gain, 4.054_516);
        approx(high.b_gain, 0.913_193);
        // 9000 K interpolates between 7500 K and 10000 K.
        let p7500 = b2_awb_prior_for_cct(7500);
        let p9000 = b2_awb_prior_for_cct(9000);
        assert!(p9000.b_gain < p7500.b_gain && p9000.b_gain > high.b_gain);
        assert!(p9000.r_gain > p7500.r_gain && p9000.r_gain < high.r_gain);

        // Linear in mired between 5000 K (200 mired) and 6500 K (~153.85 mired):
        // at 5846 K (171 mired, lambda 0.5) gains are the midpoint.
        let mid = b2_awb_prior_for_cct(5846);
        let lam = (mired(5846.0) - 200.0) / (mired(6500.0) - 200.0);
        approx(mid.r_gain, 1.911_786 + (2.181_056 - 1.911_786) * lam);
        approx(mid.b_gain, 1.803_117 + (1.464_883 - 1.803_117) * lam);

        // Warm (blue) gain falls and red gain rises monotonically across 4500..7500 K.
        let mut prev = b2_awb_prior_for_cct(4500);
        for k in (4500..=7500).step_by(50) {
            let p = b2_awb_prior_for_cct(k);
            assert!(p.b_gain <= prev.b_gain + 1e-9, "b gain rose at {k}");
            assert!(p.r_gain >= prev.r_gain - 1e-9, "r gain fell at {k}");
            prev = p;
        }
    }

    #[test]
    fn pulse_duration_clamps_and_sums_phases() {
        assert_eq!(
            pulse_duration(150, 60),
            Duration::from_millis(210)
        );
        assert_eq!(
            pulse_duration(60_000, 60_000),
            Duration::from_millis(u64::from(MAX_PREFLASH_MS + MAX_MAINFLASH_MS))
        );
        assert_eq!(pulse_duration(0, 0), Duration::from_millis(0));
    }
}
