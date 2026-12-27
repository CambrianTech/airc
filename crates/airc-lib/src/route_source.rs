//! The IPv4 address this host's traffic leaves from: the one owner.
//!
//! A UDP socket "connected" to a public address makes the OS pick the route and the source
//! address for it; no packet is sent. That source address is the interface a peer elsewhere
//! can reach (through the router), and the one a router can forward a port to. It is read
//! fresh on every call, so a node that changes networks (a hotel, then a factory) answers
//! with its current address.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// Any public address works: only the route lookup matters, and nothing is sent to it.
const ROUTE_PROBE: (Ipv4Addr, u16) = (Ipv4Addr::new(8, 8, 8, 8), 80);

/// The IPv4 source address of this host's default route, or `None` with no route (offline).
pub fn route_source_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(ROUTE_PROBE).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        IpAddr::V4(_) | IpAddr::V6(_) => None,
    }
}
