// SPDX-License-Identifier: MIT
//! Unified v3 Leaderless P2P Cluster Daemon (`mesh_daemon.rs`):
//! Orchestrates `tb520fu_link::mesh` (Wired-First Dual-Stack Multi-Hop P2P Mesh),
//! `tb520fu_link::topology` (CRDT 2D Screen Arrangement & Cursor Warp),
//! `tb520fu_link::input_wayland` (2D Segment Barriers, Push-Through Resistance, Edge Glow,
//! Drag-and-Drop Edge Shelf, Progress OSD, Niri/KDE Input Emulation),
//! `tb520fu_link::audio` (PipeWire Sink Routing & Synchronized Multi-Speaker Matrix),
//! N-node Clipboard + 256 KiB Chunked File Streaming + Waydroid `/sdcard/Download` Mirror,
//! and `$XDG_RUNTIME_DIR/tb520fu-link.sock` IPC Server.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::proto::{
    blob_digest, build_file_manifest, manifest_digest, parse_uri_list, sanitize_rel_path,
    validate_incoming_manifest, FileEntry, FileManifest, MAX_MANIFEST_TOTAL_BYTES,
};
use crate::portal_clip::{spawn_clipboard_backend, ClipboardHandle};
use crate::wl::{LocalClipboardEvent, MaterializeFn, RemoteClipboard};
use tb520fu_link::audio::{
    build_calibration_sequence_pcm, compute_cross_mic_speaker_volumes, compute_fused_speaker_trims,
    discover_local_audio_sinks, estimate_initial_sink_trim_ms, pick_recommended_speaker_sink,
    play_sync_test_clap, record_and_analyze_local_mic, sink_calibration_key, AcousticProbeReport,
    AcousticProbeReq, AudioClusterConfig, AudioEngine, AudioMode, AudioSinkInfo, SinkCalibration,
    SpeakerMember, CALIBRATION_CYCLES, CALIBRATION_SLOT_MS,
};
use tb520fu_link::ext_display::ExtDisplayEngine;
use tb520fu_link::input_proto::InputMsg;
use tb520fu_link::input_wayland::{
    spawn_input_engine, InputCmd, InputEngineEvent, InputEngineHandle,
};
use tb520fu_link::isopath::{
    digest_hex, ClipboardIsoTranslator, IsoPathMapper, DEFAULT_ECHO_COOLDOWN,
};
use tb520fu_link::vfs::NodeShare;
use tb520fu_link::online_hosts::{
    default_clipboard_ledger_path, default_online_hosts_path, now_ms, record_clipboard_origin,
    should_suppress_link_clipboard, ClipboardLedger, OnlineHostTable,
};
use tb520fu_link::ipc::{
    ipc_call, runtime_sock_path, ClusterNodeStatus, ClusterSnapshot, IpcReq, IpcResp,
    LocalIfaceStatus, TransferRecord,
};
use tb520fu_link::link_log;
use tb520fu_link::mesh::{
    publish_local_lsa, scan_all_physical_interfaces, spawn_mesh_engine, unix_ms, CursorOwnerState,
    MeshEnvelope, MeshEvent, MeshFileEntry, MeshPayload, MeshRuntime, NodeIdentity, TransferMsg,
    UdpChannel, DEFAULT_TCP_MESH_PORT, DEFAULT_UDP_FAST_PORT, FILE_CHUNK_BYTES,
};
use tb520fu_link::sni_tray::{
    spawn_panel_process, spawn_sni_tray, TrayHandle, TrayQuickAction, TrayStatusView,
};
use tb520fu_link::topology::{
    collapse_disconnected_components, compute_shared_edges_for_node, compute_spatial_stereo_gains,
    normalize_canvas_origin, NodeScreenInfo, OutputGeom, TopologyStore, TopologyVersion,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPrefs {
    #[serde(default)]
    wifi_override: bool,
    #[serde(default)]
    edge_locked: bool,
    #[serde(default = "default_resistance")]
    resistance_px: f32,
    #[serde(default = "default_speed")]
    pointer_speed: f32,
    #[serde(default = "default_true")]
    edge_glow: bool,
    #[serde(default)]
    drop_shelf_enabled: bool,
    #[serde(default)]
    drop_shelf_v2_off: bool,
    #[serde(default = "default_true")]
    waydroid_mirror: bool,
    #[serde(default = "default_true")]
    niri_gesture_bridge: bool,
    #[serde(default = "default_true")]
    show_tray_icon: bool,
    #[serde(default)]
    output_filter: String,
    #[serde(default)]
    custom_inbox_dir: String,
    #[serde(default)]
    topology: TopologyStore,
    #[serde(default)]
    audio: AudioClusterConfig,
    #[serde(default)]
    saved_speaker_matrix: Option<AudioMode>,
    #[serde(default)]
    sink_calibrations: BTreeMap<String, SinkCalibration>,
    #[serde(default)]
    shared_version: TopologyVersion,
}

fn default_true() -> bool {
    true
}
fn default_resistance() -> f32 {
    14.0
}
fn default_speed() -> f32 {
    1.0
}

impl Default for PersistedPrefs {
    fn default() -> Self {
        Self {
            wifi_override: false,
            edge_locked: false,
            resistance_px: 14.0,
            pointer_speed: 1.0,
            edge_glow: true,
            drop_shelf_enabled: false,
            drop_shelf_v2_off: true,
            waydroid_mirror: true,
            niri_gesture_bridge: true,
            show_tray_icon: true,
            output_filter: String::new(),
            custom_inbox_dir: String::new(),
            topology: TopologyStore::default(),
            audio: AudioClusterConfig::default(),
            saved_speaker_matrix: None,
            sink_calibrations: BTreeMap::new(),
            shared_version: TopologyVersion::default(),
        }
    }
}

struct DaemonCore {
    config_dir: PathBuf,
    inbox_root: PathBuf,
    downloads_inbox: PathBuf,
    waydroid_downloads: Option<PathBuf>,
    prefs: Mutex<PersistedPrefs>,
    prefs_save_notify: Notify,
    cached_ifaces: Mutex<Option<(Instant, bool, Vec<LocalIfaceStatus>)>>,
    controlling_peer: Mutex<Option<String>>,
    controlled_by: Mutex<Option<String>>,
    cursor_owner: Mutex<CursorOwnerState>,
    clipboard_iso: Mutex<ClipboardIsoTranslator>,
    online_hosts_path: PathBuf,
    clipboard_ledger_path: PathBuf,
    last_remote_digest: Mutex<Option<String>>,
    exports: Mutex<VecDeque<(String, HashMap<String, PathBuf>)>>,
    recent_transfers: Mutex<VecDeque<TransferRecord>>,
    tray: Mutex<Option<TrayHandle>>,
    token_seq: Mutex<u64>,
    pending_chunks: Mutex<HashMap<u64, oneshot::Sender<ChunkReply>>>,
    req_seq: Mutex<u64>,
    cal_running: AtomicBool,
    cal_sessions: Mutex<HashMap<u64, mpsc::UnboundedSender<AcousticProbeReport>>>,
    acoustic_probe_armed_until: Mutex<Option<Instant>>,
    psk: String,
    tcp_port: u16,
    ext_display: ExtDisplayEngine,
}

fn canonical_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        v4 => v4,
    }
}

fn peer_tcp_target_addr(udp_addr: SocketAddr, tcp_port: u16) -> SocketAddr {
    match udp_addr {
        SocketAddr::V4(v4) => SocketAddr::new(std::net::IpAddr::V4(*v4.ip()), tcp_port),
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::new(std::net::IpAddr::V4(v4), tcp_port)
            } else {
                SocketAddr::V6(std::net::SocketAddrV6::new(
                    *v6.ip(),
                    tcp_port,
                    0,
                    v6.scope_id(),
                ))
            }
        }
    }
}

struct ChunkReply {
    #[allow(dead_code)]
    total_size: u64,
    eof: bool,
    error: Option<String>,
    data: Vec<u8>,
}

fn link_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("tb520fu-link");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".config/tb520fu-link")
}

fn arm_local_acoustic_probe_window(core: &DaemonCore, dur: Duration) {
    *core.acoustic_probe_armed_until.lock().unwrap() = Some(Instant::now() + dur);
}

fn is_local_acoustic_probe_authorized(core: &DaemonCore) -> bool {
    if core.cal_running.load(Ordering::Relaxed) {
        return true;
    }
    let mut g = core.acoustic_probe_armed_until.lock().unwrap();
    match *g {
        Some(deadline) if Instant::now() <= deadline => true,
        Some(_) => {
            *g = None;
            false
        }
        None => false,
    }
}

/// Load cluster shared secret via `tb520fu_sys::secret_store` (`gnome-keyring` + hardened `0600`
/// `O_NOFOLLOW` UID-verified vault; closes `V2`).
fn load_psk(explicit_token_file: Option<PathBuf>, cfg_dir: &Path) -> Result<String, String> {
    if let Some(p) = explicit_token_file {
        let raw_bytes = tb520fu_sys::secret_store::read_hardened_secret_file(&p)?;
        let raw = String::from_utf8(raw_bytes)
            .map_err(|_| format!("invalid UTF-8 in secret file {}", p.display()))?;
        let t = raw.trim().to_string();
        if t.len() < 16 {
            return Err(format!("secret in {} must be at least 16 chars", p.display()));
        }
        return Ok(t);
    }
    tb520fu_link::transport_tls::load_or_init_cluster_secret(cfg_dir)
}

fn record_matrix_calibrations(prefs: &mut PersistedPrefs) {
    if let AudioMode::SpeakerMatrix { ref members, .. } = prefs.audio.mode {
        prefs.saved_speaker_matrix = Some(prefs.audio.mode.clone());
        for m in members {
            let cal = SinkCalibration {
                volume_pct: m.volume_pct,
                trim_ms: m.trim_ms,
            };
            if !m.sink_name.is_empty() {
                prefs
                    .sink_calibrations
                    .insert(sink_calibration_key(&m.node_id, &m.sink_name), cal);
            }
            prefs
                .sink_calibrations
                .insert(sink_calibration_key(&m.node_id, ""), cal);
        }
    }
}

fn build_calibrated_speaker_member(
    prefs: &PersistedPrefs,
    node_id: &str,
    sinks: &[AudioSinkInfo],
    requested_sink: &str,
) -> SpeakerMember {
    let sink_name = pick_recommended_speaker_sink(sinks, requested_sink).unwrap_or_default();
    let sink_desc = sinks
        .iter()
        .find(|s| s.name == sink_name)
        .map(|s| s.description.as_str())
        .unwrap_or("");
    let cal = prefs
        .sink_calibrations
        .get(&sink_calibration_key(node_id, &sink_name))
        .or_else(|| {
            if sink_name.is_empty() {
                prefs.sink_calibrations.get(&sink_calibration_key(node_id, ""))
            } else {
                None
            }
        })
        .copied();
    let (volume_pct, trim_ms) = cal.map(|c| (c.volume_pct, c.trim_ms)).unwrap_or_else(|| {
        (100, estimate_initial_sink_trim_ms(&sink_name, sink_desc))
    });
    SpeakerMember {
        node_id: node_id.to_string(),
        sink_name,
        volume_pct,
        trim_ms,
    }
}

fn restore_or_build_speaker_matrix(prefs: &PersistedPrefs, mesh: &Arc<MeshRuntime>) -> AudioMode {
    let online = collect_online_screen_nodes(mesh);
    let g = mesh.state.read().unwrap();
    let lookup_sinks = |nid: &str| -> Vec<AudioSinkInfo> {
        if nid == mesh.local.node_id {
            g.local_audio_sinks.clone()
        } else {
            g.lsdb
                .get(nid)
                .map(|l| l.audio_sinks.clone())
                .unwrap_or_default()
        }
    };

    if let Some(AudioMode::SpeakerMatrix {
        ref source_node_id,
        master_volume_pct,
        ref members,
        spatial_2d,
        group_latency_ms,
    }) = prefs.saved_speaker_matrix
    {
        let mut restored = Vec::with_capacity(online.len());
        for n in &online {
            let sinks = lookup_sinks(&n.node_id);
            if let Some(prev) = members.iter().find(|m| m.node_id == n.node_id) {
                let mut m = build_calibrated_speaker_member(
                    prefs,
                    &n.node_id,
                    &sinks,
                    &prev.sink_name,
                );
                m.volume_pct = prev.volume_pct;
                m.trim_ms = prev.trim_ms;
                restored.push(m);
            } else {
                restored.push(build_calibrated_speaker_member(prefs, &n.node_id, &sinks, ""));
            }
        }
        return AudioMode::SpeakerMatrix {
            source_node_id: source_node_id.clone(),
            master_volume_pct,
            members: restored,
            spatial_2d,
            group_latency_ms: group_latency_ms.max(64),
        };
    }

    let members: Vec<SpeakerMember> = online
        .iter()
        .map(|n| {
            let sinks = lookup_sinks(&n.node_id);
            build_calibrated_speaker_member(prefs, &n.node_id, &sinks, "")
        })
        .collect();
    AudioMode::SpeakerMatrix {
        source_node_id: "*".to_string(),
        master_volume_pct: tb520fu_link::audio::DEFAULT_MASTER_VOLUME_PCT,
        members,
        spatial_2d: true,
        group_latency_ms: tb520fu_link::audio::DEFAULT_GROUP_LATENCY_MS,
    }
}

fn load_persisted_prefs(cfg_dir: &Path) -> PersistedPrefs {
    let p = cfg_dir.join("cluster.json");
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(mut parsed) = serde_json::from_str::<PersistedPrefs>(&raw) {
            record_matrix_calibrations(&mut parsed);
            if !parsed.drop_shelf_v2_off {
                parsed.drop_shelf_enabled = false;
                parsed.drop_shelf_v2_off = true;
                parsed.shared_version.epoch = unix_ms();
                save_persisted_prefs(cfg_dir, &parsed);
            }
            return parsed;
        }
    }
    PersistedPrefs::default()
}

