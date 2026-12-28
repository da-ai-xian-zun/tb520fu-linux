// SPDX-License-Identifier: MIT
//! Multi-probe PMIC NTC thermal guards for TB520FU (`qcom,spmi-adc5-gen3`, `iio:device0`).
//!
//! The `spmi-adc5-gen3` IIO device exposes every on-board thermistor as
//! `in_temp<N>_input` (millidegrees Celsius, `IIO_CHAN_INFO_PROCESSED`) paired with
//! `in_temp<N>_label` (the DTS label, e.g. `pm8550b_usb1_conn_therm`). This module owns:
//!
//! - a dependency-free sysfs reader (`read_board_readings_from_dir`) that discovers channels
//!   by label instead of channel index, so it survives channel renumbering in the DTS;
//! - a discrete closed-form Control Barrier Function (CBF) safety filter (`CbfSpec` /
//!   `CbfProbe` / `ThermalGuard`, design spec, Ames et al. ECC 2019) with an RC low-pass
//!   derivative observer, zero-solver KKT clamp `u_safe = clamp(u_nom, u_max(h, dT))`,
//!   fail-closed `SensorFault` retention, and USB-C outer hard charge fuse;
//! - the cross-process state file `thermal-state.json` (`0644`) that
//!   `tb520fu-tuned` (HBM cap), `tb520fu-settings` (health panel) and `tb520fu-daemon ctl`
//!   read back.
//!
//! Nothing here starts timers or threads: `tb520fu-safetyd` samples only on its existing
//! systemd watchdog tick and only while the panel / a charger / the torch is active, so deep
//! sleep keeps its 0 Hz idle profile.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// `iio:device0` of the `spmi-adc5-gen3` PMIC ADC (15 thermistor + die channels).
pub const IIO_ADC_DIR: &str = "/sys/bus/iio/devices/iio:device0";
/// World-readable runtime state published by `tb520fu-safetyd`.
pub const THERMAL_STATE_DIR: &str = "/run/tb520fu-safetyd";
pub const THERMAL_STATE_PATH: &str = "/run/tb520fu-safetyd/thermal-state.json";
pub const HWD_THERMAL_STATE_PATH: &str = "/run/tb520fu/thermal-state.json";

/// Asymmetric `SAC305` (Sn96.5/Ag3.0/Cu0.5 BGA solder joint) thermal low-pass filter:
/// fast attack (`alpha_rise = 0.68`) brakes positive thermal surges immediately, while slow
/// relaxation (`alpha_fall = 0.38`) tracks package heat-capacity decay without boundary chatter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sac305ThermalFilter {
    pub alpha_rise: f64,
    pub alpha_fall: f64,
    value_c: Option<f64>,
}

impl Default for Sac305ThermalFilter {
    fn default() -> Self {
        Self::new(0.68, 0.38)
    }
}

impl Sac305ThermalFilter {
    pub const fn new(alpha_rise: f64, alpha_fall: f64) -> Self {
        Self {
            alpha_rise,
            alpha_fall,
            value_c: None,
        }
    }

    pub fn value_c(&self) -> Option<f64> {
        self.value_c
    }

    pub fn reset(&mut self, anchor_c: Option<f64>) {
        self.value_c = anchor_c;
    }

    pub fn step(&mut self, sample_c: f64) -> f64 {
        if !sample_c.is_finite() {
            return self.value_c.unwrap_or(30.0);
        }
        let next = match self.value_c {
            Some(prev) => {
                let alpha = if sample_c > prev {
                    self.alpha_rise.clamp(0.05, 1.0)
                } else {
                    self.alpha_fall.clamp(0.05, 1.0)
                };
                prev + alpha * (sample_c - prev)
            }
            None => sample_c,
        };
        self.value_c = Some(next);
        next
    }
}

/// DTS channel labels of the key probes (see `kernel-port/sm8650-lenovo-tb520fu.dts`).
pub const LABEL_USB_CONN: &str = "pm8550b_usb1_conn_therm";
pub const LABEL_UFS: &str = "pm8550b_ufs_therm";
pub const LABEL_SKIN: &str = "pm8550_quiet_therm";
pub const LABEL_FLASH: &str = "pm8550_cam_flash_therm";
pub const LABEL_WLAN: &str = "pm8550_wlan_therm";
pub const LABEL_DIE_PM8550: &str = "pm8550_die_temp";
pub const LABEL_DIE_PM8550B: &str = "pm8550b_die_temp";
pub const LABEL_FAST_CHG: &str = "pm8550_fast_chg_therm";
pub const LABEL_TOP_CHG: &str = "pm8550b_top_chg_therm";
pub const LABEL_BACK_CHG: &str = "pm8550_back_chg_therm";

/// Plausible board temperature window for NTC / die probes; anything outside is a bad reading.
pub const TEMP_MIN_C: f64 = -40.0;
pub const TEMP_MAX_C: f64 = 150.0;

