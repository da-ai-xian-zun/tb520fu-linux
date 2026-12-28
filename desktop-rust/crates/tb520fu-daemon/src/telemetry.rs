// SPDX-License-Identifier: MIT
//! Low-overhead scheduler & power telemetry logger for `tb520fu-tuned`.
//!
//! Piggybacks on `SchedController::run_worker_loop` (zero extra threads or wakeups):
//! - Screen-on: aggregates one compact JSONL line every 30 s, buffered in memory and flushed
//!   in batches every ~5 min (10 lines) to `/var/log/tb520fu/sched-telemetry-YYYY-MM-DD.jsonl`.
//! - Screen-off: emits one boundary record + flush on `screen_off` and stops periodic ticking
//!   until `screen_on` (or `sleep`/`resume`), adding zero idle wakeups.
//! - Anomaly capture: only scans `/proc` (non-blocking two-step delta across two housekeep ticks)
//!   when a screen-on window crosses an idle high-power, refresh-jitter, or X4-high-freq trigger.
//!
//! NOTE: Automatic retention/cleanup of old daily log files is intentionally NOT enabled yet
//! per user request; add retention/compression later once multi-day baselines are collected.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub const DEFAULT_TELEMETRY_DIR: &str = "/var/log/tb520fu";
pub const TELEMETRY_SCHEMA_VERSION: u8 = 1;
/// Minimum valid post-NTP Unix timestamp (`2023-11-14T22:13:20Z`), preventing early-boot
/// pre-NTP `1970-02-*` Qualcomm RTC epoch records from polluting daily JSONL files.
pub const MIN_VALID_UNIX_TS: i64 = 1_700_000_000;

const TICK_INTERVAL_MS: u64 = 30_000;
const FLUSH_BATCH_LINES: usize = 10;
const FLUSH_MAX_AGE_MS: u64 = 300_000;
const MAX_PENDING_LINES: usize = 64;
const ANOM_COOLDOWN_MS: u64 = 60_000;
const ANOM_PROBE_MIN_MS: u64 = 1_100;
const ANOM_PROBE_MAX_MS: u64 = 15_000;

const BAT_DIR: &str = "/sys/class/power_supply/qcom-battmgr-bat";
const USB_DIR: &str = "/sys/class/power_supply/qcom-battmgr-usb";
const UCSI_USB_DIR: &str = "/sys/class/power_supply/ucsi-source-psy-pmic_glink.ucsi.01";
const BACKLIGHT_PATH: &str = "/sys/class/backlight/ktz8866-backlight/brightness";
const GPU_PM_DIR: &str = "/sys/class/devfreq/3d00000.gpu/device/power";
const GPU_TRANS_STAT: &str = "/sys/class/devfreq/3d00000.gpu/trans_stat";

const CLUSTER_POLICIES: [usize; 4] = [0, 2, 5, 7];
const CLUSTER_CPUS: [&[usize]; 4] = [&[0, 1], &[2, 3, 4], &[5, 6], &[7]];
const X4_HIGH_KHZ: u64 = 2_000_000;

/// Inputs supplied by `SchedController::run_worker_loop` when recording a telemetry sample.
#[derive(Debug, Clone, Copy)]
pub struct SchedTelemetryInput<'a> {
    pub event: &'a str,
    pub screen_on: bool,
    pub profile: &'a str,
    pub refresh_hz: u32,
    pub hz_flips: u32,
    pub pulses: u32,
    pub cg_reapplies: u32,
    pub media_active: bool,
    pub waydroid_active: bool,
    pub pen_active: bool,
    pub bypass_active: bool,
    pub idle_s: u64,
    pub skin_mc: i64,
    pub cpu_mc: i64,
    pub gpu_irq_hz: f64,
    pub iris_irq_hz: f64,
}

#[derive(Debug, Serialize)]
struct TelemetryRecord<'a> {
    v: u8,
    ts: i64,
    dt: u64,
    ev: &'a str,
    scr: u8,
    prof: &'a str,
    hz: u32,
    hz_flips: u32,
    pulses: u32,
    cg_re: u32,
    med: u8,
    wd: u8,
    pen: u8,
    idle_s: u64,
    soc: i64,
    chg: &'a str,
    bypass: u8,
    bat_mw: i64,
    usb_mw: i64,
    chg_uah: i64,
    bl: i64,
    skin_c: f32,
    cpu_c: f32,
    gpu_irq: f32,
    iris_irq: f32,
    gpu_on: u8,
    gpu_mhz: u32,
    c_busy: [u8; 4],
    c_deep: [u8; 4],
    c_mhz: [u32; 4],
    x4_hi: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    top: Vec<TopProcEntry>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct TopProcEntry {
    comm: String,
    pct: u16,
    cpus: String,
    cg: String,
}

