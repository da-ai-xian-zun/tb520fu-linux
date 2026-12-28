// SPDX-License-Identifier: MIT
use crate::{
    bridge::{
        format_human_bytes, sanitize_notif_body, sanitize_notif_single_line, DesktopBridge,
        MAX_NOTIFICATION_ID_BYTES, MAX_NOTIF_APP_CHARS, MAX_NOTIF_BODY_CHARS, MAX_NOTIF_SUMMARY_CHARS,
    },
    discovery::{is_authorized_local_peer_ip, DiscoverySocket, PAYLOAD_PORT_RANGE, TCP_PORT_RANGE},
    packet::*, tls::*, trust::*,
};
use ring::digest::{Context as ShaContext, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque}, env, ffi::CString, fs::{self, OpenOptions}, future::Future,
    io::{self, Write}, net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt}, path::{Path, PathBuf},
    sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex}, time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream}, sync::{broadcast, mpsc, oneshot, Semaphore}, time::timeout,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
const PAYLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CONCURRENT_INBOUND: usize = 16;
pub const DEFAULT_MAX_SHARE_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_CLIPBOARD_COOLDOWN: Duration = Duration::from_secs(3);
const MAX_TRACKED_NOTIFICATIONS: usize = 512;
static PART_SEQ: AtomicU64 = AtomicU64::new(1);

fn lerr<E>(_: E) -> io::Error { io::Error::other("lock") }
async fn timed<F: Future<Output = io::Result<T>>, T>(d: Duration, msg: &'static str, f: F) -> io::Result<T> {
    timeout(d, f).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, msg))?
}

pub fn default_state_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".")).join("tb520fu/kdeconnect")
}

pub fn default_download_dir() -> PathBuf {
    env::var_os("XDG_DOWNLOAD_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads")))
        .unwrap_or_else(|| default_state_dir().join("downloads"))
}

#[derive(Debug)]
pub struct ClipboardGuard {
    last_sha256: Option<String>,
    last_inbound_sha256: Option<String>,
    last_inbound_at: Option<Instant>,
    last_timestamp: u64,
    cooldown: Duration,
}

impl Default for ClipboardGuard {
    fn default() -> Self { Self::with_cooldown(DEFAULT_CLIPBOARD_COOLDOWN) }
}

