// SPDX-License-Identifier: MIT
//! Wire protocols & authenticated Unix socket helpers shared across
//! `tb520fu-safetyd`, `tb520fu-tuned`, and the `tb520fu-daemon ctl` CLI.
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::power_key::active_seat0_uid;

/// Public policy/desktop IPC socket exposed by `tb520fu-tuned` (`0660 root:video` + `SO_PEERCRED`).
/// Kept at `/run/tb520fu-daemon.sock` for zero-breakage compatibility with Niri EDR, Shell,
/// Settings, OSK, and `tb520fu-daemon ctl`.
pub const SOCK_PATH: &str = "/run/tb520fu-daemon.sock";

/// Internal root-only hardware safety IPC socket exposed by `tb520fu-safetyd` (`0600 root:root`).
pub const SAFETY_SOCK_PATH: &str = "/run/tb520fu-safetyd.sock";

pub const MAX_IPC_CLIENTS: usize = 32;
pub const MAX_IPC_LINE_BYTES: usize = 16 * 1024;

fn default_max_hbm() -> u8 {
    2
}

fn default_hbm_gain() -> f64 {
    1.0
}

fn default_balanced_str() -> String {
    "balanced".into()
}

/// Internal root-only requests handled exclusively by `tb520fu-safetyd`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum SafetyReq {
    Status,
    SetChargeLimit { limit: u8 },
    SetBatteryMaintenance { enabled: bool },
    SetTorch { enabled: bool },
    ToggleTorch,
    PowerOff,
    Reboot,
    RebootAndroid,
}

/// Live hardware safety & pen-dock telemetry served by `tb520fu-safetyd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyStatus {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub torch: bool,
    pub charge_limit: u8,
    #[serde(default)]
    pub battery_maintenance: bool,
    #[serde(default)]
    pub battery_cv_mv: i32,
    pub pen_docked: bool,
    #[serde(default)]
    pub pen_hall_ready: bool,
    pub pen_tx: bool,
    #[serde(default)]
    pub pen_charging: bool,
    pub pen_level: i32,
    pub pen_iin_ma: i32,
    #[serde(default)]
    pub panel_on: bool,
    #[serde(default)]
    pub resume_seq: u64,
}

impl Default for SafetyStatus {
    fn default() -> Self {
        Self {
            ok: false,
            error: Some("tb520fu-safetyd unavailable".into()),
            torch: false,
            charge_limit: 90,
            battery_maintenance: false,
            battery_cv_mv: 0,
            pen_docked: false,
            pen_hall_ready: false,
            pen_tx: false,
            pen_charging: false,
            pen_level: -1,
            pen_iin_ma: 0,
            panel_on: true,
            resume_seq: 0,
        }
    }
}

