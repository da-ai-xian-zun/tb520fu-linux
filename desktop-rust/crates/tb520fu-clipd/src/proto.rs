// SPDX-License-Identifier: MIT
//! Wire protocol, URI encoding/decoding, path sanitization, and manifest helpers
//! for `tb520fu-clipd` (text, image, and lazy on-demand file copy/paste).

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MAX_BLOB_BYTES: u64 = 25 * 1024 * 1024; // 25 MiB for PNG/JPEG/text
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB for plain text
pub const MAX_MANIFEST_FILES: usize = 500;
pub const MAX_MANIFEST_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub rel_path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileManifest {
    pub token: String,
    /// Top-level entry names inside the batch directory (exposed in `text/uri-list`).
    pub roots: Vec<String>,
    /// All directories and regular files to materialize inside the batch directory.
    pub entries: Vec<FileEntry>,
    pub total_bytes: u64,
}

/// Audited SHA-256 hex digest via `ring::digest::SHA256` (Zero DIY crypto; closes `V2`).
pub fn sha256_hex(chunks: &[&[u8]]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for chunk in chunks {
        ctx.update(chunk);
    }
    let digest = ctx.finish();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest.as_ref() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn blob_digest(mime: &str, bytes: &[u8]) -> String {
    sha256_hex(&[b"blob\0", mime.as_bytes(), b"\0", bytes])
}

pub fn manifest_digest(manifest: &FileManifest) -> String {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"files\0");
    for e in &manifest.entries {
        buf.extend_from_slice(e.rel_path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&e.size.to_le_bytes());
        buf.push(u8::from(e.is_dir));
    }
    sha256_hex(&[&buf])
}

/// Strict single-component batch token check (`[A-Za-z0-9_-]{1,64}`) blocking path traversal
/// (`../`, `/`, `\`, `.`) when joining `inbox_root.join(&manifest.token)`.
pub fn is_safe_batch_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validate an untrusted incoming `FileManifest` before storing, offering, or materializing it.
pub fn validate_incoming_manifest(m: &FileManifest) -> Result<(), &'static str> {
    if !is_safe_batch_token(&m.token) {
        return Err("invalid or multi-component batch token");
    }
    if m.roots.is_empty() || m.roots.len() > MAX_MANIFEST_FILES {
        return Err("invalid manifest roots count");
    }
    for r in &m.roots {
        if sanitize_rel_path(r).is_none() {
            return Err("unsafe root rel_path");
        }
    }
    if m.entries.is_empty() || m.entries.len() > MAX_MANIFEST_FILES {
        return Err("invalid manifest entries count");
    }
    if m.total_bytes > MAX_MANIFEST_TOTAL_BYTES {
        return Err("manifest total_bytes exceeds limit");
    }
    let mut sum = 0u64;
    for e in &m.entries {
        if sanitize_rel_path(&e.rel_path).is_none() {
            return Err("unsafe entry rel_path");
        }
        if e.is_dir && e.size != 0 {
            return Err("directory entry must have zero byte size");
        }
        sum = sum
            .checked_add(e.size)
            .ok_or("manifest entry size overflow")?;
        if sum > MAX_MANIFEST_TOTAL_BYTES || sum > m.total_bytes {
            return Err("manifest entry sizes exceed declared total or cap");
        }
    }
    Ok(())
}