impl ClipboardGuard {
    pub fn with_cooldown(cooldown: Duration) -> Self {
        Self { last_sha256: None, last_inbound_sha256: None, last_inbound_at: None, last_timestamp: 0, cooldown }
    }
    pub fn accept_remote(&mut self, ev: &ClipboardEvent) -> bool { self.accept_remote_at(ev, Instant::now()) }
    pub fn accept_remote_at(&mut self, ev: &ClipboardEvent, now: Instant) -> bool {
        if ev.content.is_empty() || ev.content.len() > MAX_PACKET_LINE_BYTES { return false; }
        if ev.is_connect {
            let ts = ev.timestamp.unwrap_or(0);
            if ts == 0 || ts <= self.last_timestamp { return false; }
            self.last_timestamp = ts;
        } else {
            self.last_timestamp = now_millis().max(self.last_timestamp);
        }
        let digest = sha256_hex(ev.content.as_bytes());
        if self.last_sha256.as_deref() == Some(digest.as_str()) { return false; }
        self.last_inbound_sha256 = Some(digest.clone());
        self.last_inbound_at = Some(now);
        self.last_sha256 = Some(digest);
        true
    }
    pub fn prepare_local(&mut self, content: &str, is_connect: bool) -> Option<ClipboardEvent> {
        self.prepare_local_at(content, is_connect, Instant::now())
    }
    pub fn prepare_local_at(&mut self, content: &str, is_connect: bool, now: Instant) -> Option<ClipboardEvent> {
        if content.is_empty() || content.len() > MAX_PACKET_LINE_BYTES { return None; }
        let digest = sha256_hex(content.as_bytes());
        if self.last_inbound_sha256.as_deref() == Some(digest.as_str())
            && self.last_inbound_at.is_some_and(|t| now.saturating_duration_since(t) < self.cooldown)
        {
            return None;
        }
        if !is_connect && self.last_sha256.as_deref() == Some(digest.as_str()) { return None; }
        let ts = now_millis().max(self.last_timestamp.saturating_add(1));
        self.last_timestamp = ts;
        self.last_sha256 = Some(digest);
        Some(ClipboardEvent { content: content.into(), timestamp: Some(ts), is_connect })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PeerEvent {
    Connected { device_id: String, device_name: String, cert_sha256: String, protocol_version: u32, trusted: bool },
    PairRequested { device_id: String, device_name: String, cert_sha256: String },
    Paired { device_id: String, cert_sha256: String },
    Unpaired { device_id: String, reason: String },
    Rejected { device_id: String, reason: String },
    Ping { device_id: String, message: Option<String> },
    Clipboard { device_id: String, content: String, timestamp: Option<u64> },
    Notification { device_id: String, notification: NotificationEvent },
    FileReceived { device_id: String, filename: String, saved_path: String, size: u64, sha256: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonStatus {
    pub running: bool,
    pub device_id: String,
    pub device_name: String,
    pub cert_sha256: String,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub protocol_version: u32,
    pub connected_peers: usize,
    pub trusted_peers: usize,
    pub state_dir: String,
    pub download_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceEntry {
    pub device_id: String,
    pub name: String,
    pub cert_sha256: String,
    pub protocol_version: u32,
    pub trusted: bool,
    pub connected: bool,
    pub pending_pair_request: bool,
    pub paired_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PairAction { AcceptedIncoming, RequestedOutgoing }

#[derive(Debug, Clone)]
pub struct PeerConfig {
    pub state_dir: PathBuf,
    pub download_dir: PathBuf,
    pub device_name: String,
    pub device_type: String,
    pub bind_ip: IpAddr,
    pub tcp_port: Option<u16>,
    pub udp_port: u16,
    pub protocol_version: u32,
    pub auto_accept_pair: bool,
    pub max_share_bytes: u64,
    pub clipboard_cooldown: Duration,
    pub clipboard_poll_interval: Option<Duration>,
}

impl PeerConfig {
    pub fn new(state_dir: PathBuf) -> Self {
        let download_dir = state_dir.join("downloads");
        Self {
            state_dir, download_dir, device_name: "TB520FU".into(), device_type: "tablet".into(),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED), tcp_port: None,
            udp_port: crate::discovery::DEFAULT_UDP_PORT, protocol_version: 7,
            auto_accept_pair: false, max_share_bytes: DEFAULT_MAX_SHARE_BYTES,
            clipboard_cooldown: DEFAULT_CLIPBOARD_COOLDOWN, clipboard_poll_interval: None,
        }
    }
    pub fn desktop_default() -> Self {
        let mut cfg = Self::new(default_state_dir());
        cfg.download_dir = default_download_dir();
        cfg.clipboard_poll_interval = Some(Duration::from_millis(750));
        cfg
    }
}

struct SessionSlot {
    tx: mpsc::Sender<Vec<u8>>,
    peer_name: String,
    peer_ip: IpAddr,
    cert_sha256: String,
    protocol_version: u32,
    outgoing_pair_at: Option<Instant>,
    incoming_pair_at: Option<Instant>,
}

#[derive(Default)]
struct ActiveNotifTracker {
    map: HashMap<(String, String), u32>,
    order: VecDeque<(String, String)>,
}

impl ActiveNotifTracker {
    fn contains(&self, pid: &str, nid: &str) -> bool { self.map.contains_key(&(pid.into(), nid.into())) }
    fn insert(&mut self, pid: &str, nid: &str, did: u32) {
        let key = (pid.to_string(), nid.to_string());
        if !self.map.contains_key(&key) {
            while self.order.len() >= MAX_TRACKED_NOTIFICATIONS {
                if let Some(old) = self.order.pop_front() { self.map.remove(&old); }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, did);
    }
    fn remove(&mut self, pid: &str, nid: &str) -> Option<u32> {
        let key = (pid.to_string(), nid.to_string());
        let r = self.map.remove(&key);
        if r.is_some() { self.order.retain(|k| k != &key); }
        r
    }
}

struct SharedState {
    cfg: PeerConfig,
    tls: DeviceIdentityTls,
    tcp_port: u16,
    udp_port: u16,
    trust: Mutex<TrustStore>,
    clipboard: Mutex<ClipboardGuard>,
    notifs: Mutex<ActiveNotifTracker>,
    sessions: Mutex<HashMap<String, SessionSlot>>,
    bridge: Option<Arc<dyn DesktopBridge>>,
    events_tx: broadcast::Sender<PeerEvent>,
}

impl SharedState {
    fn emit(&self, ev: PeerEvent) { let _ = self.events_tx.send(ev); }
    fn reject(&self, id: impl Into<String>, reason: impl Into<String>) {
        self.emit(PeerEvent::Rejected { device_id: id.into(), reason: reason.into() });
    }
    fn save_paired(&self, id: &str, name: &str, fp: &str, proto: u32) -> io::Result<()> {
        self.trust.lock().map_err(lerr)?.upsert(TrustedDevice {
            device_id: id.into(), device_name: name.into(), cert_sha256: fp.into(), protocol_version: proto, paired_at: now_secs(),
        })?;
        self.emit(PeerEvent::Paired { device_id: id.into(), cert_sha256: fp.into() });
        Ok(())
    }
    fn is_session_trusted(&self, device_id: &str) -> io::Result<bool> {
        let fp = self.sessions.lock().map_err(lerr)?.get(device_id).map(|s| s.cert_sha256.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "peer not connected"))?;
        Ok(self.trust.lock().map_err(lerr)?.is_trusted_cert(device_id, &fp))
    }
}

#[derive(Clone)]
pub struct PeerNode {
    state: Arc<SharedState>,
    udp: Arc<DiscoverySocket>,
}

impl PeerNode {
    pub async fn start(cfg: PeerConfig) -> io::Result<Self> { Self::start_with_bridge(cfg, None).await }

    pub async fn start_with_bridge(cfg: PeerConfig, bridge: Option<Arc<dyn DesktopBridge>>) -> io::Result<Self> {
        ensure_state_dir_0700(&cfg.state_dir)?;
        fs::create_dir_all(&cfg.download_dir)?;
        let dl_meta = fs::symlink_metadata(&cfg.download_dir)?;
        if dl_meta.file_type().is_symlink() || !dl_meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "download_dir must be a real directory"));
        }
        let tls = DeviceIdentityTls::load_or_generate(&cfg.state_dir)?;
        let trust = TrustStore::load(&cfg.state_dir)?;
        let tcp_listener = bind_range(cfg.bind_ip, cfg.tcp_port, TCP_PORT_RANGE).await?;
        let tcp_port = tcp_listener.local_addr()?.port();
        let udp = Arc::new(DiscoverySocket::bind(SocketAddr::new(cfg.bind_ip, cfg.udp_port), &tls.device_id).await?);
        let udp_port = udp.local_addr()?.port();
        let (events_tx, _) = broadcast::channel(256);
        let (poll_iv, cooldown) = (cfg.clipboard_poll_interval, cfg.clipboard_cooldown);
        let state = Arc::new(SharedState {
            cfg, tls, tcp_port, udp_port, trust: Mutex::new(trust),
            clipboard: Mutex::new(ClipboardGuard::with_cooldown(cooldown)),
            notifs: Mutex::new(ActiveNotifTracker::default()),
            sessions: Mutex::new(HashMap::new()), bridge, events_tx,
        });
        let st_in = state.clone();
        let in_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND));
        tokio::spawn(async move {
            while let Ok((stream, peer_addr)) = tcp_listener.accept().await {
                if !is_authorized_local_peer_ip(peer_addr.ip()) {
                    continue;
                }
                let Ok(permit) = in_sem.clone().try_acquire_owned() else {
                    continue;
                };
                let st = st_in.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = handle_inbound(st, stream, peer_addr).await;
                });
            }
        });
        let (st_udp, udp_rx) = (state.clone(), udp.clone());
        tokio::spawn(async move {
            while let Ok(ann) = udp_rx.recv_announcement().await {
                if !st_udp.sessions.lock().ok().is_some_and(|m| m.contains_key(&ann.identity.device_id)) {
                    let st = st_udp.clone();
                    tokio::spawn(async move { let _ = connect_outbound(st, ann.peer_addr, Some(ann.identity)).await; });
                }
            }
        });
        let node = Self { state, udp };
        if let (Some(iv), true) = (poll_iv, node.state.bridge.is_some()) {
            let n_clip = node.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(iv);
                loop { ticker.tick().await; let _ = n_clip.sync_local_clipboard_once().await; }
            });
        }
        Ok(node)
    }

    pub fn device_id(&self) -> &str { &self.state.tls.device_id }
    pub fn cert_sha256(&self) -> &str { &self.state.tls.cert_sha256_hex }
    pub fn tcp_port(&self) -> u16 { self.state.tcp_port }
    pub fn udp_addr(&self) -> io::Result<SocketAddr> { self.udp.local_addr() }
    pub fn subscribe(&self) -> broadcast::Receiver<PeerEvent> { self.state.events_tx.subscribe() }

    pub fn status_snapshot(&self) -> io::Result<DaemonStatus> {
        Ok(DaemonStatus {
            running: true, device_id: self.device_id().into(), device_name: self.state.cfg.device_name.clone(),
            cert_sha256: self.cert_sha256().into(), tcp_port: self.state.tcp_port, udp_port: self.state.udp_port,
            protocol_version: self.state.cfg.protocol_version,
            connected_peers: self.state.sessions.lock().map_err(lerr)?.len(),
            trusted_peers: self.state.trust.lock().map_err(lerr)?.len(),
            state_dir: self.state.cfg.state_dir.to_string_lossy().into_owned(),
            download_dir: self.state.cfg.download_dir.to_string_lossy().into_owned(),
        })
    }

    pub fn list_devices(&self) -> io::Result<Vec<DeviceEntry>> {
        let (trust, sessions) = (self.state.trust.lock().map_err(lerr)?, self.state.sessions.lock().map_err(lerr)?);
        let mut by_id: HashMap<String, DeviceEntry> = HashMap::new();
        for td in trust.list() {
            by_id.insert(td.device_id.clone(), DeviceEntry {
                device_id: td.device_id, name: td.device_name, cert_sha256: td.cert_sha256,
                protocol_version: td.protocol_version, trusted: true, connected: false,
                pending_pair_request: false, paired_at: Some(td.paired_at),
            });
        }
        for (id, s) in sessions.iter() {
            let pending = s.incoming_pair_at.is_some_and(|t| t.elapsed() <= PAIR_TIMEOUT);
            let trusted = trust.is_trusted_cert(id, &s.cert_sha256);
            by_id.entry(id.clone()).and_modify(|e| {
                e.connected = true; e.trusted = trusted; e.pending_pair_request = pending; e.name.clone_from(&s.peer_name);
            }).or_insert_with(|| DeviceEntry {
                device_id: id.clone(), name: s.peer_name.clone(), cert_sha256: s.cert_sha256.clone(),
                protocol_version: s.protocol_version, trusted, connected: true, pending_pair_request: pending, paired_at: None,
            });
        }
        let mut out: Vec<DeviceEntry> = by_id.into_values().collect();
        out.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        Ok(out)
    }

    pub async fn pair_or_accept(&self, device_id: &str) -> io::Result<PairAction> {
        let incoming = self.state.sessions.lock().map_err(lerr)?.get(device_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?
            .incoming_pair_at.is_some_and(|t| t.elapsed() <= PAIR_TIMEOUT);
        if incoming { self.respond_pair(device_id, true).await.map(|()| PairAction::AcceptedIncoming) }
        else { self.request_pair(device_id).await.map(|()| PairAction::RequestedOutgoing) }
    }

    pub async fn announce_to(&self, target: SocketAddr) -> io::Result<()> {
        self.udp.send_identity_to(&local_id(&self.state, None, None, true), target).await
    }
    pub async fn broadcast_discovery(&self, port: u16) -> io::Result<()> {
        self.udp.broadcast_identity(&local_id(&self.state, None, None, true), port).await
    }
    pub async fn connect_to(&self, addr: SocketAddr) -> io::Result<String> {
        connect_outbound(self.state.clone(), addr, None).await
    }

    pub async fn request_pair(&self, device_id: &str) -> io::Result<()> {
        let (tx, proto) = {
            let mut m = self.state.sessions.lock().map_err(lerr)?;
            let s = m.get_mut(device_id).ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
            s.outgoing_pair_at = Some(Instant::now());
            (s.tx.clone(), s.protocol_version)
        };
        send_pkt(&tx, &PairPacket { pair: true, timestamp: Some(now_secs()) }.to_packet(proto)).await
    }

    pub async fn respond_pair(&self, device_id: &str, accept: bool) -> io::Result<()> {
        let (tx, proto, name, fp) = {
            let mut m = self.state.sessions.lock().map_err(lerr)?;
            let s = m.get_mut(device_id).ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
            if accept && s.incoming_pair_at.is_none_or(|t| t.elapsed() > PAIR_TIMEOUT) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no active pair request"));
            }
            s.incoming_pair_at = None;
            (s.tx.clone(), s.protocol_version, s.peer_name.clone(), s.cert_sha256.clone())
        };
        if accept { self.state.save_paired(device_id, &name, &fp, proto)?; }
        send_pkt(&tx, &PairPacket { pair: accept, timestamp: Some(now_secs()) }.to_packet(proto)).await
    }

    pub async fn unpair(&self, device_id: &str) -> io::Result<()> {
        self.state.trust.lock().map_err(lerr)?.remove(device_id)?;
        let tx_opt = self.state.sessions.lock().ok().and_then(|m| m.get(device_id).map(|s| (s.tx.clone(), s.protocol_version)));
        if let Some((tx, proto)) = tx_opt {
            let _ = send_pkt(&tx, &PairPacket { pair: false, timestamp: None }.to_packet(proto)).await;
        }
        self.state.emit(PeerEvent::Unpaired { device_id: device_id.into(), reason: "local unpair".into() });
        Ok(())
    }

    pub async fn send_ping(&self, device_id: &str, message: Option<String>) -> io::Result<()> {
        self.send_raw_packet(device_id, &PingEvent { message }.to_packet()).await
    }
    pub async fn send_clipboard(&self, device_id: &str, content: &str, is_connect: bool) -> io::Result<bool> {
        if !self.state.is_session_trusted(device_id)? {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "peer not trusted"));
        }
        let suppressed = {
            let sessions = self.state.sessions.lock().map_err(lerr)?;
            sessions.get(device_id).is_some_and(|s| {
                crate::dualpath::should_suppress_kdeconnect_text_clipboard(
                    &s.peer_name,
                    Some(s.peer_ip),
                    content,
                    tb520fu_link::online_hosts::now_ms(),
                )
            })
        };
        if suppressed {
            return Ok(false);
        }
        let Some(ev) = self.state.clipboard.lock().map_err(lerr)?.prepare_local(content, is_connect) else { return Ok(false) };
        crate::dualpath::record_kdeconnect_clipboard_write(content, tb520fu_link::online_hosts::now_ms());
        self.send_raw_packet(device_id, &ev.to_packet()).await.map(|()| true)
    }
    pub async fn sync_local_clipboard_once(&self) -> io::Result<usize> {
        let Some(bridge) = self.state.bridge.as_ref() else { return Ok(0) };
        let Some(text) = bridge.get_clipboard_text().await? else { return Ok(0) };
        let session_targets: Vec<(mpsc::Sender<Vec<u8>>, String, IpAddr)> = {
            let (trust, sessions) = (self.state.trust.lock().map_err(lerr)?, self.state.sessions.lock().map_err(lerr)?);
            sessions
                .iter()
                .filter(|(id, s)| trust.is_trusted_cert(id, &s.cert_sha256))
                .map(|(_, s)| (s.tx.clone(), s.peer_name.clone(), s.peer_ip))
                .collect()
        };
        if session_targets.is_empty() { return Ok(0); }
        let now = tb520fu_link::online_hosts::now_ms();
        // Dual-path dedup: suppress peers already online over link and cross-backend echoes.
        let targets: Vec<mpsc::Sender<Vec<u8>>> = session_targets
            .into_iter()
            .filter(|(_, name, ip)| {
                !crate::dualpath::should_suppress_kdeconnect_text_clipboard(name, Some(*ip), &text, now)
            })
            .map(|(tx, _, _)| tx)
            .collect();
        if targets.is_empty() { return Ok(0); }
        let Some(ev) = self.state.clipboard.lock().map_err(lerr)?.prepare_local(&text, false) else { return Ok(0) };
        crate::dualpath::record_kdeconnect_clipboard_write(&text, now);
        let pkt = ev.to_packet();
        let mut sent = 0usize;
        for tx in targets { if send_pkt(&tx, &pkt).await.is_ok() { sent += 1; } }
        Ok(sent)
    }
    pub async fn send_notification(&self, device_id: &str, notif: &NotificationEvent) -> io::Result<()> {
        if !self.state.is_session_trusted(device_id)? {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "peer not trusted"));
        }
        self.send_raw_packet(device_id, &notif.to_packet()).await
    }

    pub async fn send_file(&self, device_id: &str, path: &Path) -> io::Result<()> {
        let pinned_fp = self.state.trust.lock().map_err(lerr)?.get(device_id).map(|d| d.cert_sha256.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "peer not trusted"))?;
        let filename = sanitize_filename(path.file_name().and_then(|s| s.to_str()).unwrap_or("file.bin"))?;
        let mut file = tokio::fs::File::open(path).await?;
        let payload_size = file.metadata().await?.len();
        let listener = bind_range(self.state.cfg.bind_ip, None, PAYLOAD_PORT_RANGE).await?;
        let port = listener.local_addr()?.port();
        let (done_tx, done_rx) = oneshot::channel();
        let (local_tls, exp_id) = (self.state.tls.clone(), device_id.to_string());
        tokio::spawn(async move {
            let res: io::Result<()> = async {
                let (tcp, _) = timed(PAYLOAD_TIMEOUT, "payload accept timeout", listener.accept()).await?;
                let (mut tls_s, _) = timed(PAYLOAD_TIMEOUT, "payload tls timeout", accept_tls_server(tcp, &local_tls, Some(exp_id), Some(pinned_fp))).await?;
                tokio::io::copy(&mut file, &mut tls_s).await?;
                tls_s.shutdown().await
            }.await;
            let _ = done_tx.send(res);
        });
        self.send_raw_packet(device_id, &ShareRequest { filename, payload_size, port, open: false }.to_packet()).await?;
        done_rx.await.map_err(|_| io::Error::other("upload task dropped"))?
    }

    pub async fn send_raw_packet(&self, device_id: &str, pkt: &NetworkPacket) -> io::Result<()> {
        let tx = self.state.sessions.lock().map_err(lerr)?.get(device_id).map(|s| s.tx.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "peer not connected"))?;
        send_pkt(&tx, pkt).await
    }
}

