// SPDX-License-Identifier: MIT
//! Isomorphic path clipboard translation + anti ping-pong guard (`isopath.rs`).
//!
//! Every shared file is addressable on every node (including the originating machine) as
//! the universal path `~/并肩/<node-name>/<rel>`. `$HOME/并肩/<local-node>` is a symlink
//! to `$HOME`, remote node entries point at `/run/user/$UID/tb520fu-link/mnt/<node>`.
//!
//! The module translates:
//! - plain absolute local paths (inside `$HOME` or explicit extra work disks) ->
//!   `~/并肩/<node>/<rel>`;
//! - `file://` URIs -> `file://` + percent-encoded `~/并肩/<node>/<rel>`;
// - vs. inbound universal paths/URIs -> a local absolute path / valid local `file://` URI.
//!
//! A bounded [`PingPongGuard`] drops echoed clipboard updates instead of broadcasting them
//! in an endless loop.
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ring::digest::{digest, SHA256};

use crate::vfs::{is_part_temp_name, sanitize_node_name, ExtraWorkDisk, ISOPATH_ROOT_NAME};

/// Default anti ping-pong cooldown for clipboard echoes.
pub const DEFAULT_ECHO_COOLDOWN: Duration = Duration::from_secs(3);

/// Mapping context for one machine.
#[derive(Debug, Clone)]
pub struct IsoPathMapper {
    /// Logical local `$HOME` (e.g. `/home/alice`).
    pub home: PathBuf,
    /// Local mother FUSE mount (`/run/user/$UID/tb520fu-link/mnt`).
    pub mount_path: PathBuf,
    /// Sanitized local node display name used as `~/并肩/<name>`.
    pub local_node_name: String,
    /// Extra work disks exposed under the node namespace (`<node-name>/<disk-name>/...`).
    pub extra_disks: Vec<ExtraWorkDisk>,
}

impl IsoPathMapper {
    pub fn new(
        home: impl Into<PathBuf>,
        mount_path: impl Into<PathBuf>,
        local_node_name: impl Into<String>,
    ) -> Self {
        Self {
            home: home.into(),
            mount_path: mount_path.into(),
            local_node_name: sanitize_node_name(&local_node_name.into()),
            extra_disks: Vec::new(),
        }
    }

    pub fn with_extra_disks(mut self, disks: Vec<ExtraWorkDisk>) -> Self {
        self.extra_disks = disks;
        self
    }

    pub fn with_local_node_name(mut self, name: impl Into<String>) -> Self {
        self.local_node_name = sanitize_node_name(&name.into());
        self
    }

    pub fn iso_root(&self) -> PathBuf {
        self.home.join(ISOPATH_ROOT_NAME)
    }

    fn home_str(&self) -> String {
        clean_abs_path(&self.home.to_string_lossy())
            .unwrap_or_else(|| self.home.to_string_lossy().into_owned())
    }

    fn iso_root_str(&self) -> String {
        format!("{}/{}", self.home_str(), ISOPATH_ROOT_NAME)
    }

    /// If `abs` is already `$HOME/并肩/<node>/<rel>`, return the universal path
    /// `~/并肩/<node>/<rel>` without adding another local-node layer.
    fn normalize_existing_isopath(&self, abs: &str) -> Option<String> {
        let iso = self.iso_root_str();
        let rest = abs.strip_prefix(&format!("{iso}/"))?;
        validate_universal_rel(rest)?;
        Some(format!("~/{ISOPATH_ROOT_NAME}/{rest}"))
    }

    /// Convert a local absolute path inside a shared root into the universal
    /// `~/并肩/<node>/<rel>` path. Returns `None` when the path is outside the shared scope
    /// or touches top-level hidden home credentials (never translated).
    pub fn local_path_to_universal(&self, abs: &str) -> Option<String> {
        let abs = clean_abs_path(abs)?;
        if let Some(already) = self.normalize_existing_isopath(&abs) {
            return Some(already);
        }
        let home = self.home_str();
        let node = sanitize_node_name(&self.local_node_name);
        if let Some(rel) = abs.strip_prefix(&format!("{home}/")) {
            if !validate_shareable_rel(rel) {
                return None;
            }
            // A local path already under ~/并肩/<node>/... must also be rejected when
            // its post-node first component is hidden (symlink-alias credential path).
            if let Some(rest) = rel.strip_prefix(&format!("{ISOPATH_ROOT_NAME}/")) {
                if validate_universal_rel(rest).is_none() {
                    return None;
                }
            }
            return Some(format!("~/{ISOPATH_ROOT_NAME}/{node}/{rel}"));
        }
        // Extra work disks: longest path prefix first.
        let mut disks = self.extra_disks.clone();
        disks.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
        for disk in disks {
            let Some(dp) = clean_abs_path(&disk.path) else {
                continue;
            };
            if let Some(rel) = abs.strip_prefix(&format!("{dp}/")) {
                if !validate_shareable_rel(rel) {
                    return None;
                }
                let disk_name = sanitize_node_name(&disk.name);
                return Some(format!("~/{ISOPATH_ROOT_NAME}/{node}/{disk_name}/{rel}"));
            }
        }
        None
    }

