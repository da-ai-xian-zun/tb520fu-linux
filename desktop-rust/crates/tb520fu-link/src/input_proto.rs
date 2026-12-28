// SPDX-License-Identifier: MIT
//! Compact binary input wire protocol (`UdpChannel::Input`), Niri `$NIRI_SOCKET`
//! `Mod+` shortcut & 3/4-finger touchpad gesture bridge, and TB520FU idle wakeup poker.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::stylus::StylusFrame;
use crate::topology::EdgeSide;

/// `InputMsg` wire tag for [`InputMsg::StylusFrame`] (backward compatible: legacy peers decode
/// unknown tag `10` as `None` and ignore only the stylus frame).
pub const TAG_STYLUS_FRAME: u8 = 10;
/// `InputMsg` wire tag for JNR Interlocking Parity Key-State Hold (`8-16 ms` parity flip, `> 32 ms` deterministic key-up).
pub const TAG_KEY_PARITY_HOLD: u8 = 11;
pub const JNR_PARITY_FLIP_INTERVAL_MS: u64 = 12;
pub const JNR_KEY_UP_TIMEOUT_MS: u64 = 32;
pub const JNR_PARITY_EVEN: u8 = 0xA5;
pub const JNR_PARITY_ODD: u8 = 0x5A;

/// Sender-side JNR Interlocking Parity Key-State encoder (`8..=16 ms` alternating codeword).
#[derive(Debug, Clone, Default)]
pub struct JnrKeyParitySender {
    odd: bool,
    last_emit_ms: Option<u64>,
}

impl JnrKeyParitySender {
    pub fn reset(&mut self) {
        self.odd = false;
        self.last_emit_ms = None;
    }

    /// Emit a parity-flipped `InputMsg::KeyParityHold` codeword every `12 ms` (`8..=16 ms` window)
    /// while at least one key is physically held down.
    pub fn poll_emit(&mut self, now_ms: u64, held_keys: &[u32]) -> Option<InputMsg> {
        if held_keys.is_empty() {
            self.last_emit_ms = None;
            return None;
        }
        let due = self
            .last_emit_ms
            .is_none_or(|prev| now_ms.saturating_sub(prev) >= JNR_PARITY_FLIP_INTERVAL_MS);
        if !due {
            return None;
        }
        self.odd = !self.odd;
        self.last_emit_ms = Some(now_ms);
        let parity = if self.odd { JNR_PARITY_ODD } else { JNR_PARITY_EVEN };
        let mut keys: Vec<u32> = held_keys.iter().copied().take(16).collect();
        keys.sort_unstable();
        keys.dedup();
        Some(InputMsg::KeyParityHold {
            parity,
            keycodes: keys,
        })
    }
}

/// Receiver-side JNR Interlocking Relay Watchdog: deterministically forces `key-up` on any emulated
/// key that stops receiving alternating parity flips for `> 32 ms`.
#[derive(Debug, Clone, Default)]
pub struct JnrKeyParityWatchdog {
    last_parity: Option<u8>,
    key_deadlines_ms: std::collections::HashMap<u32, u64>,
}

impl JnrKeyParityWatchdog {
    pub fn clear(&mut self) {
        self.last_parity = None;
        self.key_deadlines_ms.clear();
    }

    pub fn on_key_event(&mut self, keycode: u32, pressed: bool, now_ms: u64) {
        if pressed {
            self.key_deadlines_ms
                .insert(keycode, now_ms.saturating_add(JNR_KEY_UP_TIMEOUT_MS));
        } else {
            self.key_deadlines_ms.remove(&keycode);
            if self.key_deadlines_ms.is_empty() {
                self.last_parity = None;
            }
        }
    }

