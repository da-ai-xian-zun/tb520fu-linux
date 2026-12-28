// SPDX-License-Identifier: MIT
//! Single mother-root controlled FUSE3 work disk (`vfs.rs`).
//!
//! Design combines five cross-industry ideas into one `tb520fu-link` module:
//! - Plan 9 `/n/` + Tailscale `Taildrive`: **one** resident FUSE3 mother mount at
//!   `/run/user/$UID/tb520fu-link/mnt`; `readdir` dynamically maps currently online mesh
//!   nodes (peer `$HOME` visible children + explicitly configured extra work disks such
//!   as `/srv/work`). No per-peer mount/umount desktop password popups.
//! - HarmonyOS `HMDFS` + OrbStack: `READDIRPLUS` packs all directory attributes in one
//!   reply and keeps a short invalidation-bound metadata cache.
//! - VFX path mapping: every shared file is addressable as the isomorphic
//!   `~/并肩/<node-name>/<rel>` path on all nodes (see also `isopath.rs`).
//! - `rclone vfs-cache-mode writes` + Flatpak document sandbox: server-side path sandbox +
//!   `rw,nosuid,nodev,noexec` client mount + server-side execute-bit stripping + hidden
//!   `.part` staging with atomic `rename` commit.
//! - Wired-first mesh: a memory-only atomic disconnect flag makes every in-flight FUSE
//!   request fail with `ENOTCONN` in microseconds once `carrier=0`, `PeerOffline` or a
//!   suspend signal arrives.
//!
//! All security-sensitive logic (sandbox, symlink containment, mode masking, ranged
//! reads, staged atomic write-back, disconnect state machine and READDIRPLUS caching) is
//! pure Rust and deterministically unit-testable without `/dev/fuse`. The in-process
//! [`LocalVfsServer`] / [`VfsEngine`] pair is the transport-abstracted FUSE op layer; the thin
//! `libfuse3` low-level mount adapter that drives it from a real `/dev/fuse` fd is tracked
//! under the VFS mount phase (see the VFS mount adapter roadmap).

use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Single mother mount path relative to `$XDG_RUNTIME_DIR`.
pub const MOTHER_MOUNT_REL: &str = "tb520fu-link/mnt";
/// Isomorphic shared path root entry inside `$HOME`.
pub const ISOPATH_ROOT_NAME: &str = "并肩";
/// Forced client mount options: writable but never executable / setuid / device nodes.
pub const VFS_MOUNT_OPTIONS: &str = "rw,nosuid,nodev,noexec,default_permissions,fsname=tb520fu-link,subtype=tb520fu-link";
/// Linux mount flags matching [`VFS_MOUNT_OPTIONS`].
pub const VFS_MOUNT_FLAGS: u64 = (libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC) as u64;
/// Short `READDIRPLUS` attribute-pack cache TTL (bounded wakeups, bounded staleness).
pub const READDIRPLUS_TTL: Duration = Duration::from_millis(1500);
/// Maximum bytes served by one stateless `(path, offset, len)` range read RPC.
pub const MAX_RANGE_READ: u32 = 1024 * 1024;
/// Hidden staging suffix; always placed in the destination directory.
pub const PART_SUFFIX: &str = ".part";
/// Infix used for server-side hidden staging files (prevents client path collisions).
pub const PART_INFIX: &str = ".tb520fu-";
/// Maximum concurrent server-side staged writes (bounds open fds / `.part` files).
pub const MAX_STAGED_WRITES: usize = 64;

/// Server-side sandbox rejection reasons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// Lexically invalid path (NUL / too long).
    InvalidPath(String),
    /// Absolute paths are never accepted over RPC (relative to the advertised share root).
    AbsolutePath,
    /// `..` traversal is hard rejected anywhere in the path.
    Traversal,
    /// First-level `$HOME/.xxx` hidden file or directory (e.g. `.ssh`, `.bashrc`, `.config`).
    HiddenTopLevel(String),
    /// Symlink resolved outside the allowed root (or to an absolute path outside).
    SymlinkEscape,
    /// Dangling symlink (cannot prove containment).
    DanglingSymlink,
    /// Resolved path is not a directory when a directory was required.
    NotDirectory,
    /// Underlying filesystem error.
    Io(String),
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(m) => write!(f, "invalid path: {m}"),
            Self::AbsolutePath => write!(f, "absolute paths are not allowed"),
            Self::Traversal => write!(f, "'..' traversal is not allowed"),
            Self::HiddenTopLevel(n) => write!(f, "top-level hidden entry '{n}' is locked"),
            Self::SymlinkEscape => write!(f, "symlink escapes shared root"),
            Self::DanglingSymlink => write!(f, "dangling symlink rejected"),
            Self::NotDirectory => write!(f, "not a directory"),
            Self::Io(m) => write!(f, "io error: {m}"),
        }
    }
}

impl std::error::Error for SandboxError {}

impl SandboxError {
    pub fn errno(&self) -> i32 {
        match self {
            Self::InvalidPath(_) | Self::AbsolutePath => libc::EINVAL,
            Self::Traversal | Self::HiddenTopLevel(_) => libc::EACCES,
            Self::SymlinkEscape | Self::DanglingSymlink => libc::EACCES,
            Self::NotDirectory => libc::ENOTDIR,
            Self::Io(_) => libc::EIO,
        }
    }
}

impl From<std::io::Error> for SandboxError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// FUSE/RPC status error. `Disconnected` always maps to `ENOTCONN` (`0 ms` fail-fast).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsError {
    /// Link dropped (`carrier=0` / `PeerOffline` / suspend): in-flight requests return
    /// `ENOTCONN` immediately without waiting for any network timeout.
    Disconnected,
    Sandbox(SandboxError),
    NotFound,
    Invalid(String),
    Io(String),
    TooLarge,
    Unsupported,
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => write!(f, "link disconnected (ENOTCONN)"),
            Self::Sandbox(e) => write!(f, "{e}"),
            Self::NotFound => write!(f, "not found"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::TooLarge => write!(f, "range too large"),
            Self::Unsupported => write!(f, "unsupported operation"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<SandboxError> for VfsError {
    fn from(e: SandboxError) -> Self {
        Self::Sandbox(e)
    }
}

impl From<std::io::Error> for VfsError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::InvalidInput => Self::Invalid(e.to_string()),
            _ => Self::Io(e.to_string()),
        }
    }
}

impl VfsError {
    /// POSIX errno exposed to the FUSE reply layer.
    pub fn errno(&self) -> i32 {
        match self {
            Self::Disconnected => libc::ENOTCONN,
            Self::Sandbox(e) => e.errno(),
            Self::NotFound => libc::ENOENT,
            Self::Invalid(_) => libc::EINVAL,
            Self::Io(_) => libc::EIO,
            Self::TooLarge => libc::EFBIG,
            Self::Unsupported => libc::ENOSYS,
        }
    }
}

/// Directory entry kind for READDIRPLUS output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

impl EntryKind {
    pub fn from_mode(mode: u32) -> Self {
        match mode & libc::S_IFMT {
            libc::S_IFDIR => Self::Dir,
            libc::S_IFLNK => Self::Symlink,
            _ => Self::File,
        }
    }
    pub fn mode_bits(self) -> u32 {
        match self {
            Self::Dir => libc::S_IFDIR,
            Self::Symlink => libc::S_IFLNK,
            Self::File => libc::S_IFREG,
        }
    }
    /// `d_type`-style byte for packed `READDIRPLUS`.
    pub fn d_type(self) -> u8 {
        match self {
            Self::Dir => libc::DT_DIR as u8,
            Self::File => libc::DT_REG as u8,
            Self::Symlink => libc::DT_LNK as u8,
        }
    }
}

/// Packed stat attributes (serde-friendly, shared between RPC and FUSE shim).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub mode: u32,
    pub size: u64,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
    pub mtime_ns: u32,
    pub kind: EntryKind,
}

impl Attr {
    pub fn from_metadata(ino: u64, meta: &fs::Metadata) -> Self {
        Self {
            ino,
            mode: sanitize_mode(meta.mode()),
            size: meta.size(),
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            mtime: meta.mtime(),
            mtime_ns: meta.mtime_nsec() as u32,
            kind: EntryKind::from_mode(meta.mode()),
        }
    }
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }
}

/// One packed READDIRPLUS entry as produced by the server (mode already sanitized).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryPlus {
    pub ino: u64,
    pub name: String,
    pub mode: u32,
    pub size: u64,
    pub mtime: u64,
    pub kind: EntryKind,
}

impl DirEntryPlus {
    /// Build a packed `Attr` for this cached READDIRPLUS entry.
    pub fn attr(&self) -> Attr {
        Attr {
            ino: self.ino,
            mode: sanitize_mode(self.mode),
            size: self.size,
            nlink: if self.kind == EntryKind::Dir { 2 } else { 1 },
            uid: 0,
            gid: 0,
            mtime: self.mtime as i64,
            mtime_ns: 0,
            kind: self.kind,
        }
    }
}

/// Deterministic FUSE inode number from a virtual path key (root = 1).
pub fn inode_for(path_key: &str) -> u64 {
    if path_key.is_empty() {
        return 1;
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path_key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    if h < 2 {
        h + 2
    } else {
        h
    }
}

/// Server-side `st_mode` permission trimming:
/// - regular files / symlinks / others: strip `0o111` execute bits as well as setuid/setgid;
/// - directories keep their `x` bits so path traversal remains possible.
pub fn sanitize_mode(mode: u32) -> u32 {
    let ftype = mode & libc::S_IFMT;
    if ftype == libc::S_IFDIR {
        mode & !(0o4000 | 0o2000)
    } else {
        mode & !(0o111 | 0o4000 | 0o2000)
    }
}

/// Client-side assertion helper: no execute bit on a file mode.
pub fn is_executable_mode(mode: u32) -> bool {
    mode & 0o111 != 0
}

/// True when `name` is a server-side hidden `.part` staging file.
pub fn is_part_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(PART_INFIX) && name.ends_with(PART_SUFFIX)
}

/// Visible child names at a given relative directory prefix:
/// - node root (`rel == ""`): hide **all** first-level `$HOME/.xxx` entries;
/// - deeper directories: allow `.git`, `.gitignore` and other hidden children;
/// - always hide server-side `.part` staging files.
pub fn is_visible_child(dir_rel: &str, name: &str) -> bool {
    if name == "." || name == ".." || name.is_empty() || name.contains('/') || name.contains('\0') {
        return false;
    }
    if is_part_temp_name(name) {
        return false;
    }
    if dir_rel.is_empty() && name.starts_with('.') {
        return false;
    }
    true
}

