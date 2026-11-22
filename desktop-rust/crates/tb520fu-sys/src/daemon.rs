// SPDX-License-Identifier: MIT
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const DAEMON_SOCK: &str = "/run/tb520fu-daemon.sock";
pub const SUSPEND_LOG_PATH: &str = "/var/lib/tb520fu/suspend-log.jsonl";
const BAT_DIR: &str = "/sys/class/power_supply/qcom-battmgr-bat";
const USB_DIR: &str = "/sys/class/power_supply/qcom-battmgr-usb";
const UCSI_USB_DIR: &str = "/sys/class/power_supply/ucsi-source-psy-pmic_glink.ucsi.01";
const BACKLIGHT_DIR: &str = "/sys/class/backlight/ktz8866-backlight";
const PEN_QI_DIR: &str = "/sys/class/power_supply/lenovo-pen";

fn default_max_hbm() -> u8 {
    2
}

fn default_balanced_str() -> String {
    "balanced".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub autobright: bool,
    pub lux: f64,
    pub factor: f64,
    pub brightness_pct: u8,
    #[serde(default)]
    pub edr: bool,
    #[serde(default)]
    pub hbm: u8,
    #[serde(default = "default_max_hbm")]
    pub max_hbm: u8,
    #[serde(default)]
    pub hbm_throttled: bool,
    pub torch: bool,
    pub charge_limit: u8,
    #[serde(default)]
    pub battery_maintenance: bool,
    #[serde(default)]
    pub battery_cv_mv: i32,
    #[serde(default = "default_balanced_str")]
    pub power_profile: String,
    #[serde(default)]
    pub skin_temp_c: f32,
    #[serde(default)]
    pub cpu_temp_c: f32,
    #[serde(default)]
    pub thermal_throttled: bool,
    #[serde(default)]
    pub eas_enabled: bool,
    #[serde(default)]
    pub uclamp_enabled: bool,
    #[serde(default)]
    pub bypass_active: bool,
    pub pen_docked: bool,
    pub pen_tx: bool,
    #[serde(default)]
    pub pen_charging: bool,
    pub pen_level: i32,
    pub pen_iin_ma: i32,
    #[serde(default)]
    pub pen_hover: bool,
    #[serde(default)]
    pub pen_action_seq: u64,
    #[serde(default)]
    pub pen_action_code: u16,
}

#[derive(Debug, Clone, Default)]
pub struct BatterySnapshot {
    pub percent: u8,
    pub charging: bool,
    pub usb_online: bool,
    pub bypass_active: bool,
    pub watts: f32,
    pub temp_c: f32,
    pub health_pct: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SuspendRecord {
    pub ts_start: i64,
    pub ts_end: i64,
    pub slept_s: f64,
    pub cap_before: i64,
    pub cap_after: i64,
    pub uah_before: i64,
    pub uah_after: i64,
    pub drain_mah: f64,
    pub avg_ma: f64,
}

#[derive(Debug, Clone)]
pub struct FormattedSuspendRow {
    pub started_at: String,
    pub duration: String,
    pub delta_cap: String,
    pub avg_power: String,
}

#[derive(Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum DaemonReq<'a> {
    Status,
    SetAutobright { enabled: bool },
    SetBrightness { percent: u8 },
    SetHbm { level: u8 },
    SetChargeLimit { limit: u8 },
    SetHighRefresh { enabled: bool },
    SetPowerProfile { profile: &'a str },
    RebootAndroid,
}

fn send_req(req: &DaemonReq<'_>) -> Result<DaemonStatus, String> {
    let mut s =
        UnixStream::connect(DAEMON_SOCK).map_err(|e| format!("connect {DAEMON_SOCK}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1800)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(1800)));
    let mut js = serde_json::to_string(req).map_err(|e| e.to_string())?;
    js.push('\n');
    s.write_all(js.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let status: DaemonStatus = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
    if !status.ok {
        return Err(status
            .error
            .unwrap_or_else(|| "daemon rejected request".to_string()));
    }
    Ok(status)
}

pub fn get_status() -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::Status)
}

// --- Low-latency persistent client -------------------------------------------------
// Shared by the shell's slider drags and frequent commands. Keeps a pooled connection
// (350ms timeouts, auto-reconnect) so brightness/volume drags stay snappy; the typed
// `send_req` above opens a fresh connection per call (1800ms) for occasional settings ops.
static FAST_CONN: OnceLock<Mutex<Option<(UnixStream, BufReader<UnixStream>)>>> = OnceLock::new();
static BOOST_CONN: OnceLock<Mutex<Option<UnixStream>>> = OnceLock::new();

fn fast_roundtrip(
    conn: &mut (UnixStream, BufReader<UnixStream>),
    line: &str,
) -> Option<serde_json::Value> {
    conn.0.write_all(line.as_bytes()).ok()?;
    conn.0.flush().ok()?;
    let mut out = String::new();
    let n = conn.1.read_line(&mut out).ok()?;
    if n == 0 {
        return None;
    }
    serde_json::from_str(&out).ok()
}

fn open_fast_conn() -> Option<(UnixStream, BufReader<UnixStream>)> {
    let s = UnixStream::connect(DAEMON_SOCK).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(350)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(350)));
    let r = BufReader::new(s.try_clone().ok()?);
    Some((s, r))
}

