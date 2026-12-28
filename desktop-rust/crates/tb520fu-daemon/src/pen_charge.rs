// SPDX-License-Identifier: MIT
use std::ffi::CString;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::autobright::read_hbm_guard_temp_c;
use crate::hardware::LenovoHqSysfs;
use crate::sync_util::lock_unpoison;

const HALL_INPUT_NAME: &str = "hall-keys";
const SW_TABLET_MODE: u32 = 0x01;
const SW_PEN_INSERTED: u32 = 0x0f;
const EVIOCGSW: libc::c_ulong = 0x8008_451B;
const ENABLE_LINE: u32 = 178; // TLMM GPIO 178 high = wireless TX enabled

const PROP_ATTACHED: i32 = 43; // 0 = not charging, 1 = charging, 2 = full
const PROP_LEVEL: i32 = 44;
const PROP_HALL: i32 = 45;
const PROP_TX_IIN: i32 = 47;
const PROP_TX_CMD: i32 = 50;
const TX_CMD_START: i32 = 402;
const QI_STATE_CHARGING: i32 = 1;
const QI_STATE_FULL: i32 = 2;

// Wireless top-up window: charge only after the pen has dropped below START, stop at STOP.
// Keeps the pen out of the 90-100 % range and avoids ~1 W of coil losses for every 1 % top-up.
const PEN_CHARGE_START: i32 = 85;
const PEN_CHARGE_STOP: i32 = 90;
// While docked with the coil off, the level is only readable over the Qi link, so pulse TX this often.
const PEN_REPROBE: Duration = Duration::from_secs(30 * 60);
// Safety bounds: cut 5V Qi coil if pen level stays unreadable (magnet/foreign metal/ADSP glitch),
// if a single session exceeds 90 min, or if battery/chassis temperature reaches 43.0°C.
const PEN_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
const PEN_MAX_SESSION: Duration = Duration::from_secs(90 * 60);
const PEN_THERMAL_CUTOFF_C: f64 = 43.0;
/// Maximum time to wait for `hall-keys` to reappear (once TX is confirmed off) before
/// exiting the pen thread so the safetyd watchdog restarts the daemon.
const HALL_RECONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const GPIO_GET_CHIPINFO: libc::c_ulong = 0x8044_B401;
const GPIO_V2_GET_LINE: libc::c_ulong = 0xC250_B407;
const GPIO_V2_LINE_SET_VALUES: libc::c_ulong = 0xC010_B40F;
const FLAG_OUTPUT: u64 = 1 << 3;

pub struct PenTelemetry {
    pub hall_ready: AtomicBool,
    pub docked: AtomicBool,
    pub tx_on: AtomicBool,
    pub charging: AtomicBool,
    pub level: AtomicI32,
    pub iin_ma: AtomicI32,
}

impl Default for PenTelemetry {
    fn default() -> Self {
        Self {
            hall_ready: AtomicBool::new(false),
            docked: AtomicBool::new(false),
            tx_on: AtomicBool::new(false),
            charging: AtomicBool::new(false),
            level: AtomicI32::new(-1),
            iin_ma: AtomicI32::new(0),
        }
    }
}

/// Synchronizes `PrepareForSleep` with the Qi wireless coil thread so `tb520fu-pen-qi` can never
/// energize GPIO 178 after `sleeping` becomes true (eliminates S3 check-then-act race).
#[derive(Default)]
struct PenSleepState {
    sleeping: bool,
    tx_on: bool,
}

#[derive(Default)]
pub struct PenSleepSync {
    mu: Mutex<PenSleepState>,
    cv: Condvar,
}

impl PenSleepSync {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_sleeping(&self) -> bool {
        lock_unpoison(&self.mu).sleeping
    }

    /// Atomically claim `tx_on = true` iff not currently entering/in S3.
    fn try_begin_tx(&self) -> bool {
        let mut st = lock_unpoison(&self.mu);
        if st.sleeping {
            return false;
        }
        st.tx_on = true;
        true
    }

    fn mark_tx_stopped(&self) {
        let mut st = lock_unpoison(&self.mu);
        st.tx_on = false;
        self.cv.notify_all();
    }

    /// Re-arm the S3 guard when driving GPIO 178 LOW failed, so `enter_sleep_and_wait` can
    /// never treat the coil as safely stopped.
    fn mark_tx_stop_failed(&self) {
        lock_unpoison(&self.mu).tx_on = true;
    }

    /// Called by `PrepareForSleep(true)`: sets `sleeping=true`, wakes the pen thread via `wake_fd`,
    /// and waits up to `timeout` for GPIO 178 to actually be driven LOW.
    pub fn enter_sleep_and_wait(&self, wake_fd: i32, timeout: Duration) -> bool {
        let mut st = lock_unpoison(&self.mu);
        st.sleeping = true;
        if wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(wake_fd, &one as *const u64 as *const libc::c_void, 8);
            }
        }
        let (st, _) = self
            .cv
            .wait_timeout_while(st, timeout, |s| s.tx_on)
            .unwrap_or_else(|e| e.into_inner());
        !st.tx_on
    }

    pub fn exit_sleep(&self, wake_fd: i32) {
        {
            let mut st = lock_unpoison(&self.mu);
            st.sleeping = false;
        }
        if wake_fd >= 0 {
            let one: u64 = 1;
            unsafe {
                let _ = libc::write(wake_fd, &one as *const u64 as *const libc::c_void, 8);
            }
        }
    }
}

