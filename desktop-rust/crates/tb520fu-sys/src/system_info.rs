// SPDX-License-Identifier: MIT
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use libloading::Library;
use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

#[derive(Debug, Clone)]
pub struct SystemSummary {
    pub ntp_enabled: bool,
    pub timezone: String,
    pub lang: String,
    pub hostname: String,
    pub current_user: String,
    pub kernel: String,
    pub os_pretty: String,
    pub ram_gb: String,
    pub storage_summary: String,
    pub storage_tool_label: String,
}

impl Default for SystemSummary {
    fn default() -> Self {
        Self {
            ntp_enabled: true,
            timezone: "Asia/Shanghai".into(),
            lang: "zh_CN.UTF-8".into(),
            hostname: "yoga-tb520fu".into(),
            current_user: "debian".into(),
            kernel: "7.3.3".into(),
            os_pretty: "Debian GNU/Linux 13 (trixie)".into(),
            ram_gb: "16 GB".into(),
            storage_summary: "—".into(),
            storage_tool_label: String::new(),
        }
    }
}

pub const COMMON_TIMEZONES: &[&str] = &[
    "Asia/Shanghai",
    "Asia/Hong_Kong",
    "Asia/Taipei",
    "Asia/Tokyo",
    "Asia/Singapore",
    "Europe/London",
    "Europe/Berlin",
    "America/Los_Angeles",
    "America/New_York",
    "UTC",
];

pub fn current_username() -> String {
    // Always trust the kernel UID -> passwd lookup before `$USER` so an untrusted
    // environment variable cannot redirect PAM auth or password operations.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            let name = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
            if !name.is_empty() {
                return name;
            }
        }
    }
    if let Ok(u) = std::env::var("USER") {
        if !u.trim().is_empty() {
            return u.trim().to_string();
        }
    }
    "debian".into()
}

fn has_bin(name: &str) -> bool {
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in path_env.split(':') {
            if !dir.is_empty() && Path::new(dir).join(name).is_file() {
                return true;
            }
        }
    }
    false
}

fn detect_storage_tool() -> Option<(&'static str, &'static [&'static str], &'static str)> {
    if has_bin("baobab") {
        return Some(("baobab", &["/"], "磁盘分析 ↗"));
    }
    if has_bin("nautilus") {
        return Some(("nautilus", &[], "打开文件 ↗"));
    }
    if has_bin("thunar") {
        return Some(("thunar", &[], "打开文件 ↗"));
    }
    if has_bin("foot") {
        return Some((
            "foot",
            &[
                "-T",
                "磁盘存储占用",
                "sh",
                "-c",
                "df -hT / /boot 2>/dev/null; echo ''; du -xhd1 ~ 2>/dev/null | sort -hr | head -n 16; echo ''; read -p '按回车关闭…' _",
            ],
            "存储详情 ↗",
        ));
    }
    None
}

pub fn launch_storage_analyzer() -> bool {
    let Some((bin, args, _)) = detect_storage_tool() else {
        return false;
    };
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn read_kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "Linux".into())
}

fn read_os_pretty() -> String {
    if let Ok(raw) = fs::read_to_string("/etc/os-release") {
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                return v.trim_matches('"').to_string();
            }
        }
    }
    "Debian GNU/Linux 13".into()
}

fn read_ram_gb() -> String {
    if let Ok(raw) = fs::read_to_string("/proc/meminfo") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<u64>() {
                        let gib = (kb as f64) / (1024.0 * 1024.0);
                        return format!("{:.0} GB LPDDR5X", gib.round());
                    }
                }
            }
        }
    }
    "16 GB".into()
}

fn read_root_storage() -> String {
    unsafe {
        let Ok(cpath) = CString::new("/") else {
            return "—".into();
        };
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(cpath.as_ptr(), &mut st) != 0 || st.f_blocks == 0 {
            return "—".into();
        }
        let bsize = st.f_frsize as f64;
        let total_gb = (st.f_blocks as f64 * bsize) / 1e9;
        let avail_gb = (st.f_bavail as f64 * bsize) / 1e9;
        let used_gb = (total_gb - avail_gb).max(0.0);
        format!("已用 {:.1} GB / {:.1} GB", used_gb, total_gb)
    }
}

