//! Peer-to-peer transcript backfill — "what did I miss on this channel?"
//!
//! ## Why (#47, incident 2026-08-08)
//!
//! A message published while a peer is unreachable is **lost, not queued**.
//! `airc msg` reports `reached 0 of 76 enrolled peers — NONE currently
//! connected` and that is the end of it: no retry, no forward on reconnect.
//! Measured three times in one day — twice by accident, once inside the
//! investigation of it, when the receiving node was down for a ~4 minute
//! `airc update`.
//!
//! The reason it is lost rather than pending is structural. Replay resumes from
//! the RECEIVER's cursor against the RECEIVER's own store, which is exactly why
//! a daemon restart loses nothing: the events are already local. Across a peer
//! boundary they are not, so a frame that never arrived cannot be replayed —
//! and the receiver has no way to know it missed one.
//!
//! ## Pull, not an outbox
//!
//! The sender-side alternative is an outbox: durably record every unacked
//! event per peer and flush on reconnect. That needs new per-event durable
//! state AND an eviction decision — a queue that grows while a peer is away for
//! a week is its own incident, and an unbounded store with no owner is a defect
//! this project has been bitten by before.
//!
//! Pull needs neither. The sender ALREADY has every event in its durable
//! transcript; the receiver ALREADY holds a per-room cursor. So backfill is
//! "give me events on this channel since my cursor" — the same shape as the
//! daemon's existing resume, crossing a peer boundary instead of a process one.
//! Nothing new is stored, so nothing new needs evicting.
//!
//! `DeliveryLedger` cannot serve this role, incidentally: it is per-peer
//! COUNTERS (attempts, acks, attempts-since-ack), so it can say a peer has not
//! acked in N attempts but not WHICH events it missed. Useful as a trigger,
//! useless as a queue.
//!
//! ## Ask always; do not detect
//!
//! A receiver cannot detect a gap whose frames never arrived — absence of an
//! event leaves no trace to notice. So the contract is to ASK on every
//! peer-connect rather than to ask when a gap is suspected. When the cursor is
//! current the answer is an empty page, which is cheap; detection is the part
//! with no signal, and asking is the part that is always safe.
//!
//! ## Duplicates are free
//!
//! Re-delivering an event the receiver already holds is harmless: events carry
//! a stable `event_id` and the receive path already dedups through the
//! recently-broadcast ring. That is what lets the request be sloppy about its
//! cursor — an overlapping page costs bandwidth, never correctness.
//!
//! Slice 1 was the request/response pair. Slice 2 (2026-09-14, the day the 5090
//! came back after six dark days and its board had none of the cards published
//! meanwhile) is the wiring: the routed forwarder asks every peer whenever
//! an authenticated session becomes ready ([`Airc::backfill_all_from_peer`]), and the transport's
//! inbound path serves a request the moment it is delivered ([`Airc::serve_backfill`]).
//!
//! ## Continuation belongs to the responder
//!
//! A node's transcript cursor is its OWN ingest sequence — the bus re-stamps every
//! event, local or foreign, at publish. It means nothing to another node. So the
//! request carries time bounds as filters. Paging uses an opaque `before`
//! cursor returned by that SAME responder for that SAME channel. Timestamp-only
//! continuation loses events when a page boundary splits a millisecond. The
//! capability echo prevents an older responder from silently ignoring this
//! cursor and returning the same tail as if history were exhausted.
//!
//! ## Coverage is a durable map, never one pass
//!
//! A pass that restarts at the responder's newest end can only ever cover what
//! fits in one pass: on 2026-12-16 a node was unreachable for eleven hours and
//! a claim published in them was still absent four days later. So the asker
//! keeps, per `(responder, channel)`, the newest responder position it has
//! ingested up to and every stretch below it not walked yet
//! ([`Coverage`]), written after each durably ingested page. A reconnect or a
//! restart continues those stretches; nothing is covered by a duplicate.
//!
//! ## The answer is signed forward frames
//!
//! The responder projects each envelope onto the wire exactly as the forwarder
//! would ([`build_forward_frame`](crate::route_forwarder::build_forward_frame) —
//! re-signed by the responding daemon, the same attribution a live relay carries),
//! and the asker delivers each frame through its inbound bridge: the same dedup,
//! the same channel remap, the same trust. Backfill cannot introduce anything a
//! live relay could not.

use std::time::Duration;

use airc_core::headers::Headers;
use airc_core::transcript::MentionTarget;
use airc_core::{Body, PeerId, RoomId, TranscriptCursor, TranscriptEvent};
use serde::{Deserialize, Serialize};