async fn send_pkt(tx: &mpsc::Sender<Vec<u8>>, pkt: &NetworkPacket) -> io::Result<()> {
    tx.send(pkt.to_wire_line()?).await.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
}

async fn bind_range(ip: IpAddr, explicit: Option<u16>, range: std::ops::RangeInclusive<u16>) -> io::Result<TcpListener> {
    if let Some(p) = explicit { return TcpListener::bind(SocketAddr::new(ip, p)).await; }
    for p in range {
        if let Ok(l) = TcpListener::bind(SocketAddr::new(ip, p)).await { return Ok(l); }
    }
    TcpListener::bind(SocketAddr::new(ip, 0)).await
}

fn local_id(st: &SharedState, target_id: Option<&str>, target_proto: Option<u32>, with_port: bool) -> IdentityInfo {
    IdentityInfo {
        device_id: st.tls.device_id.clone(), device_name: st.cfg.device_name.clone(),
        device_type: st.cfg.device_type.clone(), protocol_version: st.cfg.protocol_version,
        tcp_port: with_port.then_some(st.tcp_port),
        target_device_id: target_id.map(str::to_string), target_protocol_version: target_proto,
        incoming_capabilities: IdentityInfo::default_caps(), outgoing_capabilities: IdentityInfo::default_caps(),
    }
}