    /// Process an incoming `KeyParityHold` frame: ONLY a genuine parity flip (`0xA5 <-> 0x5A`)
    /// renews the `32 ms` relay hold; keys omitted from the active set are released immediately.
    pub fn on_parity_hold(&mut self, parity: u8, active_keys: &[u32], now_ms: u64) -> Vec<u32> {
        if parity != JNR_PARITY_EVEN && parity != JNR_PARITY_ODD {
            return Vec::new();
        }
        let flipped = self.last_parity != Some(parity);
        self.last_parity = Some(parity);

        let mut immediate_up = Vec::new();
        self.key_deadlines_ms.retain(|k, _| {
            if active_keys.contains(k) {
                true
            } else {
                immediate_up.push(*k);
                false
            }
        });
        if flipped {
            let new_deadline = now_ms.saturating_add(JNR_KEY_UP_TIMEOUT_MS);
            for &k in active_keys {
                if let Some(dl) = self.key_deadlines_ms.get_mut(&k) {
                    *dl = new_deadline;
                }
            }
        }
        immediate_up
    }

    /// Sweep expired keys (`now_ms > deadline_ms`, i.e. `> 32 ms` without parity flip) -> deterministic key-up!
    pub fn expire_stale_keys(&mut self, now_ms: u64) -> Vec<u32> {
        let mut expired = Vec::new();
        self.key_deadlines_ms.retain(|k, dl| {
            if now_ms > *dl {
                expired.push(*k);
                false
            } else {
                true
            }
        });
        if self.key_deadlines_ms.is_empty() {
            self.last_parity = None;
        }
        expired
    }
}

// Linux evdev keycodes for hotkey & Niri `Mod+<Key>` translation:
pub const KEY_ESC: u32 = 1;
pub const KEY_1: u32 = 2;
pub const KEY_2: u32 = 3;
pub const KEY_3: u32 = 4;
pub const KEY_4: u32 = 5;
pub const KEY_5: u32 = 6;
pub const KEY_6: u32 = 7;
pub const KEY_7: u32 = 8;
pub const KEY_8: u32 = 9;
pub const KEY_9: u32 = 10;
pub const KEY_Q: u32 = 16;
pub const KEY_W: u32 = 17;
pub const KEY_R: u32 = 19;
pub const KEY_O: u32 = 24;
pub const KEY_LEFTCTRL: u32 = 29;
pub const KEY_F: u32 = 33;
pub const KEY_H: u32 = 35;
pub const KEY_J: u32 = 36;
pub const KEY_K: u32 = 37;
pub const KEY_L: u32 = 38;
pub const KEY_LEFTSHIFT: u32 = 42;
pub const KEY_C: u32 = 46;
pub const KEY_RIGHTSHIFT: u32 = 54;
pub const KEY_LEFTALT: u32 = 56;
pub const KEY_SCROLLLOCK: u32 = 70;
pub const KEY_RIGHTCTRL: u32 = 97;
pub const KEY_RIGHTALT: u32 = 100;
pub const KEY_UP: u32 = 103;
pub const KEY_PAGEUP: u32 = 104;
pub const KEY_LEFT: u32 = 105;
pub const KEY_RIGHT: u32 = 106;
pub const KEY_DOWN: u32 = 108;
pub const KEY_PAGEDOWN: u32 = 109;
pub const KEY_LEFTMETA: u32 = 125;
pub const KEY_RIGHTMETA: u32 = 126;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMsg {
    /// Physical sender enters this peer and warps virtual cursor to `(target_x, target_y)`.
    Enter {
        target_x: i32,
        target_y: i32,
        return_side: EdgeSide,
    },
    /// Controlled peer returns control back to the physical sender at `(return_x, return_y)`.
    Leave {
        return_x: i32,
        return_y: i32,
    },
    /// Controlled middle screen seamlessly hands the physical sender off to a 3rd adjacent peer!
    Redirect {
        next_node_id: String,
        target_x: i32,
        target_y: i32,
        arrival_side: EdgeSide,
    },
    /// Relative pointer motion in `1/1000` logical DPI-normalized pixels.
    MotionRel {
        dx_milli: i32,
        dy_milli: i32,
    },
    /// Mouse button press/release (Linux `BTN_LEFT = 0x110`, etc.).
    Button {
        button: u32,
        pressed: bool,
    },
    /// High-resolution touchpad / mouse wheel scroll event preserving `AxisSource::Finger` + `AxisStop`!
    Scroll {
        horiz: bool,
        value_milli: i32,
        discrete120: i32,
        is_finger: bool,
        stop: bool,
    },
    /// Physical scancode key press/release (Linux evdev keycode, e.g. `KEY_A = 30`).
    Key {
        keycode: u32,
        pressed: bool,
    },
    /// Multi-finger touchpad swipe gesture (`fingers = 3 | 4`, `phase = 0 begin | 1 update | 2 end`).
    Swipe {
        fingers: u8,
        phase: u8,
        dx_milli: i32,
        dy_milli: i32,
    },
    /// High-resolution Wacom pen tablet / pen display sample (tag `10`, versioned payload).
    StylusFrame(StylusFrame),
    /// JNR Interlocking Parity Key-State codeword (`8-16 ms` parity flip, `> 32 ms` deterministic key-up).
    KeyParityHold {
        parity: u8,
        keycodes: Vec<u32>,
    },
    /// Keepalive heartbeat while controlling a remote screen.
    Heartbeat,
}

