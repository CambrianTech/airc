//! Signed WebRTC connection-setup messages carried by the account registry.
//!
//! Two nodes behind home NATs in different cities share no mesh route, so the
//! offer/answer that would open a hole-punched DataChannel has nothing to ride
//! on (the chicken-and-egg that kept [`crate::webrtc`] LAN-only). The account
//! registry (a gist, or the shared-folder door) is both nodes' rendezvous
//! already, so a node posts the setup message in its own beacon and the peer
//! reads it on its next refresh. The registry carries ONLY setup messages;
//! delivery rides the DataChannel they open.
//!
//! The registry is an untrusted meeting point, so every message is signed by
//! its sender over `(from, to, message, issued_at_ms)` and verified against the
//! sender's enrolled key. The DTLS fingerprint lives inside the SDP, so the
//! signature binds the channel itself: the registry cannot substitute one.
//!
//! The signature reuses the identity-assertion primitive
//! ([`airc_protocol::PeerKeypair::sign_assertion`]), whose domain-separated
//! signing space is disjoint from frame signatures, so a signal can never be
//! replayed as a frame or the reverse.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use airc_core::PeerId;
use airc_protocol::{IdentityAssertion, PeerKeyRegistry, PeerKeypair};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};
use uuid::Uuid;

use crate::account_registry::{AccountPeerBeacon, AccountRegistryDocument};
use crate::error::AircError;
use crate::registry_refresh::DEFAULT_CADENCE;
use crate::webrtc_signaling::SignalingMessage;
use crate::Airc;

/// Domain/context tag of a gist-carried signal. Bump the version to rotate the scheme.
const SIGNAL_CONTEXT: &str = "airc/webrtc-gist-signal/v1";

/// Registry cadence while a handshake is pending (a signal posted and its
/// channel not yet open). The normal cadence is 120 s (`DEFAULT_CADENCE`). A
/// pending tick costs about three gh calls (gist list, the changed peer's
/// fetch, one publish) against the Registry class's 24 per minute
/// (`gh::governor::request_limit_for`); 15 s is 12 calls per minute, which
/// leaves headroom for the other registry users on the machine, and the
/// governor still refuses a tick that would overdraw.
pub const HANDSHAKE_RENDEZVOUS_CADENCE: Duration = Duration::from_secs(15);

/// How long the offerer waits for an answer that travels through the registry.
///
/// The responder is not pending until it reads the offer, so it picks it up on
/// its NORMAL cadence (worst case `DEFAULT_CADENCE`); its answer publishes at
/// once, and the offerer, pending, reads it within one pending tick. One more
/// pending tick covers the answer's publish-to-visible lag. The 15 s mesh
/// deadline cannot cover a registry round trip.
pub const GIST_ANSWER_DEADLINE: Duration = Duration::from_millis(
    DEFAULT_CADENCE.as_millis() as u64 + 2 * HANDSHAKE_RENDEZVOUS_CADENCE.as_millis() as u64,
);

/// How long an answer posted to the registry takes to reach the offerer: published at once (the
/// signal wake), read by the pending offerer within one pending tick, plus one tick of
/// publish-to-visible lag.
pub const GIST_ANSWER_DELIVERY: Duration =
    Duration::from_millis(2 * HANDSHAKE_RENDEZVOUS_CADENCE.as_millis() as u64);

/// ICE's own failure bound once checking starts (rtc-ice `DEFAULT_FAILED_TIMEOUT`, RFC 8445 sec. 16).
const ICE_FAILED_TIMEOUT: Duration = Duration::from_secs(25);

/// The answerer of a registry-carried offer starts its connectivity checks the moment it answers;
/// the offerer starts only when the answer reaches it. So the answerer's ICE stays in checking for
/// the answer's delivery on top of ICE's own bound: it is still there to answer the offerer's checks
/// through the hole its own checks opened in its NAT, instead of failing before they arrive.
pub const ANSWERER_ICE_FAILED_TIMEOUT: Duration = Duration::from_millis(
    GIST_ANSWER_DELIVERY.as_millis() as u64 + ICE_FAILED_TIMEOUT.as_millis() as u64,
);