/// Persistent low-latency JSON request to the daemon (raw `{"cmd":...}` payload).
/// Returns the raw JSON reply, or `None` on connection/parse failure.
pub fn call_json(payload: &str) -> Option<serde_json::Value> {
    let mut line = payload.trim().to_string();
    line.push('\n');
    let slot = FAST_CONN.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().ok()?;
    if let Some(ref mut conn) = *guard {
        if let Some(v) = fast_roundtrip(conn, &line) {
            return Some(v);
        }
    }
    *guard = open_fast_conn();
    let conn = guard.as_mut()?;
    let res = fast_roundtrip(conn, &line);
    if res.is_none() {
        *guard = None;
    }
    res
}

/// Fire-and-forget GPU boost pulse (25ms write timeout, no reply waited). For touch pulses.
pub fn boost_now(duration_ms: u16) {
    let line = format!("{{\"cmd\":\"gpu_boost\",\"duration_ms\":{duration_ms}}}\n");
    let slot = BOOST_CONN.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = slot.lock() else {
        return;
    };
    if let Some(ref mut s) = *guard {
        if s.write_all(line.as_bytes()).is_ok() {
            return;
        }
    }
    if let Ok(mut s) = UnixStream::connect(DAEMON_SOCK) {
        let _ = s.set_write_timeout(Some(Duration::from_millis(25)));
        if s.write_all(line.as_bytes()).is_ok() {
            *guard = Some(s);
            return;
        }
    }
    *guard = None;
}

pub fn set_brightness(percent: u8) -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::SetBrightness {
        percent: percent.clamp(1, 100),
    })
}

pub fn set_autobright(enabled: bool) -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::SetAutobright { enabled })
}

pub fn set_hbm(level: u8) -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::SetHbm {
        level: level.min(2),
    })
}

pub fn set_charge_limit(limit: u8) -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::SetChargeLimit {
        limit: limit.clamp(50, 100),
    })
}

pub fn set_bypass_charge(enabled: bool) -> Result<DaemonStatus, String> {
    set_charge_limit(if enabled { 90 } else { 100 })
}

pub fn set_power_profile(profile: &str) -> Result<DaemonStatus, String> {
    let norm = match profile.trim() {
        "power-saver" | "powersave" => "power-saver",
        "performance" => "performance",
        _ => "balanced",
    };
    send_req(&DaemonReq::SetPowerProfile { profile: norm })
}

pub fn set_high_refresh(enabled: bool) -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::SetHighRefresh { enabled })
}

pub fn reboot_android() -> Result<DaemonStatus, String> {
    send_req(&DaemonReq::RebootAndroid)
}

/// Fast pooled-socket status query (`350ms` timeout, reuses persistent UnixStream).
pub fn get_status_fast() -> Option<DaemonStatus> {
    let val = call_json("{\"cmd\":\"status\"}")?;
    serde_json::from_value::<DaemonStatus>(val).ok()
}