use crate::error::AircError;
use crate::Airc;

mod coverage;
mod pass;
mod reopen;

pub use coverage::{Coverage, HeadOutcome, Hole, PageFloor, Walked};
pub(crate) use pass::{PassEnd, ReopenStanding};
pub use reopen::BackfillReopen;
pub(crate) use reopen::{Asked, Reopens};

/// Header marking a command-bus request as a backfill ask. Present on the
/// request; absent on the reply (the reply is correlated by the bus).
pub const HEADER_AIRC_BACKFILL: &str = "airc.backfill";

/// Default ceiling on events returned by one backfill reply.
///
/// Bounded on purpose: a peer returning from a long absence could otherwise ask
/// for a page the size of the whole transcript. When the cap binds, the reply
/// says so (`truncated`) and the caller can ask again before `next_before` —
/// never a silent cap, which would present a partial history as a complete one.
pub const DEFAULT_BACKFILL_LIMIT: usize = 500;

/// A bounded history request for one channel hosted by the responder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackfillRequest {
    pub channel: RoomId,
    /// Legacy slice-one field retained for wire decoding only. It is NOT a
    /// valid position in a different owner's transcript; use `before`.
    pub since: Option<TranscriptCursor>,
    /// Caller's ceiling; the responder clamps to [`DEFAULT_BACKFILL_LIMIT`].
    pub limit: usize,
    /// Responder-clock lower bound (inclusive) on `occurred_at_ms`. The
    /// cross-node "since" — see the module doc.
    #[serde(default)]
    pub since_ms: Option<u64>,
    /// Responder-clock upper bound (exclusive), a filter rather than a paging
    /// position. Keep this unchanged when following `next_before`.
    #[serde(default)]
    pub until_ms: Option<u64>,
    /// Explicit support for responder-owned cursor paging. Missing on old
    /// requests, which remain parseable but cannot claim complete history.
    #[serde(default)]
    pub cursor_paging: bool,
    /// Opaque continuation from this responder's previous page of `channel`.
    /// Never put the requester's local transcript cursor here.
    #[serde(default)]
    pub before: Option<airc_bus::Cursor>,
    /// The responder position the asker already holds up to: nothing at or
    /// below it is sent, and a page that reaches it is the last one above it.
    #[serde(default)]
    pub after: Option<airc_bus::Cursor>,
    /// The asker keeps a [`Coverage`] map and needs each page's newest position.
    /// Missing on older requests, which are refused: a page without it cannot
    /// be recorded, so answering would present unrecorded history as recovered.
    #[serde(default)]
    pub coverage: bool,
}

/// The answered page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackfillResponse {
    pub channel: RoomId,
    pub events: Vec<TranscriptEvent>,
    /// True when the limit bound the page — there is MORE beyond it. The
    /// caller re-asks before `next_before`. Without this a
    /// truncated page is indistinguishable from a complete one, which is how a
    /// gap silently survives the mechanism built to close it.
    pub truncated: bool,
    /// Slice 2: the missed events as SIGNED forward frames, oldest first, for
    /// delivery through the asker's inbound bridge. `events` stays for the
    /// slice-1 wire shape and is empty when `frames` is used.
    #[serde(default)]
    pub frames: Vec<airc_protocol::Frame>,
    /// Echo of the responder-owned paging contract, absent on old responders.
    #[serde(default)]
    pub cursor_paging: bool,
    /// Position of the oldest RAW envelope examined, even when time filters or
    /// machine-local kinds leave no forwardable frames in this page.
    #[serde(default)]
    pub next_before: Option<airc_bus::Cursor>,
    /// Echo of the coverage contract, absent on older responders.
    #[serde(default)]
    pub coverage: bool,
    /// Position of the newest RAW envelope examined: what the asker's map
    /// records as covered once the page is ingested. `None` for an empty page.
    #[serde(default)]
    pub newest: Option<airc_bus::Cursor>,
    /// The generation of the responder's history: minted once in the store that
    /// holds its transcript, so a replaced transcript answers with another one.
    /// Positions recorded under one generation mean nothing under the next.
    #[serde(default)]
    pub history: Option<uuid::Uuid>,
    /// Whether the page met the request's `since_ms`. Required: a reply without
    /// it cannot say where a floored walk stopped, and is refused.
    pub floor: PageFloor,
}

