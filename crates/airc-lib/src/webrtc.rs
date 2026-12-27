//! WebRTC DataChannel orchestration over the AIRC mesh.
//!
//! Wires the existing [`airc_transport::webrtc_datachannel::WebRtcDataChannelAdapter`]
//! into a complete per-peer DataChannel lifecycle:
//!
//! - [`Airc::open_webrtc_to`] is the initiator. Creates an
//!   `RTCPeerConnection`, opens a DataChannel, sends an SDP offer to
//!   `peer_id` over the AIRC mesh (as a [`SignalingMessage::Offer`]
//!   event), waits for the matching [`SignalingMessage::Answer`],
//!   completes the handshake, and registers the resulting adapter in
//!   the per-peer table so [`TransportKind::WebRtcDataChannel`]
//!   route execution can dispatch sends to it.
//! - [`Airc::accept_webrtc_offers`] is the responder side. Spawns a
//!   long-running task that subscribes to the substrate stream,
//!   filters for incoming `Offer` messages, and answers them with
//!   the same handshake flow in reverse.
//!
//! Uses **trickle ICE** ([`crate::webrtc_trickle`]): each side sends its description as soon as
//! it is set and forwards every local candidate as it is gathered, never waiting for gathering to
//! complete (one unreachable STUN server keeps it from ever completing). STUN/TURN configuration,
//! reconnect-on-drop, and renegotiation are explicit non-goals here.
//!
//! NAT traversal: PCs gather on the handle's [`crate::IceConfig`] —
//! real-interface bind + STUN by default (`AIRC_STUN_SERVERS` /
//! `AIRC_WEBRTC_BIND` override), so ICE hole-punches across NATs and
//! most peer pairs connect DIRECTLY. Tests pin
//! [`crate::IceConfig::loopback_only`] to stay hermetic. TURN,
//! reconnect-on-drop, and renegotiation remain non-goals.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use airc_core::headers::Headers;
use airc_core::{Body, PeerId, TranscriptEvent};
use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSink, StderrJsonDiagnosticSink,
};
use airc_protocol::FrameKind;
use airc_transport::webrtc_datachannel::{peer_connection_builder, WebRtcDataChannelAdapter};
use futures::StreamExt;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::configuration::setting_engine::SettingEngine;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionEventHandler, RTCIceCandidateInit, RTCPeerConnectionIceEvent,
    RTCPeerConnectionState, RTCSdpType, RTCSessionDescription,
};

use crate::webrtc_path::OwnConnection;
use crate::webrtc_trickle::{add_remote_candidate, RemoteSignals, Trickle};
use crate::webrtc_verdict::Verdict;

use crate::error::AircError;
use crate::webrtc_gist_signal::{SignedSignal, ANSWERER_ICE_FAILED_TIMEOUT, GIST_ANSWER_DEADLINE};
use crate::webrtc_media::{
    OpenedWebRtcConnection, OutgoingAudioTrack, OutgoingVideoTrack, PreparedOutgoingTracks,
    WebRtcConnectionBuilder,
};
use crate::webrtc_signaling::{
    SignalingMessage, HEADER_WEBRTC_SIGNALING_KIND, HEADER_WEBRTC_SIGNALING_SESSION_ID,
};
use crate::Airc;

/// How long an offerer waits for an answer carried by a live LAN session (the mesh): a frame round trip.
pub(crate) const MESH_ANSWER_DEADLINE: Duration = Duration::from_secs(15);

/// Give the handshake the first channel its peer opens. The connection's event loop calls this inline, so
/// it never waits; a later channel is refused, since a handshake has one.
fn hand_over<T>(first: &mpsc::Sender<T>, channel: T) {
    if first.try_send(channel).is_err() {
        tracing::warn!("webrtc: the peer opened another channel on a connection that has one");
    }
}

impl Airc {
    /// Initiate a WebRTC DataChannel to `peer_id`. Drives the full
    /// offer/answer handshake over the AIRC mesh, registers the
    /// resulting adapter for [`TransportKind::WebRtcDataChannel`]
    /// route execution, and ensures the per-peer ingest subscriber.
    ///
    /// Blocks until the DataChannel is open or the handshake times
    /// out. Concurrent calls for the same `peer_id` short-circuit if
    /// an adapter is already registered.
    pub async fn open_webrtc_to(&self, peer_id: PeerId) -> Result<(), AircError> {
        self.webrtc_connection(peer_id).open().await?;
        Ok(())
    }