#[derive(Debug, Clone, Default)]
struct HwCounters {
    boottime_ms: u64,
    cpu_stat: [(u64, u64); 8], // (busy_ticks, total_ticks)
    cpu_deep_us: [u64; 8],
    cluster_freq: [Vec<(u64, u64)>; 4], // (khz, ticks)
    gpu_active_ms: Option<u64>,
    gpu_suspended_ms: Option<u64>,
    gpu_freq_ms: Vec<(u64, u64)>, // (mhz, ms)
}

#[derive(Debug, Default)]
struct WindowAccum {
    bat_mw_sum: i64,
    usb_mw_sum: i64,
    pwr_samples: u32,
    gpu_irq_sum: f64,
    iris_irq_sum: f64,
    irq_samples: u32,
}

impl WindowAccum {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

struct PendingAnomProbe {
    started_boot_ms: u64,
    reason: &'static str,
    procs: HashMap<i32, (String, u64)>,
}

pub struct TelemetryLogger {
    dir: PathBuf,
    buf: Vec<(i64, String)>,
    last_emit_boot_ms: u64,
    last_flush_boot_ms: u64,
    last_anom_boot_ms: u64,
    prev_hw: Option<HwCounters>,
    accum: WindowAccum,
    pending_anom: Option<PendingAnomProbe>,
}

impl Default for TelemetryLogger {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryLogger {
    pub fn new() -> Self {
        Self::with_dir(PathBuf::from(DEFAULT_TELEMETRY_DIR))
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        let now_boot = boottime_ms();
        Self {
            dir,
            buf: Vec::with_capacity(FLUSH_BATCH_LINES),
            last_emit_boot_ms: now_boot,
            last_flush_boot_ms: now_boot,
            last_anom_boot_ms: 0,
            prev_hw: None,
            accum: WindowAccum::default(),
            pending_anom: None,
        }
    }

    /// Accumulate IRQ rates (already read by `run_worker_loop`) and optionally read battery/USB
    /// power every ~7.5 s so 30 s tick records carry a smooth multi-point average.
    pub fn accumulate_sample(&mut self, gpu_irq_hz: f64, iris_irq_hz: f64, sample_power: bool) {
        let gpu_hz = if gpu_irq_hz.is_finite() && gpu_irq_hz >= 0.0 { gpu_irq_hz } else { 0.0 };
        let iris_hz = if iris_irq_hz.is_finite() && iris_irq_hz >= 0.0 { iris_irq_hz } else { 0.0 };
        self.accum.gpu_irq_sum += gpu_hz;
        self.accum.iris_irq_sum += iris_hz;
        self.accum.irq_samples = self.accum.irq_samples.saturating_add(1);
        if sample_power {
            let pwr = read_power_sample(false);
            self.accum.bat_mw_sum = self.accum.bat_mw_sum.saturating_add(pwr.bat_mw);
            self.accum.usb_mw_sum = self.accum.usb_mw_sum.saturating_add(pwr.usb_mw);
            self.accum.pwr_samples = self.accum.pwr_samples.saturating_add(1);
        }
    }

    pub fn tick_due(&self) -> bool {
        boottime_ms().saturating_sub(self.last_emit_boot_ms) >= TICK_INTERVAL_MS
    }

    pub fn has_pending_anom(&self) -> bool {
        self.pending_anom.is_some()
    }

    /// Complete the second half of a non-blocking anomaly probe once >= 1.1 s have elapsed.
    pub fn poll_pending_anom(&mut self, input: SchedTelemetryInput<'_>) {
        let Some(ref probe) = self.pending_anom else {
            return;
        };
        let now_boot = boottime_ms();
        let dt_ms = now_boot.saturating_sub(probe.started_boot_ms);
        if dt_ms < ANOM_PROBE_MIN_MS {
            return;
        }
        let Some(probe) = self.pending_anom.take() else {
            return;
        };
        if dt_ms > ANOM_PROBE_MAX_MS {
            return;
        }
        let after = scan_proc_cpu_ticks();
        let top = compute_top_procs(&probe.procs, &after, dt_ms, 3);
        let ts = unix_now_s();
        let pwr = read_power_sample(input.bypass_active);
        let bl = read_i64(Path::new(BACKLIGHT_PATH)).unwrap_or(-1);
        let rec = TelemetryRecord {
            v: TELEMETRY_SCHEMA_VERSION,
            ts,
            dt: (dt_ms / 1000).max(1),
            ev: "anom",
            scr: u8::from(input.screen_on),
            prof: input.profile,
            hz: input.refresh_hz,
            hz_flips: 0,
            pulses: 0,
            cg_re: 0,
            med: u8::from(input.media_active),
            wd: u8::from(input.waydroid_active),
            pen: u8::from(input.pen_active),
            idle_s: input.idle_s,
            soc: pwr.soc,
            chg: pwr.chg_label,
            bypass: u8::from(input.bypass_active),
            bat_mw: pwr.bat_mw,
            usb_mw: pwr.usb_mw,
            chg_uah: pwr.chg_uah,
            bl,
            skin_c: round1_mc(input.skin_mc),
            cpu_c: round1_mc(input.cpu_mc),
            gpu_irq: round1_f64(input.gpu_irq_hz),
            iris_irq: round1_f64(input.iris_irq_hz),
            gpu_on: 0,
            gpu_mhz: 0,
            c_busy: [0; 4],
            c_deep: [0; 4],
            c_mhz: [0; 4],
            x4_hi: 0,
            reason: Some(probe.reason),
            top,
        };
        self.push_record(ts, &rec, false);
    }