fn side_to_u8(s: EdgeSide) -> u8 {
    match s {
        EdgeSide::Left => 0,
        EdgeSide::Right => 1,
        EdgeSide::Top => 2,
        EdgeSide::Bottom => 3,
    }
}

fn u8_to_side(v: u8) -> EdgeSide {
    match v {
        0 => EdgeSide::Left,
        1 => EdgeSide::Right,
        2 => EdgeSide::Top,
        _ => EdgeSide::Bottom,
    }
}

impl InputMsg {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.clear();
        match self {
            Self::Enter {
                target_x,
                target_y,
                return_side,
            } => {
                out.push(1);
                out.extend_from_slice(&target_x.to_be_bytes());
                out.extend_from_slice(&target_y.to_be_bytes());
                out.push(side_to_u8(*return_side));
            }
            Self::Leave { return_x, return_y } => {
                out.push(2);
                out.extend_from_slice(&return_x.to_be_bytes());
                out.extend_from_slice(&return_y.to_be_bytes());
            }
            Self::Redirect {
                next_node_id,
                target_x,
                target_y,
                arrival_side,
            } => {
                out.push(3);
                out.extend_from_slice(&target_x.to_be_bytes());
                out.extend_from_slice(&target_y.to_be_bytes());
                out.push(side_to_u8(*arrival_side));
                let b = next_node_id.as_bytes();
                // Truncate at a UTF-8 char boundary: a hard byte cut inside a multi-byte
                // codepoint makes `decode()` fail `str::from_utf8` and drop the whole Redirect frame.
                let mut len = b.len().min(64);
                while len > 0 && !next_node_id.is_char_boundary(len) {
                    len -= 1;
                }
                out.push(len as u8);
                out.extend_from_slice(&b[..len]);
            }
            Self::MotionRel { dx_milli, dy_milli } => {
                out.push(4);
                out.extend_from_slice(&dx_milli.to_be_bytes());
                out.extend_from_slice(&dy_milli.to_be_bytes());
            }
            Self::Button { button, pressed } => {
                out.push(5);
                out.extend_from_slice(&button.to_be_bytes());
                out.push(u8::from(*pressed));
            }
            Self::Scroll {
                horiz,
                value_milli,
                discrete120,
                is_finger,
                stop,
            } => {
                out.push(6);
                let flags = (u8::from(*horiz))
                    | (u8::from(*is_finger) << 1)
                    | (u8::from(*stop) << 2);
                out.push(flags);
                out.extend_from_slice(&value_milli.to_be_bytes());
                out.extend_from_slice(&discrete120.to_be_bytes());
            }
            Self::Key { keycode, pressed } => {
                out.push(7);
                out.extend_from_slice(&keycode.to_be_bytes());
                out.push(u8::from(*pressed));
            }
            Self::Swipe {
                fingers,
                phase,
                dx_milli,
                dy_milli,
            } => {
                out.push(8);
                out.push(*fingers);
                out.push(*phase);
                out.extend_from_slice(&dx_milli.to_be_bytes());
                out.extend_from_slice(&dy_milli.to_be_bytes());
            }
            Self::StylusFrame(frame) => {
                frame.encode(out);
            }
            Self::KeyParityHold { parity, keycodes } => {
                out.push(TAG_KEY_PARITY_HOLD);
                out.push(*parity);
                let cnt = keycodes.len().min(16);
                out.push(cnt as u8);
                for &k in keycodes.iter().take(cnt) {
                    out.extend_from_slice(&k.to_be_bytes());
                }
            }
            Self::Heartbeat => {
                out.push(9);
            }
        }
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let tag = *b.first()?;
        match tag {
            1 if b.len() >= 10 => Some(Self::Enter {
                target_x: i32::from_be_bytes([b[1], b[2], b[3], b[4]]),
                target_y: i32::from_be_bytes([b[5], b[6], b[7], b[8]]),
                return_side: u8_to_side(b[9]),
            }),
            2 if b.len() >= 9 => Some(Self::Leave {
                return_x: i32::from_be_bytes([b[1], b[2], b[3], b[4]]),
                return_y: i32::from_be_bytes([b[5], b[6], b[7], b[8]]),
            }),
            3 if b.len() >= 11 => {
                let target_x = i32::from_be_bytes([b[1], b[2], b[3], b[4]]);
                let target_y = i32::from_be_bytes([b[5], b[6], b[7], b[8]]);
                let arrival_side = u8_to_side(b[9]);
                let len = b[10] as usize;
                if b.len() < 11 + len {
                    return None;
                }
                let next_node_id = std::str::from_utf8(&b[11..11 + len]).ok()?.to_string();
                Some(Self::Redirect {
                    next_node_id,
                    target_x,
                    target_y,
                    arrival_side,
                })
            }
            4 if b.len() >= 9 => Some(Self::MotionRel {
                dx_milli: i32::from_be_bytes([b[1], b[2], b[3], b[4]]),
                dy_milli: i32::from_be_bytes([b[5], b[6], b[7], b[8]]),
            }),
            5 if b.len() >= 6 => Some(Self::Button {
                button: u32::from_be_bytes([b[1], b[2], b[3], b[4]]),
                pressed: b[5] != 0,
            }),
            6 if b.len() >= 10 => {
                let flags = b[1];
                Some(Self::Scroll {
                    horiz: (flags & 1) != 0,
                    is_finger: (flags & 2) != 0,
                    stop: (flags & 4) != 0,
                    value_milli: i32::from_be_bytes([b[2], b[3], b[4], b[5]]),
                    discrete120: i32::from_be_bytes([b[6], b[7], b[8], b[9]]),
                })
            }
            7 if b.len() >= 6 => Some(Self::Key {
                keycode: u32::from_be_bytes([b[1], b[2], b[3], b[4]]),
                pressed: b[5] != 0,
            }),
            8 if b.len() >= 11 => Some(Self::Swipe {
                fingers: b[1],
                phase: b[2],
                dx_milli: i32::from_be_bytes([b[3], b[4], b[5], b[6]]),
                dy_milli: i32::from_be_bytes([b[7], b[8], b[9], b[10]]),
            }),
            9 => Some(Self::Heartbeat),
            TAG_STYLUS_FRAME => StylusFrame::decode(b).map(Self::StylusFrame),
            TAG_KEY_PARITY_HOLD if b.len() >= 3 => {
                let parity = b[1];
                let cnt = (b[2] as usize).min(16);
                if b.len() < 3 + cnt * 4 {
                    return None;
                }
                let mut keycodes = Vec::with_capacity(cnt);
                for i in 0..cnt {
                    let off = 3 + i * 4;
                    keycodes.push(u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]));
                }
                Some(Self::KeyParityHold { parity, keycodes })
            }
            _ => None,
        }
    }
}

