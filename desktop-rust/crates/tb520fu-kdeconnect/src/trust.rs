// SPDX-License-Identifier: MIT
//! Persistent trust store & atomic `0600`/`0700` file helpers with symlink rejection.
use crate::{packet::is_valid_device_id, tls::ct_eq_hex};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static TMP_NONCE: AtomicU64 = AtomicU64::new(1);
const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
fn default_proto() -> u32 { 7 }
fn is_valid_sha256_hex(s: &str) -> bool { s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) }
fn perm_err(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::PermissionDenied, msg.into()) }

/// Ensures `dir` exists as a real directory (not a symlink) with `0700` permissions.
pub fn ensure_state_dir_0700(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() { return Err(perm_err("state directory must not be a symlink")); }
        if !meta.is_dir() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "state path is not a directory")); }
    } else {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(perm_err("state directory is not a real directory"));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Atomically writes `content` to `dir/filename` with `0600` mode, rejecting symlinks.
pub fn write_atomic_0600(dir: &Path, filename: &str, content: &[u8]) -> io::Result<()> {
    ensure_state_dir_0700(dir)?;
    let dest = dir.join(filename);
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(perm_err("refusing to overwrite symlink state file"));
    }
    let seq = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{filename}.tmp.{}.{seq}", std::process::id()));
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(content)?;
        f.sync_all()
    })();
    drop(f);
    if let Err(e) = write_res.and_then(|()| fs::rename(&tmp, &dest)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Reads a regular non-symlink file; enforces `(mode & 0o077) == 0` when `require_0600` is set.
pub fn read_regular_file(path: &Path, require_0600: bool) -> io::Result<Vec<u8>> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(perm_err("refusing to read symlink state file"));
    }
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "state path is not a regular file")); }
    let mode = meta.permissions().mode() & 0o777;
    if require_0600 && (mode & 0o077) != 0 {
        return Err(perm_err(format!("insecure state file mode {mode:04o}; expected 0600")));
    }
    if meta.len() > MAX_STATE_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "state file exceeds size limit"));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(MAX_STATE_FILE_BYTES + 1).read_to_end(&mut buf)?;
    (buf.len() as u64 <= MAX_STATE_FILE_BYTES)
        .then_some(buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "state file exceeds size limit"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedDevice {
    pub device_id: String,
    #[serde(alias = "name")]
    pub device_name: String,
    pub cert_sha256: String,
    #[serde(default = "default_proto")]
    pub protocol_version: u32,
    pub paired_at: u64,
}

impl TrustedDevice {
    pub fn name(&self) -> &str { &self.device_name }
}

#[derive(Debug, Default)]
pub struct TrustStore {
    dir: PathBuf,
    devices: HashMap<String, TrustedDevice>,
}

impl TrustStore {
    pub fn load(state_dir: &Path) -> io::Result<Self> {
        ensure_state_dir_0700(state_dir)?;
        let p = state_dir.join("trusted_devices.json");
        let devices = match fs::symlink_metadata(&p) {
            Ok(_) => {
                let parsed: HashMap<String, TrustedDevice> = serde_json::from_slice(&read_regular_file(&p, true)?)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                for (k, d) in &parsed {
                    if k != &d.device_id || !is_valid_device_id(&d.device_id) || !is_valid_sha256_hex(&d.cert_sha256) {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt trusted_devices.json entry"));
                    }
                }
                parsed
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Self { dir: state_dir.to_path_buf(), devices })
    }
    fn save(&self) -> io::Result<()> {
        write_atomic_0600(&self.dir, "trusted_devices.json", &serde_json::to_vec_pretty(&self.devices).map_err(|e| io::Error::other(e.to_string()))?)
    }
    pub fn len(&self) -> usize { self.devices.len() }
    pub fn is_empty(&self) -> bool { self.devices.is_empty() }
    pub fn list(&self) -> Vec<TrustedDevice> {
        let mut out: Vec<TrustedDevice> = self.devices.values().cloned().collect();
        out.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        out
    }
    pub fn get(&self, id: &str) -> Option<&TrustedDevice> { self.devices.get(id) }
    pub fn is_trusted_cert(&self, id: &str, fp: &str) -> bool { self.devices.get(id).is_some_and(|d| ct_eq_hex(&d.cert_sha256, fp)) }
    pub fn upsert(&mut self, mut dev: TrustedDevice) -> io::Result<()> {
        if !is_valid_device_id(&dev.device_id) || !is_valid_sha256_hex(&dev.cert_sha256) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid trusted device id or fingerprint"));
        }
        dev.device_name = dev.device_name.chars().filter(|c| !c.is_control()).take(64).collect();
        if dev.device_name.is_empty() { dev.device_name = "KDEConnect".into(); }
        self.devices.insert(dev.device_id.clone(), dev);
        self.save()
    }
    pub fn remove(&mut self, id: &str) -> io::Result<bool> {
        let existed = self.devices.remove(id).is_some();
        if existed { self.save()?; }
        Ok(existed)
    }
}