/// Consecutive missing/invalid reads before flagging `ThermalState::SensorFault`.
pub const SENSOR_FAULT_SAMPLES: u32 = 4;

/// Discrete-time Control Barrier Function specification for one thermal probe.
///
/// Safety superlevel set: `C = { T : h(T) = t_max_c - T >= 0 }`.
/// With discrete barrier decay `gamma in (0, 1)` and active braking band `band_c > 0`,
/// the KKT closed-form minimally-invasive actuator ceiling is:
/// `u_max(h, dT) = clamp((gamma * h - max(0, dT)) / (gamma * band_c), 0.0, 1.0)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CbfSpec {
    /// Physical safety boundary `T_max` (°C) where `h(T) = 0` and `u_max = 0`.
    pub t_max_c: f64,
    /// Active barrier braking margin `h_band = T_max - T_onset` (°C).
    pub band_c: f64,
    /// Discrete barrier decay rate `gamma` (`0 < gamma < 1`, satisfying `h_{k+1} >= (1 - gamma) h_k`).
    pub gamma: f64,
}

pub const USBC_CBF: CbfSpec = CbfSpec { t_max_c: 58.0, band_c: 8.0, gamma: 0.40 };
pub const FLASH_CBF: CbfSpec = CbfSpec { t_max_c: 55.0, band_c: 10.0, gamma: 0.45 };
pub const SKIN_CBF: CbfSpec = CbfSpec { t_max_c: 43.5, band_c: 2.0, gamma: 0.40 };
pub const UFS_CBF: CbfSpec = CbfSpec { t_max_c: 80.0, band_c: 10.0, gamma: 0.35 };
pub const WLAN_CBF: CbfSpec = CbfSpec { t_max_c: 90.0, band_c: 10.0, gamma: 0.35 };

/// Parse one IIO processed temperature value (millidegrees Celsius) into °C rounded to 0.1.
pub fn parse_iio_temp_c(raw: &str) -> Option<f64> {
    let mc: i64 = raw.trim().parse().ok()?;
    let c = (mc as f64) * 0.001;
    if (TEMP_MIN_C..=TEMP_MAX_C).contains(&c) {
        Some((c * 10.0).round() * 0.1)
    } else {
        None
    }
}

/// One raw probe observation handed to the state machine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProbeSample {
    /// Valid temperature in °C.
    Temp(f64),
    /// Channel absent from sysfs (probe not described, driver unbound, or device removed).
    Missing,
    /// Channel present but unparseable / non-finite / outside `TEMP_MIN_C..=TEMP_MAX_C`.
    Invalid,
}

/// Snapshot of all temperature channels discovered under one IIO device directory.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoardReadings {
    /// label -> °C for every well-formed temperature channel.
    pub channels: BTreeMap<String, f64>,
    /// Labels whose channel exists but whose value failed to parse / failed the range check.
    pub bad: BTreeSet<String>,
}

impl BoardReadings {
    pub fn probe(&self, label: &str) -> ProbeSample {
        if let Some(&t) = self.channels.get(label) {
            ProbeSample::Temp(t)
        } else if self.bad.contains(label) {
            ProbeSample::Invalid
        } else {
            ProbeSample::Missing
        }
    }

    pub fn temp_c(&self, label: &str) -> Option<f64> {
        self.channels.get(label).copied()
    }
}

/// Read every `in_temp*_input` channel under `dir`, resolving its label from the sibling
/// `*_label` (or `*_name`) attribute. Falls back to the attribute stem when no label exists.
pub fn read_board_readings_from_dir(dir: &Path) -> BoardReadings {
    let mut out = BoardReadings::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let fname = e.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix("_input") else {
            continue;
        };
        if !stem.starts_with("in_temp") {
            continue;
        }
        let label = fs::read_to_string(dir.join(format!("{stem}_label")))
            .ok()
            .or_else(|| fs::read_to_string(dir.join(format!("{stem}_name"))).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| stem.to_string());
        let raw = fs::read_to_string(e.path()).unwrap_or_default();
        match parse_iio_temp_c(&raw) {
            Some(t) => {
                out.channels.insert(label, t);
            }
            None => {
                out.bad.insert(label);
            }
        }
    }
    out
}

/// Convenience read of one labelled channel from an IIO device directory (0 extra wakeups:
/// only called from existing low-frequency consumers such as the HBM guard).
pub fn read_iio_temp_by_label(dir: &Path, label: &str) -> Option<f64> {
    read_board_readings_from_dir(dir).temp_c(label)
}

/// Guard level with fault visibility. Ordered Nominal < Warning < Critical, `SensorFault`
/// is orthogonal and never counts as "hot".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalState {
    Nominal,
    Warning,
    Critical,
    SensorFault,
}