pub async fn get_system_summary(sys_bus: &zbus::Connection) -> SystemSummary {
    let ntp_enabled = sys_bus
        .call_method(
            Some("org.freedesktop.timedate1"),
            "/org/freedesktop/timedate1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.timedate1", "NTP"),
        )
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(true);

    let timezone = sys_bus
        .call_method(
            Some("org.freedesktop.timedate1"),
            "/org/freedesktop/timedate1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.timedate1", "Timezone"),
        )
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| String::try_from(v).ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Asia/Shanghai".into());

    let lang = sys_bus
        .call_method(
            Some("org.freedesktop.locale1"),
            "/org/freedesktop/locale1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.locale1", "Locale"),
        )
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .and_then(|arr| {
            arr.into_iter()
                .find_map(|e| e.strip_prefix("LANG=").map(ToOwned::to_owned))
        })
        .unwrap_or_else(|| "zh_CN.UTF-8".into());

    let hostname = sys_bus
        .call_method(
            Some("org.freedesktop.hostname1"),
            "/org/freedesktop/hostname1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.hostname1", "StaticHostname"),
        )
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| String::try_from(v).ok())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "yoga-tb520fu".into());

    SystemSummary {
        ntp_enabled,
        timezone,
        lang,
        hostname,
        current_user: current_username(),
        kernel: read_kernel_release(),
        os_pretty: read_os_pretty(),
        ram_gb: read_ram_gb(),
        storage_summary: read_root_storage(),
        storage_tool_label: detect_storage_tool()
            .map(|(_, _, lbl)| lbl.to_string())
            .unwrap_or_default(),
    }
}

pub async fn set_ntp(sys_bus: &zbus::Connection, enabled: bool) -> bool {
    if sys_bus
        .call_method(
            Some("org.freedesktop.timedate1"),
            "/org/freedesktop/timedate1",
            Some("org.freedesktop.timedate1"),
            "SetNTP",
            &(enabled, false),
        )
        .await
        .is_ok()
    {
        return true;
    }
    Command::new("sudo")
        .args(["-n", "timedatectl", "set-ntp", if enabled { "true" } else { "false" }])
        .status()
        .is_ok_and(|s| s.success())
}

pub async fn set_timezone(sys_bus: &zbus::Connection, tz: &str) -> bool {
    if sys_bus
        .call_method(
            Some("org.freedesktop.timedate1"),
            "/org/freedesktop/timedate1",
            Some("org.freedesktop.timedate1"),
            "SetTimezone",
            &(tz, false),
        )
        .await
        .is_ok()
    {
        return true;
    }
    Command::new("sudo")
        .args(["-n", "timedatectl", "set-timezone", tz])
        .status()
        .is_ok_and(|s| s.success())
}

pub async fn set_system_locale(sys_bus: &zbus::Connection, lang: &str) -> bool {
    let entries = vec![format!("LANG={lang}")];
    if sys_bus
        .call_method(
            Some("org.freedesktop.locale1"),
            "/org/freedesktop/locale1",
            Some("org.freedesktop.locale1"),
            "SetLocale",
            &(entries, false),
        )
        .await
        .is_ok()
    {
        return true;
    }
    Command::new("sudo")
        .args(["-n", "localectl", "set-locale", &format!("LANG={lang}")])
        .status()
        .is_ok_and(|s| s.success())
}

pub async fn set_static_hostname(sys_bus: &zbus::Connection, name: &str) -> bool {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if cleaned.is_empty() {
        return false;
    }
    if sys_bus
        .call_method(
            Some("org.freedesktop.hostname1"),
            "/org/freedesktop/hostname1",
            Some("org.freedesktop.hostname1"),
            "SetStaticHostname",
            &(cleaned.as_str(), false),
        )
        .await
        .is_ok()
    {
        return true;
    }
    Command::new("sudo")
        .args(["-n", "hostnamectl", "set-hostname", &cleaned])
        .status()
        .is_ok_and(|s| s.success())
}

