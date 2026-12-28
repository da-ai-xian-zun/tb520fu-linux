// SPDX-License-Identifier: MIT
//! Event-driven physical 2-in-1 posture Single Source of Truth.
//!
//! Replaces 500 ms `sleep` polling with kernel event multiplexing (`poll(2)` with infinite timeout)
//! across:
//! 1. Kernel `0012` sysfs truth `/sys/bus/serial/devices/serial1-0/{posture,lid_closed,tablet_mode}`.
//! 2. `inotify` on `/dev/input/by-path` for magnetic Pogo keyboard hot-attach / detach
//!    (`platform-888000.serial-event-kbd`).
//! 3. Live `evdev` switch stream on `platform-888000.serial-event` (`EV_SW`: `SW_LID`, `SW_TABLET_MODE`).
//! 4. `AF_NETLINK` (`NETLINK_KOBJECT_UEVENT`, group 1) for driver/uevent state transitions.
//!
//! Also hosts the pure functional OSK layout derivation `derive_osk_layout(posture, orientation,
//! intent, session_override)` (retaining `Side` 5-column ergonomic mode + in-session temporary
//! overrides while eliminating persisted `mode`/`auto_popup` config drift).

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

pub const KBD_BY_PATH_DIR: &str = "/dev/input/by-path";
pub const KBD_DEV_PATH: &str = "/dev/input/by-path/platform-888000.serial-event-kbd";
pub const LID_DEV_PATH: &str = "/dev/input/by-path/platform-888000.serial-event";
pub const SERIAL_KB_SYSFS_DIR: &str = "/sys/bus/serial/devices/serial1-0";

/// `EVIOCGSW(8)` = `_IOC(_IOC_READ, 'E', 0x1b, 8)` on 64-bit Linux (`aarch64` / `x86_64`).
const EVIOCGSW_8: libc::c_ulong = 0x8008_451b;
const SW_LID_BIT: u64 = 1 << 0;
const SW_TABLET_MODE_BIT: u64 = 1 << 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PhysicalPosture {
    /// Magnetic Pogo keyboard attached and open in laptop typing posture.
    LaptopDocked = 0,
    /// Magnetic Pogo keyboard attached and folded 360° behind the tablet (`posture=1` / `tablet_mode=1`).
    FoldedTablet = 1,
    /// Magnetic Pogo keyboard physically detached (pure tablet mode).
    DetachedTablet = 2,
    /// Magnetic Pogo keyboard closed against the panel (`lid_closed=1`).
    LidClosed = 3,
}

