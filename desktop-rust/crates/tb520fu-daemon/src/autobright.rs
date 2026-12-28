// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::power_key::is_panel_on;
use crate::sync_util::lock_unpoison;

const BL_DIR: &str = "/sys/class/backlight/ktz8866-backlight";
const HBM_PATH: &str = "/sys/class/backlight/ktz8866-backlight/hbm";
const MAX_HBM_PATH: &str = "/sys/class/backlight/ktz8866-backlight/max_hbm";
const BAT_TEMP_PATH: &str = "/sys/class/power_supply/qcom-battmgr-bat/temp";
const CONF_PATH: &str = "/var/lib/tb520fu/autobright.json";
const HBM_BUDGET_PATH: &str = "/var/lib/tb520fu/hbm-budget.json";

/// KTZ8866 full-scale LED current ratios (`0x9d` = 20.4 mA ~650 nit, `0xcd` = 25.2 mA ~803 nit,
/// `0xed` = 28.4 mA ~905 nit) from Lenovo Android DT `hbm-levels = <0x9d 0xcd 0xed>`.
pub const HBM_GAINS: [f64; 3] = [1.0, 25.2 / 20.4, 28.4 / 20.4];
const HBM_WINDOW_S: f64 = 1800.0;
const HBM_BUDGET_S: f64 = 300.0;
const HBM_STEP1_FLOOR_S: f64 = 18.0;
const HBM_REENTER_FLOOR_S: f64 = 30.0;
const HBM_KEEPALIVE_S: f64 = 60.0;
const HBM_MANUAL_MAX_S: f64 = 300.0;

/// Calibrated 1:1 against TB520FU factory ZUI 18.5 `mBrightnessLevelsLux` -> `mBrightnessLevelsNits`
/// divided by KTZ8866's linear `650 nit` (`0x9d` = 20.4 mA) full-scale range, interpolated over
/// `log10(lux + 1)`. Eliminates the ~2.3x indoor over-brightness (`~230 nits` vs `~98 nits` at
/// `100 lux`, `+1.15 W` LED waste) caused by the earlier non-linear Y700 curve.
const CURVE: [(f64, f64); 10] = [
    (0.0, 0.015),
    (5.0, 0.025),
    (15.0, 0.046),
    (40.0, 0.108),
    (100.0, 0.150),
    (180.0, 0.185),
    (400.0, 0.231),
    (1000.0, 0.323),
    (2000.0, 0.523),
    (5000.0, 1.000),
];
const BAND: f64 = 0.25;
const BRIGHTEN_S: f64 = 1.5;
const DARKEN_S: f64 = 4.0;
const TAU_S: f64 = 1.5;
const MIN_FRAC: f64 = 0.012;
const MIN_STEP: f64 = 0.015;
const INITIAL_SETTLE_STEP: f64 = 0.05;
const ALS_CLAIM_ZERO_SETTLE_S: f64 = 4.0;
const RAMP_STEPS: usize = 8;
const RAMP_S: f64 = 0.10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoBrightConf {
    pub enabled: bool,
    pub factor: f64,
}

impl Default for AutoBrightConf {
    fn default() -> Self {
        Self {
            enabled: true,
            factor: 1.0,
        }
    }
}

impl AutoBrightConf {
    pub fn load() -> Self {
        let mut conf: Self = fs::read_to_string(CONF_PATH)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        conf.factor = clamp_factor(conf.factor);
        conf
    }