impl ThermalState {
    pub fn is_hot(self) -> bool {
        matches!(self, ThermalState::Warning | ThermalState::Critical)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThermalState::Nominal => "nominal",
            ThermalState::Warning => "warning",
            ThermalState::Critical => "critical",
            ThermalState::SensorFault => "sensor_fault",
        }
    }
}

/// Per-probe discrete Closed-Form CBF filter with finite-bandwidth RC thermal observer.
#[derive(Debug, Clone)]
pub struct CbfProbe {
    spec: CbfSpec,
    filt_t: Option<f64>,
    filt_dt: f64,
    u_safe: f64,
    state: ThermalState,
    fault_streak: u32,
    last_temp_c: Option<f64>,
}

impl CbfProbe {
    pub fn new(spec: CbfSpec) -> Self {
        let gamma = if spec.gamma.is_finite() {
            spec.gamma.clamp(0.05, 0.95)
        } else {
            0.40
        };
        let band_c = if spec.band_c.is_finite() && spec.band_c > 0.2 {
            spec.band_c
        } else {
            2.0
        };
        Self {
            spec: CbfSpec {
                t_max_c: spec.t_max_c,
                band_c,
                gamma,
            },
            filt_t: None,
            filt_dt: 0.0,
            u_safe: 1.0,
            state: ThermalState::Nominal,
            fault_streak: 0,
            last_temp_c: None,
        }
    }

    pub fn state(&self) -> ThermalState {
        self.state
    }

    pub fn u_safe(&self) -> f64 {
        self.u_safe
    }

    pub fn last_temp_c(&self) -> Option<f64> {
        self.last_temp_c
    }

    pub fn filtered_temp_c(&self) -> Option<f64> {
        self.filt_t
    }

    /// Observe one raw sample and update the closed-form CBF ceiling `u_safe in [0.0, 1.0]`.
    ///
    /// - Valid temperature updates the first-order RC observer (`alpha = 0.5`) to reject `0.1 °C`
    ///   ADC quantization noise, then evaluates `u_max(h, dT)` directly via KKT clamp.
    /// - Missing/invalid readings hold the existing `u_safe` ceiling (never failing open!) and
    ///   transition observability `state` to `SensorFault` after `SENSOR_FAULT_SAMPLES` ticks.
    /// - First valid reading after `SensorFault` re-anchors `filt_t = temp` directly so a hot
    ///   recovery sample immediately enforces `h <= 0 => u_safe = 0` with zero blind window.
    pub fn observe(&mut self, sample: ProbeSample) -> (ThermalState, f64) {
        let temp = match sample {
            ProbeSample::Temp(t) if t.is_finite() && (TEMP_MIN_C..=TEMP_MAX_C).contains(&t) => t,
            _ => {
                self.fault_streak = self.fault_streak.saturating_add(1);
                if self.fault_streak >= SENSOR_FAULT_SAMPLES {
                    self.state = ThermalState::SensorFault;
                }
                return (self.state, self.u_safe);
            }
        };

        let recovering_from_fault = self.state == ThermalState::SensorFault;
        self.fault_streak = 0;
        self.last_temp_c = Some(temp);

        let (t_est, dt_est) = match self.filt_t {
            Some(prev_t) if !recovering_from_fault => {
                // Bounded-slew RC derivative + SAC305 asymmetric thermal LPF: fast attack (`0.68`)
                // on heating surges, slow decay (`0.38`) on cooling relaxation.
                let raw_dt = (temp - prev_t).clamp(-8.0, 8.0);
                let alpha = if temp > prev_t { 0.58 } else { 0.38 };
                let dt = 0.5 * self.filt_dt + 0.5 * raw_dt;
                let t = prev_t + alpha * (temp - prev_t);
                (t, dt)
            }
            _ => (temp, 0.0),
        };
        self.filt_t = Some(t_est);
        self.filt_dt = dt_est;

        let h = self.spec.t_max_c - t_est;
        let denom = (self.spec.gamma * self.spec.band_c).max(1e-6);
        let u_max = ((self.spec.gamma * h - dt_est.max(0.0)) / denom).clamp(0.0, 1.0);
        self.u_safe = u_max;

        self.state = if h <= 0.0 || u_max <= 0.0 {
            ThermalState::Critical
        } else if u_max < 1.0 {
            ThermalState::Warning
        } else {
            ThermalState::Nominal
        };
        (self.state, self.u_safe)
    }
}