/// What a page consumes of `raw` (the owner's order, oldest first) under the
/// floor `since_ms`: the index its consumed envelopes start at, and whether it
/// met the floor. It stops at the FIRST envelope older than the floor, reading
/// from the newest end, and consumes nothing from there down, so every envelope
/// it withholds lies below the position it names, whatever their own times are
/// (an owner whose wall clock stepped back keeps those reachable by a deeper
/// ask). `asked_before` is the request's own upper bound, which stands when the
/// page consumed nothing.
/// Index in `raw` (the owner's order, oldest first) of the first envelope
/// strictly after `after`: what lies before it the asker already holds.
pub fn held_through(
    raw: &[std::sync::Arc<airc_bus::Envelope>],
    after: Option<airc_bus::Cursor>,
) -> usize {
    after.map_or(0, |after| {
        raw.partition_point(|env| !env.cursor().is_after(&after))
    })
}

pub fn consume_above_floor(
    raw: &[std::sync::Arc<airc_bus::Envelope>],
    since_ms: Option<u64>,
    asked_before: Option<airc_bus::Cursor>,
) -> (usize, PageFloor) {
    let crossing =
        since_ms.and_then(|since| raw.iter().rposition(|env| env.occurred_at_ms < since));
    match crossing {
        None => (0, PageFloor::Above),
        Some(crossing) => (
            crossing + 1,
            PageFloor::Crossed {
                resume_before: raw
                    .get(crossing + 1)
                    .map(|env| env.cursor())
                    .or(asked_before),
            },
        ),
    }
}

/// First contact with a responder fetches only frames this recent; what lies
/// below stays in the asker's [`Coverage`] as unknown until a repair asks for it.
/// Later gaps lie between two known positions and are fetched whole.
pub const BACKFILL_LOOKBACK_MS: u64 = 24 * 60 * 60 * 1000;
/// Frames per page; a page rides one reply event.
pub const BACKFILL_PAGE: usize = 200;

/// The responder's pure selection: the newest `limit` envelopes with
/// `since_ms <= occurred_at_ms < until_ms`, oldest first, and whether the
/// window held more than fit. Pure so the paging contract is a unit test.
pub fn select_window(
    mut envs: Vec<airc_bus::Envelope>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    limit: usize,
) -> (Vec<airc_bus::Envelope>, bool) {
    envs.retain(|e| {
        since_ms.map(|s| e.occurred_at_ms >= s).unwrap_or(true) // JUSTIFIED unwrap_or: no lower bound = keep
            && until_ms.map(|u| e.occurred_at_ms < u).unwrap_or(true) // JUSTIFIED unwrap_or: no upper bound = keep
    });
    envs.sort_by_key(|e| (e.occurred_at_ms, e.event_id.0));
    let limit = limit.max(1);
    let truncated = envs.len() > limit;
    if truncated {
        let drop = envs.len() - limit;
        envs.drain(..drop);
    }
    (envs, truncated)
}

impl BackfillRequest {
    /// Recover a request from a received event, or `None` when the event is not
    /// a backfill ask. Total over arbitrary input: a malformed body from a peer
    /// is a non-request, never a panic.
    fn decode(headers: &Headers, body: &Body) -> Option<Self> {
        if headers.get(HEADER_AIRC_BACKFILL)?.as_str() != "request" {
            return None;
        }
        let Body::Json(value) = body else {
            return None;
        };
        Self::deserialize(value).ok()
    }
}

