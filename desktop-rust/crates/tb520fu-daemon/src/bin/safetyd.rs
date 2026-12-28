// SPDX-License-Identifier: MIT
//! `tb520fu-safetyd`: Minimal, fault-isolated root hardware safety supervisor for TB520FU.
//!
//! Owns ONLY safety-critical hardware loops so desktop/tuning restarts never disrupt them:
//! - Power key short/long press + Pogo folio lid switch (`SW_LID`) + KTZ8866 dark-boot recovery
//! - Magnetic Hall sensor + TLMM GPIO 178 + Lenovo Qi stylus wireless charging state machine
//! - Lenovo ADSP battery protection (`90%` bypass limit) & maintenance mode (`safety.json`)
//! - `systemd-logind` `PrepareForSleep` delay inhibitor (cuts 5V Qi coil before S3, logs drain)
//! - PMK8550 SDAM2 `0x7150` one-shot Android bootflag & safe reboot/poweroff
//! - Rear dual-LED torch (`v4l-subdev*` / sysfs)
//! - Root-only IPC socket `/run/tb520fu-safetyd.sock` (`0600 root:root` + `SO_PEERCRED uid==0`)
//! - systemd `Type=notify` readiness & `WatchdogSec=` liveness supervision

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};

use tb520fu_daemon::dual_led::{
    FlashThermalGuard, LedDuty, MixedLed, PreflashPhase, PreflashRequest, PreflashSequencer,
    MAX_CCT_K, MIN_CCT_K,
};
use tb520fu_daemon::hardware::{
    apply_charge_limit, apply_charge_limit_preserving_stop, normalize_charge_limit,
    read_battery_maintenance, read_flash_therm_c, set_battery_maintenance, set_charging_enabled,
    set_dual_led_duty, set_torch, LenovoHqSysfs, SafetyConf,
};
use tb520fu_daemon::pen_charge::{spawn_pen_charge_thread, PenSleepSync, PenTelemetry};
use tb520fu_daemon::power_key::{self, is_panel_on, spawn_power_key_thread_supervised};
use tb520fu_daemon::protocol::{
    peer_uid_raw, wake_eventfd, SafetyReq, SafetyStatus, MAX_IPC_LINE_BYTES, SAFETY_SOCK_PATH,
};
use tb520fu_daemon::sd_notify;
use tb520fu_daemon::sync_util::lock_unpoison;
use tb520fu_daemon::thermal::{
    read_board_readings_from_dir, write_thermal_state_file, ThermalGuard, ThermalReport,
    IIO_ADC_DIR, THERMAL_STATE_DIR,
};

const SUSPEND_LOG_PATH: &str = "/var/lib/tb520fu/suspend-log.jsonl";
const MAX_SAFETY_CLIENTS: usize = 16;

/// Sample the 15 PMIC NTC probes on every 4th systemd watchdog tick (~60 s at WatchdogSec=30s)
/// plus whenever the torch is energised. The sample is skipped outright while the panel is off,
/// no charger is online and the torch is off, so idle / S3 keeps its existing wakeup profile.
const THERMAL_TICK_DIVISOR: u32 = 4;
const USB_ONLINE_PATHS: [&str; 2] = [
    "/sys/class/power_supply/qcom-battmgr-usb/online",
    "/sys/class/power_supply/ucsi-source-psy-pmic_glink.ucsi.01/online",
];

const SDAM_EXPECTED_SUFFIX: &str = "/pmic@0/nvram@7100";
const BOOTFLAG_OFFSET: u64 = 0x50;
const BOOTFLAG_ANDROID_MAGIC: u8 = 0xa5;
const BOOTFLAG_FASTBOOT_MAGIC: u8 = 0xa6;

fn find_sdam2_nvmem_path() -> Result<PathBuf, String> {
    let entries = fs::read_dir("/sys/bus/nvmem/devices")
        .map_err(|e| format!("read /sys/bus/nvmem/devices: {e}"))?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("spmi_sdam"))
        .collect();
    names.sort();
    for name in names {
        let base = PathBuf::from("/sys/bus/nvmem/devices").join(&name);
        let Ok(target) = fs::canonicalize(base.join("of_node")) else {
            continue;
        };
        if target.to_string_lossy().ends_with(SDAM_EXPECTED_SUFFIX) {
            return Ok(base.join("nvmem"));
        }
    }
    Err(format!(
        "no spmi_sdam* device matching *{SDAM_EXPECTED_SUFFIX}"
    ))
}

fn sdam2_read_bootflag() -> Result<u8, String> {
    let nvmem = find_sdam2_nvmem_path()?;
    let mut f = fs::File::open(&nvmem).map_err(|e| format!("open {}: {e}", nvmem.display()))?;
    f.seek(SeekFrom::Start(BOOTFLAG_OFFSET))
        .map_err(|e| format!("seek {BOOTFLAG_OFFSET:#x}: {e}"))?;
    let mut b = [0u8; 1];
    f.read_exact(&mut b).map_err(|e| format!("read bootflag: {e}"))?;
    Ok(b[0])
}

fn sdam2_write_bootflag(val: u8) -> Result<(), String> {
    let nvmem = find_sdam2_nvmem_path()?;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&nvmem)
        .map_err(|e| format!("open rw {}: {e}", nvmem.display()))?;
    f.seek(SeekFrom::Start(BOOTFLAG_OFFSET))
        .map_err(|e| format!("seek {BOOTFLAG_OFFSET:#x}: {e}"))?;
    f.write_all(&[val])
        .map_err(|e| format!("write {val:#04x}: {e}"))?;
    f.seek(SeekFrom::Start(BOOTFLAG_OFFSET))
        .map_err(|e| format!("seek verify {BOOTFLAG_OFFSET:#x}: {e}"))?;
    let mut got = [0u8; 1];
    f.read_exact(&mut got).map_err(|e| format!("readback: {e}"))?;
    if got[0] != val {
        return Err(format!("bootflag readback {:#04x} != {val:#04x}", got[0]));
    }
    Ok(())
}

fn read_i64_sysfs(path: &str) -> Option<i64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn clock_sec(clk: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(clk, &mut ts);
    }
    (ts.tv_sec as f64) + (ts.tv_nsec as f64) * 1e-9
}

