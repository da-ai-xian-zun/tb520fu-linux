// SPDX-License-Identifier: MIT
//! `tb520fu-link` professional PC digitizer / pen-display mode:
//! - [`StylusFrame`]: compact high-resolution pen frame carried as `InputMsg::StylusFrame`
//!   (normalized 16-bit X/Y, `0..=8191` pressure, `±60°` X/Y tilt, hover distance, two side keys).
//! - [`StylusEvdevTranslator`]: converts `NVTCapacitivePen` evdev frames into normalized
//!   [`StylusFrame`]s on the tablet side.
//! - [`wacom_uinput_descriptor`] + [`StylusUinputDevice`]: registers a standard Wacom-compatible
//!   tablet on the connected PC (laptop / workstation) through `/dev/uinput` so Krita / Blender /
//!   Rnote / Xournal++ receive native pressure, tilt and barrel buttons. Descriptor construction
//!   and frame event generation are pure and unit-tested without requiring `/dev/uinput` access.

use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::nvt_palm::{
    BTN_STYLUS, BTN_STYLUS2, BTN_TOOL_PEN, BTN_TOUCH, EV_ABS, EV_KEY, EV_SYN, SYN_REPORT,
};

// Linux input event codes for the pen digitizer (`input-event-codes.h`).
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_PRESSURE: u16 = 0x18;
pub const ABS_DISTANCE: u16 = 0x19;
pub const ABS_TILT_X: u16 = 0x1a;
pub const ABS_TILT_Y: u16 = 0x1b;

pub const STYLUS_PROTO_VERSION: u8 = 1;
pub const STYLUS_PRESSURE_MAX: u16 = 8191;
pub const STYLUS_TILT_LIMIT_DEG: i8 = 60;
pub const STYLUS_FLAG_IN_RANGE: u8 = 1 << 0;
pub const STYLUS_FLAG_CONTACT: u8 = 1 << 1;
pub const STYLUS_VALID_FLAGS: u8 = STYLUS_FLAG_IN_RANGE | STYLUS_FLAG_CONTACT;
pub const STYLUS_BUTTON_PRIMARY: u8 = 1 << 0; // BTN_STYLUS
pub const STYLUS_BUTTON_SECONDARY: u8 = 1 << 1; // BTN_STYLUS2
pub const STYLUS_VALID_BUTTONS: u8 = STYLUS_BUTTON_PRIMARY | STYLUS_BUTTON_SECONDARY;

/// High-resolution stylus state sample exchanged by `tb520fu-link`.
///
/// Wire layout (tag `10` in `input_proto::InputMsg`, 13 bytes total):
/// `[tag=10][version=1][flags][buttons][x u16 BE][y u16 BE][pressure u16 BE][tilt_x i8][tilt_y i8][distance u8]`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StylusFrame {
    /// Normalized X across the active panel area (`0..=65535`).
    pub x: u16,
    /// Normalized Y across the active panel area (`0..=65535`).
    pub y: u16,
    /// Pen pressure `0..=8191` (`0` while hovering or out of contact).
    pub pressure: u16,
    /// X tilt in degrees `-60..=+60`.
    pub tilt_x: i8,
    /// Y tilt in degrees `-60..=+60`.
    pub tilt_y: i8,
    /// Hover distance `0..=255` (`0` = touching, larger = further from the digitizer).
    pub distance: u8,
    /// Side keys: bit 0 = `BTN_STYLUS`, bit 1 = `BTN_STYLUS2`.
    pub buttons: u8,
    /// Bit 0 = `BTN_TOOL_PEN` proximity (`in_range`), bit 1 = `BTN_TOUCH` (`contact`).
    pub flags: u8,
}

impl StylusFrame {
    pub const ENCODED_LEN: usize = 13;

    pub const fn in_range(&self) -> bool {
        (self.flags & STYLUS_FLAG_IN_RANGE) != 0
    }

    pub const fn contact(&self) -> bool {
        (self.flags & STYLUS_FLAG_CONTACT) != 0
    }

    /// Clamp all fields to the protocol's valid ranges (sender-side safety).
    pub fn sanitized(mut self) -> Self {
        self.pressure = self.pressure.min(STYLUS_PRESSURE_MAX);
        self.tilt_x = self
            .tilt_x
            .clamp(-STYLUS_TILT_LIMIT_DEG, STYLUS_TILT_LIMIT_DEG);
        self.tilt_y = self
            .tilt_y
            .clamp(-STYLUS_TILT_LIMIT_DEG, STYLUS_TILT_LIMIT_DEG);
        self.buttons &= STYLUS_VALID_BUTTONS;
        self.flags &= STYLUS_VALID_FLAGS;
        self
    }

    /// Encode the 13-byte wire payload (including the leading `InputMsg` tag byte).
    pub fn encode(&self, out: &mut Vec<u8>) {
        let f = self.sanitized();
        out.push(crate::input_proto::TAG_STYLUS_FRAME);
        out.push(STYLUS_PROTO_VERSION);
        out.push(f.flags);
        out.push(f.buttons);
        out.extend_from_slice(&f.x.to_be_bytes());
        out.extend_from_slice(&f.y.to_be_bytes());
        out.extend_from_slice(&f.pressure.to_be_bytes());
        out.push(f.tilt_x as u8);
        out.push(f.tilt_y as u8);
        out.push(f.distance);
    }

