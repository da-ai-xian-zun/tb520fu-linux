// SPDX-License-Identifier: MIT
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::config;

pub const OSK_MODE_IDS: [&str; 3] = ["dock", "split", "float"];
pub const OSK_MODE_LABELS: [&str; 3] = ["整块停靠", "三段分裂", "自由悬浮"];

pub const OSK_SOUND_IDS: [&str; 3] = ["std", "soft", "mech"];
pub const OSK_SOUND_LABELS: [&str; 3] = ["清脆标准", "轻柔水滴", "机械微动"];

pub const IME_TRIGGER_LABELS: [&str; 3] = [
    "Ctrl + Space",
    "左 Shift",
    "Super + Space",
];

#[derive(Debug, Clone)]
pub struct OskImeState {
    pub auto_popup: bool,
    pub mode_idx: usize,
    pub sound_on: bool,
    pub sound_idx: usize,
    pub ime_trigger_idx: usize,
}

impl Default for OskImeState {
    fn default() -> Self {
        Self {
            auto_popup: true,
            mode_idx: 0,
            sound_on: true,
            sound_idx: 0,
            ime_trigger_idx: 0,
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/debian"))
}

fn fcitx_cfg_path() -> PathBuf {
    home_dir().join(".config/fcitx5/config")
}

pub fn load_osk_ime_state() -> OskImeState {
    let cfg = config::load_or_migrate();
    let mode_idx = match cfg.osk.mode.to_ascii_lowercase().as_str() {
        "split" => 1,
        "float" => 2,
        _ => 0,
    };
    let sound_idx = OSK_SOUND_IDS
        .iter()
        .position(|&s| s == cfg.osk.sound)
        .unwrap_or(0);
    OskImeState {
        auto_popup: cfg.osk.auto_popup,
        mode_idx,
        sound_on: cfg.osk.sound_on,
        sound_idx,
        ime_trigger_idx: cfg.ime_trigger_idx(),
    }
}

pub fn merge_osk_json_field(existing_raw: &str, key: &str, val: serde_json::Value) -> String {
    let mut map = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(existing_raw)
        .unwrap_or_default();
    map.insert(key.to_string(), val);
    serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_else(|_| "{}".into())
}

pub async fn set_osk_field_and_reload(
    session_bus: Option<&zbus::Connection>,
    key: &str,
    val: serde_json::Value,
) -> bool {
    let ok = config::mutate(|c| match key {
        "auto_popup" => {
            if let Some(b) = val.as_bool() {
                c.osk.auto_popup = b;
            }
        }
        "mode" => {
            if let Some(s) = val.as_str() {
                c.osk.mode = s.to_ascii_lowercase();
            }
        }
        "sound_on" => {
            if let Some(b) = val.as_bool() {
                c.osk.sound_on = b;
            }
        }
        "sound" => {
            if let Some(s) = val.as_str() {
                c.osk.sound = s.to_string();
            }
        }
        _ => {}
    })
    .is_ok();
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

pub fn osk_mode_json_value(mode_idx: usize) -> serde_json::Value {
    match mode_idx {
        1 => serde_json::Value::String("split".into()),
        2 => serde_json::Value::String("float".into()),
        _ => serde_json::Value::String("dock".into()),
    }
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
    fn osk_json_merge_preserves_pinned_and_fcitx_ini_roundtrips() {
        let initial = r#"{"skin":"glass-dark","mode":"Dock","pinned":["ssh debian@local"],"sound_on":true}"#;
        let merged = merge_osk_json_field(initial, "auto_popup", serde_json::Value::Bool(false));
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["auto_popup"], serde_json::Value::Bool(false));
        assert_eq!(v["pinned"][0], "ssh debian@local");

        let fcitx_ini = "[Hotkey]\nEnumerateWithTriggerKeys=True\n\n[Hotkey/TriggerKeys]\n0=Control+space\n";
        let next_ini = update_fcitx_trigger_ini(fcitx_ini, 2);
        assert_eq!(parse_fcitx_trigger_idx(&next_ini), 2);
        assert!(next_ini.contains("EnumerateWithTriggerKeys=True"));
    }

    #[test]
    fn parse_fcitx_trigger_idx_covers_valid_empty_unknown_and_suspects() {
        // 构造样例：三种标准触发键、大小写及空白容错
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Control+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Shift_L\n"), 1);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0 = shift \n"), 1);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Super+space\n"), 2);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=SUPER+SPACE\n"), 2);

        // 构造样例：空输出、无对应 section、离开目标 section 后的同名键、未知热键值
        assert_eq!(parse_fcitx_trigger_idx(""), 0);
        assert_eq!(parse_fcitx_trigger_idx("   \n\t\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey]\n0=Super+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n[Other]\n0=Super+space\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\n0=Zenkaku_Hankaku\n"), 0);
        assert_eq!(parse_fcitx_trigger_idx("[Hotkey/TriggerKeys]\nno_equals_line\n"), 0);

        // 构造样例：跳过 '#' 注释行、仅检查主槽位 0= 并精确匹配单修饰键组合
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