    /// Convert universal path to a locally usable absolute path.
    pub fn universal_to_local_path(&self, universal: &str) -> Option<String> {
        let rest = universal.strip_prefix(&format!("~/{ISOPATH_ROOT_NAME}/"))?;
        let (node, rel) = rest.split_once('/')?;
        validate_universal_rel(&format!("{node}/{rel}"))?;
        let node = sanitize_node_name(node);
        let home = self.home_str();
        if node.eq_ignore_ascii_case(&sanitize_node_name(&self.local_node_name)) {
            for disk in &self.extra_disks {
                let dname = sanitize_node_name(&disk.name);
                if let Some(sub) = rel.strip_prefix(&format!("{dname}/")) {
                    let dp = clean_abs_path(&disk.path)?;
                    return Some(format!("{dp}/{sub}"));
                }
                if rel == dname {
                    return clean_abs_path(&disk.path);
                }
            }
            return Some(format!("{home}/{rel}"));
        }
        Some(format!("{home}/{ISOPATH_ROOT_NAME}/{node}/{rel}"))
    }

    /// Convert a universal path to a local file URI.
    pub fn universal_to_local_uri(&self, universal: &str) -> Option<String> {
        let local = self.universal_to_local_path(universal)?;
        Some(format_file_uri(&local))
    }
}

/// Lexically clean an absolute path: reject `..`, collapse duplicate `/` and trailing `/`.
pub fn clean_abs_path(raw: &str) -> Option<String> {
    if !raw.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return None;
        }
        out.push(comp);
    }
    Some(format!("/{}", out.join("/")))
}

/// Validate a universal relative path (`<node>/<rel>`): node itself and the first
/// component of `<rel>` must not be hidden (e.g. reject `.ssh`, `.bashrc` targets).
pub fn validate_universal_rel(rest: &str) -> Option<()> {
    let mut comps = rest.split('/').filter(|c| !c.is_empty());
    let node = comps.next()?;
    if node.starts_with('.') {
        return None;
    }
    let rel: Vec<&str> = comps.collect();
    if !rel.is_empty() && !validate_shareable_rel(&rel.join("/")) {
        return None;
    }
    Some(())
}

/// Relative path shareable when no `..`, no NUL, no part temp, and first component is not hidden.
pub fn validate_shareable_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let mut first = true;
    for comp in rel.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return false;
        }
        if is_part_temp_name(comp) {
            return false;
        }
        if first && comp.starts_with('.') {
            return false;
        }
        first = false;
    }
    !first
}

