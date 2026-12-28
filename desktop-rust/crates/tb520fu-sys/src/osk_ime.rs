// SPDX-License-Identifier: MIT
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::config;

pub const OSK_SOUND_IDS: [&str; 3] = ["std", "soft", "mech"];
pub const OSK_SOUND_LABELS: [&str; 3] = ["清脆标准", "轻柔水滴", "机械微动"];

pub const IME_TRIGGER_LABELS: [&str; 3] = [
    "Ctrl + Space",
    "左 Shift",
    "Super + Space",
];

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/debian"))
}

fn fcitx_cfg_path() -> PathBuf {
    home_dir().join(".config/fcitx5/config")
}

pub async fn set_osk_field_and_reload(
    session_bus: Option<&zbus::Connection>,
    key: &str,
    val: serde_json::Value,
) -> bool {
    let mut applied = false;
    let ok = config::mutate(|c| {
        applied = c.set_schema_field_json("osk", key, &val);
    })
    .is_ok()
        && applied;
    if !ok {
        return false;
    }
    if let Some(conn) = session_bus {
        let _ = conn
            .call_method(
                Some("fyi.tb520fu.Osk"),
                "/Osk",
                Some("fyi.tb520fu.Osk"),
                "reload_prefs",
                &(),
            )
            .await;
    }
    true
}

pub fn parse_fcitx_trigger_idx(raw: &str) -> usize {
    let mut section = "";
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed;
            continue;
        }
        if section == "[Hotkey/TriggerKeys]" {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() != "0" {
                    continue;
                }
                let vl = v.trim().to_ascii_lowercase();
                return match vl.as_str() {
                    "super+space" => 2,
                    "shift_l" | "shift" => 1,
                    _ => 0,
                };
            }
        }
    }
    0
}

pub fn update_fcitx_trigger_ini(raw: &str, trigger_idx: usize) -> String {
    let primary_val = match trigger_idx {
        1 => "Shift_L",
        2 => "Super+space",
        _ => "Control+space",
    };

    let mut out = Vec::<String>::new();
    let mut found_trigger = false;
    let mut in_trigger = false;
    let mut wrote_zero = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_trigger && !wrote_zero {
                out.push(format!("0={primary_val}"));
                wrote_zero = true;
            }
            in_trigger = trimmed == "[Hotkey/TriggerKeys]";
            if in_trigger {
                found_trigger = true;
            }
            out.push(line.to_string());
            continue;
        }
        if in_trigger {
            if let Some((k, _)) = trimmed.split_once('=') {
                if k.trim() == "0" {
                    out.push(format!("0={primary_val}"));
                    wrote_zero = true;
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }

    if !found_trigger {
        if out.last().is_some_and(|l| !l.is_empty()) {
            out.push(String::new());
        }
        out.push("[Hotkey/TriggerKeys]".into());
        out.push(format!("0={primary_val}"));
    } else if in_trigger && !wrote_zero {
        out.push(format!("0={primary_val}"));
    }

    let mut res = out.join("\n");
    if !res.ends_with('\n') {
        res.push('\n');
    }
    res
}

/// Synchronize `~/.config/fcitx5/config` trigger hotkey without mutating `config.toml`.
/// Serialized + idempotent: skips rewrite & `fcitx5-remote -r` when the INI already matches.
pub fn sync_fcitx_trigger_ini(trigger_idx: usize) -> Result<(), String> {
    let _lock = config::acquire_reconcile_lock("fcitx");
    let path = fcitx_cfg_path();
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let updated = update_fcitx_trigger_ini(&existing, trigger_idx);
    if existing == updated {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("config.tmp");
    fs::write(&tmp, updated).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    let _ = Command::new("fcitx5-remote").arg("-r").status();
    Ok(())
}

pub fn save_fcitx_trigger(trigger_idx: usize) -> Result<(), String> {
    sync_fcitx_trigger_ini(trigger_idx)?;
    let _ = config::mutate(|c| c.set_ime_trigger_idx(trigger_idx));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcitx_ini_roundtrips_without_clobbering_other_keys() {
        let fcitx_ini = "[Hotkey]\nEnumerateWithTriggerKeys=True\n\n[Hotkey/TriggerKeys]\n0=Control+space\n";
        let next_ini = update_fcitx_trigger_ini(fcitx_ini, 2);
        assert_eq!(parse_fcitx_trigger_idx(&next_ini), 2);
        assert!(next_ini.contains("EnumerateWithTriggerKeys=True"));
    }

    #[test]
    fn parse_fcitx_trigger_idx_covers_valid_empty_unknown_and_suspects() {
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Control+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Shift_L\n"), 1);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0 = shift \n"), 1);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Super+space\n"), 2);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=SUPER+SPACE\n"), 2);

        assert_eq!(parse_fcitx_trigger_idx(""), 0);
        assert_eq!(parse_fcitx_trigger_idx("   \n\t\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey]\n0=Super+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n[Other]\n0=Super+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Zenkaku_Hankaku\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\nno_equals_line\n"), 0);

        assert_eq!(
            parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n# 0=Super+space\n0=Control+space\n"),
            0
        );
        assert_eq!(
            parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Control+space\n1=Shift_L\n"),
            0
        );
        assert_eq!(
            parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Control+Super+space\n"),
            0
        );
    }
}