async fn handle_inbound(st: Arc<SharedState>, tcp: TcpStream, peer_addr: SocketAddr) -> io::Result<()> {
    let mut reader = BufReader::new(tcp);
    let line = timed(HANDSHAKE_TIMEOUT, "identity timeout", read_bounded_line(&mut reader, MAX_IDENTITY_LINE_BYTES)).await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "eof"))?;
    let plain = IdentityInfo::from_packet(&NetworkPacket::from_wire_line(&line)?)?;
    if plain.target_device_id.as_deref().is_some_and(|t| t != st.tls.device_id)
        || plain.target_protocol_version.is_some_and(|v| v != st.cfg.protocol_version)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "target mismatch"));
    }
    let pinned_fp = {
        let trust = st.trust.lock().map_err(lerr)?;
        if let Some(td) = trust.get(&plain.device_id) {
            if plain.protocol_version < td.protocol_version {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "protocol downgrade"));
            }
            Some(td.cert_sha256.clone())
        } else { None }
    };
    // KDE Connect reversed role: TCP Server upgrades stream as TLS Client.
    let (mut tls_s, cert_info) = match timed(
        HANDSHAKE_TIMEOUT, "tls timeout",
        connect_tls_client(reader.into_inner(), &st.tls, Some(plain.device_id.clone()), pinned_fp),
    ).await {
        Ok(v) => v,
        Err(e) => { st.reject(plain.device_id, e.to_string()); return Err(e); }
    };
    let peer_info = if plain.protocol_version >= 8 && st.cfg.protocol_version >= 8 {
        exchange_v8_id(&st, &mut tls_s, Some(&plain)).await?
    } else { plain };
    run_session(st, tls_s, peer_addr.ip(), peer_info, cert_info).await;
    Ok(())
}

