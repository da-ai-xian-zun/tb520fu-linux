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
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};

use tb520fu_daemon::hardware::{
    apply_charge_limit, normalize_charge_limit, read_battery_maintenance, set_battery_maintenance,
    set_torch, LenovoHqSysfs, SafetyConf,
};
use tb520fu_daemon::pen_charge::{spawn_pen_charge_thread, PenSleepSync, PenTelemetry};
use tb520fu_daemon::power_key::{self, is_panel_on, spawn_power_key_thread_supervised};
use tb520fu_daemon::protocol::{
    peer_uid_raw, wake_eventfd, SafetyReq, SafetyStatus, MAX_IPC_LINE_BYTES, SAFETY_SOCK_PATH,
};
use tb520fu_daemon::sd_notify;
use tb520fu_daemon::sync_util::lock_unpoison;

const SUSPEND_LOG_PATH: &str = "/var/lib/tb520fu/suspend-log.jsonl";
const MAX_SAFETY_CLIENTS: usize = 16;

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
}

struct SafetyCtx {
    hq: Arc<LenovoHqSysfs>,
    pen: Arc<PenTelemetry>,
    state: Mutex<SafetyRuntimeState>,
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
        }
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
                    let _ = apply_charge_limit(&ctx_res.hq, conf.charge_limit);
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
                if set_torch(enabled) {
                    lock_unpoison(&ctx_op.state).torch_on = enabled;
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("failed to control rear flash LED".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::ToggleTorch => tokio::task::spawn_blocking(move || {
                let next = !lock_unpoison(&ctx_op.state).torch_on;
                if set_torch(next) {
                    lock_unpoison(&ctx_op.state).torch_on = next;
                    ctx_op.build_status(true, None)
                } else {
                    ctx_op.build_status(false, Some("failed to toggle rear flash LED".into()))
                }
            })
            .await
            .unwrap_or_else(|e| ctx.build_status(false, Some(e.to_string()))),
            SafetyReq::SetChargeLimit { limit } => tokio::task::spawn_blocking(move || {
                let normalized = normalize_charge_limit(limit);
                if apply_charge_limit(&ctx_op.hq, normalized) {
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
    let _ = apply_charge_limit(&hq, safety_conf.charge_limit);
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
        state: Mutex::new(SafetyRuntimeState {
            conf: safety_conf,
            torch_on: false,
            maint_active,
            battery_cv_mv,
        }),
        resume_seq: AtomicU64::new(0),
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tb520fu-safetyd tokio runtime");

    let exit_code: i32 = rt.block_on(async {
        let shutdown_notify = Arc::new(Notify::new());

        // Bind root-only safety socket `/run/tb520fu-safetyd.sock` (`0600 root:root`)
        if let Ok(meta) = fs::symlink_metadata(SAFETY_SOCK_PATH) {
            use std::os::unix::fs::FileTypeExt;
            if !meta.file_type().is_socket() {
                eprintln!("tb520fu-safetyd: refusing to unlink non-socket {SAFETY_SOCK_PATH}");
                return 1;
            }
            let _ = fs::remove_file(SAFETY_SOCK_PATH);
        }
        let prev_umask = unsafe { libc::umask(0o077) };
        let bind_res = UnixListener::bind(SAFETY_SOCK_PATH);
        unsafe {
            libc::umask(prev_umask);
        }
        let listener = match bind_res {
            Ok(l) => l,
            Err(e) => {
                eprintln!("tb520fu-safetyd: cannot bind {SAFETY_SOCK_PATH}: {e}");
                return 1;
            }
        };
        let _ = fs::set_permissions(SAFETY_SOCK_PATH, fs::Permissions::from_mode(0o600));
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

        sd_notify::notify_ready("Hardware safety supervisor ready");

        let mut code = 0i32;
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
                    sd_notify::notify_watchdog();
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
            state: Mutex::new(SafetyRuntimeState {
                conf: SafetyConf::default(),
                torch_on: false,
                maint_active: false,
                battery_cv_mv: 4400,
            }),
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
}
