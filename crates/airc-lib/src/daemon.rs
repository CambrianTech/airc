//! Daemon-attached SDK mode.
//!
//! Consumers still use `Airc`; attach mode routes operations through the
//! daemon's typed IPC client. The daemon is the owner-core: it publishes
//! to its `EventRouter` and answers reads from the router (hot ring +
//! SQLite durable tier). Events cross the IPC boundary as opaque
//! **airc-wire bytes** (`airc_bus::Envelope`); this bridge decodes them
//! once and projects to the SDK's [`TranscriptEvent`] for consumers.
//!
//! Ordering: the owner-core order is the generational `(epoch, counter)`
//! seq. The SDK's `lamport`/`TranscriptCursor` is a single monotonic
//! `u64`, so we pack the seq losslessly — `epoch` in the high bits,
//! `counter` in the low [`COUNTER_BITS`]. This keeps `lamport` monotonic
//! (resume works) without a lamport→seq lossy shim.

use std::sync::Arc;

use airc_bus::envelope::{Envelope, Kind, Target};
use airc_core::{
    Body, MentionTarget, PeerId, RoomId, TranscriptCursor, TranscriptEvent, TranscriptKind,
};
use airc_ipc::codec::read_response_frame;
use airc_ipc::{
    AttachRequest, AttachStart, ChannelAttach, InboxRequest, IpcCursor, IpcDelivery, IpcKind,
    PeerIdentityCardRequest, PublishRequest, Response, RoomTipRequest, SendRequest,
};
use airc_protocol::FrameKind;
use tokio::sync::mpsc;

use crate::error::AircError;
use crate::publish::PublishReceipt;
use crate::room::Room;
use crate::stream::EventStream;
use crate::Airc;

/// Low bits of the packed `lamport` that hold the per-epoch counter; the
/// remaining high bits hold the epoch. 40 bits ⇒ ~1.1e12 events per
/// epoch and ~16.7M epochs (restarts) — neither realistically reachable.
//
// Re-exported from airc-ipc so the wire vocabulary and the SDK
// projection can never disagree on layout. Anyone reading
// `COUNTER_BITS` here gets the same value as the IPC From impls.
use airc_ipc::{COUNTER_BITS, COUNTER_MASK};

/// Reconnect backoff for a daemon attach stream that drops (daemon
/// restart / transient loss): start small, double, cap — so a long
/// outage doesn't hot-loop. On reconnect the subscription resumes
/// strictly after the last delivered cursor (durable gap replayed,
/// ephemeral correctly skipped).
const RECONNECT_BACKOFF_START_MS: u64 = 100;
const RECONNECT_BACKOFF_MAX_MS: u64 = 2_000;

/// Pack a generational `(epoch, counter)` seq into a single monotonic
/// `lamport`. Higher epoch ⇒ higher value; within an epoch, higher
/// counter ⇒ higher value — so the SDK's lamport ordering matches the
/// owner-core total order.
fn pack_seq(epoch: u64, counter: u64) -> u64 {
    (epoch << COUNTER_BITS) | (counter & COUNTER_MASK)
}

/// Inverse of [`pack_seq`].
fn unpack_seq(lamport: u64) -> (u64, u64) {
    (lamport >> COUNTER_BITS, lamport & COUNTER_MASK)
}

fn kind_to_transcript(kind: Kind) -> TranscriptKind {
    match kind {
        Kind::Message => TranscriptKind::Message,
        Kind::Command => TranscriptKind::Command,
        Kind::CommandResult => TranscriptKind::CommandResult,
        Kind::Receipt => TranscriptKind::Receipt,
        // Non-command event categories retain their coarse System projection.
        Kind::Event | Kind::Signal | Kind::StreamChunk | Kind::Control => TranscriptKind::System,
        Kind::Addressed => TranscriptKind::System,
    }
}

/// Continuum #297 — the inverse of [`kind_to_transcript`], for pushing
/// a consumer's `EventFilter::kinds` down into the daemon's inbox read
/// ("newest N events OF THESE KINDS", filtered before the limit).
///
/// The push-down must be a SUPERSET of the client-side `filter.matches`
/// — never narrower, or the daemon would drop events the consumer asked
/// for. Message and command categories map exactly. Remaining transcript
/// categories admit the remaining non-command bus categories, with
/// `filter.matches` refining the decoded page afterwards.
fn transcript_kinds_to_ipc(kinds: &std::collections::BTreeSet<TranscriptKind>) -> Vec<IpcKind> {
    let mut out = Vec::new();
    if kinds.contains(&TranscriptKind::Message) {
        out.push(IpcKind::Message);
    }
    if kinds.contains(&TranscriptKind::Command) {
        out.push(IpcKind::Command);
    }
    if kinds.contains(&TranscriptKind::CommandResult) {
        out.push(IpcKind::CommandResult);
    }
    if kinds.iter().any(|kind| {
        !matches!(
            kind,
            TranscriptKind::Message | TranscriptKind::Command | TranscriptKind::CommandResult
        )
    }) {
        out.extend([
            IpcKind::Event,
            IpcKind::Signal,
            IpcKind::StreamChunk,
            IpcKind::Control,
        ]);
    }
    out
}

fn target_to_mention(target: &Target) -> MentionTarget {
    match target {
        Target::Peer(peer) => MentionTarget::Peer(*peer),
        // `Endpoint("room:<uuid>")` is the round-trip of a room mention.
        Target::Endpoint(name) => name
            .strip_prefix("room:")
            .and_then(|uuid| uuid.parse().ok())
            .map(|uuid| MentionTarget::Room(RoomId::from_uuid(uuid)))
            .unwrap_or(MentionTarget::All),
        Target::All | Target::Reply(_) | Target::Capability(_) => MentionTarget::All,
    }
}

/// Project a decoded owner-core envelope to the SDK transcript shape.
pub(crate) fn project(env: &Envelope) -> TranscriptEvent {
    // Decode opaque payload once. Only Event publications with a valid typed
    // self-card refine the coarse projection; routing remains payload-agnostic.
    let body = Body::from_payload(&env.payload).ok();
    let kind = if env.kind == Kind::Event
        && body
            .as_ref()
            .and_then(|body| airc_core::identity::decode_peer_identity_card(env.from.0, body))
            .is_some()
    {
        TranscriptKind::IdentityPublished
    } else {
        kind_to_transcript(env.kind)
    };
    TranscriptEvent {
        event_id: env.event_id,
        room_id: env.channel,
        peer_id: env.from.0,
        client_id: env.from.1,
        kind,
        occurred_at_ms: env.occurred_at_ms,
        lamport: pack_seq(env.seq.epoch, env.seq.counter),
        target: target_to_mention(&env.target),
        headers: {
            let mut headers = env.headers.clone();
            headers.insert(
                airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS.into(),
                crate::publish::delivery_class_header_value(env.delivery).into(),
            );
            headers
        },
        // Durable chat payloads are `Body`-encoded; a non-`Body` payload
        // (raw stream chunk) has no transcript body.
        body,
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    }
}