/// A posted signal outlives its handshake by the connect leg, then is dropped
/// from the beacon (so a failed handshake cannot hold the fast cadence open
/// forever) and refused on import. The same bound limits clock skew: a signal
/// dated further from now than its own lifetime could not be used anyway.
pub const GIST_SIGNAL_TTL: Duration = Duration::from_millis(
    GIST_ANSWER_DEADLINE.as_millis() as u64 + ANSWERER_ICE_FAILED_TIMEOUT.as_millis() as u64,
);

/// Signals already handed to the responder or offerer, remembered so the same
/// beacon read on every refresh does not start a second handshake. Sessions
/// are fresh uuids, so the ring only has to span the signal lifetime across all
/// peers of one account; 256 is far above any account's peer count times its
/// signals per TTL.
const SEEN_CAPACITY: usize = 256;

/// Buffered verified signals awaiting the handshake tasks. Bounded so a stalled
/// consumer lags (and loses the oldest) instead of growing.
const INBOUND_CAPACITY: usize = 64;

/// A connection-setup message signed by its sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedSignal {
    pub from: PeerId,
    pub to: PeerId,
    pub message: SignalingMessage,
    pub issued_at_ms: u64,
    pub key_id: u32,
    /// 64-byte Ed25519 signature, standard base64.
    pub signature: String,
}

/// Why a signal was refused. A signal is never accepted on any of these.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalError {
    #[error("signal signer {0} is not enrolled")]
    UnknownSigner(PeerId),
    #[error("signal signature does not verify")]
    BadSignature,
    #[error("signal signature is not 64 base64 bytes")]
    MalformedSignature,
    #[error("signal claims sender {claimed} but its beacon belongs to {beacon}")]
    SenderIsNotBeaconOwner { claimed: PeerId, beacon: PeerId },
    #[error("signal issued {skew_ms} ms from now, outside its {ttl_ms} ms lifetime")]
    OutsideLifetime { skew_ms: u64, ttl_ms: u64 },
}

impl SignedSignal {
    pub fn sign(
        keypair: &PeerKeypair,
        key_id: u32,
        from: PeerId,
        to: PeerId,
        message: SignalingMessage,
        issued_at_ms: u64,
    ) -> Self {
        let challenge = challenge_bytes(from, to, &message, issued_at_ms);
        let assertion = keypair.sign_assertion(from, key_id, SIGNAL_CONTEXT, &challenge);
        Self {
            from,
            to,
            message,
            issued_at_ms,
            key_id,
            signature: base64::engine::general_purpose::STANDARD.encode(assertion.signature),
        }
    }

    /// Verify against the sender's enrolled key. Fails closed.
    pub fn verify(&self, registry: &PeerKeyRegistry) -> Result<(), SignalError> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.signature)
            .map_err(|_| SignalError::MalformedSignature)?;
        let signature: [u8; 64] = bytes
            .try_into()
            .map_err(|_| SignalError::MalformedSignature)?;
        if registry.lookup(self.from, self.key_id).is_none() {
            return Err(SignalError::UnknownSigner(self.from));
        }
        IdentityAssertion {
            peer_id: self.from,
            key_id: self.key_id,
            context: SIGNAL_CONTEXT.to_string(),
            challenge: challenge_bytes(self.from, self.to, &self.message, self.issued_at_ms),
            signature,
        }
        .verify(registry)
        .map_err(|_| SignalError::BadSignature)
    }

    fn check_lifetime(&self, now_ms: u64) -> Result<(), SignalError> {
        let ttl_ms = GIST_SIGNAL_TTL.as_millis() as u64;
        let skew_ms = now_ms.abs_diff(self.issued_at_ms);
        if skew_ms > ttl_ms {
            return Err(SignalError::OutsideLifetime { skew_ms, ttl_ms });
        }
        Ok(())
    }

    /// Identity of this signal for the seen ring: sender, session, kind, and for a trickled
    /// candidate a hash of the candidate itself, so every distinct candidate of a session is
    /// accepted once while a re-read of the same beacon is not.
    fn dedupe_key(&self) -> SeenKey {
        let candidate = match &self.message {
            SignalingMessage::IceCandidate { candidate, .. } => {
                let mut hasher = DefaultHasher::new();
                candidate.hash(&mut hasher);
                hasher.finish()
            }
            SignalingMessage::Offer { .. } | SignalingMessage::Answer { .. } => 0,
        };
        (
            self.from,
            self.message.session_id(),
            self.message.kind_str(),
            candidate,
        )
    }
}

