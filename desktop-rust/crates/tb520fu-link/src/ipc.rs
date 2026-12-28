// SPDX-License-Identifier: MIT
//! Local Unix Domain Socket IPC (`$XDG_RUNTIME_DIR/tb520fu-link.sock`) connecting
//! `tb520fu-link-panel` (the 4-tab standalone cross-device Link Studio app),
//! `tb520fu-settings`, `tb520fu-shell` (Topbar status pill & Control Center tile),
//! and `sni_tray` (KDE / Niri System Tray quick menu) to the local P2P Mesh Daemon.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::audio::{AudioClusterConfig, AudioMode, AudioSinkInfo, SinkCalibration};
use crate::ext_display::ExtDisplayStatus;
use crate::topology::{OutputGeom, SharedEdgeSegment};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalIfaceStatus {
    pub name: String,
    pub is_wireless: bool,
    pub carrier_up: bool,
    pub active_in_mesh: bool,
    pub addrs: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransferRecord {
    pub ts_hms: String,
    /// `"in"` or `"out"`
    pub direction: String,
    pub peer_name: String,
    pub summary: String,
    pub size_bytes: u64,
    pub saved_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterNodeStatus {
    pub node_id: String,
    pub display_name: String,
    pub is_local: bool,
    pub hop_count: u8,
    pub rtt_us: u64,
    #[serde(default)]
    pub ptp_offset_us: i64,
    #[serde(default)]
    pub next_hop_name: String,
    pub via_wireless: bool,
    pub ifname: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub is_portrait: bool,
    pub outputs: Vec<OutputGeom>,
    pub audio_sinks: Vec<AudioSinkInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterSnapshot {
    pub local_node_id: String,
    pub local_display_name: String,
    pub wifi_override: bool,
    pub edge_locked: bool,
    pub resistance_px: f32,
    pub pointer_speed: f32,
    #[serde(default = "default_true")]
    pub edge_glow: bool,
    #[serde(default)]
    pub drop_shelf_enabled: bool,
    #[serde(default = "default_true")]
    pub waydroid_mirror: bool,
    #[serde(default = "default_true")]
    pub niri_gesture_bridge: bool,
    #[serde(default = "default_true")]
    pub show_tray_icon: bool,
    #[serde(default)]
    pub output_filter: String,
    pub controlling_peer: Option<String>,
    pub controlled_by: Option<String>,
    #[serde(default)]
    pub active_cursor_node: String,
    pub nodes: Vec<ClusterNodeStatus>,
    pub shared_edges: Vec<SharedEdgeSegment>,
    pub audio: AudioClusterConfig,
    #[serde(default)]
    pub saved_speaker_matrix: Option<AudioMode>,
    #[serde(default)]
    pub sink_calibrations: BTreeMap<String, SinkCalibration>,
    pub inbox_dir: String,
    #[serde(default)]
    pub desktop_env: String,
    #[serde(default)]
    pub ei_token_ready: bool,
    #[serde(default)]
    pub waydroid_dir_present: bool,
    #[serde(default)]
    pub local_ifaces: Vec<LocalIfaceStatus>,
    #[serde(default)]
    pub recent_transfers: Vec<TransferRecord>,
    #[serde(default)]
    pub join_command_hint: String,
    #[serde(default)]
    pub ext_display: ExtDisplayStatus,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetPrefsPatch {
    #[serde(default)]
    pub wifi_override: Option<bool>,
    #[serde(default)]
    pub edge_locked: Option<bool>,
    #[serde(default)]
    pub resistance_px: Option<f32>,
    #[serde(default)]
    pub pointer_speed: Option<f32>,
    #[serde(default)]
    pub edge_glow: Option<bool>,
    #[serde(default)]
    pub drop_shelf_enabled: Option<bool>,
    #[serde(default)]
    pub waydroid_mirror: Option<bool>,
    #[serde(default)]
    pub niri_gesture_bridge: Option<bool>,
    #[serde(default)]
    pub show_tray_icon: Option<bool>,
    #[serde(default)]
    pub output_filter: Option<String>,
    #[serde(default)]
    pub custom_inbox_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcReq {
    GetSnapshot,
    SetPlacements {
        placements: Vec<(String, i32, i32)>,
    },
    CompactSnapTopology,
    ResetTopology,
    SetPrefs {
        #[serde(flatten)]
        patch: SetPrefsPatch,
    },
    SetAudioMode {
        mode: AudioMode,
    },
    PlayAudioTestClap,
    AutoAlignAudio {
        #[serde(default)]
        level_volume: bool,
    },
    OpenInboxFolder,
    ClaimLocalCursor,
    DeployPeerSsh {
        target: String,
    },
    SetExtDisplay {
        enabled: bool,
    },
    FlushLogs,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResp {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ClusterSnapshot>,
}

pub fn runtime_sock_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("tb520fu-link.sock");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/run/user/{uid}/tb520fu-link.sock"))
}

pub fn ipc_call(req: &IpcReq) -> Result<IpcResp, String> {
    let timeout = match req {
        IpcReq::AutoAlignAudio { .. } | IpcReq::DeployPeerSsh { .. } => Duration::from_secs(15),
        IpcReq::SetExtDisplay { .. } => Duration::from_secs(6),
        _ => Duration::from_millis(1500),
    };
    ipc_call_timeout(req, timeout)
}

pub fn ipc_call_timeout(req: &IpcReq, timeout: Duration) -> Result<IpcResp, String> {
    let path = runtime_sock_path();
    let mut stream =
        UnixStream::connect(&path).map_err(|e| format!("connect {}: {e}", path.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("ipc write: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("ipc read: {e}"))?;
    serde_json::from_str(resp_line.trim()).map_err(|e| format!("ipc json: {e}"))
}
