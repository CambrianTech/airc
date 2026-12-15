//! The WebRTC rung of the dial ladder: a peer no LAN session reaches is offered a
//! hole-punched DataChannel, its setup messages carried by the account registry.
//!
//! Exactly one side of a pair offers: the lower [`PeerId`]. The higher side only
//! answers (`Airc::accept_webrtc_offers`), so two nodes that discover each other
//! in the same refresh never open two channels. A handshake runs for seconds to
//! minutes (the registry round trip), so it is a spawned task, at most one per
//! peer, never awaited by the refresh pass. Its failures go through the same
//! [`super::dial_quarantine::DialQuarantine`] as every other dial, so an
//! unpunchable pair backs off instead of re-offering every tick.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use airc_core::PeerId;

use super::dial_quarantine::DialGate;
use super::discovery::PeerDialSkip;
use super::invite::RouteEndpoint;
use crate::Airc;

/// The quarantine key's address for a WebRTC route. The quarantine is keyed by
/// `(peer, SocketAddr)` and a DataChannel has no socket address; the unspecified
/// address names "the WebRTC route to this peer" (no LAN endpoint can be it).
const WEBRTC_ROUTE_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// What the endpoint of a skipped WebRTC dial reads as on the discovery snapshot.
const WEBRTC_REGISTRY_URL: &str = "account-registry";

/// An enrolled, fresh peer the refresh may offer a DataChannel to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WebRtcCandidate {
    pub peer_id: PeerId,
    /// Freshest endpoint-advertisement stamp seen for the peer: a newer one lifts
    /// a dead verdict, the same revival signal every endpoint has.
    pub advert_stamp_ms: u64,
}

impl Airc {
    /// Offer a DataChannel to each candidate this node initiates for and that no
    /// LAN session or open channel reaches. Call AFTER the LAN dial pass, so a
    /// same-LAN peer that just connected is not also punched. Returns the
    /// quarantine skips, for the snapshot.
    pub(crate) async fn dial_webrtc_candidates(
        &self,
        candidates: Vec<WebRtcCandidate>,
        now_ms: u64,
    ) -> Vec<PeerDialSkip> {
        let mut skips = Vec::new();
        for candidate in candidates {
            let peer = candidate.peer_id;
            // The lower id offers; the higher one answers.
            if self.inner.identity.peer_id.as_uuid() > peer.as_uuid() {
                continue;
            }
            // Only a peer that declared it answers registry-carried offers can be offered one: an
            // older airc never reads it, and the unanswered offer holds the registry loop at its
            // fast cadence for the whole answer deadline.
            if !self.inner.gist_signals.answers_registry_offers(peer) {
                continue;
            }
            if self.has_webrtc_channel(peer).await || self.lan_session_live(peer).await {
                continue;
            }
            match self.dial_quarantine_gate(
                peer,
                WEBRTC_ROUTE_ADDR,
                now_ms,
                candidate.advert_stamp_ms,
                // Proof of life is not passed: a peer that is alive but cannot be
                // punched (symmetric NAT) must not be revived by every beacon.
                0,
            ) {
                DialGate::Dial => {}
                DialGate::Backoff { remaining_ms } => {
                    skips.push(webrtc_skip(peer, remaining_ms, false));
                    continue;
                }
                DialGate::Dead { .. } => {
                    skips.push(webrtc_skip(peer, 0, true));
                    continue;
                }
            }
            if !self.inner.gist_signals.begin_handshake(peer) {
                continue;
            }
            let airc = self.clone();
            tokio::spawn(async move {
                let result = airc.open_webrtc_to(peer).await;
                airc.inner.gist_signals.end_handshake(peer);
                match result {
                    Ok(()) => airc.dial_quarantine_record_success(peer, WEBRTC_ROUTE_ADDR),
                    Err(error) => {
                        let failed_at = crate::time::now_ms().unwrap_or(now_ms);
                        airc.dial_quarantine_record_failure(
                            peer,
                            WEBRTC_ROUTE_ADDR,
                            failed_at,
                            candidate.advert_stamp_ms,
                        );
                        airc.diag_sink().emit(
                            airc_diagnostics::DiagnosticEvent::warn(
                                airc_diagnostics::DiagnosticComponent::WebRtc,
                                airc_diagnostics::DiagnosticCode::PeerDialFailed,
                                "WebRTC dial through the account registry failed",
                            )
                            .with_field("peer", peer)
                            .with_field("error", error),
                        );
                    }
                }
            });
        }
        skips
    }
}

fn webrtc_skip(peer_id: PeerId, remaining_ms: u64, dead: bool) -> PeerDialSkip {
    PeerDialSkip {
        peer_id,
        endpoint: RouteEndpoint::WebRtcSignaling {
            url: WEBRTC_REGISTRY_URL.to_string(),
        },
        remaining_ms,
        dead,
    }
}