// ---------------- PAM Password Verification & Change ----------------

const PAM_SUCCESS: libc::c_int = 0;
const PAM_CONV_ERR: libc::c_int = 19;
const PAM_PROMPT_ECHO_OFF: libc::c_int = 1;

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[repr(C)]
struct PamHandle {
    _priv: [u8; 0],
}

#[repr(C)]
struct PamMessage {
    msg_style: libc::c_int,
    msg: *const libc::c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut libc::c_char,
    resp_retcode: libc::c_int,
}

type PamConvFn = unsafe extern "C" fn(
    num_msg: libc::c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut libc::c_void,
) -> libc::c_int;

#[repr(C)]
struct PamConv {
    conv: PamConvFn,
    appdata_ptr: *mut libc::c_void,
}

unsafe extern "C" fn pam_conv_cb(
    num_msg: libc::c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut libc::c_void,
) -> libc::c_int {
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }
    let pw_cstr = &*(appdata_ptr as *const CString);
    let arr = libc::calloc(num_msg as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
    if arr.is_null() {
        return PAM_CONV_ERR;
    }
    for i in 0..(num_msg as usize) {
        let m_ptr = *msg.add(i);
        if m_ptr.is_null() {
            continue;
        }
        let style = (*m_ptr).msg_style;
        // Only answer silent (ECHO_OFF) prompts with the password; never echo secrets to visible prompts.
        if style == PAM_PROMPT_ECHO_OFF {
            let dup = libc::strdup(pw_cstr.as_ptr());
            if dup.is_null() {
                for j in 0..i {
                    let prev = (*arr.add(j)).resp;
                    if !prev.is_null() {
                        let n = libc::strlen(prev);
                        zeroize_bytes(std::slice::from_raw_parts_mut(prev as *mut u8, n));
                        libc::free(prev as *mut libc::c_void);
                    }
                }
                libc::free(arr as *mut libc::c_void);
                return PAM_CONV_ERR;
            }
            (*arr.add(i)).resp = dup;
            (*arr.add(i)).resp_retcode = 0;
        }
    }
    *resp = arr;
    PAM_SUCCESS
}

fn verify_pam_current_password(username: &str, password: &str) -> Result<(), String> {
    let c_service = CString::new("login").map_err(|e| e.to_string())?;
    let c_user = CString::new(username).map_err(|e| e.to_string())?;
    let c_pw = CString::new(password).map_err(|_| "密码包含非法字符".to_string())?;

    let result = unsafe {
        let lib = Library::new("libpam.so.0").map_err(|e| format!("无法加载 libpam.so.0: {e}"))?;
        let pam_start: libloading::Symbol<
            unsafe extern "C" fn(
                *const libc::c_char,
                *const libc::c_char,
                *const PamConv,
                *mut *mut PamHandle,
            ) -> libc::c_int,
        > = lib.get(b"pam_start\0").map_err(|e| e.to_string())?;
        let pam_authenticate: libloading::Symbol<
            unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> libc::c_int,
        > = lib.get(b"pam_authenticate\0").map_err(|e| e.to_string())?;
        let pam_acct_mgmt: libloading::Symbol<
            unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> libc::c_int,
        > = lib.get(b"pam_acct_mgmt\0").map_err(|e| e.to_string())?;
        let pam_end: libloading::Symbol<
            unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> libc::c_int,
        > = lib.get(b"pam_end\0").map_err(|e| e.to_string())?;

        let conv = PamConv {
            conv: pam_conv_cb,
            appdata_ptr: (&c_pw as *const CString) as *mut libc::c_void,
        };
        let mut pamh: *mut PamHandle = std::ptr::null_mut();
        let rc_start = pam_start(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh);
        if rc_start != PAM_SUCCESS || pamh.is_null() {
            Err("PAM 初始化失败".into())
        } else {
            let rc_auth = pam_authenticate(pamh, 0);
            let rc_final = if rc_auth == PAM_SUCCESS {
                pam_acct_mgmt(pamh, 0)
            } else {
                rc_auth
            };
            let _ = pam_end(pamh, rc_final);
            if rc_auth != PAM_SUCCESS {
                Err("当前密码验证未通过".into())
            } else if rc_final != PAM_SUCCESS {
                Err("账户状态验证未通过（账户可能已锁定或过期）".into())
            } else {
                Ok(())
            }
        }
    };

    let mut pw_bytes = c_pw.into_bytes_with_nul();
    zeroize_bytes(&mut pw_bytes);
    result
}

