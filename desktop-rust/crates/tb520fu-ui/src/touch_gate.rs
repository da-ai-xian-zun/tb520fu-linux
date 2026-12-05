// SPDX-License-Identifier: MIT
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const MAGIC: u64 = 0x5442_3532_3047_4154; // "TB520GAT"

pub const FLAG_IS_TAP: u64 = 1 << 0;
pub const FLAG_ON_LAYER: u64 = 1 << 1;
pub const CARET_FLAG_VALID: u64 = 1 << 0;

/// Lock-free 64-byte shared memory gate between `niri` (writer) and `tb520fu-shell` (reader).
///
/// Lives at `/run/user/$UID/tb520fu-touch-gate`.
/// Prevents false virtual keyboard popups on drags/gestures/hw-keys, enables pen-tap OSK trigger,
/// and publishes the live output-relative logical `zwp_text_input_v3` caret rectangle at 120 Hz
/// so the OriginOS frosted-glass Pinyin candidate bar follows the text cursor smoothly.
#[repr(C, align(64))]
pub struct TouchGateRaw {
    pub magic: AtomicU64,
    /// Monotonic nanoseconds when the latest touch/stylus sequence began.
    pub down_ns: AtomicU64,
    /// Monotonic nanoseconds when the latest touch/stylus sequence lifted (`< down_ns` while down).
    pub up_ns: AtomicU64,
    /// Bit 0: `is_tap` (single finger/stylus, moved < 14 logical px, duration < 550 ms).
    /// Bit 1: `on_layer` (touch/stylus started on a layer-shell surface rather than an app window).
    /// Bits 8..16: `max_fingers` seen during the sequence.
    pub flags: AtomicU64,
    /// Monotonic nanoseconds of the latest physical (libinput) keyboard press.
    pub last_hw_key_ns: AtomicU64,
    /// Monotonic nanoseconds of the latest Niri heartbeat (so reader knows gate is live).
    pub heartbeat_ns: AtomicU64,
    /// Packed output-relative logical IME caret rect: x(i16) | y(i16)<<16 | w(u16)<<32 | h(u16)<<48.
    pub ime_caret_xywh: AtomicU64,
    /// `(seq << 8) | flags` (bit 0 = `CARET_FLAG_VALID`).
    pub ime_caret_meta: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImeCaretRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub seq: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct TouchGateSnapshot {
    pub alive: bool,
    pub down_ns: u64,
    pub up_ns: u64,
    pub is_tap: bool,
    pub on_layer: bool,
    pub max_fingers: u8,
    pub last_hw_key_ns: u64,
    pub now_ns: u64,
    pub ime_caret: Option<ImeCaretRect>,
}

impl TouchGateSnapshot {
    /// True when a finger is currently touching the screen (wait for lift before deciding).
    pub fn finger_down(&self) -> bool {
        self.alive && self.down_ns > self.up_ns && self.now_ns.saturating_sub(self.down_ns) < 3_000_000_000
    }

    /// Verdict on whether an automatic `ShowVirtualKeyboard` from `fcitx5` should pop up the OSK.
    pub fn allow_auto_show(&self) -> GateVerdict {
        if !self.alive {
            // Gate not present (e.g. unpatched compositor): fail open so keyboard still works.
            return GateVerdict::Allow("gate inactive -> fail open");
        }
        if self.finger_down() {
            return GateVerdict::WaitFingerUp;
        }
        // Did a physical keyboard key happen very recently without a subsequent touch?
        if self.last_hw_key_ns > self.up_ns
            && self.now_ns.saturating_sub(self.last_hw_key_ns) < 5_000_000_000
        {
            return GateVerdict::Suppress("physical keyboard active");
        }
        // Require a recent tap on an app window within the last 750 ms.
        if self.up_ns == 0 || self.now_ns.saturating_sub(self.up_ns) > 750_000_000 {
            return GateVerdict::Suppress("no recent touch behind focus-in");
        }
        if !self.is_tap {
            return GateVerdict::Suppress("touch was a drag/hold/gesture, not a tap");
        }
        if self.on_layer {
            return GateVerdict::Suppress("tap was on a shell/layer surface");
        }
        GateVerdict::Allow("confirmed single-finger tap on app window")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    Allow(&'static str),
    Suppress(&'static str),
    WaitFingerUp,
}

pub struct TouchGateShm {
    ptr: NonNull<TouchGateRaw>,
}

unsafe impl Send for TouchGateShm {}
unsafe impl Sync for TouchGateShm {}

impl TouchGateShm {
    pub fn default_path() -> PathBuf {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            PathBuf::from(dir).join("tb520fu-touch-gate")
        } else {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/run/user/{uid}/tb520fu-touch-gate"))
        }
    }

    pub fn open_or_create(path: Option<PathBuf>) -> std::io::Result<Self> {
        let p = path.unwrap_or_else(Self::default_path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(p)?;
        let need_len = std::mem::size_of::<TouchGateRaw>() as u64;
        // Only grow when smaller than TouchGateRaw; never shrink/truncate an already-mapped file
        // (avoids SIGBUS on concurrent readers/writers).
        if file.metadata()?.len() < need_len {
            file.set_len(need_len)?;
        }
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                std::mem::size_of::<TouchGateRaw>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw as *mut TouchGateRaw).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "mmap returned null pointer")
        })?;
        Ok(Self { ptr })
    }

