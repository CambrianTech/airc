//! Trickle ICE for one WebRTC handshake.
//!
//! A description is sent the moment it is set; every candidate the connection gathers afterwards
//! (and any gathered before the send) is forwarded to the peer as its own
//! [`SignalingMessage::IceCandidate`], and the peer's candidates are added as they arrive. Waiting
//! for gathering to COMPLETE is not an option: one unreachable STUN server keeps it from ever
//! completing (measured: still gathering after 120 s) while the reachable ones had yielded their
//! candidates in milliseconds. The handshake ends on ICE's own state events, never on a timer.

use std::sync::Arc;
use std::time::Duration;

use airc_core::PeerId;
use futures::StreamExt;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;
use webrtc::peer_connection::{PeerConnection, RTCIceCandidateInit};

use crate::error::AircError;
use crate::stream::EventStream;
use crate::webrtc::{ice_outcome, parse_signaling_event, IceOutcome};
use crate::webrtc_gist_signal::SignedSignal;
use crate::webrtc_signaling::SignalingMessage;
use crate::Airc;

/// Where a handshake hears its peer's setup messages.
pub(crate) enum RemoteSignals {
    /// Both carriers, subscribed by the offerer before it offers: the mesh event stream (a peer
    /// with a route) and the registry-carried signals (a peer without one).
    Carriers {
        peer: PeerId,
        stream: EventStream,
        gist_rx: broadcast::Receiver<SignedSignal>,
        mesh_open: bool,
        gist_open: bool,
    },
    /// Messages the responder loop forwards for this one session. That loop already hears every
    /// signal in order, so a candidate that arrived with the offer is not missed by a task that
    /// starts after it.
    Forwarded(mpsc::UnboundedReceiver<SignalingMessage>),
}

impl RemoteSignals {
    pub(crate) fn carriers(
        peer: PeerId,
        stream: EventStream,
        gist_rx: broadcast::Receiver<SignedSignal>,
    ) -> Self {
        Self::Carriers {
            peer,
            stream,
            gist_rx,
            mesh_open: true,
            gist_open: true,
        }
    }

    /// The next setup message from the peer; `None` once no carrier can deliver another.
    async fn recv(&mut self) -> Option<SignalingMessage> {
        match self {
            Self::Forwarded(rx) => rx.recv().await,
            Self::Carriers {
                peer,
                stream,
                gist_rx,
                mesh_open,
                gist_open,
            } => {
                while *mesh_open || *gist_open {
                    tokio::select! {
                        item = stream.next(), if *mesh_open => {
                            let Some(item) = item else {
                                *mesh_open = false;
                                continue;
                            };
                            let Ok(event) = item else { continue };
                            if event.peer_id != *peer {
                                continue;
                            }
                            if let Some(message) = parse_signaling_event(&event) {
                                return Some(message);
                            }
                        }
                        signal = gist_rx.recv(), if *gist_open => match signal {
                            Ok(signal) if signal.from == *peer => return Some(signal.message),
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => *gist_open = false,
                        },
                    }
                }
                None
            }
        }
    }
}

/// The candidate traffic of one session with one peer.
pub(crate) struct Trickle {
    airc: Airc,
    peer: PeerId,
    session_id: Uuid,
    /// Candidates the local connection gathered, in order, from its handler.
    local_rx: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
    local_open: bool,
    remote: RemoteSignals,
}

impl Trickle {
    pub(crate) fn new(
        airc: Airc,
        peer: PeerId,
        session_id: Uuid,
        local_rx: mpsc::UnboundedReceiver<RTCIceCandidateInit>,
        remote: RemoteSignals,
    ) -> Self {
        Self {
            airc,
            peer,
            session_id,
            local_rx,
            local_open: true,
            remote,
        }
    }

    /// The next message from the peer. Local candidates are sent to the peer while waiting and are
    /// never returned. Pends forever once no carrier can deliver more, so a caller's own bound
    /// (its answer deadline, ICE's outcome) is what ends the wait.
    async fn next(&mut self) -> Result<SignalingMessage, AircError> {
        loop {
            tokio::select! {
                local = self.local_rx.recv(), if self.local_open => match local {
                    Some(init) => {
                        self.airc
                            .send_signaling(
                                self.peer,
                                SignalingMessage::IceCandidate {
                                    session_id: self.session_id,
                                    candidate: init.candidate,
                                    sdp_mid: init.sdp_mid,
                                    sdp_mline_index: init.sdp_mline_index,
                                },
                            )
                            .await?;
                    }
                    None => self.local_open = false,
                },
                remote = self.remote.recv() => match remote {
                    Some(message) => return Ok(message),
                    None => std::future::pending::<()>().await,
                },
            }
        }
    }

    /// `message` as a candidate to add, when it is a non-empty one of this session
    /// (an empty candidate is the end-of-candidates marker).
    fn candidate_of(&self, message: &SignalingMessage) -> Option<RTCIceCandidateInit> {
        match message {
            SignalingMessage::IceCandidate {
                session_id,
                candidate,
                sdp_mid,
                sdp_mline_index,
            } if *session_id == self.session_id && !candidate.is_empty() => {
                Some(RTCIceCandidateInit {
                    candidate: candidate.clone(),
                    sdp_mid: sdp_mid.clone(),
                    sdp_mline_index: *sdp_mline_index,
                    ..Default::default()
                })
            }
            SignalingMessage::IceCandidate { .. }
            | SignalingMessage::Offer { .. }
            | SignalingMessage::Answer { .. } => None,
        }
    }

    /// Offerer: wait up to `within` for this session's answer, sending local candidates meanwhile.
    /// Returns the answer's SDP and the peer's candidates that arrived first; they can be added
    /// only once the answer is the remote description.
    pub(crate) async fn await_answer(
        &mut self,
        within: Duration,
    ) -> Result<(String, Vec<RTCIceCandidateInit>), AircError> {
        let deadline = tokio::time::Instant::now() + within;
        let mut early = Vec::new();
        loop {
            let message = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(AircError::Transport("webrtc answer timeout".to_string()));
                }
                message = self.next() => message?,
            };
            match message {
                SignalingMessage::Answer { session_id, sdp } if session_id == self.session_id => {
                    return Ok((sdp, early));
                }
                other @ (SignalingMessage::Answer { .. }
                | SignalingMessage::Offer { .. }
                | SignalingMessage::IceCandidate { .. }) => early.extend(self.candidate_of(&other)),
            }
        }
    }

    /// Wait for ICE's verdict while sending local candidates and adding the peer's.
    pub(crate) async fn until_outcome(
        &mut self,
        pc: &Arc<dyn PeerConnection>,
        outcome_rx: &mut webrtc::runtime::Receiver<IceOutcome>,
        side: &str,
    ) -> Result<(), AircError> {
        loop {
            tokio::select! {
                outcome = ice_outcome(outcome_rx, side) => return outcome,
                message = self.next() => {
                    if let Some(init) = self.candidate_of(&message?) {
                        add_remote_candidate(pc, init).await;
                    }
                }
            }
        }
    }
}

/// Add one candidate of the peer. A candidate the connection cannot use (an address family or
/// transport it does not gather on) is one of several the peer offers, not a failed handshake.
pub(crate) async fn add_remote_candidate(pc: &Arc<dyn PeerConnection>, init: RTCIceCandidateInit) {
    let candidate = init.candidate.clone();
    if let Err(error) = pc.add_ice_candidate(init).await {
        tracing::warn!(%candidate, %error, "webrtc remote ICE candidate not added");
    }
}