    /// Build a WebRTC connection to `peer_id` with optional
    /// pre-negotiated media tracks.
    pub fn webrtc_connection(&self, peer_id: PeerId) -> WebRtcConnectionBuilder {
        WebRtcConnectionBuilder::new(self.clone(), peer_id)
    }

    pub(crate) async fn open_webrtc_with_media(
        &self,
        peer_id: PeerId,
        audio_tracks: Vec<OutgoingAudioTrack>,
        video_tracks: Vec<OutgoingVideoTrack>,
    ) -> Result<OpenedWebRtcConnection, AircError> {
        let requested_media = !audio_tracks.is_empty() || !video_tracks.is_empty();
        self.prune_closed_webrtc_channels().await;
        {
            let guard = self.inner.webrtc_channels.lock().await;
            if guard.contains_key(&peer_id) {
                if requested_media {
                    return Err(AircError::Transport(
                        "webrtc media renegotiation is not supported; \
                         declare tracks before opening the connection"
                            .into(),
                    ));
                }
                drop(guard);
                self.ensure_webrtc_subscriber(peer_id).await?;
                return Ok(OpenedWebRtcConnection::default());
            }
        }
        let prepared_tracks = PreparedOutgoingTracks::from_configs(audio_tracks, video_tracks)?;
        let opened = prepared_tracks.opened();

        let session_id = Uuid::new_v4();
        let (candidate_tx, candidate_rx) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        let verdict = Verdict::new();
        let ice = self.ice_config();
        let udp_bind = ice.udp_bind().ok_or_else(|| {
            AircError::Transport(
                "webrtc: this host has no network route, so there is no interface to gather on"
                    .into(),
            )
        })?;
        let own: OwnConnection = Arc::new(OnceLock::new());
        let pc: Arc<dyn PeerConnection> = Arc::new(
            peer_connection_builder()
                .with_configuration(ice.rtc_configuration())
                .with_media_engine(default_media_engine()?)
                .with_handler(Arc::new(OffererHandler {
                    airc: self.clone(),
                    remote_peer: peer_id,
                    own: own.clone(),
                    candidate_tx,
                    verdict: verdict.clone(),
                }))
                .with_udp_addrs(vec![udp_bind])
                .build()
                .await
                .map_err(|error| AircError::Transport(format!("webrtc build: {error}")))?,
        );
        // The handler's own connection, so a late state event never removes a replacement.
        let _ = own.set(Arc::downgrade(&pc));

        for track in prepared_tracks.all_tracks() {
            let local_track: Arc<dyn TrackLocal> = track;
            pc.add_track(local_track)
                .await
                .map_err(|error| AircError::Transport(format!("webrtc add_track: {error}")))?;
        }

        let channel = pc
            .create_data_channel("airc", None)
            .await
            .map_err(|error| AircError::Transport(format!("webrtc data_channel: {error}")))?;

        let offer = pc
            .create_offer(None)
            .await
            .map_err(|error| AircError::Transport(format!("webrtc create_offer: {error}")))?;
        pc.set_local_description(offer).await.map_err(|error| {
            AircError::Transport(format!("webrtc set_local_description(offer): {error}"))
        })?;

        let local_desc = pc
            .local_description()
            .await
            .ok_or_else(|| AircError::Transport("webrtc local_description missing".into()))?;

        // Subscribe BEFORE sending the offer so we don't miss the
        // answer if it lands fast.
        let stream = self.subscribe().await?;
        let gist_rx = self.subscribe_gist_signals();
        let answer_deadline = self.signaling_deadline(peer_id).await;
        let mut trickle = Trickle::new(
            self.clone(),
            peer_id,
            session_id,
            candidate_rx,
            RemoteSignals::carriers(peer_id, stream, gist_rx),
        );
        self.send_signaling(
            peer_id,
            SignalingMessage::Offer {
                session_id,
                sdp: local_desc.sdp.clone(),
            },
        )
        .await?;

        // Wait for the answer matching this session_id, trickling our candidates meanwhile.
        let (answer_sdp, early_candidates) = trickle.await_answer(answer_deadline).await?;
        let mut answer = RTCSessionDescription::default();
        answer.sdp_type = RTCSdpType::Answer;
        answer.sdp = answer_sdp;
        pc.set_remote_description(answer).await.map_err(|error| {
            AircError::Transport(format!("webrtc set_remote_description(answer): {error}"))
        })?;
        for init in early_candidates {
            add_remote_candidate(&pc, init).await;
        }

        trickle.until_connected(&pc, &verdict, "offerer").await?;

        let adapter = WebRtcDataChannelAdapter::new(channel);
        verdict
            .unless_lost("its channel opened", adapter.opened())
            .await?
            .map_err(|error| {
                AircError::Transport(format!("webrtc datachannel (offerer): {error}"))
            })?;
        self.register_webrtc_adapter(peer_id, adapter, pc, &verdict)
            .await?;
        self.ensure_webrtc_subscriber(peer_id).await?;
        self.say_session_ready(peer_id);
        Ok(opened)
    }

