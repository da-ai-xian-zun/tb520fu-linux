// SPDX-License-Identifier: MIT
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};
use zbus::zvariant::{OwnedValue, Value};

use crate::config;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdleConfig {
    pub lock_secs: i32,
    pub suspend_secs: i32,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            lock_secs: 600,
            suspend_secs: 0,
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/debian"))
}

fn idle_user_unit_path() -> PathBuf {
    home_dir().join(".config/systemd/user/tb520fu-idle.service")
}

pub fn load_idle_config() -> IdleConfig {
    config::load_or_migrate().to_idle_config()
}

pub fn build_swayidle_exec(cfg: &IdleConfig) -> String {
    let mut parts = vec!["/usr/bin/swayidle".to_string(), "-w".to_string()];
    if cfg.lock_secs > 0 {
        parts.push("timeout".into());
        parts.push(cfg.lock_secs.to_string());
        parts.push("'loginctl lock-session'".into());
    }
    if cfg.suspend_secs > 0 {
        let total = if cfg.lock_secs > 0 {
            cfg.lock_secs + cfg.suspend_secs
        } else {
            cfg.suspend_secs
        };
        parts.push("timeout".into());
        parts.push(total.to_string());
        parts.push("'systemctl suspend'".into());
    }
    parts.push("before-sleep".into());
    parts.push("'loginctl lock-session'".into());
    parts.join(" ")
}

pub fn render_idle_unit_text(cfg: &IdleConfig) -> String {
    let exec_line = build_swayidle_exec(cfg);
    format!(
        "[Unit]\n\
         Description=TB520FU Idle Lock & Auto-Suspend Manager (configured by tb520fu-settings)\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target tb520fu-shell.service\n\
         ConditionUser=!@system\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_line}\n\
         Restart=always\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target niri.service\n"
    )
}

/// Synchronize `~/.config/systemd/user/tb520fu-idle.service` without mutating `config.toml`.
/// Serialized + idempotent: skips rewrite & `systemctl --user restart` when the unit already matches.
pub fn sync_idle_unit(cfg: &IdleConfig) -> Result<(), String> {
    let _lock = config::acquire_reconcile_lock("idle");
    let unit_p = idle_user_unit_path();
    let unit_text = render_idle_unit_text(cfg);
    if fs::read_to_string(&unit_p).ok().as_deref() == Some(unit_text.as_str()) {
        return Ok(());
    }
    if let Some(parent) = unit_p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = unit_p.with_extension("service.tmp");
    fs::write(&tmp, &unit_text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &unit_p).map_err(|e| e.to_string())?;

    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let _ = Command::new("systemctl")
        .args(["--user", "restart", "tb520fu-idle.service"])
        .status();
    Ok(())
}

pub fn apply_idle_config(cfg: &IdleConfig) -> Result<(), String> {
    sync_idle_unit(cfg)?;
    let _ = config::mutate(|c| {
        c.power.lock_secs = cfg.lock_secs;
        c.power.suspend_secs = cfg.suspend_secs;
    });
    Ok(())
}

pub async fn get_power_profile_dbus(sys_bus: &zbus::Connection) -> Option<String> {
    for (dest, path, iface) in [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ] {
        if let Some(p) = sys_bus
            .call_method(
                Some(dest),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(iface, "ActiveProfile"),
            )
            .await
            .ok()
            .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
            .and_then(|v| String::try_from(v).ok())
            .filter(|s| !s.is_empty())
        {
            return Some(p);
        }
    }
    None
}

pub async fn get_power_profile(sys_bus: &zbus::Connection) -> String {
    if let Some(p) = get_power_profile_dbus(sys_bus).await {
        return p;
    }
    crate::daemon::get_status()
        .map(|s| s.power_profile)
        .unwrap_or_else(|_| "balanced".into())
}

pub async fn set_power_profile(sys_bus: &zbus::Connection, profile: &str) -> bool {
    for (dest, path, iface) in [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
            "org.freedesktop.UPower.PowerProfiles",
        ),
        (
            "net.hadess.PowerProfiles",
            "/net/hadess/PowerProfiles",
            "net.hadess.PowerProfiles",
        ),
    ] {
        if sys_bus
            .call_method(
                Some(dest),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &(iface, "ActiveProfile", Value::from(profile)),
            )
            .await
            .is_ok()
        {
            return true;
        }
    }
    crate::daemon::set_power_profile(profile).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_swayidle_exec_for_lock_and_optional_suspend() {
        let c1 = IdleConfig {
            lock_secs: 300,
            suspend_secs: 0,
        };
        assert_eq!(
            build_swayidle_exec(&c1),
            "/usr/bin/swayidle -w timeout 300 'loginctl lock-session' before-sleep 'loginctl lock-session'"
        );
        let c2 = IdleConfig {
            lock_secs: 300,
            suspend_secs: 600,
        };
        assert_eq!(
            build_swayidle_exec(&c2),
            "/usr/bin/swayidle -w timeout 300 'loginctl lock-session' timeout 900 'systemctl suspend' before-sleep 'loginctl lock-session'"
        );
    }
}
