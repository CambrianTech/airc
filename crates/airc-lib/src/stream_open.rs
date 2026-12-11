//! Opening a stream channel between two peers: its id, its keys and its first carrier.
//!
//! Design: `docs/stream-plane-crypto.md`, "The stream channel". A consumer (a file transfer, a
//! token stream) does not open sockets or pick addresses; it asks here. The peer that wants the
//! stream *offers* a channel: it mints the channel's id, listens on the interface that routes to
//! the other peer, and sends the [`ChannelOffer`] inside its own addressed request. The other
//! peer *takes* it: it derives the same keys from the session the two already hold and dials.
//! Nothing new is negotiated and no new handshake runs; a block is sealed end to end by keys only
//! those two identities can derive, so the carrier itself is a plain TCP connection.
//!
//! The address is never typed by anyone. The offering peer learns where the other is reachable
//! from the endpoints that peer advertises (the same record the LAN dialer uses) and asks the
//! kernel which of its own interfaces routes there.
//!
//! Carriers today: TCP on a LAN or tailnet, one a channel. Not built: QUIC for every UDP path,
//! striping, a relay; a pair with no direct path gets [`ChannelRefusal::NoCarrier`] and says so.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use airc_core::PeerId;
use airc_protocol::stream_channel::{ChannelCipher, ChannelKeys};
use futures::future::select_ok;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use crate::route::RouteEndpoint;
use crate::{Airc, AircError};

/// What the offering peer sends: everything the other needs to derive the keys and dial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOffer {
    /// Minted fresh for this channel (UUIDv7) and never reused: the keys are derived under it.
    pub channel: Uuid,
    pub cipher: ChannelCipher,
    /// Where the offering peer is listening for this channel's carrier.
    pub at: Vec<SocketAddr>,
}

/// Why a channel did not open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ChannelRefusal {
    #[error("the two peers hold no session to derive the channel's keys from")]
    NoSession,
    #[error("the peer advertises no address a carrier can be opened toward")]
    NoAddress,
    #[error("no carrier: none of {tried:?} could be reached")]
    NoCarrier { tried: Vec<SocketAddr> },
    #[error("the carrier answered at {at}, which was never offered")]
    NotOffered { at: SocketAddr },
    #[error("this machine could not listen or read its routes: {reason}")]
    Local { reason: String },
}

/// A channel this peer offered and is listening for.
pub struct OfferedChannel {
    pub offer: ChannelOffer,
    pub keys: ChannelKeys,
    listeners: Vec<TcpListener>,
}

impl OfferedChannel {
    /// The carrier the other peer says it opened to `at`.
    pub async fn accept(self, at: SocketAddr) -> Result<(ChannelKeys, TcpStream), ChannelRefusal> {
        for listener in self.listeners {
            if listener.local_addr().ok() == Some(at) {
                let (stream, _) = listener.accept().await.map_err(local)?;
                stream.set_nodelay(true).map_err(local)?;
                return Ok((self.keys, stream));
            }
        }
        Err(ChannelRefusal::NotOffered { at })
    }
}

/// A channel this peer took: its keys and the carrier it opened.
pub struct TakenChannel {
    pub keys: ChannelKeys,
    pub carrier: TcpStream,
    /// The offered address the carrier reached, for the offering peer to accept on.
    pub at: SocketAddr,
}

fn local(error: std::io::Error) -> ChannelRefusal {
    ChannelRefusal::Local {
        reason: error.to_string(),
    }
}

/// The address of this machine's interface that routes to `toward`, asked of the kernel: a UDP
/// socket connected there names it, and nothing is sent.
fn interface_toward(toward: IpAddr) -> std::io::Result<IpAddr> {
    let any: IpAddr = match toward {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0))?;
    socket.connect((toward, 9))?;
    Ok(socket.local_addr()?.ip())
}

impl Airc {
    /// Every address `peer` advertises a direct listener on, in the order it advertised them.
    async fn advertised_ips(&self, peer: PeerId) -> Result<Vec<IpAddr>, AircError> {
        let mut homes = vec![self.inner.home.clone()];
        if self.inner.wire_root != self.inner.home {
            homes.push(self.inner.wire_root.clone());
        }
        let mut ips = Vec::new();
        for home in homes {
            let stored = airc_trust::load(&home)
                .await
                .map_err(|error| AircError::Transport(error.to_string()))?;
            for record in stored.into_iter().filter(|record| record.peer_id == peer) {
                let Some(json) = record.endpoints_json.as_deref() else {
                    continue;
                };
                for endpoint in crate::route::endpoints_from_json(json)? {
                    if let RouteEndpoint::LanTcp { addr } | RouteEndpoint::TailscaleTcp { addr } =
                        endpoint
                    {
                        if !ips.contains(&addr.ip()) {
                            ips.push(addr.ip());
                        }
                    }
                }
            }
        }
        Ok(ips)
    }

    /// Offer `peer` a new channel: mint it, derive its keys, and listen on each interface that
    /// routes to an address the peer advertises.
    pub async fn offer_channel(
        &self,
        peer: PeerId,
        cipher: ChannelCipher,
    ) -> Result<OfferedChannel, ChannelRefusal> {
        let channel = Uuid::now_v7();
        let keys = self.channel_keys(peer, channel, cipher)?;
        let toward = self
            .advertised_ips(peer)
            .await
            .map_err(|error| ChannelRefusal::Local {
                reason: error.to_string(),
            })?;
        let mut interfaces = Vec::new();
        for ip in toward {
            let interface = interface_toward(ip).map_err(local)?;
            if !interfaces.contains(&interface) {
                interfaces.push(interface);
            }
        }
        if interfaces.is_empty() {
            return Err(ChannelRefusal::NoAddress);
        }
        let mut listeners = Vec::new();
        let mut at = Vec::new();
        for interface in interfaces {
            let listener = TcpListener::bind((interface, 0)).await.map_err(local)?;
            at.push(listener.local_addr().map_err(local)?);
            listeners.push(listener);
        }
        Ok(OfferedChannel {
            offer: ChannelOffer {
                channel,
                cipher,
                at,
            },
            keys,
            listeners,
        })
    }

    /// Take the channel `peer` offered: derive its keys and open the carrier to the first
    /// offered address that answers, all of them dialed at once.
    pub async fn take_channel(
        &self,
        peer: PeerId,
        offer: &ChannelOffer,
    ) -> Result<TakenChannel, ChannelRefusal> {
        let keys = self.channel_keys(peer, offer.channel, offer.cipher)?;
        let dials = offer.at.iter().map(|&at| {
            Box::pin(async move { TcpStream::connect(at).await.map(|carrier| (carrier, at)) })
        });
        let ((carrier, at), _) = select_ok(dials)
            .await
            .map_err(|_| ChannelRefusal::NoCarrier {
                tried: offer.at.clone(),
            })?;
        carrier.set_nodelay(true).map_err(local)?;
        Ok(TakenChannel { keys, carrier, at })
    }
}