/// RFC 3986 style percent-encoding for file URIs (keeps `/` and unreserved chars).
pub fn percent_encode_uri_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len() * 2);
    for ch in path.chars() {
        if !ch.is_ascii() {
            out.push(ch);
            continue;
        }
        let b = ch as u8;
        let keep = ch.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
        if keep {
            out.push(ch);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-decode a URI path. Rejects malformed escapes or invalid UTF-8.
pub fn percent_decode_uri_path(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Format an absolute path as a `file://` URI.
pub fn format_file_uri(abs_path: &str) -> String {
    format!("file://{}", percent_encode_uri_path(abs_path))
}

/// Extract the decoded path from a `file://` URI.
pub fn parse_file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    percent_decode_uri_path(rest)
}

/// Translate one outbound line (path or `file://` URI). Returns `Some` when changed.
fn translate_line_out(line: &str, mapper: &IsoPathMapper) -> Option<String> {
    let (core, cr) = match line.strip_suffix('\r') {
        Some(c) => (c, "\r"),
        None => (line, ""),
    };
    if core.is_empty() {
        return None;
    }
    if core.starts_with("file://") {
        let decoded = parse_file_uri_path(core)?;
        if decoded.starts_with("~/") {
            return None;
        }
        if decoded.starts_with('/') {
            let uni = mapper.local_path_to_universal(&decoded)?;
            let uri = format!("file://{}", percent_encode_uri_path(&uni));
            return Some(format!("{uri}{cr}"));
        }
        return None;
    }
    if core.starts_with('/') {
        let uni = mapper.local_path_to_universal(core)?;
        return Some(format!("{uni}{cr}"));
    }
    None
}

/// Translate whole outbound clipboard text (multi-line paths / `file://` URI list).
pub fn translate_text_out(raw: &str, mapper: &IsoPathMapper) -> Option<String> {
    let mut out = String::with_capacity(raw.len() + 32);
    let mut changed = false;
    for chunk in raw.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (chunk, ""),
        };
        match translate_line_out(line, mapper) {
            Some(t) => {
                out.push_str(&t);
                out.push_str(nl);
                changed = true;
            }
            None => out.push_str(chunk),
        }
    }
    changed.then_some(out)
}

fn translate_line_in(line: &str, mapper: &IsoPathMapper) -> Option<String> {
    let (core, cr) = match line.strip_suffix('\r') {
        Some(c) => (c, "\r"),
        None => (line, ""),
    };
    if core.is_empty() {
        return None;
    }
    if core.starts_with("file://") {
        let decoded = parse_file_uri_path(core)?;
        let prefix = format!("~/{ISOPATH_ROOT_NAME}/");
        if let Some(rest) = decoded.strip_prefix(&prefix) {
            validate_universal_rel(rest)?;
            let uni = format!("~/{ISOPATH_ROOT_NAME}/{rest}");
            let local_uri = mapper.universal_to_local_uri(&uni)?;
            return Some(format!("{local_uri}{cr}"));
        }
        return None;
    }
    let prefix = format!("~/{ISOPATH_ROOT_NAME}/");
    if let Some(rest) = core.strip_prefix(&prefix) {
        validate_universal_rel(rest)?;
        let uni = format!("~/{ISOPATH_ROOT_NAME}/{rest}");
        let local = mapper.universal_to_local_path(&uni)?;
        return Some(format!("{local}{cr}"));
    }
    None
}

/// Translate inbound universal clipboard text into locally usable paths/URIs.
pub fn translate_text_in(raw: &str, mapper: &IsoPathMapper) -> Option<String> {
    let mut out = String::with_capacity(raw.len() + 16);
    let mut changed = false;
    for chunk in raw.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (chunk, ""),
        };
        match translate_line_in(line, mapper) {
            Some(t) => {
                out.push_str(&t);
                out.push_str(nl);
                changed = true;
            }
            None => out.push_str(chunk),
        }
    }
    changed.then_some(out)
}

