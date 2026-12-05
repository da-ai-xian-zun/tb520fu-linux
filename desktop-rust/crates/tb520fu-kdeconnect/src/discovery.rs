// SPDX-License-Identifier: MIT
use crate::packet::{IdentityInfo, NetworkPacket, MAX_IDENTITY_LINE_BYTES};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use tokio::net::UdpSocket;

pub const DEFAULT_UDP_PORT: u16 = 1716;
pub const TCP_PORT_RANGE: RangeInclusive<u16> = 1716..=1764;
pub const PAYLOAD_PORT_RANGE: RangeInclusive<u16> = 1739..=1764;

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
        self.send_identity_to(identity, SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port)).await
    }

    pub async fn recv_announcement(&self) -> io::Result<DiscoveryAnnouncement> {
        let mut buf = vec![0u8; MAX_IDENTITY_LINE_BYTES + 1];
        loop {
            let (n, src) = self.sock.recv_from(&mut buf).await?;
            if n == 0 || n > MAX_IDENTITY_LINE_BYTES {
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