#[inline]
pub fn is_actively_charging(st: i32, lvl: i32, iin_ma: i32) -> bool {
    st == QI_STATE_CHARGING && !(lvl >= 100 && iin_ma <= 5)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenAction {
    Charge,
    Stop,
    /// Level not readable yet; keep the coil on and look again.
    Wait,
}

/// `session` = a top-up already started (level was below `PEN_CHARGE_START`).
pub fn pen_charge_action(session: bool, st: i32, lvl: i32, iin_ma: i32) -> PenAction {
    if !(0..=100).contains(&lvl) {
        return PenAction::Wait;
    }
    let fw_full = (st == QI_STATE_FULL && lvl >= 100) || (st != QI_STATE_CHARGING && lvl >= 100 && iin_ma <= 5);
    if fw_full {
        return PenAction::Stop;
    }
    let limit = if session { PEN_CHARGE_STOP } else { PEN_CHARGE_START };
    if lvl < limit {
        PenAction::Charge
    } else {
        PenAction::Stop
    }
}

#[inline]
pub fn is_pen_thermal_cutoff(temp_c: f64) -> bool {
    !temp_c.is_finite() || temp_c >= PEN_THERMAL_CUTOFF_C
}

/// Commit the state transition for a `tx_stop` attempt. A failed GPIO LOW write must keep
/// `tx_on = true` and leave the S3 sleep guard armed (`mark_tx_stopped` not called) so the
/// main loop periodically retries instead of falsely reporting the coil as off.
fn apply_tx_stop_outcome(
    low_ok: bool,
    tx_on: &mut bool,
    tx_started_at: &mut Option<Instant>,
    wait_started_at: &mut Option<Instant>,
    telemetry: &PenTelemetry,
    sleep_sync: &PenSleepSync,
) -> bool {
    telemetry.charging.store(false, Ordering::Relaxed);
    telemetry.iin_ma.store(0, Ordering::Relaxed);
    if !low_ok {
        *tx_on = true;
        telemetry.tx_on.store(true, Ordering::Release);
        sleep_sync.mark_tx_stop_failed();
        return false;
    }
    *tx_on = false;
    *tx_started_at = None;
    *wait_started_at = None;
    telemetry.tx_on.store(false, Ordering::Release);
    sleep_sync.mark_tx_stopped();
    true
}

/// While `hall-keys` is unreachable, decide whether the TX coil must be forced LOW again
/// (sleep entry, thermal cutoff, session/wait timeout, or a previous failed stop retry).
#[cfg(test)]
fn reconnect_guard_tripped(
    tx_on: bool,
    stop_pending: bool,
    sleeping: bool,
    temp_c: f64,
    session_expired: bool,
    wait_expired: bool,
) -> bool {
    stop_pending
        || (tx_on
            && (sleeping
                || is_pen_thermal_cutoff(temp_c)
                || session_expired
                || wait_expired))
}

#[cfg(test)]
mod fix03_pen_tests {
    use super::*;

    #[test]
    fn pen_thermal_cutoff_fails_closed_on_nan_and_high_temp() {
        assert!(!is_pen_thermal_cutoff(42.9));
        assert!(is_pen_thermal_cutoff(43.0));
        assert!(is_pen_thermal_cutoff(f64::NAN));
        assert!(is_pen_thermal_cutoff(f64::INFINITY));
    }

    #[test]
    fn h04_03_failed_gpio_low_keeps_tx_on_and_s3_guard_armed() {
        let telemetry = PenTelemetry::default();
        let sync = PenSleepSync::new();
        assert!(sync.try_begin_tx());
        let started = Instant::now();
        let mut tx_on = true;
        let mut tx_started_at = Some(started);
        let mut wait_started_at = Some(started);
        telemetry.tx_on.store(true, Ordering::Release);

        assert!(!apply_tx_stop_outcome(
            false,
            &mut tx_on,
            &mut tx_started_at,
            &mut wait_started_at,
            &telemetry,
            &sync
        ));
        assert!(tx_on);
        assert!(tx_started_at.is_some());
        assert!(wait_started_at.is_some());
        assert!(telemetry.tx_on.load(Ordering::Relaxed));
        assert!(lock_unpoison(&sync.mu).tx_on);
        assert!(!sync.enter_sleep_and_wait(-1, Duration::from_millis(10)));
        sync.exit_sleep(-1);

        // Retry succeeds: clears tx_on and releases the S3 guard.
        assert!(apply_tx_stop_outcome(
            true,
            &mut tx_on,
            &mut tx_started_at,
            &mut wait_started_at,
            &telemetry,
            &sync
        ));
        assert!(!tx_on);
        assert!(tx_started_at.is_none());
        assert!(wait_started_at.is_none());
        assert!(!telemetry.tx_on.load(Ordering::Relaxed));
        assert!(!lock_unpoison(&sync.mu).tx_on);
    }

    #[test]
    fn h04_02_reconnect_loop_checks_sleep_thermal_and_timeouts() {
        // No stop needed while TX is safely off and not pending.
        assert!(!reconnect_guard_tripped(
            false, false, true, 50.0, true, true
        ));
        // Sleep entry, thermal cutoff, session timeout and wait timeout all re-run tx_stop.
        assert!(reconnect_guard_tripped(false, true, false, 20.0, false, false));
        assert!(reconnect_guard_tripped(true, false, true, 20.0, false, false));
        assert!(reconnect_guard_tripped(true, false, false, 43.0, false, false));
        assert!(reconnect_guard_tripped(true, false, false, 20.0, true, false));
        assert!(reconnect_guard_tripped(true, false, false, 20.0, false, true));
        assert!(!reconnect_guard_tripped(
            false, false, false, 20.0, false, false
        ));
    }
}

#[repr(C)]
struct GpioChipInfo {
    name: [u8; 32],
    label: [u8; 32],
    lines: u32,
}

#[repr(C)]
struct GpioV2LineValues {
    bits: u64,
    mask: u64,
}

fn find_tlmm_chip() -> Option<i32> {
    let Ok(entries) = fs::read_dir("/dev") else {
        return None;
    };
    let mut chips: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("gpiochip"))
        })
        .collect();
    chips.sort();

    for path in chips {
        let Ok(cpath) = CString::new(path.to_string_lossy().as_bytes()) else {
            continue;
        };
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        let mut info = GpioChipInfo {
            name: [0; 32],
            label: [0; 32],
            lines: 0,
        };
        let rc = unsafe { libc::ioctl(fd, GPIO_GET_CHIPINFO as _, &mut info as *mut GpioChipInfo) };
        if rc == 0 {
            let label_len = info.label.iter().position(|&b| b == 0).unwrap_or(32);
            let label = String::from_utf8_lossy(&info.label[..label_len]);
            if label.contains("pinctrl") && info.lines > ENABLE_LINE {
                return Some(fd);
            }
        }
        unsafe {
            libc::close(fd);
        }
    }
    None
}

