//! A connected WebRTC path that dies is removed, so the pair can offer again.
//!
//! ## Why this exists
//!
//! A datachannel adapter is closed only by its channel's own close event, and a connection whose
//! ICE path dies does not reliably fire one. Measured 2026-12-16: the hotel-to-home datachannel
//! (opened 00:55Z) stopped carrying frames about 01:01Z, yet both ends still counted it as a live
//! datachannel. Because the dead channel stayed registered, the answering side treated every new
//! offer as a duplicate and ignored it, and each re-dial ended in "answer timeout".
//!
//! The connection's own state is the signal. When it reaches Failed or Closed, the channel,
//! connection and subscriber registered for that peer are removed and the connection is closed;
//! the next offer then finds no channel and is answered. Disconnected may recover (ICE reports
//! Failed if it does not), so it is published and nothing is removed.
//!
//! ## Identity
//!
//! A late state event from an old connection must never remove its replacement. The handler holds
//! a weak reference to its own connection, and removal happens only while the registered
//! connection for the peer is that same connection.
//!
//! ## Opened
//!
//! A path that reaches Connected publishes the candidate pair ICE selected (each side's type and
//! address), so a node's log says which route carried the connection: a host pair on one LAN, a
//! router-mapped port, a reflexive address or a relay. Measured 2026-12-16: the factory-to-home
//! datachannel came up at 15:52Z and its only trace was transport health.

use std::sync::{Arc, OnceLock, Weak};
use std::time::Instant;

use airc_core::PeerId;
use airc_diagnostics::{DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSeverity};
use rtc::statistics::report::{RTCStatsReport, RTCStatsReportEntry};
use rtc::statistics::StatsSelector;
use webrtc::peer_connection::{PeerConnection, RTCPeerConnectionState};

use crate::Airc;

/// A handler's reference to the connection it serves, set once the connection is built.
pub(crate) type OwnConnection = Arc<OnceLock<Weak<dyn PeerConnection>>>;

/// What a connection-state change means for a registered path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathChange {
    /// ICE connected the pair; publish the route it chose.
    Opened,
    /// The path may recover; publish it, change nothing.
    Wobbled,
    /// The path is gone; remove it so the pair can offer again.
    Lost,
    /// Nothing to act on.
    Unchanged,
}

impl PathChange {
    fn of(state: RTCPeerConnectionState) -> Self {
        match state {
            RTCPeerConnectionState::Connected => Self::Opened,
            RTCPeerConnectionState::Disconnected => Self::Wobbled,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => Self::Lost,
            RTCPeerConnectionState::Unspecified
            | RTCPeerConnectionState::New
            | RTCPeerConnectionState::Connecting => Self::Unchanged,
        }
    }
}

impl Airc {
    /// Act on a connection-state change of `own`, the connection serving `peer`.
    pub(crate) async fn observe_webrtc_path(
        &self,
        peer: PeerId,
        own: &OwnConnection,
        state: RTCPeerConnectionState,
    ) {
        match PathChange::of(state) {
            PathChange::Unchanged => {}
            PathChange::Opened => {
                let Some(connection) = own.get().and_then(Weak::upgrade) else {
                    return;
                };
                let report = connection
                    .get_stats(Instant::now(), StatsSelector::None)
                    .await;
                let route = SelectedRoute::of(&report);
                self.diag_sink().emit(
                    DiagnosticEvent::new(
                        DiagnosticSeverity::Info,
                        DiagnosticComponent::WebRtc,
                        DiagnosticCode::WebRtcConnectionOpened,
                        "webrtc connection opened on the candidate pair ICE selected",
                    )
                    .with_field("peer", peer)
                    .with_field("local", route.local)
                    .with_field("remote", route.remote),
                );
            }
            PathChange::Wobbled => self.diag_sink().emit(
                DiagnosticEvent::new(
                    DiagnosticSeverity::Info,
                    DiagnosticComponent::WebRtc,
                    DiagnosticCode::WebRtcConnectionDisconnected,
                    "webrtc connection disconnected; ICE reports failed if it does not recover",
                )
                .with_field("peer", peer),
            ),
            PathChange::Lost => {
                let Some(connection) = own.get().and_then(Weak::upgrade) else {
                    return;
                };
                if self.remove_webrtc_path(peer, &connection).await {
                    // Removed from the tables, it ends when this last reference drops. Never `close()`
                    // here: this runs on the connection's own event loop, which close waits for.
                    let event = DiagnosticEvent::warn(
                        DiagnosticComponent::WebRtc,
                        DiagnosticCode::WebRtcConnectionLost,
                        "a connected webrtc path ended; its channel is removed so the pair can offer again",
                    )
                    .with_field("peer", peer)
                    .with_field("state", format!("{state:?}"));
                    self.diag_sink().emit(event);
                }
            }
        }
    }