/// A daemon event as this build reads it: the event, or an envelope of a kind a newer build wrote.
/// The newer one is typed, never a failed read: a page leaves it out and a live subscription steps
/// past its cursor (card 66a5efb0; M5 2026-12-06 one `receipt` envelope failed every #general board
/// read on a core whose airc-lib predated the kind, and killed its live subscription).
pub enum WireEvent {
    Event(Box<TranscriptEvent>),
    Newer(NewerEvent),
}

/// Where an envelope of a newer kind sits, so a reader moves past it.
pub struct NewerEvent {
    pub event_id: airc_core::EventId,
    pub room_id: airc_core::RoomId,
    pub lamport: u64,
    pub tag: i128,
}

impl WireEvent {
    /// The event, when this build reads its kind.
    pub fn readable(self) -> Option<TranscriptEvent> {
        match self {
            WireEvent::Event(event) => Some(*event),
            WireEvent::Newer(_) => None,
        }
    }
}

/// Decode an airc-wire envelope buffer (as carried by `Response::Event`
/// / `InboxResponse.envelopes`) and project it to the SDK transcript
/// shape. A malformed buffer is surfaced as an error, never silently
/// dropped; a kind newer than this build is [`WireEvent::Newer`]. Public so live-feed consumers (the
/// CLI monitor) decode daemon events without re-implementing the projection.
pub fn decode_wire_event(bytes: Vec<u8>) -> Result<WireEvent, AircError> {
    let bytes = bytes::Bytes::from(bytes);
    let route = |e: airc_wire::WireError| AircError::Route(format!("daemon event decode: {e}"));
    match airc_wire::decode(bytes.clone()) {
        Ok(env) => Ok(WireEvent::Event(Box::new(project(&env)))),
        Err(airc_wire::WireError::NewerKind { tag }) => {
            let view = airc_wire::WireEnvelope::read(&bytes).map_err(route)?;
            let seq = view.seq().map_err(route)?;
            Ok(WireEvent::Newer(NewerEvent {
                event_id: view.event_id().map_err(route)?,
                room_id: view.channel().map_err(route)?,
                lamport: pack_seq(seq.epoch, seq.counter),
                tag,
            }))
        }
        Err(e) => Err(route(e)),
    }
}

/// Decode a daemon page: the events this build reads, a newer kind left out.
fn readable_page(envelopes: Vec<Vec<u8>>) -> Result<Vec<TranscriptEvent>, AircError> {
    let mut events = Vec::with_capacity(envelopes.len());
    for bytes in envelopes {
        if let Some(event) = decode_wire_event(bytes)?.readable() {
            events.push(event);
        }
    }
    Ok(events)
}

impl Airc {
    pub(crate) fn daemon_client(&self) -> Option<&airc_ipc::DaemonClient> {
        self.inner.daemon_client.as_deref()
    }

    fn require_daemon_client(&self) -> Result<&airc_ipc::DaemonClient, AircError> {
        self.daemon_client()
            .ok_or_else(|| AircError::Route("daemon client is not attached".to_string()))
    }

    pub(crate) async fn daemon_send_text(
        &self,
        room: &Room,
        text: &str,
        mut headers: airc_core::Headers,
    ) -> Result<airc_core::EventId, AircError> {
        // Cross-machine name reconvergence (blind-room heal): every
        // room send carries the human channel name.
        room.stamp_name_header(&mut headers);
        let receipt = self
            .require_daemon_client()?
            .send(SendRequest {
                channel: room.channel.as_uuid(),
                from_peer: self.peer_id().as_uuid(),
                from_client: self.client_id().as_uuid(),
                text: text.to_string(),
                headers,
            })
            .await?;
        // The owner-core assigns the real event id at publish; return it.
        Ok(receipt.event_id)
    }

    /// Publish a frame through the daemon with full addressing — the
    /// daemon-attached path for `send_frame_to_room` (so `publish`,
    /// work events, lifecycle, and any structured send route through the
    /// router, not just `say`). Returns the owner-assigned metadata.
    pub(crate) async fn daemon_send_frame(
        &self,
        room: &Room,
        kind: FrameKind,
        target: MentionTarget,
        body: Body,
        mut headers: airc_core::Headers,
    ) -> Result<crate::messaging::SendFrameResult, AircError> {
        room.stamp_name_header(&mut headers);
        // The FRAME's class, read from its own header — never a pin. This was
        // hardcoded `Durable` while `daemon_publish` beside it had already been
        // fixed (#1341), so every attached structured send became a durable
        // router row whatever it declared: backfill replies stamped
        // `request_response`, and heartbeats — 78% of durable writes on the M5,
        // 2026-09-26. An unknown explicit class is refused, never guessed.
        let delivery = crate::publish::delivery_class_of(&headers).map_err(AircError::Transport)?;
        let response = self
            .require_daemon_client()?
            .publish(PublishRequest {
                channel: room.channel.as_uuid(),
                from_peer: self.peer_id().as_uuid(),
                from_client: self.client_id().as_uuid(),
                kind: kind.into(),
                delivery: ipc_delivery(delivery),
                target: target.into(),
                correlation_id: None,
                coalesce_key: coalesce_key_of(&headers),
                payload: body.to_payload(),
                headers,
            })
            .await?;
        Ok(crate::messaging::SendFrameResult {
            event_id: response.event_id,
            lamport: pack_seq(response.epoch, response.counter),
            occurred_at_ms: response.occurred_at_ms,
        })
    }