    /// Emit one telemetry line for either periodic `"tick"` or lifecycle events
    /// (`"boot"`, `"screen_off"`, `"screen_on"`, `"sleep"`, `"resume"`, `"shutdown"`).
    pub fn emit(&mut self, input: SchedTelemetryInput<'_>, force_flush: bool) {
        let now_boot = boottime_ms();
        let ts = unix_now_s();
        let dt_ms = if self.prev_hw.is_some() {
            now_boot.saturating_sub(self.last_emit_boot_ms)
        } else {
            0
        };
        let dt_s = (dt_ms + 500) / 1000;

        let cur_hw = read_hw_counters(now_boot);
        let hw_delta = match self.prev_hw.as_ref() {
            Some(prev) => compute_hw_delta(prev, &cur_hw),
            None => HwDelta::default(),
        };
        self.prev_hw = Some(cur_hw);
        self.last_emit_boot_ms = now_boot;

        let pwr = read_power_sample(input.bypass_active);
        let (bat_mw, usb_mw) = if self.accum.pwr_samples > 0 && input.event == "tick" {
            let n = self.accum.pwr_samples as i64;
            (self.accum.bat_mw_sum / n, self.accum.usb_mw_sum / n)
        } else {
            (pwr.bat_mw, pwr.usb_mw)
        };
        let (gpu_irq, iris_irq) = if self.accum.irq_samples > 0 && input.event == "tick" {
            let n = self.accum.irq_samples as f64;
            (self.accum.gpu_irq_sum / n, self.accum.iris_irq_sum / n)
        } else {
            (input.gpu_irq_hz, input.iris_irq_hz)
        };
        self.accum.reset();

        let bl = read_i64(Path::new(BACKLIGHT_PATH)).unwrap_or(-1);

        let rec = TelemetryRecord {
            v: TELEMETRY_SCHEMA_VERSION,
            ts,
            dt: dt_s,
            ev: input.event,
            scr: u8::from(input.screen_on),
            prof: input.profile,
            hz: input.refresh_hz,
            hz_flips: input.hz_flips,
            pulses: input.pulses,
            cg_re: input.cg_reapplies,
            med: u8::from(input.media_active),
            wd: u8::from(input.waydroid_active),
            pen: u8::from(input.pen_active),
            idle_s: input.idle_s,
            soc: pwr.soc,
            chg: pwr.chg_label,
            bypass: u8::from(input.bypass_active),
            bat_mw,
            usb_mw,
            chg_uah: pwr.chg_uah,
            bl,
            skin_c: round1_mc(input.skin_mc),
            cpu_c: round1_mc(input.cpu_mc),
            gpu_irq: round1_f64(gpu_irq),
            iris_irq: round1_f64(iris_irq),
            gpu_on: hw_delta.gpu_on,
            gpu_mhz: hw_delta.gpu_mhz,
            c_busy: hw_delta.c_busy,
            c_deep: hw_delta.c_deep,
            c_mhz: hw_delta.c_mhz,
            x4_hi: hw_delta.x4_hi,
            reason: None,
            top: Vec::new(),
        };
        self.push_record(ts, &rec, force_flush);

        if input.event == "tick" && input.screen_on && self.pending_anom.is_none() {
            if let Some(reason) = detect_anomaly(
                input.idle_s,
                input.bypass_active,
                bat_mw,
                usb_mw,
                input.hz_flips,
                hw_delta.x4_hi,
            ) {
                if self.last_anom_boot_ms == 0
                    || now_boot.saturating_sub(self.last_anom_boot_ms) >= ANOM_COOLDOWN_MS
                {
                    self.last_anom_boot_ms = now_boot;
                    self.pending_anom = Some(PendingAnomProbe {
                        started_boot_ms: now_boot,
                        reason,
                        procs: scan_proc_cpu_ticks(),
                    });
                }
            }
        } else if !input.screen_on
            || matches!(input.event, "sleep" | "resume" | "shutdown" | "screen_off")
        {
            self.pending_anom = None;
        }
    }

