// SPDX-License-Identifier: MIT
//! `tb520fu-tuned`: SM8650 scheduling, PowerProfiles D-Bus, dynamic refresh, ALS/EDR/HBM,
//! haptics, and public desktop IPC daemon (`/run/tb520fu-daemon.sock`).
//!
//! Runs ALL async tasks (D-Bus PowerProfiles, ALS auto-brightness, event-driven EDR/HBM watchdog,
//! S3 resume watcher, and bounded async Unix IPC server) on ONE single-threaded Tokio runtime,
//! while delegating safety-critical hardware mutations to `tb520fu-safetyd`.

use std::ffi::CString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};

use tb520fu_daemon::autobright::{
    clear_all_hbm, edr_active, edr_end, edr_end_for_owner, edr_set_for_owner, hbm_status,
    notify_als_for_hbm, read_backlight_raw, read_brightness, read_max_brightness,
    run_autobright_task, run_edr_watchdog_task, set_manual_hbm, write_brightness, AutoBrightConf,
    AutoBrightCore, SharedAutoBright,
};
use tb520fu_daemon::haptics_stylus::{spawn_stylus_evdev_thread, RootHaptics, StylusInputState};
use tb520fu_daemon::hardware::TunedConf;
use tb520fu_daemon::pen_charge::PenTelemetry;
use tb520fu_daemon::power_key::is_panel_on;
use tb520fu_daemon::protocol::{
    call_safetyd, lookup_group_gid, peer_tier, request_allowed, wake_eventfd, DaemonReq,
    DaemonStatus, PeerTier, SafetyReq, SafetyStatus, MAX_IPC_CLIENTS, MAX_IPC_LINE_BYTES,
    SAFETY_SOCK_PATH, SOCK_PATH,
};
use tb520fu_daemon::sched::{
    run_power_profiles_dbus_task, set_persist_callback_and_attach, PowerProfile, SchedController,
};
use tb520fu_daemon::sd_notify;
use tb520fu_daemon::sync_util::lock_unpoison;

struct SafetyCache {
    status: SafetyStatus,
    updated_at: Option<Instant>,
}

struct TunedCtx {
    ab: Arc<Mutex<SharedAutoBright>>,
    ab_wake: Arc<Notify>,
    stylus: Arc<StylusInputState>,
    haptics: RootHaptics,
    sched: Arc<SchedController>,
    conf: Mutex<TunedConf>,
    safety: Mutex<SafetyCache>,
}

async fn call_safetyd_async(req: &SafetyReq) -> Result<SafetyStatus, String> {
    let stream = tokio::time::timeout(
        Duration::from_millis(800),
        UnixStream::connect(SAFETY_SOCK_PATH),
    )
    .await
    .map_err(|_| format!("connect {SAFETY_SOCK_PATH}: timeout"))?
    .map_err(|e| format!("connect {SAFETY_SOCK_PATH}: {e}"))?;

    let (read_half, mut write_half) = stream.into_split();
    let mut js = serde_json::to_string(req).map_err(|e| e.to_string())?;
    js.push('\n');
    tokio::time::timeout(Duration::from_millis(1000), write_half.write_all(js.as_bytes()))
        .await
        .map_err(|_| "write to tb520fu-safetyd timed out".to_string())?
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(read_half);
    let mut reply = String::new();
    let n = tokio::time::timeout(
        Duration::from_millis(2500),
        read_bounded_async_line(&mut reader, &mut reply, MAX_IPC_LINE_BYTES),
    )
    .await
    .map_err(|_| "read from tb520fu-safetyd timed out".to_string())??;
    if n == 0 {
        return Err("empty reply from tb520fu-safetyd".into());
    }
    serde_json::from_str(&reply).map_err(|e| e.to_string())
}

impl TunedCtx {
    fn sync_from_safety(&self, st: SafetyStatus) {
        self.sched
            .update_pen_telemetry(st.pen_docked, st.pen_hall_ready);
        self.sched.notify_charge_limit(st.charge_limit);
        let mut cache = lock_unpoison(&self.safety);
        cache.status = st;
        cache.updated_at = Some(Instant::now());
    }