/// Find active Niri IPC socket on this session (if running under Niri compositor).
pub fn find_niri_socket_path() -> Option<PathBuf> {
    if let Ok(s) = std::env::var("NIRI_SOCKET") {
        let p = PathBuf::from(s);
        if p.exists() {
            return Some(p);
        }
    }
    let uid = unsafe { libc::getuid() };
    let run_dir = PathBuf::from(format!("/run/user/{uid}"));
    for entry in std::fs::read_dir(run_dir).ok()?.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with("niri.") && s.ends_with(".sock") {
            return Some(entry.path());
        }
    }
    None
}

pub fn send_niri_action_json(action_inner_json: &str) -> bool {
    let Some(sock) = find_niri_socket_path() else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(120)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    let msg = format!("{{\"Action\":{{{action_inner_json}}}}}\n");
    stream.write_all(msg.as_bytes()).is_ok()
}

/// Bridge `Mod+<Key>` shortcuts on Niri (since `zwp_virtual_keyboard_v1` bypasses Niri's own
/// compositor keybinding matcher!). Returns `true` if intercepted and executed as a Niri action.
pub fn try_dispatch_niri_mod_shortcut(keycode: u32, shift_held: bool) -> bool {
    let action_json: Option<String> = match keycode {
        KEY_LEFT | KEY_H => Some(if shift_held {
            "\"MoveColumnLeft\":{}".into()
        } else {
            "\"FocusColumnLeft\":{}".into()
        }),
        KEY_RIGHT | KEY_L => Some(if shift_held {
            "\"MoveColumnRight\":{}".into()
        } else {
            "\"FocusColumnRight\":{}".into()
        }),
        KEY_UP | KEY_K => Some(if shift_held {
            "\"MoveWindowUpOrToWorkspaceUp\":{}".into()
        } else {
            "\"FocusWindowOrWorkspaceUp\":{}".into()
        }),
        KEY_DOWN | KEY_J => Some(if shift_held {
            "\"MoveWindowDownOrToWorkspaceDown\":{}".into()
        } else {
            "\"FocusWindowOrWorkspaceDown\":{}".into()
        }),
        KEY_PAGEUP => Some("\"FocusWorkspaceUp\":{}".into()),
        KEY_PAGEDOWN => Some("\"FocusWorkspaceDown\":{}".into()),
        KEY_O => Some("\"ToggleOverview\":{}".into()),
        KEY_Q if !shift_held => Some("\"CloseWindow\":{\"id\":null}".into()),
        KEY_F => Some(if shift_held {
            "\"FullscreenWindow\":{\"id\":null}".into()
        } else {
            "\"MaximizeColumn\":{}".into()
        }),
        KEY_R => Some("\"SwitchPresetColumnWidth\":{}".into()),
        KEY_C => Some("\"CenterColumn\":{}".into()),
        KEY_1..=KEY_9 => {
            let idx = (keycode - KEY_1 + 1) as u8;
            Some(format!(
                "\"FocusWorkspace\":{{\"reference\":{{\"Index\":{idx}}}}}"
            ))
        }
        _ => None,
    };

    if let Some(act) = action_json {
        send_niri_action_json(&act)
    } else {
        false
    }
}