    /// Strictly validate & decode a slice starting with the `StylusFrame` tag byte.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < Self::ENCODED_LEN {
            return None;
        }
        if b[0] != crate::input_proto::TAG_STYLUS_FRAME || b[1] != STYLUS_PROTO_VERSION {
            return None;
        }
        let flags = b[2];
        let buttons = b[3];
        if flags & !STYLUS_VALID_FLAGS != 0 || buttons & !STYLUS_VALID_BUTTONS != 0 {
            return None;
        }
        let x = u16::from_be_bytes([b[4], b[5]]);
        let y = u16::from_be_bytes([b[6], b[7]]);
        let pressure = u16::from_be_bytes([b[8], b[9]]);
        if pressure > STYLUS_PRESSURE_MAX {
            return None;
        }
        let tilt_x = b[10] as i8;
        let tilt_y = b[11] as i8;
        // Avoid `i8::abs()`: on -128 it panics in debug builds and wraps negative in release
        // (so `-128 > 60` would be false and an out-of-range frame would be accepted).
        if !(-STYLUS_TILT_LIMIT_DEG..=STYLUS_TILT_LIMIT_DEG).contains(&tilt_x)
            || !(-STYLUS_TILT_LIMIT_DEG..=STYLUS_TILT_LIMIT_DEG).contains(&tilt_y)
        {
            return None;
        }
        Some(Self {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            distance: b[12],
            buttons,
            flags,
        })
    }
}

/// Raw digitizer axis ranges used when translating `NVTCapacitivePen` evdev events to
/// [`StylusFrame`]. Defaults match the tablet panel / Android reference (`0..8191` pressure,
/// `±60°` tilt, `0..1` distance) documented in `logs/android-ref/FINDINGS.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StylusEvdevConfig {
    pub x_min: i32,
    pub x_max: i32,
    pub y_min: i32,
    pub y_max: i32,
    pub pressure_max: i32,
    pub tilt_min: i32,
    pub tilt_max: i32,
    pub distance_min: i32,
    pub distance_max: i32,
}

impl Default for StylusEvdevConfig {
    fn default() -> Self {
        Self {
            x_min: 0,
            x_max: 29_439,
            y_min: 0,
            y_max: 18_399,
            pressure_max: i32::from(STYLUS_PRESSURE_MAX),
            tilt_min: -i32::from(STYLUS_TILT_LIMIT_DEG),
            tilt_max: i32::from(STYLUS_TILT_LIMIT_DEG),
            distance_min: 0,
            distance_max: 1,
        }
    }
}

/// Stateful evdev frame -> [`StylusFrame`] translator (protocol B pen device, no I/O).
#[derive(Debug, Clone)]
pub struct StylusEvdevTranslator {
    cfg: StylusEvdevConfig,
    in_range: bool,
    contact: bool,
    raw_x: i32,
    raw_y: i32,
    raw_pressure: i32,
    raw_tilt_x: i32,
    raw_tilt_y: i32,
    raw_distance: i32,
    buttons: u8,
    was_in_range: bool,
    dirty: bool,
}

impl StylusEvdevTranslator {
    pub fn new(cfg: StylusEvdevConfig) -> Self {
        Self {
            cfg,
            in_range: false,
            contact: false,
            raw_x: 0,
            raw_y: 0,
            raw_pressure: 0,
            raw_tilt_x: 0,
            raw_tilt_y: 0,
            raw_distance: 0,
            buttons: 0,
            was_in_range: false,
            dirty: false,
        }
    }

    pub fn config(&self) -> StylusEvdevConfig {
        self.cfg
    }

    fn norm_u16(raw: i32, min: i32, max: i32) -> u16 {
        if max <= min {
            return 0;
        }
        let cl = raw.clamp(min, max) as i64;
        let span = (max - min) as i64;
        (((cl - min as i64) * 65535) / span) as u16
    }

    fn norm_pressure(&self, raw: i32) -> u16 {
        if self.cfg.pressure_max <= 0 {
            return 0;
        }
        let cl = raw.clamp(0, self.cfg.pressure_max) as i64;
        ((cl * i64::from(STYLUS_PRESSURE_MAX)) / i64::from(self.cfg.pressure_max)) as u16
    }

    fn norm_tilt(raw: i32, min: i32, max: i32) -> i8 {
        if max <= min {
            return 0;
        }
        let cl = raw.clamp(min, max) as i64;
        let span = (max - min) as i64;
        (-60 + ((cl - min as i64) * 120) / span)
            .clamp(-i64::from(STYLUS_TILT_LIMIT_DEG), i64::from(STYLUS_TILT_LIMIT_DEG))
            as i8
    }

    fn norm_distance(&self, raw: i32) -> u8 {
        let (min, max) = (self.cfg.distance_min, self.cfg.distance_max);
        let v = if max <= min {
            0
        } else {
            let cl = raw.clamp(min, max) as i64;
            (((cl - min as i64) * 255) / (max - min) as i64) as u8
        };
        if self.in_range && !self.contact && v == 0 {
            1
        } else {
            v
        }
    }

    fn build_frame(&self) -> StylusFrame {
        let mut flags = 0u8;
        if self.in_range {
            flags |= STYLUS_FLAG_IN_RANGE;
        }
        if self.contact && self.in_range {
            flags |= STYLUS_FLAG_CONTACT;
        }
        let pressure = if flags & STYLUS_FLAG_CONTACT != 0 {
            self.norm_pressure(self.raw_pressure)
        } else {
            0
        };
        let distance = if self.contact {
            0
        } else {
            self.norm_distance(self.raw_distance)
        };
        StylusFrame {
            x: Self::norm_u16(self.raw_x, self.cfg.x_min, self.cfg.x_max),
            y: Self::norm_u16(self.raw_y, self.cfg.y_min, self.cfg.y_max),
            pressure,
            tilt_x: Self::norm_tilt(self.raw_tilt_x, self.cfg.tilt_min, self.cfg.tilt_max),
            tilt_y: Self::norm_tilt(self.raw_tilt_y, self.cfg.tilt_min, self.cfg.tilt_max),
            distance,
            buttons: self.buttons & STYLUS_VALID_BUTTONS,
            flags,
        }
        .sanitized()
    }

