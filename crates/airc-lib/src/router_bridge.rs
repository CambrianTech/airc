//! Inbound-frame delivery into the daemon's owner-core router
//! (card 4132f48c — the store-split fix).
//!
//! ## The split this closes
//!
//! The daemon process owns embedded `Airc` handles for its LAN
//! listener (account-registry glue) and its outbound route-discovery
//! dials. Before this module, an inbound LAN frame was ingested by
//! `append_received_frame` into that handle's **SDK store** (the
//! `events` table of `~/.airc/events.sqlite`) and fanned out only on
//! that handle's private in-process broadcast. Nothing reached the
//! daemon's [`EventRouter`] — but the router IS the transcript every
//! operator scope actually reads: `airc inbox` / `airc msg` /
//! monitors attach to the machine-singular daemon and page or stream
//! the router's hot ring + durable tier (`bus_events`). Result: the
//! frame was durable, acked (post-#1155), and invisible to every
//! operator surface.
//!
//! ## The mechanism (mirrors local delivery)
//!
//! A local `airc msg` propagates across scopes on one machine by ONE
//! mechanism: `Request::Send`/`Publish` → `router.publish` → hot ring,
//! live fan-out to attached scopes, write-behind to the machine
//! ORM. This module gives inbound transport frames the SAME path:
//! the daemon installs a [`RouterInboundBridge`] as the
//! [`InboundFrameSink`] of its transport-owning handles, and
//! `append_received_frame` hands every received frame to the bridge
//! INSTEAD of the handle's scope store. Fan-out at delivery, no
//! per-scope copies, one durable transcript per machine (§3.3).
//!
//! ## Delivery contract
//!
//! Inbound frames retain their explicit delivery-class header. Transient
//! classes use the router's live delivery path without a durable ORM write;
//! legacy frames without the header remain durable. An unknown explicit class
//! fails delivery before publication rather than silently becoming history.
//! This bridge does not enable outbound transient forwarding or carry missing
//! coalescing keys across the wire.
//!
//! ## No double delivery
//!
//! The router's [`EventRouter::publish_if_new`] is idempotent on the
//! sender-minted `event_id`: the same frame arriving on two LAN links
//! (listener + dialer handles), or a wire echo of an event a local
//! scope already published through the router, publishes exactly
//! once. Cursor coherence is free: bridged events receive owner-
//! assigned `(epoch, counter)` seqs exactly like local publishes, so
//! subscription cursors stay monotonic per the router's total order.
//!
//! ## Truthful delivery acks (extends card 39d37629)
//!
//! With a sink installed, "delivered" means: published into the
//! router (visible to every scope subscribed to the channel) AND at
//! least one scope on this machine has the channel bound (presence
//! beacons in the coordinator store). A frame on a channel no scope
//! binds is still published durably (no data loss; a later subscriber
//! replays it) but is acked `undeliverable{unknown_channel}` and
//! diagnosed loudly — exactly the #1155 posture, upgraded from
//! "bound in the receiving handle's scope" to "bound by any scope the
//! machine serves".

use std::sync::Arc;

use airc_bus::envelope::{Kind, Target};
use airc_bus::{EventRouter, PublishIfNew};
use airc_core::transcript::MentionTarget;
use airc_core::RoomId;
use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSink, StderrJsonDiagnosticSink,
};
use airc_protocol::{Frame, FrameKind};
use airc_store::EventStore;
use async_trait::async_trait;

use crate::coordinator::{self, CoordinatorConfig};
use crate::subscriptions::derive_room_id;
use crate::time;

/// Verdict of an [`InboundFrameSink::deliver`] call. This is the
/// persistence decision the delivery ack (card 39d37629) reports when
/// a sink owns inbound delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundDeliveryVerdict {
    /// The frame is (or already was) in the machine transcript every
    /// subscribed scope reads, and at least one scope binds the
    /// channel.
    Delivered,
    /// Delivered — but under a LOCAL channel that differs from the one
    /// the frame was addressed to. The sender's identity-scoped channel
    /// derivation diverged from ours (its mesh identity forked onto a
    /// fallback, e.g. `local:unknown-host:unknown-user` on a Windows
    /// box where gh was unreachable), and the frame carried the human
    /// channel NAME (`HEADER_AIRC_CHANNEL_NAME`), which derives — under
    /// THIS machine's identity — to a room a local scope binds. Carries
    /// the local `RoomId` the frame actually landed in, so the
    /// transport layer's fan-out + delivery ack stay truthful.
    DeliveredRemapped(RoomId),
    /// Durably stored, but no scope on this machine has the frame's
    /// channel bound — no transcript surface will show it until one
    /// does. Reported as `undeliverable{unknown_channel}`.
    UnknownChannel,
    /// The frame could not be made durable/visible. Reported as
    /// `undeliverable{persist_failed}`.
    Failed(String),
}