    fn push_record(&mut self, ts: i64, rec: &TelemetryRecord<'_>, force_flush: bool) {
        if ts < MIN_VALID_UNIX_TS {
            return;
        }
        let Ok(line) = serde_json::to_string(rec) else {
            return;
        };
        if self.buf.len() >= MAX_PENDING_LINES {
            self.buf.remove(0);
        }
        self.buf.push((ts, line));

        let now_boot = boottime_ms();
        if force_flush
            || self.buf.len() >= FLUSH_BATCH_LINES
            || now_boot.saturating_sub(self.last_flush_boot_ms) >= FLUSH_MAX_AGE_MS
        {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if ensure_log_dir(&self.dir).is_err() {
            return;
        }

        // Group consecutive lines by local date so midnight rollovers land cleanly in each day's file.
        let mut flushed = 0usize;
        let mut idx = 0usize;
        while idx < self.buf.len() {
            let day = format_local_date(self.buf[idx].0);
            let mut end = idx + 1;
            while end < self.buf.len() && format_local_date(self.buf[end].0) == day {
                end += 1;
            }
            let path = self.dir.join(format!("sched-telemetry-{day}.jsonl"));
            match append_lines_nofollow(&path, &self.buf[idx..end]) {
                Ok(n) => flushed = idx + n,
                Err((n, _)) => {
                    flushed = idx + n;
                    break;
                }
            }
            idx = end;
        }

        if flushed > 0 {
            self.buf.drain(0..flushed);
            self.last_flush_boot_ms = boottime_ms();
        }
    }
}

fn ensure_log_dir(dir: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "telemetry directory must be a real directory, not a symlink",
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir),
        Err(e) => Err(e),
    }
}

fn append_lines_nofollow(
    path: &Path,
    items: &[(i64, String)],
) -> Result<usize, (usize, std::io::Error)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = OpenOptions::new()
        .read(true)
        .create(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| (0, e))?;
    if let Ok(len) = f.metadata().map(|m| m.len()) {
        if len > 0 && f.seek(SeekFrom::End(-1)).is_ok() {
            let mut last = [0u8; 1];
            if f.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                f.write_all(b"\n").map_err(|e| (0, e))?;
            }
        }
    }
    let mut written = 0usize;
    for (_, line) in items {
        let mut rec = String::with_capacity(line.len() + 1);
        rec.push_str(line);
        rec.push('\n');
        if let Err(e) = f.write_all(rec.as_bytes()) {
            return Err((written, e));
        }
        written += 1;
    }
    Ok(written)
}