    /// Feed one evdev event from the pen digitizer; returns a [`StylusFrame`] on `SYN_REPORT`
    /// when the pen is in proximity or just left proximity.
    pub fn push_event(&mut self, ev_type: u16, code: u16, value: i32) -> Option<StylusFrame> {
        match (ev_type, code) {
            (EV_KEY, BTN_TOOL_PEN) => {
                self.in_range = value != 0;
                if !self.in_range {
                    self.contact = false;
                    self.buttons = 0;
                }
                self.dirty = true;
                None
            }
            (EV_KEY, BTN_TOUCH) => {
                self.contact = value != 0;
                self.dirty = true;
                None
            }
            (EV_KEY, BTN_STYLUS) => {
                if value != 0 {
                    self.buttons |= STYLUS_BUTTON_PRIMARY;
                } else {
                    self.buttons &= !STYLUS_BUTTON_PRIMARY;
                }
                self.dirty = true;
                None
            }
            (EV_KEY, BTN_STYLUS2) => {
                if value != 0 {
                    self.buttons |= STYLUS_BUTTON_SECONDARY;
                } else {
                    self.buttons &= !STYLUS_BUTTON_SECONDARY;
                }
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_X) => {
                self.raw_x = value;
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_Y) => {
                self.raw_y = value;
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_PRESSURE) => {
                self.raw_pressure = value;
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_TILT_X) => {
                self.raw_tilt_x = value;
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_TILT_Y) => {
                self.raw_tilt_y = value;
                self.dirty = true;
                None
            }
            (EV_ABS, ABS_DISTANCE) => {
                self.raw_distance = value;
                self.dirty = true;
                None
            }
            (EV_SYN, SYN_REPORT) => {
                if !self.dirty {
                    return None;
                }
                self.dirty = false;
                if self.in_range {
                    let frame = self.build_frame();
                    self.was_in_range = true;
                    Some(frame)
                } else if self.was_in_range {
                    self.was_in_range = false;
                    // Final out-of-range frame tells the PC uinput endpoint to lift `BTN_TOOL_PEN`.
                    let mut release = self.build_frame();
                    release.flags = 0;
                    release.pressure = 0;
                    release.buttons = 0;
                    Some(release)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

impl Default for StylusEvdevTranslator {
    fn default() -> Self {
        Self::new(StylusEvdevConfig::default())
    }
}

// ---------------------------------------------------------------------------
// Wacom-compatible `/dev/uinput` descriptor & emitter
// ---------------------------------------------------------------------------

pub const BUS_USB: u16 = 0x03;
pub const WACOM_VENDOR_ID: u16 = 0x056a;
/// Generic Wacom-vendor pen tablet product id (override with `open_descriptor` if a libwacom
/// table lookup is desired on the host).
pub const WACOM_COMPAT_PRODUCT_ID: u16 = 0x037b;
pub const WACOM_COMPAT_VERSION: u16 = 0x0110;
pub const WACOM_DEVICE_NAME: &str = "Wacom Co.,Ltd. TB520FU Link Pen Tablet";

pub const INPUT_PROP_POINTER: u16 = 0x00;
pub const INPUT_PROP_DIRECT: u16 = 0x01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UinputId {
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UinputAbsAxis {
    pub code: u16,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UinputDescriptor {
    pub name: String,
    pub id: UinputId,
    pub ev_bits: Vec<u16>,
    pub key_bits: Vec<u16>,
    pub abs_axes: Vec<UinputAbsAxis>,
    pub prop_bits: Vec<u16>,
}

/// Build the standard Wacom-compatible pen tablet descriptor:
/// `EV_SYN | EV_KEY | EV_ABS`, `BTN_TOOL_PEN / BTN_TOUCH / BTN_STYLUS / BTN_STYLUS2`,
/// normalized `ABS_X/Y (0..=65535)`, `ABS_PRESSURE (0..=8191)`, `ABS_TILT_X/Y (-60..=60)`,
/// `ABS_DISTANCE (0..=255)` and `INPUT_PROP_POINTER` (or `INPUT_PROP_DIRECT` for a pen display).
pub fn wacom_uinput_descriptor(direct: bool) -> UinputDescriptor {
    let axis = |code: u16, minimum: i32, maximum: i32, resolution: i32| UinputAbsAxis {
        code,
        minimum,
        maximum,
        fuzz: 0,
        flat: 0,
        resolution,
    };
    UinputDescriptor {
        name: WACOM_DEVICE_NAME.to_string(),
        id: UinputId {
            bustype: BUS_USB,
            vendor: WACOM_VENDOR_ID,
            product: WACOM_COMPAT_PRODUCT_ID,
            version: WACOM_COMPAT_VERSION,
        },
        ev_bits: vec![EV_SYN, EV_KEY, EV_ABS],
        key_bits: vec![BTN_TOOL_PEN, BTN_TOUCH, BTN_STYLUS, BTN_STYLUS2],
        abs_axes: vec![
            axis(ABS_X, 0, 65_535, 0),
            axis(ABS_Y, 0, 65_535, 0),
            axis(ABS_PRESSURE, 0, i32::from(STYLUS_PRESSURE_MAX), 0),
            axis(
                ABS_TILT_X,
                -i32::from(STYLUS_TILT_LIMIT_DEG),
                i32::from(STYLUS_TILT_LIMIT_DEG),
                0,
            ),
            axis(
                ABS_TILT_Y,
                -i32::from(STYLUS_TILT_LIMIT_DEG),
                i32::from(STYLUS_TILT_LIMIT_DEG),
                0,
            ),
            axis(ABS_DISTANCE, 0, 255, 0),
        ],
        prop_bits: vec![if direct {
            INPUT_PROP_DIRECT
        } else {
            INPUT_PROP_POINTER
        }],
    }
}

/// Pure mapping from a [`StylusFrame`] to the evdev `(type, code, value)` triples written to the
/// Wacom uinput device. Tested without touching `/dev/uinput`.
pub fn stylus_frame_evdev_events(frame: &StylusFrame) -> Vec<(u16, u16, i32)> {
    let f = frame.sanitized();
    let in_range = f.in_range();
    let contact = f.contact() && in_range;
    vec![
        (EV_KEY, BTN_TOOL_PEN, i32::from(in_range)),
        (EV_KEY, BTN_TOUCH, i32::from(contact)),
        (EV_ABS, ABS_X, i32::from(f.x)),
        (EV_ABS, ABS_Y, i32::from(f.y)),
        (
            EV_ABS,
            ABS_PRESSURE,
            if contact { i32::from(f.pressure) } else { 0 },
        ),
        (EV_ABS, ABS_TILT_X, i32::from(f.tilt_x)),
        (EV_ABS, ABS_TILT_Y, i32::from(f.tilt_y)),
        (
            EV_ABS,
            ABS_DISTANCE,
            if contact { 0 } else { i32::from(f.distance) },
        ),
        (
            EV_KEY,
            BTN_STYLUS,
            i32::from(f.buttons & STYLUS_BUTTON_PRIMARY != 0),
        ),
        (
            EV_KEY,
            BTN_STYLUS2,
            i32::from(f.buttons & STYLUS_BUTTON_SECONDARY != 0),
        ),
        (EV_SYN, SYN_REPORT, 0),
    ]
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputInputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: UinputInputId,
    name: [u8; UINPUT_MAX_NAME_SIZE],
    ff_effects_max: u32,
}

const UINPUT_MAX_NAME_SIZE: usize = 80;
const UINPUT_IOCTL_BASE: u8 = b'U';
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    (((dir as u64) << 30) | ((size as u64) << 16) | ((ty as u64) << 8) | (nr as u64))
        as libc::c_ulong
}

const UI_DEV_CREATE: libc::c_ulong = ioc(0, UINPUT_IOCTL_BASE, 1, 0);
const UI_DEV_DESTROY: libc::c_ulong = ioc(0, UINPUT_IOCTL_BASE, 2, 0);
const UI_DEV_SETUP: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    3,
    std::mem::size_of::<UinputSetup>(),
);
const UI_ABS_SETUP: libc::c_ulong = ioc(
    IOC_WRITE,
    UINPUT_IOCTL_BASE,
    4,
    std::mem::size_of::<UinputAbsSetup>(),
);
const UI_SET_EVBIT: libc::c_ulong = ioc(IOC_WRITE, UINPUT_IOCTL_BASE, 100, 4);
const UI_SET_KEYBIT: libc::c_ulong = ioc(IOC_WRITE, UINPUT_IOCTL_BASE, 101, 4);
const UI_SET_ABSBIT: libc::c_ulong = ioc(IOC_WRITE, UINPUT_IOCTL_BASE, 103, 4);
const UI_SET_PROPBIT: libc::c_ulong = ioc(IOC_WRITE, UINPUT_IOCTL_BASE, 110, 4);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

/// A live `/dev/uinput` Wacom-compatible pen tablet on the host (PC) side.
pub struct StylusUinputDevice {
    fd: OwnedFd,
    descriptor: UinputDescriptor,
}

impl StylusUinputDevice {
    /// Open `/dev/uinput` and register the standard Wacom-compatible descriptor.
    /// `direct = false` -> opaque tablet (`INPUT_PROP_POINTER`), `true` -> pen display
    /// (`INPUT_PROP_DIRECT`).
    pub fn open_default(direct: bool) -> Result<Self, String> {
        Self::open_descriptor(&wacom_uinput_descriptor(direct))
    }

    pub fn open_descriptor(desc: &UinputDescriptor) -> Result<Self, String> {
        let path = CString::new("/dev/uinput").map_err(|e| e.to_string())?;
        let raw = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(format!(
                "open /dev/uinput failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // Take ownership immediately so every early return closes the fd cleanly.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let fail = |what: &str| -> String {
            format!("{what} failed: {}", std::io::Error::last_os_error())
        };
        for &ev in &desc.ev_bits {
            if unsafe { libc::ioctl(raw, UI_SET_EVBIT as _, ev as libc::c_int) } < 0 {
                return Err(fail("UI_SET_EVBIT"));
            }
        }
        for &key in &desc.key_bits {
            if unsafe { libc::ioctl(raw, UI_SET_KEYBIT as _, key as libc::c_int) } < 0 {
                return Err(fail("UI_SET_KEYBIT"));
            }
        }
        for axis in &desc.abs_axes {
            if unsafe { libc::ioctl(raw, UI_SET_ABSBIT as _, axis.code as libc::c_int) } < 0 {
                return Err(fail("UI_SET_ABSBIT"));
            }
            let setup = UinputAbsSetup {
                code: axis.code,
                _pad: 0,
                absinfo: InputAbsInfo {
                    value: axis.minimum,
                    minimum: axis.minimum,
                    maximum: axis.maximum,
                    fuzz: axis.fuzz,
                    flat: axis.flat,
                    resolution: axis.resolution,
                },
            };
            if unsafe {
                libc::ioctl(raw, UI_ABS_SETUP as _, &setup as *const UinputAbsSetup)
            } < 0
            {
                return Err(fail("UI_ABS_SETUP"));
            }
        }
        for &prop in &desc.prop_bits {
            if unsafe { libc::ioctl(raw, UI_SET_PROPBIT as _, prop as libc::c_int) } < 0 {
                return Err(fail("UI_SET_PROPBIT"));
            }
        }
        let mut name = [0u8; UINPUT_MAX_NAME_SIZE];
        let nb = desc.name.as_bytes();
        let n = nb.len().min(UINPUT_MAX_NAME_SIZE - 1);
        name[..n].copy_from_slice(&nb[..n]);
        let setup = UinputSetup {
            id: UinputInputId {
                bustype: desc.id.bustype,
                vendor: desc.id.vendor,
                product: desc.id.product,
                version: desc.id.version,
            },
            name,
            ff_effects_max: 0,
        };
        if unsafe { libc::ioctl(raw, UI_DEV_SETUP as _, &setup as *const UinputSetup) } < 0 {
            return Err(fail("UI_DEV_SETUP"));
        }
        if unsafe { libc::ioctl(raw, UI_DEV_CREATE as _, 0 as libc::c_int) } < 0 {
            return Err(fail("UI_DEV_CREATE"));
        }
        Ok(Self {
            fd,
            descriptor: desc.clone(),
        })
    }

    pub fn descriptor(&self) -> &UinputDescriptor {
        &self.descriptor
    }

    /// Emit one [`StylusFrame`] as a complete evdev frame (`SYN_REPORT` terminated).
    pub fn emit_frame(&mut self, frame: &StylusFrame) -> Result<(), String> {
        let triples = stylus_frame_evdev_events(frame);
        let mut evs = [RawInputEvent::default(); 11];
        for (i, (type_, code, value)) in triples.iter().take(evs.len()).enumerate() {
            evs[i] = RawInputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: *type_,
                code: *code,
                value: *value,
            };
        }
        let bytes = triples.len().min(evs.len()) * std::mem::size_of::<RawInputEvent>();
        let written = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                evs.as_ptr() as *const libc::c_void,
                bytes,
            )
        };
        if written < 0 {
            return Err(format!(
                "uinput write failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

impl Drop for StylusUinputDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY as _, 0 as libc::c_int);
        }
    }
}

/// Cloneable handle feeding a dedicated uinput emitter thread (lazily created on the host when
/// the first remote `StylusFrame` arrives). If `/dev/uinput` is unavailable (e.g. container),
/// frames are drained without panicking.
#[derive(Clone)]
pub struct StylusUinputHandle {
    tx: mpsc::Sender<StylusFrame>,
}

impl StylusUinputHandle {
    pub fn send(&self, frame: StylusFrame) -> bool {
        self.tx.send(frame).is_ok()
    }
}

pub fn spawn_stylus_uinput_emitter(direct: bool) -> StylusUinputHandle {
    let (tx, rx) = mpsc::channel::<StylusFrame>();
    let _ = thread::Builder::new()
        .name("tb520fu-stylus-uinput".into())
        .spawn(move || {
            let mut dev = match StylusUinputDevice::open_default(direct) {
                Ok(d) => Some(d),
                Err(e) => {
                    eprintln!(
                        "tb520fu-link [stylus-uinput]: {e}; Wacom uinput disabled (frames ignored)"
                    );
                    None
                }
            };
            for frame in rx {
                if let Some(d) = dev.as_mut() {
                    if let Err(e) = d.emit_frame(&frame) {
                        eprintln!("tb520fu-link [stylus-uinput]: emit error: {e}");
                    }
                }
            }
        });
    StylusUinputHandle { tx }
}

// ---------------------------------------------------------------------------
// Tablet-side `NVTCapacitivePen` evdev source (optional link forwarder)
// ---------------------------------------------------------------------------

pub(crate) fn find_nvt_pen_evdev_node() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    for e in entries.flatten() {
        let s = e.file_name().to_string_lossy().to_string();
        if !s.starts_with("event") {
            continue;
        }
        let dev_dir = e.path().join("device");
        let name = fs::read_to_string(dev_dir.join("name")).unwrap_or_default();
        if name.trim() != "NVTCapacitivePen" {
            continue;
        }
        // Ignore Waydroid `tb520fu-inputd` uinput clones: host real pen has version 0000,
        // bridge clones use version 0001 (see daemon `hardware::is_waydroid_uinput_clone_attrs`).
        let version = fs::read_to_string(dev_dir.join("id/version")).unwrap_or_default();
        if version.trim() == "0001" {
            continue;
        }
        return Some(PathBuf::from(format!("/dev/input/{s}")));
    }
    None
}

/// Spawn a background watcher reading `NVTCapacitivePen` evdev events and invoking `on_frame`
/// for every translated [`StylusFrame`]. Reconnects automatically when the device disappears or
/// is re-bound. Callback runs on the watcher thread (keep it non-blocking, e.g. enqueue UDP).
pub fn spawn_stylus_evdev_source<F>(
    cfg: StylusEvdevConfig,
    mut on_frame: F,
) -> Option<thread::JoinHandle<()>>
where
    F: FnMut(StylusFrame) + Send + 'static,
{
    thread::Builder::new()
        .name("tb520fu-stylus-evdev".into())
        .spawn(move || {
            let ev_sz = std::mem::size_of::<RawInputEvent>();
            let mut buf = [RawInputEvent::default(); 64];
            loop {
                let Some(node) = find_nvt_pen_evdev_node() else {
                    thread::sleep(Duration::from_millis(2000));
                    continue;
                };
                let Ok(cpath) = CString::new(node.to_string_lossy().as_bytes()) else {
                    thread::sleep(Duration::from_millis(2000));
                    continue;
                };
                let raw = unsafe {
                    libc::open(
                        cpath.as_ptr(),
                        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if raw < 0 {
                    thread::sleep(Duration::from_millis(2000));
                    continue;
                }
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                let mut translator = StylusEvdevTranslator::new(cfg);
                loop {
                    let mut pfd = libc::pollfd {
                        fd: fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 2000) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().kind()
                            == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if rc == 0 {
                        continue;
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        break;
                    }
                    if (pfd.revents & libc::POLLIN) == 0 {
                        continue;
                    }
                    let n = unsafe {
                        libc::read(
                            fd.as_raw_fd(),
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len() * ev_sz,
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let count = (n as usize) / ev_sz;
                    for ev in &buf[..count] {
                        if let Some(frame) =
                            translator.push_event(ev.type_, ev.code, ev.value)
                        {
                            on_frame(frame);
                        }
                    }
                }
                drop(fd);
                thread::sleep(Duration::from_millis(300));
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c4_stylus_frame_wire_codec_roundtrip_extremes_and_sanitization() {
        let cases = [
            StylusFrame::default(),
            StylusFrame {
                x: 0,
                y: 0,
                pressure: 0,
                tilt_x: 0,
                tilt_y: 0,
                distance: 0,
                buttons: 0,
                flags: 0,
            },
            StylusFrame {
                x: 65_535,
                y: 65_535,
                pressure: STYLUS_PRESSURE_MAX,
                tilt_x: STYLUS_TILT_LIMIT_DEG,
                tilt_y: -STYLUS_TILT_LIMIT_DEG,
                distance: 255,
                buttons: STYLUS_VALID_BUTTONS,
                flags: STYLUS_VALID_FLAGS,
            },
            StylusFrame {
                x: 32_768,
                y: 9_216,
                pressure: 4_096,
                tilt_x: -17,
                tilt_y: 42,
                distance: 37,
                buttons: STYLUS_BUTTON_PRIMARY,
                flags: STYLUS_FLAG_IN_RANGE,
            },
            StylusFrame {
                x: 12_345,
                y: 54_321,
                pressure: 8_191,
                tilt_x: -60,
                tilt_y: 60,
                distance: 1,
                buttons: STYLUS_BUTTON_SECONDARY,
                flags: STYLUS_FLAG_IN_RANGE | STYLUS_FLAG_CONTACT,
            },
        ];
        for frame in cases {
            let mut buf = Vec::new();
            frame.encode(&mut buf);
            assert_eq!(buf.len(), StylusFrame::ENCODED_LEN);
            assert_eq!(StylusFrame::decode(&buf), Some(frame));
        }
        // Out-of-range fields are clamped by the sender-side sanitizer.
        let dirty = StylusFrame {
            x: 10,
            y: 20,
            pressure: 65_530,
            tilt_x: 127,
            tilt_y: -128,
            distance: 7,
            buttons: 0xff,
            flags: 0xff,
        };
        let clean = dirty.sanitized();
        assert_eq!(clean.pressure, 8_191);
        assert_eq!(clean.tilt_x, 60);
        assert_eq!(clean.tilt_y, -60);
        assert_eq!(clean.buttons, 3);
        assert_eq!(clean.flags, 3);
        let mut buf = Vec::new();
        dirty.encode(&mut buf);
        assert_eq!(StylusFrame::decode(&buf), Some(clean));
    }

    #[test]
    fn c4_stylus_frame_decode_rejects_truncation_bad_version_and_out_of_range_fields() {
        let frame = StylusFrame {
            x: 1000,
            y: 2000,
            pressure: 3000,
            tilt_x: 10,
            tilt_y: -20,
            distance: 30,
            buttons: 1,
            flags: STYLUS_FLAG_IN_RANGE | STYLUS_FLAG_CONTACT,
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        // Every truncated prefix is rejected.
        for len in 0..StylusFrame::ENCODED_LEN {
            assert_eq!(
                StylusFrame::decode(&buf[..len]),
                None,
                "truncated len {len} must be rejected"
            );
        }
        // Extra trailing bytes are tolerated (forward compatible with appended fields).
        let mut extended = buf.clone();
        extended.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(StylusFrame::decode(&extended), Some(frame));

        // Unknown version -> None.
        let mut bad = buf.clone();
        bad[1] = 2;
        assert_eq!(StylusFrame::decode(&bad), None);

        // Pressure > 8191 -> None.
        let mut bad = buf.clone();
        bad[8] = 0x20;
        bad[9] = 0x00; // 8192
        assert_eq!(StylusFrame::decode(&bad), None);

        // Tilt beyond ±60 -> None.
        let mut bad = buf.clone();
        bad[10] = 61u8;
        assert_eq!(StylusFrame::decode(&bad), None);
        let mut bad = buf.clone();
        bad[11] = (-61i8) as u8;
        assert_eq!(StylusFrame::decode(&bad), None);
        // i8::MIN (-128) / i8::MAX must be rejected without overflow/panic.
        let mut bad = buf.clone();
        bad[10] = i8::MIN as u8;
        assert_eq!(StylusFrame::decode(&bad), None);
        let mut bad = buf.clone();
        bad[11] = i8::MAX as u8;
        assert_eq!(StylusFrame::decode(&bad), None);

        // Reserved button/flag bits -> None.
        let mut bad = buf.clone();
        bad[3] = 0x04;
        assert_eq!(StylusFrame::decode(&bad), None);
        let mut bad = buf.clone();
        bad[2] = 0x08;
        assert_eq!(StylusFrame::decode(&bad), None);
        // Wrong leading tag -> None.
        let mut bad = buf.clone();
        bad[0] = 9;
        assert_eq!(StylusFrame::decode(&bad), None);
    }

    #[test]
    fn c4_stylus_evdev_translator_normalizes_ranges_tilt_hover_and_buttons() {
        let mut tr = StylusEvdevTranslator::default();
        let feed = |tr: &mut StylusEvdevTranslator, t: u16, c: u16, v: i32| -> Option<StylusFrame> {
            tr.push_event(t, c, v)
        };

        // Hover enter at right/bottom edge with tilt and side key.
        feed(&mut tr, EV_KEY, BTN_TOOL_PEN, 1);
        feed(&mut tr, EV_ABS, ABS_X, 29_439);
        feed(&mut tr, EV_ABS, ABS_Y, 18_399);
        feed(&mut tr, EV_ABS, ABS_TILT_X, 60);
        feed(&mut tr, EV_ABS, ABS_TILT_Y, -60);
        feed(&mut tr, EV_ABS, ABS_DISTANCE, 1);
        feed(&mut tr, EV_KEY, BTN_STYLUS, 1);
        let hover = feed(&mut tr, EV_SYN, SYN_REPORT, 0).expect("hover frame");
        assert_eq!(hover.x, 65_535);
        assert_eq!(hover.y, 65_535);
        assert_eq!(hover.pressure, 0);
        assert_eq!(hover.tilt_x, 60);
        assert_eq!(hover.tilt_y, -60);
        assert_eq!(hover.distance, 255);
        assert_eq!(hover.buttons, STYLUS_BUTTON_PRIMARY);
        assert_eq!(hover.flags, STYLUS_FLAG_IN_RANGE);

        // Touch down with full pressure, both side keys, mid coordinates.
        feed(&mut tr, EV_KEY, BTN_TOUCH, 1);
        feed(&mut tr, EV_ABS, ABS_X, 14_719); // ~midpoint
        feed(&mut tr, EV_ABS, ABS_Y, 9_199);
        feed(&mut tr, EV_ABS, ABS_PRESSURE, 8_191);
        feed(&mut tr, EV_ABS, ABS_TILT_X, 0);
        feed(&mut tr, EV_ABS, ABS_TILT_Y, 30);
        feed(&mut tr, EV_ABS, ABS_DISTANCE, 0);
        feed(&mut tr, EV_KEY, BTN_STYLUS2, 1);
        let down = feed(&mut tr, EV_SYN, SYN_REPORT, 0).expect("down frame");
        assert_eq!(down.pressure, STYLUS_PRESSURE_MAX);
        assert_eq!(down.buttons, STYLUS_BUTTON_PRIMARY | STYLUS_BUTTON_SECONDARY);
        assert_eq!(down.flags, STYLUS_FLAG_IN_RANGE | STYLUS_FLAG_CONTACT);
        assert_eq!(down.distance, 0);
        assert_eq!(down.tilt_y, 30);
        assert!(down.x > 32_000 && down.x < 33_000);

        // Over-range raw pressure / tilt / coordinates are clamped safely.
        feed(&mut tr, EV_ABS, ABS_X, 999_999);
        feed(&mut tr, EV_ABS, ABS_Y, -50);
        feed(&mut tr, EV_ABS, ABS_PRESSURE, 99_999);
        feed(&mut tr, EV_ABS, ABS_TILT_X, 120);
        feed(&mut tr, EV_KEY, BTN_STYLUS2, 0);
        let clamped = feed(&mut tr, EV_SYN, SYN_REPORT, 0).expect("clamped frame");
        assert_eq!(clamped.x, 65_535);
        assert_eq!(clamped.y, 0);
        assert_eq!(clamped.pressure, STYLUS_PRESSURE_MAX);
        assert_eq!(clamped.tilt_x, 60);
        assert_eq!(clamped.buttons, STYLUS_BUTTON_PRIMARY);

        // Sync with no dirty change emits nothing.
        assert!(feed(&mut tr, EV_SYN, SYN_REPORT, 0).is_none());

        // Pen leaves proximity -> one final zero-flag frame releases host BTN_TOOL_PEN.
        feed(&mut tr, EV_KEY, BTN_TOOL_PEN, 0);
        let release = feed(&mut tr, EV_SYN, SYN_REPORT, 0).expect("release frame");
        assert_eq!(release.flags, 0);
        assert_eq!(release.pressure, 0);
        assert_eq!(release.buttons, 0);
        assert!(feed(&mut tr, EV_SYN, SYN_REPORT, 0).is_none());
    }

    #[test]
    fn c4_wacom_uinput_descriptor_bits_and_props_are_standard() {
        let opaque = wacom_uinput_descriptor(false);
        assert_eq!(opaque.name, WACOM_DEVICE_NAME);
        assert_eq!(opaque.id.bustype, BUS_USB);
        assert_eq!(opaque.id.vendor, WACOM_VENDOR_ID);
        assert_eq!(opaque.id.product, WACOM_COMPAT_PRODUCT_ID);
        assert!(opaque.ev_bits.contains(&EV_SYN));
        assert!(opaque.ev_bits.contains(&EV_KEY));
        assert!(opaque.ev_bits.contains(&EV_ABS));
        for key in [BTN_TOOL_PEN, BTN_TOUCH, BTN_STYLUS, BTN_STYLUS2] {
            assert!(opaque.key_bits.contains(&key), "missing key {key:#x}");
        }
        let axis = |code: u16| {
            opaque
                .abs_axes
                .iter()
                .find(|a| a.code == code)
                .unwrap_or_else(|| panic!("missing abs axis {code:#x}"))
        };
        assert_eq!((axis(ABS_X).minimum, axis(ABS_X).maximum), (0, 65_535));
        assert_eq!((axis(ABS_Y).minimum, axis(ABS_Y).maximum), (0, 65_535));
        assert_eq!(
            (axis(ABS_PRESSURE).minimum, axis(ABS_PRESSURE).maximum),
            (0, 8191)
        );
        assert_eq!(
            (axis(ABS_TILT_X).minimum, axis(ABS_TILT_X).maximum),
            (-60, 60)
        );
        assert_eq!(
            (axis(ABS_TILT_Y).minimum, axis(ABS_TILT_Y).maximum),
            (-60, 60)
        );
        assert_eq!(
            (axis(ABS_DISTANCE).minimum, axis(ABS_DISTANCE).maximum),
            (0, 255)
        );
        assert_eq!(opaque.prop_bits, vec![INPUT_PROP_POINTER]);

        // Pen-display variant declares direct input property.
        let direct = wacom_uinput_descriptor(true);
        assert_eq!(direct.prop_bits, vec![INPUT_PROP_DIRECT]);
        assert_eq!(direct.abs_axes, opaque.abs_axes);
        assert_eq!(direct.key_bits, opaque.key_bits);

        // ABI sizes must match the Linux uapi structures (`UI_DEV_SETUP` = 92 bytes, etc).
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
        assert_eq!(std::mem::size_of::<InputAbsInfo>(), 24);
        assert_eq!(
            std::mem::size_of::<RawInputEvent>(),
            std::mem::size_of::<libc::input_event>()
        );
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(UI_SET_PROPBIT, 0x4004_556e);
    }

    #[test]
    fn c4_stylus_frame_evdev_events_clamp_and_match_descriptor_axes() {
        let desc = wacom_uinput_descriptor(false);
        let frame = StylusFrame {
            x: 12_345,
            y: 54_321,
            pressure: 9_000, // over range -> sanitized to 8191
            tilt_x: 90,      // over range -> 60
            tilt_y: -90,     // over range -> -60
            distance: 12,
            buttons: STYLUS_VALID_BUTTONS,
            flags: STYLUS_FLAG_IN_RANGE | STYLUS_FLAG_CONTACT,
        };
        let events = stylus_frame_evdev_events(&frame);
        // Every ABS event in the emitted frame must be declared in the descriptor.
        for &(ty, code, value) in &events {
            if ty == EV_ABS {
                let axis = desc
                    .abs_axes
                    .iter()
                    .find(|a| a.code == code)
                    .expect("emitted axis missing from descriptor");
                assert!(
                    value >= axis.minimum && value <= axis.maximum,
                    "value {value} outside [{}, {}] for axis {code:#x}",
                    axis.minimum,
                    axis.maximum
                );
            }
            if ty == EV_KEY {
                assert!(desc.key_bits.contains(&code), "key {code:#x} missing from descriptor");
            }
        }
        let find = |ty: u16, code: u16| {
            events
                .iter()
                .find(|&&(t, c, _)| t == ty && c == code)
                .map(|&(_, _, v)| v)
                .unwrap()
        };
        assert_eq!(find(EV_KEY, BTN_TOOL_PEN), 1);
        assert_eq!(find(EV_KEY, BTN_TOUCH), 1);
        assert_eq!(find(EV_ABS, ABS_PRESSURE), 8191);
        assert_eq!(find(EV_ABS, ABS_TILT_X), 60);
        assert_eq!(find(EV_ABS, ABS_TILT_Y), -60);
        assert_eq!(find(EV_ABS, ABS_DISTANCE), 0); // contact -> distance 0
        assert_eq!(find(EV_KEY, BTN_STYLUS), 1);
        assert_eq!(find(EV_KEY, BTN_STYLUS2), 1);
        assert_eq!(events.last(), Some(&(EV_SYN, SYN_REPORT, 0)));

        // Hover frame: no contact, pressure 0, distance preserved, pen in range.
        let hover = StylusFrame {
            x: 100,
            y: 200,
            pressure: 5000,
            tilt_x: 0,
            tilt_y: 0,
            distance: 180,
            buttons: 0,
            flags: STYLUS_FLAG_IN_RANGE,
        };
        let ev = stylus_frame_evdev_events(&hover);
        let find_h = |ty: u16, code: u16| {
            ev.iter()
                .find(|&&(t, c, _)| t == ty && c == code)
                .map(|&(_, _, v)| v)
                .unwrap()
        };
        assert_eq!(find_h(EV_KEY, BTN_TOOL_PEN), 1);
        assert_eq!(find_h(EV_KEY, BTN_TOUCH), 0);
        assert_eq!(find_h(EV_ABS, ABS_PRESSURE), 0);
        assert_eq!(find_h(EV_ABS, ABS_DISTANCE), 180);

        // Out-of-range release frame lifts proximity and contact.
        let release = StylusFrame::default();
        let evr = stylus_frame_evdev_events(&release);
        let find_r = |ty: u16, code: u16| {
            evr.iter()
                .find(|&&(t, c, _)| t == ty && c == code)
                .map(|&(_, _, v)| v)
                .unwrap()
        };
        assert_eq!(find_r(EV_KEY, BTN_TOOL_PEN), 0);
        assert_eq!(find_r(EV_KEY, BTN_TOUCH), 0);
    }
}