fn save_persisted_prefs(cfg_dir: &Path, prefs: &PersistedPrefs) {
    let _ = fs::create_dir_all(cfg_dir);
    let dst = cfg_dir.join("cluster.json");
    let tmp = cfg_dir.join(".cluster.json.tmp");
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(tmp, dst);
        }
    }
}

fn next_version(prev: &TopologyVersion, local_id: &str) -> TopologyVersion {
    let now = unix_ms().max(1);
    let epoch = if now > prev.epoch { now } else { prev.epoch + 1 };
    TopologyVersion {
        epoch,
        author: local_id.to_string(),
    }
}

async fn claim_local_cursor_if_needed(core: &Arc<DaemonCore>, mesh: &Arc<MeshRuntime>) {
    // Never steal cursor ownership if we are currently controlling a remote peer OR
    // currently being controlled by a remote peer's mouse (`controlled_by.is_some()`)!
    // Otherwise interacting with a window on this machine via a remote mouse would falsely
    // kick the remote mouse back to its home screen!
    if core.controlling_peer.lock().unwrap().is_some()
        || core.controlled_by.lock().unwrap().is_some()
    {
        return;
    }
    let broadcast = {
        let mut co = core.cursor_owner.lock().unwrap();
        if co.active_node_id == mesh.local.node_id && co.controller_node_id.is_none() {
            None
        } else {
            co.active_node_id = mesh.local.node_id.clone();
            co.controller_node_id = None;
            co.version = next_version(&co.version, &mesh.local.node_id);
            Some(co.clone())
        }
    };
    if let Some(st) = broadcast {
        mesh.send_envelope("*", MeshPayload::CursorOwnerSync(st))
            .await;
    }
}

fn write_active_edges_for_lockscreen(cfg_dir: &Path, segs: &[tb520fu_link::topology::SharedEdgeSegment]) {
    // Write active return sides so `tb520fu-lock` (`ext-session-lock-v1`) knows which screen edges
    // should send `SIGUSR1` to return remote pointer control while locked!
    let mut sides = Vec::new();
    for s in segs {
        let name = s.side.as_str();
        if !sides.contains(&name) {
            sides.push(name);
        }
    }
    let _ = fs::create_dir_all(cfg_dir);
    let _ = fs::write(cfg_dir.join("active-edges.txt"), sides.join("\n"));
}