/// Lexically validate and normalize an RPC-relative path.
///
/// Hard rules:
/// - reject absolute paths and NUL bytes;
/// - reject any `..` component (after and before normalization);
/// - reject **every** first-level component starting with `.` (`.ssh`, `.gnupg`,
///   `.config`, `.local`, `.bashrc`, `.profile`, …);
/// - allow deeper hidden entries (notably `proj/.git/config`, `proj/.gitignore`).
pub fn normalize_and_validate_rel(rel: &str) -> Result<String, SandboxError> {
    if rel.contains('\0') {
        return Err(SandboxError::InvalidPath("NUL byte".into()));
    }
    if rel.starts_with('/') {
        return Err(SandboxError::AbsolutePath);
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut first_real = true;
    for raw in rel.split('/') {
        if raw.is_empty() || raw == "." {
            continue;
        }
        if raw == ".." {
            return Err(SandboxError::Traversal);
        }
        if raw.len() > 255 {
            return Err(SandboxError::InvalidPath("component too long".into()));
        }
        if first_real {
            if raw.starts_with('.') {
                return Err(SandboxError::HiddenTopLevel(raw.to_string()));
            }
            first_real = false;
        }
        parts.push(raw);
    }
    Ok(parts.join("/"))
}

/// Canonicalize `root`, then walk `rel` component by component. Every existing symlink is
/// resolved and required to stay inside the root; dangling symlinks and escapes are
/// rejected (`SandboxError::SymlinkEscape` / `DanglingSymlink`).
pub fn resolve_sandboxed_path(root: &Path, rel: &str) -> Result<PathBuf, SandboxError> {
    let norm = normalize_and_validate_rel(rel)?;
    let canonical_root = fs::canonicalize(root).map_err(|e| SandboxError::Io(e.to_string()))?;
    resolve_normalized_under(&canonical_root, &norm)
}

fn first_component_is_hidden(rel: &Path) -> Option<String> {
    rel.components().next().map(|c| {
        let s = c.as_os_str().to_string_lossy().into_owned();
        s
    }).filter(|s| s.starts_with('.'))
}

fn reject_if_real_path_hidden(real: &Path, root: &Path) -> Result<(), SandboxError> {
    if let Ok(rel) = real.strip_prefix(root) {
        if let Some(first) = first_component_is_hidden(rel) {
            return Err(SandboxError::HiddenTopLevel(first));
        }
    }
    Ok(())
}

fn resolve_normalized_under(canonical_root: &Path, norm: &str) -> Result<PathBuf, SandboxError> {
    let mut cur = canonical_root.to_path_buf();
    for comp in norm.split('/') {
        if comp.is_empty() {
            continue;
        }
        let next = cur.join(comp);
        match fs::symlink_metadata(&next) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    let target = fs::canonicalize(&next).map_err(|_| SandboxError::DanglingSymlink)?;
                    if !target.starts_with(canonical_root) {
                        return Err(SandboxError::SymlinkEscape);
                    }
                    cur = target;
                } else {
                    cur = next;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                cur = next;
            }
            Err(e) => return Err(SandboxError::Io(e.to_string())),
        }
        // Re-apply the top-level hidden lock to the *resolved* path after every
        // component/symlink step (e.g. ~/并肩/<local> -> $HOME must not expose .ssh).
        reject_if_real_path_hidden(&cur, canonical_root)?;
    }
    if let Ok(canon) = fs::canonicalize(&cur) {
        if !canon.starts_with(canonical_root) {
            return Err(SandboxError::SymlinkEscape);
        }
        reject_if_real_path_hidden(&canon, canonical_root)?;
    }
    Ok(cur)
}

/// Explicitly selected additional work disk exposed under a node (e.g. `/srv/work`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraWorkDisk {
    pub name: String,
    pub path: String,
}

/// Server-side sandbox: `$HOME` plus optional explicitly selected extra work disks.
#[derive(Debug, Clone)]
pub struct ServerSandbox {
    pub home: PathBuf,
    pub extra_disks: Vec<ExtraWorkDisk>,
}

impl ServerSandbox {
    pub fn new(home: impl Into<PathBuf>, extra_disks: Vec<ExtraWorkDisk>) -> Self {
        Self {
            home: home.into(),
            extra_disks,
        }
    }

    pub fn home_only(home: impl Into<PathBuf>) -> Self {
        Self::new(home, Vec::new())
    }

    /// Resolve a virtual RPC path to a real path constrained to `$HOME` or an allowed
    /// extra work disk. Returns `(real_path, inner_rel)` where `inner_rel` is relative to
    /// the selected root.
    pub fn resolve(&self, rel: &str) -> Result<(PathBuf, String), SandboxError> {
        let norm = normalize_and_validate_rel(rel)?;
        let mut comps = norm.split('/').filter(|c| !c.is_empty());
        let first = comps.next();
        if let Some(first_name) = first {
            if let Some(disk) = self.extra_disks.iter().find(|d| d.name == first_name) {
                let rest: Vec<&str> = comps.collect();
                let inner = rest.join("/");
                // First component of the extra disk is the disk mount alias itself, so the
                // nested path is validated independently (hidden first-level inside the disk
                // root is also locked).
                let inner_norm = normalize_and_validate_rel(&inner)?;
                let root = PathBuf::from(&disk.path);
                let canonical_root = fs::canonicalize(&root).map_err(|e| {
                    SandboxError::Io(format!("extra disk {}: {e}", disk.path))
                })?;
                let path = resolve_normalized_under(&canonical_root, &inner_norm)?;
                return Ok((path, format!("{first_name}/{inner_norm}")));
            }
        }
        let root = self.home.clone();
        let path = resolve_sandboxed_path(&root, &norm)?;
        Ok((path, norm))
    }

    /// Symlink-escape-free `getattr` with server-side execute-bit stripping.
    pub fn getattr(&self, rel: &str) -> Result<Attr, VfsError> {
        let (path, inner) = self.resolve(rel)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => VfsError::NotFound,
            _ => VfsError::Io(e.to_string()),
        })?;
        Ok(Attr::from_metadata(inode_for(&inner), &meta))
    }

    /// Dynamic READDIRPLUS of a directory.
    ///
    /// At node root (`rel == ""`), first-level hidden `$HOME` entries are filtered out and
    /// configured extra work disks are injected as virtual directories. Deeper `.git`
    /// directories remain visible.
    pub fn readdirplus(&self, rel: &str) -> Result<Vec<DirEntryPlus>, VfsError> {
        let norm = normalize_and_validate_rel(rel)?;
        let mut out: Vec<DirEntryPlus> = Vec::new();

        let (dir_path, inner_rel) = if norm.is_empty() {
            let canonical_root = fs::canonicalize(&self.home)
                .map_err(|e| VfsError::Io(format!("home: {e}")))?;
            (canonical_root, String::new())
        } else {
            let (path, inner) = self.resolve(rel)?;
            (path, inner)
        };

        let meta = fs::symlink_metadata(&dir_path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => VfsError::NotFound,
            _ => VfsError::Io(e.to_string()),
        })?;
        if !meta.is_dir() {
            return Err(VfsError::Sandbox(SandboxError::NotDirectory));
        }

        // Root against which every entry is checked after resolving symlinks; for an
        // extra work disk this is that disk's canonical root, otherwise canonical $HOME.
        let first_comp = norm.split('/').next().unwrap_or("");
        let sandbox_root_base = if let Some(disk) = self
            .extra_disks
            .iter()
            .find(|d| !first_comp.is_empty() && d.name == first_comp)
        {
            PathBuf::from(&disk.path)
        } else {
            self.home.clone()
        };
        let root_canon = fs::canonicalize(&sandbox_root_base)
            .map_err(|e| VfsError::Io(format!("sandbox root: {e}")))?;

        for ent in fs::read_dir(&dir_path).map_err(|e| VfsError::Io(e.to_string()))? {
            let ent = ent.map_err(|e| VfsError::Io(e.to_string()))?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if !is_visible_child(&norm, &name) {
                continue;
            }
            let epath = ent.path();
            let emeta = match fs::symlink_metadata(&epath) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let real_for_entry = if emeta.file_type().is_symlink() {
                // Only expose symlinks that stay inside the same sandbox root.
                let Ok(canon) = fs::canonicalize(&epath) else { continue };
                if !canon.starts_with(&root_canon) {
                    continue;
                }
                canon
            } else {
                fs::canonicalize(&epath).unwrap_or_else(|_| epath.clone())
            };
            if !real_for_entry.starts_with(&root_canon) {
                continue;
            }
            // Hide entries whose resolved real path starts with a top-level hidden
            // component (e.g. readdirplus("并肩/<local>") resolves to $HOME).
            if let Ok(rel_real) = real_for_entry.strip_prefix(&root_canon) {
                if first_component_is_hidden(rel_real).is_some() {
                    continue;
                }
            }
            let key = if norm.is_empty() {
                name.clone()
            } else {
                format!("{norm}/{name}")
            };
            out.push(DirEntryPlus {
                ino: inode_for(&key),
                name,
                mode: sanitize_mode(emeta.mode()),
                size: emeta.size(),
                mtime: emeta.mtime() as u64,
                kind: EntryKind::from_mode(emeta.mode()),
            });
        }

        // Inject configured extra work disks at node root (if they map to real dirs).
        if norm.is_empty() {
            for disk in &self.extra_disks {
                if disk.name.is_empty()
                    || disk.name.starts_with('.')
                    || disk.name.contains('/')
                {
                    continue;
                }
                let p = Path::new(&disk.path);
                let Ok(dm) = fs::symlink_metadata(p) else { continue };
                if !dm.is_dir() {
                    continue;
                }
                let name = disk.name.clone();
                let key = name.clone();
                out.push(DirEntryPlus {
                    ino: inode_for(&key),
                    name: name.clone(),
                    mode: sanitize_mode(dm.mode()),
                    size: dm.size(),
                    mtime: dm.mtime() as u64,
                    kind: EntryKind::Dir,
                });
            }
        }

        // Deduplicate (an extra disk named like a home entry wins nothing: both listed once).
        out.sort_by(|a, b| a.name.cmp(&b.name));
        let mut dedup: Vec<DirEntryPlus> = Vec::with_capacity(out.len());
        for e in out {
            if dedup.last().is_some_and(|p| p.name == e.name) {
                continue;
            }
            dedup.push(e);
        }
        let _ = inner_rel;
        Ok(dedup)
    }

    /// Stateless `(path, offset, len)` range read using `pread` (no shared file cursor),
    /// suitable for instant seeking inside 20 GB videos. Path sandbox is applied first.
    pub fn read_range(&self, rel: &str, offset: u64, len: u32) -> Result<Vec<u8>, VfsError> {
        if len > MAX_RANGE_READ {
            return Err(VfsError::TooLarge);
        }
        let (path, _) = self.resolve(rel)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => VfsError::NotFound,
            _ => VfsError::Io(e.to_string()),
        })?;
        if meta.is_dir() {
            return Err(VfsError::Sandbox(SandboxError::NotDirectory));
        }
        if meta.file_type().is_symlink() {
            // `resolve` already canonicalized in-root symlinks; still refuse a raw symlink.
            return Err(VfsError::Sandbox(SandboxError::SymlinkEscape));
        }
        // only regular files may be range-read. FIFOs, sockets and device
        // nodes are rejected before `open(2)` can block a VFS worker thread.
        if !meta.file_type().is_file() {
            return Err(VfsError::Invalid("not a regular file".into()));
        }
        read_file_range_fd(&path, offset, len)
    }
}