/// Where a daemon host routes inbound transport frames. When a sink
/// is installed on an [`crate::Airc`] handle
/// ([`crate::Airc::set_inbound_frame_sink`]), the transport ingest
/// hands every received frame here INSTEAD of appending it to the
/// handle's scope store; the verdict is the persistence decision the
/// delivery ack reports.
#[async_trait]
pub trait InboundFrameSink: Send + Sync {
    async fn deliver(&self, frame: &Frame) -> InboundDeliveryVerdict;

    /// Durable room bindings served by this owner, including quiet scopes.
    /// An inbound-only adapter must report unavailable, never an empty history.
    async fn backfill_channels(&self) -> Result<Vec<RoomId>, String> {
        Err("inbound sink does not expose owner history".to_string())
    }

    /// Read a bounded page from the same owner that receives inbound frames.
    /// `before` is an opaque position returned by this owner's prior page.
    async fn backfill_page(
        &self,
        _channel: RoomId,
        _before: Option<airc_bus::Cursor>,
        _limit: usize,
    ) -> Result<Vec<Arc<airc_bus::Envelope>>, String> {
        Err("inbound sink does not expose owner history".to_string())
    }

    /// The store that holds this owner's transcript. Backfill keeps its history
    /// generation and its coverage maps there and nowhere else, so replacing the
    /// transcript replaces them with it. `None`: this sink owns no history.
    fn history_store(&self) -> Option<Arc<dyn EventStore>> {
        None
    }
}

/// The production sink: delivers inbound frames into the daemon's
/// [`EventRouter`] — the same fan-out + durable tier local sends use.
pub struct RouterInboundBridge {
    router: EventRouter,
    coordinator_store: Arc<dyn EventStore>,
    diag_sink: Arc<dyn DiagnosticSink>,
    /// Self-healing join: the machine's LOCAL account-registry cache
    /// (`SqliteAccountRegistryStore` over the same events.sqlite in
    /// production). When an inbound frame's channel is unbound, the
    /// bridge consults this for the account's KNOWN channels and
    /// re-binds from the registry's beacons instead of silently
    /// store-and-dropping (the "blind room"). `None` (tests, embedded
    /// handles without a rendezvous) keeps the plain unknown-channel
    /// verdict.
    account_registry: Option<Arc<dyn crate::account_registry::AccountRegistryStore>>,
    /// The rooms some scope binds, as last read from the beacons. Every inbound frame asks
    /// "is this channel bound", and the answer used to re-read every beacon from SQLite
    /// per frame: about 150% CPU through a post-restart backfill on IntelMac (card 50bd2e1a).
    bound: std::sync::Mutex<BoundRooms>,
}

/// How long a bound room is trusted without re-reading the beacons. A miss is never
/// trusted: it always re-reads, so a channel subscribed a moment ago is never reported
/// unbound. Only a REMOVED subscription can read as bound for this long, and its frames
/// are durable either way.
const BOUND_ROOMS_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// The bound-room set the bridge answers from, with when it was read. Pure, so the rule
/// (a fresh hit answers, a miss or an old read re-reads) is testable without beacons.
#[derive(Default)]
struct BoundRooms {
    read: Option<(std::time::Instant, Arc<std::collections::HashSet<RoomId>>)>,
}

impl BoundRooms {
    /// `Some(true)` when a fresh read holds `channel`; `None` when the beacons must be
    /// re-read (no read yet, an old read, or `channel` absent: a miss is never trusted).
    fn answer(&self, channel: RoomId, now: std::time::Instant) -> Option<bool> {
        let (at, rooms) = self.read.as_ref()?;
        (now.duration_since(*at) < BOUND_ROOMS_TTL && rooms.contains(&channel)).then_some(true)
    }

    fn store(&mut self, rooms: Arc<std::collections::HashSet<RoomId>>, now: std::time::Instant) {
        self.read = Some((now, rooms));
    }
}