pub async fn run_mesh_daemon(raw_args: &[String]) -> ! {
    let mut token_file: Option<PathBuf> = None;
    let mut static_seeds: Vec<SocketAddr> = Vec::new();
    let mut tcp_port = DEFAULT_TCP_MESH_PORT;
    let mut udp_port = DEFAULT_UDP_FAST_PORT;

    let mut it = raw_args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--token-file" => {
                if let Some(v) = it.next() {
                    token_file = Some(PathBuf::from(v));
                }
            }
            "--peer" | "--seed" => {
                if let Some(v) = it.next() {
                    if let Ok(sa) = v.parse::<SocketAddr>() {
                        static_seeds.push(SocketAddr::new(sa.ip(), DEFAULT_TCP_MESH_PORT));
                    } else if let Ok(ip) = v.parse::<std::net::IpAddr>() {
                        static_seeds.push(SocketAddr::new(ip, DEFAULT_TCP_MESH_PORT));
                    }
                }
            }
            "--mesh-tcp-port" => {
                if let Some(v) = it.next() {
                    if let Ok(p) = v.parse::<u16>() {
                        tcp_port = p;
                    }
                }
            }
            "--mesh-udp-port" => {
                if let Some(v) = it.next() {
                    if let Ok(p) = v.parse::<u16>() {
                        udp_port = p;
                    }
                }
            }
            _ => {}
        }
    }

    // Stop legacy single-peer `lan-mouse.service` if active so its old 1px barriers don't collide
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "lan-mouse.service"])
        .status();

    let cfg_dir = link_config_dir();
    let psk = match load_psk(token_file, &cfg_dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("tb520fu-clipd [mesh]: token error: {e}");
            std::process::exit(2);
        }
    };
    let local_id = NodeIdentity::load_or_create(&cfg_dir);
    let init_prefs = load_persisted_prefs(&cfg_dir);
    link_log::init(&local_id.node_id, &local_id.display_name);

    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let uid = unsafe { libc::geteuid() };
    let inbox_root = PathBuf::from(&home).join(format!(".cache/tb520fu-link-inbox-{uid}"));
    let _ = fs::create_dir_all(&inbox_root);
    let _ = fs::set_permissions(&inbox_root, fs::Permissions::from_mode(0o700));

    let downloads_inbox = PathBuf::from(&home).join("Downloads/并肩接收");
    let _ = fs::create_dir_all(&downloads_inbox);

    let waydroid_dl_base =
        PathBuf::from(&home).join(".local/share/waydroid/data/media/0/Download");
    let waydroid_downloads = if waydroid_dl_base.is_dir() {
        let sub = waydroid_dl_base.join("并肩接收");
        if fs::create_dir_all(&sub).is_ok() {
            Some(sub)
        } else {
            None
        }
    } else {
        None
    };

    let psk_for_ext = psk.clone();
    let mesh = match spawn_mesh_engine(
        local_id.clone(),
        psk,
        tcp_port,
        udp_port,
        static_seeds,
        init_prefs.wifi_override,
    )
    .await
    {
        Ok(m) => m,
        Err(e) => {
            eprintln!("tb520fu-clipd [mesh]: failed to bind mesh engine: {e}");
            std::process::exit(1);
        }
    };

    // Seed initial local audio sinks into mesh graph state
    {
        let sinks = discover_local_audio_sinks();
        mesh.state.write().unwrap().local_audio_sinks = sinks;
    }

    let audio_engine = AudioEngine::new(mesh.clone());
    let (in_ev_tx, mut in_ev_rx) = tokio::sync::mpsc::unbounded_channel::<InputEngineEvent>();
    let input_handle = spawn_input_engine(mesh.clone(), in_ev_tx);
    input_handle.send(InputCmd::UpdatePrefs {
        edge_locked: init_prefs.edge_locked,
        resistance_px: init_prefs.resistance_px,
        pointer_speed: init_prefs.pointer_speed,
        edge_glow: init_prefs.edge_glow,
        drop_shelf_enabled: init_prefs.drop_shelf_enabled,
        niri_gesture_bridge: init_prefs.niri_gesture_bridge,
        output_filter: init_prefs.output_filter.clone(),
    });

    // Optional tablet-side professional stylus forwarding: when
    // `TB520FU_LINK_STYLUS_TARGET=<peer node id>` (e.g. `laptop` / `workstation`) is set, read
    // `NVTCapacitivePen` evdev frames, translate them to `InputMsg::StylusFrame` and stream them on
    // the UDP input fastpath. The remote PC registers the Wacom-compatible `/dev/uinput` device on
    // first arrival. Unset -> zero threads/activity (default).
    if let Ok(target) = std::env::var("TB520FU_LINK_STYLUS_TARGET") {
        let dst_node = target.trim().to_string();
        if !dst_node.is_empty() {
            let mesh_stylus = mesh.clone();
            let rt_stylus = tokio::runtime::Handle::current();
            let seq = Arc::new(AtomicU32::new(1));
            let _ = tb520fu_link::stylus::spawn_stylus_evdev_source(
                tb520fu_link::stylus::StylusEvdevConfig::default(),
                move |frame| {
                    let seq = seq.fetch_add(1, Ordering::Relaxed);
                    let mut payload = Vec::with_capacity(24);
                    InputMsg::StylusFrame(frame).encode(&mut payload);
                    let mesh = mesh_stylus.clone();
                    let dst = dst_node.clone();
                    rt_stylus.spawn(async move {
                        let _ = mesh.send_udp_to(&dst, UdpChannel::Input, seq, &payload).await;
                    });
                },
            );
        }
    }

    let (local_clip_tx, mut local_clip_rx) =
        tokio::sync::mpsc::unbounded_channel::<LocalClipboardEvent>();
    let wl_clip: Option<Arc<ClipboardHandle>> = match spawn_clipboard_backend(local_clip_tx) {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            eprintln!("tb520fu-clipd [mesh]: clipboard warning: {e}");
            None
        }
    };

    let (tray_act_tx, mut tray_act_rx) =
        tokio::sync::mpsc::unbounded_channel::<TrayQuickAction>();
    let tray_handle = spawn_sni_tray(
        TrayStatusView {
            visible: init_prefs.show_tray_icon,
            peer_count: 0,
            edge_locked: init_prefs.edge_locked,
            speaker_matrix_on: matches!(init_prefs.audio.mode, AudioMode::SpeakerMatrix { .. }),
            wifi_override: init_prefs.wifi_override,
            ext_display_on: false,
            title: "并肩控制台 (独立待命)".into(),
        },
        tray_act_tx,
    );

    let vfs_mount = tb520fu_link::vfs::mother_mount_path(uid);
    let iso_mapper = IsoPathMapper::new(
        PathBuf::from(&home),
        vfs_mount.clone(),
        local_id.display_name.clone(),
    );
    let _ = tb520fu_link::vfs::ensure_mother_entry_symlink(Path::new(&home), &vfs_mount);
    let _ = tb520fu_link::vfs::ensure_local_isopath_symlink(
        Path::new(&home),
        &local_id.display_name,
    );

    let core = Arc::new(DaemonCore {
        config_dir: cfg_dir,
        inbox_root,
        downloads_inbox,
        waydroid_downloads,
        prefs: Mutex::new(init_prefs),
        prefs_save_notify: Notify::new(),
        cached_ifaces: Mutex::new(None),
        controlling_peer: Mutex::new(None),
        controlled_by: Mutex::new(None),
        cursor_owner: Mutex::new(CursorOwnerState {
            active_node_id: local_id.node_id.clone(),
            controller_node_id: None,
            version: TopologyVersion {
                epoch: 1,
                author: local_id.node_id.clone(),
            },
        }),
        clipboard_iso: Mutex::new(ClipboardIsoTranslator::new(
            iso_mapper,
            DEFAULT_ECHO_COOLDOWN,
        )),
        online_hosts_path: default_online_hosts_path(),
        clipboard_ledger_path: default_clipboard_ledger_path(),
        last_remote_digest: Mutex::new(None),
        exports: Mutex::new(VecDeque::new()),
        recent_transfers: Mutex::new(VecDeque::new()),
        tray: Mutex::new(Some(tray_handle)),
        token_seq: Mutex::new(0),
        pending_chunks: Mutex::new(HashMap::new()),
        req_seq: Mutex::new(1),
        cal_running: AtomicBool::new(false),
        cal_sessions: Mutex::new(HashMap::new()),
        acoustic_probe_armed_until: Mutex::new(None),
        psk: psk_for_ext,
        tcp_port,
        ext_display: ExtDisplayEngine::new(input_handle.clone()),
    });
    publish_online_hosts(&core, &mesh);
    ensure_remote_isopath_links(&mesh);

    // Debounced background `cluster.json` writer so rapid slider drags never block on disk fsync/rename!
    {
        let core_c = core.clone();
        tokio::spawn(async move {
            loop {
                core_c.prefs_save_notify.notified().await;
                tokio::time::sleep(Duration::from_millis(240)).await;
                let snap = core_c.prefs.lock().unwrap().clone();
                let dir = core_c.config_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    save_persisted_prefs(&dir, &snap);
                })
                .await;
            }
        });
    }

    eprintln!(
        "tb520fu-clipd [mesh v3]: node={} ({}) online on UDP/{udp_port} TCP/{tcp_port}",
        local_id.display_name, local_id.node_id
    );
    link_log::boundary(
        "daemon",
        "daemon_start",
        format!(
            "node={}({}) udp_port={udp_port} tcp_port={tcp_port} wifi_override={} log_dir={}",
            local_id.display_name,
            local_id.node_id,
             core.prefs.lock().unwrap().wifi_override,
            link_log::active_log_dir().display()
        ),
    );

    // 1. Spawn Local Unix IPC Server (`$XDG_RUNTIME_DIR/tb520fu-link.sock`)
    spawn_local_ipc_server(
        core.clone(),
        mesh.clone(),
        input_handle.clone(),
        audio_engine.clone(),
    );

    // 2. Spawn Local Clipboard -> P2P Broadcast task
    {
        let core_c = core.clone();
        let mesh_c = mesh.clone();
        tokio::spawn(async move {
            while let Some(ev) = local_clip_rx.recv().await {
                claim_local_cursor_if_needed(&core_c, &mesh_c).await;
                broadcast_local_clipboard(&core_c, &mesh_c, ev, "*", false).await;
            }
        });
    }

    // 3. Spawn InputEngineEvent consumer (Wayland outputs changed, rotation, edge-lock hotkey, Drop-Shelf!)
    {
        let core_c = core.clone();
        let mesh_c = mesh.clone();
        let input_c = input_handle.clone();
        let audio_c = audio_engine.clone();
        tokio::spawn(async move {
            while let Some(ev) = in_ev_rx.recv().await {
                match ev {
                    InputEngineEvent::OutputsChanged(outs) => {
                        link_log::info(
                            "input",
                            "outputs_changed",
                            format!("count={}", outs.len()),
                        );
                        let sinks = discover_local_audio_sinks();
                        {
                            let mut g = mesh_c.state.write().unwrap();
                            g.local_outputs = outs;
                            g.local_audio_sinks = sinks;
                        }
                        publish_local_lsa(&mesh_c).await;
                        reconcile_topology_and_audio(&core_c, &mesh_c, &input_c, &audio_c);
                    }
                    InputEngineEvent::EdgeLockToggled(locked) => {
                        link_log::info(
                            "input",
                            "edge_lock_toggled",
                            format!("locked={locked}"),
                        );
                        {
                            let mut p = core_c.prefs.lock().unwrap();
                            p.edge_locked = locked;
                            p.shared_version = next_version(&p.shared_version, &mesh_c.local.node_id);
                            save_persisted_prefs(&core_c.config_dir, &p);
                        }
                        refresh_tray_status(&core_c, &mesh_c);
                    }
                    InputEngineEvent::ActiveControlChanged {
                        controlling_peer,
                        controlled_by,
                    } => {
                        link_log::info(
                            "input",
                            "cursor_control_change",
                            format!(
                                "controlling={} controlled_by={}",
                                controlling_peer.as_deref().unwrap_or("local"),
                                controlled_by.as_deref().unwrap_or("none")
                            ),
                        );
                        let prev_ctrl = {
                            let mut cp = core_c.controlling_peer.lock().unwrap();
                            std::mem::replace(&mut *cp, controlling_peer.clone())
                        };
                        *core_c.controlled_by.lock().unwrap() = controlled_by.clone();

                        let broadcast_state = {
                            let mut co = core_c.cursor_owner.lock().unwrap();
                            if let Some(ref target) = controlling_peer {
                                co.active_node_id = target.clone();
                                co.controller_node_id = Some(mesh_c.local.node_id.clone());
                                co.version = next_version(&co.version, &mesh_c.local.node_id);
                                Some(co.clone())
                            } else if let Some(ref src) = controlled_by {
                                co.active_node_id = mesh_c.local.node_id.clone();
                                co.controller_node_id = Some(src.clone());
                                co.version = next_version(&co.version, &mesh_c.local.node_id);
                                None
                            } else if prev_ctrl.is_some() {
                                // Returning from remote control back to local screen
                                co.active_node_id = mesh_c.local.node_id.clone();
                                co.controller_node_id = None;
                                co.version = next_version(&co.version, &mesh_c.local.node_id);
                                Some(co.clone())
                            } else {
                                None
                            }
                        };
                        if let Some(st) = broadcast_state {
                            mesh_c
                                .send_envelope("*", MeshPayload::CursorOwnerSync(st))
                                .await;
                        }
                    }
                    InputEngineEvent::DropShelfPayload {
                        target_node_id,
                        mime,
                        bytes,
                    } => {
                        input_c.send(InputCmd::ShowOsd {
                            title: "📤 正在通过有线群控投递…".into(),
                            progress_pct: Some(15),
                            duration_ms: 2200,
                        });
                        broadcast_local_clipboard(
                            &core_c,
                            &mesh_c,
                            LocalClipboardEvent { mime, bytes },
                            &target_node_id,
                            true,
                        )
                        .await;
                        input_c.send(InputCmd::ShowOsd {
                            title: "✅ 边缘拖拽投递已就绪".into(),
                            progress_pct: Some(100),
                            duration_ms: 1600,
                        });
                    }
                }
            }
        });
    }

    // 3b. Spawn System Tray (`StatusNotifierItem`) quick action handler
    {
        let core_c = core.clone();
        let mesh_c = mesh.clone();
        let input_c = input_handle.clone();
        let audio_c = audio_engine.clone();
        tokio::spawn(async move {
            while let Some(act) = tray_act_rx.recv().await {
                match act {
                    TrayQuickAction::OpenPanel => spawn_panel_process(),
                    TrayQuickAction::OpenInboxFolder => {
                        let dir = effective_inbox_dir(&core_c);
                        let _ = fs::create_dir_all(&dir);
                        let _ = Command::new("xdg-open").arg(&dir).spawn();
                    }
                    TrayQuickAction::ToggleEdgeLock => {
                        let cur = core_c.prefs.lock().unwrap().edge_locked;
                        let mut patch = tb520fu_link::ipc::SetPrefsPatch::default();
                        patch.edge_locked = Some(!cur);
                        let _ = handle_ipc_req(
                            &core_c,
                            &mesh_c,
                            &input_c,
                            &audio_c,
                            IpcReq::SetPrefs { patch },
                        )
                        .await;
                    }
                    TrayQuickAction::ToggleWifiOverride => {
                        let cur = core_c.prefs.lock().unwrap().wifi_override;
                        let mut patch = tb520fu_link::ipc::SetPrefsPatch::default();
                        patch.wifi_override = Some(!cur);
                        let _ = handle_ipc_req(
                            &core_c,
                            &mesh_c,
                            &input_c,
                            &audio_c,
                            IpcReq::SetPrefs { patch },
                        )
                        .await;
                    }
                    TrayQuickAction::ToggleSpeakerMatrix => {
                        let next_mode = {
                            let p = core_c.prefs.lock().unwrap();
                            if matches!(p.audio.mode, AudioMode::SpeakerMatrix { .. }) {
                                AudioMode::Off
                            } else {
                                restore_or_build_speaker_matrix(&p, &mesh_c)
                            }
                        };
                        let _ = handle_ipc_req(
                            &core_c,
                            &mesh_c,
                            &input_c,
                            &audio_c,
                            IpcReq::SetAudioMode { mode: next_mode },
                        )
                        .await;
                    }
                    TrayQuickAction::ToggleExtDisplay => {
                        let next = !core_c.ext_display.is_active();
                        let _ = handle_ipc_req(
                            &core_c,
                            &mesh_c,
                            &input_c,
                            &audio_c,
                            IpcReq::SetExtDisplay { enabled: next },
                        )
                        .await;
                    }
                }
            }
        });
    }

    // 3b. Periodic local audio sink hotplug watcher (detects newly plugged USB/HDMI/Bluetooth speakers)
    {
        let core_c = core.clone();
        let mesh_c = mesh.clone();
        let audio_c = audio_engine.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(4));
            loop {
                interval.tick().await;
                link_log::housekeep_tick();
                let Ok(sinks) = tokio::task::spawn_blocking(discover_local_audio_sinks).await else {
                    continue;
                };
                let changed = {
                    let mut g = mesh_c.state.write().unwrap();
                    if g.local_audio_sinks != sinks {
                        g.local_audio_sinks = sinks;
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    publish_local_lsa(&mesh_c).await;
                    reconcile_audio_only(&core_c, &mesh_c, &audio_c);
                }
            }
        });
    }

    // 4a. Dedicated sequential TCP Control / Topology / Clipboard worker task so control-plane work
    // NEVER blocks or lags the real-time UDP Input (mouse/keyboard) & UDP Audio fastpath loop!
    let (ctrl_ev_tx, mut ctrl_ev_rx) = tokio::sync::mpsc::unbounded_channel::<MeshEvent>();
    {
        let core_c = core.clone();
        let mesh_c = mesh.clone();
        let input_c = input_handle.clone();
        let audio_c = audio_engine.clone();
        let wl_c = wl_clip.clone();
        tokio::spawn(async move {
            while let Some(ev) = ctrl_ev_rx.recv().await {
                match ev {
                    MeshEvent::TopologyChanged => {
                        reconcile_topology_and_audio(&core_c, &mesh_c, &input_c, &audio_c);
                        publish_online_hosts(&core_c, &mesh_c);
                        ensure_remote_isopath_links(&mesh_c);
                        let (topo, aud) = {
                            let p = core_c.prefs.lock().unwrap();
                            (p.topology.clone(), p.audio.clone())
                        };
                        if !topo.profiles.is_empty() {
                            mesh_c
                                .send_envelope("*", MeshPayload::TopologySync(topo))
                                .await;
                        }
                        if aud.version.epoch > 0 {
                            mesh_c
                                .send_envelope("*", MeshPayload::AudioConfigSync(aud))
                                .await;
                        }
                        let cur_state = core_c.cursor_owner.lock().unwrap().clone();
                        if !cur_state.active_node_id.is_empty() && cur_state.version.epoch > 1 {
                            mesh_c
                                .send_envelope("*", MeshPayload::CursorOwnerSync(cur_state))
                                .await;
                        }
                    }
                    MeshEvent::PeerOffline(pid) => {
                        if core_c.ext_display.active_peer_id().as_deref() == Some(pid.as_str()) {
                            link_log::info(
                                "ext_display",
                                "cable_unplug_autostop",
                                format!("peer={pid}"),
                            );
                            core_c.ext_display.stop();
                        }
                        input_c.send(InputCmd::ForceRelease {
                            peer_id: Some(pid.clone()),
                        });
                        publish_online_hosts(&core_c, &mesh_c);
                        ensure_remote_isopath_links(&mesh_c);
                        {
                            let mut co = core_c.cursor_owner.lock().unwrap();
                            if co.active_node_id == pid
                                || co.controller_node_id.as_deref() == Some(pid.as_str())
                            {
                                co.active_node_id = mesh_c.local.node_id.clone();
                                co.controller_node_id = None;
                                co.version = next_version(&co.version, &mesh_c.local.node_id);
                            }
                        }
                        reconcile_topology_and_audio(&core_c, &mesh_c, &input_c, &audio_c);
                    }
                    MeshEvent::DirectDisplayStream { stream, peer_addr } => {
                        let Some(std_stream) = stream.lock().unwrap().take() else {
                            continue;
                        };
                        let target_ip = canonical_peer_ip(peer_addr.ip());
                        let (peer_node_id, peer_name) = {
                            let g = mesh_c.state.read().unwrap();
                            g.direct_peers
                                .values()
                                .find(|dp| canonical_peer_ip(dp.udp_addr.ip()) == target_ip)
                                .map(|dp| (dp.peer.node_id.clone(), dp.peer.display_name.clone()))
                                .unwrap_or_else(|| {
                                    (format!("wired-{target_ip}"), format!("{target_ip}"))
                                })
                        };
                        input_c.send(InputCmd::ForceRelease {
                            peer_id: Some(peer_node_id.clone()),
                        });
                        let core_end = core_c.clone();
                        let mesh_end = mesh_c.clone();
                        let input_end = input_c.clone();
                        let audio_end = audio_c.clone();
                        let on_ended: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                            reconcile_topology_and_audio(
                                &core_end, &mesh_end, &input_end, &audio_end,
                            );
                        });
                        // `DirectDisplayStream` is only emitted after the mesh
                        // listener has completed PSK HMAC auth + wifi/interface ownership.
                        core_c.ext_display.accept_viewer_stream_authenticated(
                            std_stream,
                            peer_addr,
                            peer_node_id,
                            peer_name,
                            on_ended,
                        );
                        reconcile_topology_and_audio(&core_c, &mesh_c, &input_c, &audio_c);
                    }
                    MeshEvent::Envelope(env) => {
                        handle_mesh_envelope(
                            core_c.clone(),
                            mesh_c.clone(),
                            input_c.clone(),
                            audio_c.clone(),
                            wl_c.clone(),
                            env,
                        )
                        .await;
                    }
                    MeshEvent::UdpPayload { .. } => {}
                }
            }
        });
    }

    // 4b. Lock-free Real-Time UDP Fastpath consumer (Input & Audio never await control/disk/subprocess work!)
    let mut mesh_rx = mesh.events_tx.subscribe();
    let mut sigusr1 = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1()).ok();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            ev_res = mesh_rx.recv() => {
                let ev = match ev_res {
                    Ok(e) => e,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        eprintln!("tb520fu-clipd[mesh]: UDP event bus lagged, dropped {skipped} frames");
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        eprintln!("tb520fu-clipd[mesh]: UDP event bus closed, shutting down cleanly");
                        link_log::boundary("daemon", "daemon_stop", "reason=event_bus_closed");
                        core.ext_display.stop();
                        audio_engine.shutdown();
                        let _ = link_log::flush_now();
                        let _ = fs::remove_file(runtime_sock_path());
                        std::process::exit(1);
                    }
                };
                match ev {
                    MeshEvent::UdpPayload { src_node_id, chan, payload, .. } => {
                        match chan {
                            UdpChannel::Input => {
                                if let Some(msg) = InputMsg::decode(&payload) {
                                    input_handle.send(InputCmd::NetworkInput { src_node_id, msg });
                                }
                            }
                            UdpChannel::Audio => {
                                audio_engine.on_incoming_audio_packet(&src_node_id, &payload);
                            }
                            UdpChannel::PtpClock => {}
                        }
                    }
                    other => {
                        let _ = ctrl_ev_tx.send(other);
                    }
                }
            }
            _ = async {
                if let Some(ref mut s) = sigusr1 {
                    s.recv().await
                } else {
                    std::future::pending().await
                }
            } => {
                // `tb520fu-lock` (`ext-session-lock-v1`) hit screen edge -> return remote cursor!
                link_log::info("input", "cursor_force_release", "reason=sigusr1_lockscreen");
                input_handle.send(InputCmd::ForceRelease { peer_id: None });
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await
                } else {
                    std::future::pending().await
                }
            } => {
                link_log::boundary("daemon", "daemon_stop", "signal=SIGTERM");
                core.ext_display.stop();
                audio_engine.shutdown();
                let _ = link_log::flush_now();
                let _ = fs::remove_file(runtime_sock_path());
                std::process::exit(0);
            }
            _ = tokio::signal::ctrl_c() => {
                link_log::boundary("daemon", "daemon_stop", "signal=SIGINT");
                core.ext_display.stop();
                audio_engine.shutdown();
                let _ = link_log::flush_now();
                let _ = fs::remove_file(runtime_sock_path());
                std::process::exit(0);
            }
        }
    }
}

