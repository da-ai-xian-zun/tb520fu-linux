// SPDX-License-Identifier: MIT
//! Lightweight pure-Rust KDE Connect LAN daemon & CLI (v7/v8) for TB520FU.
pub mod bridge;
pub mod ctl;
pub mod discovery;
pub mod dualpath;
pub mod packet;
pub mod peer;
pub mod tls;
pub mod trust;

pub use bridge::{
    format_human_bytes, sanitize_notif_body, sanitize_notif_single_line, BridgeFuture,
    DesktopBridge, MockDesktopBridge, RecordedNotification, ZbusDesktopBridge,
    MAX_NOTIFICATION_ID_BYTES,
};
pub use ctl::{default_ctl_socket_path, send_ctl_request, spawn_ctl_server, CtlRequest, CtlResponse};
pub use discovery::{DiscoveryAnnouncement, DiscoverySocket, DEFAULT_UDP_PORT, TCP_PORT_RANGE};
pub use packet::{
    sanitize_filename, ClipboardEvent, IdentityInfo, NetworkPacket, NotificationEvent, PairPacket,
    PingEvent, ShareRequest, MAX_IDENTITY_LINE_BYTES, MAX_PACKET_LINE_BYTES,
};
pub use peer::{
    default_download_dir, default_state_dir, ClipboardGuard, DaemonStatus, DeviceEntry, PairAction,
    PeerConfig, PeerEvent, PeerNode,
};
pub use tls::{extract_x509_subject_cn, generate_device_id_hex, sha256_hex, DeviceIdentityTls, PeerCertInfo};
pub use trust::{ensure_state_dir_0700, read_regular_file, write_atomic_0600, TrustStore, TrustedDevice};