pub fn change_user_password(current_pw: &str, new_pw: &str) -> Result<(), String> {
    if current_pw.is_empty() {
        return Err("请输入当前锁屏密码".into());
    }
    if new_pw.chars().count() < 4 {
        return Err("新密码至少需要 4 位字符".into());
    }
    if new_pw.contains('\n') || new_pw.contains('\r') || new_pw.contains(':') {
        return Err("新密码不能包含换行或冒号".into());
    }

    let user = current_username();
    verify_pam_current_password(&user, current_pw)?;

    // Strictly use standard `passwd` (enforcing PAM policy) — never fall back to `sudo -n chpasswd`.
    let mut child = Command::new("/usr/bin/passwd")
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法调用 passwd: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = format!("{current_pw}\n{new_pw}\n{new_pw}\n");
        let _ = stdin.write_all(payload.as_bytes());
        unsafe { zeroize_bytes(payload.as_bytes_mut()) };
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&out.stderr)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("Current password") && !l.starts_with("New password") && !l.starts_with("Retype"))
            .last()
            .unwrap_or("")
            .to_string();
        if detail.is_empty() {
            Err("密码更新未成功（请检查密码强度策略）".into())
        } else {
            Err(format!("密码更新未成功: {detail}"))
        }
    }
}


// ---------------- Zero-fork Uptime, Memory & Link/Container Status ----------------

pub fn parse_proc_uptime_secs(raw: &str) -> Option<u64> {
    let secs_f: f64 = raw.split_whitespace().next()?.parse().ok()?;
    if !secs_f.is_finite() || secs_f < 0.0 {
        return None;
    }
    Some(secs_f.floor() as u64)
}

pub fn read_uptime_secs() -> Option<u64> {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| parse_proc_uptime_secs(&s))
}

pub fn format_uptime_human(secs: u64) -> String {
    let (days, hours, mins) = (secs / 86_400, (secs % 86_400) / 3_600, (secs % 3_600) / 60);
    if days > 0 {
        format!("{days} 天 {hours} 小时 {mins:02} 分")
    } else if hours > 0 {
        format!("{hours} 小时 {mins:02} 分")
    } else if mins > 0 {
        format!("{mins} 分钟")
    } else {
        format!("{secs} 秒")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub total_kib: u64,
    pub available_kib: u64,
    pub swap_total_kib: u64,
    pub swap_free_kib: u64,
}

impl MemorySnapshot {
    pub fn total_mib(&self) -> u64 {
        self.total_kib / 1024
    }
    pub fn available_mib(&self) -> u64 {
        self.available_kib / 1024
    }
}

pub fn parse_proc_meminfo(raw: &str) -> Option<MemorySnapshot> {
    let mut total_kib = None;
    let mut avail_kib = None;
    let mut mem_free_kib = 0u64;
    let mut swap_total_kib = 0u64;
    let mut swap_free_kib = 0u64;
    for line in raw.lines() {
        let Some((k, rest)) = line.split_once(':') else { continue };
        let Some(val) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match k.trim() {
            "MemTotal" => total_kib = Some(val),
            "MemAvailable" => avail_kib = Some(val),
            "MemFree" => mem_free_kib = val,
            "SwapTotal" => swap_total_kib = val,
            "SwapFree" => swap_free_kib = val,
            _ => {}
        }
    }
    let total = total_kib.filter(|&t| t > 0)?;
    Some(MemorySnapshot {
        total_kib: total,
        available_kib: avail_kib.unwrap_or(mem_free_kib).min(total),
        swap_total_kib,
        swap_free_kib: swap_free_kib.min(swap_total_kib),
    })
}

pub fn read_memory_snapshot() -> Option<MemorySnapshot> {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_proc_meminfo(&s))
}