    async fn refresh_safety_if_stale(&self, max_age: Duration) -> SafetyStatus {
        {
            let cache = lock_unpoison(&self.safety);
            if cache
                .updated_at
                .is_some_and(|t| t.elapsed() < max_age)
            {
                return cache.status.clone();
            }
        }
        match call_safetyd_async(&SafetyReq::Status).await {
            Ok(st) => {
                self.sync_from_safety(st.clone());
                st
            }
            Err(_) => lock_unpoison(&self.safety).status.clone(),
        }
    }

    fn build_status(
        &self,
        safety: &SafetyStatus,
        ok: bool,
        error: Option<String>,
    ) -> DaemonStatus {
        let (ab_on, lux, factor, max_b) = {
            let st = lock_unpoison(&self.ab);
            (st.core.enabled, st.last_lux, st.core.factor, st.core.max)
        };
        let cur_b = read_brightness().unwrap_or(max_b / 2);
        let pct = ((cur_b as f64 / max_b.max(1) as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        let (hbm, max_hbm, hbm_gain, hbm_throttled) = hbm_status();
        let sched_snap = self.sched.snapshot();
        DaemonStatus {
            ok,
            error,
            autobright: ab_on,
            lux,
            factor,
            brightness_pct: pct,
            brightness_raw: cur_b,
            backlight_raw: read_backlight_raw().unwrap_or(cur_b),
            max_brightness: max_b,
            edr: edr_active(),
            hbm,
            max_hbm,
            hbm_gain,
            hbm_throttled,
            torch: safety.torch,
            charge_limit: safety.charge_limit,
            battery_maintenance: safety.battery_maintenance,
            battery_cv_mv: safety.battery_cv_mv,
            power_profile: sched_snap.effective_profile.as_str().into(),
            skin_temp_c: sched_snap.skin_temp_c,
            cpu_temp_c: sched_snap.cpu_temp_c,
            thermal_throttled: sched_snap.thermal_throttled,
            eas_enabled: sched_snap.eas_enabled,
            uclamp_enabled: sched_snap.uclamp_enabled,
            bypass_active: sched_snap.bypass_active,
            pen_docked: safety.pen_docked,
            pen_tx: safety.pen_tx,
            pen_charging: safety.pen_charging,
            pen_level: safety.pen_level,
            pen_iin_ma: safety.pen_iin_ma,
            pen_hover: self.stylus.hover.load(Ordering::Relaxed),
            pen_action_seq: self.stylus.action_seq.load(Ordering::Acquire),
            pen_action_code: self.stylus.action_code.load(Ordering::Relaxed),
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

/// Lightweight S3 resume watcher on `tb520fu-tuned`'s unified Tokio runtime.
/// Wakes scheduler & ALS immediately on `PrepareForSleep(false)` without holding an inhibitor
/// (delay inhibition & hardware S3 safety are owned by `tb520fu-safetyd`).
async fn run_resume_watcher(
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    ctx: Arc<TunedCtx>,
) {
    let mut backoff_s: u64 = 2;
    while !shutdown.load(Ordering::Relaxed) {
        let conn = match zbus::Connection::system().await {
            Ok(c) => {
                backoff_s = 2;
                c
            }
            Err(_) => {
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

        while !shutdown.load(Ordering::Relaxed) {
            let msg = tokio::select! {
                _ = shutdown_notify.notified() => break,
                m = next_bus_msg(&mut stream) => match m {
                    Some(m) => m,
                    None => break,
                }
            };
            if let Ok(entering) = msg.body().deserialize::<bool>() {
                if entering {
                    ctx.sched.notify_prepare_sleep();
                } else {
                    ctx.sched.notify_resumed();
                    ctx.ab_wake.notify_waiters();
                    let _ = ctx.refresh_safety_if_stale(Duration::ZERO).await;
                }
            }
        }
    }
}

/// Keeps `SchedController`'s pen-dock telemetry fresh even when no UI client is polling `Status`.
/// Zero IPC traffic when `tb520fu-shell` is polling (cache stays fresh) and zero wakeups while screen is off.
async fn run_pen_sync_task(
    shutdown: Arc<AtomicBool>,
    wake: Arc<Notify>,
    ctx: Arc<TunedCtx>,
) {
    while !shutdown.load(Ordering::Relaxed) {
        if is_panel_on() {
            let _ = ctx.refresh_safety_if_stale(Duration::from_secs(3)).await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = wake.notified() => {}
            }
        } else {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = wake.notified() => {}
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

async fn write_status_reply<W: AsyncWriteExt + Unpin>(w: &mut W, resp: &DaemonStatus) {
    if let Ok(mut js) = serde_json::to_string(resp) {
        js.push('\n');
        let _ = tokio::time::timeout(Duration::from_secs(2), w.write_all(js.as_bytes())).await;
    }
}

async fn forward_safety(ctx: &TunedCtx, sreq: SafetyReq) -> (SafetyStatus, bool, Option<String>) {
    match call_safetyd_async(&sreq).await {
        Ok(st) => {
            ctx.sync_from_safety(st.clone());
            let ok = st.ok;
            let err = st.error.clone();
            (st, ok, err)
        }
        Err(e) => {
            let cached = lock_unpoison(&ctx.safety).status.clone();
            (cached, false, Some(e))
        }
    }
}

async fn handle_client(stream: UnixStream, conn_id: u64, ctx: Arc<TunedCtx>) {
    let (tier, peer_uid) = peer_tier(&stream);
    let (read_half, mut write_half) = stream.into_split();
    if tier == PeerTier::Denied {
        eprintln!("tb520fu-tuned: denied unauthorized IPC peer uid={peer_uid}");
        // Return minimal error JSON without leaking live hardware/battery telemetry.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            write_half.write_all(b"{\"ok\":false,\"error\":\"permission denied\"}\n"),
        )
        .await;
        return;
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut used_edr = false;
    let mut edr_persisted = false;

    loop {
        let rd = tokio::time::timeout(
            Duration::from_secs(15),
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
                let cached = lock_unpoison(&ctx.safety).status.clone();
                let resp = ctx.build_status(&cached, false, Some(e));
                write_status_reply(&mut write_half, &resp).await;
                break;
            }
        }

        let req = match serde_json::from_str::<DaemonReq>(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                let cached = lock_unpoison(&ctx.safety).status.clone();
                let resp = ctx.build_status(&cached, false, Some(format!("malformed request: {e}")));
                write_status_reply(&mut write_half, &resp).await;
                continue;
            }
        };

        if !request_allowed(tier, &req) {
            eprintln!("tb520fu-tuned: denied command from uid={peer_uid} tier={tier:?}");
            let cached = lock_unpoison(&ctx.safety).status.clone();
            let resp = ctx.build_status(
                &cached,
                false,
                Some("command not permitted for peer".into()),
            );
            write_status_reply(&mut write_half, &resp).await;
            continue;
        }

        let mut ok = true;
        let mut err_msg: Option<String> = None;
        let mut safety_override: Option<SafetyStatus> = None;

        match req {
            DaemonReq::Status => {
                safety_override = Some(ctx.refresh_safety_if_stale(Duration::from_millis(350)).await);
            }
            DaemonReq::SetAutobright { enabled } => {
                let (factor, ema) = {
                    let mut st = lock_unpoison(&ctx.ab);
                    let was_enabled = st.core.enabled;
                    st.core.enabled = enabled;
                    st.core.ramp.clear();
                    if enabled {
                        if !was_enabled {
                            st.core.factor = 1.0;
                        }
                        let now = st.now();
                        let cb = read_brightness();
                        st.core.ref_lux = None;
                        st.core.evaluate(cb, now);
                    }
                    (st.core.factor, st.core.ema)
                };
                notify_als_for_hbm(enabled, ema);
                AutoBrightConf { enabled, factor }.save();
                ctx.ab_wake.notify_waiters();
            }
            DaemonReq::SetBrightness { percent } => {
                let pct = percent.clamp(1, 100);
                let mut st = lock_unpoison(&ctx.ab);
                let raw = ((pct as f64 / 100.0) * (st.core.max as f64)).round() as i64;
                write_brightness(raw);
                if let Some(nf) = st.core.learn_owner_choice(raw) {
                    AutoBrightConf {
                        enabled: st.core.enabled,
                        factor: nf,
                    }
                    .save();
                }
            }
            DaemonReq::SetHbm { level } => {
                set_manual_hbm(level);
            }
            DaemonReq::Edr { raw, hbm, persist } => match raw {
                Some(raw) => {
                    used_edr = true;
                    edr_persisted = persist;
                    let owner = if persist { 0 } else { conn_id };
                    edr_set_for_owner(owner, raw, hbm);
                }
                None => {
                    // Scope non-persist clear to this connection so peers cannot clobber Niri's EDR session.
                    if persist {
                        edr_end();
                    } else {
                        edr_end_for_owner(Some(conn_id));
                    }
                }
            },
            DaemonReq::SetTorch { enabled } => {
                let (st, s_ok, s_err) = forward_safety(&ctx, SafetyReq::SetTorch { enabled }).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::ToggleTorch => {
                let (st, s_ok, s_err) = forward_safety(&ctx, SafetyReq::ToggleTorch).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::SetChargeLimit { limit } => {
                let (st, s_ok, s_err) =
                    forward_safety(&ctx, SafetyReq::SetChargeLimit { limit }).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::SetBatteryMaintenance { enabled } => {
                let (st, s_ok, s_err) =
                    forward_safety(&ctx, SafetyReq::SetBatteryMaintenance { enabled }).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::SetHighRefresh { enabled } => {
                {
                    let mut conf = lock_unpoison(&ctx.conf);
                    if conf.high_refresh != enabled {
                        conf.high_refresh = enabled;
                        conf.save();
                    }
                }
                ctx.sched.set_high_refresh(enabled);
            }
            DaemonReq::Haptic {
                side,
                strength,
                duration_ms,
            } => {
                ctx.haptics.pulse(side, strength, duration_ms);
                continue;
            }
            DaemonReq::GpuBoost { duration_ms } => {
                ctx.sched.pulse_interaction(duration_ms);
                continue;
            }
            DaemonReq::InputActivity => {
                let sched = ctx.sched.clone();
                tokio::task::spawn_blocking(move || sched.notify_remote_input());
                continue;
            }
            DaemonReq::SetPowerProfile { profile } => {
                let prof = PowerProfile::from_str_lossy(&profile);
                ctx.sched.set_base_profile(prof);
                let mut conf = lock_unpoison(&ctx.conf);
                if conf.power_profile != prof.as_str() {
                    conf.power_profile = prof.as_str().into();
                    conf.save();
                }
            }
            DaemonReq::SetWaydroidActive { active } => {
                ctx.sched.set_waydroid_active(active);
            }
            DaemonReq::PowerOff => {
                let (st, s_ok, s_err) = forward_safety(&ctx, SafetyReq::PowerOff).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::Reboot => {
                let (st, s_ok, s_err) = forward_safety(&ctx, SafetyReq::Reboot).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::RebootAndroid => {
                let (st, s_ok, s_err) = forward_safety(&ctx, SafetyReq::RebootAndroid).await;
                safety_override = Some(st);
                ok = s_ok;
                err_msg = s_err;
            }
            DaemonReq::WifiRescan | DaemonReq::WifiConnect { .. } => {
                ok = false;
                err_msg = Some("Wi-Fi management moved to NetworkManager D-Bus".into());
            }
        }

        let safety_st = match safety_override {
            Some(st) => st,
            None => lock_unpoison(&ctx.safety).status.clone(),
        };
        let resp = ctx.build_status(&safety_st, ok, err_msg);
        write_status_reply(&mut write_half, &resp).await;
    }

    if used_edr && !edr_persisted {
        edr_end_for_owner(Some(conn_id));
    }
}

fn main() {
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };

    // 1. Load tuned preferences (`/var/lib/tb520fu/tuned.json`, auto-migrating from `hardware.json`)
    let tuned_conf = TunedConf::load_or_migrate();

    // 2. Probe initial safety state from `tb520fu-safetyd` (best-effort with brief startup wait)
    let mut initial_safety = SafetyStatus::default();
    let mut initial_updated = None;
    for _ in 0..8 {
        if let Ok(st) = call_safetyd(&SafetyReq::Status) {
            initial_safety = st;
            initial_updated = Some(Instant::now());
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let pen_telemetry = Arc::new(PenTelemetry::default());
    pen_telemetry
        .docked
        .store(initial_safety.pen_docked, Ordering::Relaxed);
    pen_telemetry
        .hall_ready
        .store(initial_safety.pen_hall_ready, Ordering::Release);
    pen_telemetry
        .level
        .store(initial_safety.pen_level, Ordering::Relaxed);

    // 3. Stylus evdev hover/button watcher (inotify + poll(-1) = 0.0 Hz idle) & dual LRA haptics
    let stylus_state = Arc::new(StylusInputState::default());
    let stylus_handle =
        spawn_stylus_evdev_thread(shutdown.clone(), shutdown_efd, stylus_state.clone());
    let root_haptics = RootHaptics::spawn();

    // 4. SM8650 scheduler + interactive input refresh listener
    let (sched, sched_handle, input_handle) = SchedController::spawn(
        shutdown.clone(),
        shutdown_efd,
        PowerProfile::from_str_lossy(&tuned_conf.power_profile),
        initial_safety.charge_limit,
        tuned_conf.high_refresh,
        pen_telemetry,
        stylus_state.clone(),
    );

    // 5. Auto-brightness shared state
    let ab_conf = AutoBrightConf::load();
    let max_b = read_max_brightness();
    let ab_state = Arc::new(Mutex::new(SharedAutoBright {
        core: AutoBrightCore::new(&ab_conf, max_b, is_panel_on(), 0.0),
        last_lux: 0.0,
        claimed: false,
        t0: Instant::now(),
    }));
    let ab_wake = Arc::new(Notify::new());
    let edr_wake = Arc::new(Notify::new());
    let ppd_wake = Arc::new(Notify::new());

    let ctx = Arc::new(TunedCtx {
        ab: ab_state.clone(),
        ab_wake: ab_wake.clone(),
        stylus: stylus_state,
        haptics: root_haptics,
        sched: sched.clone(),
        conf: Mutex::new(tuned_conf),
        safety: Mutex::new(SafetyCache {
            status: initial_safety,
            updated_at: initial_updated,
        }),
    });

    {
        let ctx_persist = ctx.clone();
        set_persist_callback_and_attach(&sched, move |prof| {
            let mut conf = lock_unpoison(&ctx_persist.conf);
            if conf.power_profile != prof.as_str() {
                conf.power_profile = prof.as_str().into();
                conf.save();
            }
        });
    }

    // Single unified Tokio runtime for ALL async work (PPD D-Bus, ALS, EDR watchdog, S3 wake, IPC)
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tb520fu-tuned tokio runtime");

    let exit_code: i32 = rt.block_on(async {
        if let Ok(meta) = fs::symlink_metadata(SOCK_PATH) {
            use std::os::unix::fs::FileTypeExt;
            if !meta.file_type().is_socket() {
                eprintln!("tb520fu-tuned: refusing to unlink non-socket {SOCK_PATH}");
                return 1;
            }
            let _ = fs::remove_file(SOCK_PATH);
        }
        let prev_umask = unsafe { libc::umask(0o077) };
        let bind_res = UnixListener::bind(SOCK_PATH);
        unsafe {
            libc::umask(prev_umask);
        }
        let listener = match bind_res {
            Ok(l) => l,
            Err(e) => {
                eprintln!("tb520fu-tuned: cannot bind {SOCK_PATH}: {e}");
                return 1;
            }
        };
        if let Some(video_gid) = lookup_group_gid("video") {
            if let Ok(cpath) = CString::new(SOCK_PATH) {
                unsafe {
                    let _ = libc::chown(cpath.as_ptr(), 0, video_gid);
                }
            }
        }
        let _ = fs::set_permissions(SOCK_PATH, fs::Permissions::from_mode(0o660));
        eprintln!("tb520fu-tuned: started (listening on {SOCK_PATH}, 0660 + SO_PEERCRED)");

        let ppd_task = tokio::spawn(run_power_profiles_dbus_task(
            shutdown.clone(),
            sched.clone(),
            ppd_wake.clone(),
        ));
        let ab_task = tokio::spawn(run_autobright_task(
            ab_state.clone(),
            shutdown.clone(),
            ab_wake.clone(),
        ));
        let edr_task = tokio::spawn(run_edr_watchdog_task(
            shutdown.clone(),
            edr_wake.clone(),
        ));
        let resume_task = tokio::spawn(run_resume_watcher(
            shutdown.clone(),
            ppd_wake.clone(),
            ctx.clone(),
        ));
        let pen_sync_task = tokio::spawn(run_pen_sync_task(
            shutdown.clone(),
            ab_wake.clone(),
            ctx.clone(),
        ));

        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

        let wd_interval = sd_notify::watchdog_interval();
        let mut wd_tick = wd_interval.map(tokio::time::interval);
        let client_sem = Arc::new(Semaphore::new(MAX_IPC_CLIENTS));
        let next_conn_id = AtomicU64::new(1);

        sd_notify::notify_ready("SM8650 scheduler, PowerProfiles & sensor daemon ready");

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
                    eprintln!("tb520fu-tuned: received SIGTERM, shutting down");
                    break;
                }
                _ = int_fut => {
                    eprintln!("tb520fu-tuned: received SIGINT, shutting down");
                    break;
                }
                _ = wd_fut => {
                    let sched_dead = sched_handle.as_ref().is_none_or(|h| h.is_finished());
                    if sched_dead {
                        eprintln!("tb520fu-tuned: scheduler thread exited unexpectedly -> aborting for systemd restart");
                        code = 1;
                        break;
                    }
                    sd_notify::notify_watchdog();
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        if let Ok(permit) = client_sem.clone().try_acquire_owned() {
                            let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                            let ctx_cl = ctx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_client(stream, conn_id, ctx_cl).await;
                            });
                        } else {
                            eprintln!("tb520fu-tuned: rejecting IPC connection (max {MAX_IPC_CLIENTS} reached)");
                        }
                    }
                }
            }
        }

        sd_notify::notify_stopping("Restoring Balanced cpufreq & releasing ALS/EDR");
        shutdown.store(true, Ordering::Release);
        ab_wake.notify_waiters();
        edr_wake.notify_waiters();
        ppd_wake.notify_waiters();
        sched.wake_worker();
        wake_eventfd(shutdown_efd);

        let _ = tokio::time::timeout(Duration::from_millis(600), async {
            let _ = tokio::join!(ppd_task, ab_task, edr_task, resume_task, pen_sync_task);
        })
        .await;
        code
    });

    edr_end();
    clear_all_hbm();
    let _ = fs::remove_file(SOCK_PATH);
    if let Some(h) = sched_handle {
        let _ = h.join();
    }
    if let Some(h) = input_handle {
        let _ = h.join();
    }
    if let Some(h) = stylus_handle {
        let _ = h.join();
    }
    if shutdown_efd >= 0 {
        unsafe {
            libc::close(shutdown_efd);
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
    fn g31_tuned_bounded_async_line_handles_eof_and_overflow() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut empty = std::io::Cursor::new(Vec::<u8>::new());
            let mut buf = String::from("stale");
            assert_eq!(read_bounded_async_line(&mut empty, &mut buf, 64).await.unwrap(), 0);
            assert!(buf.is_empty());

            let mut over = std::io::Cursor::new(vec![b'a'; MAX_IPC_LINE_BYTES + 10]);
            assert!(read_bounded_async_line(&mut over, &mut buf, MAX_IPC_LINE_BYTES).await.is_err());
        });
    }
}