/// Sanitize a relative path so it cannot escape its batch directory.
pub fn sanitize_rel_path(rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.is_empty() {
                    return None;
                }
                out.push(seg);
            }
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Parse `text/uri-list` or `x-special/gnome-copied-files` payload into local filesystem paths.
pub fn parse_uri_list(raw: &[u8]) -> Vec<PathBuf> {
    let Ok(s) = std::str::from_utf8(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line == "copy" || line == "cut" {
            continue;
        }
        let rest = if let Some(r) = line.strip_prefix("file://localhost/") {
            format!("/{r}")
        } else if let Some(r) = line.strip_prefix("file:///") {
            format!("/{r}")
        } else {
            continue;
        };
        if let Some(decoded) = percent_decode(&rest) {
            out.push(PathBuf::from(decoded));
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

pub fn percent_encode_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 16);
    out.push_str("file://");
    for &b in s.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Build a manifest and local `rel_path -> real_path` export table from copied paths.
pub fn build_file_manifest(
    paths: &[PathBuf],
    token: String,
) -> Option<(FileManifest, HashMap<String, PathBuf>)> {
    let mut roots = Vec::new();
    let mut entries = Vec::new();
    let mut export_map = HashMap::new();
    let mut used_roots: HashMap<String, usize> = HashMap::new();
    let mut total_bytes: u64 = 0;

    fn walk(
        src: &Path,
        rel: &Path,
        entries: &mut Vec<FileEntry>,
        export_map: &mut HashMap<String, PathBuf>,
        total_bytes: &mut u64,
    ) -> Result<(), ()> {
        let meta = fs::symlink_metadata(src).map_err(|_| ())?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if entries.len() >= MAX_MANIFEST_FILES {
            return Err(());
        }
        let rel_str = rel.to_string_lossy().to_string();
        if meta.is_dir() {
            entries.push(FileEntry {
                rel_path: rel_str,
                size: 0,
                is_dir: true,
            });
            let rd = fs::read_dir(src).map_err(|_| ())?;
            let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            children.sort();
            for child in children {
                let Some(name) = child.file_name() else {
                    continue;
                };
                walk(&child, &rel.join(name), entries, export_map, total_bytes)?;
            }
            Ok(())
        } else if meta.is_file() {
            let sz = meta.len();
            if sz > MAX_MANIFEST_TOTAL_BYTES.saturating_sub(*total_bytes) {
                return Err(());
            }
            *total_bytes += sz;
            entries.push(FileEntry {
                rel_path: rel_str.clone(),
                size: sz,
                is_dir: false,
            });
            export_map.insert(rel_str, src.to_path_buf());
            Ok(())
        } else {
            Ok(())
        }
    }

    for p in paths {
        if !p.exists() {
            continue;
        }
        let base = p
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .unwrap_or("item")
            .to_string();
        let count = used_roots.entry(base.clone()).or_insert(0);
        *count += 1;
        let root_name = if *count == 1 {
            base
        } else {
            format!("{base}_{count}")
        };
        if walk(
            p,
            Path::new(&root_name),
            &mut entries,
            &mut export_map,
            &mut total_bytes,
        )
        .is_err()
        {
            return None;
        }
        roots.push(root_name);
    }

    if roots.is_empty() || entries.is_empty() {
        return None;
    }

    Some((
        FileManifest {
            token,
            roots,
            entries,
            total_bytes,
        },
        export_map,
    ))
}


#[cfg(test)]
mod g32_fix01_proto_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn build_manifest_skips_symlinks_preventing_outside_exfiltration() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("clipd-fix01-sym-{ns}"));
        let secret = dir.join("secret.key");
        let shared = dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(&secret, b"private-token").unwrap();
        fs::write(shared.join("public.txt"), b"hello").unwrap();
        symlink(&secret, shared.join("leak.key")).unwrap();
        symlink(&shared, shared.join("cycle")).unwrap();
        let (m, map) = build_file_manifest(&[shared], "t-sym".into()).unwrap();
        assert!(!map.contains_key("shared/leak.key"));
        assert_eq!(map.len(), 1);
        assert_eq!(m.total_bytes, 5);
        let _ = fs::remove_dir_all(dir);
    }
}
#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(&[b"abc"]),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn uri_roundtrip_chinese_and_spaces() {
        let p = Path::new("/tmp/tb520fu-link-inbox/abc/中文 文件#1.pdf");
        let uri = percent_encode_file_uri(p);
        assert!(uri.starts_with("file:///tmp/tb520fu-link-inbox/abc/"));
        assert!(!uri.contains(' '));
        assert!(!uri.contains('#'));
        let parsed = parse_uri_list(format!("{uri}\r\n").as_bytes());
        assert_eq!(parsed, vec![p.to_path_buf()]);
    }

    #[test]
    fn sanitize_blocks_traversal() {
        assert!(sanitize_rel_path("../etc/passwd").is_none());
        assert!(sanitize_rel_path("/etc/passwd").is_none());
        assert!(sanitize_rel_path("a/../b").is_none());
        assert_eq!(
            sanitize_rel_path("docs/说明.md"),
            Some(PathBuf::from("docs/说明.md"))
        );
    }

    #[test]
    fn h01_09_validate_incoming_manifest_rejects_traversal_tokens_and_size_overflow() {
        assert!(is_safe_batch_token("190ab-1_ok"));
        assert!(!is_safe_batch_token(""));
        assert!(!is_safe_batch_token("../escaped"));
        assert!(!is_safe_batch_token("sub/dir"));
        assert!(!is_safe_batch_token(".hidden"));
        assert!(!is_safe_batch_token(&"a".repeat(65)));

        let good = FileManifest {
            token: "batch_2026-01".into(),
            roots: vec!["notes.txt".into()],
            entries: vec![FileEntry {
                rel_path: "notes.txt".into(),
                size: 12,
                is_dir: false,
            }],
            total_bytes: 12,
        };
        assert!(validate_incoming_manifest(&good).is_ok());

        let mut bad_tok = good.clone();
        bad_tok.token = "../../.ssh".into();
        assert!(validate_incoming_manifest(&bad_tok).is_err());

        let mut bad_path = good.clone();
        bad_path.entries[0].rel_path = "../authorized_keys".into();
        assert!(validate_incoming_manifest(&bad_path).is_err());

        let mut bad_size = good.clone();
        bad_size.entries[0].size = 100;
        assert!(validate_incoming_manifest(&bad_size).is_err());
    }
}