    #[inline]
    fn raw(&self) -> &TouchGateRaw {
        unsafe { self.ptr.as_ref() }
    }

    pub fn monotonic_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
    }

    pub fn record_touch_down(&self, on_layer: bool, fingers: u8) {
        let now = Self::monotonic_ns();
        let r = self.raw();
        let mut flags = FLAG_IS_TAP | ((fingers as u64) << 8);
        if on_layer {
            flags |= FLAG_ON_LAYER;
        }
        r.flags.store(flags, Ordering::Relaxed);
        r.down_ns.store(now, Ordering::Release);
        r.heartbeat_ns.store(now, Ordering::Release);
        r.magic.store(MAGIC, Ordering::Release);
    }

    pub fn record_touch_not_tap(&self, fingers: u8) {
        let now = Self::monotonic_ns();
        let r = self.raw();
        let prev = r.flags.load(Ordering::Relaxed);
        let max_f = ((prev >> 8) as u8).max(fingers);
        let next = (prev & !FLAG_IS_TAP & !(0xFF << 8)) | ((max_f as u64) << 8);
        r.flags.store(next, Ordering::Release);
        r.heartbeat_ns.store(now, Ordering::Release);
    }

    pub fn record_touch_up(&self, max_duration: Duration) {
        let now = Self::monotonic_ns();
        let r = self.raw();
        let down = r.down_ns.load(Ordering::Acquire);
        if now.saturating_sub(down) > max_duration.as_nanos() as u64 {
            let prev = r.flags.load(Ordering::Relaxed);
            r.flags.store(prev & !FLAG_IS_TAP, Ordering::Release);
        }
        r.up_ns.store(now, Ordering::Release);
        r.heartbeat_ns.store(now, Ordering::Release);
        r.magic.store(MAGIC, Ordering::Release);
    }

    pub fn record_hw_key(&self) {
        let now = Self::monotonic_ns();
        let r = self.raw();
        r.last_hw_key_ns.store(now, Ordering::Release);
        r.heartbeat_ns.store(now, Ordering::Release);
        r.magic.store(MAGIC, Ordering::Release);
    }

    pub fn snapshot(&self) -> TouchGateSnapshot {
        let now_ns = Self::monotonic_ns();
        let r = self.raw();
        // Multi-pass consistency check (ABI-compatible with patched Niri's 64-byte TouchGateRaw):
        // retry up to 3 times if `heartbeat_ns` / `down_ns` / `up_ns` changed mid-read.
        let mut magic = 0u64;
        let mut hb = 0u64;
        let mut down_ns = 0u64;
        let mut up_ns = 0u64;
        let mut flags = 0u64;
        let mut last_hw_key_ns = 0u64;
        for _ in 0..3 {
            hb = r.heartbeat_ns.load(Ordering::Acquire);
            magic = r.magic.load(Ordering::Acquire);
            down_ns = r.down_ns.load(Ordering::Acquire);
            up_ns = r.up_ns.load(Ordering::Acquire);
            flags = r.flags.load(Ordering::Acquire);
            last_hw_key_ns = r.last_hw_key_ns.load(Ordering::Acquire);
            let hb2 = r.heartbeat_ns.load(Ordering::Acquire);
            let down2 = r.down_ns.load(Ordering::Acquire);
            let up2 = r.up_ns.load(Ordering::Acquire);
            if hb2 == hb && down2 == down_ns && up2 == up_ns {
                break;
            }
            std::hint::spin_loop();
        }
        // Consider alive once Niri has initialized magic (remains valid across idle periods)
        let alive = magic == MAGIC && hb > 0;
        let meta = r.ime_caret_meta.load(Ordering::Acquire);
        let ime_caret = if alive && (meta & CARET_FLAG_VALID) != 0 {
            let packed = r.ime_caret_xywh.load(Ordering::Relaxed);
            // Re-check meta to guard against torn read across concurrent update
            let meta2 = r.ime_caret_meta.load(Ordering::Acquire);
            let xywh = if meta2 == meta {
                packed
            } else {
                r.ime_caret_xywh.load(Ordering::Relaxed)
            };
            let x = (xywh & 0xFFFF) as u16 as i16 as i32;
            let y = ((xywh >> 16) & 0xFFFF) as u16 as i16 as i32;
            let w = ((xywh >> 32) & 0xFFFF) as u16 as i32;
            let h = ((xywh >> 48) & 0xFFFF) as u16 as i32;
            Some(ImeCaretRect {
                x,
                y,
                w,
                h,
                seq: meta2 >> 8,
            })
        } else {
            None
        };
        TouchGateSnapshot {
            alive,
            down_ns,
            up_ns,
            is_tap: (flags & FLAG_IS_TAP) != 0 && ((flags >> 8) as u8) <= 1,
            on_layer: (flags & FLAG_ON_LAYER) != 0,
            max_fingers: (flags >> 8) as u8,
            last_hw_key_ns,
            now_ns,
            ime_caret,
        }
    }

    /// Write an output-relative logical IME caret rect (used by tests & compositor bridge).
    pub fn record_ime_caret(&self, rect: Option<(i32, i32, i32, i32)>) {
        let r = self.raw();
        let next_seq = (r.ime_caret_meta.load(Ordering::Relaxed) >> 8).wrapping_add(1).max(1);
        match rect {
            Some((x, y, w, h)) => {
                let x16 = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u64;
                let y16 = y.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u64;
                let w16 = w.clamp(0, u16::MAX as i32) as u16 as u64;
                let h16 = h.clamp(0, u16::MAX as i32) as u16 as u64;
                r.ime_caret_xywh
                    .store(x16 | (y16 << 16) | (w16 << 32) | (h16 << 48), Ordering::Relaxed);
                r.ime_caret_meta
                    .store((next_seq << 8) | CARET_FLAG_VALID, Ordering::Release);
            }
            None => {
                r.ime_caret_meta.store(next_seq << 8, Ordering::Release);
            }
        }
        r.heartbeat_ns.store(Self::monotonic_ns(), Ordering::Release);
        r.magic.store(MAGIC, Ordering::Release);
    }
}