fn collect_online_screen_nodes(mesh: &Arc<MeshRuntime>) -> Vec<NodeScreenInfo> {
    let g = mesh.state.read().unwrap();
    let mut nodes = Vec::new();
    let local_outs = if g.local_outputs.is_empty() {
        vec![OutputGeom::new("Screen-1", 0, 0, 1600, 1000, 1000)]
    } else {
        g.local_outputs.clone()
    };
    nodes.push(NodeScreenInfo {
        node_id: mesh.local.node_id.clone(),
        display_name: mesh.local.display_name.clone(),
        outputs: local_outs,
    });

    for peer_id in g.routes.keys() {
        if peer_id == &mesh.local.node_id {
            continue;
        }
        if let Some(lsa) = g.lsdb.get(peer_id) {
            let outs = if lsa.outputs.is_empty() {
                vec![OutputGeom::new("Screen-1", 0, 0, 1600, 1000, 1000)]
            } else {
                lsa.outputs.clone()
            };
            nodes.push(NodeScreenInfo {
                node_id: lsa.node_id.clone(),
                display_name: lsa.display_name.clone(),
                outputs: outs,
            });
        }
    }
    nodes
}

fn apply_reconciled_audio(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    audio_engine: &Arc<AudioEngine>,
    online_screens: &[NodeScreenInfo],
    rects: &[tb520fu_link::topology::ResolvedNodeRect],
    audio_cfg: &AudioClusterConfig,
) {
    let online_ids: Vec<String> = online_screens.iter().map(|n| n.node_id.clone()).collect();
    let effective_audio = sanitize_audio_for_online(audio_cfg, &online_ids);
    let member_ids: Vec<String> = match &effective_audio.mode {
        AudioMode::SpeakerMatrix { members, .. } => {
            members.iter().map(|m| m.node_id.clone()).collect()
        }
        _ => Vec::new(),
    };
    let gains = compute_spatial_stereo_gains(rects, &member_ids);
    let my_gain = gains.get(&mesh.local.node_id).copied().unwrap_or((1.0, 1.0));
    audio_engine.apply_config(&effective_audio, my_gain);
    refresh_tray_status(core, mesh);
}

/// Pure audio-only reconciliation (`SetAudioMode`, `AudioConfigSync`, sink hotplug):
/// NEVER sends `InputCmd::UpdateTopology` or touches Wayland layer-shell edge barriers!
fn reconcile_audio_only(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    audio_engine: &Arc<AudioEngine>,
) {
    let online_screens = collect_online_screen_nodes(mesh);
    let (rects, audio_cfg) = {
        let p = core.prefs.lock().unwrap();
        (
            p.topology.resolve_for_online_nodes(&online_screens),
            p.audio.clone(),
        )
    };
    apply_reconciled_audio(core, mesh, audio_engine, &online_screens, &rects, &audio_cfg);
}

fn reconcile_topology_and_audio(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    input_handle: &InputEngineHandle,
    audio_engine: &Arc<AudioEngine>,
) {
    let online_screens = collect_online_screen_nodes(mesh);
    let peer_names: HashMap<String, String> = online_screens
        .iter()
        .map(|n| (n.node_id.clone(), n.display_name.clone()))
        .collect();

    let (rects, audio_cfg) = {
        let p = core.prefs.lock().unwrap();
        (
            p.topology.resolve_for_online_nodes(&online_screens),
            p.audio.clone(),
        )
    };

    let mut segs = compute_shared_edges_for_node(&rects, &mesh.local.node_id);
    if let Some(disp_peer) = core.ext_display.active_peer_id() {
        // Suppress P2P edge barrier toward the peer currently acting as our native Virtual-TB520FU monitor
        segs.retain(|s| s.peer_node_id != disp_peer);
    }
    write_active_edges_for_lockscreen(&core.config_dir, &segs);
    input_handle.send(InputCmd::UpdateTopology {
        segments: segs,
        peer_names,
    });

    apply_reconciled_audio(core, mesh, audio_engine, &online_screens, &rects, &audio_cfg);
}

fn refresh_tray_status(core: &Arc<DaemonCore>, mesh: &Arc<MeshRuntime>) {
    let peer_count = mesh
        .state
        .read()
        .unwrap()
        .routes
        .keys()
        .filter(|id| *id != &mesh.local.node_id)
        .count();
    let (visible, edge_locked, speaker_matrix_on, wifi_override) = {
        let p = core.prefs.lock().unwrap();
        (
            p.show_tray_icon,
            p.edge_locked,
            matches!(p.audio.mode, AudioMode::SpeakerMatrix { .. }),
            p.wifi_override,
        )
    };
    let ext_display_on = core.ext_display.is_active();
    let title = if ext_display_on {
        format!("并肩控制台 (有线副屏运行中 · {peer_count} 台在线)")
    } else if edge_locked {
        format!("并肩控制台 (已锁边 · {peer_count} 台在线)")
    } else if peer_count > 0 {
        format!("并肩控制台 ({peer_count} 台设备在线)")
    } else {
        "并肩控制台 (独立待命)".to_string()
    };
    if let Some(ref th) = *core.tray.lock().unwrap() {
        th.update(TrayStatusView {
            visible,
            peer_count,
            edge_locked,
            speaker_matrix_on,
            wifi_override,
            ext_display_on,
            title,
        });
    }
}

fn effective_inbox_dir(core: &DaemonCore) -> PathBuf {
    let custom = core.prefs.lock().unwrap().custom_inbox_dir.trim().to_string();
    if !custom.is_empty() {
        let p = PathBuf::from(&custom);
        if p.is_absolute() {
            return p;
        }
    }
    core.downloads_inbox.clone()
}

fn record_transfer(
    core: &DaemonCore,
    direction: &str,
    peer_name: &str,
    summary: String,
    size_bytes: u64,
    saved_path: String,
) {
    link_log::info(
        "clip",
        "transfer_done",
        format!(
            "dir={direction} peer={peer_name} bytes={size_bytes} summary={summary} saved={saved_path}"
        ),
    );
    let secs = (tb520fu_link::mesh::unix_ms() / 1000) % 86400;
    let h = (secs / 3600 + 8) % 24;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    let rec = TransferRecord {
        ts_hms: format!("{h:02}:{m:02}:{s:02}"),
        direction: direction.to_string(),
        peer_name: peer_name.to_string(),
        summary,
        size_bytes,
        saved_path,
    };
    let mut q = core.recent_transfers.lock().unwrap();
    q.push_front(rec);
    while q.len() > 20 {
        q.pop_back();
    }
}

fn peer_display_name(mesh: &MeshRuntime, peer_id: &str) -> String {
    if peer_id == "*" {
        return "全网节点".into();
    }
    mesh.state
        .read()
        .unwrap()
        .lsdb
        .get(peer_id)
        .map(|l| l.display_name.clone())
        .unwrap_or_else(|| peer_id.to_string())
}

/// Maintain `~/并肩/<remote-node>` symlinks pointing at the mother FUSE mount and the
/// hidden mother mount entry, so universal paths resolve on this machine.
fn ensure_remote_isopath_links(mesh: &Arc<MeshRuntime>) {
    let Ok(home) = std::env::var("HOME") else { return };
    if home.is_empty() {
        return;
    }
    let uid = unsafe { libc::geteuid() };
    let mount_path = tb520fu_link::vfs::mother_mount_path(uid);
    let remote_names: Vec<String> = {
        let g = mesh.state.read().unwrap();
        g.routes
            .keys()
            .filter_map(|node_id| {
                g.lsdb
                    .get(node_id)
                    .map(|l| l.display_name.clone())
                    .or_else(|| g.direct_peers.get(node_id).map(|d| d.peer.display_name.clone()))
            })
            .collect()
    };
    let _ = tb520fu_link::isopath::ensure_isopath_node_symlinks(
        Path::new(&home),
        &mount_path,
        &mesh.local.display_name,
        &remote_names,
    );
}

/// Publish the shared online-host table for `tb520fu-kdeconnect` dual-path clipboard skip.
fn publish_online_hosts(core: &Arc<DaemonCore>, mesh: &Arc<MeshRuntime>) {
    let (local_id, nodes, identities) = {
        let g = mesh.state.read().unwrap();
        let mut nodes = Vec::new();
        let mut identities = Vec::new();
        for node_id in g.routes.keys() {
            if node_id == &mesh.local.node_id {
                continue;
            }
            let display = g
                .lsdb
                .get(node_id)
                .map(|l| l.display_name.clone())
                .unwrap_or_else(|| node_id.clone());
            let mut ips = Vec::new();
            if let Some(dp) = g.direct_peers.get(node_id) {
                ips.push(dp.udp_addr.ip().to_string());
            }
            if let Some(route) = g.routes.get(node_id) {
                if let Some(dp) = g.direct_peers.get(&route.next_hop_node_id) {
                    ips.push(dp.udp_addr.ip().to_string());
                }
            }
            ips.sort();
            ips.dedup();
            nodes.push(NodeShare {
                node_id: node_id.clone(),
                display_name: display.clone(),
                home: String::new(),
                extra_disks: Vec::new(),
                online: true,
            });
            identities.push((node_id.clone(), vec![display], ips));
        }
        (mesh.local.node_id.clone(), nodes, identities)
    };
    let table = OnlineHostTable::from_node_shares(&local_id, &nodes, &identities, now_ms());
    let _ = table.write_to_path(&core.online_hosts_path);
}

fn sanitize_audio_for_online(cfg: &AudioClusterConfig, online_ids: &[String]) -> AudioClusterConfig {
    let mut out = cfg.clone();
    match &out.mode {
        AudioMode::Off => {}
        AudioMode::SinkRoute { target_node_id, .. } => {
            if !online_ids.contains(target_node_id) {
                out.mode = AudioMode::Off;
            }
        }
        AudioMode::SpeakerMatrix {
            source_node_id,
            master_volume_pct,
            members,
            spatial_2d,
            group_latency_ms,
        } => {
            let src_ok = source_node_id.is_empty()
                || source_node_id == "*"
                || online_ids.contains(source_node_id);
            if !src_ok {
                out.mode = AudioMode::Off;
            } else {
                let alive: Vec<_> = members
                    .iter()
                    .filter(|m| online_ids.contains(&m.node_id))
                    .cloned()
                    .collect();
                if alive.is_empty() {
                    out.mode = AudioMode::Off;
                } else {
                    out.mode = AudioMode::SpeakerMatrix {
                        source_node_id: source_node_id.clone(),
                        master_volume_pct: *master_volume_pct,
                        members: alive,
                        spatial_2d: *spatial_2d,
                        group_latency_ms: *group_latency_ms,
                    };
                }
            }
        }
    }
    out
}

async fn broadcast_local_clipboard(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    ev: LocalClipboardEvent,
    target_dst: &str,
    auto_drop_shelf: bool,
) {
    if ev.mime == "text/uri-list" || ev.mime == "x-special/gnome-copied-files" {
        let paths = parse_uri_list(&ev.bytes);
        if paths.is_empty() {
            return;
        }
        let token = {
            let mut seq = core.token_seq.lock().unwrap();
            *seq += 1;
            format!("{:x}-{:x}", tb520fu_link::mesh::unix_ms(), *seq)
        };
        let Some((manifest, map)) = build_file_manifest(&paths, token.clone()) else {
            return;
        };
        let digest = manifest_digest(&manifest);
        if !auto_drop_shelf {
            let last = core.last_remote_digest.lock().unwrap();
            if last.as_deref() == Some(digest.as_str()) {
                return;
            }
        }
        {
            let mut q = core.exports.lock().unwrap();
            q.push_back((token.clone(), map));
            while q.len() > 8 {
                q.pop_front();
            }
        }
        let summary_title = manifest
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| "文件批次".into());
        let total_b = manifest.total_bytes;
        let entries: Vec<MeshFileEntry> = manifest
            .entries
            .into_iter()
            .map(|e| MeshFileEntry {
                rel_path: e.rel_path,
                size: e.size,
                is_dir: e.is_dir,
            })
            .collect();
        mesh.send_envelope(
            target_dst,
            MeshPayload::Transfer(TransferMsg::FileManifestOffer {
                digest,
                token,
                roots: manifest.roots,
                entries,
                total_bytes: total_b,
                auto_drop_shelf,
            }),
        )
        .await;
        record_transfer(
            core,
            "out",
            &peer_display_name(mesh, target_dst),
            if auto_drop_shelf {
                format!("边缘投递: {summary_title}")
            } else {
                format!("剪贴板文件: {summary_title}")
            },
            total_b,
            String::new(),
        );
        return;
    }

    let norm_mime = if ev.mime.starts_with("text/plain") || ev.mime == "UTF8_STRING" {
        "text/plain;charset=utf-8".to_string()
    } else {
        ev.mime
    };
    let is_text = norm_mime.starts_with("text/plain");
    let raw_text_bytes = if is_text { ev.bytes.clone() } else { Vec::new() };
    let mut send_bytes = ev.bytes;
    if is_text {
        if let Ok(raw_text) = String::from_utf8(send_bytes.clone()) {
            let translated = core
                .clipboard_iso
                .lock()
                .unwrap()
                .on_local_clipboard(&raw_text, Instant::now());
            match translated {
                Some(wire) => send_bytes = wire.into_bytes(),
                None => return,
            }
        }
    }
    let digest = blob_digest(&norm_mime, &send_bytes);
    if !auto_drop_shelf {
        let last = core.last_remote_digest.lock().unwrap();
        if last.as_deref() == Some(digest.as_str()) {
            return;
        }
    }
    if is_text {
        let now = now_ms();
        let mut ledger = ClipboardLedger::load_from_path(&core.clipboard_ledger_path);
        let translated_digest = digest_hex(&send_bytes);
        let raw_digest = digest_hex(&raw_text_bytes);
        // Symmetric with KDE Connect's should_suppress_kdeconnect_clipboard: skip re-broadcasting
        // text that another backend (KDE Connect) just delivered.
        if should_suppress_link_clipboard(&mut ledger, &translated_digest, now)
            || should_suppress_link_clipboard(&mut ledger, &raw_digest, now)
        {
            return;
        }
        let _ = record_clipboard_origin(
            &core.clipboard_ledger_path,
            &translated_digest,
            "link",
            now,
        );
    }
    mesh.send_envelope(
        target_dst,
        MeshPayload::Transfer(TransferMsg::ClipboardBlob {
            mime: norm_mime,
            digest,
            bytes: send_bytes,
        }),
    )
    .await;
}

