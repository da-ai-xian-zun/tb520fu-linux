// SPDX-License-Identifier: MIT
//! Synchronized screen-position & multi-monitor output-binding management for
//! `lan-mouse` over the authenticated `tb520fu-clipd` control channel (`4243`).

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::auth::AuthedConn;
use crate::proto::{LayoutInfo, OutputGeom, Req, Resp};

pub fn valid_pos(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "left" => Some("left"),
        "right" => Some("right"),
        "top" => Some("top"),
        "bottom" => Some("bottom"),
        _ => None,
    }
}

pub fn opposite_pos(s: &str) -> Option<&'static str> {
    match valid_pos(s)? {
        "left" => Some("right"),
        "right" => Some("left"),
        "top" => Some("bottom"),
        "bottom" => Some("top"),
        _ => None,
    }
}

pub fn valid_output_filter(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Some(String::new());
    }
    if trimmed.len() > 64 {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn lan_mouse_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("lan-mouse");
        }
    }
    home_dir().join(".config/lan-mouse")
}

fn lan_mouse_config_path() -> PathBuf {
    lan_mouse_config_dir().join("config.toml")
}

fn output_filter_path() -> PathBuf {
    lan_mouse_config_dir().join("output-filter")
}

fn find_lan_mouse_bin() -> PathBuf {
    let candidates = [
        home_dir().join(".local/bin/lan-mouse"),
        PathBuf::from("/usr/local/bin/lan-mouse"),
        PathBuf::from("/usr/bin/lan-mouse"),
    ];
    for p in candidates {
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("lan-mouse")
}

fn parse_pos_from_cli_list(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("id 0:") {
            continue;
        }
        if let (Some(l), Some(r)) = (trimmed.find('('), trimmed.find(')')) {
            if r > l + 1 {
                if let Some(pos) = valid_pos(&trimmed[l + 1..r]) {
                    return Some(pos.to_string());
                }
            }
        }
    }
    None
}

fn parse_pos_from_config_toml(txt: &str) -> Option<String> {
    for line in txt.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("position") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix('=') {
                let val = val.trim().trim_matches('"').trim_matches('\'');
                if let Some(pos) = valid_pos(val) {
                    return Some(pos.to_string());
                }
            }
        }
    }
    None
}

fn atomic_write_nosymlink(path: &std::path::Path, content: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to write through symlink {}", path.display()));
        }
    }
    let parent = path.parent().ok_or_else(|| format!("no parent for {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("cfg");
    let tmp = parent.join(format!(".{fname}.tmp.{}.{ns}", std::process::id()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)
        .map_err(|e| format!("create tmp {}: {e}", tmp.display()))?;
    if let Err(e) = f.write_all(content).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write tmp {}: {e}", tmp.display()));
    }
    drop(f);
    fs::rename(&tmp, path).map_err(|e| { let _ = fs::remove_file(&tmp); format!("rename {}: {e}", path.display()) })
}

fn is_exact_position_assignment(trimmed: &str) -> bool {
    trimmed.strip_prefix("position").is_some_and(|rest| rest.trim_start().starts_with('='))
}

fn patch_pos_in_config_toml_at(path: &std::path::Path, pos: &str) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to read symlink {}", path.display()));
        }
    }
    let txt = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut replaced = false;
    let mut out = String::with_capacity(txt.len() + 16);
    for line in txt.lines() {
        let trimmed = line.trim();
        if !replaced && is_exact_position_assignment(trimmed) {
            out.push_str(&format!("position = \"{pos}\"\n"));
            replaced = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced {
        return Err("no position line in config.toml".into());
    }
    atomic_write_nosymlink(path, out.as_bytes())
}

fn patch_pos_in_config_toml(pos: &str) -> Result<(), String> {
    patch_pos_in_config_toml_at(&lan_mouse_config_path(), pos)
}

pub fn read_local_position() -> String {
    let bin = find_lan_mouse_bin();
    if let Ok(out) = Command::new(&bin).args(["cli", "list"]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(pos) = parse_pos_from_cli_list(&s) {
                return pos;
            }
        }
    }
    if let Ok(txt) = fs::read_to_string(lan_mouse_config_path()) {
        if let Some(pos) = parse_pos_from_config_toml(&txt) {
            return pos;
        }
    }
    "left".to_string()
}