impl Drop for TouchGateShm {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(
                self.ptr.as_ptr() as *mut libc::c_void,
                std::mem::size_of::<TouchGateRaw>(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_distinguishes_tap_drag_and_hw_key() {
        let tmp = std::env::temp_dir().join(format!("tb520fu-gate-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let gate = TouchGateShm::open_or_create(Some(tmp.clone())).unwrap();

        // 1. Before initialization -> fail open
        assert!(matches!(gate.snapshot().allow_auto_show(), GateVerdict::Allow(_)));

        // 2. Finger down -> WaitFingerUp
        gate.record_touch_down(false, 1);
        assert_eq!(gate.snapshot().allow_auto_show(), GateVerdict::WaitFingerUp);

        // 3. Clean lift -> Allow
        gate.record_touch_up(Duration::from_millis(500));
        assert!(matches!(gate.snapshot().allow_auto_show(), GateVerdict::Allow(_)));

        // 4. Drag -> Suppress
        gate.record_touch_down(false, 1);
        gate.record_touch_not_tap(1);
        gate.record_touch_up(Duration::from_millis(500));
        assert!(matches!(gate.snapshot().allow_auto_show(), GateVerdict::Suppress(_)));

        // 5. Physical Pogo keyboard press -> Suppress
        gate.record_touch_down(false, 1);
        gate.record_touch_up(Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(2));
        gate.record_hw_key();
        assert!(matches!(gate.snapshot().allow_auto_show(), GateVerdict::Suppress(_)));

        // 6. IME caret rectangle atomic roundtrip (including negative x/y and clear)
        assert_eq!(gate.snapshot().ime_caret, None);
        gate.record_ime_caret(Some((412, 286, 2, 24)));
        let c1 = gate.snapshot().ime_caret.expect("caret should be valid");
        assert_eq!((c1.x, c1.y, c1.w, c1.h), (412, 286, 2, 24));
        assert!(c1.seq >= 1);
        gate.record_ime_caret(Some((-12, 540, 1, 20)));
        let c2 = gate.snapshot().ime_caret.expect("negative caret x roundtrip");
        assert_eq!((c2.x, c2.y, c2.w, c2.h), (-12, 540, 1, 20));
        assert!(c2.seq > c1.seq);
        gate.record_ime_caret(None);
        assert_eq!(gate.snapshot().ime_caret, None);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn multi_finger_pinch_and_max_fingers_escalation_suppress_osk() {
        let tmp = std::env::temp_dir().join(format!("tb520fu-gate-mf-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let gate = TouchGateShm::open_or_create(Some(tmp.clone())).unwrap();

        gate.record_touch_down(false, 2);
        gate.record_touch_up(Duration::from_millis(500));
        let snap2 = gate.snapshot();
        assert_eq!(snap2.max_fingers, 2);
        assert!(!snap2.is_tap);
        assert!(matches!(snap2.allow_auto_show(), GateVerdict::Suppress(_)));

        // Start with 1 finger, escalate to 3-finger gesture mid-sequence
        gate.record_touch_down(false, 1);
        gate.record_touch_not_tap(3);
        gate.record_touch_up(Duration::from_millis(500));
        let snap3 = gate.snapshot();
        assert_eq!(snap3.max_fingers, 3);
        assert!(matches!(snap3.allow_auto_show(), GateVerdict::Suppress(_)));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn long_press_and_layer_surface_tap_suppress_osk() {
        let tmp = std::env::temp_dir().join(format!("tb520fu-gate-lp-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let gate = TouchGateShm::open_or_create(Some(tmp.clone())).unwrap();

        gate.record_touch_down(false, 1);
        std::thread::sleep(Duration::from_millis(3));
        gate.record_touch_up(Duration::from_millis(1)); // exceeded max_duration -> clears FLAG_IS_TAP
        assert_eq!(
            gate.snapshot().allow_auto_show(),
            GateVerdict::Suppress("touch was a drag/hold/gesture, not a tap")
        );

        gate.record_touch_down(true, 1);
        gate.record_touch_up(Duration::from_millis(500));
        assert_eq!(
            gate.snapshot().allow_auto_show(),
            GateVerdict::Suppress("tap was on a shell/layer surface")
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn stuck_finger_timeout_and_timestamp_regression_do_not_wedge_or_underflow() {
        let base = TouchGateSnapshot {
            alive: true,
            down_ns: 10_000_000_000,
            up_ns: 9_000_000_000,
            is_tap: true,
            on_layer: false,
            max_fingers: 1,
            last_hw_key_ns: 0,
            now_ns: 10_100_000_000,
            ime_caret: None,
        };
        assert!(base.finger_down());
        assert_eq!(base.allow_auto_show(), GateVerdict::WaitFingerUp);

        // Missing touch-up / cancelled touch older than 3s must stop blocking on WaitFingerUp
        let stuck = TouchGateSnapshot { now_ns: 13_500_000_000, ..base };
        assert!(!stuck.finger_down());
        assert_eq!(stuck.allow_auto_show(), GateVerdict::Suppress("no recent touch behind focus-in"));

        // Non-monotonic / regressed timestamps (`now_ns < up_ns` or `< last_hw_key_ns`) never panic
        let regressed_tap = TouchGateSnapshot {
            down_ns: 5_000_000_000,
            up_ns: 5_050_000_000,
            now_ns: 4_900_000_000,
            ..base
        };
        assert!(matches!(regressed_tap.allow_auto_show(), GateVerdict::Allow(_)));
    }

    #[test]
    fn hw_key_interleaving_expires_and_yields_to_subsequent_touch_tap() {
        let snap_hw_then_tap = TouchGateSnapshot {
            alive: true,
            down_ns: 2_010_000_000,
            up_ns: 2_050_000_000,
            is_tap: true,
            on_layer: false,
            max_fingers: 1,
            last_hw_key_ns: 2_000_000_000, // key was BEFORE touch tap
            now_ns: 2_100_000_000,
            ime_caret: None,
        };
        assert!(matches!(snap_hw_then_tap.allow_auto_show(), GateVerdict::Allow(_)));

        let snap_stale_hw = TouchGateSnapshot {
            last_hw_key_ns: 3_000_000_000,
            up_ns: 8_100_000_000,
            down_ns: 8_050_000_000,
            now_ns: 8_200_000_000,
            ..snap_hw_then_tap
        };
        assert!(matches!(snap_stale_hw.allow_auto_show(), GateVerdict::Allow(_)));
    }

    #[test]
    fn ime_caret_clamping_extremes_and_non_destructive_reopen() {
        let tmp = std::env::temp_dir().join(format!("tb520fu-gate-caret-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let g1 = TouchGateShm::open_or_create(Some(tmp.clone())).unwrap();
        g1.record_ime_caret(Some((i32::MIN, i32::MAX, -99, 200_000)));

        let g2 = TouchGateShm::open_or_create(Some(tmp.clone())).unwrap();
        let c = g2.snapshot().ime_caret.expect("reopen must preserve live SHM caret");
        assert_eq!((c.x, c.y, c.w, c.h), (i16::MIN as i32, i16::MAX as i32, 0, u16::MAX as i32));
        let _ = std::fs::remove_file(&tmp);
    }
}