async fn handle_mesh_envelope(
    core: Arc<DaemonCore>,
    mesh: Arc<MeshRuntime>,
    input_handle: InputEngineHandle,
    audio_engine: Arc<AudioEngine>,
    wl_clip: Option<Arc<ClipboardHandle>>,
    env: MeshEnvelope,
) {
    match env.payload {
        MeshPayload::LinkState(_) => {}
        MeshPayload::TopologySync(remote_topo) => {
            let updated = {
                let mut p = core.prefs.lock().unwrap();
                let ch = p.topology.merge_from(&remote_topo);
                if ch {
                    save_persisted_prefs(&core.config_dir, &p);
                }
                ch
            };
            if updated {
                reconcile_topology_and_audio(&core, &mesh, &input_handle, &audio_engine);
            }
        }
        MeshPayload::AudioConfigSync(remote_aud) => {
            let updated = {
                let mut p = core.prefs.lock().unwrap();
                let ch = p.audio.merge_from(&remote_aud);
                if ch {
                    record_matrix_calibrations(&mut p);
                }
                ch
            };
            if updated {
                core.prefs_save_notify.notify_one();
                reconcile_audio_only(&core, &mesh, &audio_engine);
            }
        }
        MeshPayload::AudioTestClap => {
            play_sync_test_clap();
        }
        MeshPayload::AcousticProbeStart(req) => {
            // never open the local microphone on an unsolicited remote request unless
            // a local user-authorized calibration / speaker-matrix setup window is active.
            if !is_local_acoustic_probe_authorized(&core) {
                link_log::warn(
                    "audio",
                    "acoustic_probe_rejected",
                    format!(
                        "peer={} session={} err=local_calibration_not_armed",
                        env.src_node, req.session_id
                    ),
                );
                let rep = AcousticProbeReport {
                    session_id: req.session_id,
                    recorder_node_id: mesh.local.node_id.clone(),
                    recorder_name: mesh.local.display_name.clone(),
                    mic_description: String::new(),
                    ok: false,
                    error: "本机未开启声学校准授权窗口（请先在本机开启多扬声器矩阵或点击测试音以授权麦克风采样）".into(),
                    ..Default::default()
                };
                mesh.send_envelope(&req.requester_node_id, MeshPayload::AcousticProbeDone(rep))
                    .await;
                return;
            }
            let mesh_c = mesh.clone();
            tokio::spawn(async move {
                let my_id = mesh_c.local.node_id.clone();
                let my_name = mesh_c.local.display_name.clone();
                let session_id = req.session_id;
                let requester = req.requester_node_id;
                let num_spk = req.num_speakers;
                // clamp capture duration to 250 ms ..= 10 s.
                let dur_ms = req.duration_ms.clamp(250, 10_000);
                let rep = tokio::task::spawn_blocking(move || {
                    record_and_analyze_local_mic(session_id, &my_id, &my_name, num_spk, dur_ms)
                })
                .await
                .unwrap_or_else(|e| AcousticProbeReport {
                    session_id,
                    recorder_node_id: mesh_c.local.node_id.clone(),
                    recorder_name: mesh_c.local.display_name.clone(),
                    mic_description: String::new(),
                    ok: false,
                    error: format!("声学任务异常: {e}"),
                    ..Default::default()
                });
                mesh_c
                    .send_envelope(&requester, MeshPayload::AcousticProbeDone(rep))
                    .await;
            });
        }
        MeshPayload::AcousticProbeDone(rep) => {
            let tx_opt = core
                .cal_sessions
                .lock()
                .unwrap()
                .get(&rep.session_id)
                .cloned();
            if let Some(tx) = tx_opt {
                let _ = tx.send(rep);
            }
        }
        MeshPayload::CursorOwnerSync(remote_cur) => {
            let accepted = {
                let mut co = core.cursor_owner.lock().unwrap();
                if remote_cur.version > co.version {
                    *co = remote_cur.clone();
                    true
                } else {
                    false
                }
            };
            if accepted && remote_cur.controller_node_id.is_none() {
                // Another peer reported direct local mouse/UI activity; if we are currently locking
                // that peer remotely, release our outgoing capture cleanly so two mice don't fight!
                let cur_ctrl = core.controlling_peer.lock().unwrap().clone();
                if cur_ctrl.as_deref() == Some(remote_cur.active_node_id.as_str())
                    && remote_cur.active_node_id != mesh.local.node_id
                {
                    input_handle.send(InputCmd::ForceRelease {
                        peer_id: Some(remote_cur.active_node_id),
                    });
                }
            }
        }
        MeshPayload::Transfer(TransferMsg::ClipboardBlob {
            mime,
            digest,
            mut bytes,
        }) => {
            let peer_nm = peer_display_name(&mesh, &env.src_node);
            let is_text = !mime.starts_with("image/");
            if is_text {
                if let Ok(raw_text) = String::from_utf8(bytes.clone()) {
                    let translated = core
                        .clipboard_iso
                        .lock()
                        .unwrap()
                        .on_remote_clipboard(&raw_text, Instant::now());
                    match translated {
                        Some(local_text) => bytes = local_text.into_bytes(),
                        None => return,
                    }
                }
                let _ = record_clipboard_origin(
                    &core.clipboard_ledger_path,
                    &digest_hex(&bytes),
                    "link",
                    now_ms(),
                );
            }
            *core.last_remote_digest.lock().unwrap() = Some(digest);
            let sz = bytes.len() as u64;
            if let Some(ref wl) = wl_clip {
                if mime.starts_with("image/") {
                    let saved = mirror_image_to_android(&core, &mime, &bytes).unwrap_or_default();
                    record_transfer(&core, "in", &peer_nm, format!("剪贴板图片 ({mime})"), sz, saved);
                    wl.set_remote(RemoteClipboard::Image {
                        mime,
                        bytes: Arc::new(bytes),
                    });
                } else {
                    record_transfer(&core, "in", &peer_nm, "跨机剪贴板文本".into(), sz, String::new());
                    wl.set_remote(RemoteClipboard::Text {
                        bytes: Arc::new(bytes),
                    });
                }
            }
        }
        MeshPayload::Transfer(TransferMsg::FileManifestOffer {
            digest,
            token,
            roots,
            entries,
            total_bytes,
            auto_drop_shelf,
        }) => {
            let candidate = FileManifest {
                token,
                roots,
                entries: entries
                    .into_iter()
                    .map(|e| FileEntry {
                        rel_path: e.rel_path,
                        size: e.size,
                        is_dir: e.is_dir,
                    })
                    .collect(),
                total_bytes,
            };
            // strictly validate batch token (`[A-Za-z0-9_-]{1,64}`), relative paths,
            // and byte quotas BEFORE storing digest, auto-pulling, or offering to Wayland.
            if let Err(reason) = validate_incoming_manifest(&candidate) {
                link_log::warn(
                    "clip",
                    "manifest_rejected",
                    format!("peer={} err={reason}", env.src_node),
                );
                return;
            }
            *core.last_remote_digest.lock().unwrap() = Some(digest);
            let manifest = Arc::new(candidate);
            let src_peer = env.src_node.clone();

            if auto_drop_shelf {
                // Immediately download Drop-Shelf files into `~/Downloads/并肩接收/` + Android `/sdcard/Download/并肩接收/` with live Progress OSD!
                let core_dl = core.clone();
                let mesh_dl = mesh.clone();
                let input_dl = input_handle.clone();
                let wl_dl = wl_clip.clone();
                tokio::spawn(async move {
                    match pull_manifest_over_mesh(
                        &core_dl,
                        &mesh_dl,
                        &input_dl,
                        &src_peer,
                        &manifest,
                        true,
                    )
                    .await
                    {
                        Ok(paths) => {
                            if let Some(ref wl) = wl_dl {
                                let cached = Arc::new(Mutex::new(Some(paths.clone())));
                                let p_clone = paths;
                                let mat: MaterializeFn = Arc::new(move |_| Ok(p_clone.clone()));
                                wl.set_remote(RemoteClipboard::Files {
                                    manifest,
                                    cached,
                                    materialize: mat,
                                });
                            }
                            let msg = if core_dl.waydroid_downloads.is_some() {
                                "📥 已接收投递文件（同步至下载与安卓 Download）"
                            } else {
                                "📥 已接收投递文件至 ~/Downloads/并肩接收"
                            };
                            input_dl.send(InputCmd::ShowOsd {
                                title: msg.into(),
                                progress_pct: Some(100),
                                duration_ms: 2600,
                            });
                        }
                        Err(e) => {
                            input_dl.send(InputCmd::ShowOsd {
                                title: format!("接收文件失败: {e}"),
                                progress_pct: None,
                                duration_ms: 2600,
                            });
                        }
                    }
                });
            } else if let Some(ref wl) = wl_clip {
                let core_c = core.clone();
                let mesh_c = mesh.clone();
                let input_c = input_handle.clone();
                let rt_handle = tokio::runtime::Handle::current();
                let mat: MaterializeFn = Arc::new(move |m: &FileManifest| {
                    rt_handle.block_on(pull_manifest_over_mesh(
                        &core_c, &mesh_c, &input_c, &src_peer, m, false,
                    ))
                });
                wl.set_remote(RemoteClipboard::Files {
                    manifest,
                    cached: Arc::new(Mutex::new(None)),
                    materialize: mat,
                });
            }
        }
        MeshPayload::Transfer(TransferMsg::FileFetchReq {
            req_id,
            token,
            rel_path,
            offset,
            max_len,
        }) => {
            let reply_dst = env.src_node;
            let real_path = {
                let q = core.exports.lock().unwrap();
                q.iter()
                    .rev()
                    .find(|(t, _)| t == &token)
                    .and_then(|(_, m)| m.get(&rel_path).cloned())
            };
            let payload = tokio::task::spawn_blocking(move || {
                let Some(path) = real_path else {
                    return MeshPayload::Transfer(TransferMsg::FileFetchChunk {
                        req_id,
                        token,
                        rel_path,
                        offset,
                        total_size: 0,
                        eof: true,
                        error: Some("export expired or not found".into()),
                        data: Vec::new(),
                    });
                };
                match fs::File::open(&path) {
                    Ok(mut f) => {
                        let total_size = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if f.seek(SeekFrom::Start(offset)).is_err() {
                            return MeshPayload::Transfer(TransferMsg::FileFetchChunk {
                                req_id,
                                token,
                                rel_path,
                                offset,
                                total_size,
                                eof: true,
                                error: Some("seek failed".into()),
                                data: Vec::new(),
                            });
                        }
                        let cap = (max_len as usize).clamp(4096, FILE_CHUNK_BYTES);
                        let mut buf = vec![0u8; cap];
                        let n = f.read(&mut buf).unwrap_or(0);
                        buf.truncate(n);
                        let eof = n == 0 || (offset + n as u64) >= total_size;
                        MeshPayload::Transfer(TransferMsg::FileFetchChunk {
                            req_id,
                            token,
                            rel_path,
                            offset,
                            total_size,
                            eof,
                            error: None,
                            data: buf,
                        })
                    }
                    Err(e) => MeshPayload::Transfer(TransferMsg::FileFetchChunk {
                        req_id,
                        token,
                        rel_path,
                        offset,
                        total_size: 0,
                        eof: true,
                        error: Some(format!("open error: {e}")),
                        data: Vec::new(),
                    }),
                }
            })
            .await
            .unwrap();
            mesh.send_envelope(&reply_dst, payload).await;
        }
        MeshPayload::Transfer(TransferMsg::FileFetchChunk {
            req_id,
            total_size,
            eof,
            error,
            data,
            ..
        }) => {
            if let Some(tx) = core.pending_chunks.lock().unwrap().remove(&req_id) {
                let _ = tx.send(ChunkReply {
                    total_size,
                    eof,
                    error,
                    data,
                });
            }
        }
        MeshPayload::ExtDisplayControl { enable } => {
            if !enable {
                if core.ext_display.active_peer_id().as_deref() == Some(env.src_node.as_str())
                    || core.ext_display.is_active()
                {
                    core.ext_display.stop();
                    reconcile_topology_and_audio(&core, &mesh, &input_handle, &audio_engine);
                }
            } else if cfg!(target_arch = "x86_64") {
                if let Some((peer, udp_addr, _ifname)) =
                    mesh.find_direct_wired_peer(Some(&env.src_node))
                {
                    let target_addr = peer_tcp_target_addr(udp_addr, core.tcp_port);
                    input_handle.send(InputCmd::ForceRelease {
                        peer_id: Some(peer.node_id.clone()),
                    });
                    let core_end = core.clone();
                    let mesh_end = mesh.clone();
                    let input_end = input_handle.clone();
                    let audio_end = audio_engine.clone();
                    let on_ended: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        reconcile_topology_and_audio(
                            &core_end, &mesh_end, &input_end, &audio_end,
                        );
                    });
                    let ext = core.ext_display.clone();
                    let psk = core.psk.clone();
                    let pid = peer.node_id.clone();
                    let pname = peer.display_name.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        ext.start_host_to_peer(pid, pname, target_addr, psk, on_ended)
                    })
                    .await;
                    match res {
                        Ok(Ok(())) => {
                            reconcile_topology_and_audio(
                                &core,
                                &mesh,
                                &input_handle,
                                &audio_engine,
                            );
                        }
                        Ok(Err(e)) => {
                            link_log::warn(
                                "ext_display",
                                "remote_start_failed",
                                format!("peer={} err={e}", peer.node_id),
                            );
                        }
                        Err(e) => {
                            link_log::warn(
                                "ext_display",
                                "remote_start_join_err",
                                format!("err={e}"),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// enforce strict per-entry and per-batch byte bounds on incoming `FileFetchChunk` replies.
fn check_chunk_quota(
    offset: u64,
    done_bytes: u64,
    chunk_len: usize,
    eof: bool,
    declared_entry_size: u64,
    declared_batch_total: u64,
) -> Result<(u64, u64), &'static str> {
    if chunk_len == 0 && !eof {
        return Err("empty non-EOF file chunk");
    }
    let next_off = offset
        .checked_add(chunk_len as u64)
        .ok_or("file chunk offset overflow")?;
    let next_done = done_bytes
        .checked_add(chunk_len as u64)
        .ok_or("batch total bytes overflow")?;
    let hard_batch_cap = declared_batch_total.min(MAX_MANIFEST_TOTAL_BYTES);
    if next_off > declared_entry_size || next_done > hard_batch_cap {
        return Err("remote file chunk exceeded declared manifest size");
    }
    Ok((next_off, next_done))
}

/// create a `0600` `O_NOFOLLOW` `create_new` temporary `.part` file, refusing symlinks on `dst`.
fn create_part_file_nofollow(dst: &Path, nonce: u64) -> Result<(PathBuf, fs::File), String> {
    if fs::symlink_metadata(dst).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("refusing symlink destination {}", dst.display()));
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", dst.display()))?;
    let fname = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let tmp = parent.join(format!(".{fname}.part.{}.{nonce}", std::process::id()));
    let f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("create_new part {}: {e}", tmp.display()))?;
    Ok((tmp, f))
}

async fn pull_manifest_over_mesh(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    input_handle: &InputEngineHandle,
    src_peer: &str,
    manifest: &FileManifest,
    to_downloads: bool,
) -> Result<Vec<PathBuf>, String> {
    // re-verify manifest token (`[A-Za-z0-9_-]{1,64}`), paths, and totals before path join.
    validate_incoming_manifest(manifest).map_err(String::from)?;

    let base_dir = if to_downloads {
        effective_inbox_dir(core)
    } else {
        core.inbox_root.join(&manifest.token)
    };
    if fs::symlink_metadata(&base_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("refusing symlink inbox directory {}", base_dir.display()));
    }
    fs::create_dir_all(&base_dir).map_err(|e| format!("mkdir {}: {e}", base_dir.display()))?;

    let total_batch = manifest.total_bytes.max(1);
    let mut done_bytes = 0u64;
    let mut last_osd = Instant::now() - Duration::from_secs(1);

    for entry in &manifest.entries {
        let Some(rel) = sanitize_rel_path(&entry.rel_path) else {
            return Err(format!("unsafe path {}", entry.rel_path));
        };
        let dst = base_dir.join(&rel);
        if entry.is_dir {
            if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("refusing symlink directory {}", dst.display()));
            }
            fs::create_dir_all(&dst).map_err(|e| format!("mkdir: {e}"))?;
            continue;
        }
        if let Some(p) = dst.parent() {
            if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(format!("refusing symlink parent {}", p.display()));
            }
            fs::create_dir_all(p).map_err(|e| format!("mkdir parent: {e}"))?;
        }
        let part_nonce = {
            let mut g = core.req_seq.lock().unwrap();
            *g += 1;
            *g
        };
        let (tmp, mut out_f) = create_part_file_nofollow(&dst, part_nonce)?;
        let mut offset = 0u64;

        loop {
            let req_id = {
                let mut g = core.req_seq.lock().unwrap();
                *g += 1;
                *g
            };
            let (tx, rx) = oneshot::channel();
            core.pending_chunks.lock().unwrap().insert(req_id, tx);

            mesh.send_envelope(
                src_peer,
                MeshPayload::Transfer(TransferMsg::FileFetchReq {
                    req_id,
                    token: manifest.token.clone(),
                    rel_path: entry.rel_path.clone(),
                    offset,
                    max_len: FILE_CHUNK_BYTES as u32,
                }),
            )
            .await;

            let reply = match tokio::time::timeout(Duration::from_secs(15), rx).await {
                Ok(Ok(r)) => r,
                _ => {
                    core.pending_chunks.lock().unwrap().remove(&req_id);
                    let _ = fs::remove_file(&tmp);
                    link_log::warn(
                        "clip",
                        "transfer_err",
                        format!(
                            "peer={src_peer} token={} file={} offset={offset} err=chunk_fetch_timeout_15s",
                            manifest.token, entry.rel_path
                        ),
                    );
                    return Err("chunk fetch timeout".into());
                }
            };
            if let Some(err) = reply.error {
                let _ = fs::remove_file(&tmp);
                link_log::warn(
                    "clip",
                    "transfer_err",
                    format!(
                        "peer={src_peer} token={} file={} offset={offset} err={err}",
                        manifest.token, entry.rel_path
                    ),
                );
                return Err(err);
            }
            let (next_off, next_done) = match check_chunk_quota(
                offset,
                done_bytes,
                reply.data.len(),
                reply.eof,
                entry.size,
                manifest.total_bytes,
            ) {
                Ok(pair) => pair,
                Err(reason) => {
                    let _ = fs::remove_file(&tmp);
                    link_log::warn(
                        "clip",
                        "transfer_quota_exceeded",
                        format!(
                            "peer={src_peer} token={} file={} offset={offset} err={reason}",
                            manifest.token, entry.rel_path
                        ),
                    );
                    return Err(reason.into());
                }
            };
            if !reply.data.is_empty() {
                if let Err(e) = out_f.write_all(&reply.data) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("write: {e}"));
                }
                offset = next_off;
                done_bytes = next_done;
            }
            if last_osd.elapsed() >= Duration::from_millis(120) && manifest.total_bytes >= 512 * 1024 {
                last_osd = Instant::now();
                let pct = ((done_bytes.saturating_mul(100)) / total_batch).min(99) as u8;
                input_handle.send(InputCmd::ShowOsd {
                    title: format!("📥 正在拉取 {} ({pct}%)", entry.rel_path),
                    progress_pct: Some(pct),
                    duration_ms: 1500,
                });
            }
            if reply.eof || offset >= entry.size {
                break;
            }
        }
        let _ = out_f.flush();
        drop(out_f);
        if fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("refusing to overwrite symlink {}", dst.display()));
        }
        fs::rename(&tmp, &dst).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename: {e}")
        })?;

        // Mirror into Waydroid `/sdcard/Download/并肩接收/` when enabled on TB520FU!
        if core.prefs.lock().unwrap().waydroid_mirror {
            if let Some(ref wd_dir) = core.waydroid_downloads {
                let wd_dst = wd_dir.join(&rel);
                if let Some(p) = wd_dst.parent() {
                    let _ = fs::create_dir_all(p);
                }
                let _ = fs::copy(&dst, &wd_dst);
            }
        }
    }

    let first_name = manifest
        .roots
        .first()
        .cloned()
        .unwrap_or_else(|| "接收文件".into());
    record_transfer(
        core,
        "in",
        &peer_display_name(mesh, src_peer),
        if to_downloads {
            format!("接收投递: {first_name}")
        } else {
            format!("拉取文件: {first_name}")
        },
        manifest.total_bytes,
        base_dir.display().to_string(),
    );

    let mut roots = Vec::new();
    for r in &manifest.roots {
        if let Some(rel) = sanitize_rel_path(r) {
            roots.push(base_dir.join(rel));
        }
    }
    Ok(roots)
}