/// Zero-fork Link (`usb0`, `lan-mouse`, `tb520fu-clipd`) and Waydroid ZUI container status.
/// Strictly omits private IP addresses, MACs, and authentication tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkAndContainerStatus {
    pub usb_link_present: bool,
    pub usb_link_carrier: bool,
    pub usb_operstate: String,
    pub lan_mouse_active: Option<bool>,
    pub lan_mouse_enabled: Option<bool>,
    pub clipd_active: Option<bool>,
    pub clipd_enabled: Option<bool>,
    pub output_filter: String,
    pub peer_outputs: Vec<String>,
    pub waydroid_zui_unit_active: Option<bool>,
    pub waydroid_container_active: Option<bool>,
    pub waydroid_lxc_running: bool,
    pub zui_kmod_loaded: bool,
}

pub fn parse_output_filter_raw(raw: &str) -> String {
    let t = raw.lines().next().unwrap_or("").trim();
    if t.is_empty() || t.eq_ignore_ascii_case("all") {
        return "all".into();
    }
    if t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        t.to_string()
    } else {
        "all".into()
    }
}

pub fn parse_lan_mouse_outputs_raw(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let name = line
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()
            .unwrap_or("")
            .trim();
        if name.is_empty() || name.starts_with('#') || name.len() > 64 {
            continue;
        }
        if name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !out.iter().any(|x| x == name)
        {
            out.push(name.to_string());
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

pub fn parse_cgroup_procs_active(raw: &str) -> bool {
    raw.lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .any(|pid| pid > 0)
}

pub fn parse_proc_modules_has(raw: &str, module_name: &str) -> bool {
    raw.lines()
        .filter_map(|l| l.split_whitespace().next())
        .any(|m| m == module_name)
}

pub fn read_usb_net_link_from_dir(net_if_dir: &Path) -> (bool, bool, String) {
    if !net_if_dir.exists() {
        return (false, false, "absent".into());
    }
    let carrier = fs::read_to_string(net_if_dir.join("carrier"))
        .ok()
        .is_some_and(|s| s.trim() == "1");
    let oper = fs::read_to_string(net_if_dir.join("operstate"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    (true, carrier, oper)
}

async fn query_systemd_unit_state(
    conn: &zbus::Connection,
    unit: &str,
) -> (Option<bool>, Option<bool>) {
    let active = match conn
        .call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "GetUnit",
            &(unit,),
        )
        .await
    {
        Ok(reply) => {
            if let Ok(unit_path) = reply.body().deserialize::<OwnedObjectPath>() {
                conn.call_method(
                    Some("org.freedesktop.systemd1"),
                    unit_path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.systemd1.Unit", "ActiveState"),
                )
                .await
                .ok()
                .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
                .and_then(|v| String::try_from(v).ok())
                .map(|s| s == "active")
            } else {
                None
            }
        }
        Err(e) if e.to_string().contains("NoSuchUnit") => Some(false),
        Err(_) => None,
    };

    let enabled = conn
        .call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "GetUnitFileState",
            &(unit,),
        )
        .await
        .ok()
        .and_then(|r| r.body().deserialize::<String>().ok())
        .map(|s| matches!(s.as_str(), "enabled" | "enabled-runtime" | "static"));

    (active, enabled)
}

pub async fn get_link_and_container_status(
    ses_bus: Option<&zbus::Connection>,
    sys_bus: Option<&zbus::Connection>,
) -> LinkAndContainerStatus {
    let (usb_link_present, usb_link_carrier, usb_operstate) =
        read_usb_net_link_from_dir(Path::new("/sys/class/net/usb0"));

    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/home/debian"));
    let output_filter = fs::read_to_string(home.join(".config/lan-mouse/output-filter"))
        .map(|s| parse_output_filter_raw(&s))
        .unwrap_or_else(|_| "all".into());

    let xdg_run = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }));
    let peer_outputs = fs::read_to_string(Path::new(&xdg_run).join("lan-mouse-outputs.txt"))
        .map(|s| parse_lan_mouse_outputs_raw(&s))
        .unwrap_or_default();

    let (lan_mouse_active, lan_mouse_enabled, clipd_active, clipd_enabled, waydroid_zui_unit_active) =
        if let Some(sb) = ses_bus {
            let (la, le) = query_systemd_unit_state(sb, "lan-mouse.service").await;
            let (ca, ce) = query_systemd_unit_state(sb, "tb520fu-clipd.service").await;
            let (za, _) = query_systemd_unit_state(sb, "waydroid-zui.service").await;
            (la, le, ca, ce, za)
        } else {
            (None, None, None, None, None)
        };

    let waydroid_container_active = if let Some(syb) = sys_bus {
        query_systemd_unit_state(syb, "waydroid-container.service")
            .await
            .0
    } else {
        None
    };

    let waydroid_lxc_running = [
        "/sys/fs/cgroup/lxc.payload.waydroid/cgroup.procs",
        "/sys/fs/cgroup/lxc.payload.waydroid-0/cgroup.procs",
        "/sys/fs/cgroup/waydroid/cgroup.procs",
    ]
    .iter()
    .any(|cg| fs::read_to_string(cg).is_ok_and(|s| parse_cgroup_procs_active(&s)));

    let zui_kmod_loaded = Path::new("/sys/module/tb520fu_zui").exists()
        || fs::read_to_string("/proc/modules")
            .is_ok_and(|s| parse_proc_modules_has(&s, "tb520fu_zui"));

    LinkAndContainerStatus {
        usb_link_present,
        usb_link_carrier,
        usb_operstate,
        lan_mouse_active,
        lan_mouse_enabled,
        clipd_active,
        clipd_enabled,
        output_filter,
        peer_outputs,
        waydroid_zui_unit_active,
        waydroid_container_active,
        waydroid_lxc_running,
        zui_kmod_loaded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_meminfo_and_link_container_parsers_work_offline() {
        // 构造样例：/proc/uptime 与 /proc/meminfo 解析
        assert_eq!(parse_proc_uptime_secs("93784.92 512000.11\n"), Some(93_784));
        assert_eq!(format_uptime_human(93_784), "1 天 2 小时 03 分");
        assert!(parse_proc_uptime_secs("-1.0 0.0").is_none());

        let mem = parse_proc_meminfo(
            "MemTotal: 15843328 kB\nMemFree: 2148352 kB\nMemAvailable: 11264000 kB\nSwapTotal: 8388604 kB\nSwapFree: 8126464 kB\n",
        )
        .unwrap();
        assert_eq!((mem.total_mib(), mem.available_mib()), (15_472, 11_000));

        // 构造样例：并肩输出筛选、对端输出列表去重防注入、cgroup/kmod/usb0 检测
        assert_eq!(parse_output_filter_raw("  DP-1 \n"), "DP-1");
        assert_eq!(parse_output_filter_raw("DP-1; inject"), "all");
        assert_eq!(
            parse_lan_mouse_outputs_raw("# hdr\neDP-1 2560x1600\nDP-1 3840x2160\neDP-1 dup\nbad;x\n"),
            vec!["eDP-1".to_string(), "DP-1".to_string()]
        );
        assert!(parse_cgroup_procs_active("\n1482\n"));
        assert!(!parse_cgroup_procs_active("\n0\n"));
        assert!(parse_proc_modules_has("tb520fu_zui 49152 0 - Live 0x0\n", "tb520fu_zui"));
        assert!(!parse_proc_modules_has("tb520fu_zui_extra 16384 0\n", "tb520fu_zui"));

        let tmp = std::env::temp_dir().join(format!("tb520fu_usb0_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(read_usb_net_link_from_dir(&tmp), (false, false, "absent".into()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("carrier"), "1\n").unwrap();
        fs::write(tmp.join("operstate"), "up\n").unwrap();
        assert_eq!(read_usb_net_link_from_dir(&tmp), (true, true, "up".into()));
        let _ = fs::remove_dir_all(&tmp);
    }
}
