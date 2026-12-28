// SPDX-License-Identifier: MIT
//! Leaderless Ad-Hoc Wired-First P2P Multi-Hop Mesh Fabric (`mesh.rs`).
//!
//! - Zero-config physical neighbor discovery over BOTH IPv6 Link-Local multicast
//!   (`[ff02::1]:4244%ifindex` — works on raw C2C / Ethernet cables with zero IPv4/DHCP!)
//!   and IPv4 subnet broadcast (`:4244`).
//! - Strict wired-first presence (`carrier == 1` on physical Ethernet/USB-NCM ports):
//!   unplugging the cable detaches the link in `< 120 ms`; Wi-Fi is completely ignored
//!   unless `wifi_override` is manually enabled by the user.
//! - Dijkstra shortest-wired-path multi-hop routing (`TTL <= 8`) for both ultra-low-latency
//!   UDP frames (1000 Hz pointer/keyboard + 48 kHz synchronized PCM audio + 4-timestamp PTP
//!   sub-ms clock sync) and TCP routed envelopes (clipboard, 256 KiB chunked file streaming,
//!   Drop-Shelf deliveries, CRDT 2D screen topology & audio matrix sync).

use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::cmp::Ordering;
use std::ffi::CStr;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, OwnedSemaphorePermit, Semaphore};

use crate::audio::{AcousticProbeReport, AcousticProbeReq, AudioClusterConfig, AudioSinkInfo};
use crate::topology::{OutputGeom, TopologyStore, TopologyVersion};
use crate::transport_tls::{
    sha256_bytes, BeaconReplayGuard, ClusterCrypto, T5dpAeadReader, T5dpAeadWriter, UdpReplayGuard,
};

pub const DEFAULT_UDP_FAST_PORT: u16 = 14242;
pub const DEFAULT_TCP_MESH_PORT: u16 = 14243;
pub const DEFAULT_DISCOVERY_PORT: u16 = 14244;
pub const T5DP_STREAM_MAGIC: [u8; 4] = *b"T5DP";
/// Hard upper bound for any post-auth JSON frame on a mesh TCP session (32 MiB).
pub const MAX_JSON_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Pre-auth handshake frames are tiny; cap strictly below 4 KiB.
pub const HANDSHAKE_MAX_FRAME_BYTES: usize = 4 * 1024;
/// Maximum concurrent unauthenticated handshakes accepted by the TCP listener.
pub const MAX_UNAUTH_HANDSHAKES: usize = 32;
pub const MAX_MESH_TTL: u8 = 8;
pub const FILE_CHUNK_BYTES: usize = 256 * 1024;
const UDP_MAGIC: [u8; 2] = [0x54, 0x4C]; // "TL"
const UDP_HEADER_LEN: usize = 20; // magic(2)+ttl(1)+chan(1)+seq64(8)+src(4)+dst(4)
const UDP_TAG_LEN: usize = 16; // RFC 8439 Poly1305 128-bit tag

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UdpChannel {
    Input = 1,
    Audio = 2,
    PtpClock = 3,
}

impl UdpChannel {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Input),
            2 => Some(Self::Audio),
            3 => Some(Self::PtpClock),
            _ => None,
        }
    }
}

/// Persistent local identity stored in `~/.config/tb520fu-link/node.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub node_id: String,
    pub short_id: u32,
    pub display_name: String,
}

impl NodeIdentity {
    pub fn load_or_create(config_dir: &Path) -> Self {
        let _ = fs::create_dir_all(config_dir);
        let path = config_dir.join("node.json");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_symlink() {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(mut id) = serde_json::from_str::<NodeIdentity>(&raw) {
                        if id.short_id == 0 {
                            id.short_id = compute_short_id(&id.node_id);
                        }
                        if !id.node_id.is_empty() {
                            return id;
                        }
                    }
                }
            }
        }

        let hostname = read_hostname();
        let machine_seed = fs::read_to_string("/etc/machine-id")
            .unwrap_or_default()
            .trim()
            .to_string();
        let mut rnd = [0u8; 8];
        let _ = getrandom::fill(&mut rnd);
        let mut seed_buf = Vec::with_capacity(64);
        seed_buf.extend_from_slice(b"tb520fu-node-v3:");
        seed_buf.extend_from_slice(hostname.as_bytes());
        seed_buf.extend_from_slice(b":");
        seed_buf.extend_from_slice(machine_seed.as_bytes());
        if machine_seed.is_empty() {
            seed_buf.extend_from_slice(&rnd);
        }
        let digest = sha256_bytes(&seed_buf);
        let node_id = hex_encode(&digest[..8]);
        let short_id = compute_short_id(&node_id);
        let id = Self {
            node_id,
            short_id,
            display_name: hostname,
        };
        if let Ok(json) = serde_json::to_string_pretty(&id) {
            let _ = write_private_file(&path, json.as_bytes());
        }
        id
    }
}

pub fn compute_short_id(node_id: &str) -> u32 {
    let d = sha256_bytes(node_id.as_bytes());
    let v = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    if v == 0 { 1 } else { v }
}

fn read_hostname() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname") {
        let t = h.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    let mut buf = [0u8; 128];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len() - 1) };
    if rc == 0 {
        if let Ok(c) = CStr::from_bytes_until_nul(&buf) {
            if let Ok(s) = c.to_str() {
                if !s.trim().is_empty() {
                    return s.trim().to_string();
                }
            }
        }
    }
    "linux-node".to_string()
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing symlink",
        ));
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u64)
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Physical / logical network interface eligible for cluster discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveNetIface {
    pub name: String,
    pub ifindex: u32,
    pub is_wireless: bool,
    pub carrier_up: bool,
    pub ipv4_addrs: Vec<(Ipv4Addr, Option<Ipv4Addr>)>, // (local_v4, broadcast_v4)
    /// `(local_v4, netmask_v4)` pairs used for prefix-accurate neighbor/interface matching.
    pub ipv4_masks: Vec<(Ipv4Addr, Ipv4Addr)>,
    pub ipv6_link_local: Vec<Ipv6Addr>,
}

pub fn is_excluded_virtual_iface(name: &str) -> bool {
    name == "lo"
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("veth")
        || name.starts_with("waydroid")
        || name.starts_with("lxcbr")
        || name.starts_with("docker")
        || name.starts_with("virbr")
        || name.starts_with("br-")
        || name.starts_with("sit")
        // allow dedicated `wg-tb520fu` WireGuard mesh interface while excluding generic VPNs (`wg0`, etc.).
        || (name.starts_with("wg") && name != "wg-tb520fu")
        || name.starts_with("easytier")
        || name.starts_with("tailscale")
        || name.starts_with("singbox")
}

pub fn is_wireless_iface(name: &str) -> bool {
    let base = Path::new("/sys/class/net").join(name);
    base.join("wireless").exists()
        || base.join("phy80211").exists()
        || name.starts_with("wl")
}

pub fn iface_carrier_up(name: &str) -> bool {
    let p = Path::new("/sys/class/net").join(name).join("carrier");
    fs::read_to_string(p)
        .map(|s| s.trim() == "1")
        .unwrap_or(name == "wg-tb520fu")
}

/// Scan active interfaces, strictly enforcing Wired-First presence (`carrier == 1`,
/// wireless interfaces excluded unless `wifi_override` is true).
pub fn scan_active_interfaces(wifi_override: bool) -> Vec<ActiveNetIface> {
    let mut map: BTreeMap<String, ActiveNetIface> = BTreeMap::new();

    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return Vec::new();
    }

    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        let Ok(name_str) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
            continue;
        };
        if is_excluded_virtual_iface(name_str) {
            continue;
        }
        let flags = ifa.ifa_flags as i32;
        if (flags & libc::IFF_UP) == 0 {
            continue;
        }
        let wireless = is_wireless_iface(name_str);
        if wireless && !wifi_override {
            continue;
        }
        let carrier = iface_carrier_up(name_str);
        if !carrier {
            continue;
        }
        let ifindex = unsafe { libc::if_nametoindex(ifa.ifa_name) };
        if ifindex == 0 {
            continue;
        }

        let entry = map
            .entry(name_str.to_string())
            .or_insert_with(|| ActiveNetIface {
                name: name_str.to_string(),
                ifindex,
                is_wireless: wireless,
                carrier_up: true,
                ipv4_addrs: Vec::new(),
                ipv4_masks: Vec::new(),
                ipv6_link_local: Vec::new(),
            });

        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        if family == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip_u32 = u32::from_be(sin.sin_addr.s_addr);
            let ip = Ipv4Addr::from(ip_u32);
            let mask_u32 = if !ifa.ifa_netmask.is_null() {
                let msin = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                u32::from_be(msin.sin_addr.s_addr)
            } else {
                0
            };
            let mut bcast = if (flags & libc::IFF_BROADCAST) != 0 && !ifa.ifa_ifu.is_null() {
                let bsin = unsafe { &*(ifa.ifa_ifu as *const libc::sockaddr_in) };
                let b_u32 = u32::from_be(bsin.sin_addr.s_addr);
                if b_u32 != 0 {
                    Some(Ipv4Addr::from(b_u32))
                } else {
                    None
                }
            } else {
                None
            };
            if bcast.is_none() && mask_u32 != 0 && mask_u32 != 0xffff_ffff {
                bcast = Some(Ipv4Addr::from(ip_u32 | !mask_u32));
            }
            if !entry.ipv4_addrs.iter().any(|(a, _)| *a == ip) {
                entry.ipv4_addrs.push((ip, bcast));
            }
            let mask_ip = Ipv4Addr::from(mask_u32);
            if !entry.ipv4_masks.iter().any(|(a, m)| *a == ip && *m == mask_ip) {
                entry.ipv4_masks.push((ip, mask_ip));
            }
            // For point-to-point / tiny USB C2C subnets (/29, /30, /31 like 10.52.0.1/30 <-> 10.52.0.2/30),
            // also add direct peer host IPs so C2C links discover instantaneously even if broadcast is filtered!
            let host_span = !mask_u32;
            if mask_u32 != 0 && (1..=7).contains(&host_span) {
                let net_base = ip_u32 & mask_u32;
                for h in 1..host_span {
                    let peer_u32 = net_base | h;
                    if peer_u32 != ip_u32 {
                        let peer_ip = Ipv4Addr::from(peer_u32);
                        if !entry.ipv4_addrs.iter().any(|(_, b)| *b == Some(peer_ip)) {
                            entry.ipv4_addrs.push((ip, Some(peer_ip)));
                        }
                    }
                }
            }
        } else if family == libc::AF_INET6 {
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            if (ip6.segments()[0] & 0xffc0) == 0xfe80 && !entry.ipv6_link_local.contains(&ip6) {
                entry.ipv6_link_local.push(ip6);
            }
        }
    }

    unsafe {
        libc::freeifaddrs(ifap);
    }

    map.into_values()
        .filter(|i| !i.ipv4_addrs.is_empty() || !i.ipv6_link_local.is_empty())
        .collect()
}

/// Inspect all physical / USB / Wi-Fi interfaces on the host (including unplugged `carrier == 0`
/// and disabled Wi-Fi ports) for the Network Diagnostics page in `tb520fu-link-panel`.
pub fn scan_all_physical_interfaces(wifi_override: bool) -> Vec<crate::ipc::LocalIfaceStatus> {
    let active = scan_active_interfaces(wifi_override);
    let mut map: BTreeMap<String, crate::ipc::LocalIfaceStatus> = BTreeMap::new();

    if let Ok(rd) = fs::read_dir("/sys/class/net") {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if is_excluded_virtual_iface(&name) {
                continue;
            }
            let wireless = is_wireless_iface(&name);
            let carrier = iface_carrier_up(&name);
            map.insert(
                name.clone(),
                crate::ipc::LocalIfaceStatus {
                    name,
                    is_wireless: wireless,
                    carrier_up: carrier,
                    active_in_mesh: false,
                    addrs: Vec::new(),
                },
            );
        }
    }

    for a in active {
        let entry = map
            .entry(a.name.clone())
            .or_insert_with(|| crate::ipc::LocalIfaceStatus {
                name: a.name.clone(),
                is_wireless: a.is_wireless,
                carrier_up: a.carrier_up,
                active_in_mesh: true,
                addrs: Vec::new(),
            });
        entry.active_in_mesh = true;
        entry.carrier_up = a.carrier_up;
        for (ip4, _) in &a.ipv4_addrs {
            let s = ip4.to_string();
            if !entry.addrs.contains(&s) {
                entry.addrs.push(s);
            }
        }
        for ip6 in &a.ipv6_link_local {
            entry.addrs.push(format!("{ip6}%{}", a.name));
        }
    }

    map.into_values().collect()
}