/// What a node declares in its beacon about the registry-carried WebRTC rendezvous. A node whose
/// airc predates registry signals declares nothing (the default), and dialers offer only to peers
/// that declared they answer: an offer to a peer that cannot read it waits its whole answer
/// deadline and holds the registry loop at its fast cadence for nothing.
/// The rendezvous fields only a peer itself writes (its signed signals and its declaration), taken
/// at merge time from the freshest copy of its beacon that carries them.
///
/// Every node republishes copies of the other peers' beacons in its own registry document. A copy
/// has the peer's heartbeat and a newer document time, so it wins the merge, yet it carries none of
/// these fields: an older build drops fields it does not know, and a current one rebuilds the copy
/// from its presence snapshot. The winning copy then erased the peer's offer, answer and declaration
/// from every reader's view, and nobody offered it a channel (rendezvous test, 1 run in 4; the M5's
/// declaration never reached the IntelMac, 2026-12-15). Signals are signed by their sender and
/// checked at import, so any carrier of them is as good as the peer's own document.
#[derive(Default)]
pub(crate) struct RendezvousCarriers {
    by_peer: HashMap<PeerId, RendezvousCarrier>,
}

/// One peer's rendezvous fields and the merge key (heartbeat, document time) of their carrier.
type RendezvousCarrier = ((u64, u64), Vec<SignedSignal>, WebRtcRendezvous);

impl RendezvousCarriers {
    /// Note `beacon`'s rendezvous fields under its merge `key` (heartbeat, document time).
    pub(crate) fn observe(&mut self, beacon: &AccountPeerBeacon, key: (u64, u64)) {
        if beacon.signals.is_empty() && beacon.webrtc_rendezvous == WebRtcRendezvous::default() {
            return;
        }
        match self.by_peer.get(&beacon.peer_id()) {
            Some((held, _, _)) if *held >= key => {}
            Some(_) | None => {
                self.by_peer.insert(
                    beacon.peer_id(),
                    (key, beacon.signals.clone(), beacon.webrtc_rendezvous),
                );
            }
        }
    }