/// Hex SHA-256 digest helper for echo suppression.
pub fn digest_hex(bytes: &[u8]) -> String {
    crate::mesh::hex_encode(digest(&SHA256, bytes).as_ref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EchoDir {
    Outbound,
    Inbound,
}

#[derive(Debug, Clone)]
struct EchoEntry {
    digest: String,
    dir: EchoDir,
    at: Instant,
}

/// Bounded recent-digest guard against clipboard ping-pong between nodes / backends.
#[derive(Debug, Clone)]
pub struct PingPongGuard {
    cooldown: Duration,
    capacity: usize,
    recent: VecDeque<EchoEntry>,
}

impl PingPongGuard {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            capacity: 64,
            recent: VecDeque::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.recent.front() {
            if now.saturating_duration_since(front.at) >= self.cooldown {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        while self.recent.len() >= self.capacity {
            self.recent.pop_front();
        }
    }

    fn seen(&self, digest: &str, dir: EchoDir, now: Instant) -> bool {
        self.recent.iter().any(|e| {
            e.dir == dir
                && now.saturating_duration_since(e.at) < self.cooldown
                && e.digest == digest
        })
    }

    fn record(&mut self, digest: String, dir: EchoDir, now: Instant) {
        self.recent.push_back(EchoEntry { digest, dir, at: now });
        while self.recent.len() > self.capacity {
            self.recent.pop_front();
        }
    }

    /// Local clipboard change decision: false when content is an echo of a remote apply.
    pub fn should_emit_outbound(&mut self, raw: &str, wire: &str, now: Instant) -> bool {
        self.prune(now);
        let raw_d = digest_hex(raw.as_bytes());
        let wire_d = digest_hex(wire.as_bytes());
        if self.seen(&raw_d, EchoDir::Inbound, now) || self.seen(&wire_d, EchoDir::Inbound, now) {
            return false;
        }
        self.record(raw_d, EchoDir::Outbound, now);
        self.record(wire_d, EchoDir::Outbound, now);
        true
    }

    /// Remote clipboard arrival decision: false when remote content is our own outbound
    /// wire text bounced back or an exact duplicate already applied.
    pub fn should_accept_inbound(&mut self, raw: &str, local: &str, now: Instant) -> bool {
        self.prune(now);
        let raw_d = digest_hex(raw.as_bytes());
        let local_d = digest_hex(local.as_bytes());
        if self.seen(&raw_d, EchoDir::Outbound, now) || self.seen(&local_d, EchoDir::Outbound, now) {
            return false;
        }
        if self.seen(&raw_d, EchoDir::Inbound, now) && self.seen(&local_d, EchoDir::Inbound, now) {
            return false;
        }
        self.record(raw_d, EchoDir::Inbound, now);
        self.record(local_d, EchoDir::Inbound, now);
        true
    }

    /// Record a remote non-text (image) clipboard apply by digest.
    pub fn record_inbound_digest(&mut self, digest_payload: &str, now: Instant) {
        let d = digest_hex(digest_payload.as_bytes());
        self.record(d, EchoDir::Inbound, now);
    }
}

/// Clipboard transform combining isomorphic path mapping and the anti ping-pong guard.
pub struct ClipboardIsoTranslator {
    pub mapper: IsoPathMapper,
    pub guard: PingPongGuard,
    pub last_local_applied: Option<String>,
}

impl ClipboardIsoTranslator {
    pub fn new(mapper: IsoPathMapper, cooldown: Duration) -> Self {
        Self {
            mapper,
            guard: PingPongGuard::new(cooldown),
            last_local_applied: None,
        }
    }

    /// Local clipboard changed: translate out and decide whether to broadcast.
    /// `None` means this change is an echo of a remote clipboard just applied.
    pub fn on_local_clipboard(&mut self, raw: &str, now: Instant) -> Option<String> {
        if raw.is_empty() {
            return None;
        }
        if self.last_local_applied.as_deref() == Some(raw) {
            return None;
        }
        let wire = translate_text_out(raw, &self.mapper).unwrap_or_else(|| raw.to_string());
        if !self.guard.should_emit_outbound(raw, &wire, now) {
            return None;
        }
        Some(wire)
    }

    /// Remote clipboard arrived: translate universal paths/URIs to local paths and suppress
    /// echo/duplicate payloads. Returns local clipboard text to apply.
    pub fn on_remote_clipboard(&mut self, raw: &str, now: Instant) -> Option<String> {
        if raw.is_empty() {
            return None;
        }
        let local = translate_text_in(raw, &self.mapper).unwrap_or_else(|| raw.to_string());
        if !self.guard.should_accept_inbound(raw, &local, now) {
            return None;
        }
        self.last_local_applied = Some(local.clone());
        Some(local)
    }
}

/// Ensure `$HOME/并肩/<remote-node>` symlinks to the mother mount entry so the universal
/// path `~/并肩/<remote-node>/<rel>` resolves on every node.
pub fn ensure_isopath_node_symlinks(
    home: &Path,
    mount_path: &Path,
    local_node_name: &str,
    remote_node_names: &[String],
) -> Result<(), crate::vfs::VfsError> {
    let iso_root = home.join(ISOPATH_ROOT_NAME);
    fs::create_dir_all(&iso_root).map_err(|e| crate::vfs::VfsError::Io(e.to_string()))?;
    crate::vfs::ensure_local_isopath_symlink(home, local_node_name)?;
    crate::vfs::ensure_mother_entry_symlink(home, mount_path)?;
    let local_name = sanitize_node_name(local_node_name);
    for name in remote_node_names {
        let name = sanitize_node_name(name);
        if name.eq_ignore_ascii_case(&local_name) {
            continue;
        }
        let link = iso_root.join(&name);
        let target = mount_path.join(&name);
        if let Ok(md) = fs::symlink_metadata(&link) {
            if md.file_type().is_symlink() {
                if fs::read_link(&link).ok().as_deref() == Some(target.as_path()) {
                    continue;
                }
                let _ = fs::remove_file(&link);
            } else {
                continue;
            }
        }
        let _ = std::os::unix::fs::symlink(&target, &link);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::ExtraWorkDisk;

    fn acer_mapper() -> IsoPathMapper {
        IsoPathMapper::new("/home/alice", "/run/user/1000/tb520fu-link/mnt", "LAPTOP")
    }

    fn yoga_mapper() -> IsoPathMapper {
        IsoPathMapper::new("/home/yoga", "/run/user/1001/tb520fu-link/mnt", "yoga-tb520fu")
            .with_extra_disks(vec![ExtraWorkDisk { name: "data".into(), path: "/srv/work".into() }])
    }

    #[test]
    fn plain_paths_map_bidirectionally_to_universal_isopath() {
        let mapper = acer_mapper();
        assert_eq!(
            mapper.local_path_to_universal("/home/alice/proj/notes.txt").unwrap(),
            "~/并肩/LAPTOP/proj/notes.txt"
        );
        assert_eq!(
            mapper.local_path_to_universal("/home/alice/proj/.git/config").unwrap(),
            "~/并肩/LAPTOP/proj/.git/config"
        );
        assert!(mapper.local_path_to_universal("/home/alice/.ssh/id_rsa").is_none());
        assert!(mapper.local_path_to_universal("/home/alice/.bashrc").is_none());
        assert!(mapper.local_path_to_universal("/home/alice/../etc/passwd").is_none());
        assert!(mapper.local_path_to_universal("/etc/passwd").is_none());
        assert_eq!(
            mapper.local_path_to_universal("/home/alice/并肩/LAPTOP/proj/a.txt").unwrap(),
            "~/并肩/LAPTOP/proj/a.txt"
        );
        assert_eq!(
            mapper.universal_to_local_path("~/并肩/LAPTOP/proj/notes.txt").unwrap(),
            "/home/alice/proj/notes.txt"
        );
        assert_eq!(
            mapper.universal_to_local_path("~/并肩/workstation/work/movie.mov").unwrap(),
            "/home/alice/并肩/workstation/work/movie.mov"
        );
        assert!(mapper.universal_to_local_path("~/并肩/").is_none());
        assert!(mapper.universal_to_local_path("~/并肩/LAPTOP/../etc").is_none());
        assert!(mapper.universal_to_local_path("~/并肩/.ssh").is_none());
    }

    #[test]
    fn extra_work_disk_maps_under_node_namespace() {
        let m = yoga_mapper();
        assert_eq!(
            m.local_path_to_universal("/srv/work/work/a.mkv").unwrap(),
            "~/并肩/yoga-tb520fu/data/work/a.mkv"
        );
        assert_eq!(
            m.universal_to_local_path("~/并肩/yoga-tb520fu/data/work/a.mkv").unwrap(),
            "/srv/work/work/a.mkv"
        );
        assert_eq!(
            m.local_path_to_universal("/home/yoga/doc.md").unwrap(),
            "~/并肩/yoga-tb520fu/doc.md"
        );
    }

    #[test]
    fn file_uri_paths_and_universal_uris_round_trip() {
        let acer = acer_mapper();
        let yoga = yoga_mapper();
        let out = translate_text_out("file:///home/alice/proj/meeting%20notes.txt", &acer).unwrap();
        assert_eq!(out, "file://~/并肩/LAPTOP/proj/meeting%20notes.txt");
        let inbound = translate_text_in(&out, &yoga).unwrap();
        assert_eq!(inbound, "file:///home/yoga/并肩/LAPTOP/proj/meeting%20notes.txt");
        let out2 = translate_text_out("file:///home/yoga/图片/截图.png", &yoga).unwrap();
        assert_eq!(out2, "file://~/并肩/yoga-tb520fu/图片/截图.png");
        let inbound2 = translate_text_in(&out2, &acer).unwrap();
        assert_eq!(inbound2, "file:///home/alice/并肩/yoga-tb520fu/图片/截图.png");
        assert!(translate_text_out("hello world", &acer).is_none());
        assert!(translate_text_in("hello world", &yoga).is_none());
        let list = "file:///home/alice/a%20b.txt\r\nhttps://example.com/x\r\n/home/alice/proj/c.txt\r\n";
        let out3 = translate_text_out(list, &acer).unwrap();
        assert_eq!(
            out3,
            "file://~/并肩/LAPTOP/a%20b.txt\r\nhttps://example.com/x\r\n~/并肩/LAPTOP/proj/c.txt\r\n"
        );
        let back = translate_text_in(&out3, &acer).unwrap();
        assert_eq!(
            back,
            "file:///home/alice/a%20b.txt\r\nhttps://example.com/x\r\n/home/alice/proj/c.txt\r\n"
        );
        assert!(translate_text_out("/home/alice/.ssh/id_rsa", &acer).is_none());
        assert!(translate_text_out("/home/alice/proj/../secret", &acer).is_none());
    }

    #[test]
    fn ping_pong_guard_suppresses_remote_echo_and_local_reapply_loop() {
        let acer = acer_mapper();
        let yoga = yoga_mapper();
        let now = Instant::now();
        let mut tx = ClipboardIsoTranslator::new(acer.clone(), Duration::from_secs(3));
        let mut rx = ClipboardIsoTranslator::new(yoga, Duration::from_secs(3));

        let wire = tx.on_local_clipboard("/home/alice/proj/spec.md", now).unwrap();
        assert_eq!(wire, "~/并肩/LAPTOP/proj/spec.md");
        let applied = rx.on_remote_clipboard(&wire, now).unwrap();
        assert_eq!(applied, "/home/yoga/并肩/LAPTOP/proj/spec.md");
        assert!(rx.on_local_clipboard(&applied, now + Duration::from_millis(100)).is_none());
        assert!(tx.on_remote_clipboard(&wire, now + Duration::from_millis(200)).is_none());

        let fresh = rx
            .on_local_clipboard("/home/yoga/doc/new.txt", now + Duration::from_millis(300))
            .unwrap();
        assert_eq!(fresh, "~/并肩/yoga-tb520fu/doc/new.txt");
        let recv2 = tx.on_remote_clipboard(&fresh, now + Duration::from_millis(400)).unwrap();
        assert_eq!(recv2, "/home/alice/并肩/yoga-tb520fu/doc/new.txt");
        assert!(tx.on_local_clipboard(&recv2, now + Duration::from_millis(500)).is_none());

        let late = tx
            .on_local_clipboard("/home/alice/proj/spec.md", now + Duration::from_secs(10))
            .unwrap();
        assert_eq!(late, "~/并肩/LAPTOP/proj/spec.md");
        assert_eq!(
            tx.on_local_clipboard("just text", now + Duration::from_secs(11)),
            Some("just text".into())
        );
    }

    #[test]
    fn uri_echo_is_suppressed_across_backends() {
        let acer = acer_mapper();
        let yoga = yoga_mapper();
        let now = Instant::now();
        let mut tx = ClipboardIsoTranslator::new(acer, Duration::from_secs(3));
        let mut rx = ClipboardIsoTranslator::new(yoga, Duration::from_secs(3));
        let wire = tx
            .on_local_clipboard("file:///home/alice/a%20b.txt", now)
            .unwrap();
        assert_eq!(wire, "file://~/并肩/LAPTOP/a%20b.txt");
        let applied = rx.on_remote_clipboard(&wire, now).unwrap();
        assert_eq!(applied, "file:///home/yoga/并肩/LAPTOP/a%20b.txt");
        assert!(rx.on_local_clipboard(&applied, now + Duration::from_millis(50)).is_none());
        assert!(tx.on_remote_clipboard(&wire, now + Duration::from_millis(60)).is_none());
    }

    #[test]
    fn symlink_alias_paths_to_hidden_home_entries_are_rejected() {
        let mapper = acer_mapper();
        assert!(mapper.local_path_to_universal("/home/alice/并肩/LAPTOP/.ssh/id_rsa").is_none());
        assert!(mapper.local_path_to_universal("/home/alice/并肩/LAPTOP/.bashrc").is_none());
        assert!(mapper.universal_to_local_path("~/并肩/LAPTOP/.ssh/id_rsa").is_none());
        assert!(mapper.universal_to_local_path("~/并肩/LAPTOP/.bashrc").is_none());
        // Deep .git under the node path remains allowed.
        assert_eq!(
            mapper.universal_to_local_path("~/并肩/LAPTOP/proj/.git/config").unwrap(),
            "/home/alice/proj/.git/config"
        );
    }
}