async fn connect_outbound(st: Arc<SharedState>, addr: SocketAddr, hint: Option<IdentityInfo>) -> io::Result<String> {
    if !is_authorized_local_peer_ip(addr.ip()) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "peer IP outside authorized local scope"));
    }
    let (exp_id, exp_proto) = (hint.as_ref().map(|h| h.device_id.clone()), hint.as_ref().map(|h| h.protocol_version));
    let trusted_entry = exp_id
        .as_deref()
        .and_then(|id| st.trust.lock().ok()?.get(id).cloned());
    if let (Some(td), Some(ep)) = (&trusted_entry, exp_proto) {
        if ep < td.protocol_version {
            st.reject(&td.device_id, "outbound protocol downgrade rejected");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "protocol downgrade"));
        }
    }
    let mut tcp = timed(HANDSHAKE_TIMEOUT, "connect timeout", TcpStream::connect(addr)).await?;
    let required_proto = trusted_entry
        .as_ref()
        .map(|td| td.protocol_version)
        .or(exp_proto)
        .unwrap_or(st.cfg.protocol_version);
    let use_v8 = st.cfg.protocol_version >= 8 && required_proto >= 8;
    let hello = local_id(&st, if use_v8 { exp_id.as_deref() } else { None }, if use_v8 { Some(required_proto) } else { None }, true);
    tcp.write_all(&hello.to_packet().to_wire_line()?).await?;
    tcp.flush().await?;

    let pinned_fp = trusted_entry.as_ref().map(|d| d.cert_sha256.clone());
    // KDE Connect reversed role: TCP Client upgrades stream as TLS Server.
    let (mut tls_s, cert_info) = timed(HANDSHAKE_TIMEOUT, "tls server timeout", accept_tls_server(tcp, &st.tls, exp_id.clone(), pinned_fp)).await?;
    let cert_cn = cert_info.common_name.clone().filter(|s| is_valid_device_id(s))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing valid peer cert CN"))?;
    if let Some(td_fp) = st.trust.lock().ok().and_then(|t| t.get(&cert_cn).map(|d| d.cert_sha256.clone())) {
        if !ct_eq_hex(&td_fp, &cert_info.sha256_hex) {
            st.reject(cert_cn, "certificate fingerprint mismatch");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "certificate fingerprint mismatch"));
        }
    }
    let peer_info = if use_v8 {
        let enc = exchange_v8_id(&st, &mut tls_s, None).await?;
        if enc.device_id != cert_cn || exp_id.as_deref().is_some_and(|e| e != enc.device_id) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "v8 deviceId mismatch"));
        }
        enc
    } else {
        hint.unwrap_or(IdentityInfo {
            device_id: cert_cn.clone(), device_name: cert_cn, device_type: "unknown".into(),
            protocol_version: st.cfg.protocol_version, tcp_port: Some(addr.port()),
            target_device_id: None, target_protocol_version: None,
            incoming_capabilities: IdentityInfo::default_caps(), outgoing_capabilities: IdentityInfo::default_caps(),
        })
    };
    let (peer_id, peer_ip) = (peer_info.device_id.clone(), addr.ip());
    tokio::spawn(async move { run_session(st, tls_s, peer_ip, peer_info, cert_info).await; });
    Ok(peer_id)
}

