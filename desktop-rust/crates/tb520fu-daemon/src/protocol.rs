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
use crate::thermal::ThermalReport;

/// Public policy/desktop IPC socket exposed by `tb520fu-tuned` (`0660 root:video` + `SO_PEERCRED`).
/// Kept at `/run/tb520fu-daemon.sock` for zero-breakage compatibility with Niri EDR, Shell,
/// Settings, OSK, and `tb520fu-daemon ctl`.
pub const SOCK_PATH: &str = "/run/tb520fu-daemon.sock";

/// Internal root-only hardware safety IPC socket exposed by `tb520fu-safetyd` (`0600 root:root`).
pub const SAFETY_SOCK_PATH: &str = "/run/tb520fu-safetyd.sock";
/// Declarative minimal board hardware safety daemon socket on V2 `@arch` / `@debian-gnome`.
pub const HWD_SOCK_PATH: &str = "/run/tb520fu/hwd.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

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
    /// Dual-tone lamp (`white:flash-1` cool + `yellow:flash-0` warm): total brightness
    /// `0..=100 %` plus optional Kelvin colour temperature (`None` keeps the current CCT,
    /// default `5000 K` = B2 `awb_initialCCT`). `brightness_pct == 0` turns the lamp off.
    SetLamp {
        brightness_pct: u8,
        #[serde(default)]
        cct_k: Option<u16>,
    },
    /// Camera/document-scan pre-flash: metering pulse then optional main pulse, followed
    /// by a cooldown. Durations are clamped server-side (`dual_led::MAX_*FLASH_MS`).
    Preflash {
        #[serde(default)]
        preflash_ms: Option<u16>,
        #[serde(default)]
        main_ms: Option<u16>,
        #[serde(default)]
        cct_k: Option<u16>,
        #[serde(default)]
        brightness_pct: Option<u8>,
    },
    CancelPreflash,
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
    /// Multi-probe PMIC NTC guard report (USB-C, UFS, skin/quiet, camera flash, WLAN).
    #[serde(default)]
    pub thermal: Option<ThermalReport>,
    /// Convenience mirror of `thermal.charge_blocked` for pre-thermal clients.
    #[serde(default)]
    pub charge_blocked: bool,
    /// Dual-tone lamp request (0..=100 %), unaffected by the thermal cap.
    #[serde(default)]
    pub lamp_level_pct: u8,
    /// Requested lamp colour temperature in Kelvin.
    #[serde(default = "default_lamp_cct_k")]
    pub lamp_cct_k: u16,
    /// Cool-white LED (`white:flash-1`) duty written to sysfs (0..=255).
    #[serde(default)]
    pub lamp_cool: u8,
    /// Warm-yellow LED (`yellow:flash-0`) duty written to sysfs (0..=255).
    #[serde(default)]
    pub lamp_warm: u8,
    /// Thermal derate cap applied (100 nominal / 50 warning / 0 critical / 50 fault).
    #[serde(default = "default_lamp_cap_pct")]
    pub lamp_cap_pct: u8,
    /// Flash NTC latch state: `nominal` / `warning` / `critical` / `sensor_fault`.
    #[serde(default = "default_flash_state")]
    pub flash_state: String,
    /// Camera flash NTC (`pm8550_cam_flash_therm`) reading in degrees Celsius, if sampled.
    #[serde(default)]
    pub flash_temp_c: Option<f64>,
    /// True while a pre-flash/main pulse is in flight.
    #[serde(default)]
    pub preflash_active: bool,
    /// `idle` / `preflash` / `main` / `cooldown`.
    #[serde(default = "default_preflash_phase")]
    pub preflash_phase: String,
}

fn default_lamp_cct_k() -> u16 {
    crate::dual_led::DEFAULT_CCT_K
}

fn default_lamp_cap_pct() -> u8 {
    100
}

fn default_flash_state() -> String {
    "nominal".into()
}