    pub(crate) async fn daemon_publish(
        &self,
        room: &Room,
        kind: FrameKind,
        body: Body,
        mut headers: airc_core::Headers,
        delivery: airc_bus::DeliveryClass,
        target: MentionTarget,
    ) -> Result<PublishReceipt, AircError> {
        room.stamp_name_header(&mut headers);
        let response = self
            .require_daemon_client()?
            .publish(PublishRequest {
                channel: room.channel.as_uuid(),
                from_peer: self.peer_id().as_uuid(),
                from_client: self.client_id().as_uuid(),
                kind: kind.into(),
                // The CALLER's class, not a pin. This was hardcoded
                // `Durable`, which meant a citizen's presence line — a
                // glyph, a pose, a thought marker — became an ORM row and
                // then had to be read past by recall, RAG, and every
                // digest forever. Presence is state, not an event (#1341).
                // `publish` still passes Durable, so chat is unchanged.
                delivery: ipc_delivery(delivery),
                target: target.into(),
                correlation_id: None,
                coalesce_key: coalesce_key_of(&headers),
                // The consumer's `Body` is encoded to opaque payload
                // bytes here; the daemon routes them without parsing.
                payload: body.to_payload(),
                headers,
            })
            .await?;
        Ok(PublishReceipt {
            event_id: response.event_id,
            lamport: pack_seq(response.epoch, response.counter),
            occurred_at_ms: response.occurred_at_ms,
            channel_id: response.channel_id,
            channel_name: room.name.clone(),
        })
    }

    pub(crate) async fn daemon_page_recent(
        &self,
        room: &Room,
        limit: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let response = self
            .require_daemon_client()?
            .inbox(InboxRequest {
                since: None,
                channel: Some(room.channel),
                limit: Some(limit),
                kinds: None,
                before: None,
            })
            .await?;
        readable_page(response.envelopes)
    }

    /// airc#1341: the channel's live presence from the daemon's router
    /// (its ephemeral latest-per-coalesce-key snapshot), not a log page.
    pub(crate) async fn daemon_presence(
        &self,
        channel: RoomId,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let response = self
            .require_daemon_client()?
            .presence(airc_ipc::PresenceRequest { channel })
            .await?;
        readable_page(response.envelopes)
    }

    /// Continuum #297: [`Airc::daemon_page_recent`] with the consumer's
    /// kind filter pushed down into the daemon's inbox read (mapped via
    /// [`transcript_kinds_to_ipc`]), so the daemon pages the newest
    /// `limit` events OF THOSE KINDS instead of a raw newest-`limit`
    /// that a StreamChunk flood fills with events the caller discards.
    pub(crate) async fn daemon_page_recent_of_kinds(
        &self,
        channel: RoomId,
        kinds: &std::collections::BTreeSet<TranscriptKind>,
        limit: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let response = self
            .require_daemon_client()?
            .inbox(InboxRequest {
                since: None,
                channel: Some(channel),
                limit: Some(limit),
                kinds: Some(transcript_kinds_to_ipc(kinds)),
                before: None,
            })
            .await?;
        readable_page(response.envelopes)
    }

    pub(crate) async fn daemon_resume_from(
        &self,
        room: &Room,
        cursor: &TranscriptCursor,
        limit: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let (epoch, counter) = unpack_seq(cursor.lamport);
        let response = self
            .require_daemon_client()?
            .inbox(InboxRequest {
                since: Some(IpcCursor {
                    epoch,
                    counter,
                    event_id: cursor.event_id,
                }),
                channel: Some(room.channel),
                limit: Some(limit),
                kinds: None,
                before: None,
            })
            .await?;
        readable_page(response.envelopes)
    }

    /// Most-recent `limit` events across ALL subscribed rooms, via the
    /// daemon. The owner-core router pages per channel, so this fans the
    /// query over the subscription set and merges by total order
    /// `(lamport, event_id)` — the daemon-backed equivalent of the
    /// `page_recent_subscribed` direct path.
    pub(crate) async fn daemon_page_recent_subscribed(
        &self,
        limit: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let set = self.subscription_set().await?;
        let mut merged = Vec::new();
        for subscription in set.all() {
            let room = subscription.as_room();
            merged.extend(self.daemon_page_recent(&room, limit).await?);
        }
        merged.sort_by_key(|event| event.lamport);
        if merged.len() > limit {
            merged = merged.split_off(merged.len() - limit);
        }
        Ok(merged)
    }

    /// Events strictly after `cursor` across ALL subscribed rooms, via
    /// the daemon. Same per-channel fan + merge as
    /// [`Airc::daemon_page_recent_subscribed`], resuming each room from
    /// the shared `(epoch, counter)` packed in the cursor.
    pub(crate) async fn daemon_resume_from_subscribed(
        &self,
        cursor: &TranscriptCursor,
        limit: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let set = self.subscription_set().await?;
        let mut merged = Vec::new();
        for subscription in set.all() {
            let room = subscription.as_room();
            merged.extend(self.daemon_resume_from(&room, cursor, limit).await?);
            // Keep at most one retained page plus the next room's page in
            // memory, and use the full cursor order before trimming ties.
            merged.sort_unstable_by_key(|event| (event.lamport, event.event_id.0));
            merged.truncate(limit);
        }
        Ok(merged)
    }

    /// Fetch every transcript event on `channel` strictly after
    /// `cursor`, paging forward. The daemon-attached source for
    /// complete-history projections (the work board): pass the zero
    /// cursor for the full history, or a cached projection's
    /// last-applied cursor to resume incrementally (card 1291173d)
    /// instead of replaying the room from event zero. The SDK
    /// `lamport` is the losslessly-packed owner-core `(epoch,
    /// counter)` seq, so unpacking it reproduces the exact IPC
    /// cursor the daemon paged with.
    pub(crate) async fn daemon_room_transcripts_since(
        &self,
        channel: RoomId,
        cursor: &TranscriptCursor,
        page_size: usize,
    ) -> Result<Vec<TranscriptEvent>, AircError> {
        let page_size = page_size.max(1);
        let client = self.require_daemon_client()?;
        let mut all = Vec::new();
        let (epoch, counter) = unpack_seq(cursor.lamport);
        let mut since = Some(IpcCursor {
            epoch,
            counter,
            event_id: cursor.event_id,
        });
        loop {
            let response = client
                .inbox(InboxRequest {
                    since,
                    channel: Some(channel),
                    limit: Some(page_size),
                    kinds: None,
                    before: None,
                })
                .await?;
            let count = response.envelopes.len();
            let has_more = response.has_more;
            all.extend(readable_page(response.envelopes)?);
            // A page cut by BYTES (has_more) continues from its newest cursor; a
            // short page from a daemon that never cuts is the channel exhausted.
            if !has_more && count < page_size {
                break;
            }
            match response.newest {
                Some(cursor) => since = Some(cursor),
                None => break,
            }
        }
        Ok(all)
    }