async fn exchange_v8_id<S: AsyncRead + AsyncWrite + Unpin>(
    st: &SharedState, stream: &mut S, plain_opt: Option<&IdentityInfo>,
) -> io::Result<IdentityInfo> {
    stream.write_all(&local_id(st, None, None, false).to_packet().to_wire_line()?).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let line = timed(HANDSHAKE_TIMEOUT, "v8 identity timeout", read_bounded_line(&mut reader, MAX_IDENTITY_LINE_BYTES)).await?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "eof in v8 identity"))?;
    let enc = IdentityInfo::from_packet(&NetworkPacket::from_wire_line(&line)?)?;
    if let Some(plain) = plain_opt {
        if enc.device_id != plain.device_id || enc.protocol_version != plain.protocol_version {
            st.reject(&plain.device_id, "v8 encrypted identity mismatch");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "v8 encrypted identity mismatch"));
        }
    }
    Ok(enc)
}

async fn run_session<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    st: Arc<SharedState>, stream: S, peer_ip: IpAddr, peer_info: IdentityInfo, cert_info: PeerCertInfo,
) {
    let peer_id = peer_info.device_id.clone();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let trusted = st.trust.lock().ok().is_some_and(|t| t.is_trusted_cert(&peer_id, &cert_info.sha256_hex));
    // refuse to evict an active trusted or pair-pending SessionSlot with an unauthenticated/different cert!
    let (mut prev_out_pair, mut prev_in_pair) = (None, None);
    if let Ok(mut m) = st.sessions.lock() {
        if let Some(existing) = m.get(&peer_id) {
            let existing_alive = !existing.tx.is_closed();
            let same_cert = ct_eq_hex(&existing.cert_sha256, &cert_info.sha256_hex);
            let pair_pending = existing.outgoing_pair_at.is_some_and(|t| t.elapsed() <= PAIR_TIMEOUT)
                || existing.incoming_pair_at.is_some_and(|t| t.elapsed() <= PAIR_TIMEOUT);
            if existing_alive && !same_cert && (!trusted || pair_pending) {
                drop(m);
                st.reject(&peer_id, "refusing unauthenticated session replacement");
                return;
            }
            if same_cert {
                prev_out_pair = existing.outgoing_pair_at;
                prev_in_pair = existing.incoming_pair_at;
            }
        }
        m.insert(peer_id.clone(), SessionSlot {
            tx: tx.clone(), peer_name: peer_info.device_name.clone(), peer_ip,
            cert_sha256: cert_info.sha256_hex.clone(),
            protocol_version: peer_info.protocol_version,
            outgoing_pair_at: prev_out_pair,
            incoming_pair_at: prev_in_pair,
        });
    }
    st.emit(PeerEvent::Connected {
        device_id: peer_id.clone(), device_name: peer_info.device_name.clone(),
        cert_sha256: cert_info.sha256_hex.clone(), protocol_version: peer_info.protocol_version, trusted,
    });
    let (rd, mut wr) = tokio::io::split(stream);
    let wr_task = tokio::spawn(async move {
        while let Some(buf) = rx.recv().await {
            if wr.write_all(&buf).await.is_err() || wr.flush().await.is_err() { break; }
        }
    });
    let mut reader = BufReader::new(rd);
    while let Ok(Ok(Some(line))) = timeout(CONTROL_IDLE_TIMEOUT, read_bounded_line(&mut reader, MAX_PACKET_LINE_BYTES)).await {
        let Ok(pkt) = NetworkPacket::from_wire_line(&line) else { continue };
        if pkt.packet_type == PACKET_PAIR {
            if let Ok(p) = PairPacket::from_packet(&pkt) { handle_pair(&st, &peer_id, &peer_info, &cert_info, &tx, p).await; }
            continue;
        }
        if pkt.packet_type == PACKET_IDENTITY { continue; }
        if !st.trust.lock().ok().is_some_and(|t| t.is_trusted_cert(&peer_id, &cert_info.sha256_hex)) {
            st.reject(&peer_id, format!("unpaired packet {}", pkt.packet_type));
            continue;
        }
        dispatch_plugin(&st, &peer_id, &peer_info.device_name, peer_ip, &cert_info.sha256_hex, &pkt).await;
    }
    wr_task.abort();
    if let Ok(mut m) = st.sessions.lock() {
        if m.get(&peer_id).is_some_and(|s| s.tx.same_channel(&tx)) { m.remove(&peer_id); }
    }
}