fn default_preflash_phase() -> String {
    "idle".into()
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
            thermal: None,
            charge_blocked: false,
            lamp_level_pct: 0,
            lamp_cct_k: default_lamp_cct_k(),
            lamp_cool: 0,
            lamp_warm: 0,
            lamp_cap_pct: 100,
            flash_state: default_flash_state(),
            flash_temp_c: None,
            preflash_active: false,
            preflash_phase: default_preflash_phase(),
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
    /// Dual-tone lamp brightness/CCT (mirrors `SafetyReq::SetLamp`).
    SetLamp {
        brightness_pct: u8,
        #[serde(default)]
        cct_k: Option<u16>,
    },
    /// Camera/document-scan pre-flash pulse (mirrors `SafetyReq::Preflash`).
    Preflash {
        #[serde(default)]
        preflash_ms: Option<u16>,
        #[serde(default)]
        main_ms: Option<u16>,
        #[serde(default)]
        cct_k: Option<u16>,
        #[serde(default)]
        brightness_pct: Option<u8>,
    },
    CancelPreflash,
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
    /// Dolby sound-field front-end profile switch (C2).  Either field may be omitted to
    /// keep the current value; the daemon answers with the resolved `field_profile` and
    /// writes a zero-pop parameter morph plan for the user-session applier.
    SetFieldProfile {
        #[serde(default)]
        orientation: Option<String>,
        #[serde(default)]
        scene: Option<String>,
    },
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
    /// Active Dolby sound-field profile (e.g. `landscape-music`) reported by C2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_profile: Option<String>,
    /// Dual-tone lamp state mirrored from `tb520fu-safetyd`.
    #[serde(default)]
    pub lamp_level_pct: u8,
    #[serde(default = "default_lamp_cct_k")]
    pub lamp_cct_k: u16,
    #[serde(default)]
    pub lamp_cool: u8,
    #[serde(default)]
    pub lamp_warm: u8,
    #[serde(default = "default_lamp_cap_pct")]
    pub lamp_cap_pct: u8,
    #[serde(default = "default_flash_state")]
    pub flash_state: String,
    #[serde(default)]
    pub flash_temp_c: Option<f64>,
    #[serde(default)]
    pub preflash_active: bool,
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
    let Some(target_gid) = lookup_group_gid(group_name) else {
        return false;
    };
    let Some((username, primary_gid)) = lookup_uid_name_and_gid(uid) else {
        return false;
    };
    if primary_gid == target_gid {
        return true;
    }
    let Ok(cname) = CString::new(username) else {
        return false;
    };
    let mut ngroups: libc::c_int = 32;
    let mut groups = vec![0 as libc::gid_t; ngroups as usize];
    let rc = unsafe {
        libc::getgrouplist(
            cname.as_ptr(),
            primary_gid as libc::gid_t,
            groups.as_mut_ptr(),
            &mut ngroups,
        )
    };
    if rc == -1 && ngroups > 0 && (ngroups as usize) <= 1024 {
        groups.resize(ngroups as usize, 0);
        let rc2 = unsafe {
            libc::getgrouplist(
                cname.as_ptr(),
                primary_gid as libc::gid_t,
                groups.as_mut_ptr(),
                &mut ngroups,
            )
        };
        if rc2 < 0 {
            return false;
        }
    } else if rc < 0 {
        return false;
    }
    groups
        .iter()
        .take(ngroups.max(0) as usize)
        .any(|&g| g == target_gid)
}

fn is_greeter_uid(uid: u32) -> bool {
    lookup_uid_name_and_gid(uid)
        .is_some_and(|(name, _)| name == "_greetd" || name == "greeter")
}

pub fn peer_cred_raw<S: AsRawFd>(stream: &S) -> Option<PeerCred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let expected = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let mut len = expected;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 && len == expected && cred.pid > 0 {
        Some(PeerCred {
            pid: cred.pid,
            uid: cred.uid,
            gid: cred.gid,
        })
    } else {
        None
    }
}

pub fn peer_uid_raw<S: AsRawFd>(stream: &S) -> Option<u32> {
    peer_cred_raw(stream).map(|c| c.uid)
}

pub fn peer_tier_with_cred<S: AsRawFd>(stream: &S) -> (PeerTier, Option<PeerCred>) {
    let Some(cred) = peer_cred_raw(stream) else {
        return (PeerTier::Denied, None);
    };
    let uid = cred.uid;
    if uid == 0 {
        return (PeerTier::Root, Some(cred));
    }
    let active_uid = active_seat0_uid();
    if is_greeter_uid(uid) {
        if active_uid == Some(uid) || active_uid.is_none() {
            return (PeerTier::Greeter, Some(cred));
        }
        return (PeerTier::Denied, Some(cred));
    }
    // require active local `seat0` ownership (no remote SSH `sudo`-group bypass).
    if uid >= 1000 && (active_uid == Some(uid) || (active_uid.is_none() && uid_in_group(uid, "video"))) {
        return (PeerTier::DesktopUser, Some(cred));
    }
    (PeerTier::Denied, Some(cred))
}