/// Open+pread helper used by both local server and tests. Returns a short read at EOF.
pub fn read_file_range_fd(path: &Path, offset: u64, len: u32) -> Result<Vec<u8>, VfsError> {
    if len as usize > MAX_RANGE_READ as usize {
        return Err(VfsError::TooLarge);
    }
    let f = OpenOptions::new()
        .read(true)
        // O_NONBLOCK ensures a racing FIFO/device open never blocks; the fstat check
        // below is authoritative and rejects anything that is not a regular file.
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => VfsError::NotFound,
            _ => VfsError::Io(e.to_string()),
        })?;
    let meta = f.metadata().map_err(|e| VfsError::Io(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(VfsError::Invalid("not a regular file".into()));
    }
    let size = meta.len();
    if offset >= size {
        return Ok(Vec::new());
    }
    let want = ((size - offset).min(len as u64)) as usize;
    let mut buf = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        let n = f
            .read_at(&mut buf[filled..], offset + filled as u64)
            .map_err(|e| VfsError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Server-side hidden staging file name inside the same directory as the final target.
pub fn part_file_name(target_name: &str, token: u64) -> String {
    format!(".{target_name}{PART_INFIX}{token:016x}{PART_SUFFIX}")
}

/// In-flight staged write-back. Data is written to a hidden `.part` sibling; the original
/// target is untouched until [`StagedWrite::commit`] atomically renames the fully fsynced
/// part file over the target. Dropping/aborting after a link drop removes the `.part`.
pub struct StagedWrite {
    target: PathBuf,
    part: PathBuf,
    /// O_DIRECTORY|O_NOFOLLOW fd opened when the write began. All part-file creation,
    /// atomic rename and cleanup are bound to this fd so replacing the parent path with
    /// a symlink later cannot redirect writes/deletes outside the sandbox.
    parent_dir: OwnedFd,
    target_name: CString,
    part_name: CString,
    file: Option<File>,
    committed: bool,
    bytes_written: u64,
    pub token: u64,
}

impl fmt::Debug for StagedWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StagedWrite")
            .field("target", &self.target)
            .field("part", &self.part)
            .field("committed", &self.committed)
            .field("bytes_written", &self.bytes_written)
            .field("token", &self.token)
            .finish()
    }
}

impl StagedWrite {
    /// Begin a staged write. `target` must already be resolved through [`ServerSandbox`].
    pub fn begin(target: &Path, token: u64) -> Result<Self, VfsError> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let fname = target
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| VfsError::Invalid("target name non-utf8".into()))?;
        if fname.is_empty() || fname == "." || fname == ".." {
            return Err(VfsError::Invalid("bad target name".into()));
        }
        if let Ok(md) = fs::symlink_metadata(target) {
            if md.file_type().is_symlink() {
                return Err(VfsError::Sandbox(SandboxError::SymlinkEscape));
            }
            if md.is_dir() {
                return Err(VfsError::Invalid("target is a directory".into()));
            }
        }
        let part_fname = part_file_name(fname, token);
        let target_name = CString::new(fname.as_bytes())
            .map_err(|_| VfsError::Invalid("target name contains NUL".into()))?;
        let part_name = CString::new(part_fname.as_bytes())
            .map_err(|_| VfsError::Invalid("part name contains NUL".into()))?;
        let parent_c = CString::new(parent.as_os_str().as_bytes())
            .map_err(|_| VfsError::Invalid("parent path contains NUL".into()))?;

        let dir_fd = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if dir_fd < 0 {
            return Err(VfsError::Io(format!(
                "open parent: {}",
                std::io::Error::last_os_error()
            )));
        }
        let parent_dir = unsafe { OwnedFd::from_raw_fd(dir_fd) };

        let part_fd = unsafe {
            libc::openat(
                parent_dir.as_raw_fd(),
                part_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if part_fd < 0 {
            return Err(VfsError::Io(format!(
                "create part: {}",
                std::io::Error::last_os_error()
            )));
        }
        let file = unsafe { File::from_raw_fd(part_fd) };
        let part = parent.join(&part_fname);
        Ok(Self {
            target: target.to_path_buf(),
            part,
            parent_dir,
            target_name,
            part_name,
            file: Some(file),
            committed: false,
            bytes_written: 0,
            token,
        })
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    pub fn part_path(&self) -> &Path {
        &self.part
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Write a chunk at an absolute offset inside the staged part file.
    pub fn write_chunk(&mut self, offset: u64, data: &[u8]) -> Result<usize, VfsError> {
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| VfsError::Io("staged write already closed".into()))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| VfsError::Io(e.to_string()))?;
        f.write_all(data).map_err(|e| VfsError::Io(e.to_string()))?;
        self.bytes_written = self.bytes_written.max(offset + data.len() as u64);
        Ok(data.len())
    }

    /// Truncate the staged file to `len` (for `ftruncate`/`SETATTR` size updates).
    pub fn truncate(&mut self, len: u64) -> Result<(), VfsError> {
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| VfsError::Io("staged write already closed".into()))?;
        f.set_len(len).map_err(|e| VfsError::Io(e.to_string()))?;
        self.bytes_written = len;
        Ok(())
    }

    /// Flush + fsync the part file, then atomically rename it over the final target
    /// via `renameat` bound to the original parent directory fd.
    pub fn commit(mut self) -> Result<(), VfsError> {
        if let Some(mut f) = self.file.take() {
            f.flush().map_err(|e| VfsError::Io(e.to_string()))?;
            f.sync_all().map_err(|e| VfsError::Io(e.to_string()))?;
        }
        let rc = unsafe {
            libc::renameat(
                self.parent_dir.as_raw_fd(),
                self.part_name.as_ptr(),
                self.parent_dir.as_raw_fd(),
                self.target_name.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(VfsError::Io(format!(
                "atomic rename: {}",
                std::io::Error::last_os_error()
            )));
        }
        let _ = unsafe { libc::fsync(self.parent_dir.as_raw_fd()) };
        self.committed = true;
        Ok(())
    }

    /// Abort and remove the `.part` sibling; the original target stays byte-for-byte intact.
    /// Cleanup is bound to the original parent directory fd (`unlinkat`), so a later
    /// parent-directory symlink swap cannot delete a file in an external directory.
    pub fn abort(mut self) -> Result<(), VfsError> {
        self.file.take(); // close fd before unlink
        let rc = unsafe {
            libc::unlinkat(
                self.parent_dir.as_raw_fd(),
                self.part_name.as_ptr(),
                0,
            )
        };
        let res = if rc == 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                Ok(())
            } else {
                Err(VfsError::Io(err.to_string()))
            }
        };
        self.committed = true; // suppress Drop cleanup
        res
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if !self.committed {
            self.file.take();
            unsafe {
                libc::unlinkat(self.parent_dir.as_raw_fd(), self.part_name.as_ptr(), 0);
            }
        }
    }
}

/// A complete local VFS server implementation used by the mesh RPC handler and offline
/// single-process tests. All path access goes through [`ServerSandbox`].
pub struct LocalVfsServer {
    sandbox: ServerSandbox,
    staged: Mutex<HashMap<String, StagedWrite>>,
}

impl LocalVfsServer {
    pub fn new(sandbox: ServerSandbox) -> Self {
        Self {
            sandbox,
            staged: Mutex::new(HashMap::new()),
        }
    }

    pub fn sandbox(&self) -> &ServerSandbox {
        &self.sandbox
    }

    fn staged_key(rel: &str, token: u64) -> String {
        format!("{token:016x}:{rel}")
    }

    pub fn getattr(&self, rel: &str) -> Result<Attr, VfsError> {
        self.sandbox.getattr(rel)
    }

    pub fn readdirplus(&self, rel: &str) -> Result<Vec<DirEntryPlus>, VfsError> {
        self.sandbox.readdirplus(rel)
    }

    pub fn read_range(&self, rel: &str, offset: u64, len: u32) -> Result<Vec<u8>, VfsError> {
        self.sandbox.read_range(rel, offset, len)
    }

    pub fn begin_write(&self, rel: &str, token: u64) -> Result<(), VfsError> {
        let norm = normalize_and_validate_rel(rel)?;
        let (target, _) = self.sandbox.resolve(rel)?;
        if let Ok(md) = fs::symlink_metadata(&target) {
            if md.file_type().is_symlink() {
                return Err(VfsError::Sandbox(SandboxError::SymlinkEscape));
            }
        }
        let key = Self::staged_key(&norm, token);
        // bound concurrent staged writes before doing any blocking filesystem
        // work, and never hold the `staged` mutex across `StagedWrite::begin`'s open.
        {
            let g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            if g.contains_key(&key) {
                return Err(VfsError::Invalid("duplicate write token".into()));
            }
            if g.len() >= MAX_STAGED_WRITES {
                return Err(VfsError::Invalid("too many concurrent staged writes".into()));
            }
        }
        let st = StagedWrite::begin(&target, token)?;
        let mut g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
        if g.contains_key(&key) {
            drop(g);
            let _ = st.abort();
            return Err(VfsError::Invalid("duplicate write token".into()));
        }
        if g.len() >= MAX_STAGED_WRITES {
            drop(g);
            let _ = st.abort();
            return Err(VfsError::Invalid("too many concurrent staged writes".into()));
        }
        g.insert(key, st);
        Ok(())
    }