pub fn read_local_output_filter() -> String {
    let Ok(raw) = fs::read_to_string(output_filter_path()) else {
        return String::new();
    };
    let val = raw.lines().next().unwrap_or("").trim();
    if val.is_empty() || val.eq_ignore_ascii_case("all") {
        String::new()
    } else {
        val.to_string()
    }
}

pub fn write_local_output_filter(filter: &str) -> Result<(), String> {
    let path = output_filter_path();
    if filter.is_empty() {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing to remove symlink {}", path.display()));
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        }
    } else {
        atomic_write_nosymlink(&path, format!("{filter}\n").as_bytes())
    }
}

pub fn read_local_outputs() -> Vec<OutputGeom> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let uid = unsafe { libc::geteuid() };
            format!("/run/user/{uid}")
        });
    let path = PathBuf::from(dir).join("lan-mouse-outputs.txt");
    let Ok(txt) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in txt.lines() {
        let parts: Vec<&str> = line.trim().split(',').collect();
        if parts.len() != 5 {
            continue;
        }
        let Ok(x) = parts[1].parse::<i32>() else { continue };
        let Ok(y) = parts[2].parse::<i32>() else { continue };
        let Ok(w) = parts[3].parse::<i32>() else { continue };
        let Ok(h) = parts[4].parse::<i32>() else { continue };
        if !parts[0].is_empty() && w > 0 && h > 0 {
            out.push(OutputGeom {
                name: parts[0].to_string(),
                x,
                y,
                w,
                h,
            });
        }
    }
    out
}

pub fn local_layout() -> LayoutInfo {
    LayoutInfo {
        position: read_local_position(),
        output_filter: read_local_output_filter(),
        outputs: read_local_outputs(),
    }
}

pub fn apply_local_layout(
    position: &str,
    output_filter: Option<&str>,
) -> Result<LayoutInfo, String> {
    let pos = valid_pos(position).ok_or_else(|| format!("invalid position: {position}"))?;
    if let Some(raw_filter) = output_filter {
        let clean = valid_output_filter(raw_filter)
            .ok_or_else(|| format!("invalid output filter: {raw_filter}"))?;
        write_local_output_filter(&clean)?;
    }

    let bin = find_lan_mouse_bin();
    let set_ok = Command::new(&bin)
        .args(["cli", "set-position", "0", pos])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if set_ok {
        // Trigger `CaptureRequest::Reenable` -> `capture.refresh()` so any output-filter
        // change takes effect immediately even when `pos` did not change.
        let _ = Command::new(&bin).args(["cli", "enable-capture"]).output();
        let _ = Command::new(&bin).args(["cli", "save-config"]).output();
    } else {
        // Daemon not running right now: still persist position directly in config.toml.
        patch_pos_in_config_toml(pos)?;
    }

    Ok(local_layout())
}

pub(crate) async fn rpc_peer(peer: SocketAddr, auth: &str, req: &Req) -> Result<Resp, String> {
    let mut conn = AuthedConn::connect(peer, auth.as_bytes(), Duration::from_millis(1200))
        .await
        .map_err(|e| format!("无法连接或鉴权对端 {peer}: {e}"))?;
    conn.rpc(req, Duration::from_secs(3))
        .await
        .map_err(|e| format!("对端请求失败: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRole {
    Tablet,
    Laptop,
}

impl LocalRole {
    fn as_str(self) -> &'static str {
        match self {
            LocalRole::Tablet => "tablet",
            LocalRole::Laptop => "laptop",
        }
    }
}

fn detect_role_from_config(cfg: &str) -> Option<LocalRole> {
    for raw_line in cfg.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("10.52.0.2") {
            return Some(LocalRole::Tablet);
        }
        if line.contains("10.52.0.1") {
            return Some(LocalRole::Laptop);
        }
    }
    None
}

fn detect_role_and_peer(peer_override: Option<SocketAddr>) -> (LocalRole, SocketAddr) {
    let cfg = fs::read_to_string(lan_mouse_config_path()).unwrap_or_default();
    let role = detect_role_from_config(&cfg).unwrap_or_else(|| {
        let host = fs::read_to_string("/etc/hostname").unwrap_or_default();
        if host.to_ascii_lowercase().contains("tb520fu") {
            LocalRole::Tablet
        } else {
            LocalRole::Laptop
        }
    });
    let peer = peer_override.unwrap_or_else(|| match role {
        LocalRole::Tablet => "10.52.0.2:4243".parse().unwrap(),
        LocalRole::Laptop => "10.52.0.1:4243".parse().unwrap(),
    });
    (role, peer)
}