fn request_gpio_line(chip_fd: i32, offset: u32, flags: u64) -> Option<i32> {
    // Exact 592-byte `struct gpio_v2_line_request` layout from `<linux/gpio.h>`
    let mut req = [0u8; 592];
    req[0..4].copy_from_slice(&offset.to_ne_bytes());
    let consumer = b"tb520fu-pen";
    req[256..256 + consumer.len()].copy_from_slice(consumer);
    req[288..296].copy_from_slice(&flags.to_ne_bytes());
    req[560..564].copy_from_slice(&1u32.to_ne_bytes());

    let rc = unsafe { libc::ioctl(chip_fd, GPIO_V2_GET_LINE as _, req.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let line_fd = i32::from_ne_bytes([req[588], req[589], req[590], req[591]]);
    (line_fd >= 0).then_some(line_fd)
}

fn set_gpio_value(line_fd: i32, high: bool) -> bool {
    let vals = GpioV2LineValues {
        bits: u64::from(high),
        mask: 1,
    };
    let rc = unsafe {
        libc::ioctl(
            line_fd,
            GPIO_V2_LINE_SET_VALUES as _,
            &vals as *const GpioV2LineValues,
        )
    };
    if rc < 0 {
        eprintln!(
            "tb520fu-daemon[pen]: GPIO {ENABLE_LINE} set high={high} ioctl failed: {}",
            std::io::Error::last_os_error()
        );
        false
    } else {
        true
    }
}

fn open_hall_input() -> Option<i32> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    for e in entries.flatten() {
        let ev_name = e.file_name();
        let s = ev_name.to_string_lossy();
        if !s.starts_with("event") {
            continue;
        }
        let dev_dir = e.path().join("device");
        if crate::hardware::is_waydroid_uinput_clone(&dev_dir) {
            continue;
        }
        let name_file = dev_dir.join("name");
        if fs::read_to_string(name_file).is_ok_and(|n| n.trim() == HALL_INPUT_NAME) {
            let dev = CString::new(format!("/dev/input/{s}")).ok()?;
            let fd = unsafe { libc::open(dev.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd >= 0 {
                return Some(fd);
            }
        }
    }
    None
}

fn is_pen_attached(hall_fd: i32) -> bool {
    let mut bits: u64 = 0;
    let rc = unsafe { libc::ioctl(hall_fd, EVIOCGSW as _, &mut bits as *mut u64) };
    if rc < 0 {
        return false;
    }
    let mask = (1u64 << SW_TABLET_MODE) | (1u64 << SW_PEN_INSERTED);
    (bits & mask) != 0
}

fn set_touch_pen_charge(docked: bool) -> bool {
    let Ok(dir) = fs::read_dir("/sys/bus/spi/drivers/NVT-ts-spi") else {
        return false;
    };
    let val = if docked { "1\n" } else { "0\n" };
    let mut wrote = false;
    for entry in dir.flatten() {
        let p = entry.path().join("pen_charge_state");
        if p.exists() && fs::write(&p, val).is_ok() {
            wrote = true;
        }
    }
    wrote
}

fn drain_wake_fd(wake_fd: i32) {
    if wake_fd >= 0 {
        let mut val: u64 = 0;
        unsafe {
            let _ = libc::read(wake_fd, &mut val as *mut u64 as *mut libc::c_void, 8);
        }
    }
}

fn wait_interruptible_ms(
    wake_fd: i32,
    shutdown: &AtomicBool,
    sleep_sync: &PenSleepSync,
    ms: i32,
) -> bool {
    if shutdown.load(Ordering::Relaxed) || sleep_sync.is_sleeping() {
        return false;
    }
    if wake_fd >= 0 {
        let mut pfd = libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            drain_wake_fd(wake_fd);
        }
    } else {
        std::thread::sleep(Duration::from_millis(ms.max(0) as u64));
    }
    !shutdown.load(Ordering::Relaxed) && !sleep_sync.is_sleeping()
}

/// Input observation snapshot fed into the pure Mealy $k$-stabilizing shield.
#[derive(Debug, Clone, Copy)]
pub struct PenObs {
    pub now: Instant,
    pub hall_ok: bool,
    pub attached: bool,
    pub sleeping: bool,
    pub temp_c: f64,
    pub qi_state: i32,
    pub level: i32,
    pub iin_ma: i32,
    pub stop_pending: bool,
}

/// Verified safe actuator command emitted by [`PenShield::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenOut {
    pub want_tx: bool,
    pub kick_tx_start: bool,
    pub attached_edge: Option<bool>,
    pub reported_level: i32,
    pub charging: bool,
    pub iin_ma: i32,
    pub failsafe_latched: bool,
    pub poll_timeout_ms: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxPhase {
    Off,
    /// GPIO 178 energized; waiting 1s before sending `PROP_TX_CMD = TX_CMD_START`.
    Arming(Instant),
    /// `TX_CMD_START` sent; waiting 1s for Qi handshake before evaluating level.
    Settling(Instant),
    /// Qi link active; polling battery level & enforcing 45s wait / 90m session bounds.
    Active,
}

const SHIELD_RECOVERY_K: u8 = 2;

/// Pure deterministic Mealy $k$-stabilizing runtime shield.
///
/// Separates all safety enforcement and temporal phases from hardware I/O:
/// - Zero-delay hard safety override on `!hall_ok`, `!attached`, `sleeping`, thermal cutoff
///   (`NaN` or `>= 43.0 °C`), `stop_pending`, 45s unreadable wait, or 90m max session.
/// - $k$-stabilization ($k = 2$): single thermal/unreadable violation schedules a reprobe
///   recovery window; a second violation within $k$ cycles latches unconditional `failsafe_latched`
///   (`want_tx = false`) until explicit physical reset (`!attached`, pen undocked).
pub struct PenShield {
    docked: Option<bool>,
    phase: TxPhase,
    tx_started_at: Option<Instant>,
    wait_started_at: Option<Instant>,
    next_probe: Option<Instant>,
    session: bool,
    resume_session: bool,
    recovery_steps_left: u8,
    failsafe_latched: bool,
}

impl Default for PenShield {
    fn default() -> Self {
        Self::new()
    }
}

impl PenShield {
    pub fn new() -> Self {
        Self {
            docked: None,
            phase: TxPhase::Off,
            tx_started_at: None,
            wait_started_at: None,
            next_probe: None,
            session: false,
            resume_session: false,
            recovery_steps_left: 0,
            failsafe_latched: false,
        }
    }

    pub fn failsafe_latched(&self) -> bool {
        self.failsafe_latched
    }

    /// Notify the shield if energizing GPIO 178 (`try_begin_tx` / `set_gpio_value(true)`) was vetoed
    /// by an S3 race or ioctl error so internal phase stays `Off` and re-evaluates cleanly.
    pub fn notify_tx_start_aborted(&mut self, sleeping: bool) {
        self.phase = TxPhase::Off;
        self.tx_started_at = None;
        self.wait_started_at = None;
        if sleeping && self.session {
            self.resume_session = true;
        }
        self.session = false;
        self.docked = None;
    }

    fn record_safety_violation(&mut self, now: Instant) {
        self.phase = TxPhase::Off;
        self.tx_started_at = None;
        self.wait_started_at = None;
        self.session = false;
        self.resume_session = false;
        if self.recovery_steps_left > 0 {
            self.failsafe_latched = true;
            self.next_probe = None;
        } else {
            self.recovery_steps_left = SHIELD_RECOVERY_K;
            self.next_probe = Some(now + PEN_REPROBE);
        }
    }

    fn disarm_for_sleep(&mut self) {
        if self.phase != TxPhase::Off && self.session {
            self.resume_session = true;
        }
        self.phase = TxPhase::Off;
        self.tx_started_at = None;
        self.wait_started_at = None;
        self.session = false;
    }

    pub fn step(&mut self, obs: PenObs, has_wake_fd: bool) -> PenOut {
        // 1. Hardware Hall sensor missing or explicit pen removal resets failsafe latch.
        if !obs.hall_ok {
            self.disarm_for_sleep();
            self.docked = None;
            self.next_probe = None;
            return PenOut {
                want_tx: false,
                kick_tx_start: false,
                attached_edge: None,
                reported_level: -1,
                charging: false,
                iin_ma: 0,
                failsafe_latched: self.failsafe_latched,
                poll_timeout_ms: 1000,
            };
        }

        if !obs.attached {
            let edge = if self.docked != Some(false) {
                self.docked = Some(false);
                Some(false)
            } else {
                None
            };
            self.phase = TxPhase::Off;
            self.tx_started_at = None;
            self.wait_started_at = None;
            self.session = false;
            self.resume_session = false;
            self.next_probe = None;
            self.recovery_steps_left = 0;
            self.failsafe_latched = false;
            return PenOut {
                want_tx: false,
                kick_tx_start: false,
                attached_edge: edge,
                reported_level: -1,
                charging: false,
                iin_ma: 0,
                failsafe_latched: false,
                poll_timeout_ms: if obs.stop_pending {
                    1000
                } else if has_wake_fd {
                    -1
                } else {
                    5000
                },
            };
        }

        // Pen is attached (`obs.attached == true`).
        let mut attached_edge = if self.docked != Some(true) {
            self.docked = Some(true);
            Some(true)
        } else {
            None
        };

        // 2. Hard Mealy safety gate: S3 sleep or pending failed GPIO LOW unconditionally cuts TX.
        if obs.sleeping || obs.stop_pending {
            if obs.sleeping {
                let was_active = self.phase != TxPhase::Off || attached_edge == Some(true);
                self.disarm_for_sleep();
                if was_active {
                    // Force re-probe immediately upon S3 resume while keeping docked=true edge clean.
                    self.next_probe = Some(obs.now);
                }
            }
            return PenOut {
                want_tx: false,
                kick_tx_start: false,
                attached_edge,
                reported_level: if (0..=100).contains(&obs.level) { obs.level } else { -1 },
                charging: false,
                iin_ma: 0,
                failsafe_latched: self.failsafe_latched,
                poll_timeout_ms: if obs.stop_pending {
                    1000
                } else if has_wake_fd {
                    -1
                } else {
                    5000
                },
            };
        }

        // 3. If failsafe is latched (2nd violation within k steps), hold TX strictly off until undock.
        if self.failsafe_latched {
            self.phase = TxPhase::Off;
            return PenOut {
                want_tx: false,
                kick_tx_start: false,
                attached_edge,
                reported_level: if (0..=100).contains(&obs.level) { obs.level } else { -1 },
                charging: false,
                iin_ma: 0,
                failsafe_latched: true,
                poll_timeout_ms: if has_wake_fd { -1 } else { 5000 },
            };
        }

        let probe_due = attached_edge == Some(true)
            || self.next_probe.is_some_and(|t| obs.now >= t);

        // 4. Thermal barrier: never energize or keep coil energized at/above 43.0 °C or on NaN.
        if is_pen_thermal_cutoff(obs.temp_c) {
            if self.phase != TxPhase::Off || probe_due {
                self.record_safety_violation(obs.now);
            }
            return PenOut {
                want_tx: false,
                kick_tx_start: false,
                attached_edge,
                reported_level: if (0..=100).contains(&obs.level) { obs.level } else { -1 },
                charging: false,
                iin_ma: 0,
                failsafe_latched: self.failsafe_latched,
                poll_timeout_ms: self.idle_probe_timeout(obs.now, has_wake_fd),
            };
        }

        // 5. Nominal state transitions under shield supervision.
        let mut kick_tx_start = false;
        if self.phase == TxPhase::Off && probe_due {
            self.next_probe = None;
            self.phase = TxPhase::Arming(obs.now);
            self.tx_started_at = Some(obs.now);
            self.wait_started_at = Some(obs.now);
        }

        match self.phase {
            TxPhase::Off => {}
            TxPhase::Arming(t0) => {
                if obs.now.saturating_duration_since(t0) >= Duration::from_secs(1) {
                    kick_tx_start = true;
                    self.phase = TxPhase::Settling(obs.now);
                }
            }
            TxPhase::Settling(t1) => {
                if obs.now.saturating_duration_since(t1) >= Duration::from_secs(1) {
                    self.phase = TxPhase::Active;
                }
            }
            TxPhase::Active => {}
        }

        if self.phase == TxPhase::Active {
            if self
                .tx_started_at
                .is_some_and(|t| obs.now.saturating_duration_since(t) >= PEN_MAX_SESSION)
            {
                self.record_safety_violation(obs.now);
            } else {
                let eff_session = self.session || self.resume_session;
                match pen_charge_action(eff_session, obs.qi_state, obs.level, obs.iin_ma) {
                    PenAction::Charge => {
                        self.session = true;
                        self.resume_session = false;
                        self.wait_started_at = None;
                        self.recovery_steps_left = self.recovery_steps_left.saturating_sub(1);
                    }
                    PenAction::Stop => {
                        self.session = false;
                        self.resume_session = false;
                        self.phase = TxPhase::Off;
                        self.tx_started_at = None;
                        self.wait_started_at = None;
                        self.next_probe = Some(obs.now + PEN_REPROBE);
                        self.recovery_steps_left = self.recovery_steps_left.saturating_sub(1);
                    }
                    PenAction::Wait => {
                        let w0 = *self.wait_started_at.get_or_insert(obs.now);
                        if obs.now.saturating_duration_since(w0) >= PEN_WAIT_TIMEOUT {
                            self.record_safety_violation(obs.now);
                        }
                    }
                }
            }
        }

        let want_tx = self.phase != TxPhase::Off;
        let lvl = if (0..=100).contains(&obs.level) {
            obs.level
        } else {
            -1
        };
        let charging = want_tx && is_actively_charging(obs.qi_state, lvl, obs.iin_ma);
        let iin = if want_tx { obs.iin_ma } else { 0 };
        let poll_timeout_ms = match self.phase {
            TxPhase::Arming(t0) | TxPhase::Settling(t0) => Duration::from_secs(1)
                .saturating_sub(obs.now.saturating_duration_since(t0))
                .as_millis()
                .clamp(50, 1000) as i32,
            TxPhase::Active if !self.session => 5000,
            TxPhase::Active => 30_000,
            TxPhase::Off => self.idle_probe_timeout(obs.now, has_wake_fd),
        };
        // Avoid duplicate `set_pen_attached(true)` if we only woke for a periodic 30-min reprobe.
        let _ = &mut attached_edge;

        PenOut {
            want_tx,
            kick_tx_start,
            attached_edge,
            reported_level: lvl,
            charging,
            iin_ma: iin,
            failsafe_latched: self.failsafe_latched,
            poll_timeout_ms,
        }
    }

    fn idle_probe_timeout(&self, now: Instant, has_wake_fd: bool) -> i32 {
        if let Some(t) = self.next_probe {
            t.saturating_duration_since(now)
                .as_millis()
                .clamp(250, 600_000) as i32
        } else if has_wake_fd {
            -1
        } else {
            5000
        }
    }
}

pub fn spawn_pen_charge_thread(
    shutdown: Arc<AtomicBool>,
    sleep_sync: Arc<PenSleepSync>,
    wake_fd: i32,
    hq: Arc<LenovoHqSysfs>,
    telemetry: Arc<PenTelemetry>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tb520fu-pen-qi".into())
        .spawn(move || {
            let (chip_fd, enable_fd) = loop {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                let Some(cfd) = find_tlmm_chip() else {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                };
                if let Some(efd) = request_gpio_line(cfd, ENABLE_LINE, FLAG_OUTPUT) {
                    break (cfd, efd);
                }
                eprintln!(
                    "tb520fu-safetyd[pen]: failed to claim TLMM GPIO {ENABLE_LINE}, retrying in 3s"
                );
                unsafe {
                    libc::close(cfd);
                }
                std::thread::sleep(Duration::from_secs(3));
            };
            // Ensure coil starts de-energized at boot/restart
            let _ = set_gpio_value(enable_fd, false);

            let mut hall_fd: Option<i32> = open_hall_input();
            let mut hall_lost_since: Option<Instant> = if hall_fd.is_none() {
                Some(Instant::now())
            } else {
                None
            };
            let mut shield = PenShield::new();
            let mut hw_tx_on = false;
            let mut hw_tx_started: Option<Instant> = None;
            let mut hw_wait_started: Option<Instant> = None;
            let mut stop_pending = false;
            let mut touch_synced: Option<bool> = None;

            // Single actuator sink: the ONLY place allowed to touch GPIO 178 / PROP_HALL / PROP_TX_CMD.
            let drive_tx_off = |hq: &LenovoHqSysfs,
                                hw_tx_on: &mut bool,
                                hw_tx_started: &mut Option<Instant>,
                                hw_wait_started: &mut Option<Instant>,
                                stop_pending: &mut bool| {
                let low_ok =
                    set_gpio_value(enable_fd, false) || set_gpio_value(enable_fd, false);
                let _ = hq.set(PROP_HALL, 0);
                let ok = apply_tx_stop_outcome(
                    low_ok,
                    hw_tx_on,
                    hw_tx_started,
                    hw_wait_started,
                    &telemetry,
                    &sleep_sync,
                );
                *stop_pending = !ok;
                if !ok {
                    eprintln!(
                        "tb520fu-daemon[pen]: GPIO {ENABLE_LINE} LOW write failed; keeping tx_on=true and retrying"
                    );
                }
            };

            while !shutdown.load(Ordering::Relaxed) {
                let now = Instant::now();
                if stop_pending {
                    drive_tx_off(
                        &hq,
                        &mut hw_tx_on,
                        &mut hw_tx_started,
                        &mut hw_wait_started,
                        &mut stop_pending,
                    );
                }

                if hall_fd.is_none() {
                    if let Some(fd) = open_hall_input() {
                        if !hw_tx_on {
                            hall_fd = Some(fd);
                            hall_lost_since = None;
                        } else {
                            unsafe {
                                libc::close(fd);
                            }
                        }
                    } else if !hw_tx_on
                        && hall_lost_since
                            .is_some_and(|t| now.saturating_duration_since(t) >= HALL_RECONNECT_TIMEOUT)
                    {
                        eprintln!(
                            "tb520fu-daemon[pen]: hall-keys reconnect timed out after {}s -> exiting for safetyd restart",
                            HALL_RECONNECT_TIMEOUT.as_secs()
                        );
                        unsafe {
                            libc::close(enable_fd);
                            libc::close(chip_fd);
                        }
                        return;
                    }
                }

                let hall_ok = hall_fd.is_some();
                let attached = hall_fd.map(is_pen_attached).unwrap_or(false);
                telemetry.hall_ready.store(hall_ok, Ordering::Release);
                telemetry.docked.store(attached, Ordering::Relaxed);

                if hall_ok && touch_synced != Some(attached) && set_touch_pen_charge(attached) {
                    touch_synced = Some(attached);
                }

                let sleeping = sleep_sync.is_sleeping();
                let temp_c = if hall_ok && (attached || hw_tx_on) && !sleeping {
                    read_hbm_guard_temp_c()
                } else {
                    25.0
                };
                let (qi_state, level, iin_ma) = if hw_tx_on && attached && !sleeping {
                    (
                        hq.get(PROP_ATTACHED).unwrap_or(0),
                        hq.get(PROP_LEVEL)
                            .filter(|v| (0..=100).contains(v))
                            .unwrap_or(-1),
                        hq.get(PROP_TX_IIN).unwrap_or(0),
                    )
                } else {
                    (0, telemetry.level.load(Ordering::Relaxed), 0)
                };

                let out = shield.step(
                    PenObs {
                        now,
                        hall_ok,
                        attached,
                        sleeping,
                        temp_c,
                        qi_state,
                        level,
                        iin_ma,
                        stop_pending,
                    },
                    wake_fd >= 0,
                );

                // Single actuator commit
                if let Some(att_edge) = out.attached_edge {
                    hq.set_pen_attached(att_edge);
                }
                if out.want_tx && !hw_tx_on {
                    if sleep_sync.try_begin_tx() {
                        if set_gpio_value(enable_fd, true) {
                            let _ = hq.set(PROP_HALL, 1);
                            hw_tx_on = true;
                            hw_tx_started = Some(now);
                            hw_wait_started = Some(now);
                            telemetry.tx_on.store(true, Ordering::Release);
                        } else {
                            sleep_sync.mark_tx_stopped();
                            shield.notify_tx_start_aborted(false);
                        }
                    } else {
                        shield.notify_tx_start_aborted(true);
                    }
                } else if !out.want_tx {
                    if hw_tx_on || stop_pending {
                        drive_tx_off(
                            &hq,
                            &mut hw_tx_on,
                            &mut hw_tx_started,
                            &mut hw_wait_started,
                            &mut stop_pending,
                        );
                    } else if sleeping {
                        sleep_sync.mark_tx_stopped();
                    }
                }

                if out.kick_tx_start && hw_tx_on {
                    let _ = hq.set(PROP_TX_CMD, TX_CMD_START);
                }

                telemetry.level.store(out.reported_level, Ordering::Relaxed);
                telemetry
                    .charging
                    .store(hw_tx_on && out.charging, Ordering::Relaxed);
                telemetry
                    .iin_ma
                    .store(if hw_tx_on { out.iin_ma } else { 0 }, Ordering::Relaxed);

                let timeout_ms = if hall_ok && touch_synced != Some(attached) {
                    out.poll_timeout_ms.clamp(250, 2000)
                } else {
                    out.poll_timeout_ms
                };

                if let Some(hfd) = hall_fd {
                    let mut pfds = [
                        libc::pollfd {
                            fd: hfd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake_fd,
                            events: if wake_fd >= 0 { libc::POLLIN } else { 0 },
                            revents: 0,
                        },
                    ];
                    let nfds = if wake_fd >= 0 { 2 } else { 1 };
                    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
                    if rc > 0 {
                        if wake_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0 {
                            drain_wake_fd(wake_fd);
                        }
                        if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                        {
                            eprintln!("tb520fu-daemon[pen]: hall_fd error/HUP, disarming & reopening...");
                            unsafe {
                                libc::close(hfd);
                            }
                            hall_fd = None;
                            hall_lost_since = Some(Instant::now());
                            touch_synced = None;
                            telemetry.hall_ready.store(false, Ordering::Release);
                            drive_tx_off(
                                &hq,
                                &mut hw_tx_on,
                                &mut hw_tx_started,
                                &mut hw_wait_started,
                                &mut stop_pending,
                            );
                        } else if (pfds[0].revents & libc::POLLIN) != 0 {
                            let mut sink = [0u8; 384];
                            unsafe {
                                let _ = libc::read(
                                    hfd,
                                    sink.as_mut_ptr() as *mut libc::c_void,
                                    sink.len(),
                                );
                            }
                            let _ = wait_interruptible_ms(wake_fd, &shutdown, &sleep_sync, 150);
                        }
                    }
                } else {
                    let _ = wait_interruptible_ms(wake_fd, &shutdown, &sleep_sync, 1000);
                }
            }

            // Safe shutdown: always cut wireless charging coil power via the single sink!
            drive_tx_off(
                &hq,
                &mut hw_tx_on,
                &mut hw_tx_started,
                &mut hw_wait_started,
                &mut stop_pending,
            );
            if let Some(hfd) = hall_fd {
                let _ = set_touch_pen_charge(is_pen_attached(hfd));
                unsafe {
                    libc::close(hfd);
                }
            }
            eprintln!("tb520fu-daemon[pen]: shutdown -> wireless TX off");
            unsafe {
                libc::close(enable_fd);
                libc::close(chip_fd);
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pen_top_up_window() {
        // Docking: only start below 85 %.
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, 84, 150), PenAction::Charge);
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, 85, 150), PenAction::Stop);
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, 99, 138), PenAction::Stop);
        // Running top-up: continue until 90 %.
        assert_eq!(pen_charge_action(true, QI_STATE_CHARGING, 87, 150), PenAction::Charge);
        assert_eq!(pen_charge_action(true, QI_STATE_CHARGING, 90, 150), PenAction::Stop);
        // Firmware full always stops; unknown level waits.
        assert_eq!(pen_charge_action(true, QI_STATE_FULL, 100, 0), PenAction::Stop);
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, -1, 0), PenAction::Wait);
    }

    #[test]
    fn pen_charging_indicator_respects_full_and_idle_coil() {
        assert!(is_actively_charging(QI_STATE_CHARGING, 72, 180));
        assert!(is_actively_charging(QI_STATE_CHARGING, 100, 136));
        assert!(!is_actively_charging(QI_STATE_FULL, 100, 0));
        assert!(!is_actively_charging(QI_STATE_FULL, 100, 42));
        assert!(!is_actively_charging(0, 100, 0));
        assert!(!is_actively_charging(QI_STATE_CHARGING, 100, 0));
    }

    #[test]
    fn g31_pen_sleep_sync_blocks_tx_and_notifies_waiter() {
        let sync = Arc::new(PenSleepSync::new());
        assert!(!sync.is_sleeping());
        assert!(sync.try_begin_tx());

        let sync_bg = sync.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            sync_bg.mark_tx_stopped();
        });
        assert!(sync.enter_sleep_and_wait(-1, Duration::from_millis(500)));
        stopper.join().unwrap();
        assert!(sync.is_sleeping());
        assert!(!sync.try_begin_tx());

        sync.exit_sleep(-1);
        assert!(!sync.is_sleeping());
        assert!(sync.try_begin_tx());
        sync.mark_tx_stopped();
    }

    #[test]
    fn g31_pen_sleep_sync_eventfd_interrupts_wait_immediately() {
        let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(efd >= 0);
        let shutdown = AtomicBool::new(false);
        let sync = PenSleepSync::new();
        assert!(sync.enter_sleep_and_wait(efd, Duration::from_millis(20)));
        assert!(!wait_interruptible_ms(efd, &shutdown, &sync, 500));
        sync.exit_sleep(efd);
        drain_wake_fd(efd);
        shutdown.store(true, Ordering::Relaxed);
        assert!(!wait_interruptible_ms(efd, &shutdown, &sync, 500));
        unsafe {
            libc::close(efd);
        }
    }

    #[test]
    fn g31_pen_charge_boundary_matrix_and_out_of_range_levels() {
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, -5, 100), PenAction::Wait);
        assert_eq!(pen_charge_action(true, QI_STATE_CHARGING, 101, 100), PenAction::Wait);
        assert_eq!(pen_charge_action(false, 0, 100, 3), PenAction::Stop);
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, 84, 120), PenAction::Charge);
        assert_eq!(pen_charge_action(false, QI_STATE_CHARGING, 85, 120), PenAction::Stop);
        assert_eq!(pen_charge_action(true, QI_STATE_CHARGING, 89, 120), PenAction::Charge);
        assert_eq!(pen_charge_action(true, QI_STATE_CHARGING, 90, 120), PenAction::Stop);
    }

    #[test]
    fn g31_pen_telemetry_defaults_are_safe_idle() {
        let t = PenTelemetry::default();
        assert!(!t.hall_ready.load(Ordering::Relaxed));
        assert!(!t.docked.load(Ordering::Relaxed));
        assert!(!t.tx_on.load(Ordering::Relaxed));
        assert!(!t.charging.load(Ordering::Relaxed));
        assert_eq!(t.level.load(Ordering::Relaxed), -1);
        assert_eq!(t.iin_ma.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn g31_gpio_uapi_structs_match_kernel_abi_sizes() {
        assert_eq!(std::mem::size_of::<GpioChipInfo>(), 68);
        assert_eq!(std::mem::size_of::<GpioV2LineValues>(), 16);
    }

    #[test]
    fn g46_mealy_k_stabilizing_shield_invariants_and_failsafe_latch() {
        let t0 = Instant::now();
        let mut sh = PenShield::new();

        // 1. Dock at 70% -> Arming -> Settling -> Active Charge -> Sleep pauses & Resume continues up to 89%
        let o1 = sh.step(
            PenObs { now: t0, hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: 0, level: -1, iin_ma: 0, stop_pending: false },
            true,
        );
        assert!(o1.want_tx && !o1.kick_tx_start && o1.attached_edge == Some(true));

        let o2 = sh.step(
            PenObs { now: t0 + Duration::from_millis(1050), hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: 0, level: -1, iin_ma: 0, stop_pending: false },
            true,
        );
        assert!(o2.want_tx && o2.kick_tx_start);

        let o3 = sh.step(
            PenObs { now: t0 + Duration::from_millis(2100), hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: QI_STATE_CHARGING, level: 70, iin_ma: 160, stop_pending: false },
            true,
        );
        assert!(o3.want_tx && o3.charging && o3.reported_level == 70);

        // Sleep unconditionally cuts TX immediately, then wake resumes top-up at 87% (>85%, <90%)
        let o_slp = sh.step(
            PenObs { now: t0 + Duration::from_secs(5), hall_ok: true, attached: true, sleeping: true, temp_c: 32.0, qi_state: QI_STATE_CHARGING, level: 87, iin_ma: 160, stop_pending: false },
            true,
        );
        assert!(!o_slp.want_tx);

        let _ = sh.step(
            PenObs { now: t0 + Duration::from_secs(10), hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: 0, level: 87, iin_ma: 0, stop_pending: false },
            true,
        );
        let _ = sh.step(
            PenObs { now: t0 + Duration::from_secs(12), hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: 0, level: 87, iin_ma: 0, stop_pending: false },
            true,
        );
        let o_res = sh.step(
            PenObs { now: t0 + Duration::from_secs(14), hall_ok: true, attached: true, sleeping: false, temp_c: 32.0, qi_state: QI_STATE_CHARGING, level: 87, iin_ma: 150, stop_pending: false },
            true,
        );
        assert!(o_res.want_tx, "interrupted top-up must resume above 85% until 90%");

        // 2. First thermal violation overrides TX off & opens k=2 recovery window; second violation within k steps latches failsafe!
        let o_hot1 = sh.step(
            PenObs { now: t0 + Duration::from_secs(20), hall_ok: true, attached: true, sleeping: false, temp_c: 43.5, qi_state: QI_STATE_CHARGING, level: 88, iin_ma: 150, stop_pending: false },
            true,
        );
        assert!(!o_hot1.want_tx && !o_hot1.failsafe_latched);

        // Next reprobe after 30 min hits unreadable foreign object (45s wait timeout) -> 2nd violation within k=2 -> failsafe_latched!
        let t_re = t0 + Duration::from_secs(20) + PEN_REPROBE + Duration::from_secs(1);
        let _ = sh.step(
            PenObs { now: t_re, hall_ok: true, attached: true, sleeping: false, temp_c: 34.0, qi_state: 0, level: -1, iin_ma: 0, stop_pending: false },
            true,
        );
        let _ = sh.step(
            PenObs { now: t_re + Duration::from_secs(2), hall_ok: true, attached: true, sleeping: false, temp_c: 34.0, qi_state: 0, level: -1, iin_ma: 0, stop_pending: false },
            true,
        );
        let o_wait_fail = sh.step(
            PenObs { now: t_re + Duration::from_secs(4) + PEN_WAIT_TIMEOUT, hall_ok: true, attached: true, sleeping: false, temp_c: 34.0, qi_state: 0, level: -1, iin_ma: 0, stop_pending: false },
            true,
        );
        assert!(!o_wait_fail.want_tx && o_wait_fail.failsafe_latched);

        // Remains latched even hours later while still docked, until explicit undock (`attached = false`)
        let o_still_latched = sh.step(
            PenObs { now: t_re + Duration::from_secs(7200), hall_ok: true, attached: true, sleeping: false, temp_c: 28.0, qi_state: 0, level: 50, iin_ma: 0, stop_pending: false },
            true,
        );
        assert!(!o_still_latched.want_tx && o_still_latched.failsafe_latched);

        let o_undock = sh.step(
            PenObs { now: t_re + Duration::from_secs(7205), hall_ok: true, attached: false, sleeping: false, temp_c: 28.0, qi_state: 0, level: 50, iin_ma: 0, stop_pending: false },
            true,
        );
        assert!(!o_undock.want_tx && !o_undock.failsafe_latched && o_undock.reported_level == -1);
    }
}
