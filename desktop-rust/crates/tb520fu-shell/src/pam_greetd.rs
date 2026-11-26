// SPDX-License-Identifier: MIT
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};

// ---------------- Linux-PAM (`libpam.so.0`) Dynamic Verifier ----------------

const PAM_SUCCESS: libc::c_int = 0;
const PAM_CONV_ERR: libc::c_int = 19;
const PAM_PROMPT_ECHO_OFF: libc::c_int = 1;

pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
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
        // Never send secret password bytes to ECHO_ON (visible) prompts.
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

type PamStartFn = unsafe extern "C" fn(
    *const libc::c_char,
    *const libc::c_char,
    *const PamConv,
    *mut *mut PamHandle,
) -> libc::c_int;
type PamAuthFn = unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> libc::c_int;
type PamEndFn = unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> libc::c_int;
type PamStrerrFn = unsafe extern "C" fn(*mut PamHandle, libc::c_int) -> *const libc::c_char;

struct PamApi {
    /// Kept resident for the lifetime of the process — never `dlclose`d so PAM modules
    /// with thread-local destructors cannot segfault after returning.
    _lib: libloading::Library,
    pam_start: PamStartFn,
    pam_authenticate: PamAuthFn,
    pam_acct_mgmt: PamAuthFn,
    pam_end: PamEndFn,
    pam_strerror: Option<PamStrerrFn>,
}

// SAFETY: `PamApi` holds a resident `dlopen` handle and resolved C function pointers.
unsafe impl Send for PamApi {}
unsafe impl Sync for PamApi {}

fn pam_api() -> Result<&'static PamApi, String> {
    static PAM: std::sync::OnceLock<Result<PamApi, String>> = std::sync::OnceLock::new();
    match PAM.get_or_init(|| unsafe {
        let lib = libloading::Library::new("libpam.so.0")
            .or_else(|_| libloading::Library::new("/lib/aarch64-linux-gnu/libpam.so.0"))
            .or_else(|_| libloading::Library::new("/lib/x86_64-linux-gnu/libpam.so.0"))
            .map_err(|e| format!("无法加载 libpam.so.0: {e}"))?;
        let pam_start: PamStartFn = *lib
            .get::<PamStartFn>(b"pam_start\0")
            .map_err(|e| e.to_string())?;
        let pam_authenticate: PamAuthFn = *lib
            .get::<PamAuthFn>(b"pam_authenticate\0")
            .map_err(|e| e.to_string())?;
        let pam_acct_mgmt: PamAuthFn = *lib
            .get::<PamAuthFn>(b"pam_acct_mgmt\0")
            .map_err(|e| e.to_string())?;
        let pam_end: PamEndFn = *lib
            .get::<PamEndFn>(b"pam_end\0")
            .map_err(|e| e.to_string())?;
        let pam_strerror: Option<PamStrerrFn> = lib
            .get::<PamStrerrFn>(b"pam_strerror\0")
            .ok()
            .map(|s| *s);
        Ok(PamApi {
            _lib: lib,
            pam_start,
            pam_authenticate,
            pam_acct_mgmt,
            pam_end,
            pam_strerror,
        })
    }) {
        Ok(api) => Ok(api),
        Err(e) => Err(e.clone()),
    }
}

/// Authenticate `username` + `password` against standard Linux PAM (`login` stack -> `pam_unix.so` / `unix_chkpwd`),
/// followed by `pam_acct_mgmt` account validity verification.
pub fn verify_pam_password(username: &str, password: &str) -> Result<(), String> {
    let c_service = CString::new("login").map_err(|e| e.to_string())?;
    let c_user = CString::new(username).map_err(|e| e.to_string())?;
    let c_pass = CString::new(password).map_err(|_| "密码包含非法空字符".to_string())?;

    let api = pam_api()?;
    let res = unsafe {
        let conv = PamConv {
            conv: pam_conv_cb,
            appdata_ptr: (&c_pass as *const CString) as *mut libc::c_void,
        };
        let mut pamh: *mut PamHandle = std::ptr::null_mut();
        let rc_start = (api.pam_start)(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh);
        if rc_start != PAM_SUCCESS || pamh.is_null() {
            Err(format!("PAM 初始化失败 ({rc_start})"))
        } else {
            let rc_auth = (api.pam_authenticate)(pamh, 0);
            let rc_final = if rc_auth == PAM_SUCCESS {
                (api.pam_acct_mgmt)(pamh, 0)
            } else {
                rc_auth
            };
            let err_msg = if rc_final != PAM_SUCCESS {
                let detail = api
                    .pam_strerror
                    .map(|f| f(pamh, rc_final))
                    .filter(|p| !p.is_null())
                    .map(|p| CStr::from_ptr(p).to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("code {rc_final}"));
                Some(detail)
            } else {
                None
            };
            let _ = (api.pam_end)(pamh, rc_final);

            if let Some(_detail) = err_msg {
                Err("密码错误，请重试".into())
            } else {
                Ok(())
            }
        }
    };

    let mut pw_bytes = c_pass.into_bytes_with_nul();
    zeroize_bytes(&mut pw_bytes);
    res
}

/// Detect current desktop username from kernel UID (`getpwuid_r(getuid())`) FIRST,
/// never trusting `$USER` over the real process UID for PAM session locking.
pub fn current_username() -> String {
    let uid = unsafe { libc::getuid() };
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0u8; 1024];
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
        if rc == libc::ERANGE && buf.len() < 65536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc == 0 && !res.is_null() && !pwd.pw_name.is_null() {
            let s = unsafe { CStr::from_ptr(pwd.pw_name) }
                .to_string_lossy()
                .into_owned();
            if !s.is_empty() && s != "_greetd" {
                return s;
            }
        }
        break;
    }
    if let Ok(u) = std::env::var("USER") {
        if !u.trim().is_empty() && u != "_greetd" {
            return u;
        }
    }
    discover_default_login_user()
}