/// ChaCha20-Poly1305 encrypted UDP discovery beacon sent over IPv6 `ff02::1%ifindex` and IPv4 broadcast.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeaconMsg {
    pub magic: String,
    pub node_id: String,
    pub short_id: u32,
    pub display_name: String,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub is_wireless: bool,
    pub ts_ms: u64,
}

impl BeaconMsg {
    pub fn new(
        id: &NodeIdentity,
        tcp_port: u16,
        udp_port: u16,
        is_wireless: bool,
    ) -> Self {
        Self {
            magic: "TBL4".into(),
            node_id: id.node_id.clone(),
            short_id: id.short_id,
            display_name: id.display_name.clone(),
            tcp_port,
            udp_port,
            is_wireless,
            ts_ms: unix_ms(),
        }
    }

    pub fn seal(&self, crypto: &ClusterCrypto) -> Option<Vec<u8>> {
        let plain = serde_json::to_vec(self).ok()?;
        crypto.seal_beacon(&plain).ok()
    }

    pub fn open(crypto: &ClusterCrypto, packet: &[u8]) -> Option<Self> {
        let plain = crypto.open_beacon(packet)?;
        let msg: Self = serde_json::from_slice(&plain).ok()?;
        if msg.magic != "TBL4" || msg.node_id.is_empty() || msg.short_id == 0 {
            return None;
        }
        Some(msg)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn pack_udp_frame(
    crypto: &ClusterCrypto,
    ttl: u8,
    chan: UdpChannel,
    seq64: u64,
    src_short: u32,
    dst_short: u32,
    payload: &[u8],
    out_buf: &mut Vec<u8>,
) {
    crypto.seal_udp_frame(
        UDP_MAGIC,
        ttl,
        chan as u8,
        seq64.max(1),
        src_short,
        dst_short,
        payload,
        out_buf,
    );
}

#[derive(Debug, Clone, Copy)]
pub struct ParsedUdpHeader {
    pub ttl: u8,
    pub chan: UdpChannel,
    pub seq64: u64,
    pub seq: u32,
    pub src_short: u32,
    pub dst_short: u32,
}

pub fn unpack_and_verify_udp_frame(
    crypto: &ClusterCrypto,
    datagram: &[u8],
) -> Option<(ParsedUdpHeader, Vec<u8>)> {
    let (ttl, chan_u8, seq64, src_short, dst_short, plain) =
        crypto.open_udp_frame(UDP_MAGIC, datagram)?;
    let chan = UdpChannel::from_u8(chan_u8)?;
    Some((
        ParsedUdpHeader {
            ttl,
            chan,
            seq64,
            seq: (seq64 & 0xffff_ffff) as u32,
            src_short,
            dst_short,
        },
        plain,
    ))
}

/// Decrement TTL in place before forwarding to next hop; returns `false` if TTL expired.
pub fn decrement_udp_ttl_in_place(datagram: &mut [u8]) -> bool {
    if datagram.len() < UDP_HEADER_LEN + UDP_TAG_LEN || datagram[2] <= 1 {
        return false;
    }
    datagram[2] -= 1;
    true
}

/// Symmetric 4-timestamp PTP probe messages carried on `UdpChannel::PtpClock`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum PtpMsg {
    Req { probe_id: u32, t1_ns: u64 },
    Resp { probe_id: u32, t1_ns: u64, t2_ns: u64, t3_ns: u64 },
}

/// Per-peer windowed minimum-RTT clock offset filter (`peer_mono_ns = local_mono_ns + offset_ns`).
#[derive(Debug, Clone, Default)]
pub struct ClockSyncFilter {
    samples: VecDeque<(u64 /* rtt_ns */, i64 /* offset_ns */)>,
    pub offset_ns: i64,
    pub min_rtt_ns: u64,
}

impl ClockSyncFilter {
    pub fn record_probe(&mut self, t1: u64, t2: u64, t3: u64, t4: u64) {
        if t4 < t1 || t3 < t2 {
            return;
        }
        let path_span = t4.saturating_sub(t1);
        let remote_proc = t3.saturating_sub(t2);
        let rtt = path_span.saturating_sub(remote_proc);
        // offset = ((t2 - t1) + (t3 - t4)) / 2, computed in i128 and range-filtered
        // before any narrowing cast so hostile/impossible timestamps can never panic
        // (debug) or wrap/poison the filter (release).
        let d21 = (t2 as i128) - (t1 as i128);
        let d34 = (t3 as i128) - (t4 as i128);
        let offset_i128 = (d21 + d34) / 2;
        if offset_i128 < i64::MIN as i128 || offset_i128 > i64::MAX as i128 {
            return;
        }
        let offset = offset_i128 as i64;

        self.samples.push_back((rtt, offset));
        while self.samples.len() > 12 {
            self.samples.pop_front();
        }
        if let Some(&(best_rtt, best_off)) = self.samples.iter().min_by_key(|(r, _)| *r) {
            self.min_rtt_ns = best_rtt;
            if self.samples.len() == 1 {
                self.offset_ns = best_off;
            } else {
                // Smooth EMA toward minimum-jitter sample to prevent step clicks in audio!
                let err = (best_off as i128) - (self.offset_ns as i128);
                if err.abs() > 50_000_000 {
                    self.offset_ns = best_off;
                } else {
                    self.offset_ns = ((self.offset_ns as i128) + err / 4) as i64;
                }
            }
        }
    }
}

/// Neighbor adjacency metric reported in Link-State Gossip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeighborEdge {
    pub peer_id: String,
    pub rtt_us: u32,
    pub is_wireless: bool,
    pub ifname: String,
}

impl NeighborEdge {
    /// Link cost for Dijkstra routing: wired links (~50..500 us) always beat Wi-Fi (+50,000 us penalty).
    pub fn route_cost(&self) -> u64 {
        let base = (self.rtt_us.max(50)) as u64;
        if self.is_wireless {
            base + 50_000
        } else {
            base
        }
    }
}

/// Per-node link-state announcement flooded across the P2P mesh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkStateAnnouncement {
    pub node_id: String,
    pub short_id: u32,
    pub display_name: String,
    pub seq: u64,
    pub outputs: Vec<OutputGeom>,
    pub audio_sinks: Vec<AudioSinkInfo>,
    pub neighbors: Vec<NeighborEdge>,
}

/// Computed shortest path route from `local_node_id` to a reachable cluster node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputedRoute {
    pub target_node_id: String,
    pub target_short_id: u32,
    pub next_hop_node_id: String,
    pub hop_count: u8,
    pub total_cost_us: u64,
    pub any_wireless: bool,
    pub egress_ifname: String,
}

#[derive(Eq, PartialEq)]
struct DijkEntry {
    cost: u64,
    hops: u8,
    node_id: String,
}

impl Ord for DijkEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .cmp(&self.cost)
            .then_with(|| other.hops.cmp(&self.hops))
            .then_with(|| other.node_id.cmp(&self.node_id))
    }
}

impl PartialOrd for DijkEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Pure Dijkstra multi-hop shortest-wired-path solver over the cluster Link-State Database.
/// Only traverses verified bidirectional edges (or direct local neighbor links) so stale dead
/// links are pruned immediately when any node unplugs a cable!
pub fn compute_shortest_routes(
    local_node_id: &str,
    direct_neighbors: &[NeighborEdge],
    lsdb: &BTreeMap<String, LinkStateAnnouncement>,
) -> BTreeMap<String, ComputedRoute> {
    let mut dist: BTreeMap<String, (u64, u8, String, bool, String)> = BTreeMap::new();
    let mut heap = BinaryHeap::new();

    for dn in direct_neighbors {
        if dn.peer_id == local_node_id {
            continue;
        }
        let cost = dn.route_cost();
        let replace = dist
            .get(&dn.peer_id)
            .is_none_or(|(c, ..)| cost < *c);
        if replace {
            dist.insert(
                dn.peer_id.clone(),
                (cost, 1, dn.peer_id.clone(), dn.is_wireless, dn.ifname.clone()),
            );
            heap.push(DijkEntry {
                cost,
                hops: 1,
                node_id: dn.peer_id.clone(),
            });
        }
    }

    while let Some(DijkEntry {
        cost,
        hops,
        node_id,
    }) = heap.pop()
    {
        let Some((best_cost, _, first_hop, wireless_so_far, egress_if)) =
            dist.get(&node_id).cloned()
        else {
            continue;
        };
        if cost > best_cost || hops >= MAX_MESH_TTL {
            continue;
        }
        let Some(lsa) = lsdb.get(&node_id) else {
            continue;
        };
        for edge in &lsa.neighbors {
            if edge.peer_id == local_node_id {
                continue;
            }
            // Verify reverse link exists in peer's LSA (if present) so severed cables vanish immediately
            if let Some(peer_lsa) = lsdb.get(&edge.peer_id) {
                if !peer_lsa.neighbors.iter().any(|r| r.peer_id == node_id) {
                    continue;
                }
            } else {
                continue;
            }
            let next_cost = cost.saturating_add(edge.route_cost());
            let next_hops = hops + 1;
            let next_wireless = wireless_so_far || edge.is_wireless;
            let better = dist
                .get(&edge.peer_id)
                .is_none_or(|(c, h, ..)| (next_cost, next_hops) < (*c, *h));
            if better {
                dist.insert(
                    edge.peer_id.clone(),
                    (
                        next_cost,
                        next_hops,
                        first_hop.clone(),
                        next_wireless,
                        egress_if.clone(),
                    ),
                );
                heap.push(DijkEntry {
                    cost: next_cost,
                    hops: next_hops,
                    node_id: edge.peer_id.clone(),
                });
            }
        }
    }

    let mut out = BTreeMap::new();
    for (target, (total_cost_us, hop_count, next_hop_node_id, any_wireless, egress_ifname)) in dist
    {
        let target_short_id = lsdb
            .get(&target)
            .map(|l| l.short_id)
            .unwrap_or_else(|| compute_short_id(&target));
        out.insert(
            target.clone(),
            ComputedRoute {
                target_node_id: target,
                target_short_id,
                next_hop_node_id,
                hop_count,
                total_cost_us,
                any_wireless,
                egress_ifname,
            },
        );
    }
    out
}

/// Bind a dual-stack IPv6+IPv4 UDP socket (`[::]:port`, `IPV6_V6ONLY = 0`).
pub fn bind_dual_stack_udp(port: u16, reuse: bool) -> Result<UdpSocket, String> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("create udp6 socket: {e}"))?;
    let _ = sock.set_only_v6(false);
    let _ = sock.set_broadcast(true);
    if reuse {
        let _ = sock.set_reuse_address(true);
        #[cfg(unix)]
        let _ = sock.set_reuse_port(true);
    }
    sock.set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;
    let addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0);
    sock.bind(&SockAddr::from(addr))
        .map_err(|e| format!("bind [::]:{port}: {e}"))?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock).map_err(|e| format!("tokio udp: {e}"))
}

/// Bind a dual-stack IPv6+IPv4 TCP listener (`[::]:port`, `IPV6_V6ONLY = 0`).
pub fn bind_dual_stack_tcp(port: u16) -> Result<TcpListener, String> {
    let sock = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))
        .map_err(|e| format!("create tcp6 socket: {e}"))?;
    let _ = sock.set_only_v6(false);
    let _ = sock.set_reuse_address(true);
    sock.set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;
    let addr = SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0);
    sock.bind(&SockAddr::from(addr))
        .map_err(|e| format!("bind tcp [::]:{port}: {e}"))?;
    sock.listen(64).map_err(|e| format!("listen: {e}"))?;
    let std_l: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_l).map_err(|e| format!("tokio tcp listener: {e}"))
}

