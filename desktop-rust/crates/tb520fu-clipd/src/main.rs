// SPDX-License-Identifier: MIT
//! `tb520fu-clipd`: lightweight Wayland (`ext-data-control-v1`) clipboard & lazy file
//! copy/paste daemon over the TB520FU USB NCM side-by-side link (`10.52.0.1 <-> 10.52.0.2`).
//!
//! - Text (`text/plain;charset=utf-8`) and images (`image/png`, `image/jpeg`) sync immediately.
//! - Copied files (`text/uri-list`) send only a lightweight manifest; file bytes are pulled
//!   lazily over TCP at full USB speed ONLY when the user actually pastes on the other machine.
//! - Every TCP connection performs a mutual HMAC-SHA256 challenge-response handshake (`auth.rs`)
//!   so `link.token` never crosses the wire in plaintext.

mod auth;
mod layout;
mod proto;
#[allow(clippy::collapsible_match)]
mod wl;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream as TokioTcpStream};

use auth::{
    accept_authed, read_bounded_line_opt, write_json_line, AcceptedSession, AuthedConn,
    HANDSHAKE_TIMEOUT,
};
use proto::{
    blob_digest, build_file_manifest, manifest_digest, parse_uri_list, sanitize_rel_path,
    FileManifest, Req, Resp, MAX_BLOB_BYTES, MAX_HEADER_BYTES,
};
use wl::{spawn_wayland, LocalClipboardEvent, MaterializeFn, RemoteClipboard, WlHandle};

const MAX_EXPORTS: usize = 4;
const MAX_INBOX_BATCHES: usize = 5;
const INBOX_DIR_PREFIX: &str = "tb520fu-link-inbox";

struct Config {
    listen: SocketAddr,
    peer: SocketAddr,
    allow_ip: IpAddr,
    auth: String,
    accept_v1: bool,
    handshake_timeout: Duration,
    inbox_root: PathBuf,
    v1_accepted_count: AtomicUsize,
}

trait ClipboardSink: Send + Sync + 'static {
    fn set_remote(&self, payload: RemoteClipboard);
}

impl ClipboardSink for WlHandle {
    fn set_remote(&self, payload: RemoteClipboard) {
        WlHandle::set_remote(self, payload);
    }
}

struct SharedState {
    /// Digest of the most recent clipboard received from the remote peer,
    /// used to block loops even if a clipboard manager (e.g. KDE Klipper) re-offers
    /// the same content without our marker MIME.
    last_remote_digest: Mutex<Option<String>>,
    /// Exported local file batches (`token -> (rel_path -> real_path)`), FIFO-capped.
    exports: Mutex<VecDeque<(String, HashMap<String, PathBuf>)>>,
    /// Monotonic counter for generating unique batch tokens.
    token_seq: Mutex<u64>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            last_remote_digest: Mutex::new(None),
            exports: Mutex::new(VecDeque::new()),
            token_seq: Mutex::new(0),
        }
    }

    fn next_token(&self) -> String {
        let mut seq = self.token_seq.lock().unwrap_or_else(|e| e.into_inner());
        *seq += 1;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("{ts:x}-{:x}", *seq)
    }

    fn register_export(&self, token: String, map: HashMap<String, PathBuf>) {
        let mut q = self.exports.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back((token, map));
        while q.len() > MAX_EXPORTS {
            q.pop_front();
        }
    }

    fn lookup_export(&self, token: &str, rel_path: &str) -> Option<PathBuf> {
        let q = self.exports.lock().unwrap_or_else(|e| e.into_inner());
        q.iter()
            .rev()
            .find(|(t, _)| t == token)
            .and_then(|(_, m)| m.get(rel_path).cloned())
    }
}

fn parse_args_from<I>(mut args: I) -> Result<Config, String>
where
    I: Iterator<Item = String>,
{
    let mut listen = "0.0.0.0:4243".to_string();
    let mut peer: Option<String> = None;
    let mut allow_ip: Option<String> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut accept_v1 = false;

    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => listen = args.next().ok_or("--listen requires value")?,
            "--peer" => peer = Some(args.next().ok_or("--peer requires value")?),
            "--allow-ip" => allow_ip = Some(args.next().ok_or("--allow-ip requires value")?),
            "--token-file" => {
                token_file = Some(PathBuf::from(
                    args.next().ok_or("--token-file requires value")?,
                ))
            }
            "--accept-v1" => accept_v1 = true,
            "-h" | "--help" => {
                eprintln!(
                    "Usage: tb520fu-clipd --peer IP:PORT [--allow-ip IP] [--listen ADDR:PORT] [--token-file PATH] [--accept-v1]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let peer_addr: SocketAddr = peer
        .ok_or("missing --peer IP:PORT")?
        .parse()
        .map_err(|e| format!("invalid --peer: {e}"))?;
    let listen_addr: SocketAddr = listen
        .parse()
        .map_err(|e| format!("invalid --listen: {e}"))?;
    let allow: IpAddr = match allow_ip {
        Some(s) => s.parse().map_err(|e| format!("invalid --allow-ip: {e}"))?,
        None => peer_addr.ip(),
    };

    let token_path = token_file.unwrap_or_else(|| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(".config/tb520fu/link.token")
    });
    let auth = fs::read_to_string(&token_path)
        .map_err(|e| format!("read token {}: {e}", token_path.display()))?
        .trim()
        .to_string();
    if auth.len() < 16 {
        return Err("auth token must be at least 16 chars".into());
    }

    let inbox_root = resolve_safe_inbox_root()?;

    Ok(Config {
        listen: listen_addr,
        peer: peer_addr,
        allow_ip: allow,
        auth,
        accept_v1,
        handshake_timeout: HANDSHAKE_TIMEOUT,
        inbox_root,
        v1_accepted_count: AtomicUsize::new(0),
    })
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("refusing symlink or non-directory inbox {}", path.display()));
        }
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(format!("inbox {} is not owned by uid {uid}", path.display()));
        }
    } else {
        fs::create_dir_all(path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

fn resolve_safe_inbox_root() -> Result<PathBuf, String> {
    let uid = unsafe { libc::geteuid() };
    // Avoid $XDG_RUNTIME_DIR (/run/user/<uid> tmpfs is ~10% RAM and shared with Wayland/D-Bus);
    // prefer persistent per-user cache dir on disk, falling back to temp_dir if unavailable.
    let base = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .unwrap_or_else(std::env::temp_dir);
    let inbox = base.join(format!("{INBOX_DIR_PREFIX}-{uid}"));
    ensure_private_dir(&inbox)?;
    Ok(inbox)
}

fn validate_incoming_manifest(m: &FileManifest) -> Result<(), &'static str> {
    if sanitize_rel_path(&m.token).is_none() {
        return Err("invalid batch token");
    }
    if m.roots.is_empty() || m.roots.len() > proto::MAX_MANIFEST_FILES {
        return Err("invalid manifest roots count");
    }
    if m.entries.is_empty() || m.entries.len() > proto::MAX_MANIFEST_FILES {
        return Err("invalid manifest entries count");
    }
    if m.total_bytes > proto::MAX_MANIFEST_TOTAL_BYTES {
        return Err("manifest total_bytes exceeds limit");
    }
    let mut sum = 0u64;
    for e in &m.entries {
        if sanitize_rel_path(&e.rel_path).is_none() {
            return Err("unsafe rel_path");
        }
        if e.size > proto::MAX_MANIFEST_TOTAL_BYTES.saturating_sub(sum) {
            return Err("manifest entry sizes exceed limit");
        }
        sum += e.size;
    }
    Ok(())
}

fn valid_remote_image_mime(mime: &str) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/webp")
}

