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
        let name_file = format!("/sys/class/input/{s}/device/name");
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

            let mut hall_fd = loop {
                if shutdown.load(Ordering::Relaxed) {
                    let _ = set_gpio_value(enable_fd, false);
                    unsafe {
                        libc::close(enable_fd);
                        libc::close(chip_fd);
                    }
                    return;
                }
                if let Some(fd) = open_hall_input() {
                    break fd;
                }
                std::thread::sleep(Duration::from_secs(1));
            };

            let mut docked: Option<bool> = None;
            let mut touch_synced: Option<bool> = None;
            let mut tx_on = false;
            let mut tx_started_at: Option<Instant> = None;
            let mut wait_started_at: Option<Instant> = None;
            let mut session = false; // top-up in progress (started below PEN_CHARGE_START)
            let mut resume_session = false; // a top-up was interrupted by suspend
            let mut next_probe: Option<Instant> = None;
            let mut paused_for_sleep = false;

            // Safety-critical teardown order: drive GPIO 178 LOW FIRST (retry once on failure)
            // and immediately wake S3 sleep_sync before doing slow retrying ADSP PROP_HALL=0 I/O.
            let tx_stop = |hq: &LenovoHqSysfs,
                           tx_on: &mut bool,
                           tx_started_at: &mut Option<Instant>,
                           wait_started_at: &mut Option<Instant>| {
                if !set_gpio_value(enable_fd, false) {
                    let _ = set_gpio_value(enable_fd, false);
                }
                *tx_on = false;
                *tx_started_at = None;
                *wait_started_at = None;
                telemetry.tx_on.store(false, Ordering::Release);
                telemetry.charging.store(false, Ordering::Relaxed);
                telemetry.iin_ma.store(0, Ordering::Relaxed);
                sleep_sync.mark_tx_stopped();
                let _ = hq.set(PROP_HALL, 0);
            };

            while !shutdown.load(Ordering::Relaxed) {
                let attached = is_pen_attached(hall_fd);
                telemetry.docked.store(attached, Ordering::Relaxed);
                telemetry.hall_ready.store(true, Ordering::Release);

                if touch_synced != Some(attached) && set_touch_pen_charge(attached) {
                    touch_synced = Some(attached);
                }

                // Cut wireless coil power (`GPIO 178`) BEFORE entering S3 deep suspend so the
                // 5V wireless TX booster cannot remain energized unmanaged across multi-hour sleep!
                if sleep_sync.is_sleeping() {
                    if tx_on {
                        tx_stop(&hq, &mut tx_on, &mut tx_started_at, &mut wait_started_at);
                        paused_for_sleep = true;
                        resume_session = session;
                        eprintln!("tb520fu-daemon[pen]: system suspending -> wireless TX paused");
                    } else {
                        sleep_sync.mark_tx_stopped();
                    }
                    if !attached && docked != Some(false) {
                        telemetry.level.store(-1, Ordering::Relaxed);
                        docked = Some(false);
                        hq.set_pen_attached(false);
                    }
                } else {
                    if paused_for_sleep {
                        paused_for_sleep = false;
                        if attached {
                            docked = None; // Re-evaluate (and resume an interrupted top-up) after S3
                        }
                    }
                    // Docked with the coil off: periodically pulse TX to read the level again.
                    if attached
                        && !tx_on
                        && docked == Some(true)
                        && next_probe.is_some_and(|t| Instant::now() >= t)
                    {
                        next_probe = None;
                        docked = None;
                    }

                    // Thermal safety guard: never energize or keep 5V Qi coil on above PEN_THERMAL_CUTOFF_C.
                    let guard_temp_c = read_hbm_guard_temp_c();
                    if tx_on && is_pen_thermal_cutoff(guard_temp_c) {
                        session = false;
                        tx_stop(&hq, &mut tx_on, &mut tx_started_at, &mut wait_started_at);
                        next_probe = Some(Instant::now() + PEN_REPROBE);
                        eprintln!(
                            "tb520fu-daemon[pen]: thermal cutoff ({guard_temp_c:.1}°C >= {PEN_THERMAL_CUTOFF_C:.1}°C) -> TX off"
                        );
                    } else if docked != Some(attached) {
                        if attached {
                            if is_pen_thermal_cutoff(guard_temp_c) {
                                eprintln!(
                                    "tb520fu-daemon[pen]: attached while hot ({guard_temp_c:.1}°C) -> deferring TX"
                                );
                                next_probe = Some(Instant::now() + PEN_REPROBE);
                                docked = Some(true);
                                hq.set_pen_attached(true);
                            } else if sleep_sync.try_begin_tx() {
                                if !set_gpio_value(enable_fd, true) {
                                    sleep_sync.mark_tx_stopped();
                                } else {
                                    let _ = hq.set(PROP_HALL, 1);
                                    tx_on = true;
                                    let now = Instant::now();
                                    tx_started_at = Some(now);
                                    wait_started_at = Some(now);
                                    telemetry.tx_on.store(true, Ordering::Release);
                                    if wait_interruptible_ms(wake_fd, &shutdown, &sleep_sync, 1000)
                                        && is_pen_attached(hall_fd)
                                    {
                                        let _ = hq.set(PROP_TX_CMD, TX_CMD_START);
                                        if wait_interruptible_ms(
                                            wake_fd,
                                            &shutdown,
                                            &sleep_sync,
                                            1000,
                                        ) && is_pen_attached(hall_fd)
                                        {
                                            let st = hq.get(PROP_ATTACHED).unwrap_or(0);
                                            let lvl = hq
                                                .get(PROP_LEVEL)
                                                .filter(|v| (0..=100).contains(v))
                                                .unwrap_or(-1);
                                            let iin = hq.get(PROP_TX_IIN).unwrap_or(0);
                                            let chg = is_actively_charging(st, lvl, iin);
                                            telemetry.level.store(lvl, Ordering::Relaxed);
                                            telemetry.iin_ma.store(iin, Ordering::Relaxed);
                                            telemetry.charging.store(chg, Ordering::Relaxed);
                                            let action =
                                                pen_charge_action(resume_session, st, lvl, iin);
                                            resume_session = false;
                                            match action {
                                                PenAction::Charge => {
                                                    session = true;
                                                    wait_started_at = None;
                                                    eprintln!(
                                                        "tb520fu-daemon[pen]: attached -> top-up to {PEN_CHARGE_STOP}% (state={st}, level={lvl}%, iin={iin}mA)"
                                                    );
                                                }
                                                PenAction::Stop => {
                                                    session = false;
                                                    tx_stop(
                                                        &hq,
                                                        &mut tx_on,
                                                        &mut tx_started_at,
                                                        &mut wait_started_at,
                                                    );
                                                    next_probe =
                                                        Some(Instant::now() + PEN_REPROBE);
                                                    eprintln!(
                                                        "tb520fu-daemon[pen]: attached, level {lvl}% (state={st}) -> TX off, top-up below {PEN_CHARGE_START}%"
                                                    );
                                                }
                                                PenAction::Wait => {
                                                    session = false;
                                                    wait_started_at = Some(Instant::now());
                                                    eprintln!(
                                                        "tb520fu-daemon[pen]: attached -> TX on, level not reported yet (state={st}, iin={iin}mA)"
                                                    );
                                                }
                                            }
                                            docked = Some(true);
                                            hq.set_pen_attached(true);
                                        } else {
                                            tx_stop(
                                                &hq,
                                                &mut tx_on,
                                                &mut tx_started_at,
                                                &mut wait_started_at,
                                            );
                                            if sleep_sync.is_sleeping() {
                                                paused_for_sleep = true;
                                            }
                                        }
                                    } else if sleep_sync.is_sleeping() {
                                        tx_stop(
                                            &hq,
                                            &mut tx_on,
                                            &mut tx_started_at,
                                            &mut wait_started_at,
                                        );
                                        paused_for_sleep = true;
                                    } else {
                                        tx_stop(
                                            &hq,
                                            &mut tx_on,
                                            &mut tx_started_at,
                                            &mut wait_started_at,
                                        );
                                        telemetry.docked.store(false, Ordering::Relaxed);
                                        telemetry.level.store(-1, Ordering::Relaxed);
                                        docked = Some(false);
                                        hq.set_pen_attached(false);
                                    }
                                }
                            } else {
                                paused_for_sleep = true;
                            }
                        } else {
                            if tx_on {
                                tx_stop(
                                    &hq,
                                    &mut tx_on,
                                    &mut tx_started_at,
                                    &mut wait_started_at,
                                );
                            }
                            session = false;
                            resume_session = false;
                            next_probe = None;
                            // ADSP Qi firmware retains the last docked battery level in prop 44 forever
                            // after the pen is removed; clear `level` to -1 so user-space switches to BLE.
                            telemetry.level.store(-1, Ordering::Relaxed);
                            telemetry.charging.store(false, Ordering::Relaxed);
                            telemetry.iin_ma.store(0, Ordering::Relaxed);
                            eprintln!(
                                "tb520fu-daemon[pen]: removed -> TX off, level cleared, digitizer enabled"
                            );
                            docked = Some(false);
                            hq.set_pen_attached(false);
                        }
                    } else if attached && tx_on {
                        if tx_started_at.is_some_and(|t| t.elapsed() >= PEN_MAX_SESSION) {
                            session = false;
                            tx_stop(&hq, &mut tx_on, &mut tx_started_at, &mut wait_started_at);
                            next_probe = Some(Instant::now() + PEN_REPROBE);
                            eprintln!(
                                "tb520fu-daemon[pen]: max continuous TX session ({} min) reached -> TX off",
                                PEN_MAX_SESSION.as_secs() / 60
                            );
                        } else {
                            let st = hq.get(PROP_ATTACHED).unwrap_or(0);
                            let lvl = hq
                                .get(PROP_LEVEL)
                                .filter(|v| (0..=100).contains(v))
                                .unwrap_or(-1);
                            let iin = hq.get(PROP_TX_IIN).unwrap_or(0);
                            let chg = is_actively_charging(st, lvl, iin);
                            telemetry.level.store(lvl, Ordering::Relaxed);
                            telemetry.iin_ma.store(iin, Ordering::Relaxed);
                            telemetry.charging.store(chg, Ordering::Relaxed);
                            match pen_charge_action(session, st, lvl, iin) {
                                PenAction::Charge => {
                                    session = true;
                                    wait_started_at = None;
                                }
                                PenAction::Stop => {
                                    session = false;
                                    tx_stop(
                                        &hq,
                                        &mut tx_on,
                                        &mut tx_started_at,
                                        &mut wait_started_at,
                                    );
                                    next_probe = Some(Instant::now() + PEN_REPROBE);
                                    eprintln!(
                                        "tb520fu-daemon[pen]: level {lvl}% (state={st}, iin={iin}mA) -> TX off while docked"
                                    );
                                }
                                PenAction::Wait => {
                                    let since = *wait_started_at.get_or_insert_with(Instant::now);
                                    if since.elapsed() >= PEN_WAIT_TIMEOUT {
                                        session = false;
                                        tx_stop(
                                            &hq,
                                            &mut tx_on,
                                            &mut tx_started_at,
                                            &mut wait_started_at,
                                        );
                                        next_probe = Some(Instant::now() + PEN_REPROBE);
                                        eprintln!(
                                            "tb520fu-daemon[pen]: level unreadable for {}s (foreign object/ADSP?) -> TX off",
                                            PEN_WAIT_TIMEOUT.as_secs()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                let timeout_ms: i32 = if touch_synced != Some(attached) {
                    2000
                } else if attached && tx_on && !session {
                    5000 // Level not known yet: look again soon instead of leaving the coil on
                } else if attached && tx_on {
                    30_000
                } else if attached && !sleep_sync.is_sleeping() {
                    if let Some(t) = next_probe {
                        t.saturating_duration_since(Instant::now())
                            .as_millis()
                            .clamp(1_000, 600_000) as i32
                    } else if wake_fd >= 0 {
                        -1
                    } else {
                        5000
                    }
                } else if wake_fd >= 0 {
                    // Pure blocking poll (-1): woken immediately by Hall switch or wake_fd (S3/shutdown) -> 0.0 Hz idle!
                    -1
                } else {
                    5000
                };

                let mut pfds = [
                    libc::pollfd {
                        fd: hall_fd,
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
                    if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        eprintln!("tb520fu-daemon[pen]: hall_fd error/HUP, reopening...");
                        unsafe {
                            libc::close(hall_fd);
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        hall_fd = loop {
                            if shutdown.load(Ordering::Relaxed) {
                                tx_stop(&hq, &mut tx_on, &mut tx_started_at, &mut wait_started_at);
                                unsafe {
                                    libc::close(enable_fd);
                                    libc::close(chip_fd);
                                }
                                return;
                            }
                            if let Some(fd) = open_hall_input() {
                                break fd;
                            }
                            std::thread::sleep(Duration::from_secs(1));
                        };
                        continue;
                    }
                    if (pfds[0].revents & libc::POLLIN) != 0 {
                        let mut sink = [0u8; 384];
                        unsafe {
                            let _ = libc::read(
                                hall_fd,
                                sink.as_mut_ptr() as *mut libc::c_void,
                                sink.len(),
                            );
                        }
                        let _ = wait_interruptible_ms(wake_fd, &shutdown, &sleep_sync, 150);
                    }
                }
            }

            // Safe shutdown: always cut wireless charging coil power!
            tx_stop(&hq, &mut tx_on, &mut tx_started_at, &mut wait_started_at);
            let _ = set_touch_pen_charge(is_pen_attached(hall_fd));
            eprintln!("tb520fu-daemon[pen]: shutdown -> wireless TX off");
            unsafe {
                libc::close(hall_fd);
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
}
