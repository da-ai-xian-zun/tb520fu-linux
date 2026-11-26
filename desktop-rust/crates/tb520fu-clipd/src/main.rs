// SPDX-License-Identifier: MIT
//! `tb520fu-clipd`: lightweight Wayland (`ext-data-control-v1`) clipboard & lazy file
//! copy/paste daemon over the TB520FU USB NCM side-by-side link (`10.52.0.1 <-> 10.52.0.2`).
//!
//! - Text (`text/plain;charset=utf-8`) and images (`image/png`, `image/jpeg`) sync immediately.
//! - Copied files (`text/uri-list`) send only a lightweight manifest; file bytes are pulled
//!   lazily over TCP at full USB speed ONLY when the user actually pastes on the other machine.

mod layout;
mod proto;
mod wl;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::{TcpListener, TcpStream as TokioTcpStream};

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
    inbox_root: PathBuf,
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

fn parse_args() -> Result<Config, String> {
    let mut listen = "0.0.0.0:4243".to_string();
    let mut peer: Option<String> = None;
    let mut allow_ip: Option<String> = None;
    let mut token_file: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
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
            "-h" | "--help" => {
                eprintln!(
                    "Usage: tb520fu-clipd --peer IP:PORT [--allow-ip IP] [--listen ADDR:PORT] [--token-file PATH]"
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

    let uid = unsafe { libc::geteuid() };
    let inbox_root = PathBuf::from(format!("/tmp/{INBOX_DIR_PREFIX}-{uid}"));
    fs::create_dir_all(&inbox_root).map_err(|e| format!("mkdir inbox: {e}"))?;
    let _ = fs::set_permissions(&inbox_root, fs::Permissions::from_mode(0o700));

    Ok(Config {
        listen: listen_addr,
        peer: peer_addr,
        allow_ip: allow,
        auth,
        inbox_root,
    })
}

fn auth_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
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

/// Blocking lazy downloader invoked from a Wayland `Send` worker thread ONLY when the user
/// pastes a remote file manifest.
fn materialize_manifest_blocking(
    peer: SocketAddr,
    auth: &str,
    inbox_root: &Path,
    manifest: &FileManifest,
) -> Result<Vec<PathBuf>, String> {
    if sanitize_rel_path(&manifest.token).is_none() {
        return Err("invalid batch token".into());
    }
    let batch_dir = inbox_root.join(&manifest.token);
    fs::create_dir_all(&batch_dir).map_err(|e| format!("create batch dir: {e}"))?;
    let _ = fs::set_permissions(&batch_dir, fs::Permissions::from_mode(0o700));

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

        let mut stream = TcpStream::connect_timeout(&peer, Duration::from_secs(3))
            .map_err(|e| format!("connect {peer}: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

        let req = Req::FetchFile {
            auth: auth.to_string(),
            token: manifest.token.clone(),
            rel_path: entry.rel_path.clone(),
        };
        let mut hdr = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        hdr.push('\n');
        stream
            .write_all(hdr.as_bytes())
            .map_err(|e| format!("write fetch req: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader
            .read_line(&mut resp_line)
            .map_err(|e| format!("read fetch resp: {e}"))?;
        let resp: Resp =
            serde_json::from_str(&resp_line).map_err(|e| format!("parse fetch resp: {e}"))?;
        if !resp.ok {
            return Err(resp.error.unwrap_or_else(|| "fetch rejected".into()));
        }

        let tmp = dst.with_extension("part");
        let mut out = fs::File::create(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        let mut limited = reader.take(resp.len);
        let copied =
            std::io::copy(&mut limited, &mut out).map_err(|e| format!("stream file: {e}"))?;
        if copied != resp.len {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "short read for {}: got {copied}, expected {}",
                entry.rel_path, resp.len
            ));
        }
        out.flush().map_err(|e| format!("flush: {e}"))?;
        drop(out);
        fs::rename(&tmp, &dst).map_err(|e| format!("rename: {e}"))?;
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

async fn read_bounded_header(
    reader: &mut TokioBufReader<&mut TokioTcpStream>,
) -> Result<String, String> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let avail = reader
            .fill_buf()
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if avail.is_empty() {
            return Err("unexpected EOF".into());
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_HEADER_BYTES {
                return Err("header too large".into());
            }
            buf.extend_from_slice(&avail[..pos]);
            reader.consume(pos + 1);
            return String::from_utf8(buf).map_err(|e| format!("header utf8: {e}"));
        }
        if buf.len() + avail.len() > MAX_HEADER_BYTES {
            return Err("header too large".into());
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
}

async fn send_resp(stream: &mut TokioTcpStream, resp: &Resp) {
    if let Ok(mut s) = serde_json::to_string(resp) {
        s.push('\n');
        let _ = stream.write_all(s.as_bytes()).await;
    }
}

async fn handle_conn(
    mut stream: TokioTcpStream,
    peer_addr: SocketAddr,
    cfg: Arc<Config>,
    state: Arc<SharedState>,
    wl: WlHandle,
) {
    if peer_addr.ip() != cfg.allow_ip {
        eprintln!("tb520fu-clipd: rejected connection from unauthorized IP {peer_addr}");
        return;
    }

    let req: Req = {
        let mut reader = TokioBufReader::new(&mut stream);
        let line = match tokio::time::timeout(Duration::from_secs(5), read_bounded_header(&mut reader)).await {
            Ok(Ok(l)) => l,
            _ => return,
        };
        let req: Req = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                drop(reader);
                send_resp(&mut stream, &Resp::err(format!("bad json: {e}"))).await;
                return;
            }
        };

        // Read trailing blob bytes while we still hold the buffered reader so any
        // already-buffered body bytes are not lost.
        match req {
            Req::PushBlob {
                auth,
                mime,
                digest,
                len,
            } => {
                if !auth_eq(&auth, &cfg.auth) {
                    drop(reader);
                    send_resp(&mut stream, &Resp::err("unauthorized")).await;
                    return;
                }
                if len == 0 || len > MAX_BLOB_BYTES {
                    drop(reader);
                    send_resp(&mut stream, &Resp::err("invalid blob size")).await;
                    return;
                }
                let mut bytes = vec![0u8; len as usize];
                if let Err(e) =
                    tokio::time::timeout(Duration::from_secs(20), reader.read_exact(&mut bytes))
                        .await
                        .map_err(|_| "timeout".to_string())
                        .and_then(|r| r.map_err(|e| e.to_string()))
                {
                    drop(reader);
                    send_resp(&mut stream, &Resp::err(format!("read blob: {e}"))).await;
                    return;
                }
                drop(reader);
                {
                    let mut last = state
                        .last_remote_digest
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *last = Some(digest);
                }
                let payload = if mime.starts_with("image/") {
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
                send_resp(&mut stream, &Resp::ok(0)).await;
                return;
            }
            other => other,
        }
    };

    match req {
        Req::PushFiles {
            auth,
            digest,
            manifest,
        } => {
            if !auth_eq(&auth, &cfg.auth) {
                send_resp(&mut stream, &Resp::err("unauthorized")).await;
                return;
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
            let materialize: MaterializeFn = Arc::new(move |m: &FileManifest| {
                materialize_manifest_blocking(peer, &auth_str, &inbox_root, m)
            });
            wl.set_remote(RemoteClipboard::Files {
                manifest: Arc::new(manifest),
                cached: Arc::new(Mutex::new(None)),
                materialize,
            });
            send_resp(&mut stream, &Resp::ok(0)).await;
        }
        Req::FetchFile {
            auth,
            token,
            rel_path,
        } => {
            if !auth_eq(&auth, &cfg.auth) {
                send_resp(&mut stream, &Resp::err("unauthorized")).await;
                return;
            }
            let Some(real_path) = state.lookup_export(&token, &rel_path) else {
                send_resp(&mut stream, &Resp::err("not found or expired")).await;
                return;
            };
            let mut file = match tokio::fs::File::open(&real_path).await {
                Ok(f) => f,
                Err(e) => {
                    send_resp(&mut stream, &Resp::err(format!("open: {e}"))).await;
                    return;
                }
            };
            let len = match file.metadata().await {
                Ok(m) => m.len(),
                Err(e) => {
                    send_resp(&mut stream, &Resp::err(format!("stat: {e}"))).await;
                    return;
                }
            };
            send_resp(&mut stream, &Resp::ok(len)).await;
            let _ = tokio::io::copy(&mut file, &mut stream).await;
            let _ = stream.flush().await;
        }
        Req::GetLayout { auth } => {
            if !auth_eq(&auth, &cfg.auth) {
                send_resp(&mut stream, &Resp::err("unauthorized")).await;
                return;
            }
            let info = tokio::task::spawn_blocking(layout::local_layout)
                .await
                .unwrap_or_else(|_| layout::local_layout());
            send_resp(&mut stream, &Resp::ok_layout(info)).await;
        }
        Req::SetLayout {
            auth,
            position,
            output_filter,
        } => {
            if !auth_eq(&auth, &cfg.auth) {
                send_resp(&mut stream, &Resp::err("unauthorized")).await;
                return;
            }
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
                    send_resp(&mut stream, &Resp::ok_layout(info)).await;
                }
                Err(e) => {
                    send_resp(&mut stream, &Resp::err(e)).await;
                }
            }
        }
        Req::PushBlob { .. } => unreachable!(),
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
            auth: cfg.auth.clone(),
            digest,
            manifest: manifest.clone(),
        };
        if let Ok(mut hdr) = serde_json::to_string(&req) {
            hdr.push('\n');
            if let Ok(Ok(mut s)) = tokio::time::timeout(
                Duration::from_millis(1200),
                TokioTcpStream::connect(cfg.peer),
            )
            .await
            {
                if s.write_all(hdr.as_bytes()).await.is_ok() {
                    let _ = s.flush().await;
                    eprintln!(
                        "tb520fu-clipd: -> pushed files manifest ({} roots, {} bytes)",
                        manifest.roots.len(),
                        manifest.total_bytes
                    );
                }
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
        auth: cfg.auth.clone(),
        mime: norm_mime.clone(),
        digest,
        len: ev.bytes.len() as u64,
    };
    if let Ok(mut hdr) = serde_json::to_string(&req) {
        hdr.push('\n');
        if let Ok(Ok(mut s)) = tokio::time::timeout(
            Duration::from_millis(1200),
            TokioTcpStream::connect(cfg.peer),
        )
        .await
        {
            if s.write_all(hdr.as_bytes()).await.is_ok() && s.write_all(&ev.bytes).await.is_ok() {
                let _ = s.flush().await;
                eprintln!(
                    "tb520fu-clipd: -> pushed {norm_mime} ({} bytes)",
                    ev.bytes.len()
                );
            }
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("layout") {
        std::process::exit(layout::run_layout_cli(&raw_args[1..]));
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
        Ok(h) => h,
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
        "tb520fu-clipd: listening on {} (allow {}), peer {}",
        cfg.listen, cfg.allow_ip, cfg.peer
    );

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