fn parse_args() -> Result<Config, String> {
    parse_args_from(std::env::args().skip(1))
}

fn prune_old_inbox_batches(inbox_root: &Path) {
    let Ok(rd) = fs::read_dir(inbox_root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let m = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                Some((m, p))
            } else {
                None
            }
        })
        .collect();
    if dirs.len() <= MAX_INBOX_BATCHES {
        return;
    }
    dirs.sort_by_key(|(m, _)| *m);
    let drop_n = dirs.len() - MAX_INBOX_BATCHES;
    for (_, p) in dirs.into_iter().take(drop_n) {
        let _ = fs::remove_dir_all(p);
    }
}

/// Lazy file downloader sharing `AuthedConn::connect` (invoked when the user pastes remote files).
async fn materialize_manifest(
    peer: SocketAddr,
    auth: &str,
    inbox_root: &Path,
    manifest: &FileManifest,
) -> Result<Vec<PathBuf>, String> {
    validate_incoming_manifest(manifest).map_err(String::from)?;
    ensure_private_dir(inbox_root)?;
    let batch_dir = inbox_root.join(&manifest.token);
    ensure_private_dir(&batch_dir)?;

    let mut conn: Option<AuthedConn> = None;
    let mut downloaded_total = 0u64;

    for entry in &manifest.entries {
        let Some(rel) = sanitize_rel_path(&entry.rel_path) else {
            return Err(format!("unsafe rel_path: {}", entry.rel_path));
        };
        let dst = batch_dir.join(&rel);
        if entry.is_dir {
            fs::create_dir_all(&dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir parent: {e}"))?;
        }

        if conn.is_none() {
            conn = Some(AuthedConn::connect(peer, auth.as_bytes(), Duration::from_secs(3)).await?);
        }
        let c = conn.as_mut().expect("conn initialized");

        let req = Req::FetchFile {
            token: manifest.token.clone(),
            rel_path: entry.rel_path.clone(),
        };
        let resp = c.rpc(&req, Duration::from_secs(10)).await?;
        if !resp.ok {
            return Err(resp.error.unwrap_or_else(|| "fetch rejected".into()));
        }
        if resp.len > proto::MAX_MANIFEST_TOTAL_BYTES.saturating_sub(downloaded_total) {
            return Err("remote file exceeds manifest byte cap".into());
        }

        let file_name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("item");
        let tmp = dst.with_file_name(format!(".clipd-part-{file_name}"));
        let mut out = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("create tmp: {e}"))?;
        let copy_res = tokio::time::timeout(Duration::from_secs(60), async {
            let mut limited = (&mut c.reader).take(resp.len);
            tokio::io::copy(&mut limited, &mut out).await
        })
        .await;
        let copied = match copy_res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                drop(out);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(format!("stream file: {e}"));
            }
            Err(_) => {
                drop(out);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err("stream file timeout".into());
            }
        };

        if copied != resp.len {
            drop(out);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!(
                "short read for {}: got {copied}, expected {}",
                entry.rel_path, resp.len
            ));
        }
        if let Err(e) = out.flush().await {
            drop(out);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!("flush: {e}"));
        }
        drop(out);
        if let Err(e) = tokio::fs::rename(&tmp, &dst).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!("rename: {e}"));
        }
        downloaded_total += copied;
    }

    prune_old_inbox_batches(inbox_root);

    let mut out_paths = Vec::with_capacity(manifest.roots.len());
    for root in &manifest.roots {
        let Some(rel) = sanitize_rel_path(root) else {
            continue;
        };
        out_paths.push(batch_dir.join(rel));
    }
    eprintln!(
        "tb520fu-clipd: materialized {} item(s) ({} bytes) into {}",
        out_paths.len(),
        manifest.total_bytes,
        batch_dir.display()
    );
    Ok(out_paths)
}

async fn send_resp(writer: &mut OwnedWriteHalf, resp: &Resp) {
    let _ = write_json_line(writer, resp).await;
}

