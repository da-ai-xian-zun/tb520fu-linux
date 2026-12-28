// SPDX-License-Identifier: MIT
//! Shared online-host table + dual-path clipboard dedup for KDE Connect.
//!
//! `tb520fu-clipd` publishes currently online link nodes into
//! `$XDG_RUNTIME_DIR/tb520fu-link/online-nodes.json`. If a KDE Connect peer matches one
//! of those hosts (wired or multi-hop online), automatic KDE Connect text clipboard sync is
//! suppressed so the same clipboard is only carried by one path. The shared
//! `clipboard-ledger.json` additionally blocks click/data ping-pong between the two backends.

use std::net::IpAddr;

use tb520fu_link::online_hosts::{
    default_clipboard_ledger_path, default_online_hosts_path, now_ms, record_clipboard_origin,
    should_suppress_kdeconnect_clipboard, ClipboardLedger, OnlineHostTable,
};

/// Load the current link-online host table; missing/invalid file degrades to empty table.
pub fn load_link_online_table() -> OnlineHostTable {
    OnlineHostTable::load_from_path(&default_online_hosts_path()).unwrap_or_default()
}

/// Decision used before sending or applying a KDE Connect text clipboard packet/event.
pub fn should_suppress_kdeconnect_text_clipboard(
    peer_name: &str,
    peer_ip: Option<IpAddr>,
    content: &str,
    now: u64,
) -> bool {
    if content.is_empty() {
        return false;
    }
    let digest = crate::tls::sha256_hex(content.as_bytes());
    let ip = peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
    let table = load_link_online_table();
    let path = default_clipboard_ledger_path();
    let mut ledger = ClipboardLedger::load_from_path(&path);
    should_suppress_kdeconnect_clipboard(&table, &mut ledger, peer_name, &ip, &digest, now)
}

/// Record a KDE Connect clipboard write so the link backend does not echo it back.
pub fn record_kdeconnect_clipboard_write(content: &str, now: u64) {
    if content.is_empty() {
        return;
    }
    let digest = crate::tls::sha256_hex(content.as_bytes());
    let _ = record_clipboard_origin(&default_clipboard_ledger_path(), &digest, "kdeconnect", now);
}

/// Convenience wrapper using current wall-clock `now_ms()`.
pub fn should_suppress_kdeconnect_text_clipboard_now(
    peer_name: &str,
    peer_ip: Option<IpAddr>,
    content: &str,
) -> bool {
    should_suppress_kdeconnect_text_clipboard(peer_name, peer_ip, content, now_ms())
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tb520fu_link::vfs::NodeShare;

    #[test]
    fn suppression_uses_shared_state_files_and_ledger() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("tb520fu-kc-dual-{}-{ns}", std::process::id()));
        std::fs::create_dir_all(dir.join("tb520fu-link")).unwrap();
        // SAFETY: single-threaded test process or this test owns the env var.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &dir);
        }
        let nodes = vec![NodeShare {
            node_id: "desktop".into(),
            display_name: "workstation".into(),
            home: "/home/charlie".into(),
            extra_disks: vec![],
            online: true,
        }];
        let identities = vec![(
            "desktop".to_string(),
            vec!["workstation-pc".to_string()],
            vec!["192.168.42.237".to_string()],
        )];
        let table = OnlineHostTable::from_node_shares("local", &nodes, &identities, 1);
        table.write_to_path(&default_online_hosts_path()).unwrap();
        let now = now_ms();
        // Link-online peer (matched by display name / IP) suppresses KDE Connect text sync.
        assert!(should_suppress_kdeconnect_text_clipboard(
            "workstation",
            Some("192.168.42.237".parse::<IpAddr>().unwrap()),
            "hello",
            now
        ));
        assert!(should_suppress_kdeconnect_text_clipboard(
            "SomeoneElse",
            Some("192.168.42.237".parse::<IpAddr>().unwrap()),
            "hello",
            now
        ));
        // Non-link peer is allowed.
        assert!(!should_suppress_kdeconnect_text_clipboard(
            "phone",
            Some("192.168.42.99".parse::<IpAddr>().unwrap()),
            "hello",
            now
        ));
    }
}