#[derive(Debug, Serialize, Deserialize)]
struct CliLayoutResult {
    ok: bool,
    role: String,
    peer_online: bool,
    /// Where the tablet sits relative to the laptop ("left"|"right"|"top"|"bottom").
    tablet_side: String,
    laptop_output_filter: String,
    laptop_outputs: Vec<OutputGeom>,
    tablet_position: String,
    laptop_position: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn side_zh(side: &str) -> &'static str {
    match side {
        "left" => "左侧",
        "right" => "右侧",
        "top" => "上方",
        "bottom" => "下方",
        _ => "未知",
    }
}

fn print_result(res: &CliLayoutResult, json: bool) {
    if json {
        println!("{}", serde_json::to_string(res).unwrap_or_default());
        return;
    }
    if let Some(err) = &res.error {
        eprintln!("错误: {err}");
    }
    let out_label = if res.laptop_output_filter.is_empty() {
        "全部外侧边"
    } else {
        res.laptop_output_filter.as_str()
    };
    println!(
        "平板相对电脑位置: {} ({})",
        side_zh(&res.tablet_side),
        res.tablet_side
    );
    println!(
        "电脑触发屏幕: {} (对端状态: {})",
        out_label,
        if res.peer_online { "已连接" } else { "未连接" }
    );
    if !res.laptop_outputs.is_empty() {
        let names: Vec<String> = res
            .laptop_outputs
            .iter()
            .map(|o| format!("{} ({}x{} @{}, {})", o.name, o.w, o.h, o.x, o.y))
            .collect();
        println!("电脑当前屏幕: {}", names.join(", "));
    }
    println!(
        "底层边位: 电脑={} / 平板={}",
        res.laptop_position, res.tablet_position
    );
}

