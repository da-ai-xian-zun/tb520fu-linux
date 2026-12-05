// SPDX-License-Identifier: MIT
//! Local Unix-domain control socket (`0600` + `SO_PEERCRED` same-UID check) for CLI <-> daemon IPC.
use crate::{
    packet::{read_bounded_line, MAX_PACKET_LINE_BYTES},
    peer::{DaemonStatus, DeviceEntry, PairAction, PeerEvent, PeerNode},
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io, os::unix::{fs::PermissionsExt, io::AsRawFd}, path::{Path, PathBuf}, time::Duration,
};
use tokio::{io::{AsyncWriteExt, BufReader}, net::{UnixListener, UnixStream}, time::timeout};

const MAX_CTL_LINE_BYTES: usize = MAX_PACKET_LINE_BYTES + 4096;

pub fn default_ctl_socket_path(state_dir: &Path) -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
        .map(|d| d.join("tb520fu-kdeconnect.sock")).unwrap_or_else(|| state_dir.join("ctl.sock"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum CtlRequest {
    Status,
    List,
    Pair { device_id: String },
    Unpair { device_id: String },
    SendClipboard { device_id: String, content: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub status: Option<DaemonStatus>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub devices: Option<Vec<DeviceEntry>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pair_action: Option<PairAction>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub sent: Option<bool>,
}

impl CtlResponse {
    fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, error: Some(msg.into()), status: None, devices: None, pair_action: None, sent: None }
    }
}

fn verify_same_uid(stream: &UnixStream) -> io::Result<()> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast::<libc::c_void>(), &raw mut len)
    };
    if rc != 0 { return Err(io::Error::last_os_error()); }
    (cred.uid == unsafe { libc::geteuid() }).then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "peer UID mismatch"))
}

pub fn spawn_ctl_server(sock_path: &Path, node: PeerNode) -> io::Result<()> {
    if let Some(parent) = sock_path.parent() { fs::create_dir_all(parent)?; }
    if let Ok(meta) = fs::symlink_metadata(sock_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "ctl socket is symlink"));
        }
        let _ = fs::remove_file(sock_path);
    }
    let listener = UnixListener::bind(sock_path)?;
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let n = node.clone();
            tokio::spawn(async move { let _ = handle_ctl_client(stream, n).await; });
        }
    });
    Ok(())
}

async fn handle_ctl_client(stream: UnixStream, node: PeerNode) -> io::Result<()> {
    verify_same_uid(&stream)?;
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let Some(line) = timeout(Duration::from_secs(5), read_bounded_line(&mut reader, MAX_CTL_LINE_BYTES))
        .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ctl read timeout"))?? else { return Ok(()) };
    let resp = match serde_json::from_slice::<CtlRequest>(&line) {
        Ok(req) => dispatch_ctl(req, &node).await,
        Err(e) => CtlResponse::err(format!("invalid ctl request: {e}")),
    };
    let mut out = serde_json::to_vec(&resp).map_err(|e| io::Error::other(e.to_string()))?;
    out.push(b'\n');
    wr.write_all(&out).await?;
    wr.shutdown().await
}

async fn dispatch_ctl(req: CtlRequest, node: &PeerNode) -> CtlResponse {
    match req {
        CtlRequest::Status => node.status_snapshot().map_or_else(
            |e| CtlResponse::err(e.to_string()),
            |s| CtlResponse { ok: true, error: None, status: Some(s), devices: None, pair_action: None, sent: None },
        ),
        CtlRequest::List => node.list_devices().map_or_else(
            |e| CtlResponse::err(e.to_string()),
            |d| CtlResponse { ok: true, error: None, status: None, devices: Some(d), pair_action: None, sent: None },
        ),
        CtlRequest::Pair { device_id } => {
            let mut rx = node.subscribe();
            match node.pair_or_accept(&device_id).await {
                Ok(PairAction::AcceptedIncoming) => CtlResponse { ok: true, error: None, status: None, devices: None, pair_action: Some(PairAction::AcceptedIncoming), sent: None },
                Ok(PairAction::RequestedOutgoing) => {
                    let wait = timeout(Duration::from_secs(30), async {
                        while let Ok(ev) = rx.recv().await {
                            match ev {
                                PeerEvent::Paired { device_id: ref id, .. } if id == &device_id => return Ok(()),
                                PeerEvent::Unpaired { device_id: ref id, ref reason } if id == &device_id => return Err(reason.clone()),
                                _ => {}
                            }
                        }
                        Err("pair channel closed".into())
                    }).await;
                    match wait {
                        Ok(Ok(())) => CtlResponse { ok: true, error: None, status: None, devices: None, pair_action: Some(PairAction::RequestedOutgoing), sent: None },
                        Ok(Err(r)) => CtlResponse::err(r),
                        Err(_) => CtlResponse::err("pair timed out"),
                    }
                }
                Err(e) => CtlResponse::err(e.to_string()),
            }
        }
        CtlRequest::Unpair { device_id } => node.unpair(&device_id).await.map_or_else(
            |e| CtlResponse::err(e.to_string()),
            |()| CtlResponse { ok: true, error: None, status: None, devices: None, pair_action: None, sent: None },
        ),
        CtlRequest::SendClipboard { device_id, content } => node.send_clipboard(&device_id, &content, false).await.map_or_else(
            |e| CtlResponse::err(e.to_string()),
            |sent| CtlResponse { ok: true, error: None, status: None, devices: None, pair_action: None, sent: Some(sent) },
        ),
    }
}

pub async fn send_ctl_request(sock_path: &Path, req: &CtlRequest, wait: Duration) -> io::Result<CtlResponse> {
    let stream = UnixStream::connect(sock_path).await?;
    verify_same_uid(&stream)?;
    let (rd, mut wr) = stream.into_split();
    let mut payload = serde_json::to_vec(req).map_err(|e| io::Error::other(e.to_string()))?;
    payload.push(b'\n');
    wr.write_all(&payload).await?;
    wr.flush().await?;
    let mut reader = BufReader::new(rd);
    let line = timeout(wait, read_bounded_line(&mut reader, MAX_CTL_LINE_BYTES)).await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ctl response timeout"))??
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "empty ctl response"))?;
    serde_json::from_slice(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