#[derive(Serialize)]
struct SuspendLogEntry {
    ts_start: i64,
    ts_end: i64,
    slept_s: f64,
    cap_before: i64,
    cap_after: i64,
    uah_before: i64,
    uah_after: i64,
    drain_mah: f64,
    avg_ma: f64,
}

fn append_suspend_log(entry: &SuspendLogEntry) {
    let Ok(line) = serde_json::to_string(entry) else {
        return;
    };
    let p = std::path::Path::new(SUSPEND_LOG_PATH);
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        return;
    }
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut lines: Vec<String> = fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(ToOwned::to_owned)
        .collect();
    lines.push(line);
    if lines.len() > 200 {
        let drop_n = lines.len() - 200;
        lines.drain(0..drop_n);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    let tmp = PathBuf::from(format!("{SUSPEND_LOG_PATH}.tmp.{}", std::process::id()));
    if fs::write(&tmp, out).is_ok() && fs::rename(&tmp, p).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

#[derive(Clone)]
struct SafetyRuntimeState {
    conf: SafetyConf,
    torch_on: bool,
    maint_active: bool,
    battery_cv_mv: i32,
    /// Dual-tone lamp request (level/CCT) + last applied thermal cap.
    lamp: MixedLed,
    /// Duty pair currently written to `white:flash-1` / `yellow:flash-0`.
    applied_duty: LedDuty,
    /// Flash NTC hysteresis latch (same policy/caps as `pve/C7 thermal.rs`).
    flash_thermal: FlashThermalGuard,
    /// Last flashed NTC reading in degrees Celsius (for status).
    flash_temp_c: Option<f64>,
    /// Pre-flash / main pulse sequencer (pure; driven by a one-shot task or the watchdog tick).
    preflash: PreflashSequencer,
}

impl SafetyRuntimeState {
    fn new(conf: SafetyConf, maint_active: bool, battery_cv_mv: i32) -> Self {
        Self {
            conf,
            torch_on: false,
            maint_active,
            battery_cv_mv,
            lamp: MixedLed::default(),
            applied_duty: LedDuty::OFF,
            flash_thermal: FlashThermalGuard::default(),
            flash_temp_c: None,
            preflash: PreflashSequencer::new(80),
        }
    }
}

/// Multi-probe PMIC NTC guard runtime owned by `tb520fu-safetyd`.
struct ThermalRuntime {
    guard: ThermalGuard,
    report: ThermalReport,
    /// Whether ADSP charging has actually been switched off by the USB-C guard.
    charge_stopped: bool,
    /// Torch brightness percentage last written by the camera-flash guard.
    torch_cap_applied: u8,
}

impl ThermalRuntime {
    fn new() -> Self {
        Self {
            guard: ThermalGuard::new(),
            report: ThermalReport::nominal(),
            charge_stopped: false,
            torch_cap_applied: 100,
        }
    }
}

struct SafetyCtx {
    hq: Arc<LenovoHqSysfs>,
    pen: Arc<PenTelemetry>,
    state: Mutex<SafetyRuntimeState>,
    thermal: Mutex<ThermalRuntime>,
    resume_seq: AtomicU64,
}

impl SafetyCtx {
    fn build_status(&self, ok: bool, error: Option<String>) -> SafetyStatus {
        let st = lock_unpoison(&self.state).clone();
        let pen_docked = self.pen.docked.load(Ordering::Relaxed);
        let pen_hall_ready = self.pen.hall_ready.load(Ordering::Acquire);
        let pen_tx = pen_docked && self.pen.tx_on.load(Ordering::Relaxed);
        let pen_charging = pen_tx && self.pen.charging.load(Ordering::Relaxed);
        let pen_level = if pen_docked {
            self.pen.level.load(Ordering::Relaxed)
        } else {
            -1
        };
        let pen_iin_ma = if pen_tx {
            self.pen.iin_ma.load(Ordering::Relaxed)
        } else {
            0
        };
        let (thermal, charge_blocked) = {
            let rt = lock_unpoison(&self.thermal);
            (rt.report.clone(), rt.report.charge_blocked)
        };
        SafetyStatus {
            ok,
            error,
            torch: st.torch_on,
            charge_limit: st.conf.charge_limit,
            battery_maintenance: st.maint_active,
            battery_cv_mv: st.battery_cv_mv,
            pen_docked,
            pen_hall_ready,
            pen_tx,
            pen_charging,
            pen_level,
            pen_iin_ma,
            panel_on: is_panel_on(),
            resume_seq: self.resume_seq.load(Ordering::Acquire),
            thermal: Some(thermal),
            charge_blocked,
            lamp_level_pct: st.lamp.level_pct,
            lamp_cct_k: st.lamp.cct_k,
            lamp_cool: st.applied_duty.cool,
            lamp_warm: st.applied_duty.warm,
            lamp_cap_pct: st.lamp.cap_pct,
            flash_state: st.flash_thermal.state().as_str().into(),
            flash_temp_c: st.flash_temp_c,
            preflash_active: st.preflash.is_active(),
            preflash_phase: st.preflash.phase().as_str().into(),
        }
    }
}

fn charger_online() -> bool {
    USB_ONLINE_PATHS
        .iter()
        .any(|p| read_i64_sysfs(p).unwrap_or(0) > 0)
}

fn log_thermal_transitions(prev: &ThermalReport, cur: &ThermalReport) {
    for (name, a, b) in [
        ("USB-C 接口", prev.usb_conn_state, cur.usb_conn_state),
        ("闪光灯", prev.flash_state, cur.flash_state),
        ("外壳体感", prev.skin_state, cur.skin_state),
        ("UFS 闪存", prev.ufs_state, cur.ufs_state),
        ("无线网卡", prev.wlan_state, cur.wlan_state),
    ] {
        if a != b {
            eprintln!(
                "tb520fu-safetyd[thermal]: {name} guard {} -> {}",
                a.as_str(),
                b.as_str()
            );
        }
    }
    if prev.alert != cur.alert {
        match &cur.alert {
            Some(a) => eprintln!("tb520fu-safetyd[thermal]: ALERT {a}"),
            None => eprintln!("tb520fu-safetyd[thermal]: alert cleared"),
        }
    }
}

/// One low-frequency thermal sample plus its hardware actions. Blocking: only called from
/// `spawn_blocking` (or before the async runtime starts), never from the hot IPC path.
fn thermal_tick(ctx: &SafetyCtx, force: bool) -> Option<ThermalReport> {
    let torch_on = lock_unpoison(&ctx.state).torch_on;
    if !force && !torch_on && !is_panel_on() && !charger_online() {
        return None;
    }
    let readings = read_board_readings_from_dir(Path::new(IIO_ADC_DIR));
    let (report, prev) = {
        let mut rt = lock_unpoison(&ctx.thermal);
        let prev = rt.report.clone();
        let report = rt.guard.observe(&readings);
        rt.report = report.clone();
        (report, prev)
    };
    log_thermal_transitions(&prev, &report);

    // USB-C receptacle over-temperature: stop ADSP charging, restore once cooled.
    // `report.charge_blocked` is latched in ThermalGuard across SensorFault and the
    // post-fault Nominal re-evaluation, so a missing probe can never write prop 28 = 1.
    let desired_stop = report.charge_blocked;
    let applied_stop = lock_unpoison(&ctx.thermal).charge_stopped;
    if desired_stop != applied_stop {
        if set_charging_enabled(&ctx.hq, !desired_stop) {
            lock_unpoison(&ctx.thermal).charge_stopped = desired_stop;
            eprintln!(
                "tb520fu-safetyd[thermal]: USB-C 接口 {} -> 充电{}",
                if desired_stop { "过热" } else { "已降温" },
                if desired_stop {
                    "已停止 (HQ_PROP_CHARGING_ENABLE=0)"
                } else {
                    "已恢复 (HQ_PROP_CHARGING_ENABLE=1)"
                }
            );
        } else {
            eprintln!(
                "tb520fu-safetyd[thermal]: 写入 HQ_PROP_CHARGING_ENABLE={} 失败，下次采样重试",
                i32::from(!desired_stop)
            );
        }
    }

    // Camera-flash NTC: derate or force off a dual-tone lamp/torch that is currently on,
    // strictly taking `min()` against `st.flash_thermal.cap_pct()` (never override a
    // critical hysteresis latch at 54°C) and performing sysfs writes OUTSIDE `ctx.state`.
    if torch_on {
        let cap = report.torch_cap_pct;
        let applied = lock_unpoison(&ctx.thermal).torch_cap_applied;
        if cap != applied {
            let (eff_cap, duty_to_write) = {
                let mut st = lock_unpoison(&ctx.state);
                let latch_cap = st.flash_thermal.cap_pct();
                let eff_cap = cap.min(latch_cap);
                st.lamp.cap_pct = eff_cap;
                st.lamp.recompute();
                let duty = steady_lamp_duty(&st);
                let write_needed = st.applied_duty != duty;
                if !write_needed {
                    st.torch_on = !duty.is_off();
                }
                (eff_cap, if write_needed { Some(duty) } else { None })
            };
            let ok = match duty_to_write {
                Some(duty) => {
                    let wrote = set_dual_led_duty(duty);
                    if wrote {
                        let mut st = lock_unpoison(&ctx.state);
                        st.applied_duty = duty;
                        st.torch_on = !duty.is_off();
                    }
                    wrote
                }
                None => true,
            };
            if ok {
                lock_unpoison(&ctx.thermal).torch_cap_applied = eff_cap;
                if eff_cap == 0 {
                    eprintln!("tb520fu-safetyd[thermal]: 闪光灯过热 -> 手电筒强制关闭");
                } else {
                    eprintln!("tb520fu-safetyd[thermal]: 闪光灯过温 -> 手电筒降至 {eff_cap}%");
                }
            }
        }
    }

    // Publish for tb520fu-tuned (HBM cap) and tb520fu-settings (health panel). Non-fatal.
    let _ = write_thermal_state_file(Path::new(THERMAL_STATE_DIR), &report);
    Some(report)
}

/// Monotonic millisecond clock for the pre-flash sequencer.
fn monotonic_ms() -> u64 {
    (clock_sec(libc::CLOCK_MONOTONIC) * 1000.0).max(0.0) as u64
}

/// Sample `pm8550_cam_flash_therm` once and advance the flash thermal latch.
///
/// Called only from explicit lamp IPC requests and from the existing systemd watchdog
/// tick while the lamp or pre-flash is lit: no timer, thread or wakeup is added, so the
/// daemon keeps its 0 Hz idle profile.
fn refresh_flash_thermal(st: &mut SafetyRuntimeState) -> u8 {
    let temp = read_flash_therm_c();
    st.flash_temp_c = temp;
    st.flash_thermal.observe(temp);
    let cap = st.flash_thermal.cap_pct();
    st.lamp.cap_pct = cap;
    st.lamp.recompute();
    cap
}

/// Write a duty pair to sysfs only when it differs from the last applied pair.
fn apply_duty_locked(st: &mut SafetyRuntimeState, duty: LedDuty) -> bool {
    if st.applied_duty == duty {
        st.torch_on = !duty.is_off();
        return true;
    }
    if set_dual_led_duty(duty) {
        st.applied_duty = duty;
        st.torch_on = !duty.is_off();
        true
    } else {
        false
    }
}

/// Steady-state lamp duty from the current request + thermal cap.
fn steady_lamp_duty(st: &SafetyRuntimeState) -> LedDuty {
    LedDuty {
        cool: st.lamp.cool,
        warm: st.lamp.warm,
    }
}

/// Recompute the steady lamp duty and apply it unless a pre-flash pulse owns the LEDs.
fn apply_steady_lamp(st: &mut SafetyRuntimeState) -> Result<(), String> {
    if st.preflash.is_active() {
        return Ok(());
    }
    let duty = steady_lamp_duty(st);
    if apply_duty_locked(st, duty) {
        Ok(())
    } else {
        Err("failed to write dual-tone flash LED sysfs".into())
    }
}

/// Legacy `SetTorch { enabled }` / `ToggleTorch` semantics, performed WITHOUT holding `ctx.state`
/// across sysfs reads or `v4l2-ctl` fallback subprocesses.
fn set_torch_unlocked(ctx: &SafetyCtx, enabled: Option<bool>) -> bool {
    let flash_temp = read_flash_therm_c();
    let cbf_cap = lock_unpoison(&ctx.thermal).report.torch_cap_pct;
    enum TorchPlan {
        AlreadyApplied,
        DualDuty { duty: LedDuty, try_v4l2_fallback_on_fail: bool },
        ForceOff,
    }
    let plan = {
        let mut st = lock_unpoison(&ctx.state);
        let want = enabled.unwrap_or(!st.torch_on);
        st.flash_temp_c = flash_temp;
        st.flash_thermal.observe(flash_temp);
        let eff_cap = st.flash_thermal.cap_pct().min(cbf_cap);
        st.lamp.cap_pct = eff_cap;
        if want {
            st.lamp.level_pct = 100;
            st.lamp.recompute();
            let duty = steady_lamp_duty(&st);
            if st.preflash.is_active() || st.applied_duty == duty {
                st.torch_on = !duty.is_off();
                TorchPlan::AlreadyApplied
            } else if duty.is_off() {
                st.torch_on = false;
                TorchPlan::AlreadyApplied
            } else {
                TorchPlan::DualDuty {
                    duty,
                    try_v4l2_fallback_on_fail: true,
                }
            }
        } else {
            st.lamp.level_pct = 0;
            st.preflash.cancel();
            st.lamp.recompute();
            TorchPlan::ForceOff
        }
    };

    match plan {
        TorchPlan::AlreadyApplied => true,
        TorchPlan::DualDuty {
            duty,
            try_v4l2_fallback_on_fail,
        } => {
            if set_dual_led_duty(duty) {
                let mut st = lock_unpoison(&ctx.state);
                st.applied_duty = duty;
                st.torch_on = !duty.is_off();
                true
            } else if try_v4l2_fallback_on_fail && set_torch(true) {
                let mut st = lock_unpoison(&ctx.state);
                st.torch_on = true;
                true
            } else {
                false
            }
        }
        TorchPlan::ForceOff => {
            let dual_ok = set_dual_led_duty(LedDuty::OFF);
            let v4l2_ok = set_torch(false);
            let mut st = lock_unpoison(&ctx.state);
            if dual_ok {
                st.applied_duty = LedDuty::OFF;
            }
            st.torch_on = false;
            dual_ok || v4l2_ok
        }
    }
}

/// Drive the pre-flash sequencer from a one-shot Tokio timer (created only when a
/// pre-flash is actually requested, so no idle polling is introduced).
async fn drive_preflash_sequence(ctx: Arc<SafetyCtx>) {
    loop {
        let (wait_ms, phase) = {
            let st = lock_unpoison(&ctx.state);
            (st.preflash.remaining_ms(), st.preflash.phase())
        };
        if matches!(phase, PreflashPhase::Idle) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(u64::from(wait_ms.max(1)) + 1)).await;
        let ctx_step = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let mut st = lock_unpoison(&ctx_step.state);
            let cap = st.flash_thermal.cap_pct();
            let duty = st.preflash.tick(monotonic_ms(), cap);
            let _ = apply_duty_locked(&mut st, duty);
            if st.preflash.phase() == PreflashPhase::Idle && st.lamp.level_pct > 0 {
                // Pre-flash finished: restore the steady lamp request.
                let steady = steady_lamp_duty(&st);
                let _ = apply_duty_locked(&mut st, steady);
            }
        })
        .await;
    }
}

