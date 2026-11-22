// SPDX-License-Identifier: MIT
//! Minimal, zero-dependency systemd `sd_notify(3)` + `WatchdogSec=` helper.
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

fn send_notify_to(sock_path: &str, payload: &str) -> bool {
    if sock_path.is_empty() {
        return false;
    }
    let Ok(sock) = UnixDatagram::unbound() else {
        return false;
    };
    if let Some(abstract_name) = sock_path.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::net::SocketAddr;
            if let Ok(addr) = SocketAddr::from_abstract_name(abstract_name.as_bytes()) {
                return sock.send_to_addr(payload.as_bytes(), &addr).is_ok();
            }
            return false;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = abstract_name;
            return false;
        }
    }
    sock.send_to(payload.as_bytes(), sock_path).is_ok()
}

pub fn notify(payload: &str) -> bool {
    let Ok(sock) = std::env::var("NOTIFY_SOCKET") else {
        return false;
    };
    send_notify_to(&sock, payload)
}

pub fn notify_ready(status: &str) -> bool {
    notify(&format!("READY=1\nSTATUS={status}"))
}

pub fn notify_watchdog() -> bool {
    notify("WATCHDOG=1")
}

pub fn notify_stopping(status: &str) -> bool {
    notify(&format!("STOPPING=1\nSTATUS={status}"))
}

/// Return half of systemd's configured `WATCHDOG_USEC` (clamped to `1s..=30s`), if enabled.
pub fn watchdog_interval() -> Option<Duration> {
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.trim().parse().ok()?;
    if usec == 0 {
        return None;
    }
    if let Ok(pid_str) = std::env::var("WATCHDOG_PID") {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            if pid != std::process::id() {
                return None;
            }
        }
    }
    let half_ms = (usec / 2_000).clamp(1_000, 30_000);
    Some(Duration::from_millis(half_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn send_notify_delivers_datagram_over_unix_socket() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = format!("/tmp/tb520fu-sdnotify-test-{}-{nanos}.sock", std::process::id());
        let _ = std::fs::remove_file(&path);
        let rx = UnixDatagram::bind(&path).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        assert!(send_notify_to(&path, "READY=1\nWATCHDOG=1"));
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1\nWATCHDOG=1");
        let _ = std::fs::remove_file(&path);
    }
}
