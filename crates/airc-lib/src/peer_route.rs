//! The live route to one peer, whichever transport holds it: a LAN session when the peer shares a network
//! with this node, else the hole-punched WebRTC datachannel opened through gist rendezvous
//! (INVITE-ROUTING-ARCHITECTURE, "Cross-network connections"). Every point-to-point send to a peer (a
//! forwarded durable event, a delivery ack) asks this one owner, so a peer in another city is reached the
//! same way as one on the LAN. Before it, both sends knew only LAN, and the punched channel carried nothing.

use airc_core::PeerId;
use airc_protocol::Frame;
use airc_transport::{LanTcpAdapter, Transport, WebRtcDataChannelAdapter};

use crate::{Airc, AircError};

/// An open route to one peer.
#[derive(Clone)]
pub(crate) enum PeerRoute {
    Lan(LanTcpAdapter),
    DataChannel(WebRtcDataChannelAdapter),
}

impl PeerRoute {
    /// The transport's name, for receipts and diagnostics.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Lan(_) => "lan-tcp",
            Self::DataChannel(_) => "webrtc-datachannel",
        }
    }

    /// Send `frame` (already signed by its builder) to `peer` over this route.
    pub(crate) async fn send(&self, peer: PeerId, frame: Frame) -> Result<(), AircError> {
        match self {
            Self::Lan(adapter) => adapter
                .send_to(peer, frame)
                .await
                .map_err(|error| AircError::Transport(error.to_string())),
            Self::DataChannel(adapter) => adapter
                .send(frame)
                .await
                .map_err(|error| AircError::Transport(error.to_string())),
        }
    }
}

impl Airc {
    /// This handle's open route to `peer`: its LAN session when connected (same network, the cheaper rung),
    /// else an open datachannel; `None` when neither is open (route refresh may open one).
    pub(crate) async fn peer_route(&self, peer: PeerId) -> Option<PeerRoute> {
        let lan = self.inner.lan_tcp.lock().await.clone();
        if let Some(lan) = lan {
            if lan.connected_peers().await.contains(&peer) {
                return Some(PeerRoute::Lan(lan));
            }
        }
        let channel = self.inner.webrtc_channels.lock().await.get(&peer).cloned();
        channel
            .filter(WebRtcDataChannelAdapter::is_open)
            .map(PeerRoute::DataChannel)
    }

    /// Every peer this handle holds an open datachannel to.
    pub async fn datachannel_peers(&self) -> Vec<PeerId> {
        self.inner
            .webrtc_channels
            .lock()
            .await
            .iter()
            .filter(|(_, channel)| channel.is_open())
            .map(|(peer, _)| *peer)
            .collect()
    }
}