async fn next_bus_msg(stream: &mut zbus::MessageStream) -> Option<zbus::Message> {
    loop {
        let item = std::future::poll_fn(|cx| {
            zbus::export::futures_core::Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)
        })
        .await?;
        if let Ok(msg) = item {
            return Some(msg);
        }
    }
}

async fn acquire_sleep_inhibitor(conn: &zbus::Connection) -> Option<zbus::zvariant::OwnedFd> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(
                "sleep",
                "tb520fu-safetyd",
                "Blank panel, pause stylus wireless TX, and record battery before S3",
                "delay",
            ),
        )
        .await
        .ok()?;
    reply.body().deserialize::<zbus::zvariant::OwnedFd>().ok()
}

async fn run_sleep_monitor(
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    pen_sleep: Arc<PenSleepSync>,
    pen_wake_fd: i32,
    pwrkey_resume_fd: i32,
    ctx: Arc<SafetyCtx>,
) {
    let mut backoff_s: u64 = 2;
    let bat_dir = "/sys/class/power_supply/qcom-battmgr-bat";

    while !shutdown.load(Ordering::Relaxed) {
        let conn = match zbus::Connection::system().await {
            Ok(c) => {
                backoff_s = 2;
                c
            }
            Err(e) => {
                eprintln!(
                    "tb520fu-safetyd[sleep]: system D-Bus connect failed ({e}), retrying in {backoff_s}s"
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_s)) => {}
                    _ = shutdown_notify.notified() => {}
                }
                backoff_s = (backoff_s * 2).min(30);
                continue;
            }
        };

        let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.login1.Manager")
            .and_then(|b| b.member("PrepareForSleep"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &conn, Some(8)).await else {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(backoff_s)) => {}
                _ = shutdown_notify.notified() => {}
            }
            backoff_s = (backoff_s * 2).min(30);
            continue;
        };

        let mut inhibit_fd = acquire_sleep_inhibitor(&conn).await;
        let mut pre_sleep: Option<(i64, f64, i64, i64)> = None;

        while !shutdown.load(Ordering::Relaxed) {
            let msg = tokio::select! {
                _ = shutdown_notify.notified() => break,
                m = next_bus_msg(&mut stream) => match m {
                    Some(m) => m,
                    None => {
                        eprintln!("tb520fu-safetyd[sleep]: D-Bus stream closed, reconnecting...");
                        break;
                    }
                }
            };
            let Ok(entering) = msg.body().deserialize::<bool>() else {
                continue;
            };
            if entering {
                let ps = pen_sleep.clone();
                let pen_stopped = tokio::task::spawn_blocking(move || {
                    ps.enter_sleep_and_wait(pen_wake_fd, Duration::from_millis(2000))
                })
                .await
                .unwrap_or(false);
                if !pen_stopped {
                    eprintln!("tb520fu-safetyd[sleep]: WARNING: stylus TX did not confirm stop within 2s");
                }
                if is_panel_on() {
                    let _ = tokio::task::spawn_blocking(|| power_key::set_screen_blank(true)).await;
                    for _ in 0..50 {
                        if !is_panel_on() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                let ts0 = clock_sec(libc::CLOCK_REALTIME).round() as i64;
                let slept0 = clock_sec(libc::CLOCK_BOOTTIME) - clock_sec(libc::CLOCK_MONOTONIC);
                let cap0 = read_i64_sysfs(&format!("{bat_dir}/capacity")).unwrap_or(-1);
                let uah0 = read_i64_sysfs(&format!("{bat_dir}/charge_counter")).unwrap_or(-1);
                pre_sleep = Some((ts0, slept0, cap0, uah0));
                inhibit_fd = None;
            } else {
                pen_sleep.exit_sleep(pen_wake_fd);
                wake_eventfd(pwrkey_resume_fd);
                if inhibit_fd.is_none() {
                    inhibit_fd = acquire_sleep_inhibitor(&conn).await;
                }
                if let Some((ts0, slept0, cap0, uah0)) = pre_sleep.take() {
                    let ts1 = clock_sec(libc::CLOCK_REALTIME).round() as i64;
                    let slept1 =
                        clock_sec(libc::CLOCK_BOOTTIME) - clock_sec(libc::CLOCK_MONOTONIC);
                    let dslept = (slept1 - slept0).max(0.0);
                    if dslept >= 1.0 {
                        let cap1 = read_i64_sysfs(&format!("{bat_dir}/capacity")).unwrap_or(-1);
                        let uah1 =
                            read_i64_sysfs(&format!("{bat_dir}/charge_counter")).unwrap_or(-1);
                        let drain_mah = if uah0 > 0 && uah1 > 0 {
                            ((uah0 as f64) - (uah1 as f64)) / 1000.0
                        } else {
                            0.0
                        };
                        let avg_ma = if dslept > 1.0 {
                            drain_mah * 3600.0 / dslept
                        } else {
                            0.0
                        };
                        let entry = SuspendLogEntry {
                            ts_start: ts0,
                            ts_end: ts1,
                            slept_s: (dslept * 10.0).round() / 10.0,
                            cap_before: cap0,
                            cap_after: cap1,
                            uah_before: uah0,
                            uah_after: uah1,
                            drain_mah: (drain_mah * 100.0).round() / 100.0,
                            avg_ma: (avg_ma * 100.0).round() / 100.0,
                        };
                        let _ = tokio::task::spawn_blocking(move || append_suspend_log(&entry)).await;
                    }
                }

                // Re-assert Lenovo ADSP battery protection across S3 resume
                let ctx_res = ctx.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let conf = lock_unpoison(&ctx_res.state).conf.clone();
                    let _ = set_battery_maintenance(&ctx_res.hq, conf.battery_maintenance);
                    // Keep a latched USB-C over-temperature stop in force across S3 resume,
                    // even when apply_charge_limit returns false (unconditional re-assert).
                    let charge_blocked = lock_unpoison(&ctx_res.thermal).report.charge_blocked;
                    let _ = apply_charge_limit_preserving_stop(
                        &ctx_res.hq,
                        conf.charge_limit,
                        charge_blocked,
                    );
                    let (maint_active, cv_mv) = read_battery_maintenance(&ctx_res.hq);
                    let mut st = lock_unpoison(&ctx_res.state);
                    st.maint_active = maint_active;
                    st.battery_cv_mv = cv_mv;
                })
                .await;
                ctx.resume_seq.fetch_add(1, Ordering::Release);
            }
        }
    }
}