    /// Give each merged beacon that lost its rendezvous fields those of its freshest carrier.
    pub(crate) fn backfill(mut self, peers: &mut [AccountPeerBeacon]) {
        for peer in peers {
            if !peer.signals.is_empty() || peer.webrtc_rendezvous != WebRtcRendezvous::default() {
                continue;
            }
            if let Some((_, signals, rendezvous)) = self.by_peer.remove(&peer.peer_id()) {
                peer.signals = signals;
                peer.webrtc_rendezvous = rendezvous;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebRtcRendezvous {
    /// This node reads registry-carried offers and answers them.
    #[serde(default)]
    pub answers_registry_offers: bool,
}

impl WebRtcRendezvous {
    /// What this build declares: it runs [`crate::Airc::accept_webrtc_offers`] on registry signals.
    pub const ANSWERING: Self = Self {
        answers_registry_offers: true,
    };

    /// Serde skip predicate: an undeclared rendezvous is not written.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

type SeenKey = (PeerId, Uuid, &'static str, u64);

/// Canonical bytes a signal signs: fixed-width ids, a kind tag, then the message
/// fields length-prefixed so no field can absorb another's bytes.
fn challenge_bytes(
    from: PeerId,
    to: PeerId,
    message: &SignalingMessage,
    issued_at_ms: u64,
) -> Vec<u8> {
    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    let mut out = Vec::new();
    out.extend_from_slice(from.as_uuid().as_bytes());
    out.extend_from_slice(to.as_uuid().as_bytes());
    out.extend_from_slice(&issued_at_ms.to_be_bytes());
    field(&mut out, message.kind_str().as_bytes());
    out.extend_from_slice(message.session_id().as_bytes());
    match message {
        SignalingMessage::Offer { sdp, .. } | SignalingMessage::Answer { sdp, .. } => {
            field(&mut out, sdp.as_bytes());
        }
        SignalingMessage::IceCandidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
            ..
        } => {
            field(&mut out, candidate.as_bytes());
            field(&mut out, sdp_mid.as_deref().unwrap_or_default().as_bytes());
            out.push(u8::from(sdp_mid.is_some()));
            out.push(u8::from(sdp_mline_index.is_some()));
            out.extend_from_slice(&sdp_mline_index.unwrap_or_default().to_be_bytes());
        }
    }
    out
}

/// Per-handle state of the registry carrier: what this node has posted, what it
/// has verified from peers, and which dials are running.
pub(crate) struct GistSignalState {
    /// The current session's signals posted to each peer (one handshake per pair at a time): its
    /// description first, then the candidates trickled after it.
    outbox: Mutex<HashMap<PeerId, Vec<SignedSignal>>>,
    /// Peers that declared they answer registry-carried offers, with the heartbeat of the beacon
    /// that said so.
    answerers: Mutex<HashMap<PeerId, u64>>,
    inbound: broadcast::Sender<SignedSignal>,
    seen: Mutex<SeenRing>,
    /// Woken when the outbox changes, so the registry loop publishes at once.
    wake: Arc<Notify>,
    /// Peers with a handshake task running, dialing or answering (at most one each).
    handshaking: Mutex<HashSet<PeerId>>,
}

#[derive(Default)]
struct SeenRing {
    order: VecDeque<SeenKey>,
    members: HashSet<SeenKey>,
}

impl SeenRing {
    /// True when `key` is new (and now remembered).
    fn insert(&mut self, key: SeenKey) -> bool {
        if !self.members.insert(key) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.members.remove(&old);
            }
        }
        true
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Default for GistSignalState {
    fn default() -> Self {
        Self {
            outbox: Mutex::new(HashMap::new()),
            answerers: Mutex::new(HashMap::new()),
            inbound: broadcast::channel(INBOUND_CAPACITY).0,
            seen: Mutex::new(SeenRing::default()),
            wake: Arc::new(Notify::new()),
            handshaking: Mutex::new(HashSet::new()),
        }
    }
}

impl GistSignalState {
    /// Post `signal` for its recipient and wake the registry loop. A description (offer or answer)
    /// starts a new session for that peer and replaces the previous session's signals; a candidate
    /// joins its own session's list. A candidate of any other session is stale and not posted.
    fn post(&self, signal: SignedSignal) {
        {
            let mut outbox = locked(&self.outbox);
            let list = outbox.entry(signal.to).or_default();
            match &signal.message {
                SignalingMessage::Offer { .. } | SignalingMessage::Answer { .. } => {
                    list.clear();
                    list.push(signal);
                }
                SignalingMessage::IceCandidate { .. } => {
                    let current = list.first().map(|held| held.message.session_id());
                    if current.is_none_or(|session| session == signal.message.session_id())
                        && !list.contains(&signal)
                    {
                        list.push(signal);
                    }
                }
            }
        }
        self.wake.notify_one();
    }

    /// Record what a beacon of `peer` at `heartbeat_ms` declared. Only a strictly newer beacon
    /// withdraws a declaration: copies of the peer's beacon that other nodes republish carry its
    /// heartbeat but not the declaration (an older build drops the field, a current one rebuilds
    /// the copy from its presence snapshot), and a reader that met one flipped the peer to "does not
    /// answer", so nobody offered it a channel (rendezvous test, 1 run in 4). A peer that really
    /// stops answering says so on its next heartbeat.
    fn record_rendezvous(&self, peer: PeerId, declared: WebRtcRendezvous, heartbeat_ms: u64) {
        let mut answerers = locked(&self.answerers);
        match (
            declared.answers_registry_offers,
            answerers.get(&peer).copied(),
        ) {
            (true, held) => {
                answerers.insert(
                    peer,
                    held.map_or(heartbeat_ms, |held| held.max(heartbeat_ms)),
                );
            }
            (false, Some(held)) if heartbeat_ms > held => {
                answerers.remove(&peer);
            }
            (false, Some(_) | None) => {}
        }
    }

    /// Whether `peer` declared that it answers registry-carried offers.
    pub(crate) fn answers_registry_offers(&self, peer: PeerId) -> bool {
        locked(&self.answerers).contains_key(&peer)
    }

    /// Signals to carry in this node's beacon. Drops the entry of every peer whose
    /// channel is open and every entry past its lifetime.
    fn take_beacon_signals(&self, open: &HashSet<PeerId>, now_ms: u64) -> Vec<SignedSignal> {
        let mut outbox = locked(&self.outbox);
        outbox.retain(|peer, list| {
            list.retain(|signal| signal.check_lifetime(now_ms).is_ok());
            !open.contains(peer) && !list.is_empty()
        });
        let mut peers: Vec<&PeerId> = outbox.keys().collect();
        peers.sort_by_key(|peer| peer.to_string());
        peers
            .into_iter()
            .flat_map(|peer| outbox[peer].iter().cloned())
            .collect()
    }

    /// Whether a handshake is waiting on the registry: some posted signal is
    /// still inside its lifetime. A channel opening clears its entry on the next
    /// publish, which also ends the fast cadence.
    fn has_pending(&self, now_ms: u64) -> bool {
        locked(&self.outbox)
            .values()
            .flatten()
            .any(|signal| signal.check_lifetime(now_ms).is_ok())
    }

    /// Record `signal` as seen; true when it was new.
    fn first_sight(&self, signal: &SignedSignal) -> bool {
        locked(&self.seen).insert(signal.dedupe_key())
    }

    /// Claim the single handshake slot for `peer`; false when one is already running.
    pub(crate) fn begin_handshake(&self, peer: PeerId) -> bool {
        locked(&self.handshaking).insert(peer)
    }

    pub(crate) fn end_handshake(&self, peer: PeerId) {
        locked(&self.handshaking).remove(&peer);
    }

    /// Ask the registry loop to publish now.
    pub(crate) fn wake_publish(&self) {
        self.wake.notify_one();
    }
}

impl Airc {
    /// Sign `message` for `to` and post it in this node's registry beacon.
    pub(crate) async fn post_gist_signal(
        &self,
        to: PeerId,
        message: SignalingMessage,
    ) -> Result<(), AircError> {
        let signal = SignedSignal::sign(
            &self.inner.identity.keypair,
            0,
            self.inner.identity.peer_id,
            to,
            message,
            crate::time::now_ms()?,
        );
        self.inner.gist_signals.post(signal);
        Ok(())
    }

    /// Verified signals addressed to this node that the registry carried in.
    pub(crate) fn subscribe_gist_signals(&self) -> broadcast::Receiver<SignedSignal> {
        self.inner.gist_signals.inbound.subscribe()
    }

    /// Woken whenever this node posts a signal; the registry loop publishes on it.
    pub fn webrtc_signal_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.gist_signals.wake)
    }

    /// Whether a handshake is waiting on the registry (drives the fast cadence).
    pub fn webrtc_handshake_pending(&self) -> bool {
        crate::time::now_ms()
            .map(|now_ms| self.inner.gist_signals.has_pending(now_ms))
            .unwrap_or(false)
    }

    /// Stamp this node's pending signals on its own beacon in `document`.
    pub(crate) async fn stamp_gist_signals(
        &self,
        document: &mut AccountRegistryDocument,
    ) -> Result<(), AircError> {
        self.prune_closed_webrtc_channels().await;
        let open: HashSet<PeerId> = self
            .inner
            .webrtc_channels
            .lock()
            .await
            .keys()
            .copied()
            .collect();
        let signals = self
            .inner
            .gist_signals
            .take_beacon_signals(&open, crate::time::now_ms()?);
        let self_id = self.inner.identity.peer_id;
        let now_ms = crate::time::now_ms()?;
        for beacon in &mut document.peers {
            if beacon.peer_id() == self_id {
                // The reader keeps the FRESHEST beacon per peer, ties going to the
                // newer document, and other nodes republish a stale copy of this
                // beacon at the same heartbeat (the coordinator advances it once a
                // minute). A beacon carrying a setup message must therefore be
                // strictly fresher than any copy: its publisher is alive, it is
                // publishing right now.
                if !signals.is_empty() {
                    beacon.presence.heartbeat_at_ms = beacon.presence.heartbeat_at_ms.max(now_ms);
                }
                beacon.signals = signals.clone();
                beacon.webrtc_rendezvous = WebRtcRendezvous::ANSWERING;
            }
        }
        Ok(())
    }

    /// Hand every signal in `beacon` addressed to this node to the handshake tasks,
    /// after verifying it against the sender's enrolled key. A refused signal is
    /// reported and skipped; it never reaches a handshake.
    pub(crate) fn import_gist_signals(&self, beacon: &AccountPeerBeacon, now_ms: u64) {
        let self_id = self.inner.identity.peer_id;
        if beacon.peer_id() != self_id {
            self.inner.gist_signals.record_rendezvous(
                beacon.peer_id(),
                beacon.webrtc_rendezvous,
                beacon.presence.heartbeat_at_ms,
            );
        }
        for signal in beacon.signals.iter().filter(|signal| signal.to == self_id) {
            match self.accept_gist_signal(beacon.peer_id(), signal, now_ms) {
                Ok(true) => {}
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    from = %beacon.peer_id(),
                    %error,
                    "refused a registry-carried WebRTC signal"
                ),
            }
        }
    }

    /// True when `signal` was new and delivered.
    fn accept_gist_signal(
        &self,
        beacon_owner: PeerId,
        signal: &SignedSignal,
        now_ms: u64,
    ) -> Result<bool, SignalError> {
        if signal.from != beacon_owner {
            return Err(SignalError::SenderIsNotBeaconOwner {
                claimed: signal.from,
                beacon: beacon_owner,
            });
        }
        signal.verify(&self.inner.registry)?;
        signal.check_lifetime(now_ms)?;
        if !self.inner.gist_signals.first_sight(signal) {
            return Ok(false);
        }
        // No receiver means no handshake task is listening; the signal was seen,
        // and an offerer's own deadline retires the attempt.
        let _ = self.inner.gist_signals.inbound.send(signal.clone());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Uuid {
        Uuid::from_u128(7)
    }

    fn offer(sdp: &str) -> SignalingMessage {
        SignalingMessage::Offer {
            session_id: session(),
            sdp: sdp.to_string(),
        }
    }

    struct Pair {
        registry: PeerKeyRegistry,
        keypair: PeerKeypair,
        from: PeerId,
        to: PeerId,
    }

    fn pair() -> Pair {
        let keypair = PeerKeypair::generate();
        let from = PeerId::new();
        let registry = PeerKeyRegistry::new();
        registry
            .enrol(from, 0, keypair.public_bytes())
            .expect("enrol signer");
        Pair {
            registry,
            keypair,
            from,
            to: PeerId::new(),
        }
    }

    /// what this catches: a signal the registry (untrusted) carried verifying
    /// only when untouched, so a gist cannot substitute the DTLS fingerprint
    /// inside the SDP, redirect the signal to another peer, or re-date it.
    #[test]
    fn a_signal_verifies_untouched_and_refuses_every_tamper() {
        let p = pair();
        let signal = SignedSignal::sign(&p.keypair, 0, p.from, p.to, offer("v=0 fp=aa"), 1_000);
        assert_eq!(signal.verify(&p.registry), Ok(()));

        let mut sdp = signal.clone();
        sdp.message = offer("v=0 fp=bb");
        assert_eq!(sdp.verify(&p.registry), Err(SignalError::BadSignature));

        let mut redirected = signal.clone();
        redirected.to = PeerId::new();
        assert_eq!(
            redirected.verify(&p.registry),
            Err(SignalError::BadSignature)
        );

        let mut redated = signal.clone();
        redated.issued_at_ms += 1;
        assert_eq!(redated.verify(&p.registry), Err(SignalError::BadSignature));

        let mut garbled = signal;
        garbled.signature = "AAAA".to_string();
        assert_eq!(
            garbled.verify(&p.registry),
            Err(SignalError::MalformedSignature)
        );
    }

    /// what this catches: accepting a signal from a peer this node never enrolled,
    /// or one signed by another key under an enrolled id.
    #[test]
    fn an_unenrolled_or_impersonating_sender_is_refused() {
        let p = pair();
        let stranger = PeerId::new();
        let signal = SignedSignal::sign(&p.keypair, 0, stranger, p.to, offer("x"), 1_000);
        assert_eq!(
            signal.verify(&p.registry),
            Err(SignalError::UnknownSigner(stranger))
        );

        let impostor =
            SignedSignal::sign(&PeerKeypair::generate(), 0, p.from, p.to, offer("x"), 1_000);
        assert_eq!(impostor.verify(&p.registry), Err(SignalError::BadSignature));
    }

    /// what this catches: a stale or far-future signal (a dead peer's old offer
    /// still sitting in the gist) being answered after a restart cleared the
    /// seen ring.
    #[test]
    fn a_signal_outside_its_lifetime_is_refused() {
        let p = pair();
        let signal = SignedSignal::sign(&p.keypair, 0, p.from, p.to, offer("x"), 1_000_000);
        let ttl = GIST_SIGNAL_TTL.as_millis() as u64;
        assert_eq!(signal.check_lifetime(1_000_000 + ttl), Ok(()));
        assert!(signal.check_lifetime(1_000_000 + ttl + 1).is_err());
        assert!(signal.check_lifetime(1_000_000 - ttl - 1).is_err());
    }

    /// what this catches: the outbox keeping a peer's entry after its channel
    /// opened (the fast cadence would never end), or keeping two entries per peer.
    #[test]
    fn the_outbox_holds_one_entry_per_peer_and_drops_it_when_the_channel_opens() {
        let p = pair();
        let state = GistSignalState::default();
        let first = SignedSignal::sign(&p.keypair, 0, p.from, p.to, offer("a"), 1_000);
        let second = SignedSignal::sign(&p.keypair, 0, p.from, p.to, offer("b"), 1_001);
        state.post(first);
        state.post(second.clone());
        assert!(state.has_pending(1_001));
        let none_open = HashSet::new();
        assert_eq!(state.take_beacon_signals(&none_open, 1_001), vec![second]);
        let open = HashSet::from([p.to]);
        assert!(state.take_beacon_signals(&open, 1_001).is_empty());
        assert!(!state.has_pending(1_001));
    }

    /// what this catches: a beacon written before signals existed failing to
    /// decode on a new reader, or a signal-less beacon growing a `signals` key
    /// that an old reader would have to ignore.
    #[test]
    fn a_beacon_without_signals_decodes_and_an_empty_one_is_not_written() {
        use crate::account_registry::AccountPeerBeacon;
        let p = pair();
        let spec = crate::registry::PeerSpec {
            peer_id: p.from,
            pubkey: p.keypair.public_bytes(),
        };
        let mut beacon = AccountPeerBeacon {
            presence: crate::coordinator::beacon_now(
                p.from,
                "/home/.airc".into(),
                Vec::new(),
                1,
                1_000,
            ),
            peer_spec: spec,
            endpoints: Vec::new(),
            endpoints_advertised_at_ms: None,
            endpoints_peer_id: None,
            signals: Vec::new(),
            webrtc_rendezvous: Default::default(),
        };
        let json = serde_json::to_string(&beacon).expect("encode");
        assert!(!json.contains("signals"), "{json}");
        let decoded: AccountPeerBeacon = serde_json::from_str(&json).expect("old document decodes");
        assert!(decoded.signals.is_empty());

        beacon.signals = vec![SignedSignal::sign(
            &p.keypair,
            0,
            p.from,
            p.to,
            offer("x"),
            1_000,
        )];
        let json = serde_json::to_string(&beacon).expect("encode");
        let decoded: AccountPeerBeacon = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded.signals, beacon.signals);
    }

    fn candidate(session: Uuid, text: &str) -> SignalingMessage {
        SignalingMessage::IceCandidate {
            session_id: session,
            candidate: text.to_string(),
            sdp_mid: Some("0".to_string()),
            sdp_mline_index: Some(0),
        }
    }

    /// what this catches: a trickled candidate replacing its own offer in the outbox (the peer
    /// would get a candidate without a description), or a new session's offer leaving the last
    /// session's candidates behind to be applied to the wrong connection.
    #[test]
    fn the_outbox_keeps_a_sessions_description_and_candidates_and_a_new_session_replaces_them() {
        let p = pair();
        let state = GistSignalState::default();
        let sign = |message| SignedSignal::sign(&p.keypair, 0, p.from, p.to, message, 1_000);
        let first = sign(offer("a"));
        let c1 = sign(candidate(session(), "candidate:1"));
        let c2 = sign(candidate(session(), "candidate:2"));
        state.post(first.clone());
        state.post(c1.clone());
        state.post(c2.clone());
        state.post(c1.clone());
        state.post(sign(candidate(Uuid::from_u128(99), "candidate:stale")));
        let none_open = HashSet::new();
        assert_eq!(
            state.take_beacon_signals(&none_open, 1_000),
            vec![first, c1, c2]
        );
        let next = sign(SignalingMessage::Offer {
            session_id: Uuid::from_u128(8),
            sdp: "b".to_string(),
        });
        state.post(next.clone());
        assert_eq!(state.take_beacon_signals(&none_open, 1_000), vec![next]);
        assert!(state
            .take_beacon_signals(&none_open, 1_000 + GIST_SIGNAL_TTL.as_millis() as u64 + 1)
            .is_empty());
    }

    /// what this catches: a dedupe key blind to the candidate, which would deliver the first
    /// candidate of a session and drop every later one, or a key that re-delivers the same
    /// candidate on every registry refresh.
    #[test]
    fn two_different_candidates_pass_dedupe_and_the_same_one_twice_does_not() {
        let p = pair();
        let state = GistSignalState::default();
        let sign = |text| {
            SignedSignal::sign(
                &p.keypair,
                0,
                p.from,
                p.to,
                candidate(session(), text),
                1_000,
            )
        };
        assert!(state.first_sight(&sign("candidate:1")));
        assert!(state.first_sight(&sign("candidate:2")));
        assert!(!state.first_sight(&sign("candidate:1")));
    }

    /// what this catches: a beacon from an airc that predates the declaration decoding as willing
    /// to answer (the dial would offer to it and hold the fast cadence for 150 s), or the
    /// declaration not surviving a round trip.
    #[test]
    fn a_beacon_without_the_declaration_decodes_as_not_declared() {
        let json = serde_json::json!({}).to_string();
        let old: WebRtcRendezvous = serde_json::from_str(&json).expect("empty decodes");
        assert!(!old.answers_registry_offers && old.is_default());
        let state = GistSignalState::default();
        let peer = PeerId::new();
        assert!(!state.answers_registry_offers(peer));
        state.record_rendezvous(peer, WebRtcRendezvous::ANSWERING, 100);
        assert!(state.answers_registry_offers(peer));
        state.record_rendezvous(peer, WebRtcRendezvous::default(), 101);
        assert!(!state.answers_registry_offers(peer));
    }

    /// what this catches: the 1-in-4 rendezvous hang. Another node's republished copy of a peer's
    /// beacon (same heartbeat, declaration dropped) flipped the peer to "does not answer", so the
    /// lower node never offered. Only a strictly newer beacon may withdraw the declaration.
    #[test]
    fn a_copy_at_the_same_heartbeat_cannot_withdraw_a_declaration() {
        let state = GistSignalState::default();
        let peer = PeerId::new();
        state.record_rendezvous(peer, WebRtcRendezvous::ANSWERING, 100);
        state.record_rendezvous(peer, WebRtcRendezvous::default(), 100);
        state.record_rendezvous(peer, WebRtcRendezvous::default(), 99);
        assert!(state.answers_registry_offers(peer));
        state.record_rendezvous(peer, WebRtcRendezvous::default(), 101);
        assert!(!state.answers_registry_offers(peer));
    }
}