impl RouterInboundBridge {
    /// `router` and `coordinator_store` are the daemon's own (the
    /// owner-core engine and the machine coordinator store its
    /// presence beacons live in).
    pub fn new(router: EventRouter, coordinator_store: Arc<dyn EventStore>) -> Self {
        Self {
            router,
            coordinator_store,
            diag_sink: Arc::new(StderrJsonDiagnosticSink),
            account_registry: None,
            bound: std::sync::Mutex::new(BoundRooms::default()),
        }
    }

    /// Replace the diagnostic sink (tests assert emissions instead of
    /// scraping stderr — same pattern as `Airc::set_diagnostic_sink`).
    #[must_use]
    pub fn with_diagnostic_sink(mut self, sink: Arc<dyn DiagnosticSink>) -> Self {
        self.diag_sink = sink;
        self
    }

    /// Attach the machine's local account-registry cache so
    /// unknown-channel frames can auto-rebind (self-healing join). See
    /// [`Self::try_rebind_known_channel`].
    #[must_use]
    pub fn with_account_registry(
        mut self,
        registry: Arc<dyn crate::account_registry::AccountRegistryStore>,
    ) -> Self {
        self.account_registry = Some(registry);
        self
    }

    /// Does any scope on this machine bind `channel`? Source of truth:
    /// presence beacons in the coordinator store — every scope's
    /// `join`/`ensure_join_context` publishes its subscribed channel
    /// names there. Stale beacons count: a subscription is durable
    /// scope state, and a quiet scope still reads its transcript later.
    async fn channel_has_subscribed_scope(&self, channel: RoomId) -> Result<bool, String> {
        let now = std::time::Instant::now();
        // bound first, so the guard drops at the semicolon, never held into an await; a
        // poisoned lock only means a re-read
        let cached = self.bound.lock().ok().and_then(|b| b.answer(channel, now));
        if let Some(answer) = cached {
            return Ok(answer);
        }
        let rooms: Arc<std::collections::HashSet<RoomId>> = Arc::new(
            self.subscribed_scope_channels()
                .await?
                .into_iter()
                .collect(),
        );
        let bound = rooms.contains(&channel);
        if let Ok(mut cache) = self.bound.lock() {
            cache.store(rooms, now);
        }
        Ok(bound)
    }

    async fn subscribed_scope_snapshot(&self) -> Result<coordinator::CoordinatorSnapshot, String> {
        let cached = crate::mesh_identity::resolve(self.coordinator_store.as_ref())
            .await
            .map_err(|e| format!("mesh identity: {e}"))?;
        let identity = cached.as_mesh_identity();
        let now_ms = time::now_ms().map_err(|e| format!("clock: {e}"))?;
        coordinator::snapshot_store(
            self.coordinator_store.as_ref(),
            &identity,
            &CoordinatorConfig::default(),
            now_ms,
        )
        .await
        .map_err(|e| format!("beacon snapshot: {e}"))
    }

    async fn subscribed_scope_channels(&self) -> Result<Vec<RoomId>, String> {
        let snapshot = self.subscribed_scope_snapshot().await?;
        let mut channels: Vec<_> = snapshot
            .live
            .iter()
            .chain(snapshot.stale.iter())
            .flat_map(|beacon| beacon.subscribed_channels.iter())
            .map(|name| derive_room_id(&snapshot.mesh_identity, name))
            .collect();
        channels.sort_by_key(|channel| channel.0);
        channels.dedup();
        Ok(channels)
    }