fn detect_anomaly(
    idle_s: u64,
    bypass_active: bool,
    bat_mw: i64,
    usb_mw: i64,
    hz_flips: u32,
    x4_hi: u8,
) -> Option<&'static str> {
    if hz_flips >= 4 {
        return Some("hz_flip");
    }
    if idle_s >= 15 && !bypass_active && bat_mw >= 3_500 {
        return Some("idle_high_pwr");
    }
    if idle_s >= 15 && bypass_active && usb_mw >= 4_500 {
        return Some("bypass_high_pwr");
    }
    if idle_s >= 15 && x4_hi >= 15 {
        return Some("idle_x4_hi");
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct PowerSample {
    soc: i64,
    chg_label: &'static str,
    bat_mw: i64,
    usb_mw: i64,
    chg_uah: i64,
}

fn read_power_sample(bypass_active: bool) -> PowerSample {
    let bat = Path::new(BAT_DIR);
    let usb = Path::new(USB_DIR);
    let soc = read_i64(&bat.join("capacity")).unwrap_or(-1);
    let chg_uah = read_i64(&bat.join("charge_counter")).unwrap_or(-1);
    let raw_status = fs::read_to_string(bat.join("status"))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let bat_v_uv = read_i64(&bat.join("voltage_now")).unwrap_or(0);
    let bat_i_ua = read_i64(&bat.join("current_now")).unwrap_or(0);
    let bat_mw = compute_signed_bat_mw(&raw_status, bat_v_uv, bat_i_ua);

    let usb_online = read_i64(&usb.join("online")).unwrap_or(0) > 0
        || read_i64(&Path::new(UCSI_USB_DIR).join("online")).unwrap_or(0) > 0;
    let usb_mw = if usb_online {
        let usb_v_uv = read_i64(&usb.join("voltage_now")).unwrap_or(0);
        let usb_i_ua = read_i64(&usb.join("current_now")).unwrap_or(0);
        ((usb_v_uv.unsigned_abs() as u128 * usb_i_ua.unsigned_abs() as u128) / 1_000_000_000) as i64
    } else {
        0
    };

    let chg_label = if bypass_active {
        "bypass"
    } else if raw_status == "discharging" {
        "discharging"
    } else if raw_status == "charging" {
        if bat_i_ua == 0 && usb_online {
            "bypass"
        } else {
            "charging"
        }
    } else if raw_status == "full" {
        "full"
    } else {
        "unknown"
    };

    PowerSample {
        soc,
        chg_label,
        bat_mw,
        usb_mw,
        chg_uah,
    }
}

/// Positive = battery discharging power (mW), negative = battery charging power (mW), 0 = idle/bypass.
fn compute_signed_bat_mw(status_lower: &str, voltage_uv: i64, current_ua: i64) -> i64 {
    let mag = ((voltage_uv.unsigned_abs() as u128 * current_ua.unsigned_abs() as u128)
        / 1_000_000_000) as i64;
    if mag == 0 {
        return 0;
    }
    match status_lower {
        "discharging" => mag,
        "charging" => -mag,
        _ => {
            if current_ua < 0 {
                mag
            } else {
                -mag
            }
        }
    }
}

#[derive(Debug, Default)]
struct HwDelta {
    gpu_on: u8,
    gpu_mhz: u32,
    c_busy: [u8; 4],
    c_deep: [u8; 4],
    c_mhz: [u32; 4],
    x4_hi: u8,
}

fn read_hw_counters(now_boot_ms: u64) -> HwCounters {
    let mut hw = HwCounters {
        boottime_ms: now_boot_ms,
        ..Default::default()
    };

    if let Ok(stat) = fs::read_to_string("/proc/stat") {
        hw.cpu_stat = parse_proc_stat_cpus(&stat);
    }

    for cpu in 0..8 {
        let p = format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle/state1/time");
        hw.cpu_deep_us[cpu] = read_u64(Path::new(&p)).unwrap_or(0);
    }

    for (ci, pol) in CLUSTER_POLICIES.iter().enumerate() {
        let p = format!("/sys/devices/system/cpu/cpufreq/policy{pol}/stats/time_in_state");
        if let Ok(s) = fs::read_to_string(&p) {
            hw.cluster_freq[ci] = parse_time_in_state(&s);
        }
    }

    let pm_dir = Path::new(GPU_PM_DIR);
    hw.gpu_active_ms = read_u64(&pm_dir.join("runtime_active_time"));
    hw.gpu_suspended_ms = read_u64(&pm_dir.join("runtime_suspended_time"));
    if let Ok(s) = fs::read_to_string(GPU_TRANS_STAT) {
        hw.gpu_freq_ms = parse_devfreq_trans_stat(&s);
    }

    hw
}

fn compute_hw_delta(prev: &HwCounters, cur: &HwCounters) -> HwDelta {
    let mut out = HwDelta::default();
    let dt_ms = cur.boottime_ms.saturating_sub(prev.boottime_ms);
    let dt_us = dt_ms.saturating_mul(1_000);

    for (ci, cpus) in CLUSTER_CPUS.iter().enumerate() {
        // Busy % from /proc/stat delta across cluster CPUs
        let mut busy_d = 0u64;
        let mut tot_d = 0u64;
        for &c in *cpus {
            let (pb, pt) = prev.cpu_stat[c];
            let (cb, ct) = cur.cpu_stat[c];
            busy_d = busy_d.saturating_add(cb.saturating_sub(pb));
            tot_d = tot_d.saturating_add(ct.saturating_sub(pt));
        }
        if tot_d > 0 {
            out.c_busy[ci] = ((busy_d.saturating_mul(100) + tot_d / 2) / tot_d).min(100) as u8;
        }

        // Deep-sleep % from cpuidle state1/time delta
        if dt_us > 0 {
            let mut deep_d = 0u64;
            for &c in *cpus {
                deep_d = deep_d.saturating_add(cur.cpu_deep_us[c].saturating_sub(prev.cpu_deep_us[c]));
            }
            let denom = dt_us.saturating_mul(cpus.len() as u64);
            if denom > 0 {
                out.c_deep[ci] = ((deep_d.saturating_mul(100) + denom / 2) / denom).min(100) as u8;
            }
        }

        // Weighted avg MHz from time_in_state delta
        let (avg_mhz, hi_pct) = compute_freq_delta_mhz(
            &prev.cluster_freq[ci],
            &cur.cluster_freq[ci],
            if ci == 3 { Some(X4_HIGH_KHZ) } else { None },
        );
        out.c_mhz[ci] = avg_mhz;
        if ci == 3 {
            out.x4_hi = hi_pct;
        }
    }

    // GPU runtime active %
    if let (Some(pa), Some(ca)) = (prev.gpu_active_ms, cur.gpu_active_ms) {
        let act_d = ca.saturating_sub(pa);
        let denom = match (prev.gpu_suspended_ms, cur.gpu_suspended_ms) {
            (Some(ps), Some(cs)) => {
                let sum = act_d.saturating_add(cs.saturating_sub(ps));
                if sum > 0 { sum } else { dt_ms }
            }
            _ => dt_ms,
        };
        if denom > 0 {
            out.gpu_on = ((act_d.saturating_mul(100) + denom / 2) / denom).min(100) as u8;
        }
    }

    // GPU weighted avg MHz from trans_stat delta
    out.gpu_mhz = compute_gpu_delta_mhz(&prev.gpu_freq_ms, &cur.gpu_freq_ms);

    out
}

fn parse_proc_stat_cpus(content: &str) -> [(u64, u64); 8] {
    let mut res = [(0u64, 0u64); 8];
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(idx_s) = parts.next() else {
            continue;
        };
        let Ok(idx) = idx_s.parse::<usize>() else {
            continue;
        };
        if idx >= 8 {
            continue;
        }
        let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
        if vals.len() < 4 {
            continue;
        }
        let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
        let total: u64 = vals.iter().copied().fold(0u64, u64::saturating_add);
        res[idx] = (total.saturating_sub(idle), total);
    }
    res
}