fn decode_page(
    value: serde_json::Value,
    request: &BackfillRequest,
) -> Result<BackfillResponse, AircError> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(AircError::Transport(format!("backfill peer: {error}")));
    }
    let response: BackfillResponse = serde_json::from_value(value)
        .map_err(|error| AircError::Crypto(format!("backfill reply decode: {error}")))?;
    if !response.cursor_paging {
        return Err(AircError::Transport(
            "backfill peer does not support responder cursor paging; history is incomplete"
                .to_string(),
        ));
    }
    if !response.coverage {
        return Err(AircError::Transport(
            "backfill peer does not report page positions; coverage cannot be recorded".to_string(),
        ));
    }
    // Positions that disagree with each other are refused before any frame is
    // ingested or any map is touched: a page that examined envelopes names its
    // newest, and a continuation never lies above it.
    let consistent = match (response.newest, response.next_before) {
        (None, _) => !response.truncated && response.frames.is_empty(),
        (Some(_), None) => true,
        (Some(newest), Some(next_before)) => !newest.is_before(&next_before),
    };
    if !consistent {
        return Err(AircError::Transport(
            "backfill reply positions are inconsistent".to_string(),
        ));
    }
    if response.history.is_none() {
        return Err(AircError::Transport(
            "backfill reply names no history generation".to_string(),
        ));
    }
    if let PageFloor::Crossed { resume_before } = response.floor {
        // A page can only meet a floor it was asked with, names where it
        // stopped inside what was asked, and is never also "more above".
        let inside = match (resume_before, request.before) {
            (Some(resume), Some(asked)) => !asked.is_before(&resume),
            (None, Some(_)) => false,
            (_, None) => true,
        } && match (resume_before, request.after) {
            (Some(resume), Some(held)) => held.is_before(&resume),
            _ => true,
        };
        if request.since_ms.is_none() || response.truncated || !inside {
            return Err(AircError::Transport(
                "backfill reply's floor position is inconsistent".to_string(),
            ));
        }
    }
    if response.channel != request.channel {
        return Err(AircError::Transport(
            "backfill reply channel does not match request".to_string(),
        ));
    }
    if response.truncated {
        let next = response.next_before.ok_or_else(|| {
            AircError::Transport("backfill incomplete page lacks continuation".to_string())
        })?;
        if request
            .before
            .is_some_and(|before| !next.is_before(&before))
        {
            return Err(AircError::Transport(
                "backfill continuation made no backward progress".to_string(),
            ));
        }
    }
    Ok(response)
}

fn exchange_headers() -> Headers {
    let mut headers = Headers::new();
    // Recovery exchanges are not history themselves. Otherwise subsequent
    // pages can recursively include earlier replies containing entire pages.
    headers.insert(
        airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS.to_string(),
        crate::publish::delivery_class_header_value(airc_bus::DeliveryClass::RequestResponse)
            .to_string(),
    );
    headers
}

impl Airc {
    /// Ask `peer` for one bounded owner-history page on `channel`.
    ///
    /// Time bounds filter the page. An empty page is exhausted only when
    /// `truncated` is false; otherwise `next_before` advances past the raw
    /// envelopes examined even if none matched. An old responder is an
    /// explicit unsupported result, not evidence of empty history.
    pub async fn request_backfill(
        &self,
        peer: PeerId,
        channel: RoomId,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        deadline: Duration,
    ) -> Result<BackfillResponse, AircError> {
        let room = self.backfill_dispatch_room(channel).await?;
        let request = BackfillRequest {
            channel,
            since: None,
            limit: BACKFILL_PAGE,
            since_ms,
            until_ms,
            cursor_paging: true,
            before: None,
            after: None,
            coverage: true,
        };
        self.request_backfill_page(peer, &room, request, deadline)
            .await
    }

    async fn backfill_dispatch_room(&self, channel: RoomId) -> Result<crate::Room, AircError> {
        if let Some(room) = self.room_by_channel(channel).await? {
            return Ok(room);
        }
        // The daemon gateway need not subscribe to a hosted project's room.
        // Its existing owner bridge supplies that authority, not its default room.
        if let Some(sink) = self.inbound_frame_sink() {
            if sink
                .backfill_channels()
                .await
                .map_err(AircError::Transport)?
                .contains(&channel)
            {
                return Ok(crate::Room::at_channel(self.home(), "", channel)?);
            }
        }
        Err(AircError::Route(format!(
            "backfill channel {channel} is not subscribed or hosted"
        )))
    }

    async fn request_backfill_page(
        &self,
        peer: PeerId,
        room: &crate::Room,
        request: BackfillRequest,
        deadline: Duration,
    ) -> Result<BackfillResponse, AircError> {
        if room.channel != request.channel {
            return Err(AircError::Route(
                "backfill channel differs from validated room".into(),
            ));
        }
        let mut headers = exchange_headers();
        headers.insert(HEADER_AIRC_BACKFILL.into(), "request".into());
        let body = Body::Json(
            serde_json::to_value(&request)
                .map_err(|e| AircError::Crypto(format!("backfill request encode: {e}")))?,
        );
        let pending = self
            .request(MentionTarget::Peer(peer), headers, body, deadline)
            .await?;
        let reply = self.await_reply(pending).await?;
        let Body::Json(value) = reply.body() else {
            return Err(AircError::Crypto(
                "backfill reply carried no JSON body".to_string(),
            ));
        };
        decode_page(value.clone(), &request)
    }