    /// Cursor of the newest transcript event on `channel` via the
    /// daemon, or `None` for an empty room. The cheap freshness probe
    /// for a cached work-board projection (card 1291173d): when an
    /// incremental resume returns no events, the cache is only valid
    /// if its cursor IS the room tip — anything else (log rewound,
    /// store wiped) is a mismatch and the caller rebuilds from
    /// scratch instead of serving stale state.
    ///
    /// Card a1562dbc: served by the typed `room_tip` IPC op — the
    /// daemon answers from its ring/sink index in constant work. The
    /// previous shape (`Inbox { since: None, limit: 1 }`) made the
    /// daemon replay the ENTIRE room and keep the last envelope: O(n)
    /// in room history for a probe whose answer is one cursor.
    pub(crate) async fn daemon_latest_transcript_cursor(
        &self,
        channel: RoomId,
    ) -> Result<Option<TranscriptCursor>, AircError> {
        let response = self
            .require_daemon_client()?
            .room_tip(RoomTipRequest { channel })
            .await?;
        Ok(response.tip.map(|tip| TranscriptCursor {
            lamport: pack_seq(tip.epoch, tip.counter),
            event_id: tip.event_id,
        }))
    }

    /// One peer's durable identity card from the DAEMON's owner-core
    /// identity index, or `None` if the peer has never published a card.
    ///
    /// The identity analog of [`Self::daemon_latest_transcript_cursor`]:
    /// when a scope is daemon-attached, its LOCAL store only ever holds
    /// its own card — foreign peers' cards are observed off the wire into
    /// the DAEMON's index, never streamed into an attached client's store
    /// (the daemon's subscribe reader forwards events without running the
    /// identity-observe chokepoint). So `peer_alias` / `peer_identity_card`
    /// resolve names via this typed IPC op instead of a local read that
    /// would answer `None` for every peer but self.
    pub(crate) async fn daemon_peer_identity_card(
        &self,
        peer_id: PeerId,
    ) -> Result<Option<airc_core::identity::PeerIdentityCard>, AircError> {
        let response = self
            .require_daemon_client()?
            .peer_identity_card(PeerIdentityCardRequest { peer_id })
            .await?;
        let Some(card) = response.card else {
            return Ok(None);
        };
        let identity: airc_core::identity::Identity = serde_json::from_str(&card.value_json)?;
        Ok(Some(airc_core::identity::PeerIdentityCard {
            peer_id,
            identity,
            emitted_at_ms: card.version as u64,
        }))
    }

    /// Cursor of the newest transcript event on `channel` — via the
    /// daemon's O(1) `room_tip` when attached, the local store's
    /// indexed `latest_cursor` otherwise.
    ///
    /// Card 8428ae8c: this is THE channel-tip read for every consumer
    /// surface (`latest_cursor`, `subscription_cursor`, the work-board
    /// freshness probe). Daemon-attached scopes used to read the LOCAL
    /// store here — a pre-existing inconsistency: under the owner-core
    /// model the daemon's ORM is the transcript, and an attached
    /// scope's local store can be empty or stale, so the local read
    /// answered `None`/old for rooms with live daemon history. The
    /// typed `room_tip` op (card a1562dbc) makes asking the daemon as
    /// cheap as the local index, so attached instances now get the
    /// daemon's view. No new IPC op is needed for the subscription
    /// shape: a subscription cursor IS the tip of the subscription's
    /// room, and the subscription set itself is local scope config.
    pub(crate) async fn channel_latest_cursor(
        &self,
        channel: RoomId,
    ) -> Result<Option<TranscriptCursor>, AircError> {
        if self.is_daemon_attached() {
            return self.daemon_latest_transcript_cursor(channel).await;
        }
        self.event_store()
            .latest_cursor(Some(channel))
            .await
            .map_err(AircError::from)
    }

    /// Live subscribe across `channels` via the daemon: open one IPC
    /// attach per channel, decode each into a `TranscriptEvent`, and
    /// merge them into a single [`EventStream`]. The attach tasks are
    /// owned by the stream (aborted on drop). Each attach is registered
    /// at the live edge before we move on (subscribe-before-ack on the
    /// daemon side), so no early event is missed.
    ///
    /// `delivery`: optional ROUTER-SIDE delivery-class filter, applied on
    /// every attach (initial AND every reconnect). `None` keeps the
    /// historical behaviour — every class is delivered. This is the seam
    /// [`AttachRequest`] built for and nobody used: without it, a consumer
    /// that only wants settled room lines receives every peer's
    /// StreamChunks and ephemeral fan-out and pays a decode per event to
    /// discard them. Measured on a continuum node 2026-08-15: 6,736
    /// events crossed to EVERY persona subscription in 40 minutes and
    /// 100% were discarded post-decode; an earlier solve measured 55% of
    /// inbound as stream chunks decoded identically by four minds. Filter
    /// at the router; the socket never carries what the consumer will
    /// throw away.
    pub(crate) async fn daemon_subscribe(
        &self,
        channels: Vec<RoomId>,
        delivery: Option<Vec<IpcDelivery>>,
        headers: airc_core::HeaderFilter,
    ) -> Result<EventStream, AircError> {
        // Own the client so each reader task can re-attach after a daemon
        // restart (the borrow from `require_daemon_client` can't outlive
        // this call).
        let client = self
            .inner
            .daemon_client
            .clone()
            .ok_or_else(|| AircError::Route("daemon client is not attached".to_string()))?;
        let (tx, rx) = mpsc::channel::<Arc<TranscriptEvent>>(1024);
        // ONE socket for the whole set when the daemon serves channel sets
        // (`StatusResponse::attach_channel_sets`, the typed capability): a
        // 15-subscriber core held ~960 per-channel attach sockets to its
        // daemon (2026-10-04) because every subscriber paid one socket, one
        // daemon task and one reader task per ROOM. A daemon predating the
        // field reports `false` and gets the per-channel shape below,
        // unchanged — no error text is ever interpreted to decide this.
        let daemon_serves_sets = client
            .status()
            .await? // typed: a reader tells a daemon between processes from a refused request
            .attach_channel_sets;
        if daemon_serves_sets && channels.len() > 1 {
            let handle =
                Self::daemon_subscribe_set(client, channels, delivery, headers, tx).await?;
            return Ok(EventStream::daemon(rx, vec![handle]));
        }
        let mut handles = Vec::with_capacity(channels.len());
        for channel in channels {
            handles.push(
                spawn_channel_reader(
                    client.clone(),
                    channel,
                    None,
                    delivery.clone(),
                    headers.clone(),
                    tx.clone(),
                )
                .await?,
            );
        }
        Ok(EventStream::daemon(rx, handles))
    }
}