    pub fn save(&self) {
        static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = Path::new(CONF_PATH);
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return;
        }
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = PathBuf::from(format!("{CONF_PATH}.tmp.{}.{seq}", std::process::id()));
            if fs::write(&tmp, s).is_ok() && fs::rename(&tmp, p).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

pub fn curve(lux: f64) -> f64 {
    if !lux.is_finite() {
        return CURVE[0].1;
    }
    let x = (lux.max(0.0) + 1.0).log10();
    let pts = CURVE.map(|(l, f)| ((l + 1.0).log10(), f));
    if x <= pts[0].0 {
        return pts[0].1;
    }
    for w in pts.windows(2) {
        let ((x0, f0), (x1, f1)) = (w[0], w[1]);
        if x <= x1 {
            return f0 + (f1 - f0) * (x - x0) / (x1 - x0);
        }
    }
    pts[pts.len() - 1].1
}

#[inline]
fn clamp_factor(f: f64) -> f64 {
    if f.is_finite() {
        f.clamp(0.25, 8.0)
    } else {
        1.0
    }
}

pub fn read_max_brightness() -> i64 {
    fs::read_to_string(format!("{BL_DIR}/max_brightness"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&m| m > 0)
        .unwrap_or(2047)
}

fn sysfs_read_brightness() -> Option<i64> {
    fs::read_to_string(format!("{BL_DIR}/brightness"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn sysfs_write_brightness(raw: i64) {
    let _ = fs::write(format!("{BL_DIR}/brightness"), format!("{raw}\n"));
}

/// Panel EDR (HDR headroom requested by niri): while active, the backlight runs at the level
/// niri asks for and the user's brightness is kept here instead of in sysfs. The slider and
/// auto-brightness keep working on `user_raw` through [`read_brightness`]/[`write_brightness`];
/// niri dims SDR content by `user / backlight` so the desktop looks unchanged.
struct EdrOverride {
    user_raw: i64,
    last_req: Instant,
    owner_id: u64,
}

static EDR: Mutex<Option<EdrOverride>> = Mutex::new(None);
static EDR_WAKE: OnceLock<Arc<Notify>> = OnceLock::new();

pub fn register_edr_wake(wake: Arc<Notify>) {
    let _ = EDR_WAKE.set(wake);
}

fn notify_edr_wake() {
    if let Some(w) = EDR_WAKE.get() {
        w.notify_one();
    }
}

/// Restore the user's brightness if niri stops refreshing its request (crash, hang).
const EDR_WATCHDOG: Duration = Duration::from_millis(2500);

/// The user's brightness (not the EDR backlight level while EDR is active).
pub fn read_brightness() -> Option<i64> {
    if let Some(o) = lock_unpoison(&EDR).as_ref() {
        return Some(o.user_raw);
    }
    sysfs_read_brightness()
}

/// Sets the user's brightness (deferred until EDR ends while EDR is active).
pub fn write_brightness(val: i64) {
    let max = read_max_brightness();
    let clamped = val.clamp(1, max);
    let mut edr = lock_unpoison(&EDR);
    if let Some(o) = edr.as_mut() {
        o.user_raw = clamped;
        if sysfs_read_brightness().unwrap_or(0) < clamped {
            sysfs_write_brightness(clamped);
        }
        return;
    }
    sysfs_write_brightness(clamped);
}

/// The backlight value actually in sysfs.
pub fn read_backlight_raw() -> Option<i64> {
    sysfs_read_brightness()
}

pub fn edr_active() -> bool {
    lock_unpoison(&EDR).is_some()
}

/// True whenever panel EDR or any HBM request/output is active and requires periodic watchdog/keepalive ticks.
pub fn edr_or_hbm_active() -> bool {
    if lock_unpoison(&EDR).is_some() {
        return true;
    }
    if let Some(pol) = lock_unpoison(&HBM_POLICY).as_ref() {
        if pol.applied_level > 0
            || pol.manual_level > 0
            || pol.edr_level > 0
            || pol.als_level > 0
        {
            return true;
        }
    }
    false
}

#[inline]
pub fn hbm_gain_for_level(level: u8) -> f64 {
    HBM_GAINS.get(level as usize).copied().unwrap_or(1.0)
}

pub fn read_max_hbm() -> u8 {
    fs::read_to_string(MAX_HBM_PATH)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(2)
        .clamp(0, 2) as u8
}

fn sysfs_read_hbm() -> u8 {
    fs::read_to_string(HBM_PATH)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 2) as u8
}

fn sysfs_write_hbm(level: u8) {
    let _ = fs::write(HBM_PATH, format!("{level}\n"));
}

/// Match chassis/skin thermal zone `type` names exposed by mainline SM8650 (`*-thermal`)
/// as well as downstream Android kernels (`*-therm`) so HBM and stylus wireless-charge
/// thermal guards never go blind during 90% bypass charging.
pub(crate) fn is_skin_thermal_zone_type(ty: &str) -> bool {
    matches!(
        ty.trim(),
        "quiet-thermal"
            | "back-chg-thermal"
            | "top-chg-thermal"
            | "skin-msm-thermal"
            | "quiet-therm"
            | "back-chg-therm"
            | "top-chg-therm"
            | "skin-msm-therm"
    )
}

fn read_skin_max_temp_c() -> Option<f64> {
    let Ok(entries) = fs::read_dir("/sys/class/thermal") else {
        return None;
    };
    let mut hottest: Option<f64> = None;
    for e in entries.flatten() {
        let p = e.path();
        let Ok(ty) = fs::read_to_string(p.join("type")) else {
            continue;
        };
        if !is_skin_thermal_zone_type(&ty) {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(p.join("temp")) {
            if let Ok(mc) = raw.trim().parse::<i64>() {
                let c = (mc as f64) * 0.001;
                if (0.0..120.0).contains(&c) {
                    hottest = Some(hottest.map_or(c, |cur| cur.max(c)));
                }
            }
        }
    }
    hottest
}

/// Fail-closed thermal reading for HBM safety: takes the hottest of `battery_temp`, the
/// `/sys/class/thermal` skin zones and the `spmi-adc5-gen3` chassis probe `pm8550_quiet_therm`.
/// If ALL temperature sensors fail to read/parse, returns `99.0°C` so HBM is capped to `0`
/// instead of silently allowing 905-nit LED overdrive during an ADSP/sensor fault.
pub(crate) fn read_hbm_guard_temp_c() -> f64 {
    let bat = fs::read_to_string(BAT_TEMP_PATH)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|t10| (t10 as f64) * 0.1)
        .filter(|&c| (-20.0..120.0).contains(&c));
    let skin = read_skin_max_temp_c();
    // `pm8550_quiet_therm` IIO channel: the same NTC behind the `quiet-thermal` zone, read
    // directly so HBM never goes blind if the thermal zone fails to register.
    let quiet_iio = crate::thermal::read_iio_temp_by_label(
        Path::new(crate::thermal::IIO_ADC_DIR),
        crate::thermal::LABEL_SKIN,
    );
    let skin = match (skin, quiet_iio) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    match (bat, skin) {
        (Some(b), Some(s)) => b.max(s),
        (Some(b), None) => b,
        (None, Some(s)) => s,
        (None, None) => 99.0,
    }
}

/// HBM cap published by `tb520fu-safetyd`'s multi-probe guard (`thermal-state.json`): skin
/// `pm8550_quiet_therm` Warning caps HBM at 1, Critical disables it (0). Missing file -> 2.
pub(crate) fn safetyd_hbm_cap() -> u8 {
    crate::thermal::safetyd_hbm_cap_from(Path::new(crate::thermal::THERMAL_STATE_PATH))
}

/// Wall-clock-advancing `CLOCK_BOOTTIME` seconds (includes S3 suspend time so HBM cooldown is
/// accurately credited across sleep, and persisted budget survives daemon restarts).
fn boottime_secs() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts);
    }
    (ts.tv_sec as f64) + (ts.tv_nsec as f64) * 1e-9
}

#[derive(Serialize, Deserialize)]
struct PersistedHbmBudget {
    saved_boottime_s: f64,
    exhausted_latched: bool,
    history: Vec<(f64, f64)>,
}

fn load_hbm_policy(now_s: f64) -> HbmPolicy {
    let mut pol = HbmPolicy::new(now_s);
    if let Ok(txt) = fs::read_to_string(HBM_BUDGET_PATH) {
        if let Ok(saved) = serde_json::from_str::<PersistedHbmBudget>(&txt) {
            // Only restore entries from the same boot (saved_boottime_s <= now_s + 1s).
            if saved.saved_boottime_s <= now_s + 1.0 {
                pol.history = saved.history.into_iter().collect();
                pol.exhausted_latched = saved.exhausted_latched;
                pol.prune_and_account(now_s);
            }
        }
    }
    pol
}

fn save_hbm_policy(pol: &HbmPolicy, now_s: f64) {
    static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = Path::new(HBM_BUDGET_PATH);
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        return;
    }
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = PersistedHbmBudget {
        saved_boottime_s: now_s,
        exhausted_latched: pol.exhausted_latched,
        history: pol.history.iter().copied().collect(),
    };
    if let Ok(s) = serde_json::to_string(&payload) {
        let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = PathBuf::from(format!("{HBM_BUDGET_PATH}.tmp.{}.{seq}", std::process::id()));
        if fs::write(&tmp, s).is_ok() && fs::rename(&tmp, p).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// Rolling duty-cycle & thermal safety policy for KTZ8866 High Brightness Mode (`0x15` 20.4/25.2/28.4 mA):
/// - Caps cumulative HBM (`level >= 1`) to 300s per rolling 1800s window (`5 min / 30 min`).
/// - Smoothly steps `2 -> 1` in the final 18s of budget, latches `0` at exhaustion until >=30s recovers.
/// - Steps down on battery thermal rise (`>= 41.5°C` -> max 1, `>= 43.5°C` -> 0 with hysteresis).
/// - Refreshes kernel `hbm` sysfs every 60s while active so kernel's 300s safety net never cliff-drops mid-scene.
pub struct HbmPolicy {
    history: VecDeque<(f64, f64)>,
    pub manual_level: u8,
    manual_until: Option<f64>,
    pub edr_level: u8,
    pub als_level: u8,
    als_hi_since: Option<f64>,
    als_autobright: bool,
    als_ema_lux: Option<f64>,
    exhausted_latched: bool,
    thermal_cap: u8,
    pub applied_level: u8,
    pub throttled: bool,
    last_tick_s: f64,
    last_write_s: f64,
}

impl HbmPolicy {
    pub fn new(now_s: f64) -> Self {
        Self {
            history: VecDeque::with_capacity(64),
            manual_level: 0,
            manual_until: None,
            edr_level: 0,
            als_level: 0,
            als_hi_since: None,
            als_autobright: true,
            als_ema_lux: None,
            exhausted_latched: false,
            thermal_cap: 2,
            applied_level: 0,
            throttled: false,
            last_tick_s: now_s,
            last_write_s: now_s,
        }
    }

    pub fn used_budget_secs(&self) -> f64 {
        self.history.iter().map(|&(_, d)| d).sum()
    }

    fn prune_and_account(&mut self, now_s: f64) {
        if !now_s.is_finite() {
            return;
        }
        let dt = if self.last_tick_s.is_finite() {
            (now_s - self.last_tick_s).clamp(0.0, 10.0)
        } else {
            0.0
        };
        self.last_tick_s = now_s;
        if self.applied_level > 0 && dt > 0.0 {
            if self.history.len() >= 1024 {
                if let (Some((_, d0)), Some((e1, d1))) =
                    (self.history.pop_front(), self.history.pop_front())
                {
                    self.history.push_front((e1, d0 + d1));
                }
            }
            self.history.push_back((now_s, dt));
        }
        let cutoff = now_s - HBM_WINDOW_S;
        while let Some(&(end_t, dur)) = self.history.front() {
            let start_t = end_t - dur;
            if end_t <= cutoff {
                self.history.pop_front();
            } else if start_t < cutoff {
                let keep = (end_t - cutoff).max(0.0);
                self.history[0] = (end_t, keep);
                break;
            } else {
                break;
            }
        }
    }

    pub fn set_manual(&mut self, level: u8, now_s: f64) {
        let lv = level.min(2);
        self.manual_level = lv;
        self.manual_until = (lv > 0).then_some(now_s + HBM_MANUAL_MAX_S);
    }

    pub fn set_edr(&mut self, level: u8) {
        self.edr_level = level.min(2);
    }

    pub fn update_als(&mut self, autobright_on: bool, ema_lux: Option<f64>) {
        self.als_autobright = autobright_on;
        self.als_ema_lux = ema_lux;
    }

    pub fn eval(
        &mut self,
        panel_on: bool,
        max_hbm: u8,
        bat_temp_c: f64,
        now_s: f64,
    ) -> Option<u8> {
        self.prune_and_account(now_s);

        if self.manual_until.is_some_and(|u| now_s >= u) {
            self.manual_level = 0;
            self.manual_until = None;
        }

        // Update sunlight ALS auto-HBM (`>= 11k lux` -> 1, `>= 22k lux` -> 2, `< 7.5k lux` -> 0)
        if !panel_on || !self.als_autobright {
            self.als_level = 0;
            self.als_hi_since = None;
        } else if let Some(lux) = self.als_ema_lux {
            if lux < 7_500.0 {
                self.als_level = 0;
                self.als_hi_since = None;
            } else if lux >= 11_000.0 {
                let since = *self.als_hi_since.get_or_insert(now_s);
                if now_s - since >= 2.5 {
                    self.als_level = if lux >= 22_000.0 { 2 } else { 1 };
                }
            } else if self.als_level == 0 {
                self.als_hi_since = None;
            }
        }

        // Thermal hysteresis (fail-closed to 0 if sensor value is non-finite)
        if !bat_temp_c.is_finite() || !now_s.is_finite() || bat_temp_c >= 43.5 {
            self.thermal_cap = 0;
        } else if bat_temp_c >= 41.5 {
            self.thermal_cap = self.thermal_cap.min(1);
        } else if self.thermal_cap == 0 && bat_temp_c <= 41.2 {
            self.thermal_cap = if bat_temp_c <= 39.8 { 2 } else { 1 };
        } else if self.thermal_cap == 1 && bat_temp_c <= 39.8 {
            self.thermal_cap = 2;
        }

        // Rolling 300s / 1800s duty-cycle budget
        let remaining = (HBM_BUDGET_S - self.used_budget_secs()).max(0.0);
        if remaining <= 0.05 {
            self.exhausted_latched = true;
        } else if self.exhausted_latched && remaining >= HBM_REENTER_FLOOR_S {
            self.exhausted_latched = false;
        }
        let budget_cap: u8 = if self.exhausted_latched {
            0
        } else if remaining < HBM_STEP1_FLOOR_S {
            1
        } else {
            2
        };

        let wanted = if panel_on {
            self.manual_level
                .max(self.edr_level)
                .max(self.als_level)
                .min(max_hbm.min(2))
        } else {
            0
        };
        let target = wanted.min(self.thermal_cap).min(budget_cap);
        self.throttled = wanted > 0 && target < wanted;

        let need_write = target != self.applied_level
            || (target > 0 && now_s - self.last_write_s >= HBM_KEEPALIVE_S);
        self.applied_level = target;
        if need_write {
            self.last_write_s = now_s;
            Some(target)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod fix01_autobright_tests {
    use super::*;

    #[test]
    fn hbm_policy_fails_closed_on_nan_temp_and_nonfinite_clock() {
        let mut pol = HbmPolicy::new(10.0);
        pol.set_edr(2);
        assert_eq!(pol.eval(true, 2, 35.0, 10.0), Some(2));
        assert_eq!(pol.eval(true, 2, f64::NAN, 11.0), Some(0));
        assert_eq!(pol.thermal_cap, 0);
        assert_eq!(pol.eval(true, 2, 35.0, f64::NAN), None);
        assert_eq!(pol.applied_level, 0);
    }

    #[test]
    fn curve_and_owner_choice_clamp_nonfinite_and_zero_raw() {
        assert!((curve(f64::NAN) - 0.015).abs() < 1e-9);
        assert!((curve(f64::INFINITY) - 0.015).abs() < 1e-9);
        let mut core = AutoBrightCore::new(&AutoBrightConf::default(), 2047, true, 0.0);
        core.on_reading(200.0, Some(300), 1.0);
        let _ = core.learn_owner_choice(0);
        assert_eq!(core.last_set_raw, Some(1));
        let _ = core.learn_owner_choice(99_999);
        assert_eq!(core.last_set_raw, Some(2047));
    }
}

static HBM_POLICY: Mutex<Option<HbmPolicy>> = Mutex::new(None);
static HBM_LAST_SAVE_S: Mutex<f64> = Mutex::new(0.0);

fn drive_hbm_locked(pol: &mut HbmPolicy, now_s: f64) -> (u8, bool) {
    let prev_level = pol.applied_level;
    let max_hbm = read_max_hbm().min(safetyd_hbm_cap());
    let panel_on = is_panel_on();
    let temp_c = read_hbm_guard_temp_c();
    if let Some(lv) = pol.eval(panel_on, max_hbm, temp_c, now_s) {
        sysfs_write_hbm(lv);
    } else if !panel_on && pol.applied_level == 0 && sysfs_read_hbm() != 0 {
        sysfs_write_hbm(0);
    }
    let level_changed = pol.applied_level != prev_level;
    let mut last_save = lock_unpoison(&HBM_LAST_SAVE_S);
    if level_changed || (pol.applied_level > 0 && now_s - *last_save >= 30.0) {
        save_hbm_policy(pol, now_s);
        *last_save = now_s;
    }
    (pol.applied_level, pol.throttled)
}

pub fn set_manual_hbm(level: u8) {
    let now_s = boottime_secs();
    {
        let mut guard = lock_unpoison(&HBM_POLICY);
        let pol = guard.get_or_insert_with(|| load_hbm_policy(now_s));
        pol.set_manual(level, now_s);
        let _ = drive_hbm_locked(pol, now_s);
    }
    notify_edr_wake();
}

pub fn notify_als_for_hbm(autobright_on: bool, ema_lux: Option<f64>) {
    let now_s = boottime_secs();
    let active = {
        let mut guard = lock_unpoison(&HBM_POLICY);
        let pol = guard.get_or_insert_with(|| load_hbm_policy(now_s));
        pol.update_als(autobright_on, ema_lux);
        let (lv, _) = drive_hbm_locked(pol, now_s);
        lv > 0 || pol.als_level > 0
    };
    if active {
        notify_edr_wake();
    }
}

/// Clear all HBM requests (`manual`, `als`, `edr`), persist burn-in budget, and force sysfs `hbm=0`.
/// Called on daemon shutdown so LED overdrive never stays latched unmanaged.
pub fn clear_all_hbm() {
    let now_s = boottime_secs();
    let mut guard = lock_unpoison(&HBM_POLICY);
    if let Some(pol) = guard.as_mut() {
        pol.prune_and_account(now_s);
        pol.manual_level = 0;
        pol.manual_until = None;
        pol.edr_level = 0;
        pol.als_level = 0;
        pol.applied_level = 0;
        pol.throttled = false;
        save_hbm_policy(pol, now_s);
    }
    sysfs_write_hbm(0);
}

pub fn hbm_status() -> (u8, u8, f64, bool) {
    let max_hbm = read_max_hbm();
    let actual = sysfs_read_hbm().min(max_hbm);
    let throttled = lock_unpoison(&HBM_POLICY)
        .as_ref()
        .map(|p| p.throttled)
        .unwrap_or(false);
    (actual, max_hbm, hbm_gain_for_level(actual), throttled)
}

/// Starts or updates panel EDR with the given backlight level (never below the user's) and
/// optional HBM boost (`0..=2`, applied only when `target == max_brightness` and policy allows).
pub fn edr_set_for_owner(owner_id: u64, raw: i64, want_hbm: u8) {
    let max = read_max_brightness();
    let target = {
        let mut edr = lock_unpoison(&EDR);
        let o = edr.get_or_insert_with(|| {
            let user_raw = sysfs_read_brightness().unwrap_or(max / 2).clamp(1, max);
            eprintln!("tb520fu-tuned: panel EDR start (user brightness {user_raw})");
            EdrOverride {
                user_raw,
                last_req: Instant::now(),
                owner_id,
            }
        });
        o.last_req = Instant::now();
        if owner_id != 0 {
            o.owner_id = owner_id;
        }
        let t = raw.clamp(1, max).max(o.user_raw);
        if sysfs_read_brightness() != Some(t) {
            sysfs_write_brightness(t);
        }
        t
    };

    let eff_edr_hbm = if target >= max { want_hbm.min(2) } else { 0 };
    let now_s = boottime_secs();
    {
        let mut guard = lock_unpoison(&HBM_POLICY);
        let pol = guard.get_or_insert_with(|| load_hbm_policy(now_s));
        pol.set_edr(eff_edr_hbm);
        let _ = drive_hbm_locked(pol, now_s);
    }
    notify_edr_wake();
}

pub fn edr_set(raw: i64, want_hbm: u8) {
    edr_set_for_owner(0, raw, want_hbm);
}

/// Ends panel EDR (optionally restricted to a matching `owner_id` so a stale disconnected client
/// cannot clobber a newer reconnected Niri EDR session). Holds the `EDR` lock across brightness
/// restoration to eliminate `edr_end()`/`edr_set()` TOCTOU races.
pub fn edr_end_for_owner(owner_id: Option<u64>) {
    let restored = {
        let mut edr = lock_unpoison(&EDR);
        let matches_owner = match (owner_id, edr.as_ref()) {
            (None, Some(_)) => true,
            (Some(want), Some(o)) => o.owner_id == want,
            (_, None) => false,
        };
        if !matches_owner {
            return;
        }
        let user_raw = edr.take().map(|o| o.user_raw);
        if let Some(u) = user_raw {
            sysfs_write_brightness(u);
        }
        user_raw
    };
    {
        let now_s = boottime_secs();
        let mut guard = lock_unpoison(&HBM_POLICY);
        let pol = guard.get_or_insert_with(|| load_hbm_policy(now_s));
        if pol.edr_level != 0 {
            pol.set_edr(0);
            let _ = drive_hbm_locked(pol, now_s);
        }
    }
    if let Some(user_raw) = restored {
        eprintln!("tb520fu-tuned: panel EDR end (brightness {user_raw})");
    }
}

pub fn edr_end() {
    edr_end_for_owner(None);
}

pub fn edr_watchdog_tick() {
    let expired = lock_unpoison(&EDR)
        .as_ref()
        .is_some_and(|o| o.last_req.elapsed() > EDR_WATCHDOG);
    if expired {
        eprintln!("tb520fu-tuned: panel EDR watchdog expired");
        edr_end();
    }
    let now_s = boottime_secs();
    let mut guard = lock_unpoison(&HBM_POLICY);
    let pol = guard.get_or_insert_with(|| load_hbm_policy(now_s));
    // Skip sysfs/ADSP I/O when panel is off and HBM is already idle at 0.
    if !is_panel_on() && pol.applied_level == 0 && pol.manual_level == 0 && pol.edr_level == 0 {
        pol.prune_and_account(now_s);
        return;
    }
    let _ = drive_hbm_locked(pol, now_s);
}

/// Event-driven EDR/HBM watchdog running on `tb520fu-tuned`'s unified Tokio runtime.
/// Parks at 0.0 Hz whenever neither EDR nor HBM is active, and ticks at 250 ms only while active.
pub async fn run_edr_watchdog_task(shutdown: Arc<AtomicBool>, wake: Arc<Notify>) {
    register_edr_wake(wake.clone());
    while !shutdown.load(Ordering::Relaxed) {
        if !edr_or_hbm_active() {
            wake.notified().await;
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            _ = wake.notified() => {}
        }
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        edr_watchdog_tick();
    }
    edr_end();
    clear_all_hbm();
}

pub struct AutoBrightCore {
    pub enabled: bool,
    pub max: i64,
    pub factor: f64,
    pub was_on: bool,
    pub ema: Option<f64>,
    pub ref_lux: Option<f64>,
    pub out_since: Option<f64>,
    pub ramp: VecDeque<f64>,
    pub ramp_at: f64,
    pub last_set_raw: Option<i64>,
    pub last_t: f64,
}

impl AutoBrightCore {
    pub fn new(conf: &AutoBrightConf, max: i64, screen_on: bool, now: f64) -> Self {
        Self {
            enabled: conf.enabled,
            max: max.max(1),
            factor: clamp_factor(conf.factor),
            was_on: screen_on,
            ema: None,
            ref_lux: None,
            out_since: None,
            ramp: VecDeque::new(),
            ramp_at: 0.0,
            last_set_raw: read_brightness(),
            last_t: now,
        }
    }

    pub fn target_frac(&self, lux: f64) -> f64 {
        (curve(lux) * self.factor).clamp(MIN_FRAC, 1.0)
    }

    pub fn on_reading(&mut self, lux: f64, cur_raw: Option<i64>, now: f64) {
        if !lux.is_finite() || lux < 0.0 {
            return;
        }
        let dt = (now - self.last_t).max(0.0);
        self.last_t = now;
        self.ema = Some(match self.ema {
            None => lux,
            Some(e) => e + (1.0 - (-dt / TAU_S).exp()) * (lux - e),
        });
        if self.enabled {
            self.evaluate(cur_raw, now);
        }
    }

    /// Filters uninitialized `0.0` lux reported by `iio-sensor-proxy` immediately after
    /// `ClaimLight` before Qualcomm ADSP SSC delivers the first hardware ALS sample.
    /// Once a positive reading arrives (or `ALS_CLAIM_ZERO_SETTLE_S` elapses in a genuinely
    /// pitch-dark room), readings flow into [`Self::on_reading`] normally.
    pub fn on_claimed_reading(
        &mut self,
        lux: f64,
        cur_raw: Option<i64>,
        now: f64,
        claim_age_s: f64,
    ) -> bool {
        if !lux.is_finite() || lux < 0.0 {
            return false;
        }
        if self.ema.is_none() && lux <= 0.01 && claim_age_s < ALS_CLAIM_ZERO_SETTLE_S {
            return false;
        }
        self.on_reading(lux, cur_raw, now);
        true
    }

    pub fn on_screen(&mut self, on: bool, cur_raw: Option<i64>, now: f64) -> bool {
        let changed = on != self.was_on;
        if changed {
            self.ema = None;
            self.ref_lux = None;
            self.out_since = None;
            self.ramp.clear();
        }
        self.was_on = on;
        if on && self.enabled {
            self.evaluate(cur_raw, now);
        }
        changed
    }

    /// Called when the user drags the brightness slider (via IPC or external sysfs write).
    /// Returns `Some(new_factor)` if `factor` changed enough to persist!
    pub fn learn_owner_choice(&mut self, new_raw: i64) -> Option<f64> {
        let max = self.max.max(1);
        let clamped_raw = new_raw.clamp(1, max);
        self.ramp.clear();
        self.last_set_raw = Some(clamped_raw);
        let ema = self.ema?.max(0.0);
        let f = clamp_factor((clamped_raw as f64 / max as f64) / curve(ema).max(1e-3));
        self.ref_lux = Some(ema);
        self.out_since = None;
        if (f - self.factor).abs() > 0.02 {
            self.factor = f;
            Some(f)
        } else {
            None
        }
    }

    fn threshold(&self, ema: f64, r: f64) -> f64 {
        if ema > r * (1.0 + BAND) + 2.0 {
            BRIGHTEN_S
        } else {
            DARKEN_S
        }
    }

    pub fn evaluate(&mut self, cur_raw: Option<i64>, now: f64) {
        if !self.enabled || !self.was_on || !self.ramp.is_empty() {
            return;
        }
        let Some(ema) = self.ema else { return };
        let Some(r) = self.ref_lux else {
            self.start_ramp(ema, cur_raw, now);
            return;
        };
        let (hi, lo) = (r * (1.0 + BAND) + 2.0, r * (1.0 - BAND) - 2.0);
        if lo <= ema && ema <= hi {
            self.out_since = None;
            return;
        }
        let since = *self.out_since.get_or_insert(now);
        if now >= since + self.threshold(ema, r) {
            self.start_ramp(ema, cur_raw, now);
        }
    }

    fn start_ramp(&mut self, lux: f64, cur_raw: Option<i64>, now: f64) {
        let is_initial = self.ref_lux.is_none();
        self.ref_lux = Some(lux);
        self.out_since = None;
        let cur = cur_raw.unwrap_or(self.max / 2) as f64 / self.max as f64;
        let tgt = self.target_frac(lux);
        let min_delta = if is_initial {
            INITIAL_SETTLE_STEP
        } else {
            MIN_STEP
        };
        if (tgt - cur).abs() < min_delta {
            return;
        }
        self.ramp = (1..=RAMP_STEPS)
            .map(|i| cur + (tgt - cur) * (i as f64) / (RAMP_STEPS as f64))
            .collect();
        self.ramp_at = now + RAMP_S;
    }

    /// Step ramp / hysteresis timers; returns `Some(raw_brightness_to_write)` when stepping.
    pub fn step_timer(&mut self, cur_raw: Option<i64>, now: f64) -> Option<i64> {
        if !self.enabled || !self.was_on {
            self.ramp.clear();
            return None;
        }
        // Detect if external tool (`brightnessctl`) changed sysfs behind our back
        if self.ramp.is_empty() {
            if let (Some(actual), Some(expected)) = (cur_raw, self.last_set_raw) {
                if (actual - expected).abs() > (self.max / 50).max(12) {
                    if let Some(nf) = self.learn_owner_choice(actual) {
                        let conf = AutoBrightConf {
                            enabled: self.enabled,
                            factor: nf,
                        };
                        conf.save();
                    }
                    return None;
                }
            }
        }
        if now >= self.ramp_at {
            if let Some(frac) = self.ramp.pop_front() {
                let raw = (frac * self.max as f64).round() as i64;
                let clamped = raw.clamp(1, self.max);
                self.last_set_raw = Some(clamped);
                if !self.ramp.is_empty() {
                    self.ramp_at = now + RAMP_S;
                } else {
                    self.evaluate(Some(clamped), now);
                }
                return Some(clamped);
            }
        }
        self.evaluate(cur_raw, now);
        None
    }
}

pub struct SharedAutoBright {
    pub core: AutoBrightCore,
    pub last_lux: f64,
    pub claimed: bool,
    pub t0: Instant,
}

impl SharedAutoBright {
    pub fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
}

/// Ambient light sensor auto-brightness task running on `tb520fu-tuned`'s unified Tokio runtime.
/// Auto-reconnects to system D-Bus with backoff, sleeps 10s (woken immediately by `wake`) when
/// screen is off or auto-brightness is disabled, and releases ALS cleanly on shutdown.
pub async fn run_autobright_task(
    state: Arc<Mutex<SharedAutoBright>>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<Notify>,
) {
    let mut conn: Option<zbus::Connection> = None;
    let mut reconnect_backoff_s: u64 = 2;
    let mut next_reconnect_at = Instant::now();
    let mut claimed_on_bus = false;
    let mut claimed_owner: Option<String> = None;
    let mut claimed_at: Option<Instant> = None;
    let mut owner_check_ticks: u8 = 0;

    while !shutdown.load(Ordering::Relaxed) {
        let (want_claim, panel_woke, sleep_ms) = {
            let mut st = lock_unpoison(&state);
            let now = st.now();
            let panel_on = is_panel_on();
            let cur_b = read_brightness();
            let screen_changed = st.core.on_screen(panel_on, cur_b, now);
            let woke = screen_changed && panel_on;
            if let Some(next_b) = st.core.step_timer(cur_b, now) {
                write_brightness(next_b);
            }
            let want = st.core.enabled && panel_on;
            let ms = if !st.core.ramp.is_empty() {
                95
            } else if want && st.core.ema.is_none() {
                250
            } else if want {
                750
            } else {
                // Panel off or autobright disabled: low-power 10s check, woken immediately on resume/IPC
                10_000
            };
            (want, woke, ms)
        };

        if panel_woke {
            claimed_at = Some(Instant::now());
        }

        if conn.is_none() && (want_claim || claimed_on_bus) && Instant::now() >= next_reconnect_at {
            match zbus::Connection::system().await {
                Ok(c) => {
                    conn = Some(c);
                    reconnect_backoff_s = 2;
                }
                Err(e) => {
                    eprintln!("tb520fu-tuned[als]: system D-Bus connect failed ({e}), retrying in {reconnect_backoff_s}s");
                    next_reconnect_at = Instant::now() + Duration::from_secs(reconnect_backoff_s);
                    reconnect_backoff_s = (reconnect_backoff_s * 2).min(30);
                }
            }
        }

        let mut bus_broken = false;
        if let Some(c) = &conn {
            // Check SensorProxy owner periodically (~every 10 ticks = 7.5s) instead of every 750ms
            // to halve idle D-Bus wakeups while still recovering rapidly from iio-sensor-proxy restarts.
            if claimed_on_bus && owner_check_ticks == 0 {
                match c
                    .call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "GetNameOwner",
                        &("net.hadess.SensorProxy",),
                    )
                    .await
                {
                    Ok(r) => {
                        let cur_owner = r.body().deserialize::<String>().ok();
                        if cur_owner.is_none() || cur_owner != claimed_owner {
                            claimed_on_bus = false;
                            claimed_owner = None;
                            claimed_at = None;
                            let mut st = lock_unpoison(&state);
                            st.claimed = false;
                            st.core.ema = None;
                            st.core.ref_lux = None;
                        }
                    }
                    Err(zbus::Error::InputOutput(_)) => {
                        bus_broken = true;
                    }
                    Err(_) => {
                        claimed_on_bus = false;
                        claimed_owner = None;
                        claimed_at = None;
                        let mut st = lock_unpoison(&state);
                        st.claimed = false;
                        st.core.ema = None;
                        st.core.ref_lux = None;
                    }
                }
            }
            if claimed_on_bus {
                owner_check_ticks = (owner_check_ticks + 1) % 10;
            } else {
                owner_check_ticks = 0;
            }

            if !bus_broken && want_claim != claimed_on_bus {
                let method = if want_claim {
                    "ClaimLight"
                } else {
                    "ReleaseLight"
                };
                match c
                    .call_method(
                        Some("net.hadess.SensorProxy"),
                        "/net/hadess/SensorProxy",
                        Some("net.hadess.SensorProxy"),
                        method,
                        &(),
                    )
                    .await
                {
                    Ok(_) => {
                        claimed_on_bus = want_claim;
                        if want_claim {
                            claimed_at = Some(Instant::now());
                            claimed_owner = c
                                .call_method(
                                    Some("org.freedesktop.DBus"),
                                    "/org/freedesktop/DBus",
                                    Some("org.freedesktop.DBus"),
                                    "GetNameOwner",
                                    &("net.hadess.SensorProxy",),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.body().deserialize::<String>().ok());
                        } else {
                            claimed_at = None;
                            claimed_owner = None;
                        }
                        lock_unpoison(&state).claimed = claimed_on_bus;
                    }
                    Err(zbus::Error::InputOutput(_)) => {
                        bus_broken = true;
                    }
                    Err(_) => {}
                }
            }

            if !bus_broken && claimed_on_bus {
                match c
                    .call_method(
                        Some("net.hadess.SensorProxy"),
                        "/net/hadess/SensorProxy",
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("net.hadess.SensorProxy", "LightLevel"),
                    )
                    .await
                {
                    Ok(reply) => {
                        if let Ok(val) = reply.body().deserialize::<zbus::zvariant::OwnedValue>() {
                            if let Ok(lux) = f64::try_from(val) {
                                let claim_age_s = claimed_at
                                    .map(|t| t.elapsed().as_secs_f64())
                                    .unwrap_or(ALS_CLAIM_ZERO_SETTLE_S);
                                let mut accepted = None;
                                {
                                    let mut st = lock_unpoison(&state);
                                    let now = st.now();
                                    let cur_b = read_brightness();
                                    if st.core.on_claimed_reading(lux, cur_b, now, claim_age_s) {
                                        st.last_lux = lux;
                                        accepted = Some((st.core.enabled, st.core.ema));
                                    }
                                }
                                if let Some((ab_en, ema_lux)) = accepted {
                                    notify_als_for_hbm(ab_en, ema_lux);
                                }
                            }
                        }
                    }
                    Err(zbus::Error::InputOutput(_)) => {
                        bus_broken = true;
                    }
                    Err(_) => {}
                }
            }
        }

        if bus_broken {
            conn = None;
            claimed_on_bus = false;
            claimed_owner = None;
            claimed_at = None;
            let mut st = lock_unpoison(&state);
            st.claimed = false;
            st.core.ema = None;
            st.core.ref_lux = None;
            next_reconnect_at = Instant::now() + Duration::from_secs(reconnect_backoff_s);
            reconnect_backoff_s = (reconnect_backoff_s * 2).min(30);
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
            _ = wake.notified() => {}
        }
    }

    if claimed_on_bus {
        if let Some(c) = &conn {
            let _ = c
                .call_method(
                    Some("net.hadess.SensorProxy"),
                    "/net/hadess/SensorProxy",
                    Some("net.hadess.SensorProxy"),
                    "ReleaseLight",
                    &(),
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_hysteresis_and_owner_learning_work() {
        assert!((curve(0.0) - 0.015).abs() < 1e-6);
        assert!((curve(100.0) - 0.150).abs() < 1e-6);
        assert!((curve(400.0) - 0.231).abs() < 1e-6);
        assert!((curve(5000.0) - 1.0).abs() < 1e-6);

        let conf = AutoBrightConf {
            enabled: true,
            factor: 1.0,
        };
        let mut core = AutoBrightCore::new(&conf, 2000, true, 0.0);
        // Initial reading at 400 lux when screen is at 120 (6%) -> starts 8-step ramp immediately!
        core.on_reading(400.0, Some(120), 0.0);
        assert_eq!(core.ramp.len(), 8);

        let mut last = 120;
        let mut t = 0.0;
        while !core.ramp.is_empty() {
            t += 0.11;
            if let Some(v) = core.step_timer(Some(last), t) {
                last = v;
            }
        }
        assert!(
            (last - 462).abs() <= 15,
            "400 lux at factor 1.0 -> ~23.1% (462/2000), got {last}"
        );

        // Small +15% lux wobble inside +-25% band -> no ramp
        core.on_reading(450.0, Some(last), t + 2.0);
        assert!(core.ramp.is_empty());

        // Owner drags slider to 700 (35%) at ~450 lux -> learns factor > 1.35
        let learned = core.learn_owner_choice(700);
        assert!(learned.is_some());
        assert!(core.factor > 1.30 && core.factor < 1.65);
    }

    #[test]
    fn hbm_policy_enforces_rolling_budget_keepalive_and_thermal_stepdown() {
        let mut pol = HbmPolicy::new(0.0);
        pol.set_edr(2);
        assert_eq!(pol.eval(true, 2, 31.0, 0.0), Some(2));
        assert!((hbm_gain_for_level(2) * 650.0 - 904.9).abs() < 1.0);

        // 60s keepalive refreshes kernel sysfs before 300s driver timeout
        let mut t = 0.0;
        let mut keepalive_writes = 0;
        while t < 275.0 {
            t += 5.0;
            if pol.eval(true, 2, 31.0, t) == Some(2) {
                keepalive_writes += 1;
            }
        }
        assert!(keepalive_writes >= 4, "expected >=4 keepalive writes in 275s");
        assert_eq!(pol.applied_level, 2);

        // Final 18s of 300s budget smoothly steps 2 -> 1
        assert_eq!(pol.eval(true, 2, 31.0, 280.0), None);
        assert_eq!(pol.eval(true, 2, 31.0, 285.0), Some(1));
        assert!(pol.throttled);

        // At 300s budget exhaustion -> steps down to 0 and latches
        assert_eq!(pol.eval(true, 2, 31.0, 293.0), None);
        assert_eq!(pol.eval(true, 2, 31.0, 300.5), Some(0));
        assert_eq!(pol.applied_level, 0);

        // After rolling 1800s window slides past >= 30s of old usage (t = 1835), recovers!
        assert_eq!(pol.eval(true, 2, 31.0, 1835.0), Some(2));
        assert!(!pol.throttled);

        // Battery thermal guard: 42.0C -> cap 1, 44.0C -> cap 0
        assert_eq!(pol.eval(true, 2, 42.0, 1836.0), Some(1));
        assert_eq!(pol.eval(true, 2, 44.0, 1837.0), Some(0));
        assert!(pol.throttled);
    }

    #[test]
    fn cold_start_ignores_uninitialized_zero_lux_and_preserves_saved_brightness() {
        let conf = AutoBrightConf {
            enabled: true,
            factor: 1.0,
        };
        let mut core = AutoBrightCore::new(&conf, 2047, true, 0.0);
        // Uninitialized 0.0 lux from iio-sensor-proxy during first 2.5s after ClaimLight:
        assert!(!core.on_claimed_reading(0.0, Some(295), 0.1, 0.1));
        assert!(!core.on_claimed_reading(0.0, Some(295), 1.5, 1.5));
        assert!(core.ema.is_none());
        assert!(core.ramp.is_empty());

        // First real ADSP sample (82 lux) arrives at 2.1s -> accepted directly without 0.0 poisoning,
        // and since saved brightness 295 (14.4%) is already within 5% of target (~14.1%), zero ramp!
        assert!(core.on_claimed_reading(82.0, Some(295), 2.1, 2.1));
        assert_eq!(core.ema, Some(82.0));
        assert!(core.ramp.is_empty());

        // Genuine pitch-dark room (0.0 lux sustained >= 4.0s) still ramps down cleanly:
        let mut dark_core = AutoBrightCore::new(&conf, 2047, true, 0.0);
        assert!(!dark_core.on_claimed_reading(0.0, Some(295), 1.0, 1.0));
        assert!(dark_core.on_claimed_reading(0.0, Some(295), 4.1, 4.1));
        assert_eq!(dark_core.ramp.len(), RAMP_STEPS);
    }

    #[test]
    fn skin_thermal_zone_matcher_accepts_mainline_thermal_and_legacy_therm() {
        for name in [
            "quiet-thermal\n",
            "back-chg-thermal",
            "top-chg-thermal",
            "skin-msm-thermal",
            "quiet-therm",
            "back-chg-therm",
            "top-chg-therm",
            "skin-msm-therm",
        ] {
            assert!(is_skin_thermal_zone_type(name), "should match {name:?}");
        }
        for other in ["cpuss0-thermal", "qcom-battmgr-bat", "gpu-thermal", ""] {
            assert!(!is_skin_thermal_zone_type(other), "should ignore {other:?}");
        }
    }

    #[test]
    fn g7_als_nan_sample_ignored_and_clamp_factor_finite() {
        let conf = AutoBrightConf {
            enabled: true,
            factor: 1.0,
        };
        let mut core = AutoBrightCore::new(&conf, 2047, true, 0.0);
        core.on_reading(300.0, Some(500), 1.0);
        let ema_before = core.ema.unwrap();
        assert!(ema_before.is_finite());

        // Malformed D-Bus NaN / Inf / negative lux must be dropped without poisoning EMA.
        core.on_reading(f64::NAN, Some(500), 2.0);
        core.on_reading(f64::INFINITY, Some(500), 3.0);
        core.on_reading(-5.0, Some(500), 4.0);
        assert_eq!(core.ema, Some(ema_before));
        assert!(!core.on_claimed_reading(f64::NAN, Some(500), 5.0, 10.0));

        // Subsequent valid daylight reading adapts normally.
        core.on_reading(5000.0, Some(500), 10.0);
        assert!(core.ema.unwrap().is_finite() && core.ema.unwrap() > ema_before);

        let bad_conf = AutoBrightConf {
            enabled: true,
            factor: f64::NAN,
        };
        let bad_core = AutoBrightCore::new(&bad_conf, 2047, true, 0.0);
        assert_eq!(bad_core.factor, 1.0);
        assert!(bad_core.target_frac(300.0).is_finite());
    }

    #[test]
    fn g31_curve_monotonic_and_clamps_negative_lux() {
        assert!((curve(-100.0) - 0.015).abs() < 1e-6);
        assert!((curve(0.0) - 0.015).abs() < 1e-6);
        assert!((curve(5000.0) - 1.0).abs() < 1e-6);
        assert!((curve(25_000.0) - 1.0).abs() < 1e-6);
        let mut prev = curve(0.0);
        for lux in [1.0, 5.0, 15.0, 40.0, 100.0, 180.0, 400.0, 1000.0, 2000.0, 5000.0] {
            let cur = curve(lux);
            assert!(cur >= prev, "curve non-monotonic at {lux}");
            prev = cur;
        }
    }

    #[test]
    fn g31_hbm_gains_match_ktz8866_current_table() {
        assert!((hbm_gain_for_level(0) - 1.0).abs() < 1e-9);
        assert!((hbm_gain_for_level(1) - (25.2 / 20.4)).abs() < 1e-9);
        assert!((hbm_gain_for_level(2) - (28.4 / 20.4)).abs() < 1e-9);
        assert!((hbm_gain_for_level(99) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn g31_hbm_als_sunlight_debounce_and_hysteresis_band() {
        let mut pol = HbmPolicy::new(10.0);
        pol.update_als(true, Some(12_000.0));
        assert_eq!(pol.eval(true, 2, 34.0, 10.0), None);
        // Under 2.5s hold: stays at 0
        assert_eq!(pol.eval(true, 2, 34.0, 12.0), None);
        assert_eq!(pol.als_level, 0);
        // At >= 2.5s hold: enters level 1
        assert_eq!(pol.eval(true, 2, 34.0, 12.6), Some(1));
        // Escalates to level 2 at >= 22k lux
        pol.update_als(true, Some(24_000.0));
        assert_eq!(pol.eval(true, 2, 34.0, 13.0), Some(2));
        // Holds in 7.5k..11k hysteresis band without dropping
        pol.update_als(true, Some(8_500.0));
        assert_eq!(pol.eval(true, 2, 34.0, 14.0), None);
        assert_eq!(pol.applied_level, 2);
        // Drops cleanly below 7.5k lux
        pol.update_als(true, Some(7_400.0));
        assert_eq!(pol.eval(true, 2, 34.0, 15.0), Some(0));
    }

    #[test]
    fn g31_hbm_thermal_hysteresis_transitions_smoothly() {
        let mut pol = HbmPolicy::new(0.0);
        pol.set_edr(2);
        assert_eq!(pol.eval(true, 2, 36.0, 0.0), Some(2));
        assert_eq!(pol.eval(true, 2, 41.6, 1.0), Some(1));
        assert!(pol.throttled);
        assert_eq!(pol.eval(true, 2, 43.6, 2.0), Some(0));
        // 42.0°C still above 41.2°C recovery threshold -> remains capped at 0
        assert_eq!(pol.eval(true, 2, 42.0, 3.0), None);
        assert_eq!(pol.applied_level, 0);
        // 40.5°C <= 41.2°C -> recovers to level 1
        assert_eq!(pol.eval(true, 2, 40.5, 4.0), Some(1));
        // 39.5°C <= 39.8°C -> recovers to full level 2
        assert_eq!(pol.eval(true, 2, 39.5, 5.0), Some(2));
    }

    #[test]
    fn g31_hbm_manual_timeout_and_panel_off_blanking() {
        let mut pol = HbmPolicy::new(100.0);
        pol.set_manual(5, 100.0); // clamped to 2
        assert_eq!(pol.manual_level, 2);
        assert_eq!(pol.eval(true, 2, 33.0, 100.0), Some(2));
        // Panel off suppresses output immediately
        assert_eq!(pol.eval(false, 2, 33.0, 101.0), Some(0));
        // Panel back on before 300s expiry restores manual level (capped by max_hbm=1)
        assert_eq!(pol.eval(true, 1, 33.0, 102.0), Some(1));
        // Expires at 100 + 300 = 400s
        assert_eq!(pol.eval(true, 2, 33.0, 400.1), Some(0));
        assert_eq!(pol.manual_level, 0);
    }

    #[test]
    fn g31_autobright_screen_toggle_clears_ema_and_ramp() {
        let conf = AutoBrightConf::default();
        let mut core = AutoBrightCore::new(&conf, 2047, true, 0.0);
        core.on_reading(800.0, Some(100), 1.0);
        assert!(core.ema.is_some());
        assert!(!core.ramp.is_empty());
        assert!(core.on_screen(false, Some(100), 2.0));
        assert!(core.ema.is_none());
        assert!(core.ramp.is_empty());
        assert!(!core.on_screen(false, Some(100), 2.5));
    }

    #[test]
    fn g31_autobright_dark_room_settles_after_claim_window() {
        let conf = AutoBrightConf::default();
        let mut core = AutoBrightCore::new(&conf, 2047, true, 0.0);
        assert!(!core.on_claimed_reading(0.0, Some(400), 1.0, 1.5));
        assert!(core.ema.is_none());
        assert!(core.on_claimed_reading(0.0, Some(400), 4.5, 4.1));
        assert_eq!(core.ema, Some(0.0));
    }

    #[test]
    fn g31_autobright_target_frac_respects_min_floor_and_ceiling() {
        let low_conf = AutoBrightConf { enabled: true, factor: 0.25 };
        let hi_conf = AutoBrightConf { enabled: true, factor: 8.0 };
        let low_core = AutoBrightCore::new(&low_conf, 2047, true, 0.0);
        let hi_core = AutoBrightCore::new(&hi_conf, 2047, true, 0.0);
        assert!(low_core.target_frac(0.0) >= MIN_FRAC);
        assert!((hi_core.target_frac(3000.0) - 1.0).abs() < 1e-9);
    }
}