/// Derived guard report for all key probes; also the JSON published for settings/tuned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThermalReport {
    pub usb_conn_c: Option<f64>,
    pub usb_conn_state: ThermalState,
    pub flash_c: Option<f64>,
    pub flash_state: ThermalState,
    pub skin_c: Option<f64>,
    pub skin_state: ThermalState,
    pub ufs_c: Option<f64>,
    pub ufs_state: ThermalState,
    pub wlan_c: Option<f64>,
    pub wlan_state: ThermalState,
    /// USB-C receptacle critical -> stop charging (`HQ_PROP_CHARGING_ENABLE = 0`).
    pub charge_blocked: bool,
    /// Continuous CBF torch brightness ceiling in percent (`0..=100`).
    pub torch_cap_pct: u8,
    /// HBM brightness cap (`0..=2`) for `tb520fu-tuned` to take `min()` against.
    pub hbm_cap: u8,
    #[serde(default)]
    pub alert: Option<String>,
    /// Every channel read this round (all 15 PMIC NTC / die probes), for observability.
    #[serde(default)]
    pub channels: BTreeMap<String, f64>,
}

impl ThermalReport {
    /// All-nominal report used before the first sample (never blocks anything).
    pub fn nominal() -> Self {
        Self {
            usb_conn_c: None,
            usb_conn_state: ThermalState::Nominal,
            flash_c: None,
            flash_state: ThermalState::Nominal,
            skin_c: None,
            skin_state: ThermalState::Nominal,
            ufs_c: None,
            ufs_state: ThermalState::Nominal,
            wlan_c: None,
            wlan_state: ThermalState::Nominal,
            charge_blocked: false,
            torch_cap_pct: 100,
            hbm_cap: 2,
            alert: None,
            channels: BTreeMap::new(),
        }
    }
}

/// All five guarded probes driven by Closed-Form CBF filters plus the outer USB-C hard fuse.
pub struct ThermalGuard {
    pub usb: CbfProbe,
    pub flash: CbfProbe,
    pub skin: CbfProbe,
    pub ufs: CbfProbe,
    pub wlan: CbfProbe,
    /// Outer orthogonal hard fuse for binary USB-C charging cutoff:
    /// once `h_usb <= 0` trips `charge_blocked`, it never clears across `SensorFault`,
    /// releasing only when a valid filtered USB-C temperature cools back to `<= T_max - 0.5 * band_c` (`54.0 °C`).
    charge_blocked_latched: bool,
}

impl Default for ThermalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ThermalGuard {
    pub fn new() -> Self {
        Self {
            usb: CbfProbe::new(USBC_CBF),
            flash: CbfProbe::new(FLASH_CBF),
            skin: CbfProbe::new(SKIN_CBF),
            ufs: CbfProbe::new(UFS_CBF),
            wlan: CbfProbe::new(WLAN_CBF),
            charge_blocked_latched: false,
        }
    }

    pub fn observe(&mut self, readings: &BoardReadings) -> ThermalReport {
        let (usb_state, _) = self.usb.observe(readings.probe(LABEL_USB_CONN));
        let (flash_state, flash_u) = self.flash.observe(readings.probe(LABEL_FLASH));
        let (skin_state, skin_u) = self.skin.observe(readings.probe(LABEL_SKIN));
        let (ufs_state, _) = self.ufs.observe(readings.probe(LABEL_UFS));
        let (wlan_state, _) = self.wlan.observe(readings.probe(LABEL_WLAN));

        let usb_clear_c = USBC_CBF.t_max_c - 0.5 * USBC_CBF.band_c;
        if usb_state == ThermalState::Critical {
            self.charge_blocked_latched = true;
        } else if self.charge_blocked_latched
            && usb_state != ThermalState::SensorFault
            && readings.temp_c(LABEL_USB_CONN).is_some()
            && self.usb.filtered_temp_c().is_some_and(|t| t <= usb_clear_c)
        {
            self.charge_blocked_latched = false;
        }

        // Flash SensorFault caps unmonitored LED power at <= 50% while preserving stricter prior CBF clamps (e.g. 0%).
        let eff_flash_u = if flash_state == ThermalState::SensorFault {
            flash_u.min(0.5)
        } else {
            flash_u
        };
        let torch_cap_pct = (eff_flash_u * 100.0).round().clamp(0.0, 100.0) as u8;
        let hbm_cap = if skin_u <= 0.0 {
            0
        } else if skin_u < 1.0 {
            1
        } else {
            2
        };

        ThermalReport {
            usb_conn_c: readings.temp_c(LABEL_USB_CONN),
            usb_conn_state: usb_state,
            flash_c: readings.temp_c(LABEL_FLASH),
            flash_state,
            skin_c: readings.temp_c(LABEL_SKIN),
            skin_state,
            ufs_c: readings.temp_c(LABEL_UFS),
            ufs_state,
            wlan_c: readings.temp_c(LABEL_WLAN),
            wlan_state,
            charge_blocked: self.charge_blocked_latched,
            torch_cap_pct,
            hbm_cap,
            alert: compose_alert(
                readings,
                usb_state,
                flash_state,
                skin_state,
                ufs_state,
                wlan_state,
                torch_cap_pct,
            ),
            channels: readings.channels.clone(),
        }
    }
}