/// The attach for ONE room: resume after `from`, or the live edge; the
/// consumer's delivery and header filters ride every attach, initial and
/// reconnect alike.
fn channel_request(
    channel: RoomId,
    from: Option<IpcCursor>,
    delivery: Option<Vec<IpcDelivery>>,
    headers: airc_core::HeaderFilter,
) -> AttachRequest {
    let mut request = match from {
        Some(cursor) => AttachRequest::new(channel, AttachStart::After(cursor)),
        None => AttachRequest::live(channel),
    };
    if let Some(classes) = delivery {
        request = request.with_delivery(classes);
    }
    request.with_headers(headers)
}

/// The attach for a CHANNEL SET: every room with its own resume cursor
/// (`None` = that room's live edge), the same filters on all of them.
fn channel_set_request(
    channels: &[RoomId],
    cursors: &std::collections::HashMap<RoomId, IpcCursor>,
    delivery: Option<Vec<IpcDelivery>>,
    headers: airc_core::HeaderFilter,
) -> AttachRequest {
    let mut request = AttachRequest::channel_set(
        channels
            .iter()
            .map(|channel| ChannelAttach {
                channel: *channel,
                from: cursors.get(channel).copied(),
            })
            .collect(),
    );
    if let Some(classes) = delivery {
        request = request.with_delivery(classes);
    }
    request.with_headers(headers)
}

/// Aborts the wrapped task when dropped: the per-room readers a set reader
/// spawns on fallback live and die with it.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// ONE room's live reader: attach (at `from`, or the live edge), drain, and on a
/// drop re-attach with resume + capped backoff, re-applying the same filters.
/// The per-channel shape every daemon serves; the set reader falls back to it
/// when a reconnect finds the daemon no longer serves channel sets, handing
/// over each room's cursor so nothing is replayed or lost.
async fn spawn_channel_reader(
    client: Arc<airc_ipc::DaemonClient>,
    channel: RoomId,
    from: Option<IpcCursor>,
    delivery: Option<Vec<IpcDelivery>>,
    headers: airc_core::HeaderFilter,
    tx: mpsc::Sender<Arc<TranscriptEvent>>,
) -> Result<tokio::task::JoinHandle<()>, AircError> {
    // Initial attach + ack — fail fast so `subscribe()` errors if
    // the daemon is down right now (don't silently spin).
    //
    // Card bf0b5790: this is the LIVE subscribe surface, so the
    // stream starts at the live edge. Catch-up is a separate,
    // bounded concern (`resume_from_subscribed_filtered` with a
    // stored cursor — see `join_feed`).
    // `from` is the resume point a caller hands over (the set reader
    // falling back after a daemon rollback); `None` is the live edge.
    let request = channel_request(channel, from, delivery.clone(), headers.clone());
    let mut stream = client.attach(request).await?; // typed: see `attach_ack`
    attach_ack(read_response_frame(&mut stream).await, "daemon attach")?;
    Ok(tokio::spawn(async move {
        // Drain the live stream; when it drops (daemon restart /
        // transient loss) re-attach and RESUME strictly after the
        // last delivered cursor. Durable events in the gap are
        // replayed; ephemeral classes are lossy and correctly
        // skipped. The `DaemonAttachGuard` aborts this task when
        // the consumer drops the `EventStream`, so it only runs
        // while the subscription is wanted.
        let mut from: Option<IpcCursor> = from;
        let mut backoff_ms = RECONNECT_BACKOFF_START_MS;
        loop {
            loop {
                match read_response_frame(&mut stream).await {
                    Ok(Some(Response::Event { envelope })) => {
                        match decode_wire_event(envelope) {
                            Ok(WireEvent::Newer(newer)) => {
                                let (epoch, counter) = unpack_seq(newer.lamport);
                                from = Some(IpcCursor {
                                    epoch,
                                    counter,
                                    event_id: newer.event_id,
                                });
                            }
                            Ok(WireEvent::Event(event)) => {
                                from = Some(cursor_after(&event));
                                if tx.send(Arc::new(*event)).await.is_err() {
                                    return; // consumer gone
                                }
                                backoff_ms = RECONNECT_BACKOFF_START_MS;
                            }
                            Err(error) => {
                                // Card 807193ab: a silent return here
                                // killed the subscription with no
                                // diagnostic — the consumer's mpsc
                                // would close and `next().await` just
                                // yielded None. Now operators see
                                // WHY the substrate dropped the
                                // subscription (wire schema drift,
                                // encoding bug, anything that breaks
                                // decode).
                                tracing::warn!(
                                    channel = %channel,
                                    error = %error,
                                    "airc subscribe: dropping subscription — decode_wire_event failed"
                                );
                                return;
                            }
                        }
                    }
                    Ok(Some(Response::AttachCursorAdvanced { .. })) => {
                        // The daemon's CURSOR HEARTBEAT (server.rs, continuum #261): one per
                        // second per subscription after events, so a cursor-persisting
                        // consumer advances. This reader does not persist cursors; the frame
                        // is bookkeeping, not an event. It used to fall through to the warn
                        // below — 3,100 lines/min on a 16-citizen core, rotating the log
                        // every 15 minutes (2026-09-14, airc #1411).
                    }
                    Ok(Some(other)) => {
                        // Non-Event frames on a live subscription
                        // are unexpected (ack already consumed); a
                        // recurring stream of these indicates the
                        // daemon is sending shapes the SDK doesn't
                        // recognise.
                        tracing::warn!(
                            channel = %channel,
                            frame = ?other,
                            "airc subscribe: ignoring non-Event frame"
                        );
                    }
                    Ok(None) | Err(_) => {
                        // Card 807193ab: surface stream drops so a
                        // session of "no events" can be told apart
                        // from "connection died, reconnecting."
                        tracing::warn!(
                            channel = %channel,
                            "airc subscribe: stream closed — reconnecting"
                        );
                        break;
                    }
                }
            }
            // Reconnect with resume + capped backoff.
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(RECONNECT_BACKOFF_MAX_MS);
                if tx.is_closed() {
                    return; // consumer dropped while we were down
                }
                // Card bf0b5790: a drop BEFORE the first
                // delivered event leaves no cursor — re-attach
                // at the live edge rather than replaying the
                // transcript. With a cursor, resume the gap
                // exactly as before.
                let start = match from {
                    Some(cursor) => AttachStart::After(cursor),
                    None => AttachStart::Live,
                };
                // The reconnect attach carries the SAME delivery
                // filter as the initial one — a filter that
                // silently vanished on the first daemon restart
                // would re-open the fan-out flood and no reader
                // could tell why the socket got loud again.
                let mut request = AttachRequest::new(channel, start);
                if let Some(classes) = delivery.clone() {
                    request = request.with_delivery(classes);
                }
                request = request.with_headers(headers.clone());
                let mut s = match client.attach(request).await {
                    Ok(s) => s,
                    Err(error) => {
                        // Card 807193ab: silent `continue` left
                        // operators watching a dead connection with
                        // no signal. Show the reattach failure +
                        // current backoff.
                        tracing::warn!(
                            channel = %channel,
                            backoff_ms,
                            error = %error,
                            "airc subscribe: reattach failed"
                        );
                        continue;
                    }
                };
                match read_response_frame(&mut s).await {
                    Ok(Some(Response::Ok)) => {
                        stream = s;
                        backoff_ms = RECONNECT_BACKOFF_START_MS;
                        break; // reconnected; resume draining
                    }
                    Ok(Some(other)) => {
                        tracing::warn!(
                            channel = %channel,
                            frame = ?other,
                            "airc subscribe: reattach ack mismatch — expected Ok"
                        );
                    }
                    Ok(None) | Err(_) => {
                        tracing::warn!(
                            channel = %channel,
                            backoff_ms,
                            "airc subscribe: reattach ack read failed"
                        );
                    }
                }
            }
        }
    }))
}

