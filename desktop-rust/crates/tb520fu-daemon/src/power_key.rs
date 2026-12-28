// SPDX-License-Identifier: MIT
use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const KTZ_REGS_FALLBACK: &str = "/sys/kernel/debug/regmap/1-0011/registers";
const BL_DIR: &str = "/sys/class/backlight/ktz8866-backlight";

const LONG_PRESS_MS: f64 = 800.0;
const RESUME_DEBOUNCE_S: f64 = 1.5;
const RESUME_GAP_S: f64 = 2.0;

const EV_KEY: u16 = 1;
const EV_SW: u16 = 5;
const KEY_POWER: u16 = 116;
const SW_LID: u16 = 0;
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const EVIOCGSW: libc::c_ulong = 0x8008_451B;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::c_long,
    tv_usec: libc::c_long,
    type_: u16,
    code: u16,
    value: i32,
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

#[inline]
fn boottime() -> f64 {
    clock_sec(libc::CLOCK_BOOTTIME)
}

#[inline]
fn slept_sec() -> f64 {
    clock_sec(libc::CLOCK_BOOTTIME) - clock_sec(libc::CLOCK_MONOTONIC)
}

pub fn is_panel_on() -> bool {
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with("-DSI-1"))
            .collect();
        names.sort();
        for name in names {
            let p = PathBuf::from(format!("/sys/class/drm/{name}/dpms"));
            if let Ok(s) = fs::read_to_string(&p) {
                return s.trim() == "On";
            }
        }
    }
    false
}

fn find_pwrkey_dev() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|s| s.starts_with("event"))
        .collect();
    names.sort();
    for ev in names {
        let dev_dir = PathBuf::from(format!("/sys/class/input/{ev}/device"));
        if crate::hardware::is_waydroid_uinput_clone(&dev_dir) {
            continue;
        }
        let name_path = dev_dir.join("name");
        if fs::read_to_string(name_path).is_ok_and(|s| s.trim() == "pmic_pwrkey") {
            return Some(PathBuf::from(format!("/dev/input/{ev}")));
        }
    }
    None
}

/// Find any input device advertising `SW_LID` (`bit 0` in `capabilities/sw`, e.g.
/// `Lenovo Keyboard Pack For Yoga Tab Lid` on Pogo USB). Opened WITHOUT `EVIOCGRAB`
/// so `systemd-logind` continues receiving lid-switch suspend events unimpeded.
fn find_lid_dev() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|s| s.starts_with("event"))
        .collect();
    names.sort();
    for ev in names {
        let dev_dir = PathBuf::from(format!("/sys/class/input/{ev}/device"));
        if crate::hardware::is_waydroid_uinput_clone(&dev_dir) {
            continue;
        }
        let cap_path = dev_dir.join("capabilities/sw");
        let Ok(cap_txt) = fs::read_to_string(cap_path) else {
            continue;
        };
        let last_word = cap_txt.split_whitespace().last().unwrap_or("0");
        if u64::from_str_radix(last_word, 16).is_ok_and(|mask| (mask & (1u64 << SW_LID)) != 0) {
            return Some(PathBuf::from(format!("/dev/input/{ev}")));
        }
    }
    None
}

fn open_lid_readonly(p: &Path) -> i32 {
    let Ok(cpath) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
        return -1;
    };
    unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) }
}

fn query_lid_closed_fd(fd: i32) -> Option<bool> {
    if fd < 0 {
        return None;
    }
    let mut bits: u64 = 0;
    let rc = unsafe { libc::ioctl(fd, EVIOCGSW as _, &mut bits as *mut u64) };
    if rc < 0 {
        None
    } else {
        Some((bits & (1u64 << SW_LID)) != 0)
    }
}

pub fn is_lid_closed(cached_lid_fd: &mut i32) -> bool {
    if let Some(closed) = query_lid_closed_fd(*cached_lid_fd) {
        return closed;
    }
    if *cached_lid_fd >= 0 {
        unsafe {
            libc::close(*cached_lid_fd);
        }
        *cached_lid_fd = -1;
    }
    if let Some(p) = find_lid_dev() {
        let fd = open_lid_readonly(&p);
        if fd >= 0 {
            *cached_lid_fd = fd;
            if let Some(closed) = query_lid_closed_fd(fd) {
                return closed;
            }
        }
    }
    false
}