impl PhysicalPosture {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::LaptopDocked,
            1 => Self::FoldedTablet,
            3 => Self::LidClosed,
            _ => Self::DetachedTablet,
        }
    }

    /// True when no usable physical keyboard is available (`DetachedTablet` or `FoldedTablet`).
    pub fn is_touch_primary(self) -> bool {
        matches!(self, Self::DetachedTablet | Self::FoldedTablet)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScreenOrientation {
    Landscape,
    Portrait,
}

impl ScreenOrientation {
    pub fn from_dimensions(width_px: u32, height_px: u32) -> Self {
        if height_px > width_px {
            Self::Portrait
        } else {
            Self::Landscape
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OskInputIntent {
    /// No text focus and no manual request.
    Hidden,
    /// Focused IME / `zwp_text_input_v3` / `Fcitx5` input context requests text entry.
    TextFocus,
    /// User explicitly tapped the topbar/CC virtual keyboard button or bottom bar.
    ExplicitToggle,
    /// Modal password entry (lockscreen / greeter / Wi-Fi secret prompt) on touch screen.
    AuthPrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivedOskLayout {
    Dock,
    Split,
    Float,
    Side,
}

impl DerivedOskLayout {
    pub fn as_id(self) -> &'static str {
        match self {
            Self::Dock => "dock",
            Self::Split => "split",
            Self::Float => "float",
            Self::Side => "side",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dock" => Some(Self::Dock),
            "split" => Some(Self::Split),
            "float" => Some(Self::Float),
            "side" => Some(Self::Side),
            _ => None,
        }
    }
}

/// Pure function `layout(posture, orientation, input_intent, session_override)`:
/// - Suppresses automatic popup when `LaptopDocked` (usable physical keyboard attached & open)
///   unless the user explicitly toggled the OSK or set a temporary session layout override.
/// - Never pops up while `LidClosed` or `OskInputIntent::Hidden`.
/// - Preserves `DerivedOskLayout::Side` (5-column vertical right-edge layout) and `Split`/`Float`
///   via temporary in-session override without persisting fragile `mode`/`auto_popup` flags to disk.
pub fn derive_osk_layout(
    posture: PhysicalPosture,
    orientation: ScreenOrientation,
    intent: OskInputIntent,
    session_override: Option<DerivedOskLayout>,
) -> Option<DerivedOskLayout> {
    if posture == PhysicalPosture::LidClosed {
        return None;
    }
    match intent {
        OskInputIntent::Hidden => None,
        OskInputIntent::TextFocus => {
            if !posture.is_touch_primary() && session_override.is_none() {
                return None;
            }
            Some(resolve_base_or_override(orientation, session_override))
        }
        OskInputIntent::ExplicitToggle | OskInputIntent::AuthPrompt => {
            // Auth prompts always use full bottom Dock unless user explicitly picked Split/Float
            if intent == OskInputIntent::AuthPrompt && session_override == Some(DerivedOskLayout::Side)
            {
                return Some(DerivedOskLayout::Dock);
            }
            Some(resolve_base_or_override(orientation, session_override))
        }
    }
}

fn resolve_base_or_override(
    orientation: ScreenOrientation,
    session_override: Option<DerivedOskLayout>,
) -> DerivedOskLayout {
    if let Some(ov) = session_override {
        return ov;
    }
    match orientation {
        ScreenOrientation::Portrait => DerivedOskLayout::Dock,
        ScreenOrientation::Landscape => DerivedOskLayout::Dock,
    }
}

fn read_sysfs_flag(base: &Path, attr: &str) -> Option<bool> {
    let raw = fs::read_to_string(base.join(attr)).ok()?;
    match raw.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn read_evdev_switches(lid_dev: &Path) -> Option<(bool, bool)> {
    let file = fs::File::open(lid_dev).ok()?;
    let mut sw = [0u64; 1];
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGSW_8, sw.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let lid_closed = (sw[0] & SW_LID_BIT) != 0;
    let tablet_mode = (sw[0] & SW_TABLET_MODE_BIT) != 0;
    Some((lid_closed, tablet_mode))
}

/// Pure classifier given `(kbd_present, sysfs_folded, sysfs_lid_closed, sysfs_tablet_mode)`.
pub fn classify_posture_flags(
    kbd_present: bool,
    folded: bool,
    lid_closed: bool,
    tablet_mode: bool,
) -> PhysicalPosture {
    if !kbd_present {
        PhysicalPosture::DetachedTablet
    } else if lid_closed {
        PhysicalPosture::LidClosed
    } else if folded || tablet_mode {
        PhysicalPosture::FoldedTablet
    } else {
        PhysicalPosture::LaptopDocked
    }
}

/// Read current hardware posture directly from kernel `serial1-0` sysfs + `by-path` presence.
pub fn probe_physical_posture() -> PhysicalPosture {
    let kbd_present = Path::new(KBD_DEV_PATH).exists();
    if !kbd_present {
        return PhysicalPosture::DetachedTablet;
    }
    let sysfs = Path::new(SERIAL_KB_SYSFS_DIR);
    let sys_folded = read_sysfs_flag(sysfs, "posture");
    let sys_lid = read_sysfs_flag(sysfs, "lid_closed");
    let sys_tab = read_sysfs_flag(sysfs, "tablet_mode");

    let (lid_closed, tablet_mode) = match (sys_lid, sys_tab) {
        (Some(l), Some(t)) => (l, t),
        _ => read_evdev_switches(Path::new(LID_DEV_PATH)).unwrap_or((false, false)),
    };
    let folded = sys_folded.unwrap_or(tablet_mode);
    classify_posture_flags(kbd_present, folded, lid_closed, tablet_mode)
}

/// Lock-free shared posture state updated by the event-driven kernel watcher.
#[derive(Clone)]
pub struct SharedPosture {
    pub kbd_present: Arc<AtomicBool>,
    pub tablet_mode: Arc<AtomicBool>,
    pub lid_closed: Arc<AtomicBool>,
    posture_code: Arc<AtomicU8>,
}

impl Default for SharedPosture {
    fn default() -> Self {
        let s = Self {
            kbd_present: Arc::new(AtomicBool::new(false)),
            tablet_mode: Arc::new(AtomicBool::new(true)),
            lid_closed: Arc::new(AtomicBool::new(false)),
            posture_code: Arc::new(AtomicU8::new(PhysicalPosture::DetachedTablet as u8)),
        };
        s.refresh();
        s
    }
}

impl SharedPosture {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn posture(&self) -> PhysicalPosture {
        PhysicalPosture::from_u8(self.posture_code.load(Ordering::Relaxed))
    }

    pub fn should_prime_osk(&self) -> bool {
        self.posture().is_touch_primary()
    }

    pub fn refresh(&self) -> PhysicalPosture {
        let p = probe_physical_posture();
        let present = p != PhysicalPosture::DetachedTablet;
        let lid = p == PhysicalPosture::LidClosed;
        let tab = p.is_touch_primary();
        self.kbd_present.store(present, Ordering::Relaxed);
        self.lid_closed.store(lid, Ordering::Relaxed);
        self.tablet_mode.store(tab, Ordering::Relaxed);
        self.posture_code.store(p as u8, Ordering::Relaxed);
        p
    }
}

fn open_uevent_netlink_fd() -> i32 {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return -1;
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0;
    addr.nl_groups = 1; // UDEV_MONITOR_KERNEL
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        unsafe { libc::close(fd) };
        return -1;
    }
    fd
}

fn open_by_path_inotify_fd() -> i32 {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return -1;
    }
    let target = if Path::new(KBD_BY_PATH_DIR).exists() {
        KBD_BY_PATH_DIR
    } else {
        "/dev/input"
    };
    if let Ok(c_path) = std::ffi::CString::new(target) {
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM;
        let wd = unsafe { libc::inotify_add_watch(fd, c_path.as_ptr(), mask) };
        if wd < 0 {
            unsafe { libc::close(fd) };
            return -1;
        }
    }
    fd
}

fn open_lid_evdev_fd() -> i32 {
    let Ok(c_path) = std::ffi::CString::new(LID_DEV_PATH) else {
        return -1;
    };
    unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) }
}

fn drain_fd(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 2048];
    let mut got_eof_or_err = false;
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            continue;
        }
        if n == 0 {
            got_eof_or_err = true;
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EAGAIN) || err.raw_os_error() == Some(libc::EINTR) {
            break;
        }
        got_eof_or_err = true;
        break;
    }
    got_eof_or_err
}