fn compose_alert(
    readings: &BoardReadings,
    usb: ThermalState,
    flash: ThermalState,
    skin: ThermalState,
    ufs: ThermalState,
    wlan: ThermalState,
    torch_cap_pct: u8,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let fmt = |label: &str, readings: &BoardReadings| match readings.temp_c(label) {
        Some(t) => format!(" ({t:.1}°C)"),
        None => String::new(),
    };
    match usb {
        ThermalState::Critical => parts.push(format!(
            "USB-C 接口过热{}：已停止充电",
            fmt(LABEL_USB_CONN, readings)
        )),
        ThermalState::Warning => parts.push(format!(
            "USB-C 接口温度偏高{}",
            fmt(LABEL_USB_CONN, readings)
        )),
        ThermalState::SensorFault => parts.push("USB-C 热敏探头不可用".into()),
        ThermalState::Nominal => {}
    }
    match flash {
        ThermalState::Critical => parts.push(format!(
            "闪光灯过热{}：手电筒已关闭",
            fmt(LABEL_FLASH, readings)
        )),
        ThermalState::Warning => parts.push(format!(
            "闪光灯过温{}：亮度限制 {torch_cap_pct}%",
            fmt(LABEL_FLASH, readings)
        )),
        ThermalState::SensorFault => parts.push(format!(
            "闪光灯热敏探头不可用：亮度限制 {torch_cap_pct}%"
        )),
        ThermalState::Nominal => {}
    }
    match skin {
        ThermalState::Critical => parts.push(format!(
            "外壳体感过热{}：HBM 已关闭",
            fmt(LABEL_SKIN, readings)
        )),
        ThermalState::Warning => parts.push(format!(
            "外壳体感偏高{}：HBM 降至 1 档",
            fmt(LABEL_SKIN, readings)
        )),
        ThermalState::SensorFault => parts.push("外壳体感热敏探头不可用".into()),
        ThermalState::Nominal => {}
    }
    match ufs {
        ThermalState::Critical => parts.push(format!(
            "UFS 闪存温度过高{}",
            fmt(LABEL_UFS, readings)
        )),
        ThermalState::Warning => parts.push(format!(
            "UFS 闪存温度偏高{}",
            fmt(LABEL_UFS, readings)
        )),
        ThermalState::SensorFault => parts.push("UFS 热敏探头不可用".into()),
        ThermalState::Nominal => {}
    }
    match wlan {
        ThermalState::Critical => parts.push(format!(
            "无线网卡温度过高{}",
            fmt(LABEL_WLAN, readings)
        )),
        ThermalState::Warning => parts.push(format!(
            "无线网卡温度偏高{}",
            fmt(LABEL_WLAN, readings)
        )),
        ThermalState::SensorFault => parts.push("无线网卡热敏探头不可用".into()),
        ThermalState::Nominal => {}
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("；"))
    }
}

static STATE_SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically publish the guard report as `0644` JSON in a `0755` directory so unprivileged
/// readers (`tb520fu-tuned`, `tb520fu-settings`) can consume it without root IPC.
pub fn write_thermal_state_file(dir: &Path, report: &ThermalReport) -> bool {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    let target = dir.join("thermal-state.json");
    if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    let Ok(s) = serde_json::to_string(report) else {
        return false;
    };
    let seq = STATE_SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp: PathBuf = dir.join(format!("thermal-state.json.tmp.{}.{seq}", std::process::id()));
    let wrote = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(s.as_bytes())?;
            f.sync_all()
        })
        .is_ok();
    if wrote {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        if fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        true
    } else {
        let _ = fs::remove_file(&tmp);
        false
    }
}