/// Join IPv6 link-local all-nodes multicast (`ff02::1`) on a specific interface `ifindex`.
pub fn join_ipv6_link_multicast(udp: &UdpSocket, ifindex: u32) {
    use std::os::fd::AsRawFd;
    let mreq = libc::ipv6_mreq {
        ipv6mr_multiaddr: libc::in6_addr {
            s6_addr: [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
        },
        ipv6mr_interface: ifindex,
    };
    unsafe {
        let _ = libc::setsockopt(
            udp.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_ADD_MEMBERSHIP,
            &mreq as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::ipv6_mreq>() as libc::socklen_t,
        );
    }
}

/// Emit an encrypted discovery beacon across all active interfaces (both IPv6 `ff02::1%ifindex` and IPv4 broadcast).
pub async fn broadcast_discovery_beacons(
    disc_sock: &UdpSocket,
    ifaces: &[ActiveNetIface],
    id: &NodeIdentity,
    tcp_port: u16,
    udp_port: u16,
    crypto: &ClusterCrypto,
    static_seeds: &[SocketAddr],
) {
    use std::os::fd::AsRawFd;
    for iface in ifaces {
        join_ipv6_link_multicast(disc_sock, iface.ifindex);
        let msg = BeaconMsg::new(id, tcp_port, udp_port, iface.is_wireless);
        let Some(bytes) = msg.seal(crypto) else {
            continue;
        };

        // 1. IPv6 Link-Local Multicast `[ff02::1]:port%ifindex` (zero-config on bare USB/Ethernet!)
        if !iface.ipv6_link_local.is_empty() {
            let idx = iface.ifindex;
            unsafe {
                let _ = libc::setsockopt(
                    disc_sock.as_raw_fd(),
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_IF,
                    &idx as *const _ as *const libc::c_void,
                    std::mem::size_of::<u32>() as libc::socklen_t,
                );
            }
            let dst6 = SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                DEFAULT_DISCOVERY_PORT,
                0,
                iface.ifindex,
            ));
            let _ = disc_sock.send_to(&bytes, dst6).await;
        }

        // 2. IPv4 Directed Subnet Broadcast (works even if IPv6 is disabled on `usb0`!)
        for (_local_v4, bcast_opt) in &iface.ipv4_addrs {
            if let Some(bcast) = bcast_opt {
                // Convert IPv4 broadcast to IPv4-mapped IPv6 (`::ffff:a.b.c.d`) for dual-stack socket
                let mapped = bcast.to_ipv6_mapped();
                let dst4 = SocketAddr::V6(SocketAddrV6::new(
                    mapped,
                    DEFAULT_DISCOVERY_PORT,
                    0,
                    0,
                ));
                let _ = disc_sock.send_to(&bytes, dst4).await;
            }
        }
    }

    // 3. Optional explicit seed peers
    if !static_seeds.is_empty() {
        let msg = BeaconMsg::new(id, tcp_port, udp_port, false);
        if let Some(bytes) = msg.seal(crypto) {
            for seed in static_seeds {
                let target = match seed {
                    SocketAddr::V4(v4) => SocketAddr::V6(SocketAddrV6::new(
                        v4.ip().to_ipv6_mapped(),
                        DEFAULT_DISCOVERY_PORT,
                        0,
                        0,
                    )),
                    SocketAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(
                        *v6.ip(),
                        DEFAULT_DISCOVERY_PORT,
                        v6.flowinfo(),
                        v6.scope_id(),
                    )),
                };
                let _ = disc_sock.send_to(&bytes, target).await;
            }
        }
    }
}

/// Normalize dual-stack `::ffff:a.b.c.d` SocketAddr back to clean V4 or scoped V6.
pub fn normalize_peer_addr(addr: SocketAddr, new_port: u16) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(*v4.ip(), new_port)),
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::V4(SocketAddrV4::new(v4, new_port))
            } else {
                SocketAddr::V6(SocketAddrV6::new(
                    *v6.ip(),
                    new_port,
                    v6.flowinfo(),
                    v6.scope_id(),
                ))
            }
        }
    }
}

/// Determine which active interface owns a direct neighbor's SocketAddr.
///
/// IPv4 links are matched against each interface's actual netmask (longest prefix wins),
/// never a hard-coded `/24`. IPv4-mapped IPv6 (`::ffff:a.b.c.d`) is normalized to IPv4.
/// Global / unscoped IPv6 and loopback or excluded virtual interfaces return `None`
/// (callers must fail closed when `wifi_override` is off).
pub fn match_addr_to_iface(addr: &SocketAddr, ifaces: &[ActiveNetIface]) -> Option<(String, bool)> {
    fn match_ipv4(ip: Ipv4Addr, ifaces: &[ActiveNetIface]) -> Option<(String, bool)> {
        let peer = u32::from(ip);
        let mut best: Option<(u32, String, bool)> = None;
        for iface in ifaces {
            let mut iface_prefix: Option<u32> = None;
            for (local, mask) in &iface.ipv4_masks {
                let m = u32::from(*mask);
                if m == 0 {
                    continue;
                }
                let l = u32::from(*local);
                if (l & m) == (peer & m) {
                    let plen = m.count_ones();
                    if iface_prefix.is_none_or(|p| plen > p) {
                        iface_prefix = Some(plen);
                    }
                }
            }
            // Backward-compatible fallback for manually constructed ifaces without mask
            // metadata: only an exact local-address match is accepted (never a guessed /24).
            if iface_prefix.is_none()
                && iface.ipv4_masks.is_empty()
                && iface.ipv4_addrs.iter().any(|(lip, _)| *lip == ip)
            {
                iface_prefix = Some(32);
            }
            if let Some(plen) = iface_prefix {
                if best.as_ref().is_none_or(|(b, _, _)| plen > *b) {
                    best = Some((plen, iface.name.clone(), iface.is_wireless));
                }
            }
        }
        best.map(|(_, name, wireless)| (name, wireless))
    }

    match addr {
        SocketAddr::V4(v4) => match_ipv4(*v4.ip(), ifaces),
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                return match_ipv4(v4, ifaces);
            }
            if v6.scope_id() != 0 {
                ifaces
                    .iter()
                    .find(|i| i.ifindex == v6.scope_id())
                    .map(|i| (i.name.clone(), i.is_wireless))
            } else {
                None
            }
        }
    }
}

/// V2 fail-closed interface ownership gate shared by JSON peer sessions and `T5DP`.
/// Unmatched addresses (loopback, excluded virtual ifaces, unscoped IPv6) are rejected
/// unless `wifi_override` is on; a matched wireless interface is likewise rejected when
/// `wifi_override` is off. Under `wifi_override`, unmatched peers are treated as wireless
/// with an empty `ifname` so they can never be selected as direct wired display peers.
fn gate_peer_iface(
    addr: &SocketAddr,
    ifaces: &[ActiveNetIface],
    wifi_ok: bool,
) -> Result<(String, bool), String> {
    let clean = normalize_peer_addr(*addr, addr.port());
    let (ifname, is_wireless) = match match_addr_to_iface(&clean, ifaces) {
        Some(pair) => pair,
        None if wifi_ok => (String::new(), true),
        None => {
            return Err(format!(
                "iface ownership not matched (fail-closed): peer={clean}"
            ));
        }
    };
    if is_wireless && !wifi_ok {
        return Err(format!(
            "wireless peer rejected while wifi_override=false: peer={clean} ifname={ifname}"
        ));
    }
    Ok((ifname, is_wireless))
}

/// Routed TCP control / clipboard / file-stream message envelope across 1..8 mesh hops.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshEnvelope {
    pub src_node: String,
    pub dst_node: String, // "*" for cluster broadcast, or specific `node_id`
    pub ttl: u8,
    pub msg_id: u64,
    pub payload: MeshPayload,
}

/// Cluster-wide active cursor ownership state synchronized across all peers (LWW by TopologyVersion).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CursorOwnerState {
    pub active_node_id: String,
    #[serde(default)]
    pub controller_node_id: Option<String>,
    #[serde(default)]
    pub version: TopologyVersion,
}

