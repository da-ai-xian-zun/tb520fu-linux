// SPDX-License-Identifier: MIT
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::sync_util::lock_unpoison;

const HW_CONF_PATH: &str = "/var/lib/tb520fu/hardware.json";
const SAFETY_CONF_PATH: &str = "/var/lib/tb520fu/safety.json";
const TUNED_CONF_PATH: &str = "/var/lib/tb520fu/tuned.json";

/// Lenovo/Huaqin SM8650 ADSP `0x60` (`BC_GENERIC_PROP_*`) battery properties exposed via
/// `/sys/bus/auxiliary/devices/pmic_glink.power-supply.*/lenovo_qi_{prop,value}`.
/// Note: Lenovo firmware hard-disables standard Qualcomm `0x48` charge limit (`msg.enable = 0` in
/// stock `qti_battery_charger.c`), leaving `qcom-battmgr-bat/charge_control_end_threshold` at an
/// unused default of `80`. Real charge protection on TB520FU uses `HQ_PROP_PROTECTION_SETTING*`.
pub const HQ_PROP_CHARGING_ENABLE: i32 = 28;
pub const HQ_PROP_PROTECTION_SETTING: i32 = 29;
pub const HQ_PROP_PROTECTION_SETTING_EU: i32 = 30;
pub const HQ_PROP_RECHARGE_SETTING: i32 = 31;
pub const HQ_PROP_BATTERY_MAINTENANCE: i32 = 32;
pub const HQ_PROP_BATTERY_MAINTENANCE20: i32 = 33;
pub const HQ_PROP_BATTERY_CV: i32 = 37;

pub const BYPASS_CHARGE_LIMIT_PCT: u8 = 90;

const HQ_SYSFS_DEVICES: &str = "/sys/bus/auxiliary/devices";

/// Thread-safe, mutex-serialized accessor for `pmic_glink.power-supply.*/lenovo_qi_{prop,value}`
/// shared between battery protection/maintenance controls and stylus Qi wireless charging so
/// two threads can never interleave selector (`lenovo_qi_prop`) and data (`lenovo_qi_value`) I/O.
pub struct LenovoHqSysfs {
    dir: Mutex<Option<PathBuf>>,
    devices_root: PathBuf,
    #[cfg(test)]
    fail_prop: Mutex<Option<i32>>,
}

impl Default for LenovoHqSysfs {
    fn default() -> Self {
        Self::new()
    }
}

impl LenovoHqSysfs {
    pub fn new() -> Self {
        Self {
            dir: Mutex::new(None),
            devices_root: PathBuf::from(HQ_SYSFS_DEVICES),
            #[cfg(test)]
            fail_prop: Mutex::new(None),
        }
    }