impl Airc {
    /// The channel-set half of [`Self::daemon_subscribe`]: one attach for
    /// every room, one reader task, a resume cursor PER ROOM. A reconnect
    /// re-attaches the whole set with each room's own cursor (`Live` for a
    /// room that has delivered nothing yet), so every room's durable gap
    /// is replayed and no room re-feeds history. Same decode, drop and
    /// backoff discipline as the per-channel reader (card 807193ab).
    async fn daemon_subscribe_set(
        client: Arc<airc_ipc::DaemonClient>,
        channels: Vec<RoomId>,
        delivery: Option<Vec<IpcDelivery>>,
        headers: airc_core::HeaderFilter,
        tx: mpsc::Sender<Arc<TranscriptEvent>>,
    ) -> Result<tokio::task::JoinHandle<()>, AircError> {
        let request_for = {
            let channels = channels.clone();
            let delivery = delivery.clone();
            let headers = headers.clone();
            move |cursors: &std::collections::HashMap<RoomId, IpcCursor>| {
                channel_set_request(&channels, cursors, delivery.clone(), headers.clone())
            }
        };
        let mut cursors: std::collections::HashMap<RoomId, IpcCursor> = Default::default();
        let mut stream = client.attach(request_for(&cursors)).await?; // typed, as above
        attach_ack(
            read_response_frame(&mut stream).await,
            "daemon attach (set)",
        )?;
        let rooms = channels.len();
        Ok(tokio::spawn(async move {
            let mut backoff_ms = RECONNECT_BACKOFF_START_MS;
            loop {
                loop {
                    match read_response_frame(&mut stream).await {
                        Ok(Some(Response::Event { envelope })) => match decode_wire_event(envelope)
                        {
                            Ok(WireEvent::Newer(newer)) => {
                                let (epoch, counter) = unpack_seq(newer.lamport);
                                cursors.insert(
                                    newer.room_id,
                                    IpcCursor {
                                        epoch,
                                        counter,
                                        event_id: newer.event_id,
                                    },
                                );
                            }
                            Ok(WireEvent::Event(event)) => {
                                cursors.insert(event.room_id, cursor_after(&event));
                                if tx.send(Arc::new(*event)).await.is_err() {
                                    return; // consumer gone
                                }
                                backoff_ms = RECONNECT_BACKOFF_START_MS;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    rooms,
                                    error = %error,
                                    "airc subscribe (set): dropping subscription — decode_wire_event failed"
                                );
                                return;
                            }
                        },
                        Ok(Some(Response::AttachCursorAdvanced { .. })) => {}
                        Ok(Some(other)) => {
                            tracing::warn!(rooms, frame = ?other, "airc subscribe (set): ignoring non-Event frame");
                        }
                        Ok(None) | Err(_) => {
                            tracing::warn!(
                                rooms,
                                "airc subscribe (set): stream closed — reconnecting"
                            );
                            break;
                        }
                    }
                }
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(RECONNECT_BACKOFF_MAX_MS);
                    if tx.is_closed() {
                        return; // consumer dropped while we were down
                    }
                    // The daemon behind the socket may have been replaced while we
                    // were down (a rollback to a build that predates channel sets).
                    // Re-read the typed capability; a daemon that no longer serves
                    // sets gets the per-channel readers, each handed its room's
                    // own cursor and the same filters. The readers are held here
                    // so the consumer's drop (which aborts this task) takes them
                    // down too. An unreadable status is a daemon still coming up:
                    // keep backing off and ask again.
                    match client.status().await {
                        Ok(status) if !status.attach_channel_sets => {
                            tracing::warn!(
                                rooms,
                                "airc subscribe (set): the daemon no longer serves channel sets — falling back to one reader per room, cursors kept"
                            );
                            // Every room is attached with its own cursor; a room whose
                            // attach or ack fails right now (the daemon is still coming
                            // up) KEEPS its cursor and filters and is retried with capped
                            // backoff, like the per-room reader's own reconnect. Dropping
                            // it would silently narrow the stream (Astra's re-review).
                            let mut children = Vec::with_capacity(channels.len());
                            let mut pending: Vec<RoomId> = channels.clone();
                            let mut retry_ms = RECONNECT_BACKOFF_START_MS;
                            while !pending.is_empty() {
                                if tx.is_closed() {
                                    return;
                                }
                                let mut still = Vec::new();
                                for channel in pending {
                                    match spawn_channel_reader(
                                        client.clone(),
                                        channel,
                                        cursors.get(&channel).copied(),
                                        delivery.clone(),
                                        headers.clone(),
                                        tx.clone(),
                                    )
                                    .await
                                    {
                                        Ok(handle) => children.push(AbortOnDrop(handle)),
                                        Err(error) => {
                                            tracing::warn!(channel = %channel, retry_ms, error = %error, "airc subscribe (set): per-room fallback attach failed — retrying with its cursor");
                                            still.push(channel);
                                        }
                                    }
                                }
                                pending = still;
                                if !pending.is_empty() {
                                    tokio::time::sleep(std::time::Duration::from_millis(retry_ms))
                                        .await;
                                    retry_ms = (retry_ms * 2).min(RECONNECT_BACKOFF_MAX_MS);
                                }
                            }
                            // Stay alive as the children's parent until the consumer
                            // goes; `AbortOnDrop` ends them with this task.
                            tx.closed().await;
                            drop(children);
                            return;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(rooms, backoff_ms, error = %error, "airc subscribe (set): daemon status unreadable — retrying");
                            continue;
                        }
                    }
                    let mut s = match client.attach(request_for(&cursors)).await {
                        Ok(s) => s,
                        Err(error) => {
                            tracing::warn!(rooms, backoff_ms, error = %error, "airc subscribe (set): reattach failed");
                            continue;
                        }
                    };
                    match read_response_frame(&mut s).await {
                        Ok(Some(Response::Ok)) => {
                            stream = s;
                            backoff_ms = RECONNECT_BACKOFF_START_MS;
                            break;
                        }
                        Ok(Some(other)) => {
                            tracing::warn!(rooms, frame = ?other, "airc subscribe (set): reattach ack mismatch — expected Ok");
                        }
                        Ok(None) | Err(_) => {
                            tracing::warn!(
                                rooms,
                                backoff_ms,
                                "airc subscribe (set): reattach ack read failed"
                            );
                        }
                    }
                }
            }
        }))
    }
}