/// Unified clipboard & chunked file transfer sub-protocol carried over `MeshPayload::Transfer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TransferMsg {
    ClipboardBlob {
        mime: String,
        digest: String,
        bytes: Vec<u8>,
    },
    FileManifestOffer {
        digest: String,
        token: String,
        roots: Vec<String>,
        entries: Vec<MeshFileEntry>,
        total_bytes: u64,
        /// If `true`, came from an explicit Edge Drop-Shelf drag-and-drop -> auto-materialize & show card!
        auto_drop_shelf: bool,
    },
    FileFetchReq {
        req_id: u64,
        token: String,
        rel_path: String,
        offset: u64,
        max_len: u32,
    },
    FileFetchChunk {
        req_id: u64,
        token: String,
        rel_path: String,
        offset: u64,
        total_size: u64,
        eof: bool,
        error: Option<String>,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MeshPayload {
    LinkState(LinkStateAnnouncement),
    TopologySync(TopologyStore),
    AudioConfigSync(AudioClusterConfig),
    CursorOwnerSync(CursorOwnerState),
    AudioTestClap,
    AcousticProbeStart(AcousticProbeReq),
    AcousticProbeDone(AcousticProbeReport),
    Transfer(TransferMsg),
    /// Request a connected wired PC host to start or stop a Soft DP-in (`ext_display`) session to the sender.
    ExtDisplayControl {
        enable: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshFileEntry {
    pub rel_path: String,
    pub size: u64,
    pub is_dir: bool,
}

pub async fn write_framed_json<T: Serialize, W: AsyncWrite + Unpin>(
    stream: &mut W,
    val: &T,
) -> Result<(), String> {
    let data = serde_json::to_vec(val).map_err(|e| format!("json encode: {e}"))?;
    if data.len() > MAX_JSON_FRAME_BYTES {
        return Err("frame exceeds 32 MiB limit".into());
    }
    let len = (data.len() as u32).to_be_bytes();
    stream
        .write_all(&len)
        .await
        .map_err(|e| format!("tcp write len: {e}"))?;
    stream
        .write_all(&data)
        .await
        .map_err(|e| format!("tcp write body: {e}"))?;
    Ok(())
}

pub async fn read_framed_json<T: for<'de> Deserialize<'de>, R: AsyncRead + Unpin>(
    stream: &mut R,
    max_len: usize,
) -> Result<T, String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("tcp read len: {e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > max_len {
        return Err(format!("invalid frame length {len}"));
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("tcp read body: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("json decode: {e}"))
}

/// Upgrade a TCP peer session to TLS 1.3 mTLS with RFC 8446 exporter channel binding.
pub async fn perform_tcp_handshake(
    stream: TcpStream,
    crypto: &ClusterCrypto,
    outbound: bool,
    local: &NodeIdentity,
    local_udp_port: u16,
) -> Result<(crate::transport_tls::AsyncMeshTlsStream, NodeIdentity, u16), String> {
    let (tls_stream, (node_id, short_id, display_name), peer_udp_port) = crypto
        .upgrade_mesh_tls13(
            stream,
            outbound,
            &local.node_id,
            local.short_id,
            &local.display_name,
            local_udp_port,
        )
        .await?;
    Ok((
        tls_stream,
        NodeIdentity {
            node_id,
            short_id,
            display_name,
        },
        peer_udp_port,
    ))
}

/// High-level runtime handle to the running P2P Mesh Engine.
pub struct MeshRuntime {
    pub local: NodeIdentity,
    pub psk_bytes: Vec<u8>,
    pub crypto: Arc<ClusterCrypto>,
    pub udp_seq64: AtomicU64,
    pub udp_sock: Arc<UdpSocket>,
    pub state: Arc<RwLock<MeshGraphState>>,
    pub tcp_out_tx: mpsc::Sender<MeshEnvelope>,
    pub events_tx: broadcast::Sender<MeshEvent>,
}

#[derive(Debug, Default)]
pub struct MeshGraphState {
    pub wifi_override: bool,
    pub active_ifaces: Vec<ActiveNetIface>,
    pub direct_peers: HashMap<String, DirectPeerConn>,
    pub lsdb: BTreeMap<String, LinkStateAnnouncement>,
    pub routes: BTreeMap<String, ComputedRoute>,
    pub short_to_node: HashMap<u32, String>,
    pub clocks: HashMap<String, ClockSyncFilter>,
    pub local_lsa_seq: u64,
    pub local_outputs: Vec<OutputGeom>,
    pub local_audio_sinks: Vec<AudioSinkInfo>,
    pub seen_msg_ids: VecDeque<u64>,
}

#[derive(Debug, Clone)]
pub struct DirectPeerConn {
    pub peer: NodeIdentity,
    pub tcp_tx: mpsc::Sender<MeshEnvelope>,
    pub udp_addr: SocketAddr,
    pub ifname: String,
    pub is_wireless: bool,
    pub rtt_us: u32,
    pub last_seen: Instant,
}

#[derive(Clone)]
pub enum MeshEvent {
    TopologyChanged,
    PeerOffline(String),
    UdpPayload {
        src_node_id: String,
        src_short_id: u32,
        chan: UdpChannel,
        seq: u32,
        payload: Vec<u8>,
    },
    Envelope(MeshEnvelope),
    /// Dedicated high-bandwidth Soft DP-in (`T5DP`) TLS 1.3 + ChaCha20-Poly1305 duplex stream
    /// accepted on `DEFAULT_TCP_MESH_PORT` *after* mTLS authentication and interface ownership checks.
    DirectDisplayStream {
        stream: Arc<Mutex<Option<(T5dpAeadReader, T5dpAeadWriter)>>>,
        peer_addr: SocketAddr,
    },
}

impl MeshRuntime {
    /// Locate a directly connected physical wired peer (`!is_wireless` & non-tunnel) for Soft DP-in (`ext_display`).
    pub fn find_direct_wired_peer(
        &self,
        preferred_id: Option<&str>,
    ) -> Option<(NodeIdentity, SocketAddr, String)> {
        let g = self.state.read().unwrap();
        if let Some(pid) = preferred_id {
            if let Some(dp) = g.direct_peers.get(pid) {
                if !dp.is_wireless && !dp.ifname.is_empty() && dp.ifname != "wg-tb520fu" {
                    return Some((dp.peer.clone(), dp.udp_addr, dp.ifname.clone()));
                }
            }
        }
        g.direct_peers
            .values()
            .find(|dp| !dp.is_wireless && !dp.ifname.is_empty() && dp.ifname != "wg-tb520fu")
            .map(|dp| (dp.peer.clone(), dp.udp_addr, dp.ifname.clone()))
    }
    /// Send a low-latency UDP frame (`Input` or `Audio`) to `dst_node_id` via 1-hop or multi-hop ChaCha20-Poly1305 fastpath.
    pub async fn send_udp_to(
        &self,
        dst_node_id: &str,
        chan: UdpChannel,
        _seq: u32,
        payload: &[u8],
    ) -> Result<(), String> {
        let (dst_short, next_udp_addr) = {
            let g = self.state.read().unwrap();
            if let Some(dp) = g.direct_peers.get(dst_node_id) {
                if !dp.is_wireless || g.wifi_override {
                    (dp.peer.short_id, dp.udp_addr)
                } else {
                    return Err("wireless peer disabled".into());
                }
            } else if let Some(route) = g.routes.get(dst_node_id) {
                let dp = g
                    .direct_peers
                    .get(&route.next_hop_node_id)
                    .ok_or_else(|| "next hop disconnected".to_string())?;
                (route.target_short_id, dp.udp_addr)
            } else {
                return Err(format!("peer {dst_node_id} unreachable"));
            }
        };

        let seq64 = self
            .udp_seq64
            .fetch_add(1, AtomicOrdering::Relaxed)
            .wrapping_add(1);
        let mut frame = Vec::with_capacity(UDP_HEADER_LEN + payload.len() + UDP_TAG_LEN);
        pack_udp_frame(
            &self.crypto,
            MAX_MESH_TTL,
            chan,
            seq64,
            self.local.short_id,
            dst_short,
            payload,
            &mut frame,
        );
        let mapped = to_dual_stack_dest(next_udp_addr);
        self.udp_sock
            .send_to(&frame, mapped)
            .await
            .map(|_| ())
            .map_err(|e| format!("udp send: {e}"))
    }

    /// Send or broadcast a routed TCP envelope (`dst_node = "*"` or specific `node_id`).
    pub async fn send_envelope(&self, dst_node: &str, payload: MeshPayload) {
        let mut rnd = [0u8; 8];
        let _ = getrandom::fill(&mut rnd);
        let msg_id = u64::from_be_bytes(rnd);
        let env = MeshEnvelope {
            src_node: self.local.node_id.clone(),
            dst_node: dst_node.to_string(),
            ttl: MAX_MESH_TTL,
            msg_id,
            payload,
        };
        let _ = self.tcp_out_tx.send(env).await;
    }

    /// Convert a remote peer's `CLOCK_MONOTONIC` timestamp into local `CLOCK_MONOTONIC` nanoseconds.
    pub fn peer_ts_to_local_ns(&self, peer_node_id: &str, peer_ts_ns: u64) -> u64 {
        let g = self.state.read().unwrap();
        let off = g
            .clocks
            .get(peer_node_id)
            .map(|c| c.offset_ns)
            .unwrap_or(0);
        // peer_ns = local_ns + offset_ns => local_ns = peer_ns - offset_ns
        ((peer_ts_ns as i128) - (off as i128)).max(0) as u64
    }
}

pub fn to_dual_stack_dest(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::V6(SocketAddrV6::new(
            v4.ip().to_ipv6_mapped(),
            v4.port(),
            0,
            0,
        )),
        SocketAddr::V6(v6) => SocketAddr::V6(v6),
    }
}


/// Bounded concurrent unauthenticated handshake admission gate.
#[derive(Clone)]
pub struct HandshakeLimiter {
    sem: Arc<Semaphore>,
}

impl HandshakeLimiter {
    pub fn new(max: usize) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(max.max(1))),
        }
    }

    pub fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.sem.clone().try_acquire_owned().ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamPrefix {
    Full([u8; 4]),
    Empty,
    Partial,
}

/// Collect exactly 4 prefix bytes before classifying the connection.
/// Never falls through to the JSON handshake when only a partial prefix was seen.
async fn peek_stream_magic(stream: &TcpStream, timeout: Duration) -> StreamPrefix {
    let start = Instant::now();
    let mut magic = [0u8; 4];
    let mut saw_any = false;
    loop {
        if start.elapsed() >= timeout {
            return if saw_any { StreamPrefix::Partial } else { StreamPrefix::Empty };
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        match tokio::time::timeout(remaining, stream.peek(&mut magic)).await {
            Ok(Ok(n)) if n >= 4 => return StreamPrefix::Full(magic),
            Ok(Ok(0)) => {
                return if saw_any { StreamPrefix::Partial } else { StreamPrefix::Empty };
            }
            Ok(Ok(_)) => {
                saw_any = true;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(Err(_)) | Err(_) => {
                return if saw_any { StreamPrefix::Partial } else { StreamPrefix::Empty };
            }
        }
    }
}

/// Authenticate a `T5DP` viewer stream (TLS 1.3 mTLS + exporter ChaCha20-Poly1305 duplex) and enforce
/// `wifi_override` / interface ownership *before* any `ForceRelease` or `stop()`
/// can run against an existing legitimate Soft DP-in session.
pub async fn preauthenticate_t5dp_stream(
    stream: TcpStream,
    psk: String,
    peer_addr: SocketAddr,
    ifaces: &[ActiveNetIface],
    wifi_ok: bool,
) -> Result<((T5dpAeadReader, T5dpAeadWriter), (u16, u16, u16)), String> {
    let _ = gate_peer_iface(&peer_addr, ifaces, wifi_ok)?;

    let std_stream = stream
        .into_std()
        .map_err(|e| format!("t5dp into_std: {e}"))?;
    let _ = std_stream.set_nonblocking(false);
    tokio::task::spawn_blocking(move || {
        crate::ext_display::server_handshake(std_stream, psk.as_bytes())
    })
    .await
    .map_err(|e| format!("t5dp handshake task failed: {e}"))?
}

/// Spawn the background P2P Mesh Engine (Discovery + Carrier Watchdog + TCP Gossip/Router + UDP Fastpath + PTP Clock Sync).
pub async fn spawn_mesh_engine(
    local: NodeIdentity,
    psk: String,
    tcp_port: u16,
    udp_port: u16,
    static_seeds: Vec<SocketAddr>,
    initial_wifi_override: bool,
) -> Result<Arc<MeshRuntime>, String> {
    let udp_sock = Arc::new(bind_dual_stack_udp(udp_port, false)?);
    let disc_sock = Arc::new(bind_dual_stack_udp(DEFAULT_DISCOVERY_PORT, true)?);
    let tcp_listener = bind_dual_stack_tcp(tcp_port)?;
    let crypto = Arc::new(ClusterCrypto::new(psk.as_bytes(), &local.node_id));

    let mut init_state = MeshGraphState {
        wifi_override: initial_wifi_override,
        active_ifaces: scan_active_interfaces(initial_wifi_override),
        ..Default::default()
    };
    init_state
        .short_to_node
        .insert(local.short_id, local.node_id.clone());

    let state = Arc::new(RwLock::new(init_state));
    let (tcp_out_tx, mut tcp_out_rx) = mpsc::channel::<MeshEnvelope>(256);
    let (events_tx, _) = broadcast::channel::<MeshEvent>(512);

    let rt = Arc::new(MeshRuntime {
        local: local.clone(),
        psk_bytes: psk.as_bytes().to_vec(),
        crypto,
        udp_seq64: AtomicU64::new(1),
        udp_sock: udp_sock.clone(),
        state: state.clone(),
        tcp_out_tx: tcp_out_tx.clone(),
        events_tx: events_tx.clone(),
    });

    let pending_dials: Arc<Mutex<HashMap<String, Instant>>> = Arc::new(Mutex::new(HashMap::new()));

    // 1. Outbound TCP envelope router task
    {
        let rt_c = rt.clone();
        tokio::spawn(async move {
            while let Some(env) = tcp_out_rx.recv().await {
                route_tcp_envelope(&rt_c, env, None).await;
            }
        });
    }

    // 2. TCP Inbound listener task
    {
        let rt_c = rt.clone();
        let psk_c = psk.clone();
        let handshake_limiter = HandshakeLimiter::new(MAX_UNAUTH_HANDSHAKES);
        tokio::spawn(async move {
            loop {
                let Ok((stream, raw_peer)) = tcp_listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let Some(permit) = handshake_limiter.try_acquire() else {
                    crate::link_log::warn_ratelimited(
                        &format!("accept_limit:{}", raw_peer.ip()),
                        10_000,
                        "mesh",
                        "handshake_limit_reached",
                        format!("peer_addr={raw_peer} max={MAX_UNAUTH_HANDSHAKES}"),
                    );
                    drop(stream);
                    continue;
                };
                let rt_conn = rt_c.clone();
                let psk_conn = psk_c.clone();
                tokio::spawn(async move {
                    // collect exactly 4 bytes before classifying the stream; a
                    // split TCP segment (e.g. "T5"+"DP") must not fall through to the
                    // JSON envelope path and desynchronize the peer session.
                    match peek_stream_magic(&stream, Duration::from_millis(1500)).await {
                        StreamPrefix::Full(magic) if magic == T5DP_STREAM_MAGIC => {
                            let wifi_ok = rt_conn.state.read().unwrap().wifi_override;
                            let ifaces = scan_active_interfaces(wifi_ok);
                            match preauthenticate_t5dp_stream(
                                stream,
                                psk_conn,
                                raw_peer,
                                &ifaces,
                                wifi_ok,
                            )
                            .await
                            {
                                Ok((duplex_stream, _geom)) => {
                                    let clean_peer =
                                        normalize_peer_addr(raw_peer, raw_peer.port());
                                    drop(permit);
                                    let _ = rt_conn.events_tx.send(
                                        MeshEvent::DirectDisplayStream {
                                            stream: Arc::new(Mutex::new(Some(duplex_stream))),
                                            peer_addr: clean_peer,
                                        },
                                    );
                                }
                                Err(e) => {
                                    crate::link_log::warn_ratelimited(
                                        &format!("t5dp_reject:{}", raw_peer.ip()),
                                        10_000,
                                        "mesh",
                                        "t5dp_preauth_reject",
                                        format!("peer_addr={raw_peer} err={e}"),
                                    );
                                }
                            }
                        }
                        StreamPrefix::Partial => {
                            crate::link_log::warn_ratelimited(
                                &format!("partial_prefix:{}", raw_peer.ip()),
                                10_000,
                                "mesh",
                                "tcp_prefix_partial_reject",
                                format!("peer_addr={raw_peer} err=incomplete_4byte_prefix"),
                            );
                        }
                        StreamPrefix::Full(_) | StreamPrefix::Empty => {
                            handle_peer_tcp_session(
                                rt_conn,
                                stream,
                                raw_peer,
                                psk_conn,
                                false,
                                Some(permit),
                            )
                            .await;
                        }
                    }
                });
            }
        });
    }

    // 3. Discovery Beacon Sender + 120ms Wired Carrier Watchdog
    {
        let rt_c = rt.clone();
        let disc_c = disc_sock.clone();
        tokio::spawn(async move {
            let mut tick_count = 0u64;
            let mut interval = tokio::time::interval(Duration::from_millis(120));
            loop {
                interval.tick().await;
                tick_count += 1;

                let wifi_ok = rt_c.state.read().unwrap().wifi_override;
                let ifaces = scan_active_interfaces(wifi_ok);

                // Immediately evict any direct peer whose physical wired carrier dropped (`carrier == 0`)
                // or whose wireless link was disabled!
                let mut evicted = Vec::new();
                {
                    let mut g = rt_c.state.write().unwrap();
                    g.active_ifaces = ifaces.clone();
                    g.direct_peers.retain(|pid, conn| {
                        let carrier_alive = if conn.ifname.is_empty() {
                            // Unknown/unmatched iface is only tolerated under wifi_override;
                            // with wired-first enabled it must never be treated as alive.
                            wifi_ok
                        } else {
                            ifaces.iter().any(|i| i.name == conn.ifname)
                        };
                        let timed_out = conn.last_seen.elapsed() > Duration::from_secs(6);
                        let wireless_blocked = conn.is_wireless && !wifi_ok;
                        if !carrier_alive || timed_out || wireless_blocked {
                            let why = if !carrier_alive {
                                "carrier_lost"
                            } else if wireless_blocked {
                                "wifi_disabled"
                            } else {
                                "heartbeat_timeout_6s"
                            };
                            evicted.push((pid.clone(), conn.peer.display_name.clone(), conn.ifname.clone(), why));
                            false
                        } else {
                            true
                        }
                    });
                    if !evicted.is_empty() {
                        recompute_graph_locked(&rt_c.local, &mut g);
                    }
                }
                for (pid, pname, ifname, why) in evicted {
                    crate::link_log::warn(
                        "mesh",
                        "peer_evicted",
                        format!("peer={pname}({pid}) ifname={ifname} reason={why}"),
                    );
                    let _ = rt_c.events_tx.send(MeshEvent::PeerOffline(pid));
                    let _ = rt_c.events_tx.send(MeshEvent::TopologyChanged);
                    publish_local_lsa(&rt_c).await;
                }

                // Every ~600ms emit discovery beacons & PTP clock sync probes
                if tick_count % 5 == 1 {
                    broadcast_discovery_beacons(
                        &disc_c,
                        &ifaces,
                        &rt_c.local,
                        tcp_port,
                        udp_port,
                        &rt_c.crypto,
                        &static_seeds,
                    )
                    .await;
                    send_ptp_probes(&rt_c).await;
                }

                // Every ~2.4s refresh LSA heartbeat
                if tick_count % 20 == 2 {
                    publish_local_lsa(&rt_c).await;
                }
            }
        });
    }

    // 4. Discovery Beacon Receiver -> Automatic P2P Outbound Dialer
    {
        let rt_c = rt.clone();
        let disc_c = disc_sock.clone();
        let psk_c = psk.clone();
        let dials_c = pending_dials.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut beacon_replay = BeaconReplayGuard::default();
            loop {
                let Ok((n, src_raw)) = disc_c.recv_from(&mut buf).await else {
                    continue;
                };
                let Some(beacon) = BeaconMsg::open(&rt_c.crypto, &buf[..n]) else {
                    continue;
                };
                if beacon.node_id == rt_c.local.node_id {
                    continue;
                }
                let peer_tcp = normalize_peer_addr(src_raw, beacon.tcp_port);
                let peer_udp = normalize_peer_addr(src_raw, beacon.udp_port);

                // reject stale (>30s skew) or replayed beacons per (node_id, src_ip).
                if !beacon_replay.accept(&beacon.node_id, peer_tcp.ip(), beacon.ts_ms, unix_ms()) {
                    continue;
                }

                let wifi_ok = rt_c.state.read().unwrap().wifi_override;
                let ifaces = scan_active_interfaces(wifi_ok);
                // fail-closed interface ownership gate on discovery beacons.
                let Ok((ifname, detected_wireless)) = gate_peer_iface(&peer_tcp, &ifaces, wifi_ok)
                else {
                    continue;
                };
                let is_wireless = detected_wireless || beacon.is_wireless;
                if is_wireless && !wifi_ok {
                    continue;
                }

                // Update UDP endpoint & last_seen if already connected
                let already_connected = {
                    let mut g = rt_c.state.write().unwrap();
                    g.short_to_node
                        .insert(beacon.short_id, beacon.node_id.clone());
                    if let Some(dp) = g.direct_peers.get_mut(&beacon.node_id) {
                        // Prefer wired interface over wireless if both exist!
                        if dp.is_wireless && !is_wireless {
                            false
                        } else {
                            dp.last_seen = Instant::now();
                            if !is_wireless {
                                dp.udp_addr = peer_udp;
                                if !ifname.is_empty() {
                                    dp.ifname = ifname.clone();
                                }
                            }
                            true
                        }
                    } else {
                        false
                    }
                };
                if already_connected {
                    continue;
                }

                // Deterministic tie-breaker: lower `node_id` dials immediately; higher `node_id`
                // dials after 1.2s fallback if inbound hasn't arrived (handles asymmetric NAT!).
                let should_dial = {
                    let mut d = dials_c.lock().unwrap();
                    let cooldown = if rt_c.local.node_id < beacon.node_id {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_millis(1400)
                    };
                    if d.get(&beacon.node_id)
                        .is_some_and(|t| t.elapsed() < cooldown)
                    {
                        false
                    } else {
                        d.insert(beacon.node_id.clone(), Instant::now());
                        true
                    }
                };

                if should_dial {
                    let rt_dial = rt_c.clone();
                    let psk_dial = psk_c.clone();
                    let dial_peer_id = beacon.node_id.clone();
                    tokio::spawn(async move {
                        let target = to_dual_stack_dest(peer_tcp);
                        match tokio::time::timeout(
                            Duration::from_millis(1500),
                            TcpStream::connect(target),
                        )
                        .await
                        {
                            Ok(Ok(stream)) => {
                                handle_peer_tcp_session(rt_dial, stream, peer_tcp, psk_dial, true, None)
                                    .await;
                            }
                            Ok(Err(e)) => {
                                crate::link_log::warn_ratelimited(
                                    &format!("dial:{dial_peer_id}"),
                                    15_000,
                                    "mesh",
                                    "tcp_dial_err",
                                    format!("peer={dial_peer_id} addr={peer_tcp} err={e}"),
                                );
                            }
                            Err(_) => {
                                crate::link_log::warn_ratelimited(
                                    &format!("dial:{dial_peer_id}"),
                                    15_000,
                                    "mesh",
                                    "tcp_dial_err",
                                    format!("peer={dial_peer_id} addr={peer_tcp} err=connect_timeout_1500ms"),
                                );
                            }
                        }
                    });
                }
            }
        });
    }

    // 5. Ultra-Low-Latency ChaCha20-Poly1305 UDP Fastpath Receiver & Multi-Hop Forwarder (`Input`, `Audio`, `PtpClock`)
    {
        let rt_c = rt.clone();
        let udp_c = udp_sock.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut udp_replay = UdpReplayGuard::default();
            loop {
                let Ok((n, src_raw)) = udp_c.recv_from(&mut buf).await else {
                    continue;
                };
                let rx_mono_ns = monotonic_ns();
                // enforce fail-closed interface / registered-neighbor gate on UDP 14242.
                let clean_src = normalize_peer_addr(src_raw, src_raw.port());
                let allowed_src = {
                    let g = rt_c.state.read().unwrap();
                    g.direct_peers.values().any(|dp| {
                        dp.udp_addr.ip() == clean_src.ip() && (!dp.is_wireless || g.wifi_override)
                    }) || gate_peer_iface(&clean_src, &g.active_ifaces, g.wifi_override).is_ok()
                };
                if !allowed_src {
                    crate::link_log::inc_udp_mac_drop();
                    continue;
                }

                // RFC 8439 ChaCha20-Poly1305 AEAD verification & decryption (full 128-bit tag).
                let Some((hdr, payload)) =
                    unpack_and_verify_udp_frame(&rt_c.crypto, &buf[..n])
                else {
                    crate::link_log::inc_udp_mac_drop();
                    continue;
                };

                // Multi-hop transit packet -> forward immediately on stack buffer!
                if hdr.dst_short != rt_c.local.short_id && hdr.dst_short != u32::MAX {
                    let next_addr = {
                        let g = rt_c.state.read().unwrap();
                        g.short_to_node
                            .get(&hdr.dst_short)
                            .and_then(|nid| {
                                g.direct_peers
                                    .get(nid)
                                    .map(|dp| dp.udp_addr)
                                    .or_else(|| {
                                        g.routes
                                            .get(nid)
                                            .and_then(|r| g.direct_peers.get(&r.next_hop_node_id))
                                            .map(|dp| dp.udp_addr)
                                    })
                            })
                    };
                    if let Some(nh) = next_addr {
                        if decrement_udp_ttl_in_place(&mut buf[..n])
                            && udp_c
                                .send_to(&buf[..n], to_dual_stack_dest(nh))
                                .await
                                .is_ok()
                        {
                            crate::link_log::inc_udp_forwarded();
                        }
                    }
                    continue;
                }

                // 64-packet sliding-window anti-replay per `(src_short, chan)`.
                if !udp_replay.accept(hdr.src_short, hdr.chan as u8, hdr.seq64) {
                    crate::link_log::inc_udp_mac_drop();
                    continue;
                }

                // Packet is addressed to this node!
                if matches!(hdr.chan, UdpChannel::PtpClock) {
                    crate::link_log::inc_udp_ptp();
                    handle_ptp_packet(&rt_c, hdr.src_short, &payload, rx_mono_ns, src_raw).await;
                    continue;
                }
                match hdr.chan {
                    UdpChannel::Input => crate::link_log::inc_udp_in(),
                    UdpChannel::Audio => crate::link_log::inc_udp_audio(),
                    UdpChannel::PtpClock => {}
                }

                let src_node_id = {
                    let g = rt_c.state.read().unwrap();
                    g.short_to_node
                        .get(&hdr.src_short)
                        .cloned()
                        .unwrap_or_else(|| format!("{:08x}", hdr.src_short))
                };

                let _ = rt_c.events_tx.send(MeshEvent::UdpPayload {
                    src_node_id,
                    src_short_id: hdr.src_short,
                    chan: hdr.chan,
                    seq: hdr.seq,
                    payload,
                });
            }
        });
    }

    Ok(rt)
}