/// Read back a published state file (supports both `ThermalReport` and `tb520fu-hwd` `ThermalSnapshot`).
pub fn read_thermal_state_file(path: &Path) -> Option<ThermalReport> {
    let candidate = if path.exists() {
        path
    } else if path == Path::new(THERMAL_STATE_PATH) && Path::new(HWD_THERMAL_STATE_PATH).exists() {
        Path::new(HWD_THERMAL_STATE_PATH)
    } else {
        path
    };
    let s = fs::read_to_string(candidate).ok()?;
    if let Ok(r) = serde_json::from_str::<ThermalReport>(&s) {
        return Some(r);
    }
    #[derive(Deserialize)]
    struct HwdSnapCompat {
        #[serde(default)]
        channels_c: BTreeMap<String, f64>,
        #[serde(default = "default_100")]
        torch_cap_pct: u8,
        #[serde(default = "default_true")]
        usbc_charging_allowed: bool,
        #[serde(default = "default_100")]
        skin_cap_pct: u8,
        #[serde(default)]
        sensor_fault: bool,
    }
    fn default_100() -> u8 {
        100
    }
    fn default_true() -> bool {
        true
    }
    let hwd: HwdSnapCompat = serde_json::from_str(&s).ok()?;
    let mut r = ThermalReport::nominal();
    r.usb_conn_c = hwd.channels_c.get(LABEL_USB_CONN).copied();
    r.flash_c = hwd.channels_c.get(LABEL_FLASH).copied();
    r.skin_c = hwd.channels_c.get(LABEL_SKIN).copied();
    r.ufs_c = hwd.channels_c.get(LABEL_UFS).copied();
    r.wlan_c = hwd.channels_c.get(LABEL_WLAN).copied();
    r.charge_blocked = !hwd.usbc_charging_allowed;
    r.torch_cap_pct = hwd.torch_cap_pct.min(100);
    r.hbm_cap = if hwd.skin_cap_pct == 0 {
        0
    } else if hwd.skin_cap_pct < 100 {
        1
    } else {
        2
    };
    if hwd.sensor_fault {
        r.skin_state = ThermalState::SensorFault;
    } else if r.hbm_cap == 0 {
        r.skin_state = ThermalState::Critical;
    } else if r.hbm_cap == 1 {
        r.skin_state = ThermalState::Warning;
    }
    if r.charge_blocked {
        r.usb_conn_state = ThermalState::Critical;
    }
    if r.torch_cap_pct == 0 {
        r.flash_state = ThermalState::Critical;
    } else if r.torch_cap_pct < 100 {
        r.flash_state = ThermalState::Warning;
    }
    r.channels = hwd.channels_c;
    Some(r)
}

/// HBM cap published by `tb520fu-safetyd` for `tb520fu-tuned`; defaults to 2 (no extra cap).
pub fn safetyd_hbm_cap_from(path: &Path) -> u8 {
    read_thermal_state_file(path)
        .map(|r| r.hbm_cap.min(2))
        .unwrap_or(2)
}

#[cfg(test)]
mod c7_thermal_tests {
    use super::*;