/// Spawn an event-driven (`poll(2)`, zero periodic timer wakeups) posture watcher thread.
/// Calls `on_change(prev, next)` strictly when `PhysicalPosture` transitions.
pub fn spawn_posture_watcher<F>(state: SharedPosture, mut on_change: F)
where
    F: FnMut(PhysicalPosture, PhysicalPosture) + Send + 'static,
{
    let _ = std::thread::Builder::new()
        .name("tb520fu-posture".into())
        .spawn(move || {
            let nl_fd = open_uevent_netlink_fd();
            let mut ino_fd = open_by_path_inotify_fd();
            let mut lid_fd = open_lid_evdev_fd();

            if nl_fd < 0 && ino_fd < 0 && lid_fd < 0 {
                // Non-Linux / container fallback without input/netlink namespaces: exit quietly.
                return;
            }

            let mut prev = state.refresh();
            loop {
                if lid_fd < 0 && Path::new(LID_DEV_PATH).exists() {
                    lid_fd = open_lid_evdev_fd();
                }
                if ino_fd < 0 {
                    ino_fd = open_by_path_inotify_fd();
                }

                let mut pfds = [
                    libc::pollfd {
                        fd: nl_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: ino_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: lid_fd,
                        events: libc::POLLIN | libc::POLLERR | libc::POLLHUP,
                        revents: 0,
                    },
                ];

                // Block indefinitely (`-1`) until the kernel delivers a real switch/hotplug event.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    break;
                }

                if pfds[0].revents != 0 {
                    let _ = drain_fd(nl_fd);
                }
                if pfds[1].revents != 0 && drain_fd(ino_fd) {
                    unsafe { libc::close(ino_fd) };
                    ino_fd = -1;
                }
                if pfds[2].revents != 0 {
                    let closed =
                        (pfds[2].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                            || drain_fd(lid_fd);
                    if closed && lid_fd >= 0 {
                        unsafe { libc::close(lid_fd) };
                        lid_fd = -1;
                    }
                }

                let next = state.refresh();
                if next != prev {
                    on_change(prev, next);
                    prev = next;
                }
            }

            for fd in [nl_fd, ino_fd, lid_fd] {
                if fd >= 0 {
                    unsafe { libc::close(fd) };
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_posture_flags_covers_all_four_hardware_states() {
        assert_eq!(
            classify_posture_flags(false, false, false, false),
            PhysicalPosture::DetachedTablet
        );
        assert_eq!(
            classify_posture_flags(true, false, false, false),
            PhysicalPosture::LaptopDocked
        );
        assert_eq!(
            classify_posture_flags(true, true, false, true),
            PhysicalPosture::FoldedTablet
        );
        assert_eq!(
            classify_posture_flags(true, false, true, false),
            PhysicalPosture::LidClosed
        );
    }

    #[test]
    fn pure_derive_osk_layout_respects_posture_intent_and_side_override() {
        // 1. LaptopDocked with physical keyboard suppresses automatic TextFocus popup
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::LaptopDocked,
                ScreenOrientation::Landscape,
                OskInputIntent::TextFocus,
                None
            ),
            None
        );
        // ...unless user explicitly toggled OSK or chose a session override (e.g. Side)
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::LaptopDocked,
                ScreenOrientation::Landscape,
                OskInputIntent::ExplicitToggle,
                None
            ),
            Some(DerivedOskLayout::Dock)
        );
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::DetachedTablet,
                ScreenOrientation::Landscape,
                OskInputIntent::TextFocus,
                Some(DerivedOskLayout::Side)
            ),
            Some(DerivedOskLayout::Side)
        );
        // 2. FoldedTablet / DetachedTablet auto-pops on TextFocus
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::FoldedTablet,
                ScreenOrientation::Portrait,
                OskInputIntent::TextFocus,
                None
            ),
            Some(DerivedOskLayout::Dock)
        );
        // 3. LidClosed never pops OSK
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::LidClosed,
                ScreenOrientation::Landscape,
                OskInputIntent::ExplicitToggle,
                Some(DerivedOskLayout::Side)
            ),
            None
        );
        // 4. AuthPrompt falls back from Side to full Dock so password entry is centered
        assert_eq!(
            derive_osk_layout(
                PhysicalPosture::DetachedTablet,
                ScreenOrientation::Landscape,
                OskInputIntent::AuthPrompt,
                Some(DerivedOskLayout::Side)
            ),
            Some(DerivedOskLayout::Dock)
        );
    }
}