async fn handle_peer_tcp_session(
    rt: Arc<MeshRuntime>,
    stream: TcpStream,
    raw_peer: SocketAddr,
    _psk: String,
    outbound: bool,
    handshake_permit: Option<OwnedSemaphorePermit>,
) {
    let dir_tag = if outbound { "out" } else { "in" };
    let clean_tcp_addr = normalize_peer_addr(raw_peer, raw_peer.port());
    let wifi_ok = rt.state.read().unwrap().wifi_override;
    let ifaces = scan_active_interfaces(wifi_ok);
    // fail-closed interface ownership gate BEFORE TLS 1.3 handshake.
    let (ifname, is_wireless) = match gate_peer_iface(&clean_tcp_addr, &ifaces, wifi_ok) {
        Ok(pair) => pair,
        Err(e) => {
            crate::link_log::warn_ratelimited(
                &format!("iface_rej:{}:{}", dir_tag, clean_tcp_addr.ip()),
                15_000,
                "mesh",
                "tcp_iface_rejected",
                format!("dir={dir_tag} addr={clean_tcp_addr} err={e}"),
            );
            return;
        }
    };

    let local_udp = rt
        .udp_sock
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(DEFAULT_UDP_FAST_PORT);
    let hs_res = perform_tcp_handshake(stream, &rt.crypto, outbound, &rt.local, local_udp).await;
    // The bounded unauthenticated-handshake permit ends right after authentication.
    drop(handshake_permit);
    let (tls_stream, peer_id, peer_udp_port) = match hs_res {
        Ok(triple) => triple,
        Err(e) => {
            crate::link_log::warn_ratelimited(
                &format!("hs:{}:{}", dir_tag, raw_peer.ip()),
                10_000,
                "mesh",
                "tcp_handshake_err",
                format!("dir={dir_tag} peer_addr={raw_peer} err={e}"),
            );
            return;
        }
    };
    let peer_udp_addr = normalize_peer_addr(clean_tcp_addr, peer_udp_port);

    let session_started = Instant::now();
    let (tx, mut rx) = mpsc::channel::<MeshEnvelope>(128);
    {
        let mut g = rt.state.write().unwrap();
        // Keep existing wired connection if a slower wireless duplicate connects
        if let Some(existing) = g.direct_peers.get(&peer_id.node_id) {
            if !existing.is_wireless && is_wireless {
                return;
            }
        }
        g.short_to_node
            .insert(peer_id.short_id, peer_id.node_id.clone());
        g.direct_peers.insert(
            peer_id.node_id.clone(),
            DirectPeerConn {
                peer: peer_id.clone(),
                tcp_tx: tx.clone(),
                udp_addr: peer_udp_addr,
                ifname: ifname.clone(),
                is_wireless,
                rtt_us: if is_wireless { 3500 } else { 150 },
                last_seen: Instant::now(),
            },
        );
        recompute_graph_locked(&rt.local, &mut g);
    }

    crate::link_log::info(
        "mesh",
        "tcp_connected",
        format!(
            "dir={dir_tag} peer={}({}) tcp={clean_tcp_addr} udp={peer_udp_addr} ifname={ifname} wireless={is_wireless}",
            peer_id.display_name, peer_id.node_id
        ),
    );

    let _ = rt.events_tx.send(MeshEvent::TopologyChanged);
    publish_local_lsa(&rt).await;
    send_ptp_probes(&rt).await;

    // Immediately sync our current CRDT TopologyStore & AudioClusterConfig to the newly joined neighbor
    let (lsa_snapshot, all_lsas) = {
        let g = rt.state.read().unwrap();
        let list: Vec<LinkStateAnnouncement> = g.lsdb.values().cloned().collect();
        (g.lsdb.get(&rt.local.node_id).cloned(), list)
    };
    if let Some(my_lsa) = lsa_snapshot {
        let _ = tx
            .send(MeshEnvelope {
                src_node: rt.local.node_id.clone(),
                dst_node: peer_id.node_id.clone(),
                ttl: 1,
                msg_id: unix_ms(),
                payload: MeshPayload::LinkState(my_lsa),
            })
            .await;
    }
    for lsa in all_lsas {
        let _ = tx
            .send(MeshEnvelope {
                src_node: lsa.node_id.clone(),
                dst_node: peer_id.node_id.clone(),
                ttl: 1,
                msg_id: unix_ms().wrapping_add(lsa.seq),
                payload: MeshPayload::LinkState(lsa),
            })
            .await;
    }

    // Split the TCP stream so reading and writing run independently.  Do NOT use
    // `tokio::select!` between `rx.recv()` and `read_framed_json(&mut stream)`: when
    // an outbound envelope becomes ready while a frame is only half-read, select
    // cancels the read future and discards the bytes already consumed from the
    // socket, desynchronising the length-prefixed frame stream (peer then sees a
    // bogus frame length, closes the connection and sends RST).  A split read half
    // keeps `read_exact` cancellation-free during normal operation, while the outer
    // select ensures a dead writer immediately tears down a stalled reader instead
    // of leaving a half-dead `DirectPeerConn` registered.
    let (mut read_half, mut write_half) = tokio::io::split(tls_stream);
    let mut writer: tokio::task::JoinHandle<Result<(), String>> = tokio::spawn(async move {
        while let Some(env) = rx.recv().await {
            if let Err(e) = write_framed_json(&mut write_half, &env).await {
                let _ = write_half.shutdown().await;
                return Err(e);
            }
        }
        Ok(())
    });

    let read_loop = async {
        loop {
            let env: MeshEnvelope = read_framed_json(&mut read_half, MAX_JSON_FRAME_BYTES).await?;
            {
                let mut g = rt.state.write().unwrap();
                if let Some(dp) = g.direct_peers.get_mut(&peer_id.node_id) {
                    dp.last_seen = Instant::now();
                }
            }
            handle_incoming_envelope(&rt, env, &peer_id.node_id).await;
        }
        #[allow(unreachable_code)]
        Ok::<(), String>(())
    };

    let disconnect_reason = tokio::select! {
        res = read_loop => {
            writer.abort();
            match res {
                Ok(()) => "eof".to_string(),
                Err(e) => format!("read_err({e})"),
            }
        }
        join_res = &mut writer => {
            match join_res {
                Ok(Err(e)) => format!("write_err({e})"),
                Ok(Ok(())) => "tx_channel_closed".to_string(),
                Err(e) => format!("writer_task_abort({e})"),
            }
        }
    };

    // Cleanup if this exact TCP channel is still the active direct link
    let removed = {
        let mut g = rt.state.write().unwrap();
        let is_same = g
            .direct_peers
            .get(&peer_id.node_id)
            .is_some_and(|dp| dp.tcp_tx.same_channel(&tx));
        if is_same {
            g.direct_peers.remove(&peer_id.node_id);
            recompute_graph_locked(&rt.local, &mut g);
            true
        } else {
            false
        }
    };
    let dur_ms = session_started.elapsed().as_millis();
    crate::link_log::warn(
        "mesh",
        "tcp_disconnected",
        format!(
            "dir={dir_tag} peer={}({}) ifname={ifname} dur_ms={dur_ms} active_link={removed} reason={disconnect_reason}",
            peer_id.display_name, peer_id.node_id
        ),
    );
    if removed {
        let reachable = rt.state.read().unwrap().routes.contains_key(&peer_id.node_id);
        if !reachable {
            let _ = rt.events_tx.send(MeshEvent::PeerOffline(peer_id.node_id));
        }
        let _ = rt.events_tx.send(MeshEvent::TopologyChanged);
        publish_local_lsa(&rt).await;
    }
}