async fn read_bounded_async_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    buf.clear();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_line(buf).await.map_err(|e| e.to_string())?;
    if n > max_bytes {
        buf.clear();
        return Err("IPC request exceeds maximum line length".into());
    }
    Ok(n)
}

async fn write_reply<W: AsyncWriteExt + Unpin>(w: &mut W, resp: &SafetyStatus) {
    if let Ok(mut js) = serde_json::to_string(resp) {
        js.push('\n');
        let _ = tokio::time::timeout(Duration::from_secs(2), w.write_all(js.as_bytes())).await;
    }
}

async fn handle_safety_client(stream: UnixStream, ctx: Arc<SafetyCtx>) {
    // Defense in depth on top of 0600 root:root socket permissions: strictly root UID 0 ONLY.
    match peer_uid_raw(&stream) {
        Some(0) => {}
        other => {
            eprintln!("tb520fu-safetyd: rejected non-root IPC peer uid={other:?}");
            return;
        }
    }

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    loop {
        let rd = tokio::time::timeout(
            Duration::from_secs(10),
            read_bounded_async_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES),
        )
        .await;
        let Ok(res) = rd else {
            break;
        };
        match res {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                let resp = ctx.build_status(false, Some(e));
                write_reply(&mut write_half, &resp).await;
                break;
            }
        }

        let req = match serde_json::from_str::<SafetyReq>(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                let resp = ctx.build_status(false, Some(format!("malformed safety request: {e}")));
                write_reply(&mut write_half, &resp).await;
                continue;
            }
        };

        let ctx_op = ctx.clone();
        let resp = match req {
            SafetyReq::Status => ctx.build_status(true, None),
            SafetyReq::SetTorch { enabled } => tokio::task::spawn_blocking(move || {
                let ok = set_torch_unlocked(&ctx_op, Some(enabled));
                let _ = thermal_tick(&ctx_op, true);
                if ok {
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("failed to control rear flash LED".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::ToggleTorch => tokio::task::spawn_blocking(move || {
                let ok = set_torch_unlocked(&ctx_op, None);
                let _ = thermal_tick(&ctx_op, true);
                if ok {
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("failed to toggle rear flash LED".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::SetLamp {
                brightness_pct,
                cct_k,
            } => tokio::task::spawn_blocking(move || {
                let mut st = lock_unpoison(&ctx_op.state);
                let cap = refresh_flash_thermal(&mut st);
                st.lamp.level_pct = brightness_pct.min(100);
                if let Some(k) = cct_k {
                    st.lamp.cct_k = k.clamp(MIN_CCT_K, MAX_CCT_K);
                }
                st.lamp.cap_pct = cap;
                if st.lamp.level_pct == 0 {
                    st.preflash.cancel();
                }
                st.lamp.recompute();
                let res = if st.lamp.level_pct == 0 {
                    if apply_duty_locked(&mut st, LedDuty::OFF) {
                        Ok(())
                    } else {
                        Err("failed to switch dual-tone flash LED off".to_string())
                    }
                } else {
                    apply_steady_lamp(&mut st)
                };
                drop(st);
                match res {
                    Ok(()) => ctx_op.build_status(true, None),
                    Err(e) => ctx_op.build_status(false, Some(e)),
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::Preflash {
                preflash_ms,
                main_ms,
                cct_k,
                brightness_pct,
            } => {
                let ctx_pf = ctx_op.clone();
                let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
                    let mut st = lock_unpoison(&ctx_pf.state);
                    let cap = refresh_flash_thermal(&mut st);
                    let req = PreflashRequest {
                        preflash_ms: u32::from(preflash_ms.unwrap_or(150)),
                        main_ms: u32::from(main_ms.unwrap_or(60)),
                        cct_k: cct_k.unwrap_or(st.lamp.cct_k).clamp(MIN_CCT_K, MAX_CCT_K),
                        level_pct: brightness_pct
                            .unwrap_or(if st.lamp.level_pct > 0 {
                                st.lamp.level_pct
                            } else {
                                100
                            })
                            .min(100),
                        main_level_pct: None,
                    };
                    let duty = st
                        .preflash
                        .start(monotonic_ms(), &req, cap)
                        .map_err(|e| e.to_string())?;
                    st.lamp.cap_pct = cap;
                    st.lamp.cct_k = req.cct_k;
                    if apply_duty_locked(&mut st, duty) {
                        Ok(())
                    } else {
                        Err("failed to write dual-tone pre-flash duty".into())
                    }
                })
                .await;
                match res {
                    Ok(Ok(())) => {
                        tokio::spawn(drive_preflash_sequence(ctx_op.clone()));
                        ctx_op.build_status(true, None)
                    }
                    Ok(Err(e)) => ctx_op.build_status(false, Some(e)),
                    Err(e) => ctx_op.build_status(false, Some(e.to_string())),
                }
            }
            SafetyReq::CancelPreflash => tokio::task::spawn_blocking(move || {
                let mut st = lock_unpoison(&ctx_op.state);
                st.preflash.cancel();
                let res = apply_steady_lamp(&mut st);
                drop(st);
                match res {
                    Ok(()) => ctx_op.build_status(true, None),
                    Err(e) => ctx_op.build_status(false, Some(e)),
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::SetChargeLimit { limit } => tokio::task::spawn_blocking(move || {
                let normalized = normalize_charge_limit(limit);
                let charge_blocked = lock_unpoison(&ctx_op.thermal).report.charge_blocked;
                // The latched USB-C stop is re-asserted unconditionally inside
                // `apply_charge_limit_preserving_stop`, even when `applied == false`.
                let applied = apply_charge_limit_preserving_stop(
                    &ctx_op.hq,
                    normalized,
                    charge_blocked,
                );
                if applied {
                    let mut st = lock_unpoison(&ctx_op.state);
                    st.conf.charge_limit = normalized;
                    st.conf.save();
                    drop(st);
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("ADSP charge_limit write failed".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::SetBatteryMaintenance { enabled } => tokio::task::spawn_blocking(move || {
                if set_battery_maintenance(&ctx_op.hq, enabled) {
                    let (maint_active, cv_mv) = read_battery_maintenance(&ctx_op.hq);
                    let mut st = lock_unpoison(&ctx_op.state);
                    st.conf.battery_maintenance = enabled;
                    st.maint_active = maint_active;
                    st.battery_cv_mv = cv_mv;
                    st.conf.save();
                    drop(st);
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("ADSP battery_maintenance write failed".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::PowerOff => {
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(80));
                    let _ = std::process::Command::new("/usr/bin/systemctl")
                        .arg("poweroff")
                        .status();
                });
                ctx.build_status(true, None)
            }
            SafetyReq::Reboot => {
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(80));
                    let _ = std::process::Command::new("/usr/bin/systemctl")
                        .arg("reboot")
                        .status();
                });
                ctx.build_status(true, None)
            }
            SafetyReq::RebootAndroid => {
                let res = tokio::task::spawn_blocking(|| sdam2_write_bootflag(BOOTFLAG_ANDROID_MAGIC))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                match res {
                    Ok(()) => {
                        eprintln!("tb520fu-safetyd: set 0x7150=0xa5, rebooting to Android");
                        let resp = ctx.build_status(true, None);
                        write_reply(&mut write_half, &resp).await;
                        std::thread::spawn(|| {
                            std::thread::sleep(Duration::from_millis(80));
                            let reboot_ok = std::process::Command::new("/usr/bin/systemctl")
                                .arg("reboot")
                                .status()
                                .is_ok_and(|s| s.success());
                            if !reboot_ok {
                                eprintln!(
                                    "tb520fu-safetyd: systemctl reboot failed, rolling back 0x7150 -> 0x00"
                                );
                                let _ = sdam2_write_bootflag(0);
                            }
                        });
                        continue;
                    }
                    Err(e) => {
                        eprintln!("tb520fu-safetyd: RebootAndroid aborted ({e})");
                        ctx.build_status(false, Some(e))
                    }
                }
            }
        };
        write_reply(&mut write_half, &resp).await;
    }
}

fn main() {
    // 0. Clear any residual one-shot Android/Fastboot bootflag left in PMK8550 SDAM2 (0x7150)
    if let Ok(v @ (BOOTFLAG_ANDROID_MAGIC | BOOTFLAG_FASTBOOT_MAGIC)) = sdam2_read_bootflag() {
        match sdam2_write_bootflag(0) {
            Ok(()) => {
                eprintln!("tb520fu-safetyd: cleared residual bootflag (0x7150={v:#04x} -> 0x00)")
            }
            Err(e) => eprintln!("tb520fu-safetyd: failed to clear residual bootflag: {e}"),
        }
    }

    // 1. Lenovo/Huaqin ADSP charger + Qi shared mutex & persisted safety config
    let hq = Arc::new(LenovoHqSysfs::new());
    let (safety_conf, had_conf) = SafetyConf::load_or_migrate(&hq);
    if !had_conf {
        safety_conf.save();
    }
    let _ = set_battery_maintenance(&hq, safety_conf.battery_maintenance);
    let _ = apply_charge_limit(&hq, safety_conf.charge_limit, false);
    let (maint_active, battery_cv_mv) = read_battery_maintenance(&hq);

    let shutdown = Arc::new(AtomicBool::new(false));
    let pen_wake_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let pwrkey_shutdown_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    let pwrkey_resume_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };

    // 2. Magnetic Hall sensor + TLMM GPIO 178 + Qi stylus wireless charging thread (0.0 Hz idle)
    let pen_sleep = Arc::new(PenSleepSync::new());
    let pen_telemetry = Arc::new(PenTelemetry::default());
    pen_telemetry.level.store(-1, Ordering::Relaxed);
    let pen_handle = spawn_pen_charge_thread(
        shutdown.clone(),
        pen_sleep.clone(),
        pen_wake_fd,
        hq.clone(),
        pen_telemetry.clone(),
    );

    // 3. Power key + Pogo folio lid switch + dark-boot recovery thread (0.0 Hz idle)
    let pwrkey_handle = spawn_power_key_thread_supervised(
        shutdown.clone(),
        pwrkey_shutdown_fd,
        pwrkey_resume_fd,
    );

    let ctx = Arc::new(SafetyCtx {
        hq,
        pen: pen_telemetry,
        state: Mutex::new(SafetyRuntimeState::new(
            safety_conf,
            maint_active,
            battery_cv_mv,
        )),
        thermal: Mutex::new(ThermalRuntime::new()),
        resume_seq: AtomicU64::new(0),
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tb520fu-safetyd tokio runtime");

    let exit_code: i32 = rt.block_on(async {
        let shutdown_notify = Arc::new(Notify::new());

        // Bind or adopt systemd `.socket` fd 3 for `/run/tb520fu-safetyd.sock` (`0600 root:root`, `V2`)
        let std_listener = match tb520fu_daemon::protocol::acquire_systemd_or_bind_std_listener(
            Path::new(SAFETY_SOCK_PATH),
            None,
            0o600,
        ) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("tb520fu-safetyd: cannot acquire {SAFETY_SOCK_PATH}: {e}");
                return 1;
            }
        };
        let listener = match UnixListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("tb520fu-safetyd: tokio UnixListener::from_std failed: {e}");
                return 1;
            }
        };
        eprintln!("tb520fu-safetyd: started (listening on {SAFETY_SOCK_PATH}, 0600 root:root)");

        // Spawn PrepareForSleep inhibitor on this single current_thread runtime (0.0 Hz idle)
        let sleep_task = tokio::spawn(run_sleep_monitor(
            shutdown.clone(),
            shutdown_notify.clone(),
            pen_sleep.clone(),
            pen_wake_fd,
            pwrkey_resume_fd,
            ctx.clone(),
        ));

        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

        let wd_interval = sd_notify::watchdog_interval();
        let mut wd_tick = wd_interval.map(tokio::time::interval);
        let client_sem = Arc::new(Semaphore::new(MAX_SAFETY_CLIENTS));

        // One-shot thermal prime so `/run/tb520fu-safetyd/thermal-state.json` exists for
        // tb520fu-settings/tuned as soon as the daemon is ready (no periodic timer is armed).
        let ctx_prime = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || thermal_tick(&ctx_prime, true)).await;

        sd_notify::notify_ready("Hardware safety supervisor ready");

        let mut code = 0i32;
        let mut thermal_ticks: u32 = 0;
        loop {
            let term_fut = async {
                match sigterm.as_mut() {
                    Some(s) => {
                        let _ = s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let int_fut = async {
                match sigint.as_mut() {
                    Some(s) => {
                        let _ = s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let wd_fut = async {
                match wd_tick.as_mut() {
                    Some(t) => {
                        t.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = term_fut => {
                    eprintln!("tb520fu-safetyd: received SIGTERM, shutting down safely");
                    break;
                }
                _ = int_fut => {
                    eprintln!("tb520fu-safetyd: received SIGINT, shutting down safely");
                    break;
                }
                _ = wd_fut => {
                    let pen_dead = pen_handle.as_ref().is_none_or(|h| h.is_finished());
                    let pwr_dead = pwrkey_handle.as_ref().is_none_or(|h| h.is_finished());
                    if pen_dead || pwr_dead {
                        eprintln!(
                            "tb520fu-safetyd: critical safety thread exited (pen_dead={pen_dead}, pwr_dead={pwr_dead}) -> aborting for systemd restart"
                        );
                        code = 1;
                        break;
                    }
                    // Flash NTC guard: sample only while the lamp/pre-flash is armed, on
                    // the existing watchdog tick (no extra timer or idle wakeups).
                    let ctx_wd = ctx.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let needs_sample = {
                            let st = lock_unpoison(&ctx_wd.state);
                            !(st.lamp.level_pct == 0
                                && matches!(st.preflash.phase(), PreflashPhase::Idle)
                                && st.applied_duty.is_off())
                        };
                        if !needs_sample {
                            return;
                        }
                        let flash_temp = read_flash_therm_c();
                        let cbf_cap = lock_unpoison(&ctx_wd.thermal).report.torch_cap_pct;
                        let duty_to_write = {
                            let mut st = lock_unpoison(&ctx_wd.state);
                            st.flash_temp_c = flash_temp;
                            st.flash_thermal.observe(flash_temp);
                            let cap = st.flash_thermal.cap_pct().min(cbf_cap);
                            st.lamp.cap_pct = cap;
                            st.lamp.recompute();
                            let now = monotonic_ms();
                            let duty = if st.preflash.is_active() {
                                st.preflash.tick(now, cap)
                            } else {
                                if st.preflash.phase() == PreflashPhase::Cooldown {
                                    let _ = st.preflash.tick(now, cap);
                                }
                                steady_lamp_duty(&st)
                            };
                            if st.applied_duty != duty {
                                Some(duty)
                            } else {
                                st.torch_on = !duty.is_off();
                                None
                            }
                        };
                        if let Some(duty) = duty_to_write {
                            if set_dual_led_duty(duty) {
                                let mut st = lock_unpoison(&ctx_wd.state);
                                st.applied_duty = duty;
                                st.torch_on = !duty.is_off();
                            }
                        }
                    })
                    .await;
                    sd_notify::notify_watchdog();
                    // Piggyback on the existing watchdog tick: full 15-probe sweep every 4th
                    // tick (~60 s), immediate sample while the torch is on. Nothing is armed
                    // when idle/panel-off/no charger, so no extra wakeups are introduced.
                    thermal_ticks = thermal_ticks.wrapping_add(1);
                    let torch_on = lock_unpoison(&ctx.state).torch_on;
                    if torch_on || thermal_ticks.is_multiple_of(THERMAL_TICK_DIVISOR) {
                        let ctx_t = ctx.clone();
                        let force = torch_on;
                        let _ =
                            tokio::task::spawn_blocking(move || thermal_tick(&ctx_t, force)).await;
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        if let Ok(permit) = client_sem.clone().try_acquire_owned() {
                            let ctx_cl = ctx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_safety_client(stream, ctx_cl).await;
                            });
                        } else {
                            eprintln!("tb520fu-safetyd: rejecting IPC connection (max {MAX_SAFETY_CLIENTS} reached)");
                        }
                    }
                }
            }
        }

        sd_notify::notify_stopping("Cutting stylus wireless TX & cleaning up");
        shutdown.store(true, Ordering::Release);
        shutdown_notify.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_millis(500), sleep_task).await;
        code
    });

    // Safe shutdown: guarantee pen Qi coil GPIO 178 LOW, torch OFF, socket removed before exit!
    wake_eventfd(pen_wake_fd);
    wake_eventfd(pwrkey_shutdown_fd);
    let _ = set_torch(false);
    let _ = fs::remove_file(SAFETY_SOCK_PATH);
    if let Some(h) = pen_handle {
        let _ = h.join();
    }
    if let Some(h) = pwrkey_handle {
        let _ = h.join();
    }
    for fd in [pen_wake_fd, pwrkey_shutdown_fd, pwrkey_resume_fd] {
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
    }
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g31_safetyd_bounded_async_line_enforces_max_bytes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut ok_cur = std::io::Cursor::new(b"{\"op\":\"status\"}\n".to_vec());
            let mut buf = String::new();
            let n = read_bounded_async_line(&mut ok_cur, &mut buf, 64).await.unwrap();
            assert!(n > 0 && buf.contains("status"));

            let mut big_cur = std::io::Cursor::new(vec![b'x'; 128]);
            assert!(read_bounded_async_line(&mut big_cur, &mut buf, 32).await.is_err());
            assert!(buf.is_empty());
        });
    }

    #[test]
    fn g31_safety_ctx_masks_pen_level_and_current_when_undocked() {
        let pen = Arc::new(PenTelemetry::default());
        pen.hall_ready.store(true, Ordering::Release);
        pen.docked.store(false, Ordering::Relaxed);
        pen.tx_on.store(true, Ordering::Relaxed);
        pen.charging.store(true, Ordering::Relaxed);
        pen.level.store(88, Ordering::Relaxed);
        pen.iin_ma.store(140, Ordering::Relaxed);

        let ctx = SafetyCtx {
            hq: Arc::new(LenovoHqSysfs::new()),
            pen: pen.clone(),
            state: Mutex::new(SafetyRuntimeState::new(
                SafetyConf::default(),
                false,
                4400,
            )),
            thermal: Mutex::new(ThermalRuntime::new()),
            resume_seq: AtomicU64::new(7),
        };
        let st = ctx.build_status(true, None);
        assert!(!st.pen_docked && !st.pen_tx && !st.pen_charging);
        assert_eq!(st.pen_level, -1);
        assert_eq!(st.pen_iin_ma, 0);
        assert_eq!(st.resume_seq, 7);

        pen.docked.store(true, Ordering::Relaxed);
        let st_docked = ctx.build_status(true, None);
        assert!(st_docked.pen_docked && st_docked.pen_tx && st_docked.pen_charging);
        assert_eq!(st_docked.pen_level, 88);
        assert_eq!(st_docked.pen_iin_ma, 140);
    }

    #[test]
    fn c7_safety_status_exposes_thermal_guard_latches_and_nominal_defaults() {
        let ctx = SafetyCtx {
            hq: Arc::new(LenovoHqSysfs::new()),
            pen: Arc::new(PenTelemetry::default()),
            state: Mutex::new(SafetyRuntimeState::new(
                SafetyConf::default(),
                false,
                4400,
            )),
            thermal: Mutex::new(ThermalRuntime::new()),
            resume_seq: AtomicU64::new(0),
        };
        let st = ctx.build_status(true, None);
        let rep = st.thermal.clone().expect("thermal report present");
        assert!(!st.charge_blocked && !rep.charge_blocked);
        assert_eq!(rep.usb_conn_state, tb520fu_daemon::thermal::ThermalState::Nominal);
        assert_eq!(rep.torch_cap_pct, 100);
        assert_eq!(rep.hbm_cap, 2);
        assert!(rep.alert.is_none());

        // A latched Critical USB-C / flash / skin report mirrors onto the status fields.
        {
            let mut rt = lock_unpoison(&ctx.thermal);
            rt.report.charge_blocked = true;
            rt.report.torch_cap_pct = 0;
            rt.report.hbm_cap = 0;
            rt.report.usb_conn_state = tb520fu_daemon::thermal::ThermalState::Critical;
            rt.report.alert = Some("USB-C 接口过热 (59.0°C)：已停止充电".into());
        }
        let st_hot = ctx.build_status(true, None);
        assert!(st_hot.charge_blocked);
        let hot_rep = st_hot.thermal.clone().unwrap();
        assert_eq!(hot_rep.torch_cap_pct, 0);
        assert_eq!(hot_rep.hbm_cap, 0);
        assert!(hot_rep.alert.unwrap().contains("USB-C 接口过热"));
    }
}