    fn is_stale_error(err: &std::io::Error) -> bool {
        matches!(err.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENODEV))
            || err.kind() == std::io::ErrorKind::NotFound
    }

    fn resolve_dir_locked(slot: &mut Option<PathBuf>, root: &Path) -> Option<PathBuf> {
        // ADSP SSR / pmic_glink rebind can renumber `pmic_glink.power-supply.0` -> `.1`.
        // Drop a cached path that no longer exists so the next access re-probes.
        if slot.as_ref().is_some_and(|p| !p.is_dir()) {
            *slot = None;
        }
        if slot.is_none() {
            if let Ok(entries) = fs::read_dir(root) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|s| s.starts_with("pmic_glink.power-supply."))
                        && p.join("lenovo_qi_value").exists()
                    {
                        *slot = Some(p);
                        break;
                    }
                }
            }
        }
        slot.clone()
    }

    fn set_once(&self, prop: i32, value: i32) -> bool {
        #[cfg(test)]
        {
            let fail = lock_unpoison(&self.fail_prop);
            if *fail == Some(prop) {
                return false;
            }
        }
        let mut guard = lock_unpoison(&self.dir);
        let Some(d) = Self::resolve_dir_locked(&mut guard, &self.devices_root) else {
            return false;
        };
        if let Err(err) = fs::write(d.join("lenovo_qi_prop"), prop.to_string()) {
            if Self::is_stale_error(&err) {
                *guard = None;
            }
            return false;
        }
        if let Err(err) = fs::write(d.join("lenovo_qi_value"), value.to_string()) {
            if Self::is_stale_error(&err) {
                *guard = None;
            }
            return false;
        }
        true
    }

    fn get_once(&self, prop: i32) -> Option<i32> {
        let mut guard = lock_unpoison(&self.dir);
        let d = Self::resolve_dir_locked(&mut guard, &self.devices_root)?;
        if let Err(err) = fs::write(d.join("lenovo_qi_prop"), prop.to_string()) {
            if Self::is_stale_error(&err) {
                *guard = None;
            }
            return None;
        }
        match fs::read_to_string(d.join("lenovo_qi_value")) {
            Ok(s) => s.trim().parse::<i32>().ok(),
            Err(err) => {
                if Self::is_stale_error(&err) {
                    *guard = None;
                }
                None
            }
        }
    }

    pub fn set(&self, prop: i32, value: i32) -> bool {
        for _ in 0..12 {
            if self.set_once(prop, value) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        false
    }

    pub fn get(&self, prop: i32) -> Option<i32> {
        for _ in 0..12 {
            if let Some(v) = self.get_once(prop) {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        None
    }

    pub fn set_pen_attached(&self, attached: bool) {
        let mut guard = lock_unpoison(&self.dir);
        if let Some(d) = Self::resolve_dir_locked(&mut guard, &self.devices_root) {
            if let Err(err) = fs::write(
                d.join("pen_attached"),
                if attached { "1\n" } else { "0\n" },
            ) {
                if Self::is_stale_error(&err) {
                    *guard = None;
                }
            }
        }
    }
}

fn default_power_profile() -> String {
    "balanced".into()
}

pub fn normalize_power_profile(s: &str) -> &'static str {
    match s.trim() {
        "power-saver" | "powersave" => "power-saver",
        "performance" => "performance",
        _ => "balanced",
    }
}

fn default_high_refresh() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConf {
    pub charge_limit: u8,
    #[serde(default)]
    pub battery_maintenance: bool,
    #[serde(default = "default_power_profile")]
    pub power_profile: String,
    #[serde(default = "default_high_refresh")]
    pub high_refresh: bool,
}

impl Default for HardwareConf {
    fn default() -> Self {
        Self {
            charge_limit: 100,
            battery_maintenance: false,
            power_profile: default_power_profile(),
            high_refresh: true,
        }
    }
}

impl HardwareConf {
    /// Load persisted `/var/lib/tb520fu/hardware.json`, or probe ADSP `HQ_PROP_PROTECTION_SETTING`
    /// (`095100` -> `100`, `085090` -> `90`) when no config exists yet (with Lenovo's long-charge
    /// `battery_maintenance` disabled by default). Returns `(conf, from_disk)`.
    pub fn load_or_probe(hq: &LenovoHqSysfs) -> (Self, bool) {
        if let Ok(s) = fs::read_to_string(HW_CONF_PATH) {
            if let Ok(mut parsed) = serde_json::from_str::<Self>(&s) {
                parsed.charge_limit = normalize_charge_limit(parsed.charge_limit);
                parsed.power_profile = normalize_power_profile(&parsed.power_profile).into();
                return (parsed, true);
            }
        }
        let probed = hq
            .get(HQ_PROP_PROTECTION_SETTING)
            .and_then(decode_protection_limit)
            .unwrap_or(100);
        (
            Self {
                charge_limit: probed,
                battery_maintenance: false,
                power_profile: default_power_profile(),
                high_refresh: true,
            },
            false,
        )
    }

    pub fn save(&self) {
        save_json_atomic(HW_CONF_PATH, self);
    }
}

fn save_json_atomic<T: Serialize>(path: &str, val: &T) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = Path::new(path);
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        return;
    }
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string_pretty(val) {
        let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = PathBuf::from(format!("{path}.tmp.{}.{seq}", std::process::id()));
        let wrote = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(s.as_bytes())?;
                f.sync_all()
            })
            .is_ok();
        if wrote {
            if fs::rename(&tmp, p).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

#[cfg(test)]
mod fix04_hw_tests {
    use super::*;

    #[test]
    fn save_json_atomic_refuses_symlink_overwrite() {
        let dir = std::env::temp_dir().join(format!("tb520fu-fix04-hw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep-me").unwrap();
        let link = dir.join("safety.json");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        save_json_atomic(link.to_str().unwrap(), &SafetyConf::default());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Persisted state owned exclusively by `tb520fu-safetyd` (`/var/lib/tb520fu/safety.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyConf {
    pub charge_limit: u8,
    #[serde(default)]
    pub battery_maintenance: bool,
}

impl Default for SafetyConf {
    fn default() -> Self {
        Self {
            charge_limit: BYPASS_CHARGE_LIMIT_PCT,
            battery_maintenance: false,
        }
    }
}

impl SafetyConf {
    pub fn load_or_migrate(hq: &LenovoHqSysfs) -> (Self, bool) {
        if let Ok(s) = fs::read_to_string(SAFETY_CONF_PATH) {
            if let Ok(mut parsed) = serde_json::from_str::<Self>(&s) {
                parsed.charge_limit = normalize_charge_limit(parsed.charge_limit);
                return (parsed, true);
            }
        }
        // Migrate cleanly from legacy monolithic `hardware.json` if present
        let (legacy, had_legacy) = HardwareConf::load_or_probe(hq);
        let conf = Self {
            charge_limit: normalize_charge_limit(legacy.charge_limit),
            battery_maintenance: legacy.battery_maintenance,
        };
        if had_legacy {
            conf.save();
        }
        (conf, had_legacy)
    }

    pub fn save(&self) {
        save_json_atomic(SAFETY_CONF_PATH, self);
    }
}

/// Persisted state owned exclusively by `tb520fu-tuned` (`/var/lib/tb520fu/tuned.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunedConf {
    #[serde(default = "default_power_profile")]
    pub power_profile: String,
    #[serde(default = "default_high_refresh")]
    pub high_refresh: bool,
}

impl Default for TunedConf {
    fn default() -> Self {
        Self {
            power_profile: default_power_profile(),
            high_refresh: true,
        }
    }
}

impl TunedConf {
    pub fn load_or_migrate() -> Self {
        if let Ok(s) = fs::read_to_string(TUNED_CONF_PATH) {
            if let Ok(mut parsed) = serde_json::from_str::<Self>(&s) {
                parsed.power_profile = normalize_power_profile(&parsed.power_profile).into();
                return parsed;
            }
        }
        // Migrate cleanly from legacy monolithic `hardware.json` if present
        if let Ok(s) = fs::read_to_string(HW_CONF_PATH) {
            if let Ok(legacy) = serde_json::from_str::<HardwareConf>(&s) {
                let conf = Self {
                    power_profile: normalize_power_profile(&legacy.power_profile).into(),
                    high_refresh: legacy.high_refresh,
                };
                conf.save();
                return conf;
            }
        }
        let conf = Self::default();
        conf.save();
        conf
    }

    pub fn save(&self) {
        save_json_atomic(TUNED_CONF_PATH, self);
    }
}

#[inline]
pub fn normalize_charge_limit(limit: u8) -> u8 {
    if limit < 100 {
        limit.clamp(60, 95)
    } else {
        100
    }
}

/// Encode `(encoded_rrrmmm, recharge_start_pct)` for Lenovo `HQ_PROP_PROTECTION_SETTING*`:
/// - `90%` limit -> `(85090, 85)` (`085090` = recharge at 85%, stop/bypass at 90%)
/// - `80%` limit -> `(75080, 75)` (`075080` = recharge at 75%, stop/bypass at 80%)
/// - `100%` normal -> `(95100, 95)` (`095100` = recharge at 95%, full at 100%)
#[inline]
pub fn encode_protection_setting(limit: u8) -> (i32, i32) {
    let stop = normalize_charge_limit(limit) as i32;
    let start = (stop - 5).max(50);
    (start * 1000 + stop, start)
}

#[inline]
pub fn decode_protection_limit(raw: i32) -> Option<u8> {
    if raw <= 0 {
        return None;
    }
    let stop = raw % 1000;
    if (50..=100).contains(&stop) {
        Some(normalize_charge_limit(stop as u8))
    } else {
        None
    }
}

/// Apply 90% / 100% battery charge protection ("旁路供电") to Lenovo ADSP firmware
/// (`HQ_PROP_PROTECTION_SETTING`, `HQ_PROP_PROTECTION_SETTING_EU`, `HQ_PROP_RECHARGE_SETTING`),
/// and mirror the target value onto standard sysfs `charge_control_end_threshold` for consistency.
///
/// `charge_blocked` is the latched USB-C over-temperature stop (`ThermalGuard`): when true,
/// or when the primary `prop 29` protection setting fails to write, charging (`prop 28 = 1`)
/// is never re-enabled. Callers must re-assert `prop 28 = 0` when `charge_blocked` is true.
pub fn apply_charge_limit(hq: &LenovoHqSysfs, limit: u8, charge_blocked: bool) -> bool {
    let normalized = normalize_charge_limit(limit);
    let (encoded, recharge_start) = encode_protection_setting(normalized);

    let adsp_wrote = hq.set(HQ_PROP_PROTECTION_SETTING, encoded);
    if !adsp_wrote {
        // Never open charging when the ADSP reject/ignored the 90% protection setting.
        return false;
    }
    let _ = hq.set(HQ_PROP_PROTECTION_SETTING_EU, encoded);
    let _ = hq.set(HQ_PROP_RECHARGE_SETTING, recharge_start);

    // Ensure charging itself remains enabled (`prop 28 = 1`) only when writing the protection
    // setting succeeded and USB-C over-temperature is not latched.
    if !charge_blocked {
        let _ = hq.set(HQ_PROP_CHARGING_ENABLE, 1);
    }

    let candidates = [
        "/sys/class/power_supply/qcom-battmgr-bat/charge_control_end_threshold",
        "/sys/class/power_supply/battery/charge_control_end_threshold",
        "/sys/class/power_supply/qcom-battmgr-bat/charge_stop_threshold",
    ];
    for path in candidates {
        if Path::new(path).exists() {
            let _ = fs::write(path, format!("{normalized}\n"));
        }
    }
    true
}

/// Apply the charge limit and unconditionally re-assert a latched USB-C over-temperature
/// charging stop afterwards — deliberately outside any `if applied` branch, because a failed
/// `prop 29` write (`applied == false`) must still force `HQ_PROP_CHARGING_ENABLE = 0`.
pub fn apply_charge_limit_preserving_stop(
    hq: &LenovoHqSysfs,
    limit: u8,
    charge_blocked: bool,
) -> bool {
    let applied = apply_charge_limit(hq, limit, charge_blocked);
    if charge_blocked {
        let _ = hq.set(HQ_PROP_CHARGING_ENABLE, 0);
    }
    applied
}

/// Enable/disable ADSP charging entirely (`HQ_PROP_CHARGING_ENABLE`). Used by the USB-C
/// receptacle thermal guard to stop charging while the connector is critically hot; the
/// normal charge-limit path re-enables charging (`1`) when (re)applying its protection setting,
/// so callers must re-assert a latched stop after `apply_charge_limit` (e.g. across S3 resume).
pub fn set_charging_enabled(hq: &LenovoHqSysfs, enabled: bool) -> bool {
    hq.set(HQ_PROP_CHARGING_ENABLE, i32::from(enabled))
}

/// Read back `HQ_PROP_CHARGING_ENABLE` (`Some(true)` = charging allowed).
pub fn read_charging_enabled(hq: &LenovoHqSysfs) -> Option<bool> {
    hq.get(HQ_PROP_CHARGING_ENABLE).map(|v| v != 0)
}

pub fn read_charge_limit_from_adsp(hq: &LenovoHqSysfs, fallback: u8) -> u8 {
    hq.get(HQ_PROP_PROTECTION_SETTING)
        .and_then(decode_protection_limit)
        .unwrap_or(fallback)
}

pub fn read_battery_maintenance(hq: &LenovoHqSysfs) -> (bool, i32) {
    let maint = hq.get(HQ_PROP_BATTERY_MAINTENANCE).unwrap_or(0) != 0
        || hq.get(HQ_PROP_BATTERY_MAINTENANCE20).unwrap_or(0) != 0;
    let cv_mv = hq.get(HQ_PROP_BATTERY_CV).unwrap_or(0);
    (maint, cv_mv)
}

pub fn set_battery_maintenance(hq: &LenovoHqSysfs, enabled: bool) -> bool {
    let v = i32::from(enabled);
    let ok1 = hq.set(HQ_PROP_BATTERY_MAINTENANCE, v);
    let ok2 = hq.set(HQ_PROP_BATTERY_MAINTENANCE20, v);
    ok1 || ok2
}

fn find_flash_v4l_subdevs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/video4linux") else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("v4l-subdev") {
            continue;
        }
        let sub_name = fs::read_to_string(e.path().join("name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if sub_name.contains("flash")
            || sub_name.contains("torch")
            || sub_name.contains("lm364")
            || sub_name.contains("aw365")
            || sub_name.contains("pm8550b")
        {
            out.push(PathBuf::from(format!("/dev/{s}")));
        }
    }
    out.sort();
    out
}

/// V4L2 `intensity_torch_mode` value for a derate percentage (`100%` -> `100000`, `50%` -> `50000`).
pub fn torch_v4l2_intensity(pct: u8) -> u32 {
    u32::from(pct.min(100)) * 1_000
}

/// Sysfs `/sys/class/leds/*torch*|flash*/brightness` value for a derate percentage.
/// `0%` writes `0`; any non-zero level keeps at least 1 so a dimmed torch stays on.
pub fn torch_sysfs_brightness(max_b: u32, pct: u8) -> u32 {
    let pct = pct.min(100);
    if pct == 0 {
        0
    } else {
        ((max_b as u64 * u64::from(pct)) / 100).max(1) as u32
    }
}

/// Set rear camera dual-LED torch at a brightness percentage (`0` = off, `100` = full).
/// Used by the camera-flash NTC guard to derate (`50%`) or force off (`0%`) an overheated torch.
pub fn set_torch_pct(pct: u8) -> bool {
    let pct = pct.min(100);
    let intensity = torch_v4l2_intensity(pct);
    // 1. V4L2 flash subdevices (`intensity_torch_mode=...` + `led_mode=2`, or `led_mode=0`)
    let subdevs = find_flash_v4l_subdevs();
    if !subdevs.is_empty() {
        let mut any_ok = false;
        for subdev in subdevs {
            let dev_s = subdev.to_string_lossy().into_owned();
            let st = if pct > 0 {
                let mode_arg = format!("intensity_torch_mode={intensity}");
                Command::new("/usr/bin/v4l2-ctl")
                    .args(["-d", &dev_s, "-c", &mode_arg, "-c", "led_mode=2"])
                    .status()
            } else {
                Command::new("/usr/bin/v4l2-ctl")
                    .args(["-d", &dev_s, "-c", "led_mode=0"])
                    .status()
            };
            if st.is_ok_and(|s| s.success()) {
                any_ok = true;
            }
        }
        if any_ok {
            return true;
        }
    }

    // 2. Fallback: sysfs LED torch nodes
    if let Ok(entries) = fs::read_dir("/sys/class/leds") {
        let mut hit = false;
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            if (n.contains("torch") || n.contains("flash")) && !n.contains("kbd") {
                let max_b = fs::read_to_string(e.path().join("max_brightness"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(100);
                let target = torch_sysfs_brightness(max_b, pct);
                if fs::write(e.path().join("brightness"), format!("{target}\n")).is_ok() {
                    hit = true;
                }
            }
        }
        if hit {
            return true;
        }
    }
    false
}

/// Toggle rear camera dual-LED torch (`v4l-subdev*` `led_mode=2`/`0` first since camera stack holds LED sysfs,
/// falling back to `/sys/class/leds/*torch*|*flash*`).
pub fn set_torch(on: bool) -> bool {
    set_torch_pct(if on { 100 } else { 0 })
}

/// `/sys/class/leds` root used by the dual-tone camera flash nodes.
pub const LED_CLASS_DIR: &str = "/sys/class/leds";
/// `spmi-adc5-gen3` PMIC ADC exposing `pm8550_cam_flash_therm`.
pub const IIO_ADC_DIR: &str = "/sys/bus/iio/devices/iio:device0";

/// Scale a duty byte (`0..=255`) by a node's `max_brightness` (both flash nodes are 255).
pub fn led_duty_for_max(duty: u8, max_brightness: u32) -> u32 {
    if max_brightness == 0 || max_brightness == u32::from(crate::dual_led::LED_MAX_BRIGHTNESS) {
        return u32::from(duty);
    }
    let max_b = max_brightness.min(u32::from(crate::dual_led::LED_MAX_BRIGHTNESS));
    ((u32::from(duty) * max_b + 127) / 255).min(max_b)
}

/// Write the dual-tone LED duty pair under an arbitrary `class/leds` directory.
///
/// Used by `tb520fu-safetyd` (`white:flash-1` = cool, `yellow:flash-0` = warm) and by the
/// unit tests (temp dir mock). A missing node is reported through `Err` while the other
/// node is still written so a single failed LED never leaves the lamp stuck on.
pub fn write_dual_led_at(
    leds_root: &Path,
    duty: crate::dual_led::LedDuty,
) -> Result<(), String> {
    use crate::dual_led::{COOL_LED_NAME, WARM_LED_NAME};
    let mut errors = Vec::new();
    for (name, value) in [(COOL_LED_NAME, duty.cool), (WARM_LED_NAME, duty.warm)] {
        let dir = leds_root.join(name);
        let max_b = fs::read_to_string(dir.join("max_brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&m| m > 0)
            .unwrap_or(255);
        let target = led_duty_for_max(value, max_b);
        if let Err(e) = fs::write(dir.join("brightness"), format!("{target}\n")) {
            errors.push(format!("{name}: {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Apply a mixed dual-tone duty pair to the real `/sys/class/leds` flash nodes.
pub fn set_dual_led_duty(duty: crate::dual_led::LedDuty) -> bool {
    write_dual_led_at(Path::new(LED_CLASS_DIR), duty).is_ok()
}

/// Scan one IIO device directory for the channel whose `*_label` equals `label` and parse
/// its `in_temp*_input` millidegree reading. Returns `None` when the probe is absent or
/// the reading is out of the plausible NTC range (same bounds as `dual_led::TEMP_*`).
pub fn read_iio_temp_from_dir(dir: &Path, label: &str) -> Option<f64> {
    let entries = fs::read_dir(dir).ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name.strip_suffix("_label") else {
            continue;
        };
        let got = fs::read_to_string(e.path()).unwrap_or_default();
        if got.trim() != label {
            continue;
        }
        let input = dir.join(format!("{stem}_input"));
        let raw = fs::read_to_string(input).ok()?;
        return crate::dual_led::parse_iio_temp_c(&raw);
    }
    None
}

/// Read the camera-flash NTC (`pm8550_cam_flash_therm`) from the on-board `iio:device0`.
pub fn read_flash_therm_c() -> Option<f64> {
    read_iio_temp_from_dir(Path::new(IIO_ADC_DIR), crate::dual_led::LABEL_FLASH_THERM)
}

/// Pure attribute predicate identifying Waydroid `tb520fu-inputd` `/dev/uinput` clone nodes
/// mirrored onto the shared host kernel (`/sys/devices/virtual/input/*`).
///
/// Preserves genuine host virtual input devices that also live under `/sys/devices/virtual/`:
/// - Novatek SPI stylus `NVTCapacitivePen` (`phys="input/pen"`, `id/version="0000"`)
/// - BLE stylus UHID (`Lenovo Tab Pen Pro *` under `/sys/devices/virtual/misc/uhid/...`)
/// - `BlueZ * (MCS)` (`phys="<bt-mac>"`, `id/version="0000"`)
/// - `ydotoold virtual device` (`phys=""`, `name="ydotoold virtual device"`)
pub fn is_waydroid_uinput_clone_attrs(
    canon_dev_path: &str,
    name: &str,
    phys: &str,
    version: &str,
) -> bool {
    let name = name.trim();
    let phys = phys.trim();
    let version = version.trim();

    if phys.starts_with("waydroid-bridge/") || name.starts_with("waydroid-") {
        return true;
    }
    if !canon_dev_path.starts_with("/sys/devices/virtual/input/") {
        return false;
    }
    name.starts_with("Lenovo External Touch ")
        || phys == "input/ts"
        || (phys == "input/pen" && version == "0001")
        || phys.starts_with("lenovo-kb/")
        || phys.starts_with("gpio-keys/")
        || phys.starts_with("pmic_pwrkey/")
        || phys.starts_with("pmic_resin/")
        || phys.starts_with("qwerty/")
        || phys == "ALSA"
}

/// Returns `true` if `/sys/class/input/eventN/device` (`dev_dir`) is a Waydroid `uinput` clone
/// that host daemons (`tb520fu-tuned` / `tb520fu-safetyd`) must ignore to prevent host-container
/// feedback wakeups and false 120 Hz / CPU input boosts.
pub fn is_waydroid_uinput_clone(dev_dir: &Path) -> bool {
    let canon = fs::canonicalize(dev_dir)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = fs::read_to_string(dev_dir.join("name")).unwrap_or_default();
    let phys = fs::read_to_string(dev_dir.join("phys")).unwrap_or_default();
    let version = fs::read_to_string(dev_dir.join("id/version")).unwrap_or_default();
    is_waydroid_uinput_clone_attrs(&canon, &name, &phys, &version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torch_derate_scales_v4l2_intensity_and_sysfs_brightness() {
        assert_eq!(torch_v4l2_intensity(0), 0);
        assert_eq!(torch_v4l2_intensity(50), 50_000);
        assert_eq!(torch_v4l2_intensity(100), 100_000);
        assert_eq!(torch_v4l2_intensity(250), 100_000);

        assert_eq!(torch_sysfs_brightness(255, 0), 0);
        assert_eq!(torch_sysfs_brightness(255, 100), 255);
        assert_eq!(torch_sysfs_brightness(255, 50), 127);
        assert_eq!(torch_sysfs_brightness(1, 50), 1);
        assert_eq!(torch_sysfs_brightness(0, 100), 1);
        assert_eq!(torch_sysfs_brightness(255, 250), 255);
    }

    #[test]
    fn hq_sysfs_charging_enable_roundtrips() {
        let dir = temp_mock_dir("chgen");
        fs::write(dir.join("lenovo_qi_value"), "1").unwrap();
        let hq = mock_hq_with_dir(dir);
        assert!(set_charging_enabled(&hq, false));
        assert_eq!(fs::read_to_string(hq.dir.lock().unwrap().as_ref().unwrap().join("lenovo_qi_value")).unwrap(), "0");
        assert_eq!(read_charging_enabled(&hq), Some(false));
        assert!(set_charging_enabled(&hq, true));
        assert_eq!(read_charging_enabled(&hq), Some(true));
        let _ = fs::remove_dir_all(hq.dir.lock().unwrap().as_ref().unwrap());
    }

    #[test]
    fn encode_and_decode_lenovo_protection_setting() {
        assert_eq!(encode_protection_setting(BYPASS_CHARGE_LIMIT_PCT), (85_090, 85));
        assert_eq!(encode_protection_setting(80), (75_080, 75));
        assert_eq!(encode_protection_setting(100), (95_100, 95));
        assert_eq!(encode_protection_setting(60), (55_060, 55));

        assert_eq!(decode_protection_limit(95_100), Some(100));
        assert_eq!(decode_protection_limit(85_090), Some(90));
        assert_eq!(decode_protection_limit(75_080), Some(80));
        assert_eq!(decode_protection_limit(55_060), Some(60));
        assert_eq!(decode_protection_limit(0), None);
        assert_eq!(decode_protection_limit(-1), None);
    }

    fn mock_hq_with_dir(dir: PathBuf) -> LenovoHqSysfs {
        LenovoHqSysfs {
            dir: Mutex::new(Some(dir.clone())),
            devices_root: dir,
            #[cfg(test)]
            fail_prop: Mutex::new(None),
        }
    }

    fn temp_mock_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tb520fu-g31-hw-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn g31_normalize_power_profile_and_charge_limit_ranges() {
        assert_eq!(normalize_power_profile("powersave"), "power-saver");
        assert_eq!(normalize_power_profile(" power-saver "), "power-saver");
        assert_eq!(normalize_power_profile("performance"), "performance");
        assert_eq!(normalize_power_profile("anything-else"), "balanced");

        assert_eq!(normalize_charge_limit(0), 60);
        assert_eq!(normalize_charge_limit(59), 60);
        assert_eq!(normalize_charge_limit(85), 85);
        assert_eq!(normalize_charge_limit(95), 95);
        assert_eq!(normalize_charge_limit(98), 95);
        assert_eq!(normalize_charge_limit(100), 100);
        assert_eq!(normalize_charge_limit(250), 100);
    }

    #[test]
    fn g31_decode_protection_limit_rejects_invalid_and_clamps_valid() {
        assert_eq!(decode_protection_limit(49), None);
        assert_eq!(decode_protection_limit(50_050), Some(60));
        assert_eq!(decode_protection_limit(80_085), Some(85));
        assert_eq!(decode_protection_limit(95_101), None);
        assert_eq!(decode_protection_limit(1_000), None);
    }

    #[test]
    fn g31_mock_hq_sysfs_get_set_and_pen_attached_files() {
        let dir = temp_mock_dir("rw");
        fs::write(dir.join("lenovo_qi_value"), "85090\n").unwrap();
        let hq = mock_hq_with_dir(dir.clone());
        assert_eq!(hq.get(HQ_PROP_PROTECTION_SETTING), Some(85_090));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "29");

        assert!(hq.set(HQ_PROP_RECHARGE_SETTING, 85));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "31");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "85");

        hq.set_pen_attached(true);
        assert_eq!(fs::read_to_string(dir.join("pen_attached")).unwrap(), "1\n");
        hq.set_pen_attached(false);
        assert_eq!(fs::read_to_string(dir.join("pen_attached")).unwrap(), "0\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g31_mock_hq_apply_charge_limit_and_fallback_probe() {
        let dir = temp_mock_dir("limit");
        let hq = mock_hq_with_dir(dir.clone());
        assert!(apply_charge_limit(&hq, 90, false));
        // Final write in apply_charge_limit enables prop 28 = 1 when charging is allowed.
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "28");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "1");

        fs::write(dir.join("lenovo_qi_value"), "75080\n").unwrap();
        assert_eq!(read_charge_limit_from_adsp(&hq, 90), 80);
        fs::write(dir.join("lenovo_qi_value"), "0\n").unwrap();
        assert_eq!(read_charge_limit_from_adsp(&hq, 90), 90);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g31_mock_hq_battery_maintenance_roundtrip() {
        let dir = temp_mock_dir("maint");
        let hq = mock_hq_with_dir(dir.clone());
        assert!(set_battery_maintenance(&hq, true));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "1");
        fs::write(dir.join("lenovo_qi_value"), "4400\n").unwrap();
        let (maint, cv) = read_battery_maintenance(&hq);
        assert!(maint);
        assert_eq!(cv, 4400);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g31_conf_structs_serde_defaults_and_migration_fields() {
        let sc = SafetyConf::default();
        assert_eq!(sc.charge_limit, BYPASS_CHARGE_LIMIT_PCT);
        assert!(!sc.battery_maintenance);

        let tc: TunedConf = serde_json::from_str("{}").unwrap();
        assert_eq!(tc.power_profile, "balanced");
        assert!(tc.high_refresh);

        let hc: HardwareConf = serde_json::from_str("{\"charge_limit\":80}").unwrap();
        assert_eq!(hc.charge_limit, 80);
        assert_eq!(hc.power_profile, "balanced");
        assert!(hc.high_refresh);
    }

    #[test]
    fn waydroid_uinput_clone_filter_matches_clones_and_preserves_real_host_devices() {
        // Real hardware devices under /sys/devices/platform/... -> NEVER ignored
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/platform/soc@0/ac0000.geniqup/a90000.spi/spi_master/spi0/spi0.0/input/input226",
            "NVTCapacitiveTouchScreen",
            "input/ts",
            "0000",
        ));
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/platform/soc@0/8c0000.geniqup/888000.serial/serial1/serial1-0/input/input3",
            "Lenovo Keyboard Pack For Yoga Tab",
            "lenovo-kb/input0",
            "0010",
        ));
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/platform/soc@0/c400000.spmi/pwrkey/input/input6",
            "pmic_pwrkey",
            "pmic_pwrkey/input0",
            "0000",
        ));

        // Real host virtual / UHID input devices -> NEVER ignored
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/virtual/input/input227",
            "NVTCapacitivePen",
            "input/pen",
            "0000",
        ));
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/virtual/misc/uhid/0005:17EF:61A1.0004/input/input262",
            "Lenovo Tab Pen Pro Mouse",
            "02:00:00:00:00:01",
            "0001",
        ));
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/virtual/input/input10",
            "BlueZ 5.88 (MCS)",
            "02:00:00:00:00:01",
            "0000",
        ));
        assert!(!is_waydroid_uinput_clone_attrs(
            "/sys/devices/virtual/input/input109",
            "ydotoold virtual device",
            "",
            "0001",
        ));

        // Waydroid tb520fu-inputd virtual uinput clones -> ALL ignored
        for (name, phys) in [
            ("NVTCapacitiveTouchScreen", "input/ts"),
            ("Lenovo Keyboard Pack For Yoga Tab Touchpad", "lenovo-kb/input1"),
            ("Lenovo Keyboard Pack For Yoga Tab Keyboard", "lenovo-kb/input0"),
            ("NVTCapacitivePen", "input/pen"),
            ("gpio-keys", "gpio-keys/input0"),
            ("pmic_pwrkey", "pmic_pwrkey/input0"),
            ("pmic_resin", "pmic_resin/input0"),
            ("qwerty", "qwerty/input0"),
            ("pineapple-qrd-snd-card Headset Jack", "ALSA"),
            ("Lenovo External Touch 1", "usb-xhci-hcd.1.auto-1/input0"),
        ] {
            assert!(
                is_waydroid_uinput_clone_attrs(
                    "/sys/devices/virtual/input/input320",
                    name,
                    phys,
                    "0001",
                ),
                "expected Waydroid uinput clone ({name}, {phys}) to be filtered"
            );
        }
    }

    #[test]
    fn write_dual_led_at_writes_both_nodes_and_reports_missing() {
        let root = temp_mock_dir("leds");
        for name in ["white:flash-1", "yellow:flash-0"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("max_brightness"), "255\n").unwrap();
        }
        let duty = crate::dual_led::mix_leds(100, 4000, 100);
        assert!(write_dual_led_at(&root, duty).is_ok());
        let cool: u32 = fs::read_to_string(root.join("white:flash-1/brightness"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let warm: u32 = fs::read_to_string(root.join("yellow:flash-0/brightness"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!((cool, warm), (u32::from(duty.cool), u32::from(duty.warm)));
        assert_eq!(cool + warm, 255);

        // Turning off writes 0 to both nodes.
        assert!(write_dual_led_at(&root, crate::dual_led::LedDuty::OFF).is_ok());
        assert_eq!(
            fs::read_to_string(root.join("white:flash-1/brightness")).unwrap().trim(),
            "0"
        );
        assert_eq!(
            fs::read_to_string(root.join("yellow:flash-0/brightness")).unwrap().trim(),
            "0"
        );

        // A missing warm node still updates the cool node and reports an error.
        fs::remove_dir_all(root.join("yellow:flash-0")).unwrap();
        let err = write_dual_led_at(&root, crate::dual_led::mix_leds(100, 5000, 100)).unwrap_err();
        assert!(err.contains("yellow:flash-0"), "err: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn led_duty_scales_with_node_max_brightness() {
        assert_eq!(led_duty_for_max(255, 255), 255);
        assert_eq!(led_duty_for_max(0, 255), 0);
        assert_eq!(led_duty_for_max(255, 100), 100);
        assert_eq!(led_duty_for_max(128, 0), 128);
        assert_eq!(led_duty_for_max(127, 255), 127);
    }

    #[test]
    fn h04_05_charge_limit_never_enables_charge_when_blocked_or_prop29_fails() {
        let dir = temp_mock_dir("charge-guard");
        let hq = mock_hq_with_dir(dir.clone());
        fs::write(dir.join("lenovo_qi_value"), "1").unwrap();

        // Latched USB-C thermal stop: apply_charge_limit must not write prop 28 = 1.
        assert!(apply_charge_limit(&hq, 90, true));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "31");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "85");

        // Even when prop 29 fails (`applied == false`), the preserving helper still forces
        // HQ_PROP_CHARGING_ENABLE = 0.
        fs::write(dir.join("lenovo_qi_value"), "1").unwrap();
        *lock_unpoison(&hq.fail_prop) = Some(HQ_PROP_PROTECTION_SETTING);
        assert!(!apply_charge_limit_preserving_stop(&hq, 90, true));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "28");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "0");

        // prop 29 failure with no thermal block must also refuse to write prop 28 = 1.
        fs::write(dir.join("lenovo_qi_prop"), "99").unwrap();
        fs::write(dir.join("lenovo_qi_value"), "111").unwrap();
        assert!(!apply_charge_limit(&hq, 90, false));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "99");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "111");

        // Normal path with no thermal block still writes 28 = 1 after prop 29 succeeds.
        *lock_unpoison(&hq.fail_prop) = None;
        assert!(apply_charge_limit(&hq, 90, false));
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_prop")).unwrap(), "28");
        assert_eq!(fs::read_to_string(dir.join("lenovo_qi_value")).unwrap(), "1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn h04_06_ssr_renumber_invalidates_cached_hq_sysfs_dir() {
        let root = temp_mock_dir("ssr");
        let old = root.join("pmic_glink.power-supply.0");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("lenovo_qi_value"), "85090").unwrap();
        let hq = LenovoHqSysfs {
            dir: Mutex::new(Some(old.clone())),
            devices_root: root.clone(),
            #[cfg(test)]
            fail_prop: Mutex::new(None),
        };
        assert_eq!(hq.get_once(HQ_PROP_PROTECTION_SETTING), Some(85_090));

        // Simulate ADSP SSR: `.0` disappears and the power-supply device re-enumerates as `.1`.
        fs::remove_dir_all(&old).unwrap();
        let new = root.join("pmic_glink.power-supply.1");
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("lenovo_qi_value"), "75080").unwrap();

        // Stale cached path is dropped on ENOENT and re-probed to `.1`.
        assert_eq!(hq.get_once(HQ_PROP_PROTECTION_SETTING), Some(75_080));
        assert_eq!(lock_unpoison(&hq.dir).as_deref(), Some(new.as_path()));
        assert!(hq.set_once(HQ_PROP_CHARGING_ENABLE, 0));
        assert_eq!(fs::read_to_string(new.join("lenovo_qi_prop")).unwrap(), "28");
        assert_eq!(fs::read_to_string(new.join("lenovo_qi_value")).unwrap(), "0");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_iio_temp_by_label_finds_probe_and_ignores_others() {
        let dir = temp_mock_dir("iio");
        for (ch, label, val) in [
            ("in_temp1", "pm8550b_usb1_conn_therm", "30100\n"),
            ("in_temp7", "pm8550_cam_flash_therm", "26100\n"),
            ("in_temp9", "pm8550_quiet_therm", "33000\n"),
        ] {
            fs::write(dir.join(format!("{ch}_label")), format!("{label}\n")).unwrap();
            fs::write(dir.join(format!("{ch}_input")), val).unwrap();
        }
        let t = read_iio_temp_from_dir(&dir, "pm8550_cam_flash_therm").unwrap();
        assert!((t - 26.1).abs() < 1e-6);
        assert!(read_iio_temp_from_dir(&dir, "absent_probe").is_none());

        // Unparseable / out-of-range reading fails to None instead of panicking.
        fs::write(dir.join("in_temp7_input"), "garbage\n").unwrap();
        assert!(read_iio_temp_from_dir(&dir, "pm8550_cam_flash_therm").is_none());
        fs::write(dir.join("in_temp7_input"), "999000\n").unwrap();
        assert!(read_iio_temp_from_dir(&dir, "pm8550_cam_flash_therm").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