#[cfg(test)]
mod g32_proto_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[test]
    fn sha256_multi_block_and_chunked_equivalence() {
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let expected = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
        assert_eq!(sha256_hex(&[msg]), expected);
        assert_eq!(sha256_hex(&[&msg[..13], &msg[13..41], &msg[41..]]), expected);
    }
    #[test]
    fn uri_list_handles_localhost_gnome_copy_comments_and_bad_utf8() {
        let payload = b"copy\n# comment line\nfile://localhost/tmp/a%20b.txt\nfile:///tmp/c.png\nhttps://example.org/skip\n";
        let paths = parse_uri_list(payload);
        assert_eq!(paths, vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.png")]);
        assert!(parse_uri_list(&[0xff, 0xfe, 0xfd]).is_empty());
        assert!(sanitize_rel_path("").is_none());
        assert!(sanitize_rel_path("a\0b").is_none());
        assert!(sanitize_rel_path("./file.txt").is_none());
    }
    #[test]
    fn build_manifest_disambiguates_duplicate_basenames() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("clipd-proto-dup-{ns}"));
        fs::create_dir_all(dir.join("d1")).unwrap();
        fs::create_dir_all(dir.join("d2")).unwrap();
        let f1 = dir.join("d1/report.txt");
        let f2 = dir.join("d2/report.txt");
        fs::write(&f1, b"one").unwrap();
        fs::write(&f2, b"two-bytes").unwrap();
        let (m, map) = build_file_manifest(&[f1.clone(), f2.clone()], "tok-1".into()).unwrap();
        assert_eq!(m.roots, vec!["report.txt", "report.txt_2"]);
        assert_eq!(m.total_bytes, 12);
        assert_eq!(map.get("report.txt"), Some(&f1));
        assert_eq!(map.get("report.txt_2"), Some(&f2));
        let _ = fs::remove_dir_all(dir);
    }
}