async fn handle_incoming_envelope(rt: &Arc<MeshRuntime>, mut env: MeshEnvelope, from_hop: &str) {
    // Deduplicate flooded broadcast messages
    {
        let mut g = rt.state.write().unwrap();
        if env.msg_id != 0 && g.seen_msg_ids.contains(&env.msg_id) {
            return;
        }
        if env.msg_id != 0 {
            g.seen_msg_ids.push_back(env.msg_id);
            while g.seen_msg_ids.len() > 512 {
                g.seen_msg_ids.pop_front();
            }
        }
    }

    let is_broadcast = env.dst_node == "*";
    let is_for_us = is_broadcast || env.dst_node == rt.local.node_id;

    if is_for_us {
        if let MeshPayload::LinkState(ref lsa) = env.payload {
            // verify LSA sender matches envelope origin, reject self-spoofing,
            // and enforce strictly monotonic `lsa.seq > old.seq` (drop stale/replayed LSAs
            // without re-flooding them across the mesh).
            if lsa.node_id.is_empty()
                || lsa.node_id != env.src_node
                || lsa.node_id == rt.local.node_id
            {
                return;
            }
            let changed = {
                let mut g = rt.state.write().unwrap();
                let accept = g
                    .lsdb
                    .get(&lsa.node_id)
                    .is_none_or(|old| lsa.seq > old.seq);
                if accept {
                    g.short_to_node.insert(lsa.short_id, lsa.node_id.clone());
                    g.lsdb.insert(lsa.node_id.clone(), lsa.clone());
                    recompute_graph_locked(&rt.local, &mut g);
                    true
                } else {
                    false
                }
            };
            if !changed {
                return;
            }
            let _ = rt.events_tx.send(MeshEvent::TopologyChanged);
        } else {
            let _ = rt.events_tx.send(MeshEvent::Envelope(env.clone()));
        }
    }

    // Forward if broadcast (`*`) or unicast addressed to another node!
    if (is_broadcast || env.dst_node != rt.local.node_id) && env.ttl > 1 {
        env.ttl -= 1;
        route_tcp_envelope(rt, env, Some(from_hop)).await;
    }
}