fn parse_time_in_state(content: &str) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(t)) = (it.next(), it.next()) {
            if let (Ok(khz), Ok(ticks)) = (k.parse::<u64>(), t.parse::<u64>()) {
                out.push((khz, ticks));
            }
        }
    }
    out
}

fn compute_freq_delta_mhz(
    prev: &[(u64, u64)],
    cur: &[(u64, u64)],
    hi_khz_thresh: Option<u64>,
) -> (u32, u8) {
    let mut sum_khz_ticks: u128 = 0;
    let mut tot_ticks: u128 = 0;
    let mut hi_ticks: u128 = 0;
    for &(khz, ct) in cur {
        let pt = prev
            .iter()
            .find(|&&(pk, _)| pk == khz)
            .map(|&(_, t)| t)
            .unwrap_or(0);
        let d = ct.saturating_sub(pt) as u128;
        if d == 0 {
            continue;
        }
        sum_khz_ticks = sum_khz_ticks.saturating_add((khz as u128).saturating_mul(d));
        tot_ticks = tot_ticks.saturating_add(d);
        if let Some(th) = hi_khz_thresh {
            if khz >= th {
                hi_ticks = hi_ticks.saturating_add(d);
            }
        }
    }
    if tot_ticks == 0 {
        return (0, 0);
    }
    let avg_mhz = ((sum_khz_ticks / tot_ticks) / 1000).min(u32::MAX as u128) as u32;
    let hi_pct = (hi_ticks.saturating_mul(100).saturating_add(tot_ticks / 2) / tot_ticks).min(100) as u8;
    (avg_mhz, hi_pct)
}

fn parse_devfreq_trans_stat(content: &str) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start_matches([' ', '*']);
        let Some((freq_part, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let Ok(freq_hz) = freq_part.trim().parse::<u64>() else {
            continue;
        };
        if freq_hz < 1_000_000 {
            continue;
        }
        let Some(last_tok) = rest.split_whitespace().last() else {
            continue;
        };
        if let Ok(ms) = last_tok.parse::<u64>() {
            out.push((freq_hz / 1_000_000, ms));
        }
    }
    out
}

fn compute_gpu_delta_mhz(prev: &[(u64, u64)], cur: &[(u64, u64)]) -> u32 {
    let mut sum: u128 = 0;
    let mut tot: u128 = 0;
    for &(mhz, cms) in cur {
        let pms = prev
            .iter()
            .find(|&&(pm, _)| pm == mhz)
            .map(|&(_, m)| m)
            .unwrap_or(0);
        let d = cms.saturating_sub(pms) as u128;
        if d == 0 {
            continue;
        }
        sum = sum.saturating_add((mhz as u128).saturating_mul(d));
        tot = tot.saturating_add(d);
    }
    if tot == 0 {
        0
    } else {
        (sum / tot).min(u32::MAX as u128) as u32
    }
}

fn scan_proc_cpu_ticks() -> HashMap<i32, (String, u64)> {
    let mut map = HashMap::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return map;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = s.parse::<i32>() else {
            continue;
        };
        let stat_path = ent.path().join("stat");
        let Ok(raw) = fs::read_to_string(&stat_path) else {
            continue;
        };
        if let Some((comm, ticks)) = parse_pid_stat_comm_ticks(&raw) {
            map.insert(pid, (comm, ticks));
        }
    }
    map
}

fn parse_pid_stat_comm_ticks(raw: &str) -> Option<(String, u64)> {
    let lparen = raw.find('(')?;
    let rparen = raw.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let comm = raw[lparen + 1..rparen].to_string();
    let after = raw.get(rparen + 2..)?;
    // Fields after ") ": 0=state, 1=ppid, ..., 11=utime, 12=stime
    let mut it = after.split_whitespace();
    let utime = it.nth(11)?.parse::<u64>().ok()?;
    let stime = it.next()?.parse::<u64>().ok()?;
    Some((comm, utime.saturating_add(stime)))
}