pub fn call_safetyd(req: &SafetyReq) -> Result<SafetyStatus, String> {
    let mut s = UnixStream::connect(SAFETY_SOCK_PATH)
        .map_err(|e| format!("connect {SAFETY_SOCK_PATH}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(1000)));
    let mut js = serde_json::to_string(req).map_err(|e| e.to_string())?;
    js.push('\n');
    s.write_all(js.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s);
    let mut reply = String::new();
    let n = read_bounded_line(&mut reader, &mut reply, MAX_IPC_LINE_BYTES)?;
    if n == 0 {
        return Err("empty reply from tb520fu-safetyd".into());
    }
    serde_json::from_str(&reply).map_err(|e| e.to_string())
}

/// Public desktop/policy requests accepted on `/run/tb520fu-daemon.sock` (`tb520fu-tuned`).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonReq {
    Status,
    SetAutobright { enabled: bool },
    SetBrightness { percent: u8 },
    SetHbm { level: u8 },
    Edr {
        raw: Option<i64>,
        #[serde(default)]
        hbm: u8,
        #[serde(default)]
        persist: bool,
    },
    SetTorch { enabled: bool },
    ToggleTorch,
    SetChargeLimit { limit: u8 },
    SetBatteryMaintenance { enabled: bool },
    SetHighRefresh { enabled: bool },
    Haptic {
        side: String,
        strength: u16,
        duration_ms: u16,
    },
    GpuBoost {
        duration_ms: u16,
    },
    /// Synthetic user input activity (e.g. side-by-side remote pointer/keyboard)
    /// so dynamic refresh ramps 30 -> 120 Hz and EAS interactive boost fires.
    InputActivity,
    SetPowerProfile {
        profile: String,
    },
    SetWaydroidActive {
        active: bool,
    },
    PowerOff,
    Reboot,
    RebootAndroid,
    /// Deprecated/removed root `nmcli` path: retained only so old clients receive an explicit error.
    WifiRescan,
    WifiConnect {
        #[allow(dead_code)]
        ssid: String,
        #[allow(dead_code)]
        #[serde(default)]
        password: Option<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub autobright: bool,
    pub lux: f64,
    pub factor: f64,
    pub brightness_pct: u8,
    #[serde(default)]
    pub brightness_raw: i64,
    #[serde(default)]
    pub backlight_raw: i64,
    #[serde(default)]
    pub max_brightness: i64,
    #[serde(default)]
    pub edr: bool,
    #[serde(default)]
    pub hbm: u8,
    #[serde(default = "default_max_hbm")]
    pub max_hbm: u8,
    #[serde(default = "default_hbm_gain")]
    pub hbm_gain: f64,
    #[serde(default)]
    pub hbm_throttled: bool,
    pub torch: bool,
    pub charge_limit: u8,
    #[serde(default)]
    pub battery_maintenance: bool,
    #[serde(default)]
    pub battery_cv_mv: i32,
    #[serde(default = "default_balanced_str")]
    pub power_profile: String,
    #[serde(default)]
    pub skin_temp_c: f32,
    #[serde(default)]
    pub cpu_temp_c: f32,
    #[serde(default)]
    pub thermal_throttled: bool,
    #[serde(default)]
    pub eas_enabled: bool,
    #[serde(default)]
    pub uclamp_enabled: bool,
    #[serde(default)]
    pub bypass_active: bool,
    pub pen_docked: bool,
    pub pen_tx: bool,
    #[serde(default)]
    pub pen_charging: bool,
    pub pen_level: i32,
    pub pen_iin_ma: i32,
    #[serde(default)]
    pub pen_hover: bool,
    #[serde(default)]
    pub pen_action_seq: u64,
    #[serde(default)]
    pub pen_action_code: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTier {
    Root,
    DesktopUser,
    Greeter,
    Denied,
}

pub fn lookup_group_gid(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0u8; 4096];
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::group = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getgrnam_r(
                cname.as_ptr(),
                &mut grp,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == libc::ERANGE && buf.len() < 65_536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return if rc == 0 && !res.is_null() {
            Some(grp.gr_gid)
        } else {
            None
        };
    }
}

fn lookup_uid_name_and_gid(uid: u32) -> Option<(String, u32)> {
    let mut buf = vec![0u8; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == libc::ERANGE && buf.len() < 65_536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || res.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .into_owned();
        return Some((name, pwd.pw_gid));
    }
}

fn uid_in_group(uid: u32, group_name: &str) -> bool {
    let Some((username, primary_gid)) = lookup_uid_name_and_gid(uid) else {
        return false;
    };
    if lookup_group_gid(group_name) == Some(primary_gid) {
        return true;
    }
    let Ok(group_txt) = fs::read_to_string("/etc/group") else {
        return false;
    };
    for line in group_txt.lines() {
        let mut parts = line.split(':');
        let Some(gname) = parts.next() else {
            continue;
        };
        if gname != group_name {
            continue;
        }
        let _pw = parts.next();
        let _gid = parts.next();
        if let Some(members) = parts.next() {
            if members.split(',').any(|m| m.trim() == username) {
                return true;
            }
        }
    }
    false
}

fn is_greeter_uid(uid: u32) -> bool {
    lookup_uid_name_and_gid(uid)
        .is_some_and(|(name, _)| name == "_greetd" || name == "greeter")
}

pub fn peer_uid_raw<S: AsRawFd>(stream: &S) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        Some(cred.uid)
    } else {
        None
    }
}

pub fn peer_tier<S: AsRawFd>(stream: &S) -> (PeerTier, u32) {
    let Some(uid) = peer_uid_raw(stream) else {
        return (PeerTier::Denied, u32::MAX);
    };
    if uid == 0 {
        return (PeerTier::Root, uid);
    }
    let active_uid = active_seat0_uid();
    if is_greeter_uid(uid) {
        if active_uid == Some(uid) || active_uid.is_none() {
            return (PeerTier::Greeter, uid);
        }
        return (PeerTier::Denied, uid);
    }
    if uid >= 1000 && (active_uid == Some(uid) || uid_in_group(uid, "sudo")) {
        return (PeerTier::DesktopUser, uid);
    }
    (PeerTier::Denied, uid)
}

pub fn request_allowed(tier: PeerTier, req: &DaemonReq) -> bool {
    match tier {
        PeerTier::Root => true,
        // Exhaustive allowlist: new DaemonReq variants must be explicitly classified.
        PeerTier::DesktopUser => match req {
            DaemonReq::Status
            | DaemonReq::SetAutobright { .. }
            | DaemonReq::SetBrightness { .. }
            | DaemonReq::SetHbm { .. }
            | DaemonReq::Edr { .. }
            | DaemonReq::SetTorch { .. }
            | DaemonReq::ToggleTorch
            | DaemonReq::SetChargeLimit { .. }
            | DaemonReq::SetBatteryMaintenance { .. }
            | DaemonReq::SetHighRefresh { .. }
            | DaemonReq::Haptic { .. }
            | DaemonReq::GpuBoost { .. }
            | DaemonReq::InputActivity
            | DaemonReq::SetPowerProfile { .. }
            | DaemonReq::SetWaydroidActive { .. }
            | DaemonReq::PowerOff
            | DaemonReq::Reboot
            | DaemonReq::RebootAndroid => true,
            DaemonReq::WifiRescan | DaemonReq::WifiConnect { .. } => false,
        },
        // Greeter (_greetd) never needs HDR/HBM EDR override.
        PeerTier::Greeter => matches!(
            req,
            DaemonReq::Status
                | DaemonReq::SetBrightness { .. }
                | DaemonReq::Haptic { .. }
                | DaemonReq::GpuBoost { .. }
                | DaemonReq::InputActivity
        ),
        PeerTier::Denied => false,
    }
}

pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> Result<usize, String> {
    buf.clear();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_line(buf).map_err(|e| e.to_string())?;
    if n > max_bytes {
        buf.clear();
        return Err("IPC request exceeds maximum line length".into());
    }
    Ok(n)
}

pub struct ClientSlotGuard(pub Arc<AtomicUsize>);
impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn wake_eventfd(fd: i32) {
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn peer_tier_acl_restricts_greeter_and_blocks_wifi_and_denied() {
        let greeter_ok = [
            DaemonReq::Status,
            DaemonReq::SetBrightness { percent: 50 },
            DaemonReq::Haptic {
                side: "both".into(),
                duration_ms: 15,
                strength: 16000,
            },
            DaemonReq::GpuBoost { duration_ms: 300 },
        ];
        for req in &greeter_ok {
            assert!(request_allowed(PeerTier::Root, req));
            assert!(request_allowed(PeerTier::DesktopUser, req));
            assert!(request_allowed(PeerTier::Greeter, req));
            assert!(!request_allowed(PeerTier::Denied, req));
        }

        let desktop_only = [
            DaemonReq::SetAutobright { enabled: true },
            DaemonReq::SetHbm { level: 1 },
            DaemonReq::Edr {
                raw: None,
                hbm: 0,
                persist: false,
            },
            DaemonReq::SetTorch { enabled: true },
            DaemonReq::ToggleTorch,
            DaemonReq::SetChargeLimit { limit: 90 },
            DaemonReq::SetBatteryMaintenance { enabled: true },
            DaemonReq::SetHighRefresh { enabled: false },
            DaemonReq::SetPowerProfile {
                profile: "balanced".into(),
            },
            DaemonReq::SetWaydroidActive { active: true },
            DaemonReq::PowerOff,
            DaemonReq::Reboot,
            DaemonReq::RebootAndroid,
        ];
        for req in &desktop_only {
            assert!(request_allowed(PeerTier::Root, req));
            assert!(request_allowed(PeerTier::DesktopUser, req));
            assert!(!request_allowed(PeerTier::Greeter, req));
            assert!(!request_allowed(PeerTier::Denied, req));
        }

        let removed_wifi = [
            DaemonReq::WifiRescan,
            DaemonReq::WifiConnect {
                ssid: "test".into(),
                password: Some("secret".into()),
            },
        ];
        for req in &removed_wifi {
            assert!(!request_allowed(PeerTier::DesktopUser, req));
            assert!(!request_allowed(PeerTier::Greeter, req));
            assert!(!request_allowed(PeerTier::Denied, req));
        }
    }

    #[test]
    fn read_bounded_line_accepts_normal_and_rejects_oversized_payload() {
        let mut r = BufReader::new(Cursor::new(b"{\"cmd\":\"status\"}\n".to_vec()));
        let mut line = String::new();
        let n = read_bounded_line(&mut r, &mut line, MAX_IPC_LINE_BYTES).unwrap();
        assert!(n > 0);
        assert_eq!(line.trim(), "{\"cmd\":\"status\"}");

        let huge = vec![b'a'; MAX_IPC_LINE_BYTES + 64];
        let mut r_huge = BufReader::new(Cursor::new(huge));
        let mut line_huge = String::new();
        let err = read_bounded_line(&mut r_huge, &mut line_huge, MAX_IPC_LINE_BYTES).unwrap_err();
        assert!(err.contains("exceeds maximum line length"));
    }

    #[test]
    fn safety_req_and_status_roundtrip() {
        let req = SafetyReq::SetChargeLimit { limit: 90 };
        let js = serde_json::to_string(&req).unwrap();
        let back: SafetyReq = serde_json::from_str(&js).unwrap();
        assert!(matches!(back, SafetyReq::SetChargeLimit { limit: 90 }));

        let st = SafetyStatus::default();
        let js2 = serde_json::to_string(&st).unwrap();
        let back2: SafetyStatus = serde_json::from_str(&js2).unwrap();
        assert_eq!(back2.charge_limit, 90);
        assert!(!back2.ok);
    }

    #[test]
    fn g7_acl_denies_greeter_edr_and_enforces_explicit_allowlist() {
        assert!(!request_allowed(
            PeerTier::Greeter,
            &DaemonReq::Edr {
                raw: Some(2047),
                hbm: 2,
                persist: true,
            }
        ));
        assert!(request_allowed(PeerTier::Greeter, &DaemonReq::Status));
        assert!(!request_allowed(PeerTier::DesktopUser, &DaemonReq::WifiRescan));
        assert!(!request_allowed(PeerTier::Denied, &DaemonReq::Status));
    }
}