    pub fn write_chunk(
        &self,
        rel: &str,
        token: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VfsError> {
        let norm = normalize_and_validate_rel(rel)?;
        let key = Self::staged_key(&norm, token);
        let mut g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
        let st = g
            .get_mut(&key)
            .ok_or_else(|| VfsError::NotFound)?;
        st.write_chunk(offset, data)
    }

    /// Atomic `flush`/`release` commit.
    pub fn commit_write(&self, rel: &str, token: u64) -> Result<(), VfsError> {
        let norm = normalize_and_validate_rel(rel)?;
        let key = Self::staged_key(&norm, token);
        let st = {
            let mut g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            g.remove(&key).ok_or(VfsError::NotFound)?
        };
        st.commit()
    }

    /// Explicit abort of one staged write; original target untouched.
    pub fn abort_write(&self, rel: &str, token: u64) -> Result<(), VfsError> {
        let norm = normalize_and_validate_rel(rel)?;
        let key = Self::staged_key(&norm, token);
        let st = {
            let mut g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            g.remove(&key).ok_or(VfsError::NotFound)?
        };
        st.abort()
    }

    /// Connection/session loss cleanup: every in-flight `.part` is discarded. Returns how
    /// many staged writes were aborted. Original files are never modified by a partial write.
    pub fn abort_all_staged(&self) -> usize {
        let entries: Vec<StagedWrite> = {
            let mut g = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            g.drain().map(|(_, v)| v).collect()
        };
        let n = entries.len();
        for st in entries {
            let _ = st.abort();
        }
        n
    }

    pub fn staged_count(&self) -> usize {
        self.staged
            .lock()
            .map(|g| g.len())
            .unwrap_or(0)
    }
}

/// Disconnect reason recorded by the atomic link gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectReason {
    CarrierDown,
    PeerOffline,
    Suspend,
    Manual,
}

/// Memory-only atomic disconnect flag. Hot path is a single `AtomicBool::load`; no locks,
/// no network waits. Once tripped, every FUSE request returns `ENOTCONN` in microseconds.
#[derive(Debug)]
pub struct DisconnectGate {
    disconnected: AtomicBool,
    reason: Mutex<Option<DisconnectReason>>,
    epoch: AtomicU64,
}

impl Default for DisconnectGate {
    fn default() -> Self {
        Self::connected()
    }
}

impl DisconnectGate {
    pub fn connected() -> Self {
        Self {
            disconnected: AtomicBool::new(false),
            reason: Mutex::new(None),
            epoch: AtomicU64::new(0),
        }
    }

