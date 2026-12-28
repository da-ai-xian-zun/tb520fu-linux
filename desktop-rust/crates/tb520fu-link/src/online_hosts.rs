// SPDX-License-Identifier: MIT
//! Shared online host table + dual-path clipboard ledger (`online_hosts.rs`).
//!
//! `tb520fu-clipd` publishes online mesh nodes to
//! `$XDG_RUNTIME_DIR/tb520fu-link/online-nodes.json`. `tb520fu-kdeconnect` reads the same
//! table and suppresses duplicate KDE Connect text clipboard sync for peers already online
//! over the wired/multi-hop link.
//!
//! `clipboard-ledger.json` is a cross-backend echo ledger: whichever backend writes
//! clipboard text records `(digest, origin, ts)`, so the other backend does not bounce the
//! same content back (anti ping-pong).

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::vfs::{ExtraWorkDisk, NodeShare};

pub const LINK_RUNTIME_DIR_NAME: &str = "tb520fu-link";
pub const ONLINE_HOSTS_FILE: &str = "online-nodes.json";
pub const CLIPBOARD_LEDGER_FILE: &str = "clipboard-ledger.json";
pub const LEDGER_TTL_MS: u64 = 3000;
pub const MAX_LEDGER_ENTRIES: usize = 32;

pub fn default_link_runtime_dir() -> PathBuf {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.is_empty() {
            return PathBuf::from(rt).join(LINK_RUNTIME_DIR_NAME);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join(LINK_RUNTIME_DIR_NAME);
        }
    }
    PathBuf::from("/tmp").join(LINK_RUNTIME_DIR_NAME)
}

pub fn default_online_hosts_path() -> PathBuf {
    default_link_runtime_dir().join(ONLINE_HOSTS_FILE)
}

pub fn default_clipboard_ledger_path() -> PathBuf {
    default_link_runtime_dir().join(CLIPBOARD_LEDGER_FILE)
}

/// One online mesh host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineHostEntry {
    pub node_id: String,
    pub display_name: String,
    #[serde(default)]
    pub hostnames: Vec<String>,
    #[serde(default)]
    pub addrs: Vec<String>,
    #[serde(default)]
    pub home: String,
    #[serde(default)]
    pub extra_disks: Vec<ExtraWorkDisk>,
    #[serde(default)]
    pub updated_ms: u64,
}

/// Shared online host table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineHostTable {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub updated_ms: u64,
    #[serde(default)]
    pub local_node_id: String,
    #[serde(default)]
    pub hosts: Vec<OnlineHostEntry>,
}

fn default_version() -> u32 {
    1
}

impl Default for OnlineHostTable {
    fn default() -> Self {
        Self {
            version: 1,
            updated_ms: 0,
            local_node_id: String::new(),
            hosts: Vec::new(),
        }
    }
}

/// Normalize a hostname / display name / IP token for case-insensitive matching.
pub fn normalize_host_token(s: &str) -> String {
    s.trim().trim_end_matches('.').to_ascii_lowercase()
}

impl OnlineHostTable {
    pub fn empty(local_node_id: impl Into<String>, updated_ms: u64) -> Self {
        Self {
            version: 1,
            updated_ms,
            local_node_id: local_node_id.into(),
            hosts: Vec::new(),
        }
    }

    /// Build a table from link-side `NodeShare` entries. `identities` supplies extra
    /// hostnames/addresses per `node_id` (mesh peer identities).
    pub fn from_node_shares(
        local_node_id: &str,
        nodes: &[NodeShare],
        identities: &[(String, Vec<String>, Vec<String>)],
        updated_ms: u64,
    ) -> Self {
        let mut hosts = Vec::new();
        for n in nodes {
            if !n.online {
                continue;
            }
            let mut hostnames = vec![normalize_host_token(&n.display_name)];
            let mut addrs: Vec<String> = Vec::new();
            for (nid, hs, ips) in identities {
                if nid == &n.node_id {
                    hostnames.extend(hs.iter().map(|s| normalize_host_token(s)));
                    addrs.extend(ips.iter().map(|s| normalize_host_token(s)));
                }
            }
            hostnames.sort();
            hostnames.dedup();
            addrs.sort();
            addrs.dedup();
            hosts.push(OnlineHostEntry {
                node_id: n.node_id.clone(),
                display_name: n.display_name.clone(),
                hostnames,
                addrs,
                home: n.home.clone(),
                extra_disks: n.extra_disks.clone(),
                updated_ms,
            });
        }
        hosts.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        Self {
            version: 1,
            updated_ms,
            local_node_id: local_node_id.to_string(),
            hosts,
        }
    }

