// SPDX-License-Identifier: MIT
//! Lightweight zero-thread structured journald emitter (`tb520fu_sys::journal`).
//!
//! Emits syslog-priority-prefixed lines (`<6>[component] INFO event {...}`) directly to stderr
//! for `systemd-journald` without spawning an idle background thread or duplicating domain JSONL
//! ring files (`telemetry.rs`, `link_log.rs`, `osk/src/diag.rs`).

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    pub fn sd_prefix(self) -> &'static str {
        match self {
            Self::Debug => "<7>",
            Self::Info => "<6>",
            Self::Warn => "<4>",
            Self::Error => "<3>",
        }
    }
}

pub fn ensure_private_dir_0700(dir: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing symlinked log state directory",
            ));
        }
    } else {
        fs::create_dir_all(dir)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn open_nofollow_append_0600(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_private_dir_0700(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
pub fn emit(component: &str, level: LogLevel, event: &str, fields: serde_json::Value) {
    eprintln!(
        "{}[{}] {} {} {}",
        level.sd_prefix(),
        component,
        level.as_str(),
        event,
        fields
    );
}

pub fn info(component: &str, event: &str, fields: serde_json::Value) {
    emit(component, LogLevel::Info, event, fields);
}

pub fn warn(component: &str, event: &str, fields: serde_json::Value) {
    emit(component, LogLevel::Warn, event, fields);
}

pub fn error(component: &str, event: &str, fields: serde_json::Value) {
    emit(component, LogLevel::Error, event, fields);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn private_dir_and_nofollow_file_enforce_0700_0600_and_reject_symlinks() {
        let tmp = std::env::temp_dir().join(format!("tb520fu-jtest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        ensure_private_dir_0700(&tmp).unwrap();
        let dmode = fs::symlink_metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);

        let log_p = tmp.join("test.jsonl");
        {
            let mut f = open_nofollow_append_0600(&log_p).unwrap();
            writeln!(f, "{{\"ok\":true}}").unwrap();
        }
        let fmode = fs::symlink_metadata(&log_p).unwrap().permissions().mode() & 0o777;
        assert_eq!(fmode, 0o600);

        let sym_p = tmp.join("evil.jsonl");
        std::os::unix::fs::symlink(&log_p, &sym_p).unwrap();
        assert!(open_nofollow_append_0600(&sym_p).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }
}
