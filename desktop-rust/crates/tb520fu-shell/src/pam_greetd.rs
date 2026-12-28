// SPDX-License-Identifier: MIT
use std::ffi::CStr;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};
pub use tb520fu_sys::system_info::zeroize_bytes;

/// Authenticate `username` + `password` via Linux-PAM's official upstream `unix_chkpwd`
/// (zero `dlopen("libpam.so.0")`, zero `unsafe` C conversation callbacks, zero `pam_faillock` DoS).
pub fn verify_pam_password(username: &str, password: &str) -> Result<(), String> {
    tb520fu_sys::system_info::verify_current_user_password_unix_chkpwd(username, password)
}

fn is_greeter_system_account(name: &str) -> bool {
    matches!(name, "_greetd" | "greeter" | "nobody")
}

/// Detect current desktop username from kernel UID (`getpwuid_r(getuid())`) FIRST,
/// never trusting `$USER` over the real process UID for session locking.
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
            if !s.is_empty() && !is_greeter_system_account(&s) {
                return s;
            }
        }
        break;
    }
    if let Ok(u) = std::env::var("USER") {
        let trimmed = u.trim();
        if !trimmed.is_empty() && !is_greeter_system_account(trimmed) {
            return trimmed.to_string();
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
        if name.is_empty() || is_greeter_system_account(name) {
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
    let mut payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    let result = (|| -> Result<GreetdResp, String> {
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
    })();
    // Scrub the serialized payload (contains the plaintext password for AuthMessage responses)
    // on both success and every error path before the heap buffer is freed.
    zeroize_bytes(&mut payload);
    result
}

/// Hard cap on `AuthMessage` round-trips so a broken/malicious greetd cannot loop forever.
const GREETD_MAX_AUTH_ROUNDS: usize = 8;

/// Authenticate `username` + `password` with `greetd` over `$GREETD_SOCK` and start `session_cmd`!
pub fn greetd_login(
    username: &str,
    password: &str,
    session_cmd: &[String],
) -> Result<(), String> {
    let sock_path =
        std::env::var("GREETD_SOCK").map_err(|_| "未检测到 GREETD_SOCK 环境变量".to_string())?;
    greetd_login_at(&sock_path, username, password, session_cmd)
}

fn greetd_login_at(
    sock_path: &str,
    username: &str,
    password: &str,
    session_cmd: &[String],
) -> Result<(), String> {
    let mut stream =
        UnixStream::connect(sock_path).map_err(|e| format!("连接 GREETD_SOCK 失败: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut resp = greetd_send(&mut stream, &GreetdReq::CreateSession { username })?;
    let mut auth_rounds = 0usize;
    loop {
        match resp {
            GreetdResp::AuthMessage {
                auth_message_type, ..
            } => {
                auth_rounds += 1;
                if auth_rounds > GREETD_MAX_AUTH_ROUNDS {
                    let _ = greetd_send(&mut stream, &GreetdReq::CancelSession);
                    return Err("greetd 认证轮次超限".into());
                }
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

    #[test]
    fn greetd_login_caps_infinite_auth_messages_and_cancels_session() {
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};
        use std::thread;

        fn send_resp(stream: &mut UnixStream, json: &str) {
            let bytes = json.as_bytes();
            stream
                .write_all(&(bytes.len() as u32).to_ne_bytes())
                .unwrap();
            stream.write_all(bytes).unwrap();
        }

        let dir = std::env::temp_dir().join(format!("tb520fu-greetd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("greetd.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let counts = Arc::new(Mutex::new((0usize, 0usize, 0usize))); // auth_req, cancel, post
        let counts_srv = counts.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            for _ in 0..64 {
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).is_err() {
                    break;
                }
                let len = u32::from_ne_bytes(len_buf) as usize;
                let mut buf = vec![0u8; len];
                if stream.read_exact(&mut buf).is_err() {
                    break;
                }
                let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
                match req.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "create_session" => {
                        counts_srv.lock().unwrap().0 += 1;
                        send_resp(
                            &mut stream,
                            r#"{"type":"auth_message","auth_message_type":"secret","auth_message":"Password:"}"#,
                        );
                    }
                    "post_auth_message_response" => {
                        counts_srv.lock().unwrap().2 += 1;
                        // Never send Success: keep prompting forever like a broken server.
                        send_resp(
                            &mut stream,
                            r#"{"type":"auth_message","auth_message_type":"secret","auth_message":"Password:"}"#,
                        );
                    }
                    "cancel_session" => {
                        counts_srv.lock().unwrap().1 += 1;
                        send_resp(&mut stream, r#"{"type":"success"}"#);
                        break;
                    }
                    _ => break,
                }
            }
        });

        let res = greetd_login_at(
            sock.to_str().unwrap(),
            "alice",
            "hunter2",
            &["/bin/true".into()],
        );
        assert!(res.is_err(), "infinite AuthMessage loop must be capped");
        let _ = server.join();
        let (auth_req, cancel, post) = *counts.lock().unwrap();
        assert_eq!(auth_req, 1);
        assert_eq!(cancel, 1, "client must send CancelSession on limit");
        assert_eq!(
            post, GREETD_MAX_AUTH_ROUNDS,
            "client must stop posting passwords at the round cap"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

}