    /// Spawn a long-running responder task that listens for incoming
    /// `SignalingMessage::Offer` events on the substrate and answers
    /// them with the matching `Answer`. Returns once the task is
    /// spawned — the task itself runs until the `Airc` handle is
    /// dropped or its subscriber stream ends.
    pub async fn accept_webrtc_offers(&self) -> Result<(), AircError> {
        let mut stream = self.subscribe().await?;
        let mut gist_rx = self.subscribe_gist_signals();
        let airc = self.clone();
        tokio::spawn(async move {
            // Both carriers feed one responder: the mesh event stream (peers
            // with a route) and the registry-carried signals (peers without
            // one). Each is dropped from the select when it ends.
            let mut mesh_open = true;
            let mut gist_open = true;
            // Candidates of a session being answered go to its task, in the order heard here.
            let mut sessions: HashMap<(PeerId, Uuid), mpsc::UnboundedSender<SignalingMessage>> =
                HashMap::new();
            while mesh_open || gist_open {
                let (from, message) = tokio::select! {
                    item = stream.next(), if mesh_open => {
                        let Some(item) = item else {
                            mesh_open = false;
                            continue;
                        };
                        let Ok(event) = item else { continue };
                        let Some(message) = parse_signaling_event(&event) else {
                            continue;
                        };
                        // Skip our own broadcast echoes.
                        if event.peer_id == airc.peer_id() {
                            continue;
                        }
                        (event.peer_id, message)
                    }
                    signal = gist_rx.recv(), if gist_open => match signal {
                        Ok(SignedSignal { from, message, .. }) => (from, message),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            gist_open = false;
                            continue;
                        }
                    },
                };
                let (initiator, session_id, sdp) = match message {
                    SignalingMessage::Offer { session_id, sdp } => (from, session_id, sdp),
                    candidate @ SignalingMessage::IceCandidate { .. } => {
                        let key = (from, candidate.session_id());
                        let delivered = sessions
                            .get(&key)
                            .is_some_and(|tx| tx.send(candidate).is_ok());
                        if !delivered {
                            sessions.remove(&key);
                        }
                        continue;
                    }
                    SignalingMessage::Answer { .. } => continue,
                };
                // One answer per initiator at a time, and never blocking the
                // next offer: a registry-carried handshake runs for seconds.
                if !airc.inner.gist_signals.begin_handshake(initiator) {
                    continue;
                }
                sessions.retain(|_, tx| !tx.is_closed());
                let (remote_tx, remote_rx) = mpsc::unbounded_channel();
                sessions.insert((initiator, session_id), remote_tx);
                let responder = airc.clone();
                tokio::spawn(async move {
                    let result = responder
                        .answer_offer(initiator, session_id, sdp, remote_rx)
                        .await;
                    responder.inner.gist_signals.end_handshake(initiator);
                    if let Err(error) = result {
                        StderrJsonDiagnosticSink.emit(
                            DiagnosticEvent::warn(
                                DiagnosticComponent::WebRtc,
                                DiagnosticCode::WebRtcOfferAnswerFailed,
                                "WebRTC offer answer failed",
                            )
                            .with_field("initiator", initiator)
                            .with_field("session_id", session_id)
                            .with_field("error", error),
                        );
                    }
                });
            }
        });
        Ok(())
    }

    async fn answer_offer(
        &self,
        initiator: PeerId,
        session_id: Uuid,
        offer_sdp: String,
        remote_rx: mpsc::UnboundedReceiver<SignalingMessage>,
    ) -> Result<(), AircError> {
        self.prune_closed_webrtc_channels().await;
        {
            let guard = self.inner.webrtc_channels.lock().await;
            if guard.contains_key(&initiator) {
                // Already have a channel — duplicate offer, ignore.
                return Ok(());
            }
        }

        let (candidate_tx, candidate_rx) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        let verdict = Verdict::new();
        let (channel_tx, mut channel_rx) = mpsc::channel::<Arc<dyn DataChannel>>(1);
        let ice = self.ice_config();
        let udp_bind = ice.udp_bind().ok_or_else(|| {
            AircError::Transport(
                "webrtc: this host has no network route, so there is no interface to gather on"
                    .into(),
            )
        })?;
        let own: OwnConnection = Arc::new(OnceLock::new());
        let mut setting_engine = SettingEngine::default();
        if !self.lan_route_live(initiator).await {
            // The offer came through the registry: stay in checking until the answer has reached the
            // offerer and its checks arrive (webrtc_gist_signal::ANSWERER_ICE_FAILED_TIMEOUT).
            setting_engine.set_ice_timeouts(None, Some(ANSWERER_ICE_FAILED_TIMEOUT), None);
        }
        let pc: Arc<dyn PeerConnection> = Arc::new(
            peer_connection_builder()
                .with_setting_engine(setting_engine)
                .with_configuration(ice.rtc_configuration())
                .with_media_engine(default_media_engine()?)
                .with_handler(Arc::new(AnswererHandler {
                    airc: self.clone(),
                    remote_peer: initiator,
                    own: own.clone(),
                    candidate_tx,
                    verdict: verdict.clone(),
                    channel_tx,
                }))
                .with_udp_addrs(vec![udp_bind])
                .build()
                .await
                .map_err(|error| AircError::Transport(format!("webrtc build: {error}")))?,
        );
        // The handler's own connection, so a late state event never removes a replacement.
        let _ = own.set(Arc::downgrade(&pc));

        let mut offer = RTCSessionDescription::default();
        offer.sdp_type = RTCSdpType::Offer;
        offer.sdp = offer_sdp;
        pc.set_remote_description(offer).await.map_err(|error| {
            AircError::Transport(format!("webrtc set_remote_description(offer): {error}"))
        })?;

        let answer = pc
            .create_answer(None)
            .await
            .map_err(|error| AircError::Transport(format!("webrtc create_answer: {error}")))?;
        pc.set_local_description(answer).await.map_err(|error| {
            AircError::Transport(format!("webrtc set_local_description(answer): {error}"))
        })?;

        let mut trickle = Trickle::new(
            self.clone(),
            initiator,
            session_id,
            candidate_rx,
            RemoteSignals::Forwarded(remote_rx),
        );
        let local_desc = pc
            .local_description()
            .await
            .ok_or_else(|| AircError::Transport("webrtc local_description missing".into()))?;

        self.send_signaling(
            initiator,
            SignalingMessage::Answer {
                session_id,
                sdp: local_desc.sdp.clone(),
            },
        )
        .await?;

        trickle.until_connected(&pc, &verdict, "answerer").await?;

        let channel = verdict
            .unless_lost("the offerer's channel arrived", channel_rx.recv())
            .await?
            .ok_or_else(|| AircError::Transport("webrtc data_channel channel closed".into()))?;

        let adapter = WebRtcDataChannelAdapter::new(channel);
        verdict
            .unless_lost("its channel opened", adapter.opened())
            .await?
            .map_err(|error| {
                AircError::Transport(format!("webrtc datachannel (answerer): {error}"))
            })?;
        self.register_webrtc_adapter(initiator, adapter, pc, &verdict)
            .await?;
        self.ensure_webrtc_subscriber(initiator).await?;
        self.say_session_ready(initiator);
        Ok(())
    }

    /// Tell the connect observer that a datachannel session to `peer` is
    /// registered and read: the same event a LAN session says, so whatever
    /// recovers on a new session (backfill) runs for a peer in another city too.
    fn say_session_ready(&self, peer: PeerId) {
        let observer = self
            .inner
            .on_connect
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(observer) = observer {
            observer(peer);
        }
    }

    /// Whether a live LAN session already reaches `peer` (a mesh route for
    /// setup messages exists without the registry).
    async fn lan_route_live(&self, peer: PeerId) -> bool {
        let adapter = self.inner.lan_tcp.lock().await.clone();
        match adapter {
            Some(adapter) => adapter.is_connected(peer).await,
            None => false,
        }
    }

    /// How long the offerer waits for the answer: the mesh deadline when a LAN
    /// session carries it, else the registry round trip.
    async fn signaling_deadline(&self, peer: PeerId) -> Duration {
        if self.lan_route_live(peer).await {
            MESH_ANSWER_DEADLINE
        } else {
            GIST_ANSWER_DEADLINE
        }
    }

    /// Send a setup message to `target` over every carrier that can reach it.
    ///
    /// The mesh send always runs (a local daemon route or LAN session carries
    /// it with no registry cost, and the sender cannot tell from here whether
    /// any mesh route exists). The registry carrier is added whenever no LAN
    /// session is live to the target: that is the cross-network case where the
    /// mesh send reaches nobody. A LAN-connected pair never publishes, so
    /// same-LAN media calls cost no registry write. The send succeeds when the
    /// registry accepted the post, or else when the mesh send did.
    pub(crate) async fn send_signaling(
        &self,
        target: PeerId,
        message: SignalingMessage,
    ) -> Result<(), AircError> {
        let via_registry = !self.lan_route_live(target).await;
        if via_registry {
            self.post_gist_signal(target, message.clone()).await?;
        }
        let kind = message.kind_str().to_string();
        let session_id = message.session_id().to_string();
        let body = serde_json::to_value(&message)
            .map_err(|error| AircError::Transport(format!("webrtc signaling encode: {error}")))?;
        let mut headers = Headers::new();
        headers.insert(HEADER_WEBRTC_SIGNALING_KIND.into(), kind);
        headers.insert(HEADER_WEBRTC_SIGNALING_SESSION_ID.into(), session_id);
        let mesh = self
            .send_frame_to(
                FrameKind::Event,
                airc_core::MentionTarget::Peer(target),
                Body::Json(body),
                headers,
            )
            .await;
        match mesh {
            Ok(_) => Ok(()),
            Err(_) if via_registry => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn webrtc_adapter_for(
        &self,
        peer_id: PeerId,
    ) -> Result<WebRtcDataChannelAdapter, AircError> {
        let guard = self.inner.webrtc_channels.lock().await;
        guard
            .get(&peer_id)
            .cloned()
            .ok_or_else(|| AircError::Transport(format!("no webrtc channel for peer {peer_id}")))
    }

    /// Whether a WebRTC DataChannel is currently registered for
    /// `peer_id`. Public so consumers (and integration tests) can
    /// gate operations on the channel being live without holding the
    /// internal lock.
    pub async fn has_webrtc_channel(&self, peer_id: PeerId) -> bool {
        self.prune_closed_webrtc_channels().await;
        let guard = self.inner.webrtc_channels.lock().await;
        guard.contains_key(&peer_id)
    }

    /// Remove every registered channel that has closed, with its peer
    /// connection and ingest subscriber: a closed adapter is never kept and
    /// sent to, and the peer is offered a fresh channel at the next dial pass.
    pub(crate) async fn prune_closed_webrtc_channels(&self) {
        let closed: Vec<PeerId> = {
            let mut channels = self.inner.webrtc_channels.lock().await;
            let closed: Vec<PeerId> = channels
                .iter()
                .filter(|(_, adapter)| !adapter.is_open())
                .map(|(peer, _)| *peer)
                .collect();
            let mut connections = self.inner.webrtc_peer_connections.lock().await;
            for peer in &closed {
                channels.remove(peer);
                connections.remove(peer);
            }
            closed
        };
        if closed.is_empty() {
            return;
        }
        let mut subscribers = self.inner.webrtc_subscribers.lock().await;
        for peer in &closed {
            subscribers.remove(peer);
        }
    }

    async fn register_webrtc_adapter(
        &self,
        peer_id: PeerId,
        adapter: WebRtcDataChannelAdapter,
        pc: Arc<dyn PeerConnection>,
        verdict: &Verdict,
    ) -> Result<(), AircError> {
        {
            let mut channels = self.inner.webrtc_channels.lock().await;
            let mut connections = self.inner.webrtc_peer_connections.lock().await;
            channels.insert(peer_id, adapter);
            connections.insert(peer_id, pc.clone());
        }
        // A loss said before the insert found nothing to remove, so it is read here; one said after it is
        // removed by the handler (`observe_webrtc_path`).
        if verdict.is_lost() {
            self.remove_webrtc_path(peer_id, &pc).await;
            return Err(AircError::Transport(
                "webrtc connection ended before its path was registered".into(),
            ));
        }
        // The setup messages for this peer are spent: publish now so the
        // beacon drops them and the registry loop leaves its fast cadence.
        self.inner.gist_signals.wake_publish();
        Ok(())
    }
}

pub(crate) fn parse_signaling_event(event: &TranscriptEvent) -> Option<SignalingMessage> {
    let _ = event.headers.get(HEADER_WEBRTC_SIGNALING_KIND)?;
    let body = event.body.as_ref()?;
    let value = match body {
        Body::Json(value) => value.clone(),
        _ => return None,
    };
    serde_json::from_value(value).ok()
}

fn default_media_engine() -> Result<MediaEngine, AircError> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .map_err(|error| AircError::Transport(format!("webrtc media codecs: {error}")))?;
    Ok(media_engine)
}