async fn handle_pair(st: &SharedState, peer_id: &str, info: &IdentityInfo, cert: &PeerCertInfo, tx: &mpsc::Sender<Vec<u8>>, pair_pkt: PairPacket) {
    if !pair_pkt.pair {
        let can_remove_trust = st
            .trust
            .lock()
            .ok()
            .is_some_and(|t| t.get(peer_id).is_none_or(|d| ct_eq_hex(&d.cert_sha256, &cert.sha256_hex)));
        if can_remove_trust {
            if let Ok(mut t) = st.trust.lock() { let _ = t.remove(peer_id); }
        }
        if let Ok(mut m) = st.sessions.lock() {
            if let Some(s) = m.get_mut(peer_id) {
                if ct_eq_hex(&s.cert_sha256, &cert.sha256_hex) {
                    s.outgoing_pair_at = None;
                    s.incoming_pair_at = None;
                }
            }
        }
        if can_remove_trust {
            st.emit(PeerEvent::Unpaired { device_id: peer_id.into(), reason: "remote rejected or unpaired".into() });
        }
        return;
    }
    let had_outgoing = st.sessions.lock().ok().and_then(|mut m| {
        let s = m.get_mut(peer_id)?;
        let ok = s.outgoing_pair_at.is_some_and(|t| t.elapsed() <= PAIR_TIMEOUT);
        if ok { s.outgoing_pair_at = None; } else { s.incoming_pair_at = Some(Instant::now()); }
        Some(ok)
    }).unwrap_or(false);

    if !had_outgoing {
        st.emit(PeerEvent::PairRequested { device_id: peer_id.into(), device_name: info.device_name.clone(), cert_sha256: cert.sha256_hex.clone() });
        if !st.cfg.auto_accept_pair {
            if let Some(bridge) = st.bridge.as_ref() {
                let name = sanitize_notif_single_line(&info.device_name, MAX_NOTIF_APP_CHARS);
                let fp_short = &cert.sha256_hex[..16.min(cert.sha256_hex.len())];
                let _ = bridge.notify("KDE Connect", 0, &format!("配对请求：{name}"), &format!("指纹 {fp_short}… — 运行 tb520fu-kdeconnect pair {peer_id} 接受")).await;
            }
        }
    }
    if had_outgoing || st.cfg.auto_accept_pair {
        if !had_outgoing {
            let _ = send_pkt(tx, &PairPacket { pair: true, timestamp: Some(now_secs()) }.to_packet(info.protocol_version)).await;
        }
        let _ = st.save_paired(peer_id, &info.device_name, &cert.sha256_hex, info.protocol_version);
    }
}

async fn dispatch_plugin(st: &Arc<SharedState>, peer_id: &str, peer_name: &str, peer_ip: IpAddr, fp: &str, pkt: &NetworkPacket) {
    match pkt.packet_type.as_str() {
        PACKET_PING => {
            let msg = PingEvent::from_packet(pkt).message;
            if let Some(bridge) = st.bridge.as_ref() {
                let app = sanitize_notif_single_line(peer_name, MAX_NOTIF_APP_CHARS);
                let body = msg.as_deref().map(|m| sanitize_notif_body(m, MAX_NOTIF_BODY_CHARS)).filter(|s| !s.is_empty()).unwrap_or_else(|| "收到设备查找提醒".into());
                let _ = bridge.notify(if app.is_empty() { "KDE Connect" } else { &app }, 0, "Ping", &body).await;
            }
            st.emit(PeerEvent::Ping { device_id: peer_id.into(), message: msg });
        }
        PACKET_CLIPBOARD | PACKET_CLIPBOARD_CONNECT => {
            if let Ok(ev) = ClipboardEvent::from_packet(pkt) {
                if crate::dualpath::should_suppress_kdeconnect_text_clipboard(
                    peer_name,
                    Some(peer_ip),
                    &ev.content,
                    tb520fu_link::online_hosts::now_ms(),
                ) {
                    return;
                }
                if st.clipboard.lock().ok().is_some_and(|mut g| g.accept_remote(&ev)) {
                    if let Some(bridge) = st.bridge.as_ref() { let _ = bridge.set_clipboard_text(&ev.content).await; }
                    crate::dualpath::record_kdeconnect_clipboard_write(
                        &ev.content,
                        tb520fu_link::online_hosts::now_ms(),
                    );
                    st.emit(PeerEvent::Clipboard { device_id: peer_id.into(), content: ev.content, timestamp: ev.timestamp });
                }
            }
        }
        PACKET_NOTIFICATION => {
            let Ok(notification) = NotificationEvent::from_packet(pkt) else { return };
            if notification.id.len() > MAX_NOTIFICATION_ID_BYTES || notification.id.chars().any(char::is_control) { return; }
            if notification.is_cancel {
                let closed = st.notifs.lock().ok().and_then(|mut m| m.remove(peer_id, &notification.id));
                if let (Some(bridge), Some(did)) = (st.bridge.as_ref(), closed) { let _ = bridge.close_notification(did).await; }
                st.emit(PeerEvent::Notification { device_id: peer_id.into(), notification });
                return;
            }
            if notification.silent {
                st.emit(PeerEvent::Notification { device_id: peer_id.into(), notification });
                return;
            }
            if st.notifs.lock().ok().is_some_and(|m| m.contains(peer_id, &notification.id)) { return; }
            if let Some(bridge) = st.bridge.as_ref() {
                let mut app = sanitize_notif_single_line(notification.app_name.as_deref().unwrap_or(peer_name), MAX_NOTIF_APP_CHARS);
                if app.is_empty() { app = "KDE Connect".into(); }
                let mut summary = notification.title.as_deref().map(|s| sanitize_notif_single_line(s, MAX_NOTIF_SUMMARY_CHARS)).unwrap_or_default();
                let body = notification.text.as_deref().or(notification.ticker.as_deref()).map(|s| sanitize_notif_body(s, MAX_NOTIF_BODY_CHARS)).unwrap_or_default();
                if summary.is_empty() { summary.clone_from(&app); }
                if let Ok(did) = bridge.notify(&app, 0, &summary, &body).await {
                    if let Ok(mut m) = st.notifs.lock() { m.insert(peer_id, &notification.id, did); }
                }
            } else if let Ok(mut m) = st.notifs.lock() { m.insert(peer_id, &notification.id, 0); }
            st.emit(PeerEvent::Notification { device_id: peer_id.into(), notification });
        }
        PACKET_SHARE_REQUEST => {
            let Ok(req) = ShareRequest::from_packet(pkt) else { st.reject(peer_id, "invalid share.request"); return; };
            let (st2, pid, fp2) = (st.clone(), peer_id.to_string(), fp.to_string());
            tokio::spawn(async move {
                if let Err(e) = receive_file(&st2, &pid, peer_ip, &fp2, req).await {
                    st2.reject(pid, format!("share failed: {e}"));
                }
            });
        }
        _ => {}
    }
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let c_src = CString::new(src.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad src"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad dst"))?;
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, c_src.as_ptr(), libc::AT_FDCWD, c_dst.as_ptr(), libc::RENAME_NOREPLACE) };
    if rc == 0 { return Ok(()); }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
        fs::hard_link(src, dst)?;
        let _ = fs::remove_file(src);
        return Ok(());
    }
    Err(err)
}