    /// Answer a backfill request from the daemon owner's durable transcript.
    ///
    /// Returns the number of frames sent. Unavailable history, unhosted rooms,
    /// and unsupported paging receive an error-only reply, never an empty
    /// success. Old decoders also reject that shape instead of claiming that
    /// a failed read exhausted history.
    pub async fn serve_backfill(
        &self,
        request_event: &crate::VerifiedAddressed,
    ) -> Result<usize, AircError> {
        if request_event.kind() != crate::AddressedKind::Command
            || request_event.to() != self.peer_id()
        {
            return Err(AircError::Transport(
                "backfill requires a verified request to this identity".into(),
            ));
        }
        let request = BackfillRequest::decode(request_event.headers(), request_event.body())
            .ok_or_else(|| AircError::Transport("invalid addressed backfill request".into()))?;

        let response = self.backfill_response(&request).await;
        let value = match &response {
            Ok(response) => serde_json::to_value(response)?,
            Err(error) => serde_json::json!({"error": error.to_string()}),
        };
        self.reply(request_event, exchange_headers(), Body::Json(value))
            .await?;
        let response = response?;
        tracing::info!(
            target: "airc::backfill",
            channel = %request.channel,
            sent = response.frames.len(),
            truncated = response.truncated,
            "served an owner history page"
        );
        Ok(response.frames.len())
    }