pub fn peer_tier<S: AsRawFd>(stream: &S) -> (PeerTier, u32) {
    let (tier, cred) = peer_tier_with_cred(stream);
    (tier, cred.map_or(u32::MAX, |c| c.uid))
}

/// Standard Polkit action ID required for privileged system/hardware mutations.
pub fn polkit_action_for_req(req: &DaemonReq) -> Option<&'static str> {
    match req {
        DaemonReq::SetChargeLimit { .. } | DaemonReq::SetBatteryMaintenance { .. } => {
            Some("org.tb520fu.hwd.configure")
        }
        DaemonReq::RebootAndroid => Some("org.tb520fu.hwd.reboot-android"),
        DaemonReq::PowerOff => Some("org.freedesktop.login1.power-off"),
        DaemonReq::Reboot => Some("org.freedesktop.login1.reboot"),
        _ => None,
    }
}

/// Authorize a privileged IPC request via standard Polkit `pkcheck` (bounded 15s timeout).
pub fn authorize_polkit_peer(cred: PeerCred, action_id: &str) -> Result<(), String> {
    if cred.uid == 0 {
        return Ok(());
    }
    let pkcheck = "/usr/bin/pkcheck";
    if !std::path::Path::new(pkcheck).is_file() {
        return Err("Polkit (/usr/bin/pkcheck) unavailable; root required".into());
    }
    let mut child = std::process::Command::new(pkcheck)
        .args([
            "--action-id",
            action_id,
            "--process",
            &cred.pid.to_string(),
            "--allow-user-interaction",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn pkcheck: {e}"))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => {
                return Err(format!(
                    "Polkit denied {action_id} for uid={} pid={} ({st})",
                    cred.uid, cred.pid
                ));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("Polkit authorization timed out for {action_id}"));
                }
                std::thread::sleep(Duration::from_millis(35));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait pkcheck: {e}"));
            }
        }
    }
}