/// Hand a gathered candidate to its handshake, and ask the router to open a port for it
/// ([`crate::router_port`]). The receiver is gone only once the handshake has
/// ended, when a late candidate has nowhere to go.
fn forward_local_candidate(
    airc: &Airc,
    tx: &mpsc::UnboundedSender<RTCIceCandidateInit>,
    event: RTCPeerConnectionIceEvent,
) {
    crate::router_port::announce(&event.candidate, tx, airc.diag_sink());
    match event.candidate.to_json() {
        Ok(init) => {
            let _ = tx.send(init);
        }
        Err(error) => tracing::warn!(%error, "webrtc local ICE candidate not encodable"),
    }
}

struct OffererHandler {
    airc: Airc,
    remote_peer: PeerId,
    own: OwnConnection,
    candidate_tx: mpsc::UnboundedSender<RTCIceCandidateInit>,
    verdict: Verdict,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for OffererHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        forward_local_candidate(&self.airc, &self.candidate_tx, event);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        // Said before the registered path is looked for: `register_webrtc_adapter` relies on this order.
        self.verdict.said(state);
        self.airc
            .observe_webrtc_path(self.remote_peer, &self.own, state)
            .await;
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        self.airc
            .handle_incoming_webrtc_track(self.remote_peer, track)
            .await;
    }
}

struct AnswererHandler {
    airc: Airc,
    remote_peer: PeerId,
    own: OwnConnection,
    candidate_tx: mpsc::UnboundedSender<RTCIceCandidateInit>,
    verdict: Verdict,
    channel_tx: mpsc::Sender<Arc<dyn DataChannel>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for AnswererHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        forward_local_candidate(&self.airc, &self.candidate_tx, event);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        // Said before the registered path is looked for: `register_webrtc_adapter` relies on this order.
        self.verdict.said(state);
        self.airc
            .observe_webrtc_path(self.remote_peer, &self.own, state)
            .await;
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        hand_over(&self.channel_tx, channel);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        self.airc
            .handle_incoming_webrtc_track(self.remote_peer, track)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a peer's second channel parking the connection's event loop, which stopped the first
    // from opening: the hand-over waited on a queue of one that its handshake reads once
    #[tokio::test]
    async fn a_second_channel_is_refused_and_never_waited_on() {
        let (first, mut handshake) = mpsc::channel(1);
        for channel in 1..=3 {
            hand_over(&first, channel);
        }
        assert_eq!(handshake.recv().await, Some(1));
        assert!(handshake.try_recv().is_err());
    }
}
