//! A node opens a port on its own router, so a peer on any network can reach it.
//!
//! ## Why this exists
//!
//! Hole punching needs both NATs to cooperate. A hotel or coffee-shop network often maps every
//! destination to a different public port (a symmetric NAT), and a home router admits a packet
//! only from an address and port it already sent to. Neither side can learn the port the other
//! needs, so the pair never connects (measured 2026-12-15: every attempt between a symmetric
//! venue network and a Google Fiber home ended "ICE failed, no candidate pair connected").
//!
//! A home router will usually forward a port when a program on its LAN asks over UPnP IGD. The
//! node asks for the port its connection already bound and announces the router's public address
//! for it as one more candidate. The peer behind the strict network then reaches the home node
//! directly: nobody configures anything, and no relay or paid service is involved.
//!
//! ## Lifetime
//!
//! The lease lasts as long as the candidate it is announced in can be used:
//! [`GIST_SIGNAL_TTL`], after which no peer will connect to it. An established connection keeps
//! its flow in the router's connection tracking, which is separate from the forwarding rule, so
//! the rule may lapse once the pair is connected. Nothing renews, removes or times it.
//!
//! ## What refuses it
//!
//! A network whose router does not answer (hotel and office networks usually do not), a router
//! that refuses the mapping, and a router whose own public address is not public (a second NAT in
//! front of it). Each is a typed [`RouterPortRefusal`], published as a `router_port_refused`
//! diagnostic with its reason; the connection proceeds with the candidates it already has.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSeverity, DiagnosticSink,
};

use igd_next::aio::tokio::search_gateway;
use igd_next::{AddAnyPortError, PortMappingProtocol, SearchError, SearchOptions};
use tokio::sync::mpsc;
use webrtc::peer_connection::{
    RTCIceCandidate, RTCIceCandidateInit, RTCIceCandidateType, RTCIceProtocol,
};

use crate::webrtc_gist_signal::GIST_SIGNAL_TTL;

/// The mapping's lease, in seconds: the lifetime of the signal that announces it.
const LEASE_SECONDS: u32 = GIST_SIGNAL_TTL.as_secs() as u32;

/// The name the router shows beside the mapping.
const MAPPING_DESCRIPTION: &str = "airc";

/// RFC 8445 §5.1.2.2 recommended type preference for a server-reflexive candidate, which is
/// what a router-mapped address is to the peer: our public address, related to a host one.
const SERVER_REFLEXIVE_TYPE_PREFERENCE: u32 = 100;

/// Why no router port was opened for a candidate.
#[derive(Debug)]
pub(crate) enum RouterPortRefusal {
    /// No UPnP gateway answered on this network.
    NoGateway(SearchError),
    /// The gateway refused to map the port.
    Refused(AddAnyPortError),
    /// The gateway's own external address is not public: another NAT sits in front of it.
    ExternalAddressNotPublic(IpAddr),
}

impl std::fmt::Display for RouterPortRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGateway(error) => write!(f, "no UPnP gateway answered: {error}"),
            Self::Refused(error) => write!(f, "the gateway refused the mapping: {error}"),
            Self::ExternalAddressNotPublic(ip) => {
                write!(f, "the gateway's external address {ip} is not public")
            }
        }
    }
}

/// The private LAN address of a gathered host candidate a router can forward to. Loopback,
/// link-local, public and IPv6 addresses are not forwarded: a router maps only its own LAN.
pub(crate) fn forwardable(candidate: &RTCIceCandidate) -> Option<SocketAddr> {
    let host = matches!(candidate.typ, RTCIceCandidateType::Host);
    let udp = matches!(candidate.protocol, RTCIceProtocol::Udp);
    if !host || !udp || candidate.port == 0 {
        return None;
    }
    let ip: Ipv4Addr = candidate.address.parse().ok()?;
    ip.is_private()
        .then_some(SocketAddr::new(IpAddr::V4(ip), candidate.port))
}

/// Ask this network's router to forward a public port to `local`; the public address on success.
pub(crate) async fn open(local: SocketAddr) -> Result<SocketAddr, RouterPortRefusal> {
    let gateway = search_gateway(SearchOptions::default())
        .await
        .map_err(RouterPortRefusal::NoGateway)?;
    let external = gateway
        .get_any_address(
            PortMappingProtocol::UDP,
            local,
            LEASE_SECONDS,
            MAPPING_DESCRIPTION,
        )
        .await
        .map_err(RouterPortRefusal::Refused)?;
    if is_public(external.ip()) {
        Ok(external)
    } else {
        Err(RouterPortRefusal::ExternalAddressNotPublic(external.ip()))
    }
}

