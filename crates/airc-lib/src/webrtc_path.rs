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

use std::sync::{Arc, OnceLock, Weak};

use airc_core::PeerId;
use airc_diagnostics::{DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSeverity};
use webrtc::peer_connection::{PeerConnection, RTCPeerConnectionState};

use crate::Airc;

/// A handler's reference to the connection it serves, set once the connection is built.
pub(crate) type OwnConnection = Arc<OnceLock<Weak<dyn PeerConnection>>>;

/// What a connection-state change means for a registered path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathChange {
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
            RTCPeerConnectionState::Disconnected => Self::Wobbled,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => Self::Lost,
            RTCPeerConnectionState::Unspecified
            | RTCPeerConnectionState::New
            | RTCPeerConnectionState::Connecting
            | RTCPeerConnectionState::Connected => Self::Unchanged,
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
                    let closed = connection.close().await;
                    let mut event = DiagnosticEvent::warn(
                        DiagnosticComponent::WebRtc,
                        DiagnosticCode::WebRtcConnectionLost,
                        "a connected webrtc path ended; its channel is removed so the pair can offer again",
                    )
                    .with_field("peer", peer)
                    .with_field("state", format!("{state:?}"));
                    if let Err(error) = closed {
                        event = event.with_field("close_error", error);
                    }
                    self.diag_sink().emit(event);
                }
            }
        }
    }

    /// Remove `peer`'s channel, connection and subscriber when its registered connection is
    /// `connection`; whether anything was removed.
    async fn remove_webrtc_path(&self, peer: PeerId, connection: &Arc<dyn PeerConnection>) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_or_closed_removes_a_path() {
        // what this catches: removing a path that may still recover (Disconnected), or keeping a
        // dead one registered (Failed/Closed), which blocks every re-offer as a duplicate.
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
            PathChange::Unchanged
        );
    }
}