fn place_without_overwrite(part: &Path, canon_dir: &Path, clean_name: &str) -> io::Result<(String, PathBuf)> {
    let (stem, ext) = split_stem_ext(clean_name);
    for idx in 0..10_000u32 {
        let cand = if idx == 0 { clean_name.to_string() } else {
            let suffix = format!(" ({idx})");
            let max_stem = MAX_SHARE_FILENAME_BYTES.saturating_sub(ext.len()).saturating_sub(suffix.len()).max(1);
            let mut s = stem;
            while s.len() > max_stem {
                s = &s[..s.char_indices().rev().find(|(i, _)| *i <= max_stem).map_or(0, |(i, _)| i)];
            }
            format!("{s}{suffix}{ext}")
        };
        let dest = canon_dir.join(&cand);
        if dest.parent() != Some(canon_dir) { return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unsafe destination path")); }
        match rename_noreplace(part, &dest) {
            Ok(()) => return Ok((cand, dest)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many filename collisions"))
}

async fn receive_file(st: &SharedState, peer_id: &str, peer_ip: IpAddr, fp: &str, req: ShareRequest) -> io::Result<()> {
    if req.payload_size > st.cfg.max_share_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "payload exceeds max_share_bytes"));
    }
    fs::create_dir_all(&st.cfg.download_dir)?;
    let meta = fs::symlink_metadata(&st.cfg.download_dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "download_dir is not a real directory"));
    }
    let canon_dir = fs::canonicalize(&st.cfg.download_dir)?;
    let tcp = timed(PAYLOAD_TIMEOUT, "payload connect timeout", TcpStream::connect(SocketAddr::new(peer_ip, req.port))).await?;
    let (tls_s, _) = timed(PAYLOAD_TIMEOUT, "payload tls timeout", connect_tls_client(tcp, &st.tls, Some(peer_id.into()), Some(fp.into()))).await?;

    let part = canon_dir.join(format!(".kdeconnect.part.{}.{}", std::process::id(), PART_SEQ.fetch_add(1, Ordering::Relaxed)));
    let mut out = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&part)?;
    let mut limited = tls_s.take(req.payload_size.saturating_add(1));
    let (mut buf, mut total, mut hasher) = ([0u8; 16 * 1024], 0u64, ShaContext::new(&SHA256));
    let io_res: io::Result<()> = async {
        loop {
            let n = timed(PAYLOAD_TIMEOUT, "payload read timeout", limited.read(&mut buf)).await?;
            if n == 0 { break; }
            total += n as u64;
            if total > req.payload_size { return Err(io::Error::new(io::ErrorKind::InvalidData, "payload larger than declared")); }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        if total != req.payload_size { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated payload")); }
        out.sync_all()
    }.await;
    drop(out);
    if let Err(e) = io_res { let _ = fs::remove_file(&part); return Err(e); }
    let (saved_name, dest) = place_without_overwrite(&part, &canon_dir, &req.filename).inspect_err(|_| { let _ = fs::remove_file(&part); })?;
    if let Some(bridge) = st.bridge.as_ref() {
        let _ = bridge.notify("KDE Connect", 0, "已接收文件", &format!("{saved_name} ({})", format_human_bytes(total))).await;
    }
    st.emit(PeerEvent::FileReceived {
        device_id: peer_id.into(), filename: saved_name, saved_path: dest.to_string_lossy().into_owned(),
        size: total, sha256: encode_hex(hasher.finish().as_ref()),
    });
    Ok(())
}