/// Dispatch one authenticated `Req`. Returns `true` if stream framing remains synchronized.
async fn dispatch_req<S: ClipboardSink>(
    req: Req,
    reader: &mut TokioBufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
    cfg: &Arc<Config>,
    state: &Arc<SharedState>,
    wl: &Arc<S>,
) -> bool {
    match req {
        Req::PushBlob { mime, digest, len } => {
            if len == 0 || len > MAX_BLOB_BYTES {
                send_resp(writer, &Resp::err("invalid blob size")).await;
                return false;
            }
            let mut bytes = vec![0u8; len as usize];
            if let Err(e) =
                tokio::time::timeout(Duration::from_secs(20), reader.read_exact(&mut bytes))
                    .await
                    .map_err(|_| "timeout".to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()))
            {
                send_resp(writer, &Resp::err(format!("read blob: {e}"))).await;
                return false;
            }
            {
                let mut last = state
                    .last_remote_digest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *last = Some(digest);
            }
            if mime.starts_with("image/") && !valid_remote_image_mime(&mime) {
                send_resp(writer, &Resp::err("unsupported image mime")).await;
                return false;
            }
            let payload = if valid_remote_image_mime(&mime) {
                eprintln!("tb520fu-clipd: <- remote image {mime} ({len} bytes)");
                RemoteClipboard::Image {
                    mime,
                    bytes: Arc::new(bytes),
                }
            } else {
                eprintln!("tb520fu-clipd: <- remote text ({len} bytes)");
                RemoteClipboard::Text {
                    bytes: Arc::new(bytes),
                }
            };
            wl.set_remote(payload);
            send_resp(writer, &Resp::ok(0)).await;
            true
        }
        Req::PushFiles { digest, manifest } => {
            if let Err(msg) = validate_incoming_manifest(&manifest) {
                send_resp(writer, &Resp::err(msg)).await;
                return true;
            }
            {
                let mut last = state
                    .last_remote_digest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *last = Some(digest);
            }
            eprintln!(
                "tb520fu-clipd: <- remote files manifest ({} roots, {} bytes, lazy)",
                manifest.roots.len(),
                manifest.total_bytes
            );
            let peer = cfg.peer;
            let auth_str = cfg.auth.clone();
            let inbox_root = cfg.inbox_root.clone();
            let rt = tokio::runtime::Handle::current();
            let materialize: MaterializeFn = Arc::new(move |m: &FileManifest| {
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::task::block_in_place(|| {
                        rt.block_on(materialize_manifest(peer, &auth_str, &inbox_root, m))
                    })
                } else {
                    rt.block_on(materialize_manifest(peer, &auth_str, &inbox_root, m))
                }
            });
            wl.set_remote(RemoteClipboard::Files {
                manifest: Arc::new(manifest),
                cached: Arc::new(Mutex::new(None)),
                materialize,
            });
            send_resp(writer, &Resp::ok(0)).await;
            true
        }
        Req::FetchFile { token, rel_path } => {
            let Some(real_path) = state.lookup_export(&token, &rel_path) else {
                send_resp(writer, &Resp::err("not found or expired")).await;
                return true;
            };
            let mut file = match tokio::fs::File::open(&real_path).await {
                Ok(f) => f,
                Err(e) => {
                    send_resp(writer, &Resp::err(format!("open: {e}"))).await;
                    return true;
                }
            };
            let len = match file.metadata().await {
                Ok(m) => m.len(),
                Err(e) => {
                    send_resp(writer, &Resp::err(format!("stat: {e}"))).await;
                    return true;
                }
            };
            send_resp(writer, &Resp::ok(len)).await;
            if tokio::io::copy(&mut file, writer).await.is_err() {
                return false;
            }
            writer.flush().await.is_ok()
        }
        Req::GetLayout => {
            let info = tokio::task::spawn_blocking(layout::local_layout)
                .await
                .unwrap_or_else(|_| layout::local_layout());
            send_resp(writer, &Resp::ok_layout(info)).await;
            true
        }
        Req::SetLayout {
            position,
            output_filter,
        } => {
            let res = tokio::task::spawn_blocking(move || {
                layout::apply_local_layout(&position, output_filter.as_deref())
            })
            .await
            .map_err(|e| format!("join: {e}"))
            .and_then(|r| r);
            match res {
                Ok(info) => {
                    eprintln!(
                        "tb520fu-clipd: applied layout pos={} output_filter='{}'",
                        info.position, info.output_filter
                    );
                    send_resp(writer, &Resp::ok_layout(info)).await;
                }
                Err(e) => {
                    send_resp(writer, &Resp::err(e)).await;
                }
            }
            true
        }
    }
}

async fn handle_conn<S: ClipboardSink>(
    stream: TokioTcpStream,
    peer_addr: SocketAddr,
    cfg: Arc<Config>,
    state: Arc<SharedState>,
    wl: Arc<S>,
) {
    if peer_addr.ip() != cfg.allow_ip {
        eprintln!("tb520fu-clipd: rejected connection from unauthorized IP {peer_addr}");
        return;
    }

    let session = match accept_authed(
        stream,
        peer_addr,
        cfg.auth.as_bytes(),
        cfg.accept_v1,
        cfg.handshake_timeout,
        Some(&cfg.v1_accepted_count),
    )
    .await
    {
        Ok(s) => s,
        Err(_) => return,
    };

    match session {
        AcceptedSession::V1Single {
            req,
            mut reader,
            mut writer,
        } => {
            let _ = dispatch_req(req, &mut reader, &mut writer, &cfg, &state, &wl).await;
        }
        AcceptedSession::V2 {
            mut reader,
            mut writer,
        } => loop {
            let line = match tokio::time::timeout(
                Duration::from_secs(5),
                read_bounded_line_opt(&mut reader, MAX_HEADER_BYTES),
            )
            .await
            {
                Ok(Ok(Some(l))) => l,
                Ok(Ok(None)) | Err(_) => break,
                Ok(Err(e)) => {
                    send_resp(&mut writer, &Resp::err(e)).await;
                    break;
                }
            };
            let req: Req = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    send_resp(&mut writer, &Resp::err(format!("bad json: {e}"))).await;
                    break;
                }
            };
            if !dispatch_req(req, &mut reader, &mut writer, &cfg, &state, &wl).await {
                break;
            }
        },
    }
}