fn mirror_image_to_android(core: &DaemonCore, mime: &str, bytes: &[u8]) -> Option<String> {
    if !core.prefs.lock().unwrap().waydroid_mirror {
        return None;
    }
    let wd_dir = core.waydroid_downloads.as_ref()?;
    let ext = if mime == "image/jpeg" { "jpg" } else { "png" };
    let fname = format!("clip-{}.{ext}", tb520fu_link::mesh::unix_ms());
    let dst = wd_dir.join(fname);
    let _ = fs::write(&dst, bytes);
    Some(dst.display().to_string())
}

fn detect_desktop_env() -> (String, bool) {
    let xdg = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let niri = std::env::var("NIRI_SOCKET")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let ei_tok = PathBuf::from(&home).join(".cache/tb520fu-link/remote-desktop.token").is_file()
        || PathBuf::from(&home).join(".cache/lan-mouse/remote-desktop.token").is_file();
    let env_name = if niri || xdg.to_ascii_lowercase().contains("niri") {
        "Niri Wayland (原生虚拟键鼠)".to_string()
    } else if xdg.to_ascii_lowercase().contains("kde") {
        "KDE Plasma Wayland (libei Portal)".to_string()
    } else if !xdg.is_empty() {
        format!("{xdg} Wayland")
    } else {
        "Linux Wayland".to_string()
    };
    (env_name, niri || ei_tok)
}

fn locate_deploy_script() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("deploy-cluster.sh"));
            candidates.push(dir.join("../../deploy-cluster.sh"));
        }
    }
    // 构建机上的固定路径绝不能写进代码；需要指向开发树时由环境变量给出
    if let Some(dir) = std::env::var_os("TB520FU_LINK_DIR") {
        candidates.push(PathBuf::from(dir).join("deploy-cluster.sh"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn build_snapshot(core: &Arc<DaemonCore>, mesh: &Arc<MeshRuntime>) -> ClusterSnapshot {
    let online_screens = collect_online_screen_nodes(mesh);
    let p = core.prefs.lock().unwrap().clone();
    let rects = p.topology.resolve_for_online_nodes(&online_screens);
    let shared_edges = compute_shared_edges_for_node(&rects, &mesh.local.node_id);

    let g = mesh.state.read().unwrap();
    let mut nodes = Vec::new();
    for r in &rects {
        let is_local = r.node_id == mesh.local.node_id;
        let (hop_count, rtt_us, ptp_offset_us, next_hop_name, via_wireless, ifname, audio_sinks) =
            if is_local {
                (
                    0,
                    0,
                    0,
                    "本机".into(),
                    false,
                    "local".into(),
                    g.local_audio_sinks.clone(),
                )
            } else {
                let route = g.routes.get(&r.node_id);
                let sinks = g
                    .lsdb
                    .get(&r.node_id)
                    .map(|l| l.audio_sinks.clone())
                    .unwrap_or_default();
                let nh_name = route
                    .and_then(|rt| {
                        if rt.next_hop_node_id == r.node_id {
                            Some("直连".to_string())
                        } else {
                            g.lsdb
                                .get(&rt.next_hop_node_id)
                                .map(|l| format!("经 {}", l.display_name))
                        }
                    })
                    .unwrap_or_else(|| "直连".into());
                let ptp_us = g
                    .clocks
                    .get(&r.node_id)
                    .map(|c| (c.min_rtt_ns / 2000) as i64)
                    .unwrap_or(0);
                (
                    route.map(|rt| rt.hop_count).unwrap_or(1),
                    route.map(|rt| rt.total_cost_us).unwrap_or(150),
                    ptp_us,
                    nh_name,
                    route.is_some_and(|rt| rt.any_wireless),
                    route.map(|rt| rt.egress_ifname.clone()).unwrap_or_default(),
                    sinks,
                )
            };
        nodes.push(ClusterNodeStatus {
            node_id: r.node_id.clone(),
            display_name: r.display_name.clone(),
            is_local,
            hop_count,
            rtt_us,
            ptp_offset_us,
            next_hop_name,
            via_wireless,
            ifname,
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
            is_portrait: r.h > r.w,
            outputs: r.outputs.clone(),
            audio_sinks,
        });
    }
    drop(g);

    let (desktop_env, ei_token_ready) = detect_desktop_env();
    let local_ifaces = {
        let mut ci = core.cached_ifaces.lock().unwrap();
        match &*ci {
            Some((ts, wf, list))
                if *wf == p.wifi_override && ts.elapsed() < Duration::from_millis(2500) =>
            {
                list.clone()
            }
            _ => {
                let fresh = scan_all_physical_interfaces(p.wifi_override);
                *ci = Some((Instant::now(), p.wifi_override, fresh.clone()));
                fresh
            }
        }
    };
    let recent_transfers: Vec<TransferRecord> =
        core.recent_transfers.lock().unwrap().iter().cloned().collect();
    let script_path = locate_deploy_script()
        .map(|s| s.display().to_string())
        .unwrap_or_else(|| "./link/deploy-cluster.sh".into());

    let active_cursor_node = {
        let co = core.cursor_owner.lock().unwrap();
        if !co.active_node_id.is_empty()
            && nodes.iter().any(|n| n.node_id == co.active_node_id)
        {
            co.active_node_id.clone()
        } else {
            mesh.local.node_id.clone()
        }
    };

    ClusterSnapshot {
        local_node_id: mesh.local.node_id.clone(),
        local_display_name: mesh.local.display_name.clone(),
        wifi_override: p.wifi_override,
        edge_locked: p.edge_locked,
        resistance_px: p.resistance_px,
        pointer_speed: p.pointer_speed,
        edge_glow: p.edge_glow,
        drop_shelf_enabled: p.drop_shelf_enabled,
        waydroid_mirror: p.waydroid_mirror,
        niri_gesture_bridge: p.niri_gesture_bridge,
        show_tray_icon: p.show_tray_icon,
        output_filter: p.output_filter,
        controlling_peer: core.controlling_peer.lock().unwrap().clone(),
        controlled_by: core.controlled_by.lock().unwrap().clone(),
        active_cursor_node,
        nodes,
        shared_edges,
        audio: p.audio,
        saved_speaker_matrix: p.saved_speaker_matrix,
        sink_calibrations: p.sink_calibrations,
        inbox_dir: effective_inbox_dir(core).display().to_string(),
        desktop_env,
        ei_token_ready,
        waydroid_dir_present: core.waydroid_downloads.is_some(),
        local_ifaces,
        recent_transfers,
        join_command_hint: format!("{script_path} --add-peer user@10.42.0.x"),
        ext_display: core.ext_display.status(),
    }
}

fn spawn_local_ipc_server(
    core: Arc<DaemonCore>,
    mesh: Arc<MeshRuntime>,
    input_handle: InputEngineHandle,
    audio_engine: Arc<AudioEngine>,
) {
    let sock_path = runtime_sock_path();
    let _ = fs::remove_file(&sock_path);
    if let Some(p) = sock_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tb520fu-clipd [ipc]: bind {}: {e}", sock_path.display());
            return;
        }
    };
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let core_c = core.clone();
            let mesh_c = mesh.clone();
            let input_c = input_handle.clone();
            let audio_c = audio_engine.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let resp = match serde_json::from_str::<IpcReq>(line.trim()) {
                    Ok(req) => handle_ipc_req(&core_c, &mesh_c, &input_c, &audio_c, req).await,
                    Err(e) => IpcResp {
                        ok: false,
                        error: Some(format!("bad ipc request: {e}")),
                        message: None,
                        snapshot: None,
                    },
                };
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    let _ = w.write_all(out.as_bytes()).await;
                }
            });
        }
    });
}