/// Enumerate human login accounts (`1000 <= uid < 65534`, interactive shell) from `/etc/passwd`
/// so greetd does not hardcode `"debian"`.
pub fn parse_default_login_user_from_passwd(contents: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split(':');
        let Some(name) = cols.next() else { continue };
        let _pw = cols.next();
        let Some(uid_str) = cols.next() else { continue };
        let _gid = cols.next();
        let _gecos = cols.next();
        let _home = cols.next();
        let shell = cols.next().unwrap_or("");
        if name.is_empty() || name == "_greetd" || name == "nobody" {
            continue;
        }
        let Ok(uid) = uid_str.parse::<u32>() else {
            continue;
        };
        if !(1000..65534).contains(&uid) {
            continue;
        }
        if shell.ends_with("/nologin") || shell.ends_with("/false") || shell.is_empty() {
            continue;
        }
        if best.as_ref().is_none_or(|(b_uid, _)| uid < *b_uid) {
            best = Some((uid, name.to_string()));
        }
    }
    best.map(|(_, name)| name)
}

pub fn discover_default_login_user() -> String {
    std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|txt| parse_default_login_user_from_passwd(&txt))
        .unwrap_or_else(|| "debian".into())
}

// ---------------- `greetd` Native IPC Client (`$GREETD_SOCK`) ----------------

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GreetdReq<'a> {
    CreateSession {
        username: &'a str,
    },
    PostAuthMessageResponse {
        #[serde(skip_serializing_if = "Option::is_none")]
        response: Option<&'a str>,
    },
    StartSession {
        cmd: &'a [String],
        env: &'a [String],
    },
    CancelSession,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum GreetdResp {
    Success,
    Error {
        #[allow(dead_code)]
        error_type: Option<String>,
        description: Option<String>,
    },
    AuthMessage {
        auth_message_type: String,
        #[allow(dead_code)]
        auth_message: String,
    },
}

fn greetd_send(stream: &mut UnixStream, req: &GreetdReq<'_>) -> Result<GreetdResp, String> {
    let payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    let len = (payload.len() as u32).to_ne_bytes();
    stream.write_all(&len).map_err(|e| format!("greetd 写入失败: {e}"))?;
    stream
        .write_all(&payload)
        .map_err(|e| format!("greetd 写入失败: {e}"))?;
    stream.flush().ok();

    let mut rlen_buf = [0u8; 4];
    stream
        .read_exact(&mut rlen_buf)
        .map_err(|e| format!("greetd 读取失败: {e}"))?;
    let rlen = u32::from_ne_bytes(rlen_buf) as usize;
    if rlen > 1024 * 1024 {
        return Err("greetd 响应异常过大".into());
    }
    let mut rbuf = vec![0u8; rlen];
    stream
        .read_exact(&mut rbuf)
        .map_err(|e| format!("greetd 读取负载失败: {e}"))?;
    serde_json::from_slice(&rbuf).map_err(|e| format!("greetd JSON 解析失败: {e}"))
}

/// Authenticate `username` + `password` with `greetd` over `$GREETD_SOCK` and start `session_cmd`!
pub fn greetd_login(
    username: &str,
    password: &str,
    session_cmd: &[String],
) -> Result<(), String> {
    let sock_path =
        std::env::var("GREETD_SOCK").map_err(|_| "未检测到 GREETD_SOCK 环境变量".to_string())?;
    let mut stream =
        UnixStream::connect(&sock_path).map_err(|e| format!("连接 GREETD_SOCK 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut resp = greetd_send(&mut stream, &GreetdReq::CreateSession { username })?;
    loop {
        match resp {
            GreetdResp::AuthMessage {
                auth_message_type, ..
            } => {
                // Only transmit the secret password to `"secret"` prompts; never leak it into `"visible"` prompts.
                let answer = match auth_message_type.as_str() {
                    "secret" => Some(password),
                    _ => None,
                };
                resp = greetd_send(
                    &mut stream,
                    &GreetdReq::PostAuthMessageResponse { response: answer },
                )?;
            }
            GreetdResp::Success => break,
            GreetdResp::Error { description, .. } => {
                let _ = greetd_send(&mut stream, &GreetdReq::CancelSession);
                let _ = description;
                return Err("密码错误，请重试".into());
            }
        }
    }

    let env: Vec<String> = Vec::new();
    match greetd_send(
        &mut stream,
        &GreetdReq::StartSession {
            cmd: session_cmd,
            env: &env,
        },
    )? {
        GreetdResp::Success => Ok(()),
        GreetdResp::Error { description, .. } => {
            let _ = greetd_send(&mut stream, &GreetdReq::CancelSession);
            Err(description.unwrap_or_else(|| "启动桌面会话失败".into()))
        }
        GreetdResp::AuthMessage { .. } => {
            let _ = greetd_send(&mut stream, &GreetdReq::CancelSession);
            Err("greetd 状态异常".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwd_parser_picks_first_interactive_human_user_and_skips_system_accounts() {
        let sample = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
_greetd:x:998:998:greetd:/var/lib/greetd:/usr/sbin/nologin
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
svc1000:x:1000:1000:service:/nonexistent:/bin/false
alice:x:1002:1002:Alice:/home/alice:/bin/zsh
bob:x:1001:1001:Bob:/home/bob:/bin/bash
";
        assert_eq!(
            parse_default_login_user_from_passwd(sample).as_deref(),
            Some("bob")
        );
        assert_eq!(
            parse_default_login_user_from_passwd("root:x:0:0:root:/root:/bin/bash\n"),
            None
        );
    }
}