/// Set brightness via persistent fast daemon socket, falling back to `logind` `SetBrightness`.
pub fn set_brightness_with_fallback(pct: u8) {
    let p = pct.clamp(1, 100);
    if call_json(&format!("{{\"cmd\":\"set_brightness\",\"percent\":{p}}}")).is_some() {
        return;
    }
    let max_b = read_i64(&format!("{BACKLIGHT_DIR}/max_brightness")).unwrap_or(2047);
    let raw = (((p as i64) * max_b + 50) / 100).clamp(1, max_b);
    let _ = std::process::Command::new("busctl")
        .args([
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/auto",
            "org.freedesktop.login1.Session",
            "SetBrightness",
            "ssu",
            "backlight",
            "ktz8866-backlight",
            &raw.to_string(),
        ])
        .output();
}

pub fn set_autobright_fast(enabled: bool) {
    let _ = call_json(&format!("{{\"cmd\":\"set_autobright\",\"enabled\":{enabled}}}"));
}

pub fn toggle_torch_fast() {
    let _ = call_json("{\"cmd\":\"toggle_torch\"}");
}

pub fn set_charge_limit_fast(limit: u8) {
    let lim = limit.clamp(50, 100);
    let _ = call_json(&format!("{{\"cmd\":\"set_charge_limit\",\"limit\":{lim}}}"));
}

pub fn set_waydroid_active_fast(active: bool) {
    let _ = call_json(&format!(
        "{{\"cmd\":\"set_waydroid_active\",\"active\":{active}}}"
    ));
}

pub fn adjust_brightness_delta_fast(delta: i8) -> bool {
    let Some(st) = call_json("{\"cmd\":\"status\"}") else {
        return false;
    };
    let cur = st
        .get("brightness_pct")
        .and_then(|v| v.as_u64())
        .unwrap_or(50) as i16;
    let next = (cur + delta as i16).clamp(1, 100) as u8;
    call_json(&format!("{{\"cmd\":\"set_brightness\",\"percent\":{next}}}")).is_some()
}

pub fn power_off_fast() -> bool {
    call_json("{\"cmd\":\"power_off\"}").is_some()
}

pub fn reboot_fast() -> bool {
    call_json("{\"cmd\":\"reboot\"}").is_some()
}

pub fn reboot_android_fast() -> bool {
    call_json("{\"cmd\":\"reboot_android\"}").is_some()
}

/// Read KTZ8866 backlight percentage directly from sysfs (fallback when daemon is offline).
pub fn read_backlight_pct_sysfs() -> Option<u8> {
    let b = read_i64(&format!("{BACKLIGHT_DIR}/brightness"))?;
    let m = read_i64(&format!("{BACKLIGHT_DIR}/max_brightness"))?;
    if m <= 0 {
        return None;
    }
    Some(((b * 100 + m / 2) / m).clamp(1, 100) as u8)
}