    async fn backfill_response(
        &self,
        request: &BackfillRequest,
    ) -> Result<BackfillResponse, AircError> {
        if !request.cursor_paging {
            return Err(AircError::Transport(
                "backfill requires responder cursor paging; legacy history recovery is incomplete"
                    .to_string(),
            ));
        }
        if !request.coverage {
            return Err(AircError::Transport(
                "backfill requires the coverage contract; an unrecorded page is not recovery"
                    .to_string(),
            ));
        }
        if request.since.is_some() {
            return Err(AircError::Transport(
                "requester transcript cursor cannot select responder history".to_string(),
            ));
        }
        let sink = self.inbound_frame_sink().ok_or_else(|| {
            AircError::Transport("backfill owner history is unavailable".to_string())
        })?;
        let history = pass::history_generation(sink.as_ref()).await?;
        let limit = request.limit.clamp(1, DEFAULT_BACKFILL_LIMIT);
        let mut raw = sink
            .backfill_page(request.channel, request.before, limit + 1)
            .await
            .map_err(AircError::Transport)?;
        let more = raw.len() > limit;
        if more {
            raw.drain(..raw.len() - limit);
        }
        let held = held_through(&raw, request.after);
        let (above_floor, floor) =
            consume_above_floor(&raw[held..], request.since_ms, request.before);
        let consumed_from = held + above_floor;
        // A page that met its floor, or reached what the asker holds, ends the
        // walk there: it is not "more above".
        let truncated = more && floor == PageFloor::Above && held == 0;
        let next_before = if truncated {
            raw.first().map(|env| env.cursor())
        } else {
            None
        };
        let newest = raw.last().map(|env| env.cursor());
        // Continue from the raw owner cursor, NOT the oldest returned frame:
        // machine-local kinds may yield an empty full page.
        let mut frames = Vec::with_capacity(raw.len() - consumed_from);
        for env in raw[consumed_from..].iter().filter(|env| {
            request
                .until_ms
                .is_none_or(|until| env.occurred_at_ms < until)
        }) {
            if let Some(frame) = crate::route_forwarder::build_forward_frame(self, env, false)
                .map_err(AircError::Transport)?
            {
                frames.push(frame);
            }
        }
        Ok(BackfillResponse {
            channel: request.channel,
            events: Vec::new(),
            truncated,
            frames,
            cursor_paging: true,
            next_before,
            coverage: true,
            newest,
            history: Some(history),
            floor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_core::EventId;

    fn a_request() -> BackfillRequest {
        BackfillRequest {
            channel: RoomId::from_uuid(uuid::Uuid::from_u128(0xB4CF111)),
            since: Some(TranscriptCursor {
                lamport: 42,
                event_id: EventId::new(),
            }),
            limit: 100,
            since_ms: None,
            until_ms: None,
            cursor_paging: true,
            before: None,
            after: None,
            coverage: true,
        }
    }

    // what this catches: a peer's malformed or unrelated frame being read as a
    // backfill ask. `serve_backfill` answers from the durable transcript, so a
    // parser that accepted junk would turn any garbage frame into a transcript
    // disclosure. Both the header AND a well-formed body are required.
    #[test]
    fn only_a_well_formed_backfill_request_parses() {
        let mut headers = Headers::new();
        headers.insert(HEADER_AIRC_BACKFILL.into(), "request".into());
        let good = Body::Json(serde_json::to_value(a_request()).unwrap());
        assert!(BackfillRequest::decode(&headers, &good).is_some());
        assert!(BackfillRequest::decode(&Headers::new(), &good).is_none());
        assert!(BackfillRequest::decode(&headers, &Body::text("not json")).is_none());
        assert!(BackfillRequest::decode(
            &headers,
            &Body::Json(serde_json::json!({"nonsense": true}))
        )
        .is_none());
        headers.insert(HEADER_AIRC_BACKFILL.into(), "response".into());
        assert!(BackfillRequest::decode(&headers, &good).is_none());
    }
    // what this catches: the round-trip that carries the whole feature. If
    // `since` stops surviving encode/decode, backfill silently degrades to
    // "newest page" — it would still return events, still look like it worked,
    // and quietly stop closing the gap it exists to close.
    #[test]
    fn a_request_survives_the_wire_with_its_cursor_intact() {
        let original = a_request();
        let encoded = serde_json::to_value(&original).unwrap();
        let decoded: BackfillRequest = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(
            decoded.since.as_ref().map(|c| c.lamport),
            Some(42),
            "the cursor is the whole request — losing it makes the answer arbitrary"
        );
    }

    // what this catches: a truncated page presented as a complete one. Without
    // `truncated`, a peer returning from a long absence gets the oldest N events
    // it missed and no indication that more exist — the gap survives the
    // mechanism built to close it, which is worse than not backfilling at all
    // because it looks fixed.
    #[test]
    fn a_bounded_page_says_that_it_was_bounded() {
        let full = BackfillResponse {
            channel: RoomId::from_uuid(uuid::Uuid::from_u128(1)),
            events: Vec::new(),
            truncated: true,
            frames: Vec::new(),
            cursor_paging: true,
            next_before: Some(airc_bus::Cursor::new(
                airc_bus::Seq::new(3, 7),
                EventId::from_u128(8),
            )),
            coverage: true,
            newest: None,
            history: None,
            floor: PageFloor::Above,
        };
        let decoded: BackfillResponse =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert!(
            decoded.truncated,
            "the `there is more` bit must survive the wire"
        );
        assert_eq!(decoded.next_before, full.next_before);
    }

    fn env_at(ms: u64, id: u128) -> airc_bus::Envelope {
        let mut e = airc_bus::Envelope::new(
            RoomId::from_uuid(uuid::Uuid::from_u128(9)),
            (PeerId::from_u128(8), airc_core::ClientId::new()),
            airc_bus::envelope::Kind::Event,
            airc_bus::envelope::DeliveryClass::Durable,
            bytes::Bytes::new(),
        );
        e.event_id = EventId::from_u128(id);
        e.occurred_at_ms = ms;
        e
    }

    // what this catches: the paging contract a returning node walks — the window
    // is inclusive below / exclusive above, the NEWEST `limit` survive when it
    // overflows, oldest first, and `truncated` says there is an older page.
    #[test]
    fn select_window_keeps_the_newest_page_of_a_time_window_and_says_when_it_overflowed() {
        let envs = vec![
            env_at(10, 1),
            env_at(30, 3),
            env_at(20, 2),
            env_at(40, 4),
            env_at(50, 5),
        ];
        let (page, truncated) = select_window(envs.clone(), Some(20), Some(50), 2);
        assert!(
            truncated,
            "three events in [20,50) do not fit a page of two"
        );
        assert_eq!(
            page.iter().map(|e| e.occurred_at_ms).collect::<Vec<_>>(),
            vec![30, 40]
        );
        let (all, truncated) = select_window(envs, None, None, 10);
        assert!(!truncated);
        assert_eq!(
            all.iter().map(|e| e.occurred_at_ms).collect::<Vec<_>>(),
            vec![10, 20, 30, 40, 50]
        );
    }

    // what this catches: the slice-2 fields ride the wire and an old (slice-1)
    // request without them still parses — a fleet mid-update keeps talking.
    #[test]
    fn a_time_bounded_request_and_a_slice_one_request_both_parse() {
        let mut r = a_request();
        r.since_ms = Some(1_700_000_000_000);
        r.until_ms = Some(1_700_000_100_000);
        let value = serde_json::to_value(&r).unwrap();
        assert_eq!(BackfillRequest::deserialize(&value).unwrap(), r);
        let old = serde_json::json!({"channel": r.channel, "since": null, "limit": 7});
        let parsed = BackfillRequest::deserialize(&old).unwrap();
        assert_eq!(parsed.limit, 7);
        assert!(parsed.since_ms.is_none() && parsed.until_ms.is_none());
        assert!(!parsed.cursor_paging && parsed.before.is_none());
    }

    #[test]
    fn old_empty_replies_and_read_errors_never_mean_exhausted_history() {
        let request = a_request();
        let old = serde_json::json!({
            "channel": request.channel, "events": [], "frames": [], "truncated": false
        });
        // an old reply carries no `floor`: it is refused at decode, whatever
        // else it says, never read as a page that met no floor
        assert!(decode_page(old, &request).is_err());
        let failed = serde_json::json!({"error": "owner history read failed"});
        assert!(serde_json::from_value::<BackfillResponse>(failed.clone()).is_err());
        let error = decode_page(failed, &request).unwrap_err().to_string();
        assert!(error.contains("owner history read failed"), "{error}");
    }

    #[test]
    fn continuation_requires_progress_even_when_no_frames_pass_the_filter() {
        let mut request = a_request();
        let cursor = airc_bus::Cursor::new(airc_bus::Seq::new(2, 40), EventId::new());
        let mut response = BackfillResponse {
            channel: request.channel,
            events: Vec::new(),
            frames: Vec::new(),
            truncated: true,
            cursor_paging: true,
            next_before: Some(cursor),
            coverage: true,
            newest: Some(cursor),
            history: Some(uuid::Uuid::from_u128(7)),
            floor: PageFloor::Above,
        };
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_ok());
        request.before = Some(cursor);
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
        response.next_before = None;
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
        // a responder that does not report page positions is refused, never read
        // as a page whose coverage cannot be recorded
        request.before = None;
        response.next_before = Some(cursor);
        response.coverage = false;
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
        // positions that disagree are refused before anything is ingested: a
        // truncated page with no newest position, and a reply with no history
        // generation (Codex's review of #1759: head_walked would read the first
        // as an empty history and drop the map)
        response.coverage = true;
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_ok());
        response.newest = None;
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
        response.newest = Some(cursor);
        response.history = None;
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
        response.truncated = false;
        response.channel = RoomId::new();
        assert!(decode_page(serde_json::to_value(&response).unwrap(), &request).is_err());
    }

    fn aged(counter: u64, occurred_at_ms: u64) -> std::sync::Arc<airc_bus::Envelope> {
        let mut env = airc_bus::Envelope::new(
            RoomId::from_uuid(uuid::Uuid::from_u128(1)),
            (PeerId::from_u128(1), airc_core::ClientId::from_u128(1)),
            airc_bus::envelope::Kind::Message,
            airc_bus::DeliveryClass::Durable,
            bytes::Bytes::new(),
        )
        .with_event_id(EventId::from_u128(counter as u128));
        env.seq = airc_bus::Seq::new(1, counter);
        env.occurred_at_ms = occurred_at_ms;
        std::sync::Arc::new(env)
    }

    // what this catches: the page that crosses the floor losing the envelopes it
    // withheld (Codex's review of #1759: continuing from the whole raw page's
    // oldest position skips them for good), in each shape the crossing takes: in
    // the middle of a page, a page that is all older (the ask's own bound stands),
    // a page that is all newer, and an owner whose clock stepped back, where the
    // walk stops at the FIRST older envelope so the newer one below it stays
    // reachable.
    #[test]
    fn a_page_stops_at_the_first_envelope_older_than_its_floor_and_names_where() {
        let asked = airc_bus::Cursor::new(airc_bus::Seq::new(1, 99), EventId::from_u128(99));
        let at = |env: &std::sync::Arc<airc_bus::Envelope>| env.cursor();
        // oldest first: 10 and 11 are old, 12 and 13 are recent
        let raw = vec![aged(10, 50), aged(11, 60), aged(12, 500), aged(13, 600)];
        assert_eq!(
            consume_above_floor(&raw, Some(100), Some(asked)),
            (
                2,
                PageFloor::Crossed {
                    resume_before: Some(at(&raw[2]))
                }
            ),
            "the next ask, before the oldest consumed, starts at the first withheld"
        );
        assert_eq!(
            consume_above_floor(&raw, Some(1_000), Some(asked)),
            (
                4,
                PageFloor::Crossed {
                    resume_before: Some(asked)
                }
            ),
            "nothing consumed: the ask's own upper bound stands"
        );
        assert_eq!(
            consume_above_floor(&raw, Some(1_000), None),
            (
                4,
                PageFloor::Crossed {
                    resume_before: None
                }
            )
        );
        assert_eq!(
            consume_above_floor(&raw, Some(10), Some(asked)),
            (0, PageFloor::Above)
        );
        assert_eq!(
            consume_above_floor(&raw, None, Some(asked)),
            (0, PageFloor::Above)
        );
        assert_eq!(
            consume_above_floor(&[], Some(100), Some(asked)),
            (0, PageFloor::Above)
        );
        // the clock stepped back: 21 is old, 20 below it is recent again
        let stepped = vec![aged(20, 700), aged(21, 50), aged(22, 800)];
        assert_eq!(
            consume_above_floor(&stepped, Some(100), Some(asked)),
            (
                2,
                PageFloor::Crossed {
                    resume_before: Some(at(&stepped[2]))
                }
            ),
            "it stops at the first older envelope; the newer one below it is not sent and not skipped"
        );
    }

    // what this catches: a page sending what the asker already holds, or what
    // lies below a stretch's lower edge (Codex's review of #1759 at ce451da8: a
    // repeated newest-end page with few new events carried the rows below the
    // head, old ones included). Only envelopes strictly after `after` are
    // consumed, and the floor is met only among those.
    #[test]
    fn a_page_consumes_nothing_at_or_below_what_the_asker_holds() {
        let raw = vec![aged(10, 50), aged(11, 60), aged(12, 500), aged(13, 600)];
        assert_eq!(held_through(&raw, None), 0);
        assert_eq!(held_through(&raw, Some(raw[1].cursor())), 2);
        assert_eq!(held_through(&raw, Some(raw[3].cursor())), 4);
        let below_all = airc_bus::Cursor::new(airc_bus::Seq::new(1, 3), EventId::from_u128(3));
        assert_eq!(held_through(&raw, Some(below_all)), 0);
        // above the held position nothing is old: the floor is not met, though
        // older rows sit in the same raw page
        let held = held_through(&raw, Some(raw[1].cursor()));
        assert_eq!(
            consume_above_floor(&raw[held..], Some(100), None),
            (0, PageFloor::Above)
        );
    }

    // what this catches: a reply whose floor position the asker would record
    // although it cannot be true: a floor met with none asked, a position above
    // what was asked, a floor met on a page that also says there is more, and a
    // reply with no floor field at all.
    #[test]
    fn a_reply_whose_floor_position_cannot_be_true_is_refused() {
        let mut request = a_request();
        let asked = airc_bus::Cursor::new(airc_bus::Seq::new(2, 40), EventId::from_u128(40));
        let below = airc_bus::Cursor::new(airc_bus::Seq::new(2, 30), EventId::from_u128(30));
        let above = airc_bus::Cursor::new(airc_bus::Seq::new(2, 50), EventId::from_u128(50));
        request.before = Some(asked);
        request.since_ms = Some(1_000);
        let mut response = BackfillResponse {
            channel: request.channel,
            events: Vec::new(),
            frames: Vec::new(),
            truncated: false,
            cursor_paging: true,
            next_before: None,
            coverage: true,
            newest: Some(below),
            history: Some(uuid::Uuid::from_u128(7)),
            floor: PageFloor::Crossed {
                resume_before: Some(below),
            },
        };
        let decode = |response: &BackfillResponse, request: &BackfillRequest| {
            decode_page(serde_json::to_value(response).unwrap(), request)
        };
        assert!(decode(&response, &request).is_ok());
        response.floor = PageFloor::Crossed {
            resume_before: Some(asked),
        };
        assert!(decode(&response, &request).is_ok(), "nothing consumed");
        response.floor = PageFloor::Crossed {
            resume_before: Some(above),
        };
        assert!(decode(&response, &request).is_err(), "above what was asked");
        response.floor = PageFloor::Crossed {
            resume_before: None,
        };
        assert!(
            decode(&response, &request).is_err(),
            "an asked bound was dropped"
        );
        response.floor = PageFloor::Crossed {
            resume_before: Some(below),
        };
        request.since_ms = None;
        assert!(decode(&response, &request).is_err(), "no floor was asked");
        request.since_ms = Some(1_000);
        response.truncated = true;
        response.next_before = Some(below);
        assert!(
            decode(&response, &request).is_err(),
            "met the floor and more above"
        );
        let mut bare = serde_json::to_value(&response).unwrap();
        bare.as_object_mut().unwrap().remove("floor");
        assert!(decode_page(bare, &request).is_err(), "no floor field");
    }
}