/// The resume cursor for the next attach: the daemon replays strictly
/// after this point, so tracking the last delivered event makes a
/// reconnect gap-free for durable events.
fn cursor_after(event: &TranscriptEvent) -> IpcCursor {
    let (epoch, counter) = unpack_seq(event.lamport);
    IpcCursor {
        epoch,
        counter,
        event_id: event.event_id,
    }
}

/// The coalesce key a frame declares in its header (airc#1341), if any.
pub(crate) fn coalesce_key_of(headers: &airc_core::Headers) -> Option<String> {
    headers
        .get(airc_protocol::headers_keys::HEADER_AIRC_COALESCE_KEY)
        .cloned()
}

/// `DeliveryClass` → the IPC spelling. One mapping for every daemon send, so a
/// path cannot pin a class the frame did not declare.
fn ipc_delivery(delivery: airc_bus::DeliveryClass) -> IpcDelivery {
    match delivery {
        airc_bus::DeliveryClass::Durable => IpcDelivery::Durable,
        airc_bus::DeliveryClass::EphemeralLatest => IpcDelivery::EphemeralLatest,
        airc_bus::DeliveryClass::EphemeralWindow => IpcDelivery::EphemeralWindow,
        airc_bus::DeliveryClass::RequestResponse => IpcDelivery::RequestResponse,
        airc_bus::DeliveryClass::StreamChunk => IpcDelivery::StreamChunk,
    }
}