/// Entry point for `tb520fu-clipd layout ...` CLI subcommand.
pub async fn run_layout_cli(args: &[String]) -> i32 {
    let mut json = false;
    let mut peer_override: Option<SocketAddr> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut output_arg: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--peer" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    match v.parse::<SocketAddr>() {
                        Ok(a) => peer_override = Some(a),
                        Err(e) => {
                            eprintln!("invalid --peer: {e}");
                            return 2;
                        }
                    }
                }
            }
            "--token-file" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    token_file = Some(PathBuf::from(v));
                }
            }
            "--output" | "-o" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    output_arg = Some(v.clone());
                }
            }
            "-h" | "--help" => {
                eprintln!(
                    "Usage:\n  tb520fu-clipd layout [--json] [show]\n  tb520fu-clipd layout [--json] set <left|right|top|bottom> [--output <all|DP-1|eDP-1>]"
                );
                return 0;
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    let token_path = token_file.unwrap_or_else(|| home_dir().join(".config/tb520fu/link.token"));
    let auth = match fs::read_to_string(&token_path) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            let msg = format!("读取密钥失败 {}: {e}", token_path.display());
            if json {
                println!("{}", serde_json::json!({"ok": false, "error": msg}));
            } else {
                eprintln!("{msg}");
            }
            return 1;
        }
    };
    if auth.len() < 16 {
        let msg = "密钥长度必须不少于 16 字符";
        if json {
            println!("{}", serde_json::json!({"ok": false, "error": msg}));
        } else {
            eprintln!("{msg}");
        }
        return 1;
    }

    let (role, peer) = detect_role_and_peer(peer_override);
    let sub = positional.first().map(String::as_str).unwrap_or("show");

    match sub {
        "show" => {
            let local = local_layout();
            let peer_resp = rpc_peer(peer, &auth, &Req::GetLayout).await;
            let (peer_online, peer_layout) = match peer_resp {
                Ok(r) if r.ok => (true, r.layout),
                _ => (false, None),
            };
            let res = match role {
                LocalRole::Tablet => {
                    let laptop_pos = peer_layout
                        .as_ref()
                        .map(|l| l.position.clone())
                        .unwrap_or_else(|| {
                            opposite_pos(&local.position)
                                .unwrap_or("right")
                                .to_string()
                        });
                    CliLayoutResult {
                        ok: true,
                        role: role.as_str().into(),
                        peer_online,
                        tablet_side: laptop_pos.clone(),
                        laptop_output_filter: peer_layout
                            .as_ref()
                            .map(|l| l.output_filter.clone())
                            .unwrap_or_default(),
                        laptop_outputs: peer_layout
                            .as_ref()
                            .map(|l| l.outputs.clone())
                            .unwrap_or_default(),
                        tablet_position: local.position,
                        laptop_position: laptop_pos,
                        error: None,
                    }
                }
                LocalRole::Laptop => {
                    let tablet_pos = peer_layout
                        .as_ref()
                        .map(|l| l.position.clone())
                        .unwrap_or_else(|| {
                            opposite_pos(&local.position)
                                .unwrap_or("left")
                                .to_string()
                        });
                    CliLayoutResult {
                        ok: true,
                        role: role.as_str().into(),
                        peer_online,
                        tablet_side: local.position.clone(),
                        laptop_output_filter: local.output_filter,
                        laptop_outputs: local.outputs,
                        tablet_position: tablet_pos,
                        laptop_position: local.position,
                        error: None,
                    }
                }
            };
            print_result(&res, json);
            0
        }
        "set" => {
            let Some(side_arg) = positional.get(1) else {
                eprintln!("missing position: left|right|top|bottom");
                return 2;
            };
            let Some(tablet_side) = valid_pos(side_arg) else {
                eprintln!("invalid position '{side_arg}', expected left|right|top|bottom");
                return 2;
            };
            let tablet_pos = opposite_pos(tablet_side).unwrap();
            let clean_output = match output_arg.as_deref() {
                Some(raw) => match valid_output_filter(raw) {
                    Some(v) => Some(v),
                    None => {
                        eprintln!("invalid output filter '{raw}'");
                        return 2;
                    }
                },
                None => None,
            };

            let outcome: Result<CliLayoutResult, String> = async {
                match role {
                    LocalRole::Tablet => {
                        // Apply laptop side first so we don't desync if USB is unplugged.
                        let remote = rpc_peer(
                            peer,
                            &auth,
                            &Req::SetLayout {
                                position: tablet_side.into(),
                                output_filter: clean_output.clone(),
                            },
                        )
                        .await?;
                        if !remote.ok {
                            return Err(remote.error.unwrap_or_else(|| "电脑端应用失败".into()));
                        }
                        let local = apply_local_layout(tablet_pos, None)?;
                        let laptop = remote.layout.unwrap_or(LayoutInfo {
                            position: tablet_side.into(),
                            output_filter: clean_output.unwrap_or_default(),
                            outputs: Vec::new(),
                        });
                        Ok(CliLayoutResult {
                            ok: true,
                            role: role.as_str().into(),
                            peer_online: true,
                            tablet_side: laptop.position.clone(),
                            laptop_output_filter: laptop.output_filter,
                            laptop_outputs: laptop.outputs,
                            tablet_position: local.position,
                            laptop_position: laptop.position,
                            error: None,
                        })
                    }
                    LocalRole::Laptop => {
                        // Apply tablet side first if connected; report clearly if tablet is offline.
                        let remote = rpc_peer(
                            peer,
                            &auth,
                            &Req::SetLayout {
                                position: tablet_pos.into(),
                                output_filter: None,
                            },
                        )
                        .await?;
                        if !remote.ok {
                            return Err(remote.error.unwrap_or_else(|| "平板端应用失败".into()));
                        }
                        let local = apply_local_layout(tablet_side, clean_output.as_deref())?;
                        let tablet = remote.layout.unwrap_or(LayoutInfo {
                            position: tablet_pos.into(),
                            output_filter: String::new(),
                            outputs: Vec::new(),
                        });
                        Ok(CliLayoutResult {
                            ok: true,
                            role: role.as_str().into(),
                            peer_online: true,
                            tablet_side: local.position.clone(),
                            laptop_output_filter: local.output_filter,
                            laptop_outputs: local.outputs,
                            tablet_position: tablet.position,
                            laptop_position: local.position,
                            error: None,
                        })
                    }
                }
            }
            .await;

            match outcome {
                Ok(res) => {
                    print_result(&res, json);
                    0
                }
                Err(err) => {
                    if json {
                        println!("{}", serde_json::json!({"ok": false, "error": err}));
                    } else {
                        eprintln!("错误: {err}");
                    }
                    1
                }
            }
        }
        other => {
            eprintln!("unknown layout subcommand: {other}");
            2
        }
    }
}