pub(crate) fn parse_active_seat0_sid(seat_txt: &str) -> Option<&str> {
    seat_txt
        .lines()
        .find_map(|l| l.strip_prefix("ACTIVE="))
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// Return the UID of `seat0`'s currently active local `systemd-logind` session, if any.
/// Verifies root ownership (`uid == 0`) and rejects symlinks on `/run/systemd` state files.
pub(crate) fn active_seat0_uid() -> Option<u32> {
    let seat_path = Path::new("/run/systemd/seats/seat0");
    let seat_meta = fs::symlink_metadata(seat_path).ok()?;
    if seat_meta.file_type().is_symlink() || seat_meta.uid() != 0 {
        return None;
    }
    let seat_txt = fs::read_to_string(seat_path).ok()?;
    let sid = parse_active_seat0_sid(&seat_txt)?;
    let sess_path = PathBuf::from(format!("/run/systemd/sessions/{sid}"));
    let sess_meta = fs::symlink_metadata(&sess_path).ok()?;
    if sess_meta.file_type().is_symlink() || sess_meta.uid() != 0 {
        return None;
    }
    let sess_txt = fs::read_to_string(sess_path).ok()?;
    sess_txt
        .lines()
        .find_map(|l| l.strip_prefix("UID="))
        .map(str::trim)
        .and_then(|s| s.parse::<u32>().ok())
}

/// True iff a `/sys/class/wakeup/wakeup*/name` entry corresponds to an explicit physical user
/// wake gesture (Power key, Pogo keyboard/touchpad/folio UART, GPIO volume keys, Hall cover, or
/// USB-C cable hotplug), excluding 28-minute background Dark-Resume sources (`qcom-battmgr-bat`,
/// `rtc@6100`, `alarmtimer`, `thermal-sensor`, `mhi0`, `remoteproc`).
pub fn is_user_physical_wakeup_name(name: &str) -> bool {
    let n = name.trim();
    n.contains("pwrkey")
        || n == "serial1-0"
        || n == "gpio-keys"
        || n == "hall-keys"
        || n == "qcom-battmgr-usb"
}

/// Sum `(wakeup_count + event_count)` across physical user-intent wakeup sources under `dir`
/// (`/sys/class/wakeup`). Used before/after S3 sleep to distinguish human wakeups from 28-minute
/// background ADSP/RTC Dark Resumes.
pub fn read_physical_wakeup_counts_in(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(name) = fs::read_to_string(p.join("name")) else {
            continue;
        };
        if !is_user_physical_wakeup_name(&name) {
            continue;
        }
        let wc = fs::read_to_string(p.join("wakeup_count"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let ec = fs::read_to_string(p.join("event_count"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        total = total.saturating_add(wc).saturating_add(ec);
    }
    total
}

/// Pure decision function for S3 resume panel wake:
/// - Closed folio lid ALWAYS stays blank.
/// - Open lid wakes the panel ONLY when a physical user wakeup source incremented or a direct
///   `KEY_POWER` / `SW_LID` input event is queued on `evdev`. Background ADSP battery (`28m`),
///   RTC/alarmtimer, TSENS, or Wi-Fi MHI Dark Resumes keep the panel dark (`0.0 Hz`).
#[inline]
pub fn should_wake_panel_on_resume(
    lid_closed: bool,
    prev_phys_wake_count: u64,
    cur_phys_wake_count: u64,
    has_pending_input_ev: bool,
) -> bool {
    !lid_closed && (cur_phys_wake_count > prev_phys_wake_count || has_pending_input_ev)
}

#[cfg(test)]
mod fix03_pwrkey_tests {
    use super::*;

    #[test]
    fn seat0_sid_parser_rejects_traversal_and_accepts_logind_ids() {
        assert_eq!(parse_active_seat0_sid("IS_SEAT0=1
ACTIVE=2
"), Some("2"));
        assert_eq!(parse_active_seat0_sid("ACTIVE=c1_tty-1
"), Some("c1_tty-1"));
        assert_eq!(parse_active_seat0_sid("ACTIVE=../../etc/passwd
"), None);
        assert_eq!(parse_active_seat0_sid("ACTIVE=1/2
"), None);
        assert_eq!(parse_active_seat0_sid("ACTIVE=
"), None);
    }
}

fn find_verified_niri_sock_in_uid_dir(uid: u32) -> Option<PathBuf> {
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    let dir_meta = fs::symlink_metadata(&dir).ok()?;
    if !dir_meta.is_dir() || dir_meta.uid() != uid {
        return None;
    }
    let mut cands: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for f in fs::read_dir(&dir).ok()?.flatten() {
        let name = f.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("niri.") || !s.ends_with(".sock") {
            continue;
        }
        let p = f.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        // Reject symlinks and sockets owned by a different UID (root confused-deputy guard).
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() || meta.uid() != uid {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        cands.push((mtime, p));
    }
    // Prefer newest socket and probe liveness so stale crash sockets are skipped.
    cands.sort_by_key(|a| std::cmp::Reverse(a.0));
    cands.into_iter().map(|(_, p)| p).find(|p| is_live_unix_socket(p))
}

fn is_live_unix_socket(p: &Path) -> bool {
    UnixStream::connect(p).is_ok()
}

/// Find a verified, live Niri IPC socket under `/run/user/<uid>`, anchored to `seat0`'s active
/// logind session UID and rejecting symlinks or foreign-owned paths.
pub(crate) fn find_niri_socket() -> Option<PathBuf> {
    if let Some(uid) = active_seat0_uid() {
        if let Some(p) = find_verified_niri_sock_in_uid_dir(uid) {
            return Some(p);
        }
    }
    let mut uids: Vec<u32> = fs::read_dir("/run/user")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
        .collect();
    // Prefer real desktop users (`uid >= 1000`) over greeter accounts.
    uids.sort_by(|a, b| (*b >= 1000).cmp(&(*a >= 1000)).then_with(|| a.cmp(b)));
    for uid in uids {
        if let Some(p) = find_verified_niri_sock_in_uid_dir(uid) {
            return Some(p);
        }
    }
    None
}

/// Toggle Niri monitor power directly over `$NIRI_SOCKET` JSON IPC in < 0.3 ms!
fn set_niri_monitors(blank: bool, sock_path: &PathBuf) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let payload = if blank {
        "{\"Action\":{\"PowerOffMonitors\":{}}}\n"
    } else {
        "{\"Action\":{\"PowerOnMonitors\":{}}}\n"
    };
    stream.write_all(payload.as_bytes()).is_ok()
}

pub fn set_screen_blank(blank: bool) {
    if let Some(sock) = find_niri_socket() {
        if set_niri_monitors(blank, &sock) {
            return;
        }
    }
    // Fallback for GDM / GNOME session if running (bounded to 1.5s so S3 sleep/pen-GPIO never hangs)
    let mode = if blank { "3" } else { "0" };
    let _ = Command::new("/usr/bin/timeout")
        .args([
            "-k",
            "0.5",
            "1.5",
            "/usr/bin/sh",
            "-c",
            &format!(
                "sid=$(/usr/bin/loginctl show-seat seat0 -p ActiveSession --value 2>/dev/null); \
                 uid=$(/usr/bin/loginctl show-session \"$sid\" -p User --value 2>/dev/null); \
                 case \"$uid\" in ''|*[!0-9]*) exit 0 ;; esac; \
                 /usr/sbin/runuser -u \"$(/usr/bin/id -nu \"$uid\")\" -- /usr/bin/env DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/$uid/bus\" \
                 /usr/bin/busctl --user set-property org.gnome.Mutter.DisplayConfig /org/gnome/Mutter/DisplayConfig org.gnome.Mutter.DisplayConfig PowerSaveMode i {mode} >/dev/null 2>&1"
            ),
        ])
        .status();
}

/// Resolve the primary KTZ8866 regmap debugfs file via `/sys/class/backlight/ktz8866-backlight/device`.
fn ktz_regmap_registers_path() -> PathBuf {
    if let Ok(dev) = fs::canonicalize(format!("{BL_DIR}/device")) {
        if let Some(name) = dev.file_name().and_then(|s| s.to_str()) {
            let candidate = PathBuf::from(format!("/sys/kernel/debug/regmap/{name}/registers"));
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(KTZ_REGS_FALLBACK)
}

/// Read a kernel `debugfs` file via raw `libc::read` until `0` (true EOF).
///
/// Do NOT use `std::fs::read_to_string` on `/sys/kernel/debug/regmap/*/registers`:
/// kernel `regmap_read_debugfs` rounds each `read()` down to whole 7-byte lines (`"00: 00\n"`),
/// returning 56 bytes (`00..07`) into Rust's initial small buffer; `std::fs` treats a short read
/// on `S_IFREG` (`st_size = 0`) as EOF and stops before ever reaching `0x12`/`0x13`!
fn read_debugfs_all(path: &std::path::Path) -> Option<String> {
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut out = Vec::with_capacity(512);
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
            if out.len() > 65_536 {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            unsafe {
                libc::close(fd);
            }
            return None;
        }
    }
    unsafe {
        libc::close(fd);
    }
    String::from_utf8(out).ok()
}

fn parse_ktz_pwm_zero(regs_txt: &str) -> bool {
    let (mut r12, mut r13) = (None, None);
    for line in regs_txt.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if let (Ok(reg), Ok(val)) = (
                u32::from_str_radix(k.trim(), 16),
                u32::from_str_radix(v.trim(), 16),
            ) {
                if reg == 0x12 {
                    r12 = Some(val);
                } else if reg == 0x13 {
                    r13 = Some(val);
                }
            }
        }
    }
    matches!((r12, r13), (Some(0), Some(0)))
}

fn panel_pwm_missing() -> bool {
    if !is_panel_on() {
        return false;
    }
    let bl_power = fs::read_to_string(format!("{BL_DIR}/bl_power")).unwrap_or_default();
    if bl_power.trim() != "0" {
        return false;
    }
    let bright: i32 = fs::read_to_string(format!("{BL_DIR}/brightness"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if bright <= 0 {
        return false;
    }
    let regs_path = ktz_regmap_registers_path();
    let Some(regs_txt) = read_debugfs_all(&regs_path) else {
        return false;
    };
    parse_ktz_pwm_zero(&regs_txt)
}

fn fix_dark_boot() {
    let deadline = boottime() + 90.0;
    while boottime() < deadline {
        if find_niri_socket().is_some() {
            if panel_pwm_missing() {
                std::thread::sleep(Duration::from_secs(2));
                if panel_pwm_missing() {
                    eprintln!("tb520fu-daemon[pwrkey]: dark boot detected (PWM2DIG=0) -> cycling panel");
                    set_screen_blank(true);
                    std::thread::sleep(Duration::from_millis(1500));
                    set_screen_blank(false);
                    return;
                }
            } else if is_panel_on() {
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn lock_and_suspend() {
    eprintln!("tb520fu-daemon[pwrkey]: long press -> lock session (suspend disabled)");
    if let Some(uid) = active_seat0_uid() {
        let uid_s = uid.to_string();
        let _ = Command::new("/usr/bin/pkill")
            .args(["-USR1", "-u", &uid_s, "-x", "tb520fu-shell"])
            .status();
    }
    let _ = Command::new("/usr/bin/loginctl").arg("lock-sessions").status();
}

pub fn spawn_power_key_thread(shutdown: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    spawn_power_key_thread_supervised(shutdown, -1, -1)
}

pub fn spawn_power_key_thread_supervised(
    shutdown: Arc<AtomicBool>,
    shutdown_efd: i32,
    resume_efd: i32,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tb520fu-pwrkey".into())
        .spawn(move || {
            if boottime() < 300.0 {
                std::thread::Builder::new()
                    .name("tb520fu-darkboot".into())
                    .spawn(fix_dark_boot)
                    .ok();
            }

            let mut dev_path = loop {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(p) = find_pwrkey_dev() {
                    break p;
                }
                std::thread::sleep(Duration::from_secs(2));
            };

            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd >= 0 {
                if let Ok(cdir) = std::ffi::CString::new("/dev/input") {
                    unsafe {
                        libc::inotify_add_watch(
                            inotify_fd,
                            cdir.as_ptr(),
                            libc::IN_CREATE | libc::IN_DELETE | libc::IN_ATTRIB,
                        );
                    }
                }
            }

            let open_grab = |p: &PathBuf| -> i32 {
                let Ok(cpath) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
                    return -1;
                };
                let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
                if fd >= 0 {
                    let rc = unsafe { libc::ioctl(fd, EVIOCGRAB as _, 1 as libc::c_int) };
                    if rc == 0 {
                        eprintln!("tb520fu-safetyd[pwrkey]: grabbed {}", p.display());
                    } else {
                        eprintln!("tb520fu-safetyd[pwrkey]: opened {} (EVIOCGRAB busy)", p.display());
                    }
                }
                fd
            };

            let mut fd = open_grab(&dev_path);
            let mut lid_fd: i32 = find_lid_dev().map(|p| open_lid_readonly(&p)).unwrap_or(-1);
            let mut press_t: Option<f64> = None;
            let mut long_fired = false;
            let mut last_slept = slept_sec();
            let mut last_phys_wake = read_physical_wakeup_counts_in(Path::new("/sys/class/wakeup"));
            let mut ignore_until = 0.0_f64;
            let mut inotify_buf = [0u8; 1024];

            let check_resume = |last_slept: &mut f64,
                                last_phys_wake: &mut u64,
                                ignore_until: &mut f64,
                                press_t: &mut Option<f64>,
                                long_fired: &mut bool,
                                lid_fd: &mut i32,
                                has_input_ev: bool| {
                let s = slept_sec();
                let cur_phys_wake = read_physical_wakeup_counts_in(Path::new("/sys/class/wakeup"));
                if (s - *last_slept).is_finite() && s - *last_slept > RESUME_GAP_S {
                    *ignore_until = boottime() + RESUME_DEBOUNCE_S;
                    *press_t = None;
                    *long_fired = false;
                    let lid_closed = is_lid_closed(lid_fd);
                    if should_wake_panel_on_resume(
                        lid_closed,
                        *last_phys_wake,
                        cur_phys_wake,
                        has_input_ev,
                    ) {
                        eprintln!(
                            "tb520fu-safetyd[pwrkey]: physical resume detected (slept {:.1}s, wake_cnt {}->{}) -> wake panel",
                            s - *last_slept,
                            *last_phys_wake,
                            cur_phys_wake
                        );
                        set_screen_blank(false);
                    } else {
                        eprintln!(
                            "tb520fu-safetyd[pwrkey]: dark resume (slept {:.1}s, lid_closed={lid_closed}, wake_cnt={cur_phys_wake}) -> keep panel blank",
                            s - *last_slept
                        );
                        if is_panel_on() {
                            set_screen_blank(true);
                        }
                    }
                }
                *last_slept = s;
                *last_phys_wake = cur_phys_wake;
            };

            let ev_sz = std::mem::size_of::<InputEvent>();
            let mut ev_buf = [InputEvent::default(); 32];

            while !shutdown.load(Ordering::Relaxed) {
                if fd < 0 {
                    std::thread::sleep(Duration::from_millis(800));
                    if let Some(p) = find_pwrkey_dev() {
                        dev_path = p;
                    }
                    fd = open_grab(&dev_path);
                    continue;
                }

                check_resume(
                    &mut last_slept,
                    &mut last_phys_wake,
                    &mut ignore_until,
                    &mut press_t,
                    &mut long_fired,
                    &mut lid_fd,
                    false,
                );
                let now = boottime();
                if let Some(t0) = press_t {
                    if !long_fired && (now - t0) * 1000.0 >= LONG_PRESS_MS {
                        long_fired = true;
                        lock_and_suspend();
                        check_resume(
                            &mut last_slept,
                            &mut last_phys_wake,
                            &mut ignore_until,
                            &mut press_t,
                            &mut long_fired,
                            &mut lid_fd,
                            false,
                        );
                        press_t = None;
                        ignore_until = boottime() + RESUME_DEBOUNCE_S;
                    }
                }

                // Pure blocking poll (-1) when idle with inotify + shutdown_efd armed -> 0.0 Hz wakeups!
                let timeout_ms: i32 = if press_t.is_some() && !long_fired {
                    40
                } else if shutdown_efd >= 0 && inotify_fd >= 0 {
                    -1
                } else {
                    2500
                };
                let mut pfds = [
                    libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: lid_fd,
                        events: if lid_fd >= 0 { libc::POLLIN } else { 0 },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: shutdown_efd,
                        events: if shutdown_efd >= 0 { libc::POLLIN } else { 0 },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: resume_efd,
                        events: if resume_efd >= 0 { libc::POLLIN } else { 0 },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: inotify_fd,
                        events: if inotify_fd >= 0 { libc::POLLIN } else { 0 },
                        revents: 0,
                    },
                ];
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if rc <= 0 {
                    continue;
                }
                if resume_efd >= 0 && (pfds[3].revents & libc::POLLIN) != 0 {
                    let mut val: u64 = 0;
                    unsafe {
                        let _ = libc::read(resume_efd, &mut val as *mut u64 as *mut libc::c_void, 8);
                    }
                }
                if inotify_fd >= 0 && (pfds[4].revents & libc::POLLIN) != 0 {
                    loop {
                        let n = unsafe {
                            libc::read(
                                inotify_fd,
                                inotify_buf.as_mut_ptr() as *mut libc::c_void,
                                inotify_buf.len(),
                            )
                        };
                        if n <= 0 {
                            break;
                        }
                    }
                    if lid_fd < 0 {
                        std::thread::sleep(Duration::from_millis(120));
                        if let Some(p) = find_lid_dev() {
                            lid_fd = open_lid_readonly(&p);
                        }
                    }
                }
                let has_input_ev = (pfds[0].revents & libc::POLLIN) != 0
                    || (lid_fd >= 0 && (pfds[1].revents & libc::POLLIN) != 0);
                check_resume(
                    &mut last_slept,
                    &mut last_phys_wake,
                    &mut ignore_until,
                    &mut press_t,
                    &mut long_fired,
                    &mut lid_fd,
                    has_input_ev,
                );

                // 1. Handle Pogo folio lid switch (`SW_LID`: 1 = closed -> blank, 0 = opened -> wake)
                if lid_fd >= 0
                    && (pfds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0
                {
                    let n_lid = unsafe {
                        libc::read(
                            lid_fd,
                            ev_buf.as_mut_ptr() as *mut libc::c_void,
                            ev_sz * ev_buf.len(),
                        )
                    };
                    if n_lid <= 0 {
                        unsafe {
                            libc::close(lid_fd);
                        }
                        lid_fd = -1;
                    } else {
                        let cnt = (n_lid as usize) / ev_sz;
                        for ev in &ev_buf[..cnt] {
                            if ev.type_ == EV_SW && ev.code == SW_LID {
                                let closed = ev.value != 0;
                                eprintln!(
                                    "tb520fu-safetyd[pwrkey]: lid {} -> blank={closed}",
                                    if closed { "closed" } else { "opened" }
                                );
                                set_screen_blank(closed);
                            }
                        }
                    }
                }

                if (pfds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) == 0 {
                    continue;
                }

                let n = unsafe {
                    libc::read(
                        fd,
                        ev_buf.as_mut_ptr() as *mut libc::c_void,
                        ev_sz * ev_buf.len(),
                    )
                };
                if n <= 0 {
                    unsafe {
                        libc::close(fd);
                    }
                    fd = -1;
                    continue;
                }

                let count = (n as usize) / ev_sz;
                for ev in &ev_buf[..count] {
                    if ev.type_ != EV_KEY || ev.code != KEY_POWER {
                        continue;
                    }
                    let t = boottime();
                    if t < ignore_until {
                        if ev.value == 0 {
                            press_t = None;
                            long_fired = false;
                        }
                        continue;
                    }
                    if ev.value == 1 {
                        press_t = Some(t);
                        long_fired = false;
                    } else if ev.value == 0 {
                        if let Some(t0) = press_t {
                            if !long_fired {
                                let held_ms = (t - t0).max(0.0) * 1000.0;
                                if held_ms >= LONG_PRESS_MS {
                                    lock_and_suspend();
                                    ignore_until = boottime() + RESUME_DEBOUNCE_S;
                                } else {
                                    let blank = is_panel_on();
                                    eprintln!(
                                        "tb520fu-safetyd[pwrkey]: short press ({held_ms:.0}ms) -> blank={blank}"
                                    );
                                    set_screen_blank(blank);
                                }
                            }
                        }
                        press_t = None;
                        long_fired = false;
                    }
                }
            }

            if inotify_fd >= 0 {
                unsafe {
                    libc::close(inotify_fd);
                }
            }
            if lid_fd >= 0 {
                unsafe {
                    libc::close(lid_fd);
                }
            }
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ktz_pwm_zero_rejects_truncated_debugfs_and_detects_real_dark_boot() {
        // Short-read truncated debugfs (`00..07`) must NEVER falsely trigger dark-boot cycling!
        let truncated = "00: 00\n01: 01\n02: bb\n03: 7d\n04: 07\n05: 55\n06: 22\n07: 00\n";
        assert!(!parse_ktz_pwm_zero(truncated));

        // Healthy lit panel (`PWM2DIG` = `0x07bb`)
        let lit = "00: 00\n08: 1f\n12: 03\n13: bb\n15: 9d\n";
        assert!(!parse_ktz_pwm_zero(lit));

        // Genuine dark-boot (`0x12 == 0` AND `0x13 == 0`)
        let dark = "00: 00\n08: 1f\n12: 00\n13: 00\n15: 9d\n";
        assert!(parse_ktz_pwm_zero(dark));
    }

    #[test]
    fn g31_parse_ktz_pwm_zero_handles_single_byte_nonzero_and_malformed_lines() {
        assert!(!parse_ktz_pwm_zero("12: 00\n13: 01\n"));
        assert!(!parse_ktz_pwm_zero("12: 02\n13: 00\n"));
        assert!(!parse_ktz_pwm_zero("12: zz\n13: 00\n"));
        assert!(parse_ktz_pwm_zero("garbage\n0012 : 00 \n 13 : 0000 \n"));
    }

    #[test]
    fn g31_read_debugfs_all_reassembles_multi_chunk_reads() {
        let p = std::env::temp_dir().join(format!("tb520fu-g31-regs-{}", std::process::id()));
        let body = "00: 01\n".repeat(900) + "12: 00\n13: 00\n";
        fs::write(&p, &body).unwrap();
        let got = read_debugfs_all(&p).unwrap();
        assert_eq!(got.len(), body.len());
        assert!(parse_ktz_pwm_zero(&got));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn g31_is_live_unix_socket_distinguishes_bound_from_stale() {
        let sock = std::env::temp_dir().join(format!("tb520fu-g31-live-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        assert!(!is_live_unix_socket(&sock));
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(is_live_unix_socket(&sock));
        drop(listener);
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn g31_set_niri_monitors_writes_power_off_and_on_ipc_frames() {
        use std::io::Read;
        let sock = std::env::temp_dir().join(format!("tb520fu-g31-niri-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();

        assert!(set_niri_monitors(true, &sock));
        let (mut s1, _) = listener.accept().unwrap();
        let mut b1 = String::new();
        s1.read_to_string(&mut b1).unwrap();
        assert_eq!(b1, "{\"Action\":{\"PowerOffMonitors\":{}}}\n");

        assert!(set_niri_monitors(false, &sock));
        let (mut s2, _) = listener.accept().unwrap();
        let mut b2 = String::new();
        s2.read_to_string(&mut b2).unwrap();
        assert_eq!(b2, "{\"Action\":{\"PowerOnMonitors\":{}}}\n");
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn v2_dark_resume_physical_wakeup_filter_blocks_28m_battmgr_and_rtc_wakeups() {
        let dir = std::env::temp_dir().join(format!("tb520fu-v2-wake-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (sub, name, wc, ec) in [
            ("wakeup10", "c400000.spmi:pmic@0:rtc@6100", "4", "12"),
            ("wakeup11", "alarmtimer.0.auto", "9", "9"),
            ("wakeup14", "qcom-battmgr-bat", "31", "180"),
            ("wakeup7", "mhi0", "2", "5"),
            ("wakeup12", "c400000.spmi:pmic@0:pon@1300:pwrkey", "3", "6"),
            ("wakeup13", "serial1-0", "1", "2"),
        ] {
            let p = dir.join(sub);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("name"), format!("{name}\n")).unwrap();
            fs::write(p.join("wakeup_count"), format!("{wc}\n")).unwrap();
            fs::write(p.join("event_count"), format!("{ec}\n")).unwrap();
        }

        let c0 = read_physical_wakeup_counts_in(&dir);
        assert_eq!(c0, (3 + 6) + (1 + 2));

        // 28-minute ADSP battery fuel-gauge / RTC Dark Resume increments ONLY background sources:
        fs::write(dir.join("wakeup14/wakeup_count"), "32\n").unwrap();
        fs::write(dir.join("wakeup14/event_count"), "181\n").unwrap();
        fs::write(dir.join("wakeup10/wakeup_count"), "5\n").unwrap();
        let c_dark = read_physical_wakeup_counts_in(&dir);
        assert_eq!(c_dark, c0);
        assert!(!should_wake_panel_on_resume(false, c0, c_dark, false));

        // Physical Power key press increments wakeup12 -> open lid wakes panel, closed lid stays blank!
        fs::write(dir.join("wakeup12/wakeup_count"), "4\n").unwrap();
        let c_pwr = read_physical_wakeup_counts_in(&dir);
        assert!(c_pwr > c0);
        assert!(should_wake_panel_on_resume(false, c0, c_pwr, false));
        assert!(!should_wake_panel_on_resume(true, c0, c_pwr, true));

        let _ = fs::remove_dir_all(&dir);
    }
}