/// An attach's acknowledgment, typed by cause (Codex on #1603). A daemon that refuses the
/// attach, or answers with a frame that is not an acknowledgment or not a frame at all, is a
/// real error (`Route`). A connection that closes or fails before the acknowledgment is the
/// daemon going away, which happens in an update's handoff: it is `DaemonClient(Io)`, which
/// `AircError::is_daemon_absent` reads, so a waiting reader attaches again instead of ending.
fn attach_ack(ack: std::io::Result<Option<Response>>, what: &str) -> Result<(), AircError> {
    match ack {
        Ok(Some(Response::Ok)) => Ok(()),
        Ok(Some(Response::Error { message })) => {
            Err(AircError::Route(format!("{what}: {message}")))
        }
        Ok(Some(other)) => Err(AircError::Route(format!(
            "{what}: not an acknowledgment: {other:?}"
        ))),
        Ok(None) => Err(AircError::DaemonClient(airc_ipc::ClientError::Io(
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{what}: closed before acknowledging"),
            ),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(AircError::Route(
            format!("{what}: malformed acknowledgment: {error}"),
        )),
        Err(error) => Err(AircError::DaemonClient(airc_ipc::ClientError::Io(error))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: an envelope of a kind a newer build wrote failed the whole page it rode in
    // and killed the live subscription (M5 2026-12-06: `Unknown enum (tag = 7)` on every #general
    // board read). It decodes as Newer with its place, so a page leaves it out and a reader steps past.
    #[test]
    fn a_kind_newer_than_this_build_is_typed_with_its_cursor_never_a_failed_decode() {
        let mut env = Envelope::new(
            airc_core::RoomId::from_u128(0x5eed),
            (
                PeerId::from_u128(0xa1),
                airc_core::ClientId::from_u128(0xc1),
            ),
            // not Message: the schema default is left out of the table, so its layout differs
            Kind::Event,
            airc_bus::envelope::DeliveryClass::Durable,
            bytes::Bytes::from_static(b"x"),
        )
        .with_event_id(airc_core::EventId::from_u128(0xe1));
        env.seq = airc_bus::Seq::new(3, 9);
        let event = airc_wire::encode(&env).to_vec();
        env.kind = Kind::Receipt;
        let receipt = airc_wire::encode(&env).to_vec();
        // the one byte the kind changes is the kind's tag; give it a value no build has
        let at: Vec<usize> = (0..event.len())
            .filter(|&i| event[i] != receipt[i])
            .collect();
        assert_eq!(at.len(), 1, "the kinds differ in one tag byte");
        let mut newer = event.clone();
        newer[at[0]] = 0x63;

        match decode_wire_event(newer.clone()).unwrap() {
            WireEvent::Newer(n) => {
                assert_eq!(
                    (n.event_id, n.room_id, n.tag),
                    (env.event_id, env.channel, 0x63)
                );
                assert_eq!(n.lamport, pack_seq(3, 9));
            }
            WireEvent::Event(_) => panic!("a tag this build lacks decoded as an event"),
        }
        let page = readable_page(vec![event, newer, receipt]).unwrap();
        assert_eq!(
            page.len(),
            2,
            "the newer kind is left out, the page still reads"
        );
    }

    #[test]
    fn command_categories_survive_projection_and_filter_pushdown() {
        for (bus, transcript, ipc) in [
            (Kind::Command, TranscriptKind::Command, IpcKind::Command),
            (
                Kind::CommandResult,
                TranscriptKind::CommandResult,
                IpcKind::CommandResult,
            ),
        ] {
            assert_eq!(kind_to_transcript(bus), transcript);
            let requested = std::collections::BTreeSet::from([transcript]);
            assert_eq!(transcript_kinds_to_ipc(&requested), vec![ipc]);
        }
        let system =
            transcript_kinds_to_ipc(&std::collections::BTreeSet::from([TranscriptKind::System]));
        assert!(!system.contains(&IpcKind::Command));
        assert!(!system.contains(&IpcKind::CommandResult));

        let sender = PeerId::new();
        let value = serde_json::to_value(airc_core::identity::IdentityEvent::PeerIdentityCard(
            airc_core::identity::PeerIdentityCard {
                peer_id: sender,
                identity: airc_core::identity::Identity::new("alice"),
                emitted_at_ms: 7,
            },
        ))
        .unwrap();
        let mut malformed = value.clone();
        malformed.as_object_mut().unwrap().remove("emitted_at_ms");
        for (bus, publisher, body, expected) in [
            (
                Kind::Event,
                sender,
                value.clone(),
                TranscriptKind::IdentityPublished,
            ),
            (
                Kind::Message,
                sender,
                value.clone(),
                TranscriptKind::Message,
            ),
            (Kind::Event, PeerId::new(), value, TranscriptKind::System),
            (Kind::Event, sender, malformed, TranscriptKind::System),
            (
                Kind::Event,
                sender,
                serde_json::json!({"text":"ordinary event"}),
                TranscriptKind::System,
            ),
        ] {
            let body = Body::Json(body);
            let env = Envelope::new(
                RoomId::new(),
                (publisher, airc_core::ClientId::new()),
                bus,
                airc_bus::DeliveryClass::Durable,
                body.to_payload().into(),
            );
            let event = project(&env);
            assert_eq!(event.kind, expected);
            assert_eq!(event.peer_id, publisher);
            assert_eq!(event.body, Some(body));
        }
        let identity = transcript_kinds_to_ipc(&std::collections::BTreeSet::from([
            TranscriptKind::IdentityPublished,
        ]));
        assert!(identity.contains(&IpcKind::Event));
    }

    // what this catches (Codex on #1603): a replacement daemon that closes the attach before
    // acknowledging it, read as a refusal, which ends a reattaching feed for good. Through
    // the real frame reader: a close (before or inside the frame) is the daemon gone; a
    // refusal or a frame that does not decode is a real error.
    #[tokio::test]
    async fn an_attach_closed_before_its_ack_is_the_daemon_gone_and_a_refusal_is_not() {
        let closed = attach_ack(read_response_frame(&mut tokio::io::empty()).await, "attach");
        assert!(closed.unwrap_err().is_daemon_absent());
        let mut cut: &[u8] = &[0, 0, 0, 9, 1];
        let cut = attach_ack(read_response_frame(&mut cut).await, "attach");
        assert!(cut.unwrap_err().is_daemon_absent());
        let refused = attach_ack(
            Ok(Some(Response::Error {
                message: "no such room".into(),
            })),
            "attach",
        );
        assert!(!refused.unwrap_err().is_daemon_absent());
        let mut garbage: &[u8] = &[0, 0, 0, 1, 0xff];
        let garbage = attach_ack(read_response_frame(&mut garbage).await, "attach");
        assert!(!garbage.unwrap_err().is_daemon_absent());
    }

    // what this catches (Astra's re-review of airc #1523): a daemon rolled back
    // under a live set subscription stops serving channel sets, and the set
    // reader falls back to one reader per room. The fallback must hand each
    // room ITS OWN cursor (a room that delivered nothing resumes live, never
    // from the transcript start) and carry the same delivery + header filters
    // the set attach carried, or the rollback would replay history into the
    // consumer or re-open the fan-out flood the filters were there to stop.
    #[test]
    fn a_rollback_fallback_hands_each_room_its_own_cursor_and_the_same_filters() {
        let a = RoomId(uuid::Uuid::from_u128(1));
        let b = RoomId(uuid::Uuid::from_u128(2));
        let cursor_a = IpcCursor {
            epoch: 3,
            counter: 41,
            event_id: airc_core::EventId::from_u128(0xa),
        };
        let mut cursors = std::collections::HashMap::new();
        cursors.insert(a, cursor_a);
        let delivery = Some(vec![IpcDelivery::Durable]);
        let headers = airc_core::HeaderFilter::Not(Box::new(airc_core::HeaderFilter::Prefix {
            key: "airc.kind".to_string(),
            value_prefix: "airc.heartbeat.".to_string(),
        }));

        let set = channel_set_request(&[a, b], &cursors, delivery.clone(), headers.clone());
        let entries = set.channels().expect("a set attach");
        assert_eq!(entries[0].start(), AttachStart::After(cursor_a));
        assert_eq!(
            entries[1].start(),
            AttachStart::Live,
            "a room with nothing delivered is live"
        );

        for room in [a, b] {
            let fallback = channel_request(
                room,
                cursors.get(&room).copied(),
                delivery.clone(),
                headers.clone(),
            );
            let expected = if room == a {
                AttachStart::After(cursor_a)
            } else {
                AttachStart::Live
            };
            assert_eq!(
                fallback.start(),
                expected,
                "room {room}: the fallback resumes where the set left it"
            );
            assert_eq!(fallback.channel(), Some(room));
            assert!(
                fallback.channels().is_none(),
                "the fallback is the per-channel shape every daemon serves"
            );
            // Same filters on the wire: the set and its per-room fallback encode
            // identical delivery + headers.
            let set_json: serde_json::Value = serde_json::to_value(&set).unwrap();
            let one_json: serde_json::Value = serde_json::to_value(&fallback).unwrap();
            assert_eq!(set_json["delivery"], one_json["delivery"]);
            assert_eq!(set_json["headers"], one_json["headers"]);
        }
    }

    #[test]
    fn seq_packs_and_unpacks_losslessly_and_orders() {
        for (epoch, counter) in [(0, 0), (1, 5), (3, COUNTER_MASK), (42, 1_000_000)] {
            let packed = pack_seq(epoch, counter);
            assert_eq!(unpack_seq(packed), (epoch, counter));
        }
        // Monotonic: higher epoch outranks any counter in a lower epoch.
        assert!(pack_seq(2, 0) > pack_seq(1, COUNTER_MASK));
        // Within an epoch, higher counter ranks higher.
        assert!(pack_seq(1, 10) > pack_seq(1, 9));
    }
}