fn compute_top_procs(
    before: &HashMap<i32, (String, u64)>,
    after: &HashMap<i32, (String, u64)>,
    dt_ms: u64,
    limit: usize,
) -> Vec<TopProcEntry> {
    if dt_ms == 0 {
        return Vec::new();
    }
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let mut deltas: Vec<(i32, &str, u64)> = Vec::new();
    for (&pid, (comm, t1)) in after {
        if let Some((before_comm, t0)) = before.get(&pid) {
            if before_comm != comm {
                continue;
            }
            let d = t1.saturating_sub(*t0);
            if d > 0 {
                deltas.push((pid, comm.as_str(), d));
            }
        }
    }
    deltas.sort_by(|a, b| b.2.cmp(&a.2));
    deltas.truncate(limit);

    deltas
        .into_iter()
        .map(|(pid, comm, d_ticks)| {
            // Percentage of one full CPU core (can exceed 100 for multi-threaded processes)
            let pct = ((d_ticks as u128 * 100_000) / (clk_tck as u128 * dt_ms as u128))
                .min(800) as u16;
            let (cpus, cg) = read_pid_cgroup_info(pid);
            TopProcEntry {
                comm: comm.to_string(),
                pct,
                cpus,
                cg,
            }
        })
        .collect()
}

fn read_pid_cgroup_info(pid: i32) -> (String, String) {
    let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return (String::new(), String::new());
    };
    let rel = raw
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("")
        .trim();
    if rel.is_empty() {
        return (String::new(), String::new());
    }
    let trimmed = rel.trim_start_matches('/');
    let cpus_path = Path::new("/sys/fs/cgroup")
        .join(trimmed)
        .join("cpuset.cpus.effective");
    let cpus = fs::read_to_string(cpus_path)
        .unwrap_or_default()
        .trim()
        .to_string();
    let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
    (cpus, leaf)
}

fn read_i64(p: &Path) -> Option<i64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn read_u64(p: &Path) -> Option<u64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

fn round1_mc(mc: i64) -> f32 {
    let clamped = mc.clamp(-200_000, 300_000);
    ((clamped as f32) / 100.0).round() / 10.0
}

fn round1_f64(v: f64) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    let clamped = v.min(1_000_000.0);
    ((clamped * 10.0).round() / 10.0) as f32
}

fn unix_now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn boottime_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        if libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) != 0 {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000)
        .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000_000)
}