async fn route_tcp_envelope(rt: &Arc<MeshRuntime>, env: MeshEnvelope, exclude_hop: Option<&str>) {
    let targets: Vec<mpsc::Sender<MeshEnvelope>> = {
        let g = rt.state.read().unwrap();
        if env.dst_node == "*" {
            g.direct_peers
                .iter()
                .filter(|(pid, _)| exclude_hop.is_none_or(|ex| ex != pid.as_str()))
                .map(|(_, dp)| dp.tcp_tx.clone())
                .collect()
        } else if let Some(dp) = g.direct_peers.get(&env.dst_node) {
            vec![dp.tcp_tx.clone()]
        } else if let Some(route) = g.routes.get(&env.dst_node) {
            g.direct_peers
                .get(&route.next_hop_node_id)
                .map(|dp| vec![dp.tcp_tx.clone()])
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };

    for tx in targets {
        let _ = tx.send(env.clone()).await;
    }
}

pub async fn publish_local_lsa(rt: &Arc<MeshRuntime>) {
    let lsa = {
        let mut g = rt.state.write().unwrap();
        g.local_lsa_seq += 1;
        let neighbors: Vec<NeighborEdge> = g
            .direct_peers
            .values()
            .map(|dp| NeighborEdge {
                peer_id: dp.peer.node_id.clone(),
                rtt_us: dp.rtt_us,
                is_wireless: dp.is_wireless,
                ifname: dp.ifname.clone(),
            })
            .collect();
        let lsa = LinkStateAnnouncement {
            node_id: rt.local.node_id.clone(),
            short_id: rt.local.short_id,
            display_name: rt.local.display_name.clone(),
            seq: g.local_lsa_seq,
            outputs: g.local_outputs.clone(),
            audio_sinks: g.local_audio_sinks.clone(),
            neighbors,
        };
        g.lsdb.insert(rt.local.node_id.clone(), lsa.clone());
        recompute_graph_locked(&rt.local, &mut g);
        lsa
    };
    rt.send_envelope("*", MeshPayload::LinkState(lsa)).await;
}

fn recompute_graph_locked(local: &NodeIdentity, g: &mut MeshGraphState) {
    let prev_sig: Vec<(String, String, u8, String, bool)> = g
        .routes
        .values()
        .map(|r| {
            (
                r.target_node_id.clone(),
                r.next_hop_node_id.clone(),
                r.hop_count,
                r.egress_ifname.clone(),
                r.any_wireless,
            )
        })
        .collect();
    let direct: Vec<NeighborEdge> = g
        .direct_peers
        .values()
        .map(|dp| NeighborEdge {
            peer_id: dp.peer.node_id.clone(),
            rtt_us: dp.rtt_us,
            is_wireless: dp.is_wireless,
            ifname: dp.ifname.clone(),
        })
        .collect();
    g.routes = compute_shortest_routes(&local.node_id, &direct, &g.lsdb);
    let next_sig: Vec<(String, String, u8, String, bool)> = g
        .routes
        .values()
        .map(|r| {
            (
                r.target_node_id.clone(),
                r.next_hop_node_id.clone(),
                r.hop_count,
                r.egress_ifname.clone(),
                r.any_wireless,
            )
        })
        .collect();
    if next_sig != prev_sig {
        let summary = if g.routes.is_empty() {
            "routes=[]".to_string()
        } else {
            let parts: Vec<String> = g
                .routes
                .values()
                .map(|r| {
                    format!(
                        "{}:{}hop(via={},if={},w={},{}us)",
                        r.target_node_id,
                        r.hop_count,
                        r.next_hop_node_id,
                        r.egress_ifname,
                        r.any_wireless,
                        r.total_cost_us
                    )
                })
                .collect();
            format!("routes=[{}]", parts.join(", "))
        };
        crate::link_log::info("mesh", "routes_changed", summary);
    }
}

async fn send_ptp_probes(rt: &Arc<MeshRuntime>) {
    let targets: Vec<String> = {
        let g = rt.state.read().unwrap();
        g.routes.keys().cloned().collect()
    };
    let probe_id = (unix_ms() & 0xffff_ffff) as u32;
    for peer_id in targets {
        let msg = PtpMsg::Req {
            probe_id,
            t1_ns: monotonic_ns(),
        };
        if let Ok(bytes) = serde_json::to_vec(&msg) {
            let _ = rt
                .send_udp_to(&peer_id, UdpChannel::PtpClock, probe_id, &bytes)
                .await;
        }
    }
}

async fn handle_ptp_packet(
    rt: &Arc<MeshRuntime>,
    src_short: u32,
    payload: &[u8],
    rx_mono_ns: u64,
    _src_raw: SocketAddr,
) {
    let Ok(msg) = serde_json::from_slice::<PtpMsg>(payload) else {
        return;
    };
    let peer_id_opt = {
        let g = rt.state.read().unwrap();
        g.short_to_node.get(&src_short).cloned()
    };
    let Some(peer_id) = peer_id_opt else {
        return;
    };

    match msg {
        PtpMsg::Req { probe_id, t1_ns } => {
            let resp = PtpMsg::Resp {
                probe_id,
                t1_ns,
                t2_ns: rx_mono_ns,
                t3_ns: monotonic_ns(),
            };
            if let Ok(bytes) = serde_json::to_vec(&resp) {
                let _ = rt
                    .send_udp_to(&peer_id, UdpChannel::PtpClock, probe_id, &bytes)
                    .await;
            }
        }
        PtpMsg::Resp {
            t1_ns,
            t2_ns,
            t3_ns,
            ..
        } => {
            let mut g = rt.state.write().unwrap();
            let entry = g.clocks.entry(peer_id.clone()).or_default();
            entry.record_probe(t1_ns, t2_ns, t3_ns, rx_mono_ns);
            let rtt_us = ((entry.min_rtt_ns / 1000).max(40)) as u32;
            if let Some(dp) = g.direct_peers.get_mut(&peer_id) {
                dp.rtt_us = rtt_us;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dijkstra_routes_multi_hop_wired_and_penalizes_wifi() {
        let mut lsdb = BTreeMap::new();
        // 4-node chain: D (rog) <-> B1 (desktop) <-> LAPTOP (laptop) <-> TB520FU (tablet)
        // Plus a slow Wi-Fi direct link between B1 and TB520FU: Dijkstra MUST prefer the 2-hop wired path!
        lsdb.insert(
            "b1".into(),
            LinkStateAnnouncement {
                node_id: "b1".into(),
                short_id: 101,
                display_name: "workstation".into(),
                seq: 1,
                outputs: vec![],
                audio_sinks: vec![],
                neighbors: vec![
                    NeighborEdge {
                        peer_id: "rog".into(),
                        rtt_us: 150,
                        is_wireless: false,
                        ifname: "enp0s20u1".into(),
                    },
                    NeighborEdge {
                        peer_id: "laptop".into(),
                        rtt_us: 115,
                        is_wireless: false,
                        ifname: "enp5s0".into(),
                    },
                    NeighborEdge {
                        peer_id: "tb520fu".into(),
                        rtt_us: 3700,
                        is_wireless: true,
                        ifname: "wlan0".into(),
                    },
                ],
            },
        );
        lsdb.insert(
            "laptop".into(),
            LinkStateAnnouncement {
                node_id: "laptop".into(),
                short_id: 102,
                display_name: "LAPTOP".into(),
                seq: 1,
                outputs: vec![],
                audio_sinks: vec![],
                neighbors: vec![
                    NeighborEdge {
                        peer_id: "b1".into(),
                        rtt_us: 115,
                        is_wireless: false,
                        ifname: "enp3s0".into(),
                    },
                    NeighborEdge {
                        peer_id: "tb520fu".into(),
                        rtt_us: 220,
                        is_wireless: false,
                        ifname: "enp104s0f4u1i2".into(),
                    },
                ],
            },
        );
        lsdb.insert(
            "tb520fu".into(),
            LinkStateAnnouncement {
                node_id: "tb520fu".into(),
                short_id: 103,
                display_name: "yoga-tb520fu".into(),
                seq: 1,
                outputs: vec![],
                audio_sinks: vec![],
                neighbors: vec![
                    NeighborEdge {
                        peer_id: "laptop".into(),
                        rtt_us: 220,
                        is_wireless: false,
                        ifname: "usb0".into(),
                    },
                    NeighborEdge {
                        peer_id: "b1".into(),
                        rtt_us: 3700,
                        is_wireless: true,
                        ifname: "wlp1s0".into(),
                    },
                ],
            },
        );
        lsdb.insert(
            "rog".into(),
            LinkStateAnnouncement {
                node_id: "rog".into(),
                short_id: 104,
                display_name: "ROG-Ally".into(),
                seq: 1,
                outputs: vec![],
                audio_sinks: vec![],
                neighbors: vec![NeighborEdge {
                    peer_id: "b1".into(),
                    rtt_us: 150,
                    is_wireless: false,
                    ifname: "usb0".into(),
                }],
            },
        );

        let b1_direct = lsdb["b1"].neighbors.clone();
        let routes = compute_shortest_routes("b1", &b1_direct, &lsdb);

        // B1 -> TB520FU must route via LAPTOP (2-hop wired = 335 us) rather than direct Wi-Fi (53,700 us)!
        let r_tb = &routes["tb520fu"];
        assert_eq!(r_tb.next_hop_node_id, "laptop");
        assert_eq!(r_tb.hop_count, 2);
        assert!(!r_tb.any_wireless);
        assert_eq!(r_tb.total_cost_us, 115 + 220);

        // ROG -> TB520FU (3-hop wired daisy-chain!)
        let rog_routes = compute_shortest_routes("rog", &lsdb["rog"].neighbors, &lsdb);
        let r_rog_tb = &rog_routes["tb520fu"];
        assert_eq!(r_rog_tb.next_hop_node_id, "b1");
        assert_eq!(r_rog_tb.hop_count, 3);
        assert_eq!(r_rog_tb.total_cost_us, 150 + 115 + 220);
    }

    #[test]
    fn udp_fastpath_frame_survives_multi_hop_ttl_decrement_and_detects_tamper() {
        let crypto = ClusterCrypto::new(b"0123456789abcdef0123456789abcdef", "node-a");
        let mut pkt = Vec::new();
        pack_udp_frame(&crypto, 8, UdpChannel::Input, 42, 101, 103, b"hello-warp", &mut pkt);
        assert!(decrement_udp_ttl_in_place(&mut pkt));
        assert!(decrement_udp_ttl_in_place(&mut pkt));
        let (hdr, body) = unpack_and_verify_udp_frame(&crypto, &pkt).expect("valid after 2 hops");
        assert_eq!(hdr.ttl, 6);
        assert_eq!(hdr.seq64, 42);
        assert_eq!(hdr.seq, 42);
        assert_eq!(body, b"hello-warp");

        // Tamper 1 byte -> rejected by 128-bit Poly1305 tag
        pkt[UDP_HEADER_LEN] ^= 0x01;
        assert!(unpack_and_verify_udp_frame(&crypto, &pkt).is_none());
    }

    #[test]
    fn ptp_clock_filter_converges_sub_millisecond() {
        let mut f = ClockSyncFilter::default();
        // True offset = +5_000_000 ns (+5ms), symmetric one-way delay = 80_000 ns (80 us)
        f.record_probe(1_000_000, 6_080_000, 6_100_000, 1_180_000);
        assert_eq!(f.min_rtt_ns, 160_000);
        assert_eq!(f.offset_ns, 5_000_000);
    }

    #[test]
    fn cursor_owner_and_transfer_msg_roundtrip_json() {
        let cur = MeshPayload::CursorOwnerSync(CursorOwnerState {
            active_node_id: "workstation".into(),
            controller_node_id: Some("laptop".into()),
            version: TopologyVersion {
                epoch: 12345,
                author: "laptop".into(),
            },
        });
        let raw = serde_json::to_string(&cur).unwrap();
        let dec: MeshPayload = serde_json::from_str(&raw).unwrap();
        match dec {
            MeshPayload::CursorOwnerSync(s) => {
                assert_eq!(s.active_node_id, "workstation");
                assert_eq!(s.controller_node_id.as_deref(), Some("laptop"));
                assert_eq!(s.version.epoch, 12345);
            }
            _ => panic!("unexpected variant"),
        }

        let tr = MeshPayload::Transfer(TransferMsg::ClipboardBlob {
            mime: "text/plain;charset=utf-8".into(),
            digest: "abc123".into(),
            bytes: b"hello".to_vec(),
        });
        let raw2 = serde_json::to_string(&tr).unwrap();
        let dec2: MeshPayload = serde_json::from_str(&raw2).unwrap();
        match dec2 {
            MeshPayload::Transfer(TransferMsg::ClipboardBlob { mime, digest, bytes }) => {
                assert_eq!(mime, "text/plain;charset=utf-8");
                assert_eq!(digest, "abc123");
                assert_eq!(bytes, b"hello");
            }
            _ => panic!("unexpected variant"),
        }
    }

    #[tokio::test]
    async fn split_tcp_stream_survives_fragmented_concurrent_bidirectional_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut rd, mut wr) = sock.into_split();
            let writer = tokio::spawn(async move {
                for seq in 0..200u64 {
                    let msg = CursorOwnerState {
                        active_node_id: format!("srv-node-{seq}"),
                        controller_node_id: Some("laptop".into()),
                        version: TopologyVersion {
                            epoch: seq,
                            author: "srv".into(),
                        },
                    };
                    let body = serde_json::to_vec(&msg).unwrap();
                    let mut raw = (body.len() as u32).to_be_bytes().to_vec();
                    raw.extend_from_slice(&body);
                    // Deliberately split writes mid-header and mid-body to exercise half-read states
                    for chunk in raw.chunks(3) {
                        wr.write_all(chunk).await.unwrap();
                        tokio::task::yield_now().await;
                    }
                }
            });
            let mut count = 0u64;
            while count < 200 {
                let got: CursorOwnerState = read_framed_json(&mut rd, MAX_JSON_FRAME_BYTES).await.unwrap();
                assert_eq!(got.version.epoch, count);
                count += 1;
            }
            writer.await.unwrap();
        });

        let client_sock = TcpStream::connect(addr).await.unwrap();
        let (mut rd, mut wr) = client_sock.into_split();
        let (tx, mut rx) = mpsc::channel::<CursorOwnerState>(32);
        let _tx_guard = tx.clone();
        let mut writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                write_framed_json(&mut wr, &msg).await.unwrap();
            }
        });
        let feeder = tokio::spawn(async move {
            for seq in 0..200u64 {
                tx.send(CursorOwnerState {
                    active_node_id: format!("cli-node-{seq}"),
                    controller_node_id: None,
                    version: TopologyVersion {
                        epoch: seq,
                        author: "cli".into(),
                    },
                })
                .await
                .unwrap();
                if seq % 5 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        });

        let mut rx_count = 0u64;
        let read_loop = async {
            while rx_count < 200 {
                let got: CursorOwnerState = read_framed_json(&mut rd, MAX_JSON_FRAME_BYTES).await.unwrap();
                assert_eq!(got.version.epoch, rx_count);
                rx_count += 1;
            }
        };
        tokio::select! {
            _ = read_loop => {
                feeder.await.unwrap();
                drop(_tx_guard);
                let _ = writer.await;
            }
            _ = &mut writer => panic!("writer exited prematurely before read_loop finished"),
        }
        assert_eq!(rx_count, 200);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn writer_error_immediately_tears_down_stalled_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Peer accepts and keeps socket open without sending anything (simulating silent half-open stall)
        let _silent_peer = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut read_half, mut write_half) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);

        let mut writer = tokio::spawn(async move {
            while let Some(oversized) = rx.recv().await {
                if write_framed_json(&mut write_half, &oversized).await.is_err() {
                    let _ = write_half.shutdown().await;
                    break;
                }
            }
        });

        // Trigger deterministic writer failure (> 32 MiB frame guard) without needing OS socket drop
        tx.send(vec![b'x'; 33 * 1024 * 1024]).await.unwrap();

        let read_loop = async {
            let _: Result<CursorOwnerState, _> = read_framed_json(&mut read_half, MAX_JSON_FRAME_BYTES).await;
        };

        let completed_via_writer = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                _ = read_loop => false,
                _ = &mut writer => true,
            }
        })
        .await
        .expect("stalled reader must tear down promptly when writer fails");

        assert!(completed_via_writer);
    }

    fn test_net_iface(
        name: &str,
        ifindex: u32,
        is_wireless: bool,
        local: Ipv4Addr,
        mask: Ipv4Addr,
    ) -> ActiveNetIface {
        ActiveNetIface {
            name: name.to_string(),
            ifindex,
            is_wireless,
            carrier_up: true,
            ipv4_addrs: vec![(local, None)],
            ipv4_masks: vec![(local, mask)],
            ipv6_link_local: vec![],
        }
    }

    #[tokio::test]
    async fn h02_01_handshake_frame_limit_and_semaphore_gate() {
        // 32 MiB header must be rejected before any body allocation / read.
        let mut hostile = std::io::Cursor::new(0x0200_0000u32.to_be_bytes().to_vec());
        let err = read_framed_json::<serde_json::Value, _>(&mut hostile, HANDSHAKE_MAX_FRAME_BYTES)
            .await
            .unwrap_err();
        assert!(err.contains("invalid frame length"), "unexpected err: {err}");

        // Post-auth normal sessions retain large-frame capability (~6 KiB blob).
        let big = serde_json::json!({ "blob": "x".repeat(6000) });
        let body = serde_json::to_vec(&big).unwrap();
        assert!(body.len() > HANDSHAKE_MAX_FRAME_BYTES && body.len() < MAX_JSON_FRAME_BYTES);
        let mut raw = (body.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(&body);
        let mut rejected = std::io::Cursor::new(raw.clone());
        assert!(read_framed_json::<serde_json::Value, _>(&mut rejected, HANDSHAKE_MAX_FRAME_BYTES)
            .await
            .is_err());
        let mut accepted = std::io::Cursor::new(raw);
        let got: serde_json::Value =
            read_framed_json(&mut accepted, MAX_JSON_FRAME_BYTES).await.unwrap();
        assert_eq!(got, big);

        // Concurrent unauthenticated handshake gate caps in-flight permits.
        let limiter = HandshakeLimiter::new(4);
        let mut permits = Vec::new();
        for _ in 0..4 {
            permits.push(limiter.try_acquire().expect("permit within cap"));
        }
        assert!(limiter.try_acquire().is_none(), "fifth concurrent handshake rejected");
        permits.pop();
        assert!(limiter.try_acquire().is_some(), "permit released after handshake");
    }

    #[tokio::test]
    async fn h02_02_match_addr_to_iface_uses_real_mask_mapped_v6_and_fail_closed() {
        let mask30 = Ipv4Addr::new(255, 255, 255, 252);
        let mask24 = Ipv4Addr::new(255, 255, 255, 0);
        let wired = test_net_iface(
            "enp0s20u1",
            11,
            false,
            Ipv4Addr::new(10, 52, 0, 2),
            mask30,
        );
        let wifi = test_net_iface(
            "wlan0",
            22,
            true,
            Ipv4Addr::new(192, 168, 1, 5),
            mask24,
        );
        let ifaces = vec![wired, wifi];

        // Non-/24 actual /30 prefix: peer .1 matches, .4 and .52.x do not.
        assert_eq!(
            match_addr_to_iface(&"10.52.0.1:14243".parse().unwrap(), &ifaces),
            Some(("enp0s20u1".into(), false))
        );
        assert_eq!(
            match_addr_to_iface(&SocketAddr::from(([10, 52, 0, 4], 14243)), &ifaces),
            None
        );
        assert_eq!(
            match_addr_to_iface(&SocketAddr::from(([10, 52, 0, 250], 14243)), &ifaces),
            None
        );

        // Wireless interface still matched by its own mask (caller applies wifi_override).
        assert_eq!(
            match_addr_to_iface(&"192.168.1.100:14243".parse().unwrap(), &ifaces),
            Some(("wlan0".into(), true))
        );

        // IPv4-mapped IPv6 normalizes to the same IPv4 prefix match.
        assert_eq!(
            match_addr_to_iface(&"[::ffff:10.52.0.1]:14243".parse().unwrap(), &ifaces),
            Some(("enp0s20u1".into(), false))
        );
        assert_eq!(
            match_addr_to_iface(&"[::ffff:192.168.1.100]:14243".parse().unwrap(), &ifaces),
            Some(("wlan0".into(), true))
        );

        // Loopback / excluded virtual interfaces and unscoped global IPv6 fail closed.
        assert_eq!(
            match_addr_to_iface(&"127.0.0.1:14243".parse().unwrap(), &ifaces),
            None
        );
        assert_eq!(
            match_addr_to_iface(&"[::ffff:127.0.0.1]:14243".parse().unwrap(), &ifaces),
            None
        );
        assert!(is_excluded_virtual_iface("lo"));
        assert!(is_excluded_virtual_iface("wg0"));
        assert!(!is_excluded_virtual_iface("wg-tb520fu"));
        assert!(is_excluded_virtual_iface("tun0"));
        assert_eq!(
            match_addr_to_iface(&"[fe80::1]:14243".parse().unwrap(), &ifaces),
            None
        );
        let scoped = SocketAddr::V6(SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            14243,
            0,
            11,
        ));
        assert_eq!(
            match_addr_to_iface(&scoped, &ifaces),
            Some(("enp0s20u1".into(), false))
        );

        // Caller gate: wifi_override=false rejects wireless and unmatched peers;
        // wifi_override=true allows wireless/unmatched but marks unmatched as wireless.
        assert!(gate_peer_iface(&"192.168.1.100:14243".parse().unwrap(), &ifaces, false).is_err());
        assert!(gate_peer_iface(&"127.0.0.1:14243".parse().unwrap(), &ifaces, false).is_err());
        assert_eq!(
            gate_peer_iface(&"192.168.1.100:14243".parse().unwrap(), &ifaces, true).unwrap(),
            ("wlan0".into(), true)
        );
        assert_eq!(
            gate_peer_iface(&"127.0.0.1:14243".parse().unwrap(), &ifaces, true).unwrap(),
            (String::new(), true)
        );
        assert_eq!(
            gate_peer_iface(&"10.52.0.1:14243".parse().unwrap(), &ifaces, false).unwrap(),
            ("enp0s20u1".into(), false)
        );

        // `find_direct_wired_peer` never returns unknown/empty-ifname or wireless entries.
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (tx, _rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = broadcast::channel(4);
        let rt = Arc::new(MeshRuntime {
            local: NodeIdentity {
                node_id: "local".into(),
                short_id: 1,
                display_name: "local".into(),
            },
            psk_bytes: b"0123456789abcdef".to_vec(),
            crypto: Arc::new(ClusterCrypto::new(b"0123456789abcdef", "local")),
            udp_seq64: AtomicU64::new(1),
            udp_sock: Arc::new(udp),
            state: Arc::new(RwLock::new(MeshGraphState::default())),
            tcp_out_tx: tx.clone(),
            events_tx: ev_tx,
        });
        {
            let mut g = rt.state.write().unwrap();
            g.direct_peers.insert(
                "unknown".into(),
                DirectPeerConn {
                    peer: NodeIdentity {
                        node_id: "unknown".into(),
                        short_id: 2,
                        display_name: "unknown".into(),
                    },
                    tcp_tx: tx.clone(),
                    udp_addr: "127.0.0.1:14242".parse().unwrap(),
                    ifname: String::new(),
                    is_wireless: false,
                    rtt_us: 150,
                    last_seen: Instant::now(),
                },
            );
        }
        assert!(rt.find_direct_wired_peer(None).is_none());
        {
            let mut g = rt.state.write().unwrap();
            g.direct_peers.insert(
                "wired".into(),
                DirectPeerConn {
                    peer: NodeIdentity {
                        node_id: "wired".into(),
                        short_id: 3,
                        display_name: "wired".into(),
                    },
                    tcp_tx: tx,
                    udp_addr: "10.52.0.1:14242".parse().unwrap(),
                    ifname: "enp0s20u1".into(),
                    is_wireless: false,
                    rtt_us: 150,
                    last_seen: Instant::now(),
                },
            );
        }
        assert_eq!(
            rt.find_direct_wired_peer(None).map(|(p, _, i)| (p.node_id, i)),
            Some(("wired".into(), "enp0s20u1".into()))
        );
    }

    #[tokio::test]
    async fn h02_02_handle_peer_tcp_session_rejects_loopback_without_wifi_override() {
        let udp = UdpSocket::bind("[::]:0").await.unwrap();
        let local = NodeIdentity {
            node_id: "srv".into(),
            short_id: 1,
            display_name: "srv".into(),
        };
        let (tcp_tx, _tcp_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = broadcast::channel(16);
        let rt = Arc::new(MeshRuntime {
            local: local.clone(),
            psk_bytes: b"0123456789abcdef".to_vec(),
            crypto: Arc::new(ClusterCrypto::new(b"0123456789abcdef", "srv")),
            udp_seq64: AtomicU64::new(1),
            udp_sock: Arc::new(udp),
            state: Arc::new(RwLock::new(MeshGraphState {
                wifi_override: false,
                ..Default::default()
            })),
            tcp_out_tx: tcp_tx,
            events_tx: ev_tx,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_rt = rt.clone();
        let server_task = tokio::spawn(async move {
            let (stream, raw_peer) = listener.accept().await.unwrap();
            handle_peer_tcp_session(srv_rt, stream, raw_peer, "0123456789abcdef".into(), false, None).await;
        });
        let client_local = NodeIdentity {
            node_id: "peer-loop".into(),
            short_id: 2,
            display_name: "peer".into(),
        };
        let cli_crypto = ClusterCrypto::new(b"0123456789abcdef", "peer-loop");
        let client = TcpStream::connect(addr).await.unwrap();
        let _hs = tokio::time::timeout(
            Duration::from_secs(2),
            perform_tcp_handshake(client, &cli_crypto, true, &client_local, 14242),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            rt.state.read().unwrap().direct_peers.is_empty(),
            "excluded loopback peer must fail closed when wifi_override=false"
        );
    }

    #[tokio::test]
    async fn h02_03_split_magic_peek_and_preauth_blocks_unauthenticated_t5dp() {
        // Split "T5" + "DP" must still classify as full T5DP magic.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(b"T5").await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            c.write_all(b"DP").await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        });
        let (server_stream, _) = listener.accept().await.unwrap();
        assert_eq!(
            peek_stream_magic(&server_stream, Duration::from_millis(800)).await,
            StreamPrefix::Full(T5DP_STREAM_MAGIC)
        );
        client.await.unwrap();

        // Incomplete prefix ("T5" then FIN) must be Partial, never fall through to JSON.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let client2 = tokio::spawn(async move {
            let mut c = TcpStream::connect(addr2).await.unwrap();
            c.write_all(b"T5").await.unwrap();
            c.shutdown().await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        });
        let (server_stream2, _) = listener2.accept().await.unwrap();
        assert_eq!(
            peek_stream_magic(&server_stream2, Duration::from_millis(250)).await,
            StreamPrefix::Partial
        );
        client2.await.unwrap();

        // Synthetic wired loopback iface so fail-closed interface gate allows the test peer.
        let ifaces = vec![test_net_iface(
            "enp0s20u1",
            11,
            false,
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(255, 0, 0, 0),
        )];
        let psk = "correct-shared-psk".to_string();

        // Attacker sends ONLY `b"T5DP"` (no PSK handshake): helper must fail and never
        // yield an authenticated stream that could trigger ForceRelease/stop().
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let attacker = std::thread::spawn(move || {
            let mut c = std::net::TcpStream::connect(addr3).unwrap();
            std::io::Write::write_all(&mut c, b"T5DP").unwrap();
            let _ = c.shutdown(std::net::Shutdown::Write);
            let _ = c.set_read_timeout(Some(Duration::from_millis(500)));
            let mut buf = [0u8; 64];
            let _ = std::io::Read::read(&mut c, &mut buf);
        });
        let (accepted, peer_addr) = listener3.accept().await.unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            preauthenticate_t5dp_stream(
                accepted,
                psk.clone(),
                normalize_peer_addr(peer_addr, peer_addr.port()),
                &ifaces,
                false,
            ),
        )
        .await
        .expect("preauth must finish promptly on 4-byte magic");
        assert!(res.is_err(), "unauthenticated T5DP stream must be rejected");
        attacker.join().unwrap();

        // Valid PSK handshake succeeds through the same preauth entry point.
        let listener4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr4 = listener4.local_addr().unwrap();
        let good_psk = psk.clone();
        let good_client = std::thread::spawn(move || {
            let c = std::net::TcpStream::connect(addr4).unwrap();
            let res = crate::ext_display::client_handshake(c, good_psk.as_bytes());
            if let Ok((_, wr)) = res.as_ref() {
                let _ = wr.shutdown(std::net::Shutdown::Both);
            }
            res.map(|_| ())
        });
        let (accepted4, peer_addr4) = listener4.accept().await.unwrap();
        let (std_stream, geom) = preauthenticate_t5dp_stream(
            accepted4,
            psk.clone(),
            normalize_peer_addr(peer_addr4, peer_addr4.port()),
            &ifaces,
            false,
        )
        .await
        .expect("valid PSK handshake accepted");
        assert!(geom.0 > 0 && geom.1 > 0 && geom.2 > 0);
        drop(std_stream);
        good_client.join().unwrap().unwrap();

        // Fail-closed: unmatched loopback (absent from ifaces) rejected even with good PSK.
        let listener5 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr5 = listener5.local_addr().unwrap();
        let dummy_client = std::thread::spawn(move || {
            let _ = std::net::TcpStream::connect(addr5);
            std::thread::sleep(Duration::from_millis(100));
        });
        let (accepted5, peer_addr5) = listener5.accept().await.unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(1),
            preauthenticate_t5dp_stream(
                accepted5,
                psk,
                normalize_peer_addr(peer_addr5, peer_addr5.port()),
                &[],
                false,
            ),
        )
        .await
        .expect("iface mismatch fast reject");
        assert!(res.is_err());
        dummy_client.join().unwrap();
    }

    #[test]
    fn h02_10_record_probe_overflow_is_range_filtered() {
        let mut f = ClockSyncFilter::default();
        // Impossible timestamps yield offset=u64::MAX which exceeds i64::MAX; rejected.
        f.record_probe(0, u64::MAX, u64::MAX, 0);
        assert_eq!(f.samples.len(), 0);
        assert_eq!(f.offset_ns, 0);
        assert_eq!(f.min_rtt_ns, 0);

        // EMA error arithmetic must not overflow when offset_ns == i64::MAX.
        f.record_probe(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert_eq!(f.offset_ns, 0);
        f.offset_ns = i64::MAX;
        f.record_probe(1_000_000, 1_000_002_000, 1_000_002_000, 1_001_000_000);
        assert_eq!(f.offset_ns, 0);

        // Normal sub-millisecond sample still converges as before.
        let mut ok = ClockSyncFilter::default();
        ok.record_probe(1_000_000, 6_080_000, 6_100_000, 1_180_000);
        assert_eq!(ok.min_rtt_ns, 160_000);
        assert_eq!(ok.offset_ns, 5_000_000);
    }
}