    /// Find a link-online host matching KDE Connect peer metadata.
    pub fn find_online(
        &self,
        device_name: Option<&str>,
        peer_ip: Option<&str>,
        hostnames: &[&str],
    ) -> Option<&OnlineHostEntry> {
        let name = device_name.map(normalize_host_token).unwrap_or_default();
        let ip = peer_ip.map(normalize_host_token).unwrap_or_default();
        let extra: Vec<String> = hostnames
            .iter()
            .map(|s| normalize_host_token(s))
            .filter(|s| !s.is_empty())
            .collect();
        self.hosts.iter().find(|h| {
            let display = normalize_host_token(&h.display_name);
            let node_id = normalize_host_token(&h.node_id);
                        (!name.is_empty()
                && (display == name
                    || node_id == name
                    || h.hostnames.iter().any(|x| x == &name)))
                || (!ip.is_empty()
                    && (h.addrs.iter().any(|x| x == &ip)
                        || display == ip
                        || node_id == ip))
                || extra.iter().any(|e| {
                    display == *e || node_id == *e || h.hostnames.iter().any(|x| x == e)
                })
        })
    }
}

/// True when KDE Connect peer metadata already corresponds to a link-online host.
pub fn peer_matches_link_online(
    table: &OnlineHostTable,
    device_name: &str,
    peer_ip: &str,
    extra_hostnames: &[&str],
) -> bool {

    table
        .find_online(
            (!device_name.is_empty()).then_some(device_name),
            (!peer_ip.is_empty()).then_some(peer_ip),
            extra_hostnames,
        )
        .is_some()
}

fn ensure_dir_0700(dir: &Path) -> std::io::Result<()> {
    if let Ok(md) = fs::symlink_metadata(dir) {
        if md.file_type().is_symlink() || !md.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "runtime dir must be a real directory",
            ));
        }
    } else {
        fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_json_atomic(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir_0700(parent)?;
    }
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing symlink state file",
            ));
        }
    }
    let data = serde_json::to_vec_pretty(value)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    f.write_all(&data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

impl OnlineHostTable {
    pub fn load_from_path(path: &Path) -> std::io::Result<Self> {
        let raw = fs::read(path)?;
        serde_json::from_slice::<Self>(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        write_json_atomic(path, self)
    }
}

/// Cross-backend clipboard echo ledger entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardLedgerEntry {
    pub digest: String,
    pub origin: String,
    pub ts_ms: u64,
}

/// Cross-backend clipboard echo ledger (bounded FIFO).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ClipboardLedger {
    #[serde(default)]
    pub entries: VecDeque<ClipboardLedgerEntry>,
}

impl ClipboardLedger {
    pub fn load_from_path(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Self>(&raw).ok())
            .unwrap_or_default()
    }
    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        write_json_atomic(path, self)
    }

    pub fn prune(&mut self, now_ms: u64, ttl_ms: u64) {
        while let Some(front) = self.entries.front() {
            if now_ms.saturating_sub(front.ts_ms) >= ttl_ms {
                self.entries.pop_front();
            } else {
                break;
            }
        }
        while self.entries.len() > MAX_LEDGER_ENTRIES {
            self.entries.pop_front();
        }
    }

    pub fn record(&mut self, digest: &str, origin: &str, now_ms: u64) {
        self.entries.push_back(ClipboardLedgerEntry {
            digest: digest.to_string(),
            origin: origin.to_string(),
            ts_ms: now_ms,
        });
        while self.entries.len() > MAX_LEDGER_ENTRIES {
            self.entries.pop_front();
        }
    }

    /// True when `digest` was recently written by a different clipboard backend.
    pub fn is_other_backend_recent(
        &mut self,
        digest: &str,
        own_origin: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> bool {
        self.prune(now_ms, ttl_ms);
        self.entries.iter().any(|e| {
            e.digest == digest
                && !e.origin.eq_ignore_ascii_case(own_origin)
                && now_ms.saturating_sub(e.ts_ms) < ttl_ms
        })
    }
}