    /// Self-healing join — the "blind room" heal (M5↔bigmama decay
    /// mode #5: a frame from a connected peer landed durably but
    /// `#general` resolved to unknown_channel, stored and never
    /// surfaced).
    ///
    /// When no scope binds `channel`, ask the account registry's local
    /// cache whether the ACCOUNT knows it (a channel name in the
    /// merged document, or any beacon subscribing it, derives to this
    /// `RoomId`). If so, re-publish the registry's subscribing
    /// presence beacons into the coordinator store — restoring the
    /// durable binding that a drained/wiped beacon table lost — then
    /// re-check. LOUD either way: the rebind emits
    /// [`DiagnosticCode::UnknownChannelRebound`]; a channel the
    /// account does not know falls through to the existing
    /// unknown-channel diagnostics.
    ///
    /// Returns `true` iff the channel is bound after the heal.
    async fn try_rebind_known_channel(&self, channel: RoomId) -> bool {
        let Some(registry) = &self.account_registry else {
            return false;
        };
        let Ok(cached) = crate::mesh_identity::resolve(self.coordinator_store.as_ref()).await
        else {
            // Identity unreadable was already diagnosed by the bound
            // check; nothing further to add here.
            return false;
        };
        let identity = cached.as_mesh_identity();
        let document = match registry.refresh(&identity).await {
            Ok(Some(document)) => document,
            Ok(None) => return false,
            Err(error) => {
                self.diag_sink.emit(
                    DiagnosticEvent::warn(
                        DiagnosticComponent::Subscriber,
                        DiagnosticCode::FrameUndeliverable,
                        "account-registry cache unreadable while healing an unbound channel",
                    )
                    .with_field("channel", channel)
                    .with_field("error", error.to_string()),
                );
                return false;
            }
        };
        // Does the account know this channel? Check the document's
        // channel union AND every beacon's subscription list (belt and
        // braces — older documents may carry one but not the other).
        let Some(name) = document
            .channels
            .iter()
            .chain(
                document
                    .peers
                    .iter()
                    .flat_map(|peer| peer.presence.subscribed_channels.iter()),
            )
            .find(|name| derive_room_id(&identity, name) == channel)
            .cloned()
        else {
            return false;
        };
        // Re-bind: republish every registry beacon that subscribes the
        // channel into the coordinator store (idempotent upsert — the
        // exact write `join`'s publish_presence does).
        let mut rebound = 0usize;
        for peer in &document.peers {
            if !peer.presence.subscribed_channels.contains(&name) {
                continue;
            }
            match coordinator::publish_store(
                self.coordinator_store.as_ref(),
                &identity,
                &peer.presence,
            )
            .await
            {
                Ok(()) => rebound += 1,
                Err(error) => {
                    self.diag_sink.emit(
                        DiagnosticEvent::warn(
                            DiagnosticComponent::Subscriber,
                            DiagnosticCode::FrameUndeliverable,
                            "could not republish a registry beacon while healing an \
                             unbound channel",
                        )
                        .with_field("channel", channel)
                        .with_field("peer", peer.presence.peer_id)
                        .with_field("error", error.to_string()),
                    );
                }
            }
        }
        if rebound == 0 {
            return false;
        }
        self.diag_sink.emit(
            DiagnosticEvent::warn(
                DiagnosticComponent::Subscriber,
                DiagnosticCode::UnknownChannelRebound,
                "inbound frame's channel had NO bound scope, but the account registry \
                 knows it — re-bound from the registry's beacons so the room is no \
                 longer blind",
            )
            .with_field("channel", channel)
            .with_field("channel_name", name.as_str())
            .with_field("rebound_beacons", rebound),
        );
        // The verdict must stay honest: only claim Delivered if the
        // re-published beacons actually bind the channel now.
        matches!(self.channel_has_subscribed_scope(channel).await, Ok(true))
    }

    /// Self-healing join — cross-machine NAME reconvergence (the
    /// M5↔bigmama blind-room root cause). Channel UUIDs derive from
    /// `(mesh_identity, name)`; when the sender's identity resolution
    /// forked (gh unreachable → `local:<host>:<user>` fallback), its
    /// room UUID diverges from ours and every frame it sends dies here
    /// as unknown_channel — while the SAME room, by name, is bound by
    /// local scopes. When the addressed channel binds no local scope
    /// but the frame carries [`airc_protocol::HEADER_AIRC_CHANNEL_NAME`],
    /// re-derive the room under THIS machine's identity; if that local
    /// channel is bound (directly, or after the registry rebind heal),
    /// deliver there — LOUDLY ([`DiagnosticCode::ChannelNameReconverged`]).
    ///
    /// Trust posture: the name is a heal HINT from an already
    /// authenticated, enrolled-account peer, consulted ONLY when the
    /// addressed UUID binds nothing — a bound channel is never
    /// re-routed.
    ///
    /// Returns the local `RoomId` to deliver under, or `None` when no
    /// honest reconvergence exists.
    async fn reconverge_by_name(&self, frame: &Frame, addressed: RoomId) -> Option<RoomId> {
        let raw = frame
            .envelope
            .headers
            .get(airc_protocol::HEADER_AIRC_CHANNEL_NAME)?;
        let name = crate::subscriptions::ChannelName::new(raw.clone()).ok()?;
        let cached = crate::mesh_identity::resolve(self.coordinator_store.as_ref())
            .await
            .ok()?;
        let identity = cached.as_mesh_identity();
        let local = derive_room_id(&identity, &name);
        if local == addressed {
            // Same derivation — the channel is genuinely unbound here,
            // not diverged; the registry rebind path owns that case.
            return None;
        }
        let bound = matches!(self.channel_has_subscribed_scope(local).await, Ok(true))
            || self.try_rebind_known_channel(local).await;
        if !bound {
            return None;
        }
        self.diag_sink.emit(
            DiagnosticEvent::warn(
                DiagnosticComponent::Subscriber,
                DiagnosticCode::ChannelNameReconverged,
                "inbound frame's channel UUID binds NO local scope, but its channel \
                 NAME derives — under this machine's identity — to a bound room; \
                 delivered there. The SENDING machine's mesh identity has diverged \
                 from the account identity (likely gh unreachable there) and should \
                 be fixed",
            )
            .with_field("addressed_channel", addressed)
            .with_field("local_channel", local)
            .with_field("channel_name", name.as_str())
            .with_field("sender", frame.envelope.sender),
        );
        Some(local)
    }
}