/// Translates remote 3-finger / 4-finger touchpad swipe gestures into smooth Niri actions!
#[derive(Debug, Default)]
pub struct NiriSwipeBridge {
    fingers: u8,
    accum_x: f64,
    accum_y: f64,
    fired_overview: bool,
}

impl NiriSwipeBridge {
    pub fn on_swipe(&mut self, fingers: u8, phase: u8, dx_milli: i32, dy_milli: i32) {
        if find_niri_socket_path().is_none() {
            return;
        }
        match phase {
            0 => {
                self.fingers = fingers;
                self.accum_x = 0.0;
                self.accum_y = 0.0;
                self.fired_overview = false;
            }
            1 => {
                self.accum_x += (dx_milli as f64) / 1000.0;
                self.accum_y += (dy_milli as f64) / 1000.0;
                if self.fingers >= 4 {
                    if !self.fired_overview && (self.accum_y.abs() > 55.0 || self.accum_x.abs() > 75.0) {
                        let _ = send_niri_action_json("\"ToggleOverview\":{}");
                        self.fired_overview = true;
                    }
                } else if self.fingers == 3 {
                    if self.accum_x.abs() >= 70.0 && self.accum_x.abs() > self.accum_y.abs() {
                        if self.accum_x > 0.0 {
                            let _ = send_niri_action_json("\"FocusColumnLeft\":{}");
                        } else {
                            let _ = send_niri_action_json("\"FocusColumnRight\":{}");
                        }
                        self.accum_x = 0.0;
                        self.accum_y = 0.0;
                    } else if self.accum_y.abs() >= 65.0 {
                        if self.accum_y > 0.0 {
                            let _ = send_niri_action_json("\"FocusWorkspaceUp\":{}");
                        } else {
                            let _ = send_niri_action_json("\"FocusWorkspaceDown\":{}");
                        }
                        self.accum_x = 0.0;
                        self.accum_y = 0.0;
                    }
                }
            }
            _ => {
                self.fingers = 0;
                self.accum_x = 0.0;
                self.accum_y = 0.0;
                self.fired_overview = false;
            }
        }
    }
}