/// Prefer systemd `.socket` activation (`LISTEN_FDS >= 1`, fd 3) so socket creation is atomic and
/// never suffers TOCTOU unlink/chmod races or full-slot cascade restarts.
pub fn acquire_systemd_or_bind_std_listener(
    sock_path: &std::path::Path,
    gid: Option<u32>,
    mode: u32,
) -> Result<std::os::unix::net::UnixListener, String> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::FromRawFd;

    let listen_pid = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok());
    let listen_fds = std::env::var("LISTEN_FDS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if listen_pid == Some(std::process::id()) && listen_fds >= 1 {
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking(fd 3): {e}"))?;
        return Ok(listener);
    }

    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::symlink_metadata(sock_path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink socket path {}", sock_path.display()));
        }
        let _ = fs::remove_file(sock_path);
    }
    let listener = std::os::unix::net::UnixListener::bind(sock_path)
        .map_err(|e| format!("bind {}: {e}", sock_path.display()))?;
    if let Some(g) = gid {
        if let Ok(cpath) = CString::new(sock_path.to_string_lossy().as_bytes()) {
            unsafe {
                let _ = libc::chown(cpath.as_ptr(), 0, g);
            }
        }
    }
    let _ = fs::set_permissions(sock_path, fs::Permissions::from_mode(mode));
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking {}: {e}", sock_path.display()))?;
    Ok(listener)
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
            | DaemonReq::SetLamp { .. }
            | DaemonReq::Preflash { .. }
            | DaemonReq::CancelPreflash
            | DaemonReq::SetChargeLimit { .. }
            | DaemonReq::SetBatteryMaintenance { .. }
            | DaemonReq::SetHighRefresh { .. }
            | DaemonReq::Haptic { .. }
            | DaemonReq::GpuBoost { .. }
            | DaemonReq::InputActivity
            | DaemonReq::SetPowerProfile { .. }
            | DaemonReq::SetWaydroidActive { .. }
            | DaemonReq::SetFieldProfile { .. }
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
            DaemonReq::SetLamp {
                brightness_pct: 60,
                cct_k: Some(4500),
            },
            DaemonReq::Preflash {
                preflash_ms: Some(150),
                main_ms: Some(60),
                cct_k: Some(5000),
                brightness_pct: Some(100),
            },
            DaemonReq::CancelPreflash,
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
        assert!(back2.thermal.is_none() && !back2.charge_blocked);

        // A pre-C7 payload (no thermal fields at all) still deserializes with safe defaults.
        let legacy = r#"{"ok":true,"torch":false,"charge_limit":90,"pen_docked":false,"pen_tx":false,"pen_level":-1,"pen_iin_ma":0}"#;
        let parsed: SafetyStatus = serde_json::from_str(legacy).unwrap();
        assert!(parsed.ok && parsed.thermal.is_none() && !parsed.charge_blocked);

        // And a thermal report survives the roundtrip including the blocked flag.
        let mut with_thermal = SafetyStatus::default();
        let mut rep = crate::thermal::ThermalReport::nominal();
        rep.charge_blocked = true;
        rep.torch_cap_pct = 50;
        with_thermal.thermal = Some(rep.clone());
        with_thermal.charge_blocked = true;
        let js3 = serde_json::to_string(&with_thermal).unwrap();
        let back3: SafetyStatus = serde_json::from_str(&js3).unwrap();
        assert!(back3.charge_blocked);
        assert_eq!(back3.thermal, Some(rep));
    }

    #[test]
    fn dual_led_reqs_roundtrip_and_old_json_stays_compatible() {
        // New requests serialize/deserialize with the same tagged `cmd` wire shape.
        let js = serde_json::to_string(&SafetyReq::SetLamp {
            brightness_pct: 75,
            cct_k: None,
        })
        .unwrap();
        assert!(js.contains("\"cmd\":\"set_lamp\""), "{js}");
        let back: SafetyReq = serde_json::from_str(&js).unwrap();
        assert!(matches!(
            back,
            SafetyReq::SetLamp {
                brightness_pct: 75,
                cct_k: None
            }
        ));

        // `serde(default)` keeps wire compatibility: `cct_k` may be omitted by old callers.
        let compat: SafetyReq =
            serde_json::from_str("{\"cmd\":\"set_lamp\",\"brightness_pct\":40}").unwrap();
        assert!(matches!(
            compat,
            SafetyReq::SetLamp {
                brightness_pct: 40,
                cct_k: None
            }
        ));

        let pf: SafetyReq =
            serde_json::from_str("{\"cmd\":\"preflash\",\"preflash_ms\":120}").unwrap();
        assert!(matches!(
            pf,
            SafetyReq::Preflash {
                preflash_ms: Some(120),
                main_ms: None,
                cct_k: None,
                brightness_pct: None
            }
        ));

        // Old `SetTorch` / `ToggleTorch` payloads are untouched.
        let old: SafetyReq = serde_json::from_str("{\"cmd\":\"set_torch\",\"enabled\":true}").unwrap();
        assert!(matches!(old, SafetyReq::SetTorch { enabled: true }));
        let old_toggle: SafetyReq =
            serde_json::from_str("{\"cmd\":\"toggle_torch\"}").unwrap();
        assert!(matches!(old_toggle, SafetyReq::ToggleTorch));

        // A pre-C3 safetyd JSON reply (no lamp_* fields) still deserializes with defaults.
        let legacy = r#"{"ok":true,"torch":false,"charge_limit":90,"pen_docked":false,"pen_tx":false,"pen_level":-1,"pen_iin_ma":0}"#;
        let st: SafetyStatus = serde_json::from_str(legacy).unwrap();
        assert_eq!(st.lamp_level_pct, 0);
        assert_eq!(st.lamp_cct_k, 5000);
        assert_eq!(st.lamp_cool, 0);
        assert_eq!(st.lamp_warm, 0);
        assert_eq!(st.lamp_cap_pct, 100);
        assert_eq!(st.flash_state, "nominal");
        assert_eq!(st.flash_temp_c, None);
        assert!(!st.preflash_active);
        assert_eq!(st.preflash_phase, "idle");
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