/// Local binding state of an inbound frame's channel, resolved BEFORE
/// publish so a name-reconverged frame lands in the room a scope
/// actually reads. `Unknown` carries the beacon-read error for the
/// loud verdict path.
enum ChannelBinding {
    Bound,
    Unbound,
    Unknown(String),
}

#[async_trait]
impl InboundFrameSink for RouterInboundBridge {
    async fn backfill_channels(&self) -> Result<Vec<RoomId>, String> {
        self.subscribed_scope_channels().await
    }

    async fn backfill_page(
        &self,
        channel: RoomId,
        before: Option<airc_bus::Cursor>,
        limit: usize,
    ) -> Result<Vec<Arc<airc_bus::Envelope>>, String> {
        if !self.channel_has_subscribed_scope(channel).await? {
            return Err(format!(
                "owner has no subscribed scope for channel {channel}"
            ));
        }
        self.router
            .durable_tail_before(channel, before, limit)
            .await
            .map_err(|error| format!("owner history: {error}"))
    }

    fn history_store(&self) -> Option<Arc<dyn EventStore>> {
        Some(Arc::clone(&self.coordinator_store))
    }

    async fn deliver(&self, frame: &Frame) -> InboundDeliveryVerdict {
        let mut env = match bus_envelope_for_inbound(frame) {
            Ok(env) => env,
            Err(error) => return InboundDeliveryVerdict::Failed(error),
        };
        let event_id = frame.envelope.event_id;
        let addressed = frame.envelope.channel;
        // Resolve the local binding BEFORE publish so a name-
        // reconverged frame lands in the transcript of the room a
        // local scope actually reads — never in a ghost channel.
        let binding = match self.channel_has_subscribed_scope(addressed).await {
            Ok(true) => ChannelBinding::Bound,
            Ok(false) => ChannelBinding::Unbound,
            Err(error) => ChannelBinding::Unknown(error),
        };
        let remapped = match binding {
            // A bound channel is never re-routed — the name header is
            // a heal hint, not addressing authority.
            ChannelBinding::Unbound => self.reconverge_by_name(frame, addressed).await,
            ChannelBinding::Bound | ChannelBinding::Unknown(_) => None,
        };
        if let Some(local) = remapped {
            env.channel = local;
            // Keep a room mention coherent with the delivery channel
            // (room mentions round-trip as `room:<uuid>` endpoints).
            if frame.envelope.target == MentionTarget::Room(addressed) {
                env.target = Target::Endpoint(format!("room:{}", local.as_uuid()));
            }
        }
        // Card 1998f6cb: attach the verified link origin so the
        // router's outbound forward sink (when installed) never
        // echoes this frame back over the link it arrived on.
        let origin = crate::transport::link_origin(frame);
        match self.router.publish_if_new_from(env, Some(origin)).await {
            // Duplicate IS delivered: the existing copy stands, so the
            // ack stays truthful and the second LAN link's copy never
            // double-fans-out.
            Ok(PublishIfNew::Published(_)) | Ok(PublishIfNew::Duplicate) => match binding {
                ChannelBinding::Bound => InboundDeliveryVerdict::Delivered,
                ChannelBinding::Unbound => {
                    if let Some(local) = remapped {
                        // Name reconvergence already proved (and, when
                        // needed, rebound) the local binding — and the
                        // frame was PUBLISHED under it.
                        InboundDeliveryVerdict::DeliveredRemapped(local)
                    } else if self.try_rebind_known_channel(addressed).await {
                        // Self-healing join: before concluding "stored
                        // but blind", try re-binding from the account
                        // registry's known channels (decay mode #5).
                        InboundDeliveryVerdict::Delivered
                    } else {
                        InboundDeliveryVerdict::UnknownChannel
                    }
                }
                ChannelBinding::Unknown(error) => {
                    // Can't read the beacon set ⇒ can't honestly
                    // claim a subscribed scope will see it. Loud,
                    // then the unknown-channel verdict (the frame
                    // IS durable in the router — `persist_failed`
                    // would be the lie here).
                    self.diag_sink.emit(
                        DiagnosticEvent::error(
                            DiagnosticComponent::Subscriber,
                            DiagnosticCode::FrameUndeliverable,
                            "beacon set unreadable while concluding inbound delivery",
                        )
                        .with_field("event_id", event_id)
                        .with_field("channel", addressed)
                        .with_field("error", error),
                    );
                    InboundDeliveryVerdict::UnknownChannel
                }
            },
            Err(error) => InboundDeliveryVerdict::Failed(format!("router publish: {error}")),
        }
    }
}