/// Read Lenovo Qi cradle dock status `(pen_docked, pen_level)` directly from sysfs.
/// Returns `(false, -1)` when undocked so stale ADSP Qi capacity is never exposed.
pub fn read_pen_qi_sysfs() -> (bool, i32) {
    let docked = fs::read_to_string(format!("{PEN_QI_DIR}/present"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if docked {
        let lvl = read_i64(&format!("{PEN_QI_DIR}/capacity"))
            .map(|p| p as i32)
            .unwrap_or(-1);
        (true, lvl)
    } else {
        (false, -1)
    }
}

/// Dynamically inspect `/sys/class/drm/card*-DSI-1/dpms` (never hardcode `card1`).
/// Returns `Some(true)` if `"On"`, `Some(false)` if any other state, or `None` if no DSI-1 connector exists.
pub fn read_dsi_panel_dpms_on() -> Option<bool> {
    let entries = fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("card") && name_str.ends_with("-DSI-1") {
            let dpms = entry.path().join("dpms");
            if let Ok(s) = fs::read_to_string(dpms) {
                return Some(s.trim() == "On");
            }
        }
    }
    None
}

fn read_i64(path: &str) -> Option<i64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

/// Determines whether the battery cell is actively charging (`true`) or in bypass / idle (`false`).
///
/// On TB520FU, when Lenovo ADSP charge protection (`HQ prop 29 = 85090`, stop at 90%, recharge below 85%)
/// halts cell charging at 90%, `/sys/class/power_supply/qcom-battmgr-bat/status` continues to report
/// `"Charging"` even after `current_now` drops to `0 uA`. Checking `bat_pct >= charge_limit` and the
/// `(charge_limit - 5)..charge_limit` zero-current hysteresis band distinguishes active charging
/// (`正在充至90%`) from active bypass power (`旁路供电中`).
pub fn compute_bat_charging(
    raw_status: &str,
    usb_online: bool,
    bat_pct: u8,
    charge_limit: u8,
    current_ua: Option<i64>,
) -> bool {
    let s = raw_status.trim();
    if !usb_online {
        return false;
    }
    if charge_limit < 100 {
        if bat_pct >= charge_limit {
            return false;
        }
        let recharge_floor = charge_limit.saturating_sub(5);
        if bat_pct >= recharge_floor && current_ua.is_some_and(|ua| ua <= 50_000) {
            return false;
        }
        return s.eq_ignore_ascii_case("Charging");
    }
    s.eq_ignore_ascii_case("Charging") || s.eq_ignore_ascii_case("Full")
}

/// Determines whether ADSP bypass direct power is actively engaged (either at `>= charge_limit`
/// or inside the `(charge_limit - 5)..charge_limit` zero-current recharge hysteresis band).
pub fn compute_bypass_active(
    usb_online: bool,
    bat_pct: u8,
    charge_limit: u8,
    current_ua: Option<i64>,
) -> bool {
    if !usb_online || charge_limit == 0 || charge_limit >= 100 {
        return false;
    }
    if bat_pct >= charge_limit {
        return true;
    }
    let recharge_floor = charge_limit.saturating_sub(5);
    bat_pct >= recharge_floor && current_ua.is_some_and(|ua| ua <= 50_000)
}

pub fn read_battery_snapshot(charge_limit: u8) -> BatterySnapshot {
    let pct = read_i64(&format!("{BAT_DIR}/capacity"))
        .unwrap_or(90)
        .clamp(0, 100) as u8;
    let usb_online = read_i64(&format!("{USB_DIR}/online")).unwrap_or(0) > 0
        || read_i64(&format!("{UCSI_USB_DIR}/online")).unwrap_or(0) > 0;
    let raw_status = fs::read_to_string(format!("{BAT_DIR}/status")).unwrap_or_default();
    let current_ua = read_i64(&format!("{BAT_DIR}/current_now"));
    // qcom-battmgr exposes `power_now` but SM8650 firmware reports 0 there; treat 0 as missing
    // and derive wattage from `current_now * voltage_now` instead.
    let power_uw = read_i64(&format!("{BAT_DIR}/power_now")).filter(|uw| *uw != 0);
    let derived_uw = match (current_ua, read_i64(&format!("{BAT_DIR}/voltage_now"))) {
        (Some(ua), Some(uv)) => Some(((ua.abs() as f64) * (uv.abs() as f64) / 1e6) as i64),
        _ => None,
    };
    let watts = power_uw
        .or(derived_uw)
        .map(|uw| ((uw.abs() as f32 / 1_000_000.0) * 10.0).round() * 0.1)
        .unwrap_or(0.0);

    let bypass_active = compute_bypass_active(usb_online, pct, charge_limit, current_ua);
    let charging = if raw_status.is_empty() {
        false
    } else {
        compute_bat_charging(&raw_status, usb_online, pct, charge_limit, current_ua)
    };

    let temp_c = read_i64(&format!("{BAT_DIR}/temp"))
        .map(|t| (t as f32) * 0.1)
        .unwrap_or(28.0);

    let full = read_i64(&format!("{BAT_DIR}/charge_full")).unwrap_or(0);
    let design = read_i64(&format!("{BAT_DIR}/charge_full_design")).unwrap_or(0);
    let health_pct = if full > 0 && design > 0 {
        (((full as f64 / design as f64) * 100.0).round().clamp(50.0, 100.0)) as u8
    } else {
        100
    };

    BatterySnapshot {
        percent: pct,
        charging,
        usb_online,
        bypass_active,
        watts,
        temp_c,
        health_pct,
    }
}

fn format_epoch_local(ts: i64) -> String {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return ts.to_string();
        }
        format!(
            "{:02}-{:02} {:02}:{:02}",
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    }
}

