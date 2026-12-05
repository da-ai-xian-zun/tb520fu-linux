// SPDX-License-Identifier: MIT
//! Wire protocol, URI encoding/decoding, path sanitization, and manifest helpers
//! for `tb520fu-clipd` (text, image, and lazy on-demand file copy/paste).

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MAX_BLOB_BYTES: u64 = 25 * 1024 * 1024; // 25 MiB for PNG/JPEG/text
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB for plain text
pub const MAX_HEADER_BYTES: usize = 256 * 1024; // 256 KiB JSON header cap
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputGeom {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayoutInfo {
    /// Local `lan-mouse` client 0 edge position ("left"|"right"|"top"|"bottom").
    pub position: String,
    /// Local output filter ("" = all outer edges, or e.g. "eDP-1" / "DP-1").
    pub output_filter: String,
    /// Connected Wayland outputs reported by local `lan-mouse`.
    pub outputs: Vec<OutputGeom>,
}

/// Protocol v2 request messages sent AFTER a completed mutual HMAC-SHA256 handshake.
/// Shared secret `auth` is never transmitted in request JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Req {
    /// Push text or image bytes (followed immediately by `len` raw bytes on the TCP stream).
    PushBlob {
        mime: String,
        digest: String,
        len: u64,
    },
    /// Push a lazy file manifest (file bytes are only pulled on `FetchFile` when pasted).
    PushFiles {
        digest: String,
        manifest: FileManifest,
    },
    /// Pull one file's raw bytes from an exported manifest batch.
    FetchFile {
        token: String,
        rel_path: String,
    },
    /// Query local `lan-mouse` layout (position, output filter, connected Wayland outputs).
    GetLayout,
    /// Apply local `lan-mouse` edge position and optional output filter (`""` = all outer edges).
    SetLayout {
        position: String,
        #[serde(default)]
        output_filter: Option<String>,
    },
}

/// Legacy v1 wire request carrying plaintext `auth` per request.
/// Accepted ONLY by the server when `--accept-v1` is explicitly enabled during a rolling upgrade.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ReqV1 {
    PushBlob {
        auth: String,
        mime: String,
        digest: String,
        len: u64,
    },
    PushFiles {
        auth: String,
        digest: String,
        manifest: FileManifest,
    },
    FetchFile {
        auth: String,
        token: String,
        rel_path: String,
    },
    GetLayout {
        auth: String,
    },
    SetLayout {
        auth: String,
        position: String,
        #[serde(default)]
        output_filter: Option<String>,
    },
}

impl ReqV1 {
    pub fn into_parts(self) -> (String, Req) {
        match self {
            Self::PushBlob {
                auth,
                mime,
                digest,
                len,
            } => (auth, Req::PushBlob { mime, digest, len }),
            Self::PushFiles {
                auth,
                digest,
                manifest,
            } => (auth, Req::PushFiles { digest, manifest }),
            Self::FetchFile {
                auth,
                token,
                rel_path,
            } => (auth, Req::FetchFile { token, rel_path }),
            Self::GetLayout { auth } => (auth, Req::GetLayout),
            Self::SetLayout {
                auth,
                position,
                output_filter,
            } => (
                auth,
                Req::SetLayout {
                    position,
                    output_filter,
                },
            ),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Resp {
    pub ok: bool,
    #[serde(default)]
    pub len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutInfo>,
}

impl Resp {
    pub fn ok(len: u64) -> Self {
        Self {
            ok: true,
            len,
            error: None,
            layout: None,
        }
    }

    pub fn ok_layout(layout: LayoutInfo) -> Self {
        Self {
            ok: true,
            len: 0,
            error: None,
            layout: Some(layout),
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            len: 0,
            error: Some(msg.into()),
            layout: None,
        }
    }
}

/// Pure-Rust SHA-256 hex digest (zero external crypto crates).
pub fn sha256_hex(chunks: &[&[u8]]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let mut block = [0u8; 64];
    let mut block_len = 0usize;
    let mut total_len = 0u64;

    let compress = |h: &mut [u32; 8], blk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([blk[4 * i], blk[4 * i + 1], blk[4 * i + 2], blk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    for chunk in chunks {
        total_len += chunk.len() as u64;
        let mut idx = 0;
        while idx < chunk.len() {
            let take = (64 - block_len).min(chunk.len() - idx);
            block[block_len..block_len + take].copy_from_slice(&chunk[idx..idx + take]);
            block_len += take;
            idx += take;
            if block_len == 64 {
                compress(&mut h, &block);
                block_len = 0;
            }
        }
    }

    block[block_len] = 0x80;
    block_len += 1;
    if block_len > 56 {
        block[block_len..64].fill(0);
        compress(&mut h, &block);
        block_len = 0;
    }
    block[block_len..56].fill(0);
    block[56..64].copy_from_slice(&(total_len * 8).to_be_bytes());
    compress(&mut h, &block);

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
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
    fn v2_req_omits_auth_while_preserving_batch_token() {
        let req = Req::FetchFile {
            token: "190ab-1".into(),
            rel_path: "doc.txt".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"auth\""));
        assert!(json.contains("\"token\":\"190ab-1\""));
        let decoded: Req = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, req);

        // Legacy v1 decoder must reject auth-less v2 JSON so `--accept-v1` cannot bypass auth.
        assert!(serde_json::from_str::<ReqV1>(&json).is_err());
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