async fn handle_ipc_req(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    input_handle: &InputEngineHandle,
    audio_engine: &Arc<AudioEngine>,
    req: IpcReq,
) -> IpcResp {
    let mut op_msg: Option<String> = None;
    match req {
        IpcReq::GetSnapshot => {}
        IpcReq::SetPlacements { placements } => {
            claim_local_cursor_if_needed(core, mesh).await;
            let online = collect_online_screen_nodes(mesh);
            let synced_topo = {
                let mut p = core.prefs.lock().unwrap();
                let mut rects = p.topology.resolve_for_online_nodes(&online);
                for (nid, nx, ny) in placements {
                    if let Some(r) = rects.iter_mut().find(|r| r.node_id == nid) {
                        r.x = nx;
                        r.y = ny;
                    }
                }
                rects = normalize_canvas_origin(rects);
                p.topology.commit_placements(&mesh.local.node_id, &rects);
                save_persisted_prefs(&core.config_dir, &p);
                p.topology.clone()
            };
            reconcile_topology_and_audio(core, mesh, input_handle, audio_engine);
            mesh.send_envelope("*", MeshPayload::TopologySync(synced_topo))
                .await;
            op_msg = Some("屏幕相对位置已保存并同步至全网".into());
        }
        IpcReq::CompactSnapTopology => {
            claim_local_cursor_if_needed(core, mesh).await;
            let online = collect_online_screen_nodes(mesh);
            let synced_topo = {
                let mut p = core.prefs.lock().unwrap();
                let cur = p.topology.resolve_for_online_nodes(&online);
                let snapped =
                    normalize_canvas_origin(collapse_disconnected_components(cur));
                p.topology.commit_placements(&mesh.local.node_id, &snapped);
                save_persisted_prefs(&core.config_dir, &p);
                p.topology.clone()
            };
            reconcile_topology_and_audio(core, mesh, input_handle, audio_engine);
            mesh.send_envelope("*", MeshPayload::TopologySync(synced_topo))
                .await;
            op_msg = Some("已按当前方位自动消除缝隙并紧凑磁吸贴合".into());
        }
        IpcReq::ResetTopology => {
            claim_local_cursor_if_needed(core, mesh).await;
            let online = collect_online_screen_nodes(mesh);
            let synced_topo = {
                let mut p = core.prefs.lock().unwrap();
                let fresh = TopologyStore::default().resolve_for_online_nodes(&online);
                p.topology.commit_placements(&mesh.local.node_id, &fresh);
                save_persisted_prefs(&core.config_dir, &p);
                p.topology.clone()
            };
            reconcile_topology_and_audio(core, mesh, input_handle, audio_engine);
            mesh.send_envelope("*", MeshPayload::TopologySync(synced_topo))
                .await;
            op_msg = Some("已恢复默认横向并排屏幕布局".into());
        }
        IpcReq::SetPrefs { patch } => {
            claim_local_cursor_if_needed(core, mesh).await;
            let shared_changed = patch.edge_locked.is_some()
                || patch.resistance_px.is_some()
                || patch.pointer_speed.is_some()
                || patch.edge_glow.is_some()
                || patch.drop_shelf_enabled.is_some()
                || patch.niri_gesture_bridge.is_some();
            let output_filter_changed = patch.output_filter.is_some();
            let (el, rp, sp, wf, eg, ds, ng, ofilt) = {
                let mut p = core.prefs.lock().unwrap();
                if let Some(w) = patch.wifi_override {
                    p.wifi_override = w;
                }
                if let Some(l) = patch.edge_locked {
                    p.edge_locked = l;
                }
                if let Some(r) = patch.resistance_px {
                    p.resistance_px = r.clamp(0.0, 64.0);
                }
                if let Some(s) = patch.pointer_speed {
                    p.pointer_speed = s.clamp(0.25, 3.0);
                }
                if let Some(g) = patch.edge_glow {
                    p.edge_glow = g;
                }
                if let Some(d) = patch.drop_shelf_enabled {
                    p.drop_shelf_enabled = d;
                }
                if let Some(wm) = patch.waydroid_mirror {
                    p.waydroid_mirror = wm;
                }
                if let Some(nb) = patch.niri_gesture_bridge {
                    p.niri_gesture_bridge = nb;
                }
                if let Some(tr) = patch.show_tray_icon {
                    p.show_tray_icon = tr;
                }
                if let Some(of) = patch.output_filter {
                    p.output_filter = of.trim().to_string();
                }
                if let Some(dir) = patch.custom_inbox_dir {
                    p.custom_inbox_dir = dir.trim().to_string();
                }
                if shared_changed {
                    p.shared_version = next_version(&p.shared_version, &mesh.local.node_id);
                }
                (
                    p.edge_locked,
                    p.resistance_px,
                    p.pointer_speed,
                    p.wifi_override,
                    p.edge_glow,
                    p.drop_shelf_enabled,
                    p.niri_gesture_bridge,
                    p.output_filter.clone(),
                )
            };
            core.prefs_save_notify.notify_one();
            mesh.state.write().unwrap().wifi_override = wf;
            input_handle.send(InputCmd::UpdatePrefs {
                edge_locked: el,
                resistance_px: rp,
                pointer_speed: sp,
                edge_glow: eg,
                drop_shelf_enabled: ds,
                niri_gesture_bridge: ng,
                output_filter: ofilt,
            });
            if output_filter_changed {
                reconcile_topology_and_audio(core, mesh, input_handle, audio_engine);
            } else {
                refresh_tray_status(core, mesh);
            }
        }
        IpcReq::SetAudioMode { mode } => {
            if matches!(mode, AudioMode::SpeakerMatrix { .. }) {
                arm_local_acoustic_probe_window(core, Duration::from_secs(120));
            }
            let synced_aud = {
                let mut p = core.prefs.lock().unwrap();
                if p.audio.mode == mode {
                    None
                } else {
                    p.audio = AudioClusterConfig {
                        version: next_version(&p.audio.version, &mesh.local.node_id),
                        mode,
                    };
                    record_matrix_calibrations(&mut p);
                    Some(p.audio.clone())
                }
            };
            if let Some(synced_aud) = synced_aud {
                core.prefs_save_notify.notify_one();
                reconcile_audio_only(core, mesh, audio_engine);
                mesh.send_envelope("*", MeshPayload::AudioConfigSync(synced_aud))
                    .await;
            }
        }
        IpcReq::PlayAudioTestClap => {
            arm_local_acoustic_probe_window(core, Duration::from_secs(120));
            let remote_src = {
                let p = core.prefs.lock().unwrap();
                match &p.audio.mode {
                    AudioMode::SpeakerMatrix { source_node_id, .. }
                        if !source_node_id.is_empty()
                            && source_node_id != "*"
                            && source_node_id != &mesh.local.node_id =>
                    {
                        Some(source_node_id.clone())
                    }
                    _ => None,
                }
            };
            if let Some(src) = remote_src {
                mesh.send_envelope(&src, MeshPayload::AudioTestClap).await;
            } else {
                play_sync_test_clap();
            }
            op_msg = Some("已播放双脉冲同步校准音（听是否有回声以微调 ±ms）".into());
        }
        IpcReq::AutoAlignAudio { level_volume } => {
            return run_acoustic_auto_align(core, mesh, audio_engine, level_volume).await;
        }
        IpcReq::OpenInboxFolder => {
            let dir = effective_inbox_dir(core);
            let _ = fs::create_dir_all(&dir);
            let _ = Command::new("xdg-open").arg(&dir).spawn();
            op_msg = Some(format!("已打开 {}", dir.display()));
        }
        IpcReq::ClaimLocalCursor => {
            claim_local_cursor_if_needed(core, mesh).await;
        }
        IpcReq::DeployPeerSsh { target } => {
            let t = target.trim().to_string();
            let valid = !t.is_empty()
                && t.len() <= 96
                && !t.starts_with('-')
                && t.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '-' | '_' | ':')
                });
            if !valid {
                return IpcResp {
                    ok: false,
                    error: Some("目标格式无效，请输入 user@ip（如 deck@10.42.0.x）".into()),
                    message: None,
                    snapshot: Some(build_snapshot(core, mesh)),
                };
            }
            let Some(script) = locate_deploy_script() else {
                return IpcResp {
                    ok: false,
                    error: Some("未找到 deploy-cluster.sh 部署脚本".into()),
                    message: None,
                    snapshot: Some(build_snapshot(core, mesh)),
                };
            };
            let res = tokio::task::spawn_blocking(move || {
                Command::new(&script).args(["--peer-only", &t]).output()
            })
            .await;
            match res {
                Ok(Ok(out)) if out.status.success() => {
                    op_msg = Some(format!("已成功向 {target} 推送并启动并肩服务"));
                }
                Ok(Ok(out)) => {
                    let err_s = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let out_s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    return IpcResp {
                        ok: false,
                        error: Some(if !err_s.is_empty() { err_s } else { out_s }),
                        message: None,
                        snapshot: Some(build_snapshot(core, mesh)),
                    };
                }
                _ => {
                    return IpcResp {
                        ok: false,
                        error: Some("执行 SSH 推送进程失败".into()),
                        message: None,
                        snapshot: Some(build_snapshot(core, mesh)),
                    };
                }
            }
        }
        IpcReq::FlushLogs => {
            let p = link_log::flush_now();
            return IpcResp {
                ok: true,
                error: None,
                message: Some(
                    p.unwrap_or_else(link_log::active_log_dir)
                        .display()
                        .to_string(),
                ),
                snapshot: None,
            };
        }
        IpcReq::SetExtDisplay { enabled } => {
            if !enabled {
                let prev = core.ext_display.status();
                core.ext_display.stop();
                if prev.active && !prev.peer_node_id.is_empty() {
                    mesh.send_envelope(
                        &prev.peer_node_id,
                        MeshPayload::ExtDisplayControl { enable: false },
                    )
                    .await;
                }
                reconcile_topology_and_audio(core, mesh, input_handle, audio_engine);
                op_msg = Some("已关闭有线扩展副屏，跨屏穿边已自动恢复".into());
            } else {
                let Some((peer, udp_addr, _ifname)) = mesh.find_direct_wired_peer(None) else {
                    return IpcResp {
                        ok: false,
                        error: Some("未检测到有线直连设备（请检查 USB-C 高速线连接）".into()),
                        message: None,
                        snapshot: Some(build_snapshot(core, mesh)),
                    };
                };
                if cfg!(target_arch = "x86_64") {
                    let target_addr = peer_tcp_target_addr(udp_addr, core.tcp_port);
                    input_handle.send(InputCmd::ForceRelease {
                        peer_id: Some(peer.node_id.clone()),
                    });
                    let core_end = core.clone();
                    let mesh_end = mesh.clone();
                    let input_end = input_handle.clone();
                    let audio_end = audio_engine.clone();
                    let on_ended: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        reconcile_topology_and_audio(
                            &core_end, &mesh_end, &input_end, &audio_end,
                        );
                    });
                    let ext = core.ext_display.clone();
                    let psk = core.psk.clone();
                    let pid = peer.node_id.clone();
                    let pname = peer.display_name.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        ext.start_host_to_peer(pid, pname, target_addr, psk, on_ended)
                    })
                    .await;
                    match res {
                        Ok(Ok(())) => {
                            reconcile_topology_and_audio(
                                core,
                                mesh,
                                input_handle,
                                audio_engine,
                            );
                            op_msg = Some(format!(
                                "已开启 {} 有线扩展副屏 (2944×1840 @ 120Hz)",
                                peer.display_name
                            ));
                        }
                        Ok(Err(e)) => {
                            return IpcResp {
                                ok: false,
                                error: Some(e),
                                message: None,
                                snapshot: Some(build_snapshot(core, mesh)),
                            };
                        }
                        Err(e) => {
                            return IpcResp {
                                ok: false,
                                error: Some(format!("启动副屏线程异常: {e}")),
                                message: None,
                                snapshot: Some(build_snapshot(core, mesh)),
                            };
                        }
                    }
                } else {
                    mesh.send_envelope(
                        &peer.node_id,
                        MeshPayload::ExtDisplayControl { enable: true },
                    )
                    .await;
                    op_msg = Some(format!(
                        "已向 {} 请求开启有线扩展副屏 (2944×1840 @ 120Hz)…",
                        peer.display_name
                    ));
                }
            }
        }
    }

    IpcResp {
        ok: true,
        error: None,
        message: op_msg,
        snapshot: Some(build_snapshot(core, mesh)),
    }
}