async fn push_local_event(cfg: Arc<Config>, state: Arc<SharedState>, ev: LocalClipboardEvent) {
    // 1. Check if this is a local file copy (`text/uri-list` or `x-special/gnome-copied-files`)
    if ev.mime == "text/uri-list" || ev.mime == "x-special/gnome-copied-files" {
        let paths = parse_uri_list(&ev.bytes);
        if paths.is_empty() {
            return;
        }
        // Check if this is just a re-offer of our own materialized inbox files.
        let all_from_inbox = paths.iter().all(|p| p.starts_with(&cfg.inbox_root));
        if all_from_inbox {
            return;
        }
        let token = state.next_token();
        let Some((manifest, export_map)) = build_file_manifest(&paths, token.clone()) else {
            return;
        };
        let digest = manifest_digest(&manifest);
        {
            let last = state
                .last_remote_digest
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(digest.as_str()) {
                return;
            }
        }
        state.register_export(token, export_map);
        let req = Req::PushFiles {
            digest,
            manifest: manifest.clone(),
        };
        if let Ok(mut conn) =
            AuthedConn::connect(cfg.peer, cfg.auth.as_bytes(), Duration::from_millis(1200)).await
        {
            if conn.rpc(&req, Duration::from_secs(5)).await.is_ok_and(|r| r.ok) {
                eprintln!(
                    "tb520fu-clipd: -> pushed files manifest ({} roots, {} bytes)",
                    manifest.roots.len(),
                    manifest.total_bytes
                );
            }
        }
        return;
    }

    // 2. Otherwise it is text or image
    let norm_mime = if ev.mime.starts_with("image/") {
        ev.mime.clone()
    } else {
        "text/plain;charset=utf-8".to_string()
    };
    let digest = blob_digest(&norm_mime, &ev.bytes);
    {
        let last = state
            .last_remote_digest
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.as_deref() == Some(digest.as_str()) {
            return;
        }
    }
    let req = Req::PushBlob {
        mime: norm_mime.clone(),
        digest,
        len: ev.bytes.len() as u64,
    };
    if let Ok(mut conn) =
        AuthedConn::connect(cfg.peer, cfg.auth.as_bytes(), Duration::from_millis(1200)).await
    {
        if conn
            .send_req_with_body(&req, &ev.bytes, Duration::from_secs(20))
            .await
            .is_ok_and(|r| r.ok)
        {
            eprintln!(
                "tb520fu-clipd: -> pushed {norm_mime} ({} bytes)",
                ev.bytes.len()
            );
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("layout") {
        std::process::exit(layout::run_layout_cli(&raw_args[1..]).await);
    }
    let cfg = match parse_args() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("tb520fu-clipd: {e}");
            std::process::exit(2);
        }
    };
    let state = Arc::new(SharedState::new());
    let (local_tx, mut local_rx) = tokio::sync::mpsc::unbounded_channel::<LocalClipboardEvent>();
    let wl = match spawn_wayland(local_tx) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            eprintln!("tb520fu-clipd: {e}");
            std::process::exit(1);
        }
    };

    let listener = match TcpListener::bind(cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tb520fu-clipd: bind {}: {e}", cfg.listen);
            std::process::exit(1);
        }
    };
    eprintln!(
        "tb520fu-clipd: listening on {} (allow {}), peer {}{}",
        cfg.listen,
        cfg.allow_ip,
        cfg.peer,
        if cfg.accept_v1 {
            " [--accept-v1 enabled]"
        } else {
            ""
        }
    );
    if cfg.accept_v1 {
        eprintln!(
            "tb520fu-clipd: warning: --accept-v1 is active; drop this flag once both peers run v2"
        );
    }

    let cfg_push = cfg.clone();
    let state_push = state.clone();
    tokio::spawn(async move {
        while let Some(ev) = local_rx.recv().await {
            let c = cfg_push.clone();
            let s = state_push.clone();
            tokio::spawn(async move {
                push_local_event(c, s, ev).await;
            });
        }
    });

    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((stream, peer_addr)) => {
                        let c = cfg.clone();
                        let s = state.clone();
                        let w = wl.clone();
                        tokio::spawn(async move {
                            handle_conn(stream, peer_addr, c, s, w).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("tb520fu-clipd: accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
        }
    }
}


#[cfg(test)]
mod g32_fix01_main_tests {
    use super::*;
    use crate::auth::{server_handshake_v2, write_json_line};
    use crate::proto::FileEntry;
    #[tokio::test]
    async fn interrupted_fetch_cleans_temp_file_and_oversized_manifest_rejected() {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let inbox = std::env::temp_dir().join(format!("clipd-fix01-inbox-{ns}"));
        fs::create_dir_all(&inbox).unwrap();
        let key = "0123456789abcdef-fix01-secret";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key_srv = key.to_string();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (r, mut w) = sock.into_split();
            let mut br = TokioBufReader::new(r);
            server_handshake_v2(&mut br, &mut w, key_srv.as_bytes(), Duration::from_secs(1)).await.unwrap();
            let _ = auth::read_bounded_line(&mut br, MAX_HEADER_BYTES).await.unwrap();
            write_json_line(&mut w, &Resp::ok(1024)).await.unwrap();
            let _ = w.write_all(b"0123456789").await;
            drop(w);
        });
        let m = FileManifest {
            token: "b1".into(),
            roots: vec!["archive.tar.gz".into()],
            entries: vec![FileEntry { rel_path: "archive.tar.gz".into(), size: 1024, is_dir: false }],
            total_bytes: 1024,
        };
        let err = materialize_manifest(addr, key, &inbox, &m).await.unwrap_err();
        assert!(err.contains("short read") || err.contains("stream file"), "got: {err}");
        let leftover: Vec<_> = fs::read_dir(inbox.join("b1")).unwrap().collect();
        assert!(leftover.is_empty(), "temp .part file leaked: {leftover:?}");
        let huge = FileManifest {
            token: "b2".into(),
            roots: vec!["x".into()],
            entries: vec![FileEntry { rel_path: "x".into(), size: proto::MAX_MANIFEST_TOTAL_BYTES + 1, is_dir: false }],
            total_bytes: proto::MAX_MANIFEST_TOTAL_BYTES + 1,
        };
        assert!(validate_incoming_manifest(&huge).is_err());
        assert!(!valid_remote_image_mime("image/svg+xml
malicious"));
        let _ = fs::remove_dir_all(inbox);
    }
}
#[cfg(test)]
mod tests {

    use super::*;
    use std::sync::atomic::Ordering;

    use serde::de::DeserializeOwned;

    use crate::auth::{
        compute_c2s_mac, decode_hex_32, encode_hex, read_bounded_line, write_json_line, ClientAuth,
        ServerAuthResp, ServerHello, HELLO_NAME, MAX_HANDSHAKE_BYTES, PROTO_V2,
    };
    use crate::proto::percent_encode_file_uri;

    const TEST_KEY: &str = "fake-test-secret-0123456789abcdef";
    const WRONG_KEY: &str = "wrong-test-secret-fedcba9876543210";

    #[derive(Default)]
    struct MockSink {
        items: Mutex<Vec<RemoteClipboard>>,
    }

    impl ClipboardSink for MockSink {
        fn set_remote(&self, payload: RemoteClipboard) {
            self.items
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(payload);
        }
    }

    struct TestNode {
        addr: SocketAddr,
        cfg: Arc<Config>,
        state: Arc<SharedState>,
        sink: Arc<MockSink>,
        shutdown_tx: tokio::sync::oneshot::Sender<()>,
    }

    impl TestNode {
        async fn spawn(
            key: &str,
            accept_v1: bool,
            handshake_timeout: Duration,
            peer_override: Option<SocketAddr>,
            inbox_root: PathBuf,
        ) -> Self {
            Self::spawn_with_allow_ip(
                key,
                accept_v1,
                handshake_timeout,
                peer_override,
                "127.0.0.1".parse().unwrap(),
                inbox_root,
            )
            .await
        }

        async fn spawn_with_allow_ip(
            key: &str,
            accept_v1: bool,
            handshake_timeout: Duration,
            peer_override: Option<SocketAddr>,
            allow_ip: IpAddr,
            inbox_root: PathBuf,
        ) -> Self {
            fs::create_dir_all(&inbox_root).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cfg = Arc::new(Config {
                listen: addr,
                peer: peer_override.unwrap_or(addr),
                allow_ip,
                auth: key.to_string(),
                accept_v1,
                handshake_timeout,
                inbox_root,
                v1_accepted_count: AtomicUsize::new(0),
            });
            let state = Arc::new(SharedState::new());
            let sink = Arc::new(MockSink::default());
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let (c, s, w) = (cfg.clone(), state.clone(), sink.clone());
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        res = listener.accept() => {
                            let Ok((stream, peer_addr)) = res else { break };
                            let (c2, s2, w2) = (c.clone(), s.clone(), w.clone());
                            tokio::spawn(async move { handle_conn(stream, peer_addr, c2, s2, w2).await });
                        }
                        _ = &mut shutdown_rx => break,
                    }
                }
            });
            Self { addr, cfg, state, sink, shutdown_tx }
        }

        fn stop(self) {
            let _ = self.shutdown_tx.send(());
        }
    }

    async fn raw_connect(addr: SocketAddr) -> (TokioBufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (r, w) = TokioTcpStream::connect(addr).await.unwrap().into_split();
        (TokioBufReader::new(r), w)
    }

    async fn recv_json<T: DeserializeOwned>(reader: &mut TokioBufReader<OwnedReadHalf>) -> T {
        let line = read_bounded_line(reader, MAX_HEADER_BYTES).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn assert_eof(reader: &mut TokioBufReader<OwnedReadHalf>) {
        assert!(read_bounded_line_opt(reader, MAX_HEADER_BYTES).await.unwrap().is_none());
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tb520fu-clipd-g2-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cli_args_parse_accept_v1_flag() {
        let dir = temp_test_dir("args");
        let tok = dir.join("link.token");
        fs::write(&tok, format!("{TEST_KEY}\n")).unwrap();

        let base = ["--peer", "10.52.0.2:4243", "--token-file", tok.to_str().unwrap()];
        let cfg_default = parse_args_from(base.into_iter().map(String::from)).unwrap();
        assert!(!cfg_default.accept_v1);
        assert_eq!(cfg_default.handshake_timeout, Duration::from_secs(3));

        let with_v1 = base.into_iter().chain(["--accept-v1"]).map(String::from);
        assert!(parse_args_from(with_v1).unwrap().accept_v1);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn e2e_v2_valid_key_push_blob_files_fetch_and_layout() {
        let dir = temp_test_dir("e2e-ok");
        let (inbox_a, inbox_b, src_dir) = (dir.join("a"), dir.join("b"), dir.join("src"));
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        let (f1, f2) = (src_dir.join("笔记.txt"), src_dir.join("sub/data.bin"));
        fs::write(&f1, "并肩互联挑战应答测试内容\n").unwrap();
        fs::write(&f2, vec![0x5a_u8; 8192]).unwrap();

        let node_a = TestNode::spawn(TEST_KEY, false, HANDSHAKE_TIMEOUT, None, inbox_a.clone()).await;
        let node_b = TestNode::spawn(TEST_KEY, false, HANDSHAKE_TIMEOUT, Some(node_a.addr), inbox_b.clone()).await;
        let node_a_to_b = Arc::new(Config {
            listen: node_a.addr,
            peer: node_b.addr,
            allow_ip: "127.0.0.1".parse().unwrap(),
            auth: TEST_KEY.to_string(),
            accept_v1: false,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            inbox_root: inbox_a.clone(),
            v1_accepted_count: AtomicUsize::new(0),
        });

        push_local_event(
            node_a_to_b.clone(),
            node_a.state.clone(),
            LocalClipboardEvent { mime: "text/plain;charset=utf-8".into(), bytes: b"hello v2 clipboard".to_vec() },
        )
        .await;
        push_local_event(
            node_a_to_b.clone(),
            node_a.state.clone(),
            LocalClipboardEvent { mime: "image/png".into(), bytes: vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4] },
        )
        .await;
        let uri_list = format!("{}\r\n{}\r\n", percent_encode_file_uri(&f1), percent_encode_file_uri(&src_dir.join("sub")));
        push_local_event(
            node_a_to_b,
            node_a.state.clone(),
            LocalClipboardEvent { mime: "text/uri-list".into(), bytes: uri_list.into_bytes() },
        )
        .await;

        let items = node_b.sink.items.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], RemoteClipboard::Text { bytes } if bytes.as_slice() == b"hello v2 clipboard"));
        assert!(matches!(&items[1], RemoteClipboard::Image { mime, bytes } if mime == "image/png" && bytes.len() == 8));
        match &items[2] {
            RemoteClipboard::Files { manifest, materialize, .. } => {
                let (m, mat) = (manifest.clone(), materialize.clone());
                let paths = std::thread::spawn(move || mat(&m)).join().unwrap().unwrap();
                assert_eq!(paths.len(), 2);
                assert_eq!(fs::read_to_string(inbox_b.join(&manifest.token).join("笔记.txt")).unwrap(), "并肩互联挑战应答测试内容\n");
                assert_eq!(fs::read(inbox_b.join(&manifest.token).join("sub/data.bin")).unwrap(), vec![0x5a_u8; 8192]);
            }
            _ => panic!("expected RemoteClipboard::Files"),
        }

        let layout_resp = layout::rpc_peer(node_b.addr, TEST_KEY, &Req::GetLayout).await.unwrap();
        assert!(layout_resp.ok && layout_resp.layout.is_some());
        let bad_pos = layout::rpc_peer(
            node_b.addr,
            TEST_KEY,
            &Req::SetLayout { position: "diagonal".into(), output_filter: None },
        )
        .await
        .unwrap();
        assert!(!bad_pos.ok && bad_pos.error.as_deref().is_some_and(|e| e.contains("invalid position")));

        node_a.stop();
        node_b.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn v2_wrong_key_rejected_with_err_and_closed() {
        let dir = temp_test_dir("wrong-key");
        let node = TestNode::spawn(TEST_KEY, false, HANDSHAKE_TIMEOUT, None, dir.clone()).await;

        let err = layout::rpc_peer(node.addr, WRONG_KEY, &Req::GetLayout).await.unwrap_err();
        assert!(err.contains("handshake rejected: unauthorized"), "unexpected: {err}");

        let (mut reader, mut w) = raw_connect(node.addr).await;
        let hello: ServerHello = recv_json(&mut reader).await;
        let s_nonce = decode_hex_32(&hello.nonce).unwrap();
        let c_nonce = [0x22_u8; 32];
        let bad_mac = compute_c2s_mac(WRONG_KEY.as_bytes(), &s_nonce, &c_nonce);
        write_json_line(&mut w, &ClientAuth { auth2: encode_hex(&bad_mac), nonce: encode_hex(&c_nonce) }).await.unwrap();

        let reply: ServerAuthResp = recv_json(&mut reader).await;
        assert!(!reply.ok && reply.err.as_deref() == Some("unauthorized"));
        assert_eof(&mut reader).await;

        node.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn v2_bad_server_proof_causes_client_to_disconnect_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_addr = listener.local_addr().unwrap();
        let (leaked_tx, leaked_rx) = tokio::sync::oneshot::channel::<usize>();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut reader = TokioBufReader::new(r);
            write_json_line(&mut w, &ServerHello { hello: HELLO_NAME.into(), v: PROTO_V2, nonce: encode_hex(&[0xaa; 32]) }).await.unwrap();
            let _ = read_bounded_line(&mut reader, MAX_HANDSHAKE_BYTES).await.unwrap();
            write_json_line(&mut w, &ServerAuthResp::ok(encode_hex(&[0xff; 32]))).await.unwrap();
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf).await;
            let _ = leaked_tx.send(buf.len());
        });

        let err = layout::rpc_peer(fake_addr, TEST_KEY, &Req::GetLayout).await.unwrap_err();
        assert!(err.contains("invalid server proof"), "unexpected: {err}");
        assert_eq!(leaked_rx.await.unwrap(), 0, "client leaked request bytes after bad proof");
    }

    #[tokio::test]
    async fn v2_replay_auth2_on_new_connection_rejected() {
        let dir = temp_test_dir("replay");
        let node = TestNode::spawn(TEST_KEY, false, HANDSHAKE_TIMEOUT, None, dir.clone()).await;

        let (nonce1, captured_auth) = {
            let (mut r1, mut w1) = raw_connect(node.addr).await;
            let h1: ServerHello = recv_json(&mut r1).await;
            let c_nonce = [0x77_u8; 32];
            let mac1 = compute_c2s_mac(TEST_KEY.as_bytes(), &decode_hex_32(&h1.nonce).unwrap(), &c_nonce);
            let auth_msg = ClientAuth { auth2: encode_hex(&mac1), nonce: encode_hex(&c_nonce) };
            write_json_line(&mut w1, &auth_msg).await.unwrap();
            let resp1: ServerAuthResp = recv_json(&mut r1).await;
            assert!(resp1.ok);
            (h1.nonce, auth_msg)
        };

        let (mut r2, mut w2) = raw_connect(node.addr).await;
        let h2: ServerHello = recv_json(&mut r2).await;
        assert_ne!(h2.nonce, nonce1);
        write_json_line(&mut w2, &captured_auth).await.unwrap();
        let resp2: ServerAuthResp = recv_json(&mut r2).await;
        assert!(!resp2.ok && resp2.err.as_deref() == Some("unauthorized"));
        assert_eof(&mut r2).await;

        node.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn v2_handshake_timeout_and_oversized_line_rejected_both_sides() {
        let dir = temp_test_dir("bounds");
        assert_eq!(HANDSHAKE_TIMEOUT, Duration::from_secs(3));
        let node = TestNode::spawn(TEST_KEY, false, Duration::from_millis(250), None, dir.clone()).await;

        // 1. Server-side handshake timeout when client stalls after reading hello.
        let (mut r, _w) = raw_connect(node.addr).await;
        let _: ServerHello = recv_json(&mut r).await;
        let resp: ServerAuthResp = tokio::time::timeout(Duration::from_secs(2), recv_json(&mut r)).await.unwrap();
        assert!(!resp.ok && resp.err.as_deref() == Some("handshake timeout"));
        assert_eof(&mut r).await;

        // 2. Server-side oversized handshake line (> MAX_HANDSHAKE_BYTES without '\n').
        let (mut r, mut w) = raw_connect(node.addr).await;
        let _: ServerHello = recv_json(&mut r).await;
        let _ = w.write_all(&vec![b'x'; MAX_HANDSHAKE_BYTES + 2048]).await;
        let _ = w.flush().await;
        let resp: ServerAuthResp = recv_json(&mut r).await;
        assert!(!resp.ok && resp.err.as_deref() == Some("handshake line too large"));
        assert_eof(&mut r).await;

        // 3. Malformed empty client nonce rejected.
        let (mut r, mut w) = raw_connect(node.addr).await;
        let _: ServerHello = recv_json(&mut r).await;
        write_json_line(&mut w, &ClientAuth { auth2: "0".repeat(64), nonce: String::new() }).await.unwrap();
        let resp: ServerAuthResp = recv_json(&mut r).await;
        assert!(!resp.ok && resp.err.as_deref() == Some("invalid client nonce"));

        // 4. Client-side handshake timeout & oversized ServerHello rejection.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_conn, _) = silent.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let c_err = AuthedConn::connect_with_handshake_timeout(
            silent_addr,
            TEST_KEY.as_bytes(),
            Duration::from_secs(1),
            Duration::from_millis(200),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(c_err, "handshake timeout");
        hold.abort();

        let huge_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let huge_addr = huge_srv.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = huge_srv.accept().await.unwrap();
            let _ = s.write_all(&vec![b'y'; MAX_HANDSHAKE_BYTES + 1024]).await;
        });
        let c_huge = AuthedConn::connect(huge_addr, TEST_KEY.as_bytes(), Duration::from_secs(1)).await.err().unwrap();
        assert!(c_huge.contains("header too large"), "unexpected: {c_huge}");

        node.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unauthorized_ip_rejected_before_sending_hello() {
        let dir = temp_test_dir("allow-ip");
        let node = TestNode::spawn_with_allow_ip(
            TEST_KEY,
            false,
            HANDSHAKE_TIMEOUT,
            None,
            "10.52.0.2".parse().unwrap(),
            dir.clone(),
        )
        .await;
        let (mut r, _w) = raw_connect(node.addr).await;
        assert_eof(&mut r).await;
        node.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn v1_rejected_by_default_and_accepted_with_accept_v1_plus_v2_coexistence() {
        let dir = temp_test_dir("v1-compat");

        async fn legacy_v1_get_layout(addr: SocketAddr, token: &str) -> Resp {
            let (mut r, mut w) = raw_connect(addr).await;
            let v1_line = format!(r#"{{"cmd":"get_layout","auth":"{token}"}}"#) + "\n";
            w.write_all(v1_line.as_bytes()).await.unwrap();
            w.flush().await.unwrap();
            recv_json(&mut r).await
        }

        // Default server (`accept_v1 = false`) sends ServerHello and rejects preemptive v1 request.
        let strict_node = TestNode::spawn(TEST_KEY, false, HANDSHAKE_TIMEOUT, None, dir.join("strict")).await;
        {
            let (mut r, mut w) = raw_connect(strict_node.addr).await;
            let v1_line = format!(r#"{{"cmd":"get_layout","auth":"{TEST_KEY}"}}"#) + "\n";
            w.write_all(v1_line.as_bytes()).await.unwrap();
            w.flush().await.unwrap();
            let _: ServerHello = recv_json(&mut r).await;
            let err_resp: ServerAuthResp = recv_json(&mut r).await;
            assert!(!err_resp.ok && err_resp.err.as_deref() == Some("invalid handshake message"));
            assert_eof(&mut r).await;
            assert_eq!(strict_node.cfg.v1_accepted_count.load(Ordering::Relaxed), 0);
        }
        strict_node.stop();

        // `--accept-v1` server accepts valid v1 without sending ServerHello, rejects bad/missing v1 auth,
        // and still completes v2 mutual handshake when a v2 client connects.
        let compat_node = TestNode::spawn(TEST_KEY, true, HANDSHAKE_TIMEOUT, None, dir.join("compat")).await;

        let v1_ok = legacy_v1_get_layout(compat_node.addr, TEST_KEY).await;
        assert!(v1_ok.ok && v1_ok.layout.is_some());
        assert_eq!(compat_node.cfg.v1_accepted_count.load(Ordering::Relaxed), 1);

        {
            let (mut r, mut w) = raw_connect(compat_node.addr).await;
            let body = b"legacy v1 text payload";
            let digest = blob_digest("text/plain;charset=utf-8", body);
            let hdr = format!(
                r#"{{"cmd":"push_blob","auth":"{TEST_KEY}","mime":"text/plain;charset=utf-8","digest":"{digest}","len":{}}}"#,
                body.len()
            ) + "\n";
            w.write_all(hdr.as_bytes()).await.unwrap();
            w.write_all(body).await.unwrap();
            w.flush().await.unwrap();
            let resp: Resp = recv_json(&mut r).await;
            assert!(resp.ok);
            assert_eq!(compat_node.cfg.v1_accepted_count.load(Ordering::Relaxed), 2);
        }

        let bad_v1 = legacy_v1_get_layout(compat_node.addr, WRONG_KEY).await;
        assert!(!bad_v1.ok && bad_v1.error.as_deref() == Some("unauthorized"));

        {
            let (mut r, mut w) = raw_connect(compat_node.addr).await;
            w.write_all(b"{\"cmd\":\"get_layout\"}\n").await.unwrap();
            w.flush().await.unwrap();
            let resp: Resp = recv_json(&mut r).await;
            assert!(!resp.ok);
        }
        assert_eq!(compat_node.cfg.v1_accepted_count.load(Ordering::Relaxed), 2);

        let v2_ok = layout::rpc_peer(compat_node.addr, TEST_KEY, &Req::GetLayout).await.unwrap();
        assert!(v2_ok.ok && v2_ok.layout.is_some());
        assert_eq!(compat_node.cfg.v1_accepted_count.load(Ordering::Relaxed), 2);

        compat_node.stop();
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod g32_main_dataplane_tests {
    use super::*;
    use crate::auth::{read_bounded_line, AuthedConn};
    use crate::proto::{percent_encode_file_uri, FileEntry};
    const KEY: &str = "fake-g32-secret-0123456789abcdef";
    fn mk_dir(tag: &str) -> PathBuf {
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("tb520fu-clipd-g32-{tag}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }
    async fn spawn_srv(inbox: PathBuf) -> (SocketAddr, Arc<Config>, Arc<SharedState>, tokio::sync::oneshot::Sender<()>) {
        #[derive(Default)]
        struct NoopSink;
        impl ClipboardSink for NoopSink {
            fn set_remote(&self, _: RemoteClipboard) {}
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(Config { listen: addr, peer: addr, allow_ip: "127.0.0.1".parse().unwrap(), auth: KEY.into(), accept_v1: false, handshake_timeout: HANDSHAKE_TIMEOUT, inbox_root: inbox, v1_accepted_count: AtomicUsize::new(0) });
        let st = Arc::new(SharedState::new());
        let sink = Arc::new(NoopSink);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let (c, s, w) = (cfg.clone(), st.clone(), sink);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Ok((sock, peer)) = listener.accept() => {
                        let (c2, s2, w2) = (c.clone(), s.clone(), w.clone());
                        tokio::spawn(async move { handle_conn(sock, peer, c2, s2, w2).await });
                    }
                    _ = &mut rx => break,
                }
            }
        });
        (addr, cfg, st, tx)
    }
    #[test]
    fn shared_state_export_fifo_eviction_and_inbox_pruning() {
        let st = SharedState::new();
        for idx in 0..(MAX_EXPORTS + 2) {
            let mut m = HashMap::new();
            m.insert("f.txt".into(), PathBuf::from(format!("/tmp/{idx}")));
            st.register_export(format!("tok-{idx}"), m);
        }
        assert!(st.lookup_export("tok-0", "f.txt").is_none());
        assert!(st.lookup_export("tok-1", "f.txt").is_none());
        assert_eq!(st.lookup_export("tok-5", "f.txt"), Some(PathBuf::from("/tmp/5")));
        let inbox = mk_dir("prune");
        for idx in 0..(MAX_INBOX_BATCHES + 3) {
            let sub = inbox.join(format!("batch-{idx}"));
            fs::create_dir_all(&sub).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        prune_old_inbox_batches(&inbox);
        let remaining = fs::read_dir(&inbox).unwrap().count();
        assert_eq!(remaining, MAX_INBOX_BATCHES);
        let _ = fs::remove_dir_all(inbox);
    }
    #[test]
    fn cli_args_reject_short_token_missing_peer_and_unknown_flag() {
        let dir = mk_dir("cli");
        let short_tok = dir.join("short.tok");
        fs::write(&short_tok, "too-short\n").unwrap();
        let err = parse_args_from(
            ["--peer", "127.0.0.1:4243", "--token-file", short_tok.to_str().unwrap()]
                .into_iter()
                .map(String::from),
        )
        .err()
        .unwrap();
        assert!(err.contains("at least 16"));
        assert!(parse_args_from(["--bogus"].into_iter().map(String::from)).is_err());
        assert!(parse_args_from(std::iter::empty()).is_err());
        let _ = fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn v2_rejects_zero_and_oversized_push_blob_and_truncated_stream() {
        let dir = mk_dir("blob-bounds");
        let (addr, _cfg, _st, stop) = spawn_srv(dir.clone()).await;
        let mut c1 = AuthedConn::connect(addr, KEY.as_bytes(), Duration::from_secs(1)).await.unwrap();
        let r_zero = c1
            .rpc(
                &Req::PushBlob {
                    mime: "text/plain".into(),
                    digest: "d0".into(),
                    len: 0,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(!r_zero.ok);
        let mut c2 = AuthedConn::connect(addr, KEY.as_bytes(), Duration::from_secs(1)).await.unwrap();
        let r_huge = c2
            .rpc(
                &Req::PushBlob {
                    mime: "image/png".into(),
                    digest: "dh".into(),
                    len: MAX_BLOB_BYTES + 1,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(!r_huge.ok);
        let mut c3 = AuthedConn::connect(addr, KEY.as_bytes(), Duration::from_secs(1)).await.unwrap();
        c3.send_req(&Req::PushBlob { mime: "text/plain".into(), digest: "dt".into(), len: 64 }).await.unwrap();
        c3.writer.write_all(b"12345").await.unwrap();
        c3.writer.shutdown().await.unwrap();
        let line = read_bounded_line(&mut c3.reader, MAX_HEADER_BYTES).await.unwrap();
        let resp: Resp = serde_json::from_str(&line).unwrap();
        assert!(!resp.ok);
        let _ = stop.send(());
        let _ = fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn fetch_file_rejects_unknown_token_and_traversal_manifest_token() {
        let dir = mk_dir("fetch-miss");
        let (addr, _cfg, _st, stop) = spawn_srv(dir.clone()).await;
        let mut c = AuthedConn::connect(addr, KEY.as_bytes(), Duration::from_secs(1)).await.unwrap();
        let miss = c
            .rpc(
                &Req::FetchFile {
                    token: "expired-tok".into(),
                    rel_path: "a.txt".into(),
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert!(!miss.ok);
        let bad_manifest = FileManifest { token: "../escape".into(), roots: vec!["a.txt".into()], entries: vec![FileEntry { rel_path: "a.txt".into(), size: 1, is_dir: false }], total_bytes: 1 };
        let err = materialize_manifest(addr, KEY, &dir, &bad_manifest).await.unwrap_err();
        assert!(err.contains("invalid batch token"), "got: {err}");
        let bad_entry = FileManifest { token: "safe-tok".into(), roots: vec!["a.txt".into()], entries: vec![FileEntry { rel_path: "../outside.txt".into(), size: 1, is_dir: false }], total_bytes: 1 };
        let err2 = materialize_manifest(addr, KEY, &dir, &bad_entry).await.unwrap_err();
        assert!(err2.contains("unsafe rel_path"), "got: {err2}");
        let _ = stop.send(());
        let _ = fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn push_local_event_ignores_own_inbox_files_and_duplicate_remote_digest() {
        let dir = mk_dir("loop-guard");
        let inbox_file = dir.join("batch-1/doc.txt");
        fs::create_dir_all(inbox_file.parent().unwrap()).unwrap();
        fs::write(&inbox_file, b"from-inbox").unwrap();
        let cfg = Arc::new(Config { listen: "127.0.0.1:0".parse().unwrap(), peer: "127.0.0.1:9".parse().unwrap(), allow_ip: "127.0.0.1".parse().unwrap(), auth: KEY.into(), accept_v1: false, handshake_timeout: Duration::from_millis(100), inbox_root: dir.clone(), v1_accepted_count: AtomicUsize::new(0) });
        let st = Arc::new(SharedState::new());
        let uri = format!("{}\r\n", percent_encode_file_uri(&inbox_file));
        push_local_event(cfg.clone(), st.clone(), LocalClipboardEvent { mime: "text/uri-list".into(), bytes: uri.into_bytes() }).await;
        assert!(st.exports.lock().unwrap().is_empty());
        let body = b"echoed text";
        let d = blob_digest("text/plain;charset=utf-8", body);
        *st.last_remote_digest.lock().unwrap() = Some(d);
        push_local_event(cfg, st, LocalClipboardEvent { mime: "text/plain".into(), bytes: body.to_vec() }).await;
        let _ = fs::remove_dir_all(dir);
    }
}
