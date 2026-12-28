// SPDX-License-Identifier: MIT
use crate::packet::{IdentityInfo, NetworkPacket, MAX_IDENTITY_LINE_BYTES};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use tokio::net::UdpSocket;

pub const DEFAULT_UDP_PORT: u16 = 1716;
pub const TCP_PORT_RANGE: RangeInclusive<u16> = 1716..=1764;
pub const PAYLOAD_PORT_RANGE: RangeInclusive<u16> = 1739..=1764;

/// True iff `ip` belongs to loopback, RFC1918 private LAN, link-local, or CGNAT/WireGuard (`100.64.0.0/10`),
/// blocking public WAN discovery/connection spoofing.
pub fn is_authorized_local_peer_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_authorized_local_peer_ip(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || ((v6.segments()[0] & 0xfe00) == 0xfc00)
                || ((v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// Enumerate directed IPv4 broadcast addresses of active non-container local interfaces.
pub fn active_directed_broadcast_addrs() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 || addrs.is_null() {
        return out;
    }
    let mut cur = addrs;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_int;
        if (flags & libc::IFF_UP) == 0
            || (flags & libc::IFF_LOOPBACK) != 0
            || (flags & libc::IFF_BROADCAST) == 0
            || ifa.ifa_addr.is_null()
            || ifa.ifa_ifu.is_null()
        {
            continue;
        }
        let name = if ifa.ifa_name.is_null() {
            ""
        } else {
            unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_str()
                .unwrap_or("")
        };
        if name.starts_with("waydroid")
            || name.starts_with("docker")
            || name.starts_with("virbr")
            || name.starts_with("veth")
        {
            continue;
        }
        let fam = unsafe { (*ifa.ifa_addr).sa_family } as i32;
        if fam == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_ifu as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !ip.is_unspecified() && !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    unsafe {
        libc::freeifaddrs(addrs);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAnnouncement {
    pub peer_addr: SocketAddr,
    pub identity: IdentityInfo,
}

pub struct DiscoverySocket {
    sock: UdpSocket,
    local_device_id: String,
}

impl DiscoverySocket {
    pub async fn bind(bind_addr: SocketAddr, local_device_id: impl Into<String>) -> io::Result<Self> {
        let sock = UdpSocket::bind(bind_addr).await?;
        let _ = sock.set_broadcast(true);
        Ok(Self { sock, local_device_id: local_device_id.into() })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.sock.local_addr()
    }

    pub async fn send_identity_to(&self, identity: &IdentityInfo, target: SocketAddr) -> io::Result<()> {
        let bytes = identity.to_packet().to_wire_line()?;
        self.sock.send_to(&bytes, target).await?;
        Ok(())
    }

    pub async fn broadcast_identity(&self, identity: &IdentityInfo, port: u16) -> io::Result<()> {
        let targets = active_directed_broadcast_addrs();
        if targets.is_empty() {
            return self.send_identity_to(identity, SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port)).await;
        }
        let mut any_ok = false;
        let mut last_err = None;
        for bcast in targets {
            match self.send_identity_to(identity, SocketAddr::new(IpAddr::V4(bcast), port)).await {
                Ok(()) => any_ok = true,
                Err(e) => last_err = Some(e),
            }
        }
        if any_ok {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| io::Error::other("no broadcast target")))
        }
    }

    pub async fn recv_announcement(&self) -> io::Result<DiscoveryAnnouncement> {
        let mut buf = vec![0u8; MAX_IDENTITY_LINE_BYTES + 1];
        loop {
            let (n, src) = self.sock.recv_from(&mut buf).await?;
            if n == 0 || n > MAX_IDENTITY_LINE_BYTES || !is_authorized_local_peer_ip(src.ip()) {
                continue;
            }
            let Ok(pkt) = NetworkPacket::from_wire_line(&buf[..n]) else { continue };
            let Ok(id) = IdentityInfo::from_packet(&pkt) else { continue };
            if id.device_id == self.local_device_id {
                continue;
            }
            let Some(tcp_port) = id.tcp_port.filter(|&p| p > 0) else { continue };
            let ip = match src.ip() {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
                other => other,
            };
            return Ok(DiscoveryAnnouncement { peer_addr: SocketAddr::new(ip, tcp_port), identity: id });
        }
    }
}