struct CalRunningGuard<'a>(&'a AtomicBool);
impl Drop for CalRunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn push_cluster_audio_mode(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    audio_engine: &Arc<AudioEngine>,
    mode: AudioMode,
    persist_cal: bool,
) {
    let synced = {
        let mut p = core.prefs.lock().unwrap();
        p.audio = AudioClusterConfig {
            version: next_version(&p.audio.version, &mesh.local.node_id),
            mode,
        };
        if persist_cal {
            record_matrix_calibrations(&mut p);
        }
        p.audio.clone()
    };
    if persist_cal {
        core.prefs_save_notify.notify_one();
    }
    reconcile_audio_only(core, mesh, audio_engine);
    mesh.send_envelope("*", MeshPayload::AudioConfigSync(synced))
        .await;
}

async fn run_acoustic_auto_align(
    core: &Arc<DaemonCore>,
    mesh: &Arc<MeshRuntime>,
    audio_engine: &Arc<AudioEngine>,
    level_volume: bool,
) -> IpcResp {
    if core
        .cal_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return IpcResp {
            ok: false,
            error: Some("声学自动对齐正在运行中，请稍候...".into()),
            message: None,
            snapshot: Some(build_snapshot(core, mesh)),
        };
    }
    let _guard = CalRunningGuard(&core.cal_running);
    arm_local_acoustic_probe_window(core, Duration::from_secs(120));

    let base_mode = {
        let p = core.prefs.lock().unwrap();
        match &p.audio.mode {
            AudioMode::SpeakerMatrix { .. } => p.audio.mode.clone(),
            _ => restore_or_build_speaker_matrix(&p, mesh),
        }
    };

    let AudioMode::SpeakerMatrix {
        source_node_id: orig_source,
        master_volume_pct: orig_master,
        members: orig_members,
        spatial_2d: orig_spatial,
        group_latency_ms: orig_group_lat,
    } = base_mode.clone()
    else {
        return IpcResp {
            ok: false,
            error: Some("无法初始化多扬声器同步矩阵".into()),
            message: None,
            snapshot: Some(build_snapshot(core, mesh)),
        };
    };

    let (online_routes, name_map) = {
        let g = mesh.state.read().unwrap();
        let mut names = HashMap::new();
        names.insert(mesh.local.node_id.clone(), mesh.local.display_name.clone());
        for (id, lsa) in &g.lsdb {
            names.insert(id.clone(), lsa.display_name.clone());
        }
        let peers: Vec<String> = g.routes.keys().cloned().collect();
        (peers, names)
    };

    let active_members: Vec<SpeakerMember> = orig_members
        .iter()
        .filter(|m| m.node_id == mesh.local.node_id || online_routes.contains(&m.node_id))
        .cloned()
        .collect();

    let num_speakers = active_members.len();
    if num_speakers < 2 {
        return IpcResp {
            ok: false,
            error: Some("当前在线且参与外放的设备不足 2 台，请至少开启 2 台在线设备的外放开关".into()),
            message: None,
            snapshot: Some(build_snapshot(core, mesh)),
        };
    }

    let session_id = unix_ms();
    let (rep_tx, mut rep_rx) = mpsc::unbounded_channel::<AcousticProbeReport>();
    core.cal_sessions
        .lock()
        .unwrap()
        .insert(session_id, rep_tx.clone());

    let expected_reporters = 1 + online_routes.len();
    let (cal_pcm, seq_total_ms) = build_calibration_sequence_pcm(num_speakers);
    let record_duration_ms = (seq_total_ms as u32) + 650;
    let cal_master_vol = orig_master.clamp(42, 68);

    let make_solo_mode = |solo_idx: usize| -> AudioMode {
        let members = active_members
            .iter()
            .enumerate()
            .map(|(i, m)| SpeakerMember {
                node_id: m.node_id.clone(),
                sink_name: m.sink_name.clone(),
                // Use 3% -> 1% cubic (-120 dB, acoustically dead silent) instead of 0% so PipeWire/ALSA
                // never toggles hardware `Mute` state on HDMI or DSP sinks during the sweep!
                volume_pct: if i == solo_idx { 100 } else { 3 },
                trim_ms: 0,
            })
            .collect();
        AudioMode::SpeakerMatrix {
            source_node_id: "*".into(),
            master_volume_pct: cal_master_vol,
            members,
            spatial_2d: false,
            group_latency_ms: orig_group_lat,
        }
    };

    // 1. Prime Speaker 0 solo and let capture/playback pipelines settle
    push_cluster_audio_mode(core, mesh, audio_engine, make_solo_mode(0), false).await;
    tokio::time::sleep(Duration::from_millis(320)).await;

    // 2. Start simultaneous 48 kHz microphone capture on all cluster nodes (local + remote peers)
    mesh.send_envelope(
        "*",
        MeshPayload::AcousticProbeStart(AcousticProbeReq {
            session_id,
            requester_node_id: mesh.local.node_id.clone(),
            num_speakers,
            duration_ms: record_duration_ms,
        }),
    )
    .await;
    {
        let my_id = mesh.local.node_id.clone();
        let my_name = mesh.local.display_name.clone();
        let tx_local = rep_tx.clone();
        tokio::spawn(async move {
            let rep = tokio::task::spawn_blocking(move || {
                record_and_analyze_local_mic(
                    session_id,
                    &my_id,
                    &my_name,
                    num_speakers,
                    record_duration_ms,
                )
            })
            .await
            .unwrap_or_else(|e| AcousticProbeReport {
                session_id,
                ok: false,
                error: format!("本地录音任务异常: {e}"),
                ..Default::default()
            });
            let _ = tx_local.send(rep);
        });
    }
    drop(rep_tx);

    // Let all `pw-cat --record` microphones wake from SUSPENDED and stabilize
    tokio::time::sleep(Duration::from_millis(340)).await;

    // 3. Inject sample-locked calibration sequence into `capture_worker` and anchor `t0`
    let started_atom = audio_engine.start_calibration_injection(cal_pcm);
    let wait_start = Instant::now();
    while started_atom.load(Ordering::Relaxed) == 0
        && wait_start.elapsed() < Duration::from_millis(350)
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let t0 = Instant::now();

    // 4. Step solo speaker strictly inside the quiet guard windows (`720 ms + k * 800 ms`)
    let total_teeth = CALIBRATION_CYCLES * num_speakers;
    for tooth in 0..total_teeth.saturating_sub(1) {
        let switch_at = t0 + Duration::from_millis(720 + (tooth as u64) * CALIBRATION_SLOT_MS);
        let now = Instant::now();
        if switch_at > now {
            tokio::time::sleep(switch_at - now).await;
        }
        let next_spk = (tooth + 1) % num_speakers;
        push_cluster_audio_mode(core, mesh, audio_engine, make_solo_mode(next_spk), false).await;
    }

    let end_at = t0 + Duration::from_millis(seq_total_ms + 240);
    let now = Instant::now();
    if end_at > now {
        tokio::time::sleep(end_at - now).await;
    }
    audio_engine.clear_calibration_injection();

    // 5. Gather microphone analysis reports from all cluster nodes
    let mut reports = Vec::with_capacity(expected_reporters);
    let collect_deadline = tokio::time::Instant::now() + Duration::from_millis(1800);
    while reports.len() < expected_reporters {
        match tokio::time::timeout_at(collect_deadline, rep_rx.recv()).await {
            Ok(Some(rep)) => reports.push(rep),
            _ => break,
        }
    }
    core.cal_sessions.lock().unwrap().remove(&session_id);

    // 6. Fuse multi-mic lag estimates (+ optional cross-mic far-field loudness ratios)
    match compute_fused_speaker_trims(num_speakers, &reports) {
        Ok((trims, worst_repeat, used_mics)) => {
            let active_ids: Vec<String> =
                active_members.iter().map(|m| m.node_id.clone()).collect();
            let auto_vols_opt = if level_volume {
                compute_cross_mic_speaker_volumes(&active_ids, &reports)
            } else {
                None
            };

            let mut trim_by_id = HashMap::new();
            let mut vol_by_id = HashMap::new();
            let mut detail_parts = Vec::with_capacity(num_speakers);
            for (idx, (m, &tr)) in active_members.iter().zip(&trims).enumerate() {
                trim_by_id.insert(m.node_id.clone(), tr);
                let nm = name_map
                    .get(&m.node_id)
                    .cloned()
                    .unwrap_or_else(|| m.node_id.chars().take(8).collect());
                let sign = if tr > 0 { "+" } else { "" };
                if let Some(ref vols) = auto_vols_opt {
                    let vp = vols[idx];
                    vol_by_id.insert(m.node_id.clone(), vp);
                    detail_parts.push(format!("{nm} {sign}{tr}ms ({vp}%)"));
                } else {
                    detail_parts.push(format!("{nm} {sign}{tr}ms"));
                }
            }

            let mut final_members = orig_members;
            for m in &mut final_members {
                if let Some(&tr) = trim_by_id.get(&m.node_id) {
                    m.trim_ms = tr;
                }
                if let Some(&vp) = vol_by_id.get(&m.node_id) {
                    m.volume_pct = vp;
                }
            }

            let final_mode = AudioMode::SpeakerMatrix {
                source_node_id: orig_source.clone(),
                master_volume_pct: orig_master,
                members: final_members,
                spatial_2d: orig_spatial,
                group_latency_ms: orig_group_lat,
            };
            push_cluster_audio_mode(core, mesh, audio_engine, final_mode, true).await;

            // Play a crisp single-snap verification clap 220ms later so the user immediately hears the result!
            tokio::time::sleep(Duration::from_millis(220)).await;
            if !orig_source.is_empty() && orig_source != "*" && orig_source != mesh.local.node_id {
                mesh.send_envelope(&orig_source, MeshPayload::AudioTestClap)
                    .await;
            } else {
                play_sync_test_clap();
            }

            let mic_label = used_mics.join("+");
            let vol_note = if level_volume && auto_vols_opt.is_some() {
                " · 延迟+远场响度已配平"
            } else if level_volume {
                " · 延迟已对齐（远场交叉麦克风不足，保留原音量配比）"
            } else {
                ""
            };
            let msg = format!(
                "声学自动对齐完成（采自 {mic_label} 麦克风 · 重复误差 ±{worst_repeat:.1}ms{vol_note}）：{}",
                detail_parts.join(" · ")
            );
            link_log::info("audio", "acoustic_align_done", &msg);
            IpcResp {
                ok: true,
                error: None,
                message: Some(msg),
                snapshot: Some(build_snapshot(core, mesh)),
            }
        }
        Err(err_msg) => {
            link_log::warn("audio", "acoustic_align_err", &err_msg);
            push_cluster_audio_mode(core, mesh, audio_engine, base_mode, true).await;
            IpcResp {
                ok: false,
                error: Some(format!("自动声学对齐未完成：{err_msg}（已恢复原配置）")),
                message: None,
                snapshot: Some(build_snapshot(core, mesh)),
            }
        }
    }
}

/// CLI inspector (`tb520fu-clipd logs [--tail N] [--path]`):
/// Flushes any buffered in-memory events from the running local daemon via IPC first,
/// then prints the latest `N` persistent JSONL records from `~/.local/state/tb520fu-link/`.
pub fn run_logs_cli(args: &[String]) -> i32 {
    let mut tail_n: usize = 50;
    let mut path_only = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--path" => path_only = true,
            "--tail" | "-n" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    tail_n = v.clamp(1, 5000);
                }
            }
            "--help" | "-h" => {
                println!("Usage: tb520fu-clipd logs [--tail N] [--path]");
                return 0;
            }
            other => {
                if let Ok(v) = other.parse::<usize>() {
                    tail_n = v.clamp(1, 5000);
                }
            }
        }
        i += 1;
    }

    // Ask running daemon (if online) to flush pending in-memory batch so tail sees up-to-second lines
    let _ = ipc_call(&IpcReq::FlushLogs);

    let dir = link_log::default_log_dir();
    if path_only {
        println!("{}", dir.display());
        return 0;
    }
    let (files, lines) = link_log::read_tail_lines(&dir, tail_n);
    if files.is_empty() {
        eprintln!(
            "tb520fu-clipd logs: no log files yet under {}",
            dir.display()
        );
        return 0;
    }
    if let Some(latest) = files.last() {
        eprintln!(
            "# {} ({} lines shown)",
            latest.display(),
            lines.len()
        );
    }
    for l in lines {
        println!("{l}");
    }
    0
}

#[cfg(test)]
mod campaign3_security_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn h01_10_chunk_quota_and_nofollow_part_reject_overflow_and_symlinks() {
        // Normal chunk progression within declared entry and batch quota
        assert_eq!(check_chunk_quota(0, 0, 128, false, 256, 512), Ok((128, 128)));
        assert_eq!(check_chunk_quota(128, 128, 128, true, 256, 512), Ok((256, 256)));
        // Empty non-EOF stall packet rejected
        assert!(check_chunk_quota(0, 0, 0, false, 256, 512).is_err());
        // Oversized chunk exceeding declared entry size rejected
        assert!(check_chunk_quota(128, 128, 200, true, 256, 512).is_err());
        // Oversized chunk exceeding declared batch total rejected
        assert!(check_chunk_quota(0, 400, 200, true, 256, 512).is_err());

        // Symlinked destination is rejected before creating `.part`
        let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("clipd-h01-10-{ns}"));
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"keep").unwrap();
        let sym_dst = dir.join("evil.txt");
        symlink(&victim, &sym_dst).unwrap();
        assert!(create_part_file_nofollow(&sym_dst, 1).is_err());

        // Regular destination creates `0600` part file atomically
        let clean_dst = dir.join("clean.txt");
        let (part_path, f) = create_part_file_nofollow(&clean_dst, 2).unwrap();
        drop(f);
        let mode = fs::symlink_metadata(&part_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
}