/// Project an inbound transport [`Frame`] onto the owner-core envelope
/// shape — the exact inverse pairing of the daemon's IPC publish path
/// (`airc-daemon::handlers::publish_envelope` + the SDK's
/// `daemon_send_frame`), so a bridged LAN frame and a locally published
/// frame of the same content are indistinguishable to readers.
///
/// The sender-minted `event_id` is preserved: it is the dedup key in
/// [`EventRouter::publish_if_new`] and the identity the delivery ack
/// (`ack.for_event`) refers to. `seq`/`occurred_at_ms` are owner-
/// stamped at publish, exactly like local sends.
pub(crate) fn bus_envelope_for_inbound(
    frame: &Frame,
) -> Result<airc_bus::envelope::Envelope, String> {
    let delivery = crate::publish::delivery_class_from_header(
        frame
            .envelope
            .headers
            .get(airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS)
            .map(String::as_str),
    )?;
    let payload = frame
        .envelope
        .body
        .as_ref()
        .map(airc_core::Body::to_payload)
        .unwrap_or_default();
    let kind = match frame.kind {
        FrameKind::Message => Kind::Message,
        FrameKind::Event => Kind::Event,
        FrameKind::Receipt => Kind::Receipt,
        FrameKind::Control => Kind::Control,
        FrameKind::Command => Kind::Command,
        FrameKind::CommandResult => Kind::CommandResult,
        FrameKind::Addressed => {
            return Err("an addressed frame never enters the bus".to_string());
        }
    };
    if frame.envelope.channel == airc_protocol::addressed::addressed_channel() {
        return Err("the addressed channel never enters the bus".to_string());
    }
    let mut env = airc_bus::envelope::Envelope::new(
        frame.envelope.channel,
        (frame.envelope.sender, frame.envelope.sender_client),
        kind,
        delivery,
        bytes::Bytes::from(payload),
    );
    env.event_id = frame.envelope.event_id;
    // Mirrors `From<MentionTarget> for IpcTarget` (airc-ipc
    // sdk_conversions): room mentions round-trip as `room:<uuid>`
    // endpoints, which `target_to_mention` parses back.
    env.target = match frame.envelope.target {
        MentionTarget::All => Target::All,
        MentionTarget::Peer(peer) => Target::Peer(peer),
        MentionTarget::Room(room) => Target::Endpoint(format!("room:{}", room.as_uuid())),
    };
    env.correlation_id = frame.envelope.reply_to.map(|id| id.as_uuid());
    env.coalesce_key = crate::daemon::coalesce_key_of(&frame.envelope.headers);
    env.headers = frame.envelope.headers.clone();
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_bus::{
        DeliveryClass, Filter, InMemoryDurableSink, InMemoryEpochStore, ManualClock, RouterConfig,
        SeqSource,
    };
    use airc_core::{Body, EventId, Headers, PeerId};
    use airc_protocol::{Envelope as ProtoEnvelope, Signature};

    fn frame(channel: RoomId, event_id: EventId) -> Frame {
        Frame {
            kind: FrameKind::Message,
            envelope: ProtoEnvelope {
                event_id,
                sender: PeerId::new(),
                sender_client: airc_core::ClientId::new(),
                channel,
                target: MentionTarget::All,
                lamport: 7,
                occurred_at_ms: 1_000,
                reply_to: None,
                headers: Headers::new(),
                body: Some(Body::text("bridged")),
                media: Vec::new(),
                signature: Signature::Unsigned,
            },
        }
    }

    #[test]
    fn inbound_projection_preserves_identity_and_payload() {
        let channel = RoomId::new();
        let event_id = EventId::new();
        let f = frame(channel, event_id);
        let env = bus_envelope_for_inbound(&f).expect("legacy durable frame");
        assert_eq!(env.event_id, event_id, "sender-minted id must survive");
        assert_eq!(env.channel, channel);
        assert_eq!(env.kind, Kind::Message);
        assert_eq!(env.delivery, DeliveryClass::Durable);
        let body = Body::from_payload(&env.payload).expect("payload round-trips");
        assert_eq!(body, Body::text("bridged"));
    }

    // Regression for 5134db66: a remote transient payload must reach live
    // subscribers without becoming an ORM row. The final durable publication
    // is a write-behind barrier, so this does not rely on sleeping for writes.
    #[tokio::test]
    async fn inbound_transient_classes_stay_off_the_durable_sink() {
        use futures::StreamExt;
        let sink = Arc::new(InMemoryDurableSink::new());
        let router = EventRouter::new(
            RouterConfig::default(),
            Arc::new(ManualClock::new(1000)),
            Arc::new(SeqSource::start_at_counter(&InMemoryEpochStore::new(), 0)),
            sink.clone(),
        );
        let channel = RoomId::new();
        let stream = router.subscribe(Filter::channel(channel), None);
        futures::pin_mut!(stream);
        for delivery in [
            DeliveryClass::EphemeralLatest,
            DeliveryClass::EphemeralWindow,
            DeliveryClass::RequestResponse,
            DeliveryClass::StreamChunk,
            DeliveryClass::Durable,
        ] {
            let mut f = frame(channel, EventId::new());
            f.envelope.headers.insert(
                airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS.to_string(),
                crate::publish::delivery_class_header_value(delivery).to_string(),
            );
            let env = bus_envelope_for_inbound(&f).expect("known class");
            assert_eq!(env.delivery, delivery);
            router.publish_if_new(env).await.expect("publish ingress");
            let received = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                .await
                .expect("live delivery")
                .expect("subscriber open");
            assert_eq!(received.event_id, f.envelope.event_id);
            assert_eq!(received.delivery, delivery);
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while sink.len(channel) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("durable barrier reached sink");
        assert_eq!(
            sink.len(channel),
            1,
            "only the durable control is persisted"
        );
    }

    // An explicit unsupported class must fail before any publish, including an
    // empty header. Missing headers alone retain the legacy durable contract.
    #[test]
    fn inbound_unknown_delivery_is_rejected() {
        for value in ["", "future_class", "Durable"] {
            let mut f = frame(RoomId::new(), EventId::new());
            f.envelope.headers.insert(
                airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS.to_string(),
                value.to_string(),
            );
            assert!(bus_envelope_for_inbound(&f).is_err());
        }
    }

    // what this catches (card 50bd2e1a): the per-frame beacon re-read coming back, or a
    // cache that reports a just-subscribed room unbound. A fresh read answers its hits; a
    // miss and an old read both send the bridge back to the beacons.
    #[test]
    fn a_bound_room_is_answered_from_a_fresh_read_and_a_miss_always_rereads() {
        let bound = RoomId::new();
        let other = RoomId::new();
        let t0 = std::time::Instant::now();
        let mut rooms = BoundRooms::default();
        assert_eq!(
            rooms.answer(bound, t0),
            None,
            "nothing read yet: read the beacons"
        );
        rooms.store(Arc::new([bound].into_iter().collect()), t0);
        assert_eq!(rooms.answer(bound, t0), Some(true), "a fresh hit answers");
        assert_eq!(
            rooms.answer(other, t0),
            None,
            "a miss is never trusted: a room subscribed since the read must be found"
        );
        assert_eq!(
            rooms.answer(bound, t0 + BOUND_ROOMS_TTL),
            None,
            "an old read is re-read"
        );
    }
}