pub fn format_suspend_record(r: &SuspendRecord) -> FormattedSuspendRow {
    let mins = (r.slept_s / 60.0).round() as i64;
    let duration = if mins < 1 {
        format!("{:.0} 秒", r.slept_s)
    } else if mins < 60 {
        format!("{mins} 分钟")
    } else {
        format!("{} 小时 {:02} 分", mins / 60, mins % 60)
    };

    let dcap = r.cap_after - r.cap_before;
    let delta_cap = if r.cap_before >= 0 && r.cap_after >= 0 {
        if dcap > 0 || r.drain_mah < -5.0 {
            format!("{}% → {}% (充电)", r.cap_before, r.cap_after)
        } else {
            format!("{}% → {}% ({}%)", r.cap_before, r.cap_after, dcap)
        }
    } else {
        "—".into()
    };

    let avg_power = if r.drain_mah < -5.0 {
        format!("+{:.0} mAh 补电", -r.drain_mah)
    } else if r.avg_ma > 0.01 {
        let mw = r.avg_ma * 3.85;
        format!("~{:.0} mW ({:.1} mA)", mw, r.avg_ma)
    } else {
        "< 35 mW".into()
    };

    FormattedSuspendRow {
        started_at: format_epoch_local(r.ts_start),
        duration,
        delta_cap,
        avg_power,
    }
}

pub fn read_suspend_logs(max_rows: usize) -> Vec<FormattedSuspendRow> {
    let Ok(raw) = fs::read_to_string(SUSPEND_LOG_PATH) else {
        return Vec::new();
    };
    let mut parsed: Vec<SuspendRecord> = raw
        .lines()
        .filter_map(|line| serde_json::from_str::<SuspendRecord>(line.trim()).ok())
        .filter(|r| r.slept_s >= 60.0)
        .collect();
    // If no >=60s sessions exist yet, fall back to showing recent shorter test sleeps.
    if parsed.is_empty() {
        parsed = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<SuspendRecord>(line.trim()).ok())
            .collect();
    }
    parsed
        .iter()
        .rev()
        .take(max_rows)
        .map(format_suspend_record)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_charge_limit_and_hysteresis_band_distinguish_charging_from_bypass() {
        // Actively charging at 78% toward 90% (+3.2A) -> charging, not bypass
        assert!(compute_bat_charging("Charging\n", true, 78, 90, Some(3_200_000)));
        assert!(!compute_bypass_active(true, 78, 90, Some(3_200_000)));

        // Reaches 90% (status still reports "Charging", current_now = 0) -> bypass active, not charging
        assert!(!compute_bat_charging("Charging\n", true, 90, 90, Some(0)));
        assert!(compute_bypass_active(true, 90, 90, Some(0)));

        // Inside 85..89% recharge hysteresis band with 0 mA -> stays in bypass
        assert!(!compute_bat_charging("Charging\n", true, 88, 90, Some(0)));
        assert!(compute_bypass_active(true, 88, 90, Some(0)));

        // Actively recharging from 85% (+2.5A) -> charging, not bypass
        assert!(compute_bat_charging("Charging\n", true, 85, 90, Some(2_500_000)));
        assert!(!compute_bypass_active(true, 85, 90, Some(2_500_000)));

        // Normal 100% mode at 90% -> charging, not bypass
        assert!(compute_bat_charging("Charging\n", true, 90, 100, Some(2_500_000)));
        assert!(!compute_bypass_active(true, 90, 100, Some(2_500_000)));

        // Unplugged -> neither charging nor bypass
        assert!(!compute_bat_charging("Full\n", false, 100, 100, Some(0)));
        assert!(!compute_bypass_active(false, 90, 90, Some(0)));
    }
}