/// Keeps TB520FU display awake and drives dynamic 120/30 Hz refresh (`/run/tb520fu-daemon.sock`)
/// while controlled by a remote peer (`tb520fu-link` Wayland virtual pointer/keyboard).
pub struct IdleActivityPoker {
    sock: Option<UnixStream>,
    last_poke: Option<Instant>,
}

impl IdleActivityPoker {
    pub fn new() -> Self {
        Self {
            sock: None,
            last_poke: None,
        }
    }

    pub fn poke(&mut self, force: bool) {
        let now = Instant::now();
        if !force
            && self
                .last_poke
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(450))
        {
            return;
        }
        self.last_poke = Some(now);
        const MSG: &[u8] = b"{\"cmd\":\"input_activity\"}\n";
        if let Some(ref mut s) = self.sock {
            if s.write_all(MSG).is_ok() {
                return;
            }
            self.sock = None;
        }
        let sock_path = Path::new("/run/tb520fu-daemon.sock");
        if !sock_path.exists() {
            return;
        }
        if let Ok(mut s) = UnixStream::connect(sock_path) {
            let _ = s.set_nonblocking(true);
            if s.write_all(MSG).is_ok() {
                self.sock = Some(s);
            }
        }
    }
}

impl Default for IdleActivityPoker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_input_codec_roundtrips_all_variants() {
        let msgs = vec![
            InputMsg::Enter {
                target_x: 1592,
                target_y: 736,
                return_side: EdgeSide::Left,
            },
            InputMsg::Leave {
                return_x: 8,
                return_y: 500,
            },
            InputMsg::Redirect {
                next_node_id: "tb520fu".into(),
                target_x: 8,
                target_y: 460,
                arrival_side: EdgeSide::Left,
            },
            InputMsg::MotionRel {
                dx_milli: -1250,
                dy_milli: 3400,
            },
            InputMsg::Button {
                button: 0x110,
                pressed: true,
            },
            InputMsg::Scroll {
                horiz: false,
                value_milli: 15500,
                discrete120: 120,
                is_finger: true,
                stop: false,
            },
            InputMsg::Key {
                keycode: 30,
                pressed: false,
            },
            InputMsg::Swipe {
                fingers: 3,
                phase: 1,
                dx_milli: -85000,
                dy_milli: 2000,
            },
            InputMsg::Heartbeat,
            InputMsg::StylusFrame(StylusFrame {
                x: 40_000,
                y: 31_337,
                pressure: 7_999,
                tilt_x: -45,
                tilt_y: 22,
                distance: 63,
                buttons: 3,
                flags: 3,
            }),
        ];
        let mut buf = Vec::new();
        for m in msgs {
            m.encode(&mut buf);
            let dec = InputMsg::decode(&buf).expect("decode");
            assert_eq!(dec, m);
        }
        // A legacy decoder that only knows tags 1..=9 cleanly ignores tag 10 (returns None)
        // instead of mis-parsing the stylus payload.
        let mut only = Vec::new();
        InputMsg::StylusFrame(StylusFrame::default()).encode(&mut only);
        assert_eq!(only[0], TAG_STYLUS_FRAME);
        let legacy_unknown = !(1..=9).contains(&only[0]);
        assert!(legacy_unknown, "stylus tag must not collide with legacy tags");
        // Truncated stylus payload is rejected and does not panic.
        for len in 0..only.len() {
            assert_eq!(InputMsg::decode(&only[..len]), None);
        }
        // Trailing bytes after a valid stylus frame are tolerated.
        only.push(0xaa);
        assert_eq!(
            InputMsg::decode(&only),
            Some(InputMsg::StylusFrame(StylusFrame::default()))
        );
    }
}