#[cfg(test)]
mod g32_fix02_layout_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn patch_pos_atomic_preserves_similar_keys_and_rejects_symlinks() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("clipd-fix02-{ns}"));
        fs::create_dir_all(&td).unwrap();
        let cfg = td.join("config.toml");
        fs::write(&cfg, "position_offset = 12\nposition = \"left\"\n").unwrap();
        patch_pos_in_config_toml_at(&cfg, "right").unwrap();
        let updated = fs::read_to_string(&cfg).unwrap();
        assert!(updated.contains("position_offset = 12\n") && updated.contains("position = \"right\"\n"));
        assert_eq!(fs::metadata(&cfg).unwrap().permissions().mode() & 0o777, 0o600);
        let sym = td.join("sym.toml");
        symlink(&cfg, &sym).unwrap();
        assert!(patch_pos_in_config_toml_at(&sym, "top").is_err());
        let _ = fs::remove_dir_all(td);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opposite_pairs() {
        assert_eq!(opposite_pos("left"), Some("right"));
        assert_eq!(opposite_pos("right"), Some("left"));
        assert_eq!(opposite_pos("top"), Some("bottom"));
        assert_eq!(opposite_pos("bottom"), Some("top"));
        assert_eq!(opposite_pos("invalid"), None);
    }

    #[test]
    fn parse_cli_list_line() {
        let s = "id 0: unknown:4242 (right) active: true, ips: {10.52.0.1}\n";
        assert_eq!(parse_pos_from_cli_list(s), Some("right".into()));
    }

    #[test]
    fn output_filter_validation() {
        assert_eq!(valid_output_filter("all"), Some(String::new()));
        assert_eq!(valid_output_filter("  "), Some(String::new()));
        assert_eq!(valid_output_filter("eDP-1"), Some("eDP-1".into()));
        assert_eq!(valid_output_filter("DP-1"), Some("DP-1".into()));
        assert_eq!(valid_output_filter("../etc/passwd"), None);
        assert_eq!(valid_output_filter("DP-1;rm"), None);
    }

    #[test]
    fn role_detection_ignores_comments() {
        let laptop_cfg = "# laptop side, 10.52.0.2 <-> tablet 10.52.0.1\n[[clients]]\nips = [\"10.52.0.1\"]\n";
        assert_eq!(detect_role_from_config(laptop_cfg), Some(LocalRole::Laptop));
        let tablet_cfg = "# tablet side, 10.52.0.1 <-> laptop 10.52.0.2\n[[clients]]\nips = [\"10.52.0.2\"]\n";
        assert_eq!(detect_role_from_config(tablet_cfg), Some(LocalRole::Tablet));
    }
}

#[cfg(test)]
mod g32_layout_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn parse_config_toml_positions_and_reject_bad_filters() {
        assert_eq!(
            parse_pos_from_config_toml("[right]\nposition = 'bottom'\n"),
            Some("bottom".into())
        );
        assert_eq!(
            parse_pos_from_config_toml("position = \"TOP\"\n"),
            Some("top".into())
        );
        assert!(parse_pos_from_config_toml("position = \"diagonal\"\n").is_none());
        assert!(valid_output_filter(&"x".repeat(65)).is_none());
        assert!(valid_output_filter("DP-1/evil").is_none());
    }
    #[test]
    fn parse_cli_list_ignores_other_ids_and_malformed_parens() {
        let raw = "id 1: host (top) active: true\nid 0: peer ()\nid 0: peer (LEFT) active: true\n";
        assert_eq!(parse_pos_from_cli_list(raw), Some("left".into()));
        assert!(parse_pos_from_cli_list("id 2: peer (right)\n").is_none());
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("clipd-outputs-{ns}"));
        fs::create_dir_all(&td).unwrap();
        fs::write(
            td.join("lan-mouse-outputs.txt"),
            "eDP-1,0,0,2944,1840\nbad,line\nDP-2,2944,0,0,1080\nDP-1,2944,0,1920,1080\n",
        )
        .unwrap();
        let txt = fs::read_to_string(td.join("lan-mouse-outputs.txt")).unwrap();
        let parsed: Vec<_> = txt
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.trim().split(',').collect();
                if p.len() != 5 {
                    return None;
                }
                let (w, h) = (p[3].parse::<i32>().ok()?, p[4].parse::<i32>().ok()?);
                (!p[0].is_empty() && w > 0 && h > 0).then(|| p[0].to_string())
            })
            .collect();
        assert_eq!(parsed, vec!["eDP-1", "DP-1"]);
        let _ = fs::remove_dir_all(td);
    }
}