fn format_local_date(ts: i64) -> String {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "unknown".to_string();
        }
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_bat_mw_sign_matches_status() {
        assert_eq!(compute_signed_bat_mw("discharging", 4_300_000, -500_000), 2150);
        assert_eq!(compute_signed_bat_mw("discharging", 4_300_000, 500_000), 2150);
        assert_eq!(compute_signed_bat_mw("charging", 4_300_000, 2_000_000), -8600);
        assert_eq!(compute_signed_bat_mw("charging", 4_300_000, 0), 0);
    }

    #[test]
    fn parse_proc_stat_extracts_all_8_cores() {
        let sample = "\
cpu  100 0 100 800 0 0 0 0 0 0
cpu0 10 0 20 70 0 0 0 0 0 0
cpu1 50 0 50 100 0 0 0 0 0 0
cpu7 5 0 5 90 10 0 0 0 0 0
";
        let got = parse_proc_stat_cpus(sample);
        assert_eq!(got[0], (30, 100));
        assert_eq!(got[1], (100, 200));
        assert_eq!(got[7], (10, 110));
    }

    #[test]
    fn parse_time_in_state_and_x4_hi_ratio() {
        let prev = parse_time_in_state("480000 1000\n2265600 100\n3110400 50\n");
        let cur = parse_time_in_state("480000 1050\n2265600 125\n3110400 75\n");
        let (avg_mhz, hi_pct) = compute_freq_delta_mhz(&prev, &cur, Some(X4_HIGH_KHZ));
        // 50 ticks @ 480 + 25 @ 2265.6 + 25 @ 3110.4 -> avg = 1584 MHz, hi = 50%
        assert_eq!(avg_mhz, 1584);
        assert_eq!(hi_pct, 50);
    }

    #[test]
    fn parse_devfreq_trans_stat_and_delta_mhz() {
        let s1 = "\
     From  :   To
           : 155000000 366000000   time(ms)
* 155000000:         0        10    1000
  366000000:        10         0     500
Total transition : 20
";
        let s2 = "\
     From  :   To
           : 155000000 366000000   time(ms)
* 155000000:         0        12    1300
  366000000:        12         0     600
Total transition : 24
";
        let p = parse_devfreq_trans_stat(s1);
        let c = parse_devfreq_trans_stat(s2);
        assert_eq!(p, vec![(155, 1000), (366, 500)]);
        // 300ms @ 155 + 100ms @ 366 = 83100 / 400 = 207 MHz
        assert_eq!(compute_gpu_delta_mhz(&p, &c), 207);
    }

    #[test]
    fn parse_pid_stat_handles_spaces_and_parens_in_comm() {
        let line = "1234 (Web Content (1)) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 1 0 0";
        let (comm, ticks) = parse_pid_stat_comm_ticks(line).expect("parsed");
        assert_eq!(comm, "Web Content (1)");
        assert_eq!(ticks, 300);
    }

    #[test]
    fn anomaly_triggers_only_on_expected_conditions() {
        assert_eq!(detect_anomaly(30, false, 2200, 0, 0, 0), None);
        assert_eq!(detect_anomaly(5, false, 4500, 0, 0, 20), None); // user active
        assert_eq!(detect_anomaly(20, false, 3800, 0, 0, 0), Some("idle_high_pwr"));
        assert_eq!(detect_anomaly(20, true, 0, 4800, 0, 0), Some("bypass_high_pwr"));
        assert_eq!(detect_anomaly(0, false, 2000, 0, 4, 0), Some("hz_flip"));
        assert_eq!(detect_anomaly(20, false, 2000, 0, 0, 20), Some("idle_x4_hi"));
    }

    #[test]
    fn logger_writes_valid_daily_jsonl_without_deleting() {
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-telem-test-{}-{}",
            std::process::id(),
            boottime_ms()
        ));
        let mut logger = TelemetryLogger::with_dir(dir.clone());
        logger.emit(
            SchedTelemetryInput {
                event: "boot",
                screen_on: true,
                profile: "balanced",
                refresh_hz: 30,
                hz_flips: 0,
                pulses: 0,
                cg_reapplies: 0,
                media_active: false,
                waydroid_active: false,
                pen_active: false,
                bypass_active: false,
                idle_s: 12,
                skin_mc: 28_500,
                cpu_mc: 33_200,
                gpu_irq_hz: 61.2,
                iris_irq_hz: 0.0,
            },
            true,
        );
        let day = format_local_date(unix_now_s());
        let file = dir.join(format!("sched-telemetry-{day}.jsonl"));
        let content = fs::read_to_string(&file).expect("jsonl written");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let v: serde_json::Value = serde_json::from_str(lines[0]).expect("valid json");
        assert_eq!(v["v"], 1);
        assert_eq!(v["ev"], "boot");
        assert_eq!(v["prof"], "balanced");
        assert_eq!(v["hz"], 30);
        assert_eq!(v["skin_c"], 28.5);
        assert!(v.get("top").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_finite_irq_and_overflow_stat_do_not_drop_records_or_panic() {
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-telem-nan-{}-{}",
            std::process::id(),
            boottime_ms()
        ));
        let mut logger = TelemetryLogger::with_dir(dir.clone());
        logger.accumulate_sample(f64::NAN, f64::INFINITY, false);
        logger.emit(
            SchedTelemetryInput {
                event: "tick",
                screen_on: true,
                profile: "balanced",
                refresh_hz: 60,
                hz_flips: 0,
                pulses: 0,
                cg_reapplies: 0,
                media_active: false,
                waydroid_active: false,
                pen_active: false,
                bypass_active: false,
                idle_s: 0,
                skin_mc: i64::MAX,
                cpu_mc: i64::MIN,
                gpu_irq_hz: f64::NAN,
                iris_irq_hz: f64::NEG_INFINITY,
            },
            true,
        );
        let day = format_local_date(unix_now_s());
        let content = fs::read_to_string(dir.join(format!("sched-telemetry-{day}.jsonl"))).unwrap();
        let v: serde_json::Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(v["gpu_irq"], 0.0);
        assert_eq!(v["iris_irq"], 0.0);
        let huge_stat = format!("cpu0 {} {} 0 100
", u64::MAX, u64::MAX);
        let parsed = parse_proc_stat_cpus(&huge_stat);
        assert_eq!(parsed[0].1, u64::MAX);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_ntp_epoch_timestamps_are_dropped_before_disk_flush() {
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-telem-prentp-{}-{}",
            std::process::id(),
            boottime_ms()
        ));
        let mut logger = TelemetryLogger::with_dir(dir.clone());
        let pre_ntp_ts = 3_979_615i64; // 1970-02-16
        let rec = TelemetryRecord {
            v: TELEMETRY_SCHEMA_VERSION,
            ts: pre_ntp_ts,
            dt: 0,
            ev: "boot",
            scr: 1,
            prof: "balanced",
            hz: 120,
            hz_flips: 0,
            pulses: 0,
            cg_re: 0,
            med: 0,
            wd: 0,
            pen: 0,
            idle_s: 0,
            soc: 80,
            chg: "discharging",
            bypass: 0,
            bat_mw: 1800,
            usb_mw: 0,
            chg_uah: 0,
            bl: 512,
            skin_c: 26.0,
            cpu_c: 31.0,
            gpu_irq: 0.0,
            iris_irq: 0.0,
            gpu_on: 0,
            gpu_mhz: 0,
            c_busy: [0; 4],
            c_deep: [0; 4],
            c_mhz: [0; 4],
            x4_hi: 0,
            reason: None,
            top: Vec::new(),
        };
        logger.push_record(pre_ntp_ts, &rec, true);
        assert!(logger.buf.is_empty());
        assert!(!dir.exists());
    }
}