    fn td(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-c7-thermal-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_iio_temp_rejects_garbage_and_out_of_range() {
        assert_eq!(parse_iio_temp_c("37600\n"), Some(37.6));
        assert_eq!(parse_iio_temp_c("0"), Some(0.0));
        assert_eq!(parse_iio_temp_c("-10500"), Some(-10.5));
        assert_eq!(parse_iio_temp_c("150000"), Some(150.0));
        assert_eq!(parse_iio_temp_c("200000"), None);
        assert_eq!(parse_iio_temp_c("-50000"), None);
        assert_eq!(parse_iio_temp_c("not-a-number"), None);
        assert_eq!(parse_iio_temp_c(""), None);
    }

    #[test]
    fn reader_discovers_channels_by_label_and_flags_bad_values() {
        let dir = td("reader");
        // Normal channel with `in_temp<N>_label`.
        fs::write(dir.join("in_temp747_input"), "37600\n").unwrap();
        fs::write(dir.join("in_temp747_label"), "pm8550b_usb1_conn_therm\n").unwrap();
        // Alternate `_name` attribute shape (older IIO channel naming).
        fs::write(dir.join("in_temp0_input"), "-2500\n").unwrap();
        fs::write(dir.join("in_temp0_name"), "pm8550_quiet_therm\n").unwrap();
        // Unparseable value -> Invalid sample, not silently dropped.
        fs::write(dir.join("in_temp74b_input"), "garbage\n").unwrap();
        fs::write(dir.join("in_temp74b_label"), "pm8550b_ufs_therm\n").unwrap();
        // Out-of-range value -> Invalid as well.
        fs::write(dir.join("in_temp145_input"), "999000\n").unwrap();
        fs::write(dir.join("in_temp145_label"), "pm8550_cam_flash_therm\n").unwrap();
        // Channel without any label falls back to the attribute stem.
        fs::write(dir.join("in_temp9_input"), "31000\n").unwrap();
        // Voltage channels must be ignored.
        fs::write(dir.join("in_temp1_input"), "1800000\n").unwrap();
        fs::write(dir.join("in_temp1_label"), "pm8550_vref_1p25\n").unwrap();
        fs::write(dir.join("in_voltage0_input"), "1800000\n").unwrap();
        fs::write(dir.join("in_voltage0_label"), "pm8550_ap_therm\n").unwrap();

        let r = read_board_readings_from_dir(&dir);
        assert_eq!(r.probe(LABEL_USB_CONN), ProbeSample::Temp(37.6));
        assert_eq!(r.probe(LABEL_SKIN), ProbeSample::Temp(-2.5));
        assert_eq!(r.probe(LABEL_UFS), ProbeSample::Invalid);
        assert_eq!(r.probe(LABEL_FLASH), ProbeSample::Invalid);
        assert_eq!(r.probe(LABEL_WLAN), ProbeSample::Missing);
        assert_eq!(r.probe("in_temp9"), ProbeSample::Temp(31.0));
        assert!(!r.channels.contains_key("pm8550_vref_1p25"));
        assert_eq!(read_iio_temp_by_label(&dir, LABEL_USB_CONN), Some(37.6));

        // Missing directory is an empty reading, never a panic.
        let r_missing = read_board_readings_from_dir(&dir.join("does-not-exist"));
        assert_eq!(r_missing, BoardReadings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cbf_continuous_braking_anticipates_surge_and_clamps_monotonically() {
        let mut p = CbfProbe::new(FLASH_CBF);
        // Far below onset (45 C): full 1.0 ceiling, zero intervention.
        let (st, u0) = p.observe(ProbeSample::Temp(35.0));
        assert_eq!(st, ThermalState::Nominal);
        assert_eq!(u0, 1.0);

        // Mid-band steady (50 C in [45..55]): continuous proportional ceiling ~0.5.
        let mut p_mid = CbfProbe::new(FLASH_CBF);
        let (st_m, u_m) = p_mid.observe(ProbeSample::Temp(50.0));
        assert_eq!(st_m, ThermalState::Warning);
        assert!((u_m - 0.5).abs() < 1e-6);

        // Fast positive thermal surge (42 C -> 48 C): derivative term brakes EARLIER than static 45 C!
        let mut p_surge = CbfProbe::new(FLASH_CBF);
        let _ = p_surge.observe(ProbeSample::Temp(42.0));
        let (_, u_surge) = p_surge.observe(ProbeSample::Temp(48.0));
        let mut p_static45 = CbfProbe::new(FLASH_CBF);
        let (_, u_static45) = p_static45.observe(ProbeSample::Temp(45.0));
        assert!(u_surge < u_static45, "positive dT/dt must brake earlier: {u_surge} < {u_static45}");

        // At/above T_max (55 C): u_safe = 0.0, Critical.
        let mut p_crit = CbfProbe::new(FLASH_CBF);
        let (st_c, u_c) = p_crit.observe(ProbeSample::Temp(56.0));
        assert_eq!(st_c, ThermalState::Critical);
        assert_eq!(u_c, 0.0);
    }

    #[test]
    fn missing_invalid_extreme_and_negative_readings_are_fail_closed() {
        let mut g = CbfProbe::new(FLASH_CBF);
        assert_eq!(g.observe(ProbeSample::Temp(-15.0)).0, ThermalState::Nominal);
        let _ = g.observe(ProbeSample::Temp(44.0));
        let (st, u_warm) = g.observe(ProbeSample::Temp(50.0));
        assert_eq!(st, ThermalState::Warning);
        assert!(u_warm < 1.0 && u_warm > 0.0);

        // Missing/NaN/out-of-range samples preserve prior u_safe ceiling and enter SensorFault after 4 ticks.
        for _ in 0..(SENSOR_FAULT_SAMPLES - 1) {
            let (s, u) = g.observe(ProbeSample::Missing);
            assert_eq!(s, ThermalState::Warning);
            assert_eq!(u, u_warm);
        }
        assert_eq!(g.observe(ProbeSample::Missing), (ThermalState::SensorFault, u_warm));
        assert_eq!(g.observe(ProbeSample::Temp(f64::NAN)), (ThermalState::SensorFault, u_warm));
        assert_eq!(g.observe(ProbeSample::Temp(250.0)), (ThermalState::SensorFault, u_warm));

        // Hot post-fault sample re-anchors immediately to Critical (u_safe = 0.0) with zero Nominal blind window!
        assert_eq!(g.observe(ProbeSample::Temp(58.0)), (ThermalState::Critical, 0.0));
        // Cool post-fault sample recovers cleanly once cooled.
        for _ in 0..SENSOR_FAULT_SAMPLES {
            g.observe(ProbeSample::Invalid);
        }
        assert_eq!(g.observe(ProbeSample::Temp(34.0)), (ThermalState::Nominal, 1.0));
    }

    #[test]
    fn aggregate_cbf_guard_holds_latches_across_sensor_fault_and_hot_recovery() {
        let mut readings = BoardReadings::default();
        readings.channels.insert(LABEL_USB_CONN.into(), 60.0);
        readings.channels.insert(LABEL_FLASH.into(), 50.0);
        readings.channels.insert(LABEL_SKIN.into(), 44.0);
        readings.channels.insert(LABEL_UFS.into(), 75.0);
        readings.channels.insert(LABEL_WLAN.into(), 45.0);
        readings.channels.insert(LABEL_DIE_PM8550.into(), 40.0);

        let mut guard = ThermalGuard::new();
        let mut report = guard.observe(&readings);
        assert_eq!(report.usb_conn_state, ThermalState::Critical);
        assert!(report.charge_blocked);
        assert_eq!(report.flash_state, ThermalState::Warning);
        assert_eq!(report.torch_cap_pct, 50);
        assert_eq!(report.skin_state, ThermalState::Critical);
        assert_eq!(report.hbm_cap, 0);
        assert_eq!(report.ufs_state, ThermalState::Warning);
        assert_eq!(report.wlan_state, ThermalState::Nominal);
        let alert = report.alert.as_deref().unwrap_or_default();
        assert!(alert.contains("USB-C 接口过热"), "{alert}");
        assert!(alert.contains("闪光灯过温"), "{alert}");
        assert!(alert.contains("HBM 已关闭"), "{alert}");
        assert!(alert.contains("UFS 闪存温度偏高"), "{alert}");
        assert_eq!(report.channels.len(), 6);

        // Sensor loss across all probes: charge_blocked stays true, skin hbm_cap stays 0, flash caps <= 50%.
        let lost = BoardReadings::default();
        for _ in 0..SENSOR_FAULT_SAMPLES {
            report = guard.observe(&lost);
        }
        assert_eq!(report.usb_conn_state, ThermalState::SensorFault);
        assert!(report.charge_blocked);
        assert_eq!(report.skin_state, ThermalState::SensorFault);
        assert_eq!(report.hbm_cap, 0);
        assert_eq!(report.flash_state, ThermalState::SensorFault);
        assert!(report.torch_cap_pct <= 50);

        // Hot recovery immediately re-anchors Critical without failing open!
        let mut hot_back = BoardReadings::default();
        hot_back.channels.insert(LABEL_USB_CONN.into(), 62.0);
        hot_back.channels.insert(LABEL_FLASH.into(), 60.0);
        hot_back.channels.insert(LABEL_SKIN.into(), 46.0);
        report = guard.observe(&hot_back);
        assert!(report.charge_blocked);
        assert_eq!(report.torch_cap_pct, 0);
        assert_eq!(report.hbm_cap, 0);

        // Sustained cooling below release horizon clears caps smoothly.
        let mut cooled = BoardReadings::default();
        cooled.channels.insert(LABEL_USB_CONN.into(), 45.0);
        cooled.channels.insert(LABEL_FLASH.into(), 35.0);
        cooled.channels.insert(LABEL_SKIN.into(), 38.0);
        for _ in 0..4 {
            report = guard.observe(&cooled);
        }
        assert!(!report.charge_blocked);
        assert_eq!(report.torch_cap_pct, 100);
        assert_eq!(report.hbm_cap, 2);
    }

    #[test]
    fn state_file_roundtrip_is_world_readable_and_tuned_hbm_cap_reads_back() {
        let dir = td("state");
        let mut report = ThermalReport::nominal();
        report.hbm_cap = 1;
        report.skin_c = Some(42.0);
        report.channels.insert(LABEL_SKIN.into(), 42.0);
        assert!(write_thermal_state_file(&dir, &report));

        let path = dir.join("thermal-state.json");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o755);

        let back = read_thermal_state_file(&path).unwrap();
        assert_eq!(back, report);
        assert_eq!(safetyd_hbm_cap_from(&path), 1);

        // Missing or corrupt state file falls back to "no extra cap" / None.
        assert_eq!(safetyd_hbm_cap_from(&dir.join("absent.json")), 2);
        fs::write(dir.join("thermal-state.json"), "{not json").unwrap();
        assert_eq!(safetyd_hbm_cap_from(&path), 2);
        assert!(read_thermal_state_file(&path).is_none());

        // Out-of-range hbm_cap is clamped to the 0..=2 HBM domain.
        let mut weird = ThermalReport::nominal();
        weird.hbm_cap = 9;
        assert!(write_thermal_state_file(&dir, &weird));
        assert_eq!(safetyd_hbm_cap_from(&path), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nominal_report_is_inert_and_roundtrips_through_json() {
        let r = ThermalReport::nominal();
        assert!(!r.charge_blocked);
        assert_eq!(r.torch_cap_pct, 100);
        assert_eq!(r.hbm_cap, 2);
        assert!(r.alert.is_none());
        let js = serde_json::to_string(&r).unwrap();
        let back: ThermalReport = serde_json::from_str(&js).unwrap();
        assert_eq!(back, r);
        // Older / partial JSON tolerates absent optional fields.
        let minimal = r#"{"usb_conn_c":null,"usb_conn_state":"nominal","flash_c":null,"flash_state":"nominal","skin_c":null,"skin_state":"nominal","ufs_c":null,"ufs_state":"nominal","wlan_c":null,"wlan_state":"nominal","charge_blocked":false,"torch_cap_pct":100,"hbm_cap":2}"#;
        let parsed: ThermalReport = serde_json::from_str(minimal).unwrap();
        assert!(parsed.alert.is_none() && parsed.channels.is_empty());
    }
}