/// Record a clipboard write from one backend into the runtime ledger file.
pub fn record_clipboard_origin(
    path: &Path,
    digest: &str,
    origin: &str,
    now_ms: u64,
) -> std::io::Result<()> {
    let mut ledger = ClipboardLedger::load_from_path(path);
    ledger.record(digest, origin, now_ms);
    ledger.write_to_path(path)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Dual-path decision for KDE Connect text clipboard: skip when the peer is already
/// link-online OR the same text was just handled by the link backend.
pub fn should_suppress_kdeconnect_clipboard(
    table: &OnlineHostTable,
    ledger: &mut ClipboardLedger,
    device_name: &str,
    peer_ip: &str,
    text_digest: &str,
    now_ms: u64,
) -> bool {
    if peer_matches_link_online(table, device_name, peer_ip, &[]) {
        return true;
    }
    ledger.is_other_backend_recent(text_digest, "kdeconnect", now_ms, LEDGER_TTL_MS)
}

/// Dual-path decision for the link clipboard: skip when KDE Connect just delivered the
/// same text (cross-backend echo).
pub fn should_suppress_link_clipboard(
    ledger: &mut ClipboardLedger,
    text_digest: &str,
    now_ms: u64,
) -> bool {
    ledger.is_other_backend_recent(text_digest, "link", now_ms, LEDGER_TTL_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::ExtraWorkDisk;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_state_path(tag: &str, file: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("tb520fu-online-{tag}-{}-{ns}", std::process::id()))
            .join(file)
    }

    fn sample_table() -> OnlineHostTable {
        let nodes = vec![
            NodeShare {
                node_id: "laptop".into(),
                display_name: "LAPTOP".into(),
                home: "/home/alice".into(),
                extra_disks: vec![ExtraWorkDisk { name: "data".into(), path: "/srv/work".into() }],
                online: true,
            },
            NodeShare {
                node_id: "desktop".into(),
                display_name: "workstation".into(),
                home: "/home/charlie".into(),
                extra_disks: vec![],
                online: true,
            },
        ];
        let identities = vec![
            (
                "laptop".to_string(),
                vec!["laptop-host".to_string()],
                vec!["192.168.42.1".to_string()],
            ),
            (
                "desktop".to_string(),
                vec!["workstation-pc".to_string()],
                vec!["192.168.42.237".to_string()],
            ),
        ];
        OnlineHostTable::from_node_shares("yoga-tb520fu", &nodes, &identities, 1234)
    }

    #[test]
    fn online_table_matches_by_display_name_hostname_and_ip() {
        let table = sample_table();
        assert_eq!(table.hosts.len(), 2);
        assert!(peer_matches_link_online(&table, "LAPTOP", "", &[]));
        assert!(peer_matches_link_online(&table, "laptop", "", &[]));
        assert!(peer_matches_link_online(&table, "", "192.168.42.1", &[]));
        assert!(peer_matches_link_online(&table, "", "", &["workstation-pc"]));
        assert!(peer_matches_link_online(&table, "workstation", "192.168.42.237", &[]));
        assert!(!peer_matches_link_online(&table, "phone-tb520fu", "192.168.42.99", &[]));
        assert!(!peer_matches_link_online(&table, "", "", &[]));
    }

    #[test]
    fn online_table_roundtrips_atomically_without_tmp_file() {
        let path = tmp_state_path("table", ONLINE_HOSTS_FILE);
        let table = sample_table();
        table.write_to_path(&path).unwrap();
        let loaded = OnlineHostTable::load_from_path(&path).unwrap();
        assert_eq!(loaded, table);
        let files: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec![ONLINE_HOSTS_FILE.to_string()]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn clipboard_ledger_suppresses_cross_backend_ping_pong() {
        let path = tmp_state_path("pingpong", CLIPBOARD_LEDGER_FILE);
        let now = 100_000u64;
        record_clipboard_origin(&path, "sha256-aaa", "link", now).unwrap();
        let mut ledger = ClipboardLedger::load_from_path(&path);
        assert!(should_suppress_kdeconnect_clipboard(
            &OnlineHostTable::default(),
            &mut ledger,
            "unknown-device",
            "192.168.42.99",
            "sha256-aaa",
            now + 500
        ));
        assert!(!should_suppress_link_clipboard(&mut ledger, "sha256-aaa", now + 500));
        assert!(!should_suppress_link_clipboard(&mut ledger, "sha256-bbb", now + 500));
        // KDE Connect origin must conversely suppress the link backend's re-broadcast.
        record_clipboard_origin(&path, "sha256-kk", "kdeconnect", now + 600).unwrap();
        let mut ledger2 = ClipboardLedger::load_from_path(&path);
        assert!(should_suppress_link_clipboard(&mut ledger2, "sha256-kk", now + 800));
        assert!(!should_suppress_kdeconnect_clipboard(
            &OnlineHostTable::default(),
            &mut ledger2,
            "unknown-device",
            "192.168.42.99",
            "sha256-kk",
            now + 800
        ));
        assert!(!should_suppress_link_clipboard(
            &mut ledger,
            "sha256-aaa",
            now + LEDGER_TTL_MS + 1
        ));

        let now2 = now + 10_000;
        record_clipboard_origin(&path, "sha256-ccc", "kdeconnect", now2).unwrap();
        let mut ledger = ClipboardLedger::load_from_path(&path);
        assert!(should_suppress_link_clipboard(&mut ledger, "sha256-ccc", now2 + 250));
        let table = sample_table();
        assert!(should_suppress_kdeconnect_clipboard(
            &table,
            &mut ledger,
            "LAPTOP",
            "192.168.42.1",
            "sha256-ddd",
            now2 + 250
        ));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