    /// Remove `peer`'s channel, connection and subscriber when its registered connection is
    /// `connection`; whether anything was removed.
    pub(crate) async fn remove_webrtc_path(
        &self,
        peer: PeerId,
        connection: &Arc<dyn PeerConnection>,
    ) -> bool {
        let removed = {
            let mut channels = self.inner.webrtc_channels.lock().await;
            let mut connections = self.inner.webrtc_peer_connections.lock().await;
            let registered = connections
                .get(&peer)
                .is_some_and(|held| Arc::ptr_eq(held, connection));
            if registered {
                channels.remove(&peer);
                connections.remove(&peer);
            }
            registered
        };
        if removed {
            self.inner.webrtc_subscribers.lock().await.remove(&peer);
        }
        removed
    }
}

/// The candidate pair a connected transport selected, one side each as `type address:port`.
#[derive(Debug, PartialEq, Eq)]
struct SelectedRoute {
    local: String,
    remote: String,
}

impl SelectedRoute {
    /// Read the selected pair from a stats report. The engine (rtc 0.20.5,
    /// `handler/ice.rs`) records the pair's candidate ids raw, but registers each candidate under
    /// `RTCLocalIceCandidate_<id>` / `RTCRemoteIceCandidate_<id>` (`peer_connection/internal.rs`),
    /// so a side is looked up by that registered id. A side the report does not carry reads
    /// `unreported`, so the event still names the half the engine left out.
    fn of(report: &RTCStatsReport) -> Self {
        let pair = report
            .transport()
            .and_then(|transport| report.get(&transport.selected_candidate_pair_id))
            .and_then(|entry| {
                if let RTCStatsReportEntry::IceCandidatePair(pair) = entry {
                    Some(pair)
                } else {
                    None
                }
            });
        let Some(pair) = pair else {
            return Self {
                local: "unreported (no selected pair)".to_string(),
                remote: "unreported (no selected pair)".to_string(),
            };
        };
        Self {
            local: side(
                report,
                &format!("RTCLocalIceCandidate_{}", pair.local_candidate_id),
            ),
            remote: side(
                report,
                &format!("RTCRemoteIceCandidate_{}", pair.remote_candidate_id),
            ),
        }
    }
}

/// One side of a selected pair as `type address:port`, from the candidate registered under `id`.
fn side(report: &RTCStatsReport, id: &str) -> String {
    match report.get(id) {
        Some(
            RTCStatsReportEntry::LocalCandidate(candidate)
            | RTCStatsReportEntry::RemoteCandidate(candidate),
        ) => match &candidate.address {
            Some(address) => format!("{} {address}:{}", candidate.candidate_type, candidate.port),
            None => format!(
                "{} (address withheld):{}",
                candidate.candidate_type, candidate.port
            ),
        },
        _ => format!("unreported ({id})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_connection_state_maps_to_its_path_change() {
        // what this catches: removing a path that may still recover (Disconnected), keeping a
        // dead one registered (Failed/Closed), which blocks every re-offer as a duplicate, or a
        // connection that opens without publishing the route it chose (Connected).
        assert_eq!(
            PathChange::of(RTCPeerConnectionState::Failed),
            PathChange::Lost
        );
        assert_eq!(
            PathChange::of(RTCPeerConnectionState::Closed),
            PathChange::Lost
        );
        assert_eq!(
            PathChange::of(RTCPeerConnectionState::Disconnected),
            PathChange::Wobbled
        );
        assert_eq!(
            PathChange::of(RTCPeerConnectionState::Connected),
            PathChange::Opened
        );
    }
}