    /// Trip the gate: subsequent and newly arriving FUSE requests fail immediately.
    /// In-flight requests sample the flag at every state boundary.
    pub fn trip(&self, reason: DisconnectReason) {
        if let Ok(mut g) = self.reason.lock() {
            *g = Some(reason);
        }
        self.disconnected.store(true, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Clear after mesh reconnect / resume.
    pub fn clear(&self) {
        if let Ok(mut g) = self.reason.lock() {
            *g = None;
        }
        self.disconnected.store(false, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    pub fn reason(&self) -> Option<DisconnectReason> {
        self.reason.lock().ok().and_then(|g| *g)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Hot-path check used by every FUSE/RPC dispatch entry.
    #[inline]
    pub fn check(&self) -> Result<(), VfsError> {
        if self.disconnected.load(Ordering::Acquire) {
            Err(VfsError::Disconnected)
        } else {
            Ok(())
        }
    }
}

/// Mesh online node visible in the mother mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeShare {
    pub node_id: String,
    pub display_name: String,
    #[serde(default)]
    pub home: String,
    #[serde(default)]
    pub extra_disks: Vec<ExtraWorkDisk>,
    #[serde(default)]
    pub online: bool,
}

/// Sanitize a node display name into a safe single path component under the mother root.
pub fn sanitize_node_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        if ch == '/' || ch == '\\' || ch == '\0' || ch == '.' && out.is_empty() {
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
        if out.len() >= 96 {
            break;
        }
    }
    let trimmed = out.trim().trim_matches('.');
    if trimmed.is_empty() {
        "node".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Online namespace + generation counter. Content changes bump `generation`, which
/// invalidates the READDIRPLUS metadata cache.
#[derive(Debug, Default, Clone)]
pub struct VfsNamespace {
    pub local_node_id: String,
    pub nodes: BTreeMap<String, NodeShare>,
    pub generation: u64,
    /// Monotonic cache-invalidation counter for peer offline events.
    offline_events: Vec<String>,
}

impl VfsNamespace {
    pub fn new(local_node_id: impl Into<String>) -> Self {
        Self {
            local_node_id: local_node_id.into(),
            nodes: BTreeMap::new(),
            generation: 1,
            offline_events: Vec::new(),
        }
    }

    /// Replace the online set (called on topology change / reconnect). Returns true when the
    /// visible set changed (and generation was bumped).
    pub fn set_online(&mut self, online: Vec<NodeShare>) -> bool {
        let mut next = BTreeMap::new();
        for mut n in online {
            if !n.online {
                continue;
            }
            n.online = true;
            next.insert(n.node_id.clone(), n);
        }
        let changed = self.nodes != next;
        if changed {
            self.nodes = next;
            self.generation = self.generation.wrapping_add(1).max(1);
            self.offline_events.clear();
        }
        changed
    }

    /// Mark one peer offline: immediately removes it from the namespace and bumps the
    /// generation so all cached listings are dropped.
    pub fn mark_peer_offline(&mut self, node_id: &str) -> bool {
        let removed = self.nodes.remove(node_id).is_some();
        if removed {
            self.offline_events.push(node_id.to_string());
            while self.offline_events.len() > 64 {
                self.offline_events.remove(0);
            }
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        removed
    }

    pub fn is_online(&self, node_id: &str) -> bool {
        self.nodes.contains_key(node_id)
    }

    /// Mother root READDIRPLUS: dynamic directories for every online mesh node.
    pub fn mother_root_entries(&self) -> Vec<DirEntryPlus> {
        let mut entries: Vec<DirEntryPlus> = self
            .nodes
            .values()
            .map(|n| {
                let name = sanitize_node_name(&n.display_name);
                let key = format!("@root/{name}");
                DirEntryPlus {
                    ino: inode_for(&key),
                    name,
                    mode: sanitize_mode(libc::S_IFDIR | 0o755),
                    size: 4096,
                    mtime: 0,
                    kind: EntryKind::Dir,
                }
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    /// Resolve `(node_id, rel)` from a mother-mount path `node_name/rel`.
    pub fn resolve_virtual(&self, node_name: &str, rel: &str) -> Option<String> {
        self.nodes
            .values()
            .find(|n| sanitize_node_name(&n.display_name) == node_name)
            .map(|n| n.node_id.clone())
            .filter(|_| normalize_and_validate_rel(rel).is_ok())
    }
}

/// Short-lived packed READDIRPLUS metadata cache keyed by `node_id:rel` and generation.
#[derive(Debug)]
pub struct ReaddirPlusCache {
    ttl: Duration,
    dirs: HashMap<String, CachedListing>,
    capacity: usize,
}

#[derive(Debug, Clone)]
struct CachedListing {
    generation: u64,
    fetched_at: Instant,
    entries: Vec<DirEntryPlus>,
}

impl Default for ReaddirPlusCache {
    fn default() -> Self {
        Self::new(READDIRPLUS_TTL)
    }
}

impl ReaddirPlusCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            dirs: HashMap::new(),
            capacity: 512,
        }
    }

    fn key(node_id: &str, rel: &str) -> String {
        format!("{node_id}:{rel}")
    }

    /// Return cached entries when the generation matches and TTL has not expired.
    pub fn get(&self, node_id: &str, rel: &str, generation: u64, now: Instant) -> Option<Vec<DirEntryPlus>> {
        let c = self.dirs.get(&Self::key(node_id, rel))?;
        if c.generation != generation {
            return None;
        }
        if now.saturating_duration_since(c.fetched_at) >= self.ttl {
            return None;
        }
        Some(c.entries.clone())
    }

    pub fn put(&mut self, node_id: &str, rel: &str, generation: u64, now: Instant, entries: Vec<DirEntryPlus>) {
        if self.dirs.len() >= self.capacity {
            // Evict expired entries first, then the oldest one.
            self.dirs
                .retain(|_, v| v.generation == generation && now.saturating_duration_since(v.fetched_at) < self.ttl);
            if self.dirs.len() >= self.capacity {
                if let Some(oldest) = self
                    .dirs
                    .iter()
                    .min_by_key(|(_, v)| v.fetched_at)
                    .map(|(k, _)| k.clone())
                {
                    self.dirs.remove(&oldest);
                }
            }
        }
        self.dirs.insert(
            Self::key(node_id, rel),
            CachedListing {
                generation,
                fetched_at: now,
                entries,
            },
        );
    }

    /// Invalidate all cached directories of one offline node.
    pub fn invalidate_node(&mut self, node_id: &str) {
        let prefix = format!("{node_id}:");
        self.dirs.retain(|k, _| !k.starts_with(&prefix));
    }

    pub fn invalidate_generation(&mut self, generation: u64) {
        self.dirs.retain(|_, v| v.generation == generation);
    }

    pub fn clear(&mut self) {
        self.dirs.clear();
    }

    pub fn len(&self) -> usize {
        self.dirs.len()
    }
}

/// Injected VFS transport. `LocalVfsServer` implements it for in-process tests; the mesh
/// RPC adapter in `tb520fu-clipd` implements the same interface for real peers.
pub trait VfsTransport: Send + Sync {
    fn readdirplus(&self, node_id: &str, rel: &str) -> Result<Vec<DirEntryPlus>, VfsError>;
    fn getattr(&self, node_id: &str, rel: &str) -> Result<Attr, VfsError>;
    fn read_range(&self, node_id: &str, rel: &str, offset: u64, len: u32) -> Result<Vec<u8>, VfsError>;
    fn begin_write(&self, _node_id: &str, _rel: &str, _token: u64) -> Result<(), VfsError> {
        Err(VfsError::Unsupported)
    }
    fn write_chunk(
        &self,
        _node_id: &str,
        _rel: &str,
        _token: u64,
        _offset: u64,
        _data: &[u8],
    ) -> Result<usize, VfsError> {
        Err(VfsError::Unsupported)
    }
    fn commit_write(&self, _node_id: &str, _rel: &str, _token: u64) -> Result<(), VfsError> {
        Err(VfsError::Unsupported)
    }
    fn abort_write(&self, _node_id: &str, _rel: &str, _token: u64) -> Result<(), VfsError> {
        Err(VfsError::Unsupported)
    }
}

impl VfsTransport for LocalVfsServer {
    fn readdirplus(&self, _node_id: &str, rel: &str) -> Result<Vec<DirEntryPlus>, VfsError> {
        LocalVfsServer::readdirplus(self, rel)
    }
    fn getattr(&self, _node_id: &str, rel: &str) -> Result<Attr, VfsError> {
        LocalVfsServer::getattr(self, rel)
    }
    fn read_range(&self, _node_id: &str, rel: &str, offset: u64, len: u32) -> Result<Vec<u8>, VfsError> {
        LocalVfsServer::read_range(self, rel, offset, len)
    }
    fn begin_write(&self, _node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        LocalVfsServer::begin_write(self, rel, token)
    }
    fn write_chunk(
        &self,
        _node_id: &str,
        rel: &str,
        token: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VfsError> {
        LocalVfsServer::write_chunk(self, rel, token, offset, data)
    }
    fn commit_write(&self, _node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        LocalVfsServer::commit_write(self, rel, token)
    }
    fn abort_write(&self, _node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        LocalVfsServer::abort_write(self, rel, token)
    }
}

/// FUSE-level engine: checks the atomic disconnect gate before any transport call, applies
/// per-node online gating, serves READDIRPLUS from the short cache and masks execute bits
/// defense-in-depth on every attribute entry.
pub struct VfsEngine<T: VfsTransport> {
    pub gate: DisconnectGate,
    pub namespace: RwLock<VfsNamespace>,
    pub cache: Mutex<ReaddirPlusCache>,
    pub transport: T,
}

impl<T: VfsTransport> VfsEngine<T> {
    pub fn new(local_node_id: impl Into<String>, transport: T) -> Self {
        Self {
            gate: DisconnectGate::connected(),
            namespace: RwLock::new(VfsNamespace::new(local_node_id)),
            cache: Mutex::new(ReaddirPlusCache::default()),
            transport,
        }
    }

    /// Gate + online check; both fail with `ENOTCONN` immediately (`0 ms`).
    #[inline]
    fn check_node(&self, node_id: &str) -> Result<(), VfsError> {
        self.gate.check()?;
        let ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        if !ns.is_online(node_id) {
            return Err(VfsError::Disconnected);
        }
        Ok(())
    }

    pub fn set_online(&self, nodes: Vec<NodeShare>) -> bool {
        let mut ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        let changed = ns.set_online(nodes);
        let gen = ns.generation;
        drop(ns);
        if changed {
            self.cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .invalidate_generation(gen);
        }
        changed
    }

    /// `PeerOffline` / `carrier=0`: remove the node and invalidate its cached listings.
    /// a single peer going offline must not trip the global disconnect gate while
    /// other peers remain healthy; only link-wide faults (`CarrierDown`/`Suspend`/`Manual`)
    /// or the loss of *all* online nodes trip the gate.
    pub fn on_peer_offline(&self, node_id: &str, reason: DisconnectReason) {
        let remaining_online = {
            let mut ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
            ns.mark_peer_offline(node_id);
            ns.nodes.len()
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_node(node_id);
        let link_wide = matches!(
            reason,
            DisconnectReason::CarrierDown | DisconnectReason::Suspend | DisconnectReason::Manual
        );
        if link_wide || remaining_online == 0 {
            self.gate.trip(reason);
        }
    }

    pub fn on_reconnected(&self, nodes: Vec<NodeShare>) {
        self.gate.clear();
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.set_online(nodes);
    }

    pub fn readdirplus(&self, node_id: &str, rel: &str) -> Result<Vec<DirEntryPlus>, VfsError> {
        self.check_node(node_id)?;
        let (generation, now) = {
            let ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
            (ns.generation, Instant::now())
        };
        if let Some(hit) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(node_id, rel, generation, now)
        {
            return Ok(hit);
        }
        let entries: Vec<DirEntryPlus> = self
            .transport
            .readdirplus(node_id, rel)?
            .into_iter()
            .map(|mut e| {
                e.mode = sanitize_mode(e.mode);
                e
            })
            .collect();
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(node_id, rel, generation, now, entries.clone());
        Ok(entries)
    }

    pub fn getattr(&self, node_id: &str, rel: &str) -> Result<Attr, VfsError> {
        self.check_node(node_id)?;
        let mut attr = self.transport.getattr(node_id, rel)?;
        attr.mode = sanitize_mode(attr.mode);
        Ok(attr)
    }

    pub fn read_range(&self, node_id: &str, rel: &str, offset: u64, len: u32) -> Result<Vec<u8>, VfsError> {
        self.check_node(node_id)?;
        self.transport.read_range(node_id, rel, offset, len)
    }

    pub fn begin_write(&self, node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        self.check_node(node_id)?;
        self.transport.begin_write(node_id, rel, token)
    }

    pub fn write_chunk(
        &self,
        node_id: &str,
        rel: &str,
        token: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VfsError> {
        self.check_node(node_id)?;
        self.transport.write_chunk(node_id, rel, token, offset, data)
    }

    pub fn commit_write(&self, node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        self.check_node(node_id)?;
        self.transport.commit_write(node_id, rel, token)
    }

    pub fn abort_write(&self, node_id: &str, rel: &str, token: u64) -> Result<(), VfsError> {
        self.check_node(node_id)?;
        self.transport.abort_write(node_id, rel, token)
    }
}

/// Runtime directory helper: `/run/user/$UID/tb520fu-link/mnt`.
pub fn mother_mount_path(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}")).join(MOTHER_MOUNT_REL)
}

/// Per-user mother mount path using `XDG_RUNTIME_DIR` when present.
pub fn mother_mount_path_from_env() -> PathBuf {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.is_empty() {
            return PathBuf::from(rt).join(MOTHER_MOUNT_REL);
        }
    }
    let uid = unsafe { libc::geteuid() };
    mother_mount_path(uid)
}

/// Ensure `$HOME/并肩/<local node name>` is a symlink pointing at `$HOME`, and that the
/// `$HOME/并肩` directory exists. Safe no-op when the correct symlink already exists;
/// refuses to overwrite an unrelated real file/directory.
pub fn ensure_local_isopath_symlink(home: &Path, local_name: &str) -> Result<PathBuf, VfsError> {
    let iso_root = home.join(ISOPATH_ROOT_NAME);
    fs::create_dir_all(&iso_root).map_err(|e| VfsError::Io(e.to_string()))?;
    let name = sanitize_node_name(local_name);
    let link_path = iso_root.join(&name);
    let canonical_home = fs::canonicalize(home).map_err(|e| VfsError::Io(e.to_string()))?;
    if let Ok(md) = fs::symlink_metadata(&link_path) {
        if md.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&link_path) {
                if target == canonical_home || target == home {
                    return Ok(link_path);
                }
            }
            return Err(VfsError::Invalid(format!(
                "existing symlink {} points elsewhere",
                link_path.display()
            )));
        }
        return Err(VfsError::Invalid(format!(
            "refusing to replace non-symlink {}",
            link_path.display()
        )));
    }
    std::os::unix::fs::symlink(&canonical_home, &link_path).map_err(|e| VfsError::Io(e.to_string()))?;
    Ok(link_path)
}

/// Ensure the isomorphic root entry pointing at the mother mount:
/// `$HOME/并肩/.tb520fu-link-mnt` -> `/run/user/$UID/tb520fu-link/mnt`.
/// Hidden entry so file pickers do not show a second copy of every peer.
pub fn ensure_mother_entry_symlink(home: &Path, mount_path: &Path) -> Result<PathBuf, VfsError> {
    let iso_root = home.join(ISOPATH_ROOT_NAME);
    fs::create_dir_all(&iso_root).map_err(|e| VfsError::Io(e.to_string()))?;
    let link_path = iso_root.join(".tb520fu-link-mnt");
    if let Ok(md) = fs::symlink_metadata(&link_path) {
        if md.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(&link_path) {
                if target == mount_path {
                    return Ok(link_path);
                }
            }
            let _ = fs::remove_file(&link_path);
        } else {
            return Err(VfsError::Invalid(format!(
                "refusing to replace non-symlink {}",
                link_path.display()
            )));
        }
    }
    std::os::unix::fs::symlink(mount_path, &link_path).map_err(|e| VfsError::Io(e.to_string()))?;
    Ok(link_path)
}

/// `ensure_dir_0700` runtime directory helper (refuses symlinks).
pub fn ensure_runtime_dir(dir: &Path) -> Result<(), VfsError> {
    if let Ok(md) = fs::symlink_metadata(dir) {
        if md.file_type().is_symlink() {
            return Err(VfsError::Invalid(format!("{} is a symlink", dir.display())));
        }
        if !md.is_dir() {
            return Err(VfsError::Invalid(format!("{} is not a directory", dir.display())));
        }
    } else {
        fs::create_dir_all(dir).map_err(|e| VfsError::Io(e.to_string()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| VfsError::Io(e.to_string()))?;
    }
    Ok(())
}

/// Background disk-scanner process names that must be zero-wake exempted so desktop
/// indexers never spin up the tablet's UFS just by glancing at the mother mount.
pub const SCANNER_PROCESS_NAMES: &[&str] = &[
    "baloo_file",
    "baloo_file_extractor",
    "tracker-miner-fs",
    "tracker-miner-fs-3",
    "tracker-extract",
    "tracker-extract-3",
    "updatedb",
    "plocate",
    "mlocate",
    "locate",
    "recollindex",
    "dolphin-places", // not a scanner, harmless UI probe; kept explicit policy list only in helper below
];

/// True when `comm` is a known background media/document scanner that should be exempted.
pub fn is_background_scanner_comm(comm: &str) -> bool {
    let c = comm.trim().trim_end_matches('\0');
    matches!(
        c,
        "baloo_file"
            | "baloo_file_extractor"
            | "tracker-miner-fs"
            | "tracker-miner-fs-3"
            | "tracker-extract"
            | "tracker-extract-3"
            | "updatedb"
            | "plocate"
            | "mlocate"
            | "locate"
            | "recollindex"
    )
}

/// Read `/proc/<pid>/comm` for a FUSE caller pid. Returns `None` when unreadable.
pub fn proc_comm(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Automatic scanner exemption decision: called with the FUSE caller pid before contacting
/// mesh. Known indexers are answered locally with an empty directory / `ENOENT` and **never
/// wake the remote peer**.
pub fn scanner_exempt_pid(pid: u32) -> bool {
    proc_comm(pid).is_some_and(|c| is_background_scanner_comm(&c))
}

/// Scanner-exemption config snippet generator (docs + optional opt-in config writer).
/// Returns the paths that desktop indexers should prune for `mount_path`.
pub fn scanner_exemption_prune_paths(mount_path: &Path) -> Vec<String> {
    let m = mount_path.to_string_lossy().to_string();
    vec![
        format!("{m}"),
        format!("{m}/**"),
        format!("{m}/.nomedia"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn tmp_home(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("tb520fu-vfs-{tag}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_file(path: &Path, data: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    #[test]
    fn sandbox_blocks_top_level_hidden_and_traversal_but_allows_deep_git() {
        let home = tmp_home("sandbox");
        write_file(&home.join(".ssh/id_rsa"), b"secret");
        write_file(&home.join(".bashrc"), b"export");
        write_file(&home.join(".gnupg/secring.gpg"), b"key");
        write_file(&home.join(".config/tb520fu-link/node.json"), b"{}");
        write_file(&home.join("proj/.git/config"), b"[core]\n");
        write_file(&home.join("proj/.gitignore"), b"target/\n");
        let sb = ServerSandbox::home_only(&home);

        for bad in [
            ".ssh/id_rsa",
            ".bashrc",
            ".gnupg/secring.gpg",
            ".config/tb520fu-link/node.json",
            "../etc/passwd",
            "proj/../../etc/passwd",
            "/etc/passwd",
            "proj/../.ssh/id_rsa",
        ] {
            let err = sb.resolve(bad).expect_err(&format!("must reject {bad}"));
            assert!(
                matches!(
                    err,
                    SandboxError::HiddenTopLevel(_)
                        | SandboxError::Traversal
                        | SandboxError::AbsolutePath
                ),
                "unexpected error for {bad}: {err:?}"
            );
        }

        // Deep `.git` / `.gitignore` are explicitly allowed for read + write.
        let (p, _) = sb.resolve("proj/.git/config").expect("deep .git allowed");
        assert_eq!(fs::read_to_string(&p).unwrap(), "[core]\n");
        let (p2, _) = sb.resolve("proj/.gitignore").expect("deep .gitignore allowed");
        assert_eq!(fs::read_to_string(&p2).unwrap(), "target/\n");
        assert_eq!(normalize_and_validate_rel("proj/a.txt").unwrap(), "proj/a.txt");
        assert!(normalize_and_validate_rel("proj/.git/config").is_ok());

        // Read + write through LocalVfsServer for deep .git
        let srv = LocalVfsServer::new(ServerSandbox::home_only(&home));
        srv.begin_write("proj/.git/config", 7).unwrap();
        srv.write_chunk("proj/.git/config", 7, 0, b"[core]\n\tfsck=1\n")
            .unwrap();
        srv.commit_write("proj/.git/config", 7).unwrap();
        assert_eq!(
            fs::read_to_string(home.join("proj/.git/config")).unwrap(),
            "[core]\n\tfsck=1\n"
        );

        // Top-level hidden entries also rejected on write.
        assert!(matches!(
            srv.begin_write(".bashrc", 9).unwrap_err(),
            VfsError::Sandbox(SandboxError::HiddenTopLevel(_))
        ));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn sandbox_intercepts_out_of_root_symlinks() {
        let home = tmp_home("symlink");
        let outside = tmp_home("outside");
        write_file(&outside.join("secret.txt"), b"outside-secret");
        write_file(&home.join("proj/good.txt"), b"good");
        write_file(&home.join("proj/.git/config"), b"git");
        std::os::unix::fs::symlink(outside.join("secret.txt"), home.join("evil.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("proj/outdir")).unwrap();
        std::os::unix::fs::symlink(home.join("proj/good.txt"), home.join("proj/inside.txt")).unwrap();
        std::os::unix::fs::symlink(home.join("proj/missing-none"), home.join("dangling")).unwrap();

        let sb = ServerSandbox::home_only(&home);
        for bad in ["evil.txt", "proj/outdir/secret.txt", "proj/outdir", "dangling"] {
            let err = sb.resolve(bad).expect_err(&format!("must reject symlink {bad}"));
            assert!(
                matches!(err, SandboxError::SymlinkEscape | SandboxError::DanglingSymlink),
                "unexpected for {bad}: {err:?}"
            );
            assert_eq!(sb.getattr(bad).unwrap_err().errno(), libc::EACCES);
        }
        // In-root symlink stays usable.
        let (p, _) = sb.resolve("proj/inside.txt").expect("in-root symlink ok");
        assert_eq!(fs::read(&p).unwrap(), b"good");
        // Out-of-bounds symlink is also filtered out of READDIRPLUS listings.
        let listing = sb.readdirplus("").unwrap();
        assert!(listing.iter().any(|e| e.name == "proj"));
        assert!(!listing.iter().any(|e| e.name == "evil.txt"), "escaping symlink leaked");
        let proj_listing = sb.readdirplus("proj").unwrap();
        assert!(!proj_listing.iter().any(|e| e.name == "outdir"));
        assert!(proj_listing.iter().any(|e| e.name == ".git"), "deep .git visible");
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn getattr_masks_all_execute_bits_and_hides_top_level_hidden_entries() {
        let home = tmp_home("mode");
        write_file(&home.join("run.sh"), b"#!/bin/sh\n");
        fs::set_permissions(home.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        write_file(&home.join("proj/tool.bin"), b"\x7fELF");
        fs::set_permissions(home.join("proj/tool.bin"), fs::Permissions::from_mode(0o755)).unwrap();
        write_file(&home.join(".ssh/id_rsa"), b"secret");
        write_file(&home.join("proj/.git/config"), b"git");
        std::os::unix::fs::symlink("/usr/bin/env", home.join("proj/env-link")).unwrap();
        let sb = ServerSandbox::home_only(&home);

        for rel in ["run.sh", "proj/tool.bin", "proj/.git/config"] {
            let attr = sb.getattr(rel).unwrap();
            assert_eq!(attr.mode & 0o111, 0, "{rel} still has execute bits: {:o}", attr.mode);
            assert!(!is_executable_mode(attr.mode));
        }
        // Directories keep traversal `x` bits.
        let dattr = sb.getattr("proj").unwrap();
        assert_ne!(dattr.mode & libc::S_IFMT, libc::S_IFREG);
        assert_eq!(dattr.mode & 0o111, 0o111);

        // READDIRPLUS root hides `.ssh` but includes `.git` one level deeper.
        let root = sb.readdirplus("").unwrap();
        assert!(!root.iter().any(|e| e.name.starts_with('.')));
        let proj = sb.readdirplus("proj").unwrap();
        assert!(proj.iter().any(|e| e.name == ".git"));
        for e in root.iter().chain(proj.iter()) {
            if e.kind != EntryKind::Dir {
                assert_eq!(e.mode & 0o111, 0, "entry {} leaked execute bit", e.name);
            }
        }
        // `.git` hidden at first level of home is locked even if not `.ssh`.
        assert!(sb.resolve(".git").is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn range_read_is_stateless_and_seekable() {
        let home = tmp_home("range");
        let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
        write_file(&home.join("video.bin"), &data);
        let sb = ServerSandbox::home_only(&home);
        assert_eq!(sb.read_range("video.bin", 0, 16).unwrap(), data[..16].to_vec());
        assert_eq!(sb.read_range("video.bin", 500, 13).unwrap(), data[500..513].to_vec());
        assert_eq!(sb.read_range("video.bin", 1010, 100).unwrap(), data[1010..].to_vec());
        assert!(sb.read_range("video.bin", 1024, 10).unwrap().is_empty());
        assert_eq!(sb.read_range("video.bin", 0, MAX_RANGE_READ + 1).unwrap_err(), VfsError::TooLarge);
        // Stateless: interleaved seeks do not affect one another.
        let a = sb.read_range("video.bin", 10, 5).unwrap();
        let b = sb.read_range("video.bin", 900, 5).unwrap();
        let c = sb.read_range("video.bin", 10, 5).unwrap();
        assert_eq!(a, c);
        assert_ne!(a, b);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn staged_write_commits_atomically_and_aborts_leave_original_intact_no_part() {
        let home = tmp_home("staged");
        let original: Vec<u8> = (0..512 * 1024u32).map(|i| (i.wrapping_mul(31) % 251) as u8).collect();
        let target = home.join("proj/big.bin");
        write_file(&target, &original);

        // Abort after partial write: original byte-for-byte intact, no `.part` residue.
        let mut st = StagedWrite::begin(&target, 0xabc).unwrap();
        assert_eq!(st.part_path().parent(), target.parent());
        let part_name = st.part_path().file_name().unwrap().to_str().unwrap().to_string();
        assert!(part_name.starts_with('.') && part_name.ends_with(PART_SUFFIX));
        st.write_chunk(0, &vec![0xAA; 200 * 1024]).unwrap();
        assert_eq!(fs::read(&target).unwrap(), original, "original changed mid-stage");
        assert!(st.part_path().exists());
        st.abort().unwrap();
        assert_eq!(fs::read(&target).unwrap(), original, "original changed after abort");
        assert!(!home.join("proj").join(&part_name).exists(), ".part left behind");
        let names: Vec<String> = fs::read_dir(home.join("proj"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["big.bin".to_string()]);

        // Drop without commit also cleans up.
        {
            let mut st2 = StagedWrite::begin(&target, 0xdef).unwrap();
            st2.write_chunk(0, b"partial").unwrap();
            // drop here
        }
        assert_eq!(fs::read(&target).unwrap(), original);
        let part_files: Vec<_> = fs::read_dir(home.join("proj"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_part_temp_name(&e.file_name().to_string_lossy()))
            .collect();
        assert!(part_files.is_empty(), "staged drop left .part");

        // Successful commit atomically replaces.
        let new_data: Vec<u8> = (0..700 * 1024u32).map(|i| (i % 199) as u8).collect();
        let mut st3 = StagedWrite::begin(&target, 0x1234).unwrap();
        let mut off = 0u64;
        for chunk in new_data.chunks(64 * 1024) {
            st3.write_chunk(off, chunk).unwrap();
            off += chunk.len() as u64;
        }
        assert_eq!(fs::read(&target).unwrap(), original, "target replaced before commit");
        st3.commit().unwrap();
        assert_eq!(fs::read(&target).unwrap(), new_data);
        let leftovers: Vec<_> = fs::read_dir(home.join("proj"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_part_temp_name(&e.file_name().to_string_lossy()))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    fn sample_share(node_id: &str, name: &str, home: &Path) -> NodeShare {
        NodeShare {
            node_id: node_id.into(),
            display_name: name.into(),
            home: home.to_string_lossy().into_owned(),
            extra_disks: vec![],
            online: true,
        }
    }

    #[test]
    fn readdirplus_cache_short_ttl_and_generation_invalidation() {
        let ns = VfsNamespace::new("local");
        let mut ns = ns;
        assert!(ns.set_online(vec![sample_share("peer-a", "LAPTOP", Path::new("/tmp/a"))]));
        let gen = ns.generation;
        let root = ns.mother_root_entries();
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].name, "LAPTOP");
        assert_eq!(root[0].kind, EntryKind::Dir);
        assert_eq!(ns.resolve_virtual("LAPTOP", "proj/a.txt").as_deref(), Some("peer-a"));
        assert_eq!(ns.resolve_virtual("LAPTOP", "../etc"), None);

        let now = Instant::now();
        let mut cache = ReaddirPlusCache::new(Duration::from_millis(1500));
        cache.put("peer-a", "", gen, now, root.clone());
        assert_eq!(cache.get("peer-a", "", gen, now + Duration::from_millis(100)).unwrap().len(), 1);
        assert!(cache.get("peer-a", "", gen, now + Duration::from_millis(1500)).is_none(), "TTL must expire");
        // generation bump invalidates immediately
        let changed = ns.set_online(vec![]);
        assert!(changed);
        assert_ne!(ns.generation, gen);
        cache.invalidate_generation(ns.generation);
        assert!(cache.get("peer-a", "", ns.generation, now).is_none());
        assert!(cache.get("peer-a", "", gen, now).is_none(), "old-generation entries must be dropped");
        assert_eq!(cache.len(), 0);

        // Re-populate and test node invalidation.
        let gen2 = ns.generation;
        cache.put("peer-a", "", gen2, now, root.clone());
        cache.put("peer-b", "", gen2, now, vec![]);
        ns.mark_peer_offline("peer-a");
        cache.invalidate_node("peer-a");
        assert!(cache.get("peer-a", "", ns.generation, now).is_none());
        assert!(cache.get("peer-b", "", gen2, now).is_some());
    }

    #[test]
    fn engine_disconnected_requests_fail_fast_enotconn_under_5ms() {
        let home = tmp_home("gate");
        write_file(&home.join("proj/a.txt"), b"0123456789");
        let srv = LocalVfsServer::new(ServerSandbox::home_only(&home));
        let engine = VfsEngine::new("local", srv);
        engine.set_online(vec![sample_share("peer-a", "LAPTOP", &home)]);
        assert_eq!(engine.read_range("peer-a", "proj/a.txt", 2, 4).unwrap(), b"2345");
        assert_eq!(engine.getattr("peer-a", "proj/a.txt").unwrap().mode & 0o111, 0);
        let root = engine.readdirplus("peer-a", "").unwrap();
        assert!(root.iter().any(|e| e.name == "proj"));
        assert!(!root.iter().any(|e| e.name.starts_with('.')));

        // Simulate carrier unplug / PeerOffline / suspend atomic trip.
        for reason in [
            DisconnectReason::CarrierDown,
            DisconnectReason::PeerOffline,
            DisconnectReason::Suspend,
        ] {
            engine.gate.clear();
            engine.set_online(vec![sample_share("peer-a", "LAPTOP", &home)]);
            engine.gate.trip(reason);
            assert!(engine.gate.is_disconnected());
            let t0 = Instant::now();
            for _ in 0..200 {
                let e = engine.getattr("peer-a", "proj/a.txt").unwrap_err();
                assert_eq!(e.errno(), libc::ENOTCONN);
                let e = engine.read_range("peer-a", "proj/a.txt", 0, 8).unwrap_err();
                assert_eq!(e, VfsError::Disconnected);
                let e = engine.readdirplus("peer-a", "").unwrap_err();
                assert_eq!(e.errno(), libc::ENOTCONN);
            }
            let elapsed = t0.elapsed();
            assert!(elapsed < Duration::from_millis(5), "fail-fast budget exceeded: {elapsed:?}");
            assert!(elapsed < Duration::from_millis(5), "in-flight ENOTCONN takes < 5ms");
        }
        // `PeerOffline` removes node from namespace + invalidates cache.
        engine.on_reconnected(vec![sample_share("peer-a", "LAPTOP", &home)]);
        let _ = engine.readdirplus("peer-a", "");
        engine.on_peer_offline("peer-a", DisconnectReason::PeerOffline);
        assert!(!engine.namespace.read().unwrap().is_online("peer-a"));
        assert_eq!(engine.getattr("peer-a", "proj/a.txt").unwrap_err().errno(), libc::ENOTCONN);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn disconnect_mid_write_aborts_part_and_leaves_original_intact() {
        let home = tmp_home("midwrite");
        let target_rel = "proj/movie.iso";
        let original: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 233) as u8).collect();
        write_file(&home.join(target_rel), &original);
        let srv = Arc::new(LocalVfsServer::new(ServerSandbox::home_only(&home)));
        // Use a wrapper transport so the engine can share the local server for staging tests.
        struct ArcSrv(Arc<LocalVfsServer>);
        impl VfsTransport for ArcSrv {
            fn readdirplus(&self, _n: &str, r: &str) -> Result<Vec<DirEntryPlus>, VfsError> { self.0.readdirplus(r) }
            fn getattr(&self, _n: &str, r: &str) -> Result<Attr, VfsError> { self.0.getattr(r) }
            fn read_range(&self, _n: &str, r: &str, o: u64, l: u32) -> Result<Vec<u8>, VfsError> { self.0.read_range(r, o, l) }
            fn begin_write(&self, _n: &str, r: &str, t: u64) -> Result<(), VfsError> { self.0.begin_write(r, t) }
            fn write_chunk(&self, _n: &str, r: &str, t: u64, o: u64, d: &[u8]) -> Result<usize, VfsError> { self.0.write_chunk(r, t, o, d) }
            fn commit_write(&self, _n: &str, r: &str, t: u64) -> Result<(), VfsError> { self.0.commit_write(r, t) }
            fn abort_write(&self, _n: &str, r: &str, t: u64) -> Result<(), VfsError> { self.0.abort_write(r, t) }
        }
        let engine = VfsEngine::new("local", ArcSrv(srv.clone()));
        engine.set_online(vec![sample_share("peer-a", "LAPTOP", &home)]);

        let token = 0xCAFEBABE;
        engine.begin_write("peer-a", target_rel, token).unwrap();
        engine.write_chunk("peer-a", target_rel, token, 0, &vec![0x55; 128 * 1024]).unwrap();
        assert_eq!(srv.staged_count(), 1);
        // Sanity: original still readable + unchanged while stage in flight.
        assert_eq!(fs::read(home.join(target_rel)).unwrap(), original);
        assert_eq!(engine.read_range("peer-a", target_rel, 0, 16).unwrap(), original[..16].to_vec());

        // Link drops mid-write (carrier unplug).
        engine.gate.trip(DisconnectReason::CarrierDown);
        assert_eq!(
            engine.write_chunk("peer-a", target_rel, token, 131072, b"more").unwrap_err().errno(),
            libc::ENOTCONN
        );
        // Client can no longer commit; server session cleanup discards every `.part`.
        assert_eq!(engine.commit_write("peer-a", target_rel, token).unwrap_err().errno(), libc::ENOTCONN);
        assert_eq!(srv.abort_all_staged(), 1);
        assert_eq!(srv.staged_count(), 0);
        assert_eq!(fs::read(home.join(target_rel)).unwrap(), original, "original corrupted after disconnect");
        let names: Vec<String> = fs::read_dir(home.join("proj"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["movie.iso".to_string()]);
        assert!(!names.iter().any(|n| is_part_temp_name(n)));

        // Successful path still works after reconnect.
        engine.on_reconnected(vec![sample_share("peer-a", "LAPTOP", &home)]);
        engine.begin_write("peer-a", target_rel, 42).unwrap();
        engine.write_chunk("peer-a", target_rel, 42, 0, b"new-content").unwrap();
        engine.commit_write("peer-a", target_rel, 42).unwrap();
        assert_eq!(fs::read(home.join(target_rel)).unwrap(), b"new-content");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn engine_readdirplus_uses_short_cache_and_invalidates() {
        struct CountingTransport {
            calls: AtomicUsize,
            inner: LocalVfsServer,
        }
        impl VfsTransport for CountingTransport {
            fn readdirplus(&self, _n: &str, r: &str) -> Result<Vec<DirEntryPlus>, VfsError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.inner.readdirplus(r)
            }
            fn getattr(&self, _n: &str, r: &str) -> Result<Attr, VfsError> {
                self.inner.getattr(r)
            }
            fn read_range(&self, _n: &str, r: &str, o: u64, l: u32) -> Result<Vec<u8>, VfsError> {
                self.inner.read_range(r, o, l)
            }
        }
        let home = tmp_home("cache");
        write_file(&home.join("proj/.git/config"), b"git");
        write_file(&home.join("proj/a.txt"), b"a");
        write_file(&home.join(".ssh/id_rsa"), b"secret");
        let engine = VfsEngine::new(
            "local",
            CountingTransport {
                calls: AtomicUsize::new(0),
                inner: LocalVfsServer::new(ServerSandbox::home_only(&home)),
            },
        );
        engine.set_online(vec![sample_share("peer-a", "LAPTOP", &home)]);
        let first = engine.readdirplus("peer-a", "").unwrap();
        let second = engine.readdirplus("peer-a", "").unwrap();
        assert_eq!(first, second);
        assert_eq!(engine.transport.calls.load(Ordering::SeqCst), 1, "READDIRPLUS cache miss twice");
        // Root listing does not expose `.ssh`; deep `.git` reachable via getattr.
        assert!(!first.iter().any(|e| e.name.starts_with('.')));
        assert_eq!(engine.getattr("peer-a", "proj/.git/config").unwrap().mode & 0o111, 0);
        // Topology change invalidates cache; next readdir hits transport again.
        engine.set_online(vec![sample_share("peer-a", "LAPTOP", &home), sample_share("peer-b", "desktop", &home)]);
        let _ = engine.readdirplus("peer-a", "").unwrap();
        assert_eq!(engine.transport.calls.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn scanner_processes_are_exempted_from_waking_mesh() {
        assert!(is_background_scanner_comm("baloo_file\n"));
        assert!(is_background_scanner_comm("baloo_file_extractor"));
        assert!(is_background_scanner_comm("tracker-miner-fs-3"));
        assert!(is_background_scanner_comm("updatedb"));
        assert!(is_background_scanner_comm("plocate"));
        assert!(!is_background_scanner_comm("dolphin"));
        assert!(!is_background_scanner_comm("firefox"));

        let mount = mother_mount_path(1000);
        assert_eq!(mount, PathBuf::from("/run/user/1000/tb520fu-link/mnt"));
        assert!(VFS_MOUNT_OPTIONS.contains("rw"));
        assert!(VFS_MOUNT_OPTIONS.contains("nosuid"));
        assert!(VFS_MOUNT_OPTIONS.contains("nodev"));
        assert!(VFS_MOUNT_OPTIONS.contains("noexec"));
        assert_eq!(VFS_MOUNT_FLAGS & libc::MS_NOEXEC as u64, libc::MS_NOEXEC as u64);
        assert_eq!(VFS_MOUNT_FLAGS & libc::MS_NOSUID as u64, libc::MS_NOSUID as u64);
        assert_eq!(VFS_MOUNT_FLAGS & libc::MS_NODEV as u64, libc::MS_NODEV as u64);
        let pruned = scanner_exemption_prune_paths(&mount);
        assert!(pruned.iter().any(|p| p == &mount.to_string_lossy()));
    }

    #[test]
    fn isopath_entries_and_extra_work_disk_are_exposed() {
        let home = tmp_home("iso");
        let mount = mother_mount_path(1000);
        write_file(&home.join("proj/a.txt"), b"a");
        write_file(&home.join(".bashrc"), b"x");
        let link = ensure_local_isopath_symlink(&home, "LAPTOP").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::canonicalize(&link).unwrap(), fs::canonicalize(&home).unwrap());
        let mlink = ensure_mother_entry_symlink(&home, &mount).unwrap();
        assert_eq!(fs::read_link(&mlink).unwrap(), mount);
        assert_eq!(ensure_local_isopath_symlink(&home, "LAPTOP").unwrap(), link);
        // Refuses to clobber real directory.
        fs::create_dir_all(home.join("并肩/real")).unwrap();
        assert!(ensure_local_isopath_symlink(&home, "real").is_err());

        let extra_dir = tmp_home("extra");
        write_file(&extra_dir.join("work/video.mov"), b"mov");
        let extra = ExtraWorkDisk { name: "data".into(), path: extra_dir.to_string_lossy().into_owned() };
        // Extra work disk is mapped by its configured alias (`data/...`) inside the sandbox.
        let sb = ServerSandbox::new(home.clone(), vec![extra]);
        let entries = sb.readdirplus("").unwrap();
        assert!(entries.iter().any(|e| e.name == "data" && e.kind == EntryKind::Dir));
        assert!(entries.iter().any(|e| e.name == "proj"));
        assert!(!entries.iter().any(|e| e.name == ".bashrc"));
        assert_eq!(sb.read_range("data/work/video.mov", 0, 3).unwrap(), b"mov");
        // Extra-disk sandbox also rejects hidden first level + traversal.
        assert!(sb.resolve("data/.secret").is_err());
        assert!(sb.resolve("data/../escape").is_err());
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&extra_dir);
    }

    #[test]
    fn symlink_alias_paths_to_hidden_home_entries_are_rejected() {
        let home = tmp_home("hidden-alias");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        write_file(&home.join(".ssh/id_rsa"), b"key");
        write_file(&home.join(".bashrc"), b"rc");
        fs::create_dir_all(home.join("proj/.git")).unwrap();
        write_file(&home.join("proj/.git/config"), b"git");
        fs::create_dir_all(home.join("并肩")).unwrap();
        std::os::unix::fs::symlink(&home, home.join("并肩/LAPTOP")).unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), home.join("proj/ssh-link")).unwrap();
        let sb = ServerSandbox::home_only(&home);
        assert!(matches!(sb.resolve("并肩/LAPTOP/.ssh/id_rsa"), Err(SandboxError::HiddenTopLevel(_))));
        assert!(matches!(sb.resolve("并肩/LAPTOP/.bashrc"), Err(SandboxError::HiddenTopLevel(_))));
        assert!(matches!(sb.resolve("并肩/LAPTOP/.ssh/authorized_keys"), Err(SandboxError::HiddenTopLevel(_))));
        assert!(matches!(sb.resolve("proj/ssh-link/id_rsa"), Err(SandboxError::HiddenTopLevel(_))));
        assert!(sb.resolve("proj/.git/config").is_ok());
        let entries = sb.readdirplus("并肩/LAPTOP").unwrap();
        assert!(
            entries.iter().all(|e| e.name != ".ssh" && e.name != ".bashrc"),
            "root-alias readdirplus must hide top-level hidden entries"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn h02_04_fifo_and_special_files_rejected_without_blocking() {
        let home = tmp_home("fifo");
        let pipe = home.join("proj/pipe");
        fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let c = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let sb = ServerSandbox::home_only(&home);
        let t0 = Instant::now();
        let err = sb.read_range("proj/pipe", 0, 16).unwrap_err();
        assert!(matches!(err, VfsError::Invalid(_)), "unexpected: {err:?}");
        assert!(t0.elapsed() < Duration::from_millis(500), "FIFO blocked >500ms");

        let t1 = Instant::now();
        let err2 = read_file_range_fd(&pipe, 0, 16).unwrap_err();
        assert!(matches!(err2, VfsError::Invalid(_)));
        assert!(t1.elapsed() < Duration::from_millis(500), "FIFO open blocked >500ms");

        // Character device must not be readable via the range helper either.
        if Path::new("/dev/null").exists() {
            let t2 = Instant::now();
            let err3 = read_file_range_fd(Path::new("/dev/null"), 0, 16).unwrap_err();
            assert!(matches!(err3, VfsError::Invalid(_)));
            assert!(t2.elapsed() < Duration::from_millis(500));
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn h02_05_staged_write_binds_parent_dirfd_across_symlink_swap() {
        let home = tmp_home("toctou-home");
        let outside = tmp_home("toctou-outside");
        fs::create_dir_all(home.join("proj")).unwrap();
        write_file(&home.join("proj/b.txt"), b"ORIGINAL");
        write_file(&outside.join("b.txt"), b"OUTSIDE_TARGET");
        write_file(&outside.join(part_file_name("b.txt", 0x77)), b"OUTSIDE_PART");

        let target = home.join("proj/b.txt");
        let mut st = StagedWrite::begin(&target, 0x77).unwrap();
        st.write_chunk(0, b"NEW_CONTENT").unwrap();
        // Attacker swaps the parent directory with a symlink to an external directory.
        fs::rename(home.join("proj"), home.join("proj.bak")).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("proj")).unwrap();

        st.commit().unwrap();
        assert_eq!(fs::read(home.join("proj.bak/b.txt")).unwrap(), b"NEW_CONTENT");
        assert_eq!(fs::read(outside.join("b.txt")).unwrap(), b"OUTSIDE_TARGET");
        assert_eq!(
            fs::read(outside.join(part_file_name("b.txt", 0x77))).unwrap(),
            b"OUTSIDE_PART"
        );

        // Abort path: symlink-swapped parent must not delete the outside `.part`.
        fs::create_dir_all(home.join("dir2")).unwrap();
        write_file(&home.join("dir2/c.txt"), b"ORIG2");
        write_file(&outside.join(part_file_name("c.txt", 0x88)), b"OUTSIDE_PART_C");
        write_file(&outside.join("c.txt"), b"OUTSIDE_TARGET_C");
        let mut st2 = StagedWrite::begin(&home.join("dir2/c.txt"), 0x88).unwrap();
        st2.write_chunk(0, b"TMP").unwrap();
        fs::rename(home.join("dir2"), home.join("dir2.real")).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("dir2")).unwrap();
        st2.abort().unwrap();
        assert_eq!(fs::read(home.join("dir2.real/c.txt")).unwrap(), b"ORIG2");
        assert!(!home.join("dir2.real").join(part_file_name("c.txt", 0x88)).exists());
        assert_eq!(
            fs::read(outside.join(part_file_name("c.txt", 0x88))).unwrap(),
            b"OUTSIDE_PART_C"
        );
        assert_eq!(fs::read(outside.join("c.txt")).unwrap(), b"OUTSIDE_TARGET_C");

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn h02_09_peer_offline_gate_scope_and_staged_limit() {
        let home = tmp_home("gate-scope");
        write_file(&home.join("proj/a.txt"), b"0123456789");
        let engine = VfsEngine::new("local", LocalVfsServer::new(ServerSandbox::home_only(&home)));
        engine.set_online(vec![
            sample_share("peer-a", "LAPTOP", &home),
            sample_share("peer-b", "desktop", &home),
        ]);
        engine.on_peer_offline("peer-a", DisconnectReason::PeerOffline);
        assert!(!engine.gate.is_disconnected(), "healthy peers must stay connected");
        assert_eq!(engine.read_range("peer-b", "proj/a.txt", 0, 4).unwrap(), b"0123");
        assert_eq!(
            engine.read_range("peer-a", "proj/a.txt", 0, 4).unwrap_err().errno(),
            libc::ENOTCONN
        );
        // Losing the last online node still trips the gate.
        engine.on_peer_offline("peer-b", DisconnectReason::PeerOffline);
        assert!(engine.gate.is_disconnected());
        // Link-wide CarrierDown always trips even while another peer remains online.
        engine.on_reconnected(vec![
            sample_share("peer-a", "LAPTOP", &home),
            sample_share("peer-b", "desktop", &home),
        ]);
        engine.on_peer_offline("peer-a", DisconnectReason::CarrierDown);
        assert!(engine.gate.is_disconnected());
        engine.on_reconnected(vec![sample_share("peer-b", "desktop", &home)]);

        // Concurrent staged-write cap: 65th begin_write rejected, existing 64 abort cleanly.
        let srv = LocalVfsServer::new(ServerSandbox::home_only(&home));
        write_file(&home.join("stage/target.bin"), b"keep");
        for i in 0..MAX_STAGED_WRITES as u64 {
            srv.begin_write("stage/target.bin", i).unwrap();
        }
        assert_eq!(srv.staged_count(), MAX_STAGED_WRITES);
        let err = srv.begin_write("stage/target.bin", 0xdead).unwrap_err();
        assert!(matches!(err, VfsError::Invalid(_)), "unexpected: {err:?}");
        assert_eq!(srv.abort_all_staged(), MAX_STAGED_WRITES);
        assert_eq!(srv.staged_count(), 0);
        assert_eq!(fs::read(home.join("stage/target.bin")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&home);
    }
}