/// The candidate that announces `external` for the host candidate it forwards to.
pub(crate) fn mapped_candidate(host: &RTCIceCandidate, external: SocketAddr) -> RTCIceCandidate {
    let local_preference = (host.priority >> 8) & 0xFFFF;
    let component_term = 256 - u32::from(host.component.min(256));
    RTCIceCandidate {
        id: String::new(),
        foundation: format!("{}upnp", host.foundation),
        priority: (SERVER_REFLEXIVE_TYPE_PREFERENCE << 24)
            | (local_preference << 8)
            | component_term,
        address: external.ip().to_string(),
        protocol: host.protocol,
        port: external.port(),
        typ: RTCIceCandidateType::Srflx,
        component: host.component,
        related_address: host.address.clone(),
        related_port: host.port,
        tcp_type: host.tcp_type,
        relay_protocol: host.relay_protocol,
        url: None,
    }
}

/// Open a router port for `host` if it is forwardable, and hand the mapped candidate to the
/// handshake when the router answers. The handshake forwards it like any late candidate. Every
/// outcome is one diagnostic event (`router_port_opened` / `router_port_refused`), so a node's
/// daemon log says whether its router took part in a connection.
pub(crate) fn announce(
    host: &RTCIceCandidate,
    tx: &mpsc::UnboundedSender<RTCIceCandidateInit>,
    diag: Arc<dyn DiagnosticSink>,
) {
    let Some(local) = forwardable(host) else {
        return;
    };
    let host = host.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let refusal = match open(local).await {
            Ok(external) => match mapped_candidate(&host, external).to_json() {
                Ok(init) => {
                    diag.emit(
                        DiagnosticEvent::new(
                            DiagnosticSeverity::Info,
                            DiagnosticComponent::WebRtc,
                            DiagnosticCode::RouterPortOpened,
                            "router forwarded a public port to a webrtc host candidate",
                        )
                        .with_field("local", local)
                        .with_field("external", external),
                    );
                    // The receiver is gone only once the handshake has ended.
                    let _ = tx.send(init);
                    return;
                }
                Err(error) => format!("mapped candidate not encodable: {error}"),
            },
            Err(refusal) => refusal.to_string(),
        };
        diag.emit(
            DiagnosticEvent::new(
                DiagnosticSeverity::Info,
                DiagnosticComponent::WebRtc,
                DiagnosticCode::RouterPortRefused,
                "no router port for a webrtc host candidate",
            )
            .with_field("local", local)
            .with_field("reason", refusal),
        );
    });
}

/// Whether a peer anywhere can address `ip`.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let shared = a == 100 && (b & 0xC0) == 64; // RFC 6598 carrier-grade NAT
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || shared)
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(address: &str, port: u16) -> RTCIceCandidate {
        RTCIceCandidate {
            foundation: "1".into(),
            priority: (126 << 24) | (65535 << 8) | 255,
            address: address.into(),
            protocol: RTCIceProtocol::Udp,
            port,
            typ: RTCIceCandidateType::Host,
            component: 1,
            ..RTCIceCandidate::default()
        }
    }

    #[test]
    fn only_a_private_udp_host_candidate_is_forwarded() {
        // what this catches: asking a router to forward an address it cannot reach (loopback in
        // the hermetic tests, a public or link-local one), or a reflexive candidate that already
        // is the router's address.
        assert_eq!(
            forwardable(&host("192.168.1.20", 5000)),
            Some("192.168.1.20:5000".parse().unwrap())
        );
        assert_eq!(forwardable(&host("127.0.0.1", 5000)), None);
        assert_eq!(forwardable(&host("169.254.3.4", 5000)), None);
        assert_eq!(forwardable(&host("8.8.8.8", 5000)), None);
        assert_eq!(forwardable(&host("fe80::1", 5000)), None);
        let mut reflexive = host("192.168.1.20", 5000);
        reflexive.typ = RTCIceCandidateType::Srflx;
        assert_eq!(forwardable(&reflexive), None);
    }

    #[test]
    fn the_mapped_candidate_encodes_as_reflexive_of_its_host() {
        // what this catches: a mapped candidate the peer cannot parse, or one that outranks the
        // host candidate (a LAN pair must still prefer the direct path).
        let host = host("192.168.1.20", 5000);
        let mapped = mapped_candidate(&host, "136.37.173.32:41000".parse().unwrap());
        assert!(mapped.priority < host.priority);
        let init = mapped.to_json().unwrap();
        assert!(
            init.candidate.contains("136.37.173.32 41000 typ srflx"),
            "{}",
            init.candidate
        );
        assert!(
            init.candidate.contains("raddr 192.168.1.20 rport 5000"),
            "{}",
            init.candidate
        );
    }

    #[test]
    fn a_router_behind_another_nat_is_not_public() {
        // what this catches: announcing a double-NAT router's private or carrier-grade address,
        // which no peer can reach.
        assert!(is_public("136.37.173.32".parse().unwrap()));
        assert!(!is_public("10.0.0.1".parse().unwrap()));
        assert!(!is_public("100.64.1.1".parse().unwrap()));
        assert!(!is_public("192.168.0.1".parse().unwrap()));
    }
}
