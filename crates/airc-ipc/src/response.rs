//! Daemon → client responses. Symmetric to `request.rs` — typed
//! enum, wire-tagged by `kind`.
//!
//! Owner-core model: live events and inbox pages cross the IPC boundary
//! as **opaque airc-wire bytes** (`airc_wire::encode(&Envelope)`) — the
//! daemon encodes each selected event and the client decodes it. IPC
//! framing serializes those bytes as a CBOR sequence into its own buffer.
//! Event emission can borrow the wire buffer, avoiding an intermediate
//! full payload copy. The IPC layer stays ignorant of the envelope's
//! shape (no `airc-bus` dependency leaks here).

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use airc_core::{EventId, PeerId, RoomId};

use crate::request::IpcCursor;

/// One response to a `Request`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Fresh challenge consumed only on this IPC connection.
    AddressedChallenge(airc_protocol::addressed_attach::AttachChallenge),
    /// Response to `Ping`.
    Pong,
    /// Response to `Status`.
    Status(StatusResponse),
    /// Response to `Inbox` — durable envelopes (airc-wire bytes) + a
    /// "newest cursor" the caller threads back on the next call to keep
    /// the stream consume-once.
    Inbox(InboxResponse),
    ScanInbox(ScanInboxResponse),
    /// Response to `CountInbox`: three numbers, never an event.
    CountInbox(airc_core::HistoryCount),
    /// **Card a1562dbc.** Response to `RoomTip` — the cursor of the
    /// newest durable event on the requested channel, straight from the
    /// store's index. No envelope bytes ride along: the probe returns
    /// the cursor value only, never a copy of an event body.
    RoomTip(RoomTipResponse),
    /// A room's work board from the daemon's rows.
    WorkBoard(WorkBoardResponse),
    /// Response to `PeerIdentityCard` — the peer's durable identity-index
    /// row (opaque `Identity` JSON + LWW `version`), or `None` when the peer
    /// has never published a card. The identity analog of `RoomTip`: the
    /// daemon answers from its owner-core `scoped_state` index, never by
    /// replaying the room.
    PeerIdentityCard(PeerIdentityCardResponse),
    /// **airc#1341.** Response to `Presence` — the channel's live ephemeral
    /// entries, each an `airc_wire::encode(&Envelope)` buffer (the `Inbox`
    /// encoding, so one client decoder serves both).
    Presence(PresenceResponse),
    /// **#270/#241.** Response to `ListRooms` — the scope's durable
    /// subscribed-room registry (parted rooms excluded). Answered from
    /// the coordinator store's subscriptions table, never inferred from
    /// transcript traffic.
    Rooms(RoomsResponse),
    /// **#1306 slice 2.** Response to `DeliveryStats` — per-peer
    /// delivery-ledger rows from the daemon's routed forwarder.
    DeliveryStats(DeliveryStatsResponse),
    /// One live event emitted by an `Attach` stream — the airc-wire
    /// encoding of the bus `Envelope`. The client decodes via
    /// `airc_wire::decode`.
    Event {
        envelope: Vec<u8>,
    },
    /// One addressed frame for an `AttachAddressed` stream's peer, exactly as
    /// its sender sealed and signed it. Never a bus event.
    Addressed {
        frame: airc_protocol::Frame,
    },
    /// **Card 7d5b6a65.** Emitted by an `Attach` stream when the
    /// client requested `coalesce_backlog: true` and the daemon had
    /// backlog to catch up on. ONE summary frame per attach catch-up,
    /// then the stream transitions to live tail; each subsequent live
    /// event arrives as its own `Event` frame.
    ///
    /// `skipped` is the count of historical events the daemon
    /// suppressed during catch-up. `advanced_to` is the cursor the
    /// daemon resumed from — the client may persist this and pass it
    /// as `from` on a future reconnect to skip the same backlog
    /// without `from_now`. When `skipped: 0`, the catch-up phase was
    /// empty (no backlog at attach time) and the frame is suppressed
    /// — the daemon emits this variant only when it actually omitted
    /// at least one event.
    AttachCursorAdvanced {
        skipped: u64,
        advanced_to: IpcCursor,
        /// The room this frame speaks for on a channel-SET attach, where one
        /// stream carries several rooms; `None` on a single-channel attach.
        /// Wire-compatible both ways: old readers ignore it, old daemons omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<airc_core::RoomId>,
        /// `skipped` is a lower bound: the daemon's backward count stopped
        /// at its cap before reaching the bookmark. Say "at least". Omitted
        /// when false, so the wire is unchanged for every exact count.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        skipped_at_least: bool,
    },
    /// Response to `Publish` / `Send` — the owner-assigned receipt.
    Publish(PublishResponse),
    /// Response to `ListPeers` — the daemon's currently-enrolled
    /// peers (peer_id + URL-safe-no-padding base64 pubkey).
    Peers(PeersResponse),
    /// **Card 4b6a0ffa (#33).** Response to `RouteEndpoints` — the
    /// dialable endpoints this daemon currently advertises in its
    /// account-registry beacon. Short-lived CLI publishers (`airc
    /// registry sync`) read these back instead of advertising their
    /// own dead listener or overwriting the gist endpoint-less.
    RouteEndpoints(RouteEndpointsResponse),
    /// Generic success for ops that don't return data (`AddPeer`,
    /// `RemovePeer`, `Stop`, and the initial `Attach` ack).
    Ok,
    /// Failure — typed message so the client can render it.
    Error {
        message: String,
    },
}

impl Response {
    /// Borrow an already-encoded event for emission without copying its payload
    /// into a Vec. The slice deliberately retains the existing sequence encoding
    /// in CBOR and JSON; CBOR byte strings are rejected by installed Vec readers.
    pub fn event_ref(envelope: &[u8]) -> impl Serialize + '_ {
        #[derive(Serialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum EventRef<'a> {
            Event { envelope: &'a [u8] },
        }
        EventRef::Event { envelope }
    }
}

/// Daemon health/state snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusResponse {
    /// Peer UUID as the hyphenated string form.
    pub peer_id: String,
    /// Seconds since daemon start.
    pub uptime_seconds: u64,
    /// IPC protocol version spoken by this daemon. Missing means the
    /// daemon predates status metadata and should be treated as stale
    /// by lifecycle code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_protocol_version: Option<u32>,
    /// Build commit baked into the daemon binary. Missing means
    /// unknown/old daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_commit: Option<String>,
    /// Build branch baked into the daemon binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_branch: Option<String>,
    /// Executable path of the daemon process. This is diagnostics
    /// only; lifecycle decisions use protocol + build metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// Count of remote peers this daemon currently holds a LIVE LAN
    /// connection to — the set room broadcast actually fans out to
    /// (`RoutedForwarder` forwards only over `connected_peers()`),
    /// refreshed by the daemon's route-refresh loop. `0` while
    /// enrolled peers exist means a room send reaches NO remote peer:
    /// the signal `airc send` surfaces so a broken fan-out can't
    /// masquerade as success (the enrolled-peer "address book" count
    /// alone hid this). `#[serde(default)]`: a daemon predating this
    /// field decodes as `0` — treated as "unknown / none", which the
    /// receipt frames honestly rather than as confirmed reach.
    #[serde(default)]
    pub connected_lan_peers: usize,
    /// Live IPC connections the daemon holds right now (request sockets
    /// in flight + attach streams). `None` = the daemon predates the
    /// field — not zero. A number that climbs while its clients hold a
    /// flat count is a daemon keeping dead streams (card e28889cc).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<usize>,
    /// Live router channel states. None means this daemon cannot report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_count: Option<usize>,
    /// Router-held ring entries. None means this daemon cannot report the count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_entries_total: Option<usize>,
    /// Payload + header bytes the rings retain (not allocator bytes). None
    /// means this daemon cannot report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_bytes_total: Option<usize>,
    /// Durable ring entries still awaiting persistence; not a measured leak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring_pinned_total: Option<usize>,
    /// Occupied write admission slots, INCLUDING reserved permits. Excludes
    /// the writer's in-flight/retry batch; not an exact count of queued messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_behind_queued: Option<usize>,
    /// Live subscriber queue occupancy. Excludes historical replay snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_queue_depth_total: Option<usize>,
    /// Largest live subscriber queue occupancy observed in this snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_queue_depth_max: Option<usize>,
    /// Whether this daemon serves an `Attach` that names a CHANNEL SET
    /// ([`crate::request::AttachRequest::channels`]) on one stream. The
    /// typed capability a client reads to choose the attach shape, so a
    /// newer airc-lib against an older daemon never has to recognise a
    /// rejection by its message text. `#[serde(default)]`: a daemon
    /// predating the field decodes as `false`, and the client attaches
    /// per channel as it always did.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attach_channel_sets: bool,
}

#[inline]
fn is_false(value: &bool) -> bool {
    !*value
}

/// One entry in the `Peers` response. Mirrors `peers_store::StoredPeer`
/// but lives in `ipc` so the client doesn't need to depend on the
/// daemon's storage module.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerEntry {
    pub peer_id: PeerId,
    pub pubkey_b64: String,
}

/// Snapshot of enrolled peers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeersResponse {
    pub peers: Vec<PeerEntry>,
}

/// The scope's durable subscribed rooms (#270/#241).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomsResponse {
    pub rooms: Vec<IpcRoomInfo>,
}

/// One subscribed room, straight from the coordinator store's
/// subscriptions table. `name` is the human channel name (`general`,
/// `project-x`); `room_id` is the converged UUID clients address
/// events with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcRoomInfo {
    pub room_id: RoomId,
    pub name: String,
    pub joined_at_ms: u64,
    /// The scope's default channel (`airc msg` with no `--room`).
    pub is_default: bool,
}

/// **#1306 slice 2.** Per-peer delivery-ledger rows. The wiring split is
/// the same as `route_endpoints` / `connected_lan_peers`: the concrete
/// ledger lives on an `airc-lib` handle this crate must not depend on,
/// so the host's route-refresh loop snapshots it into `DaemonState`
/// each tick and the daemon serves that snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeliveryStatsResponse {
    pub peers: Vec<IpcPeerDeliveryStats>,
    /// When the host completed this snapshot. Absent before the first refresh
    /// or with an older daemon; absence is not a current empty ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_at_ms: Option<u64>,
    /// Connected LAN peers at the same refresh as `peers`, not a second IPC read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_lan_peers: Option<usize>,
}

/// One peer's end-to-end delivery accounting — mirrors
/// `airc-lib`'s `PeerDeliveryStats` the way `IpcRouteEndpoint` mirrors
/// `RouteEndpoint`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcPeerDeliveryStats {
    pub peer_id: PeerId,
    /// Frames flushed to this peer's connection (kernel buffer, not
    /// enqueue).
    pub attempts: u64,
    /// Typed delivery acks received back (any outcome — each proves the
    /// pipe and the remote daemon end-to-end).
    pub acked: u64,
    /// Flushed frames since the last ack — the suspect trigger.
    pub attempts_since_ack: u32,
    pub last_attempt_ms: Option<u64>,
    /// Wall stamp of the last ack — "last confirmed delivery: N ago".
    pub last_ack_ms: Option<u64>,
    /// Measured send→ack round trip (EMA).
    pub rtt_ema_ms: Option<u32>,
    /// The connection is presumed half-open; route refresh will drop +
    /// re-dial it.
    pub suspect: bool,
}

/// Result of an `Inbox` pull: durable envelopes (airc-wire bytes) + the
/// cursor to feed back as `since` on the next call. Envelopes are in
/// total order `(epoch, counter, event_id)`, oldest → newest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxResponse {
    /// Up to `limit` envelopes matching the request, each an
    /// `airc_wire::encode(&Envelope)` buffer.
    pub envelopes: Vec<Vec<u8>>,
    /// Cursor of the newest envelope in `envelopes`. `None` when the
    /// page was empty — the caller's `since` stays authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest: Option<IpcCursor>,
    /// The page was CUT before `limit` and more events follow `newest`.
    /// A page is bounded by bytes as well as by count (card: the M5
    /// daemon answered one 23.9 MB page — 1024 events of ~23 KB
    /// prompts — every 6 s for six hours, each one refused by the
    /// 16 MiB frame cap, each one dropping the client's connection).
    /// A client's paging loop continues on `has_more || count == limit`;
    /// an old daemon never sets it, so `count < limit` still reads as
    /// exhausted there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_more: bool,
}

/// A room's work board from the daemon's rows (#1731). A struct, because `Response` is internally
/// tagged and serde cannot carry an enum newtype under an internal tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkBoardResponse {
    pub board: WorkBoardRows,
}

/// What a room's rows can answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkBoardRows {
    /// The rows hold the room's log through their cursor: the board in `airc-work-store`'s rows
    /// form, its stored bytes undecoded (`board_from_rows` decodes it once).
    Live(#[serde(with = "serde_bytes")] Vec<u8>),
    /// The rows are being rebuilt: the room's log is its board's only source until they are live.
    Rebuilding,
}

/// Result of a `RoomTip` probe (card a1562dbc): the durable tip of one
/// channel. Mirrors `InboxResponse.newest`'s wire shape (`tip` absent
/// when the room has no durable history) so the two cursors are
/// interchangeable as watermark inputs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomTipResponse {
    /// Cursor of the newest durable event on the channel. `None` (and
    /// absent on the wire) when the room has no durable events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip: Option<IpcCursor>,
}

/// Result of a `Presence` read (airc#1341): one wire-encoded envelope per live
/// coalesced entry on the channel. Empty when nobody is present.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PresenceResponse {
    /// Each an `airc_wire::encode(&Envelope)` buffer.
    pub envelopes: Vec<Vec<u8>>,
}

/// Result of a `PeerIdentityCard` resolve: the peer's durable
/// identity-index row, or `None` (absent on the wire) when the peer has
/// never published a card. The identity analog of [`RoomTipResponse`] —
/// answered from the daemon's owner-core `scoped_state` index.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerIdentityCardResponse {
    /// The stored identity-index row, or `None` when no card exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<IpcIdentityCard>,
}

/// One peer's durable identity-index row as it crosses IPC: the opaque
/// serialized `Identity` JSON plus its LWW `version` (the card's
/// `emitted_at_ms`). Mirrors `airc_store::StoredScopedState`'s
/// `(value_json, version)` without leaking the store type across the
/// boundary — this crate sits below airc-lib/airc-store's consumers,
/// exactly like `IpcRouteEndpoint` mirrors `RouteEndpoint`. The client
/// (`airc-lib`) reconstructs the typed `PeerIdentityCard` from these two
/// fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcIdentityCard {
    /// Serialized `airc_core::identity::Identity` JSON. Opaque here.
    pub value_json: String,
    /// LWW version — the card's `emitted_at_ms`, recorded verbatim.
    pub version: i64,
}

/// One dialable endpoint advertised by the daemon (card 4b6a0ffa /
/// #33). Mirrors `airc_lib::RouteEndpoint` — same `kind`-tagged
/// snake_case wire shape — without leaking the lib type across the
/// IPC boundary (this crate sits below `airc-lib` in the dependency
/// graph, exactly like `IpcDelivery` mirrors the bus class). The
/// conversion lives in `airc-cli`, the only crate that sees both.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcRouteEndpoint {
    LanTcp {
        #[serde(with = "socket_addr_string")]
        addr: SocketAddr,
    },
    TailscaleTcp {
        #[serde(with = "socket_addr_string")]
        addr: SocketAddr,
    },
    Udp {
        #[serde(with = "socket_addr_string")]
        addr: SocketAddr,
    },
    Relay {
        url: String,
    },
    Reticulum {
        destination: String,
    },
    WebRtcSignaling {
        url: String,
    },
}

/// `SocketAddr` as its `Display`/`FromStr` string on the wire,
/// EXPLICITLY. std's serde impl picks string vs. struct form off the
/// format's `is_human_readable`, which does not round-trip through
/// the CBOR frame codec — and an implicit format-dependent shape is
/// not a contract. One spelled-out shape (`"10.0.0.2:7717"`), pinned
/// by the literal-JSON tests below, identical in JSON and CBOR.
mod socket_addr_string {
    use std::net::SocketAddr;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(addr: &SocketAddr, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(addr)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SocketAddr, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Result of a `RouteEndpoints` probe: every endpoint the daemon's
/// registry glue currently advertises. Empty means the daemon is up
/// but not dialable (no LAN listener bound, no relay) — the caller
/// must treat that exactly like "no daemon" for publish decisions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteEndpointsResponse {
    pub endpoints: Vec<IpcRouteEndpoint>,
}

/// Owner-assigned receipt returned by `Send` / `Publish`. The
/// `(epoch, counter)` seq IS the authoritative total order; wall-clock
/// `occurred_at` lives on the envelope itself (decode from inbox/attach
/// bytes if a client needs it), so it isn't duplicated here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishResponse {
    pub event_id: EventId,
    /// Generational epoch of the assigned `(epoch, counter)` seq.
    pub epoch: u64,
    /// Monotonic counter within the epoch.
    pub counter: u64,
    /// Owner-stamped wall-clock at publish (informational; the
    /// authoritative order is `(epoch, counter)`).
    pub occurred_at_ms: u64,
    pub channel_id: RoomId,
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a work board answer the frame codec cannot carry (an enum newtype under
    // `Response`'s internal tag failed to decode: "invalid type: Option value, expected unit"), or
    // rows that travel as a CBOR array of integers instead of one byte string.
    #[test]
    fn work_board_answers_round_trip_through_the_frame_codec() {
        for board in [
            WorkBoardRows::Live(vec![0xa1, 0, 0xff]),
            WorkBoardRows::Rebuilding,
        ] {
            let original = Response::WorkBoard(WorkBoardResponse { board });
            let payload = crate::codec::encode_frame_payload(&original).unwrap();
            let decoded: Response = ciborium::from_reader(payload.as_slice()).unwrap();
            assert_eq!(decoded, original);
        }
        let live = Response::WorkBoard(WorkBoardResponse {
            board: WorkBoardRows::Live(vec![7; 64]),
        });
        let payload = crate::codec::encode_frame_payload(&live).unwrap();
        assert!(
            payload.len() < 64 + 48,
            "64 bytes travel as one byte string: {}",
            payload.len()
        );
    }

    #[test]
    fn pong_serializes_compactly() {
        assert_eq!(
            serde_json::to_string(&Response::Pong).unwrap(),
            r#"{"kind":"pong"}"#
        );
    }

    #[test]
    fn status_roundtrips() {
        let original = Response::Status(StatusResponse {
            peer_id: "07e7ad58-ba56-4535-b4e5-a161a110e487".to_string(),
            uptime_seconds: 42,
            ipc_protocol_version: Some(3),
            attach_channel_sets: false,
            build_commit: Some("abc123".to_string()),
            build_branch: Some("rust-rewrite".to_string()),
            executable: Some("/tmp/airc".to_string()),
            connected_lan_peers: 2,
            connections: None,
            channel_count: Some(4),
            ring_entries_total: Some(12),
            ring_bytes_total: Some(4096),
            ring_pinned_total: Some(3),
            write_behind_queued: Some(2),
            subscriber_queue_depth_total: Some(9),
            subscriber_queue_depth_max: Some(5),
        });
        let encoded = serde_json::to_string(&original).unwrap();
        let decoded: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn status_accepts_pre_metadata_daemon_response() {
        let decoded: Response = serde_json::from_str(
            r#"{"kind":"status","peer_id":"07e7ad58-ba56-4535-b4e5-a161a110e487","uptime_seconds":42}"#,
        )
        .unwrap();
        assert_eq!(
            decoded,
            Response::Status(StatusResponse {
                peer_id: "07e7ad58-ba56-4535-b4e5-a161a110e487".to_string(),
                uptime_seconds: 42,
                ipc_protocol_version: None,
                build_commit: None,
                build_branch: None,
                executable: None,
                connected_lan_peers: 0,
                connections: None,
                channel_count: None,
                ring_entries_total: None,
                ring_bytes_total: None,
                ring_pinned_total: None,
                write_behind_queued: None,
                subscriber_queue_depth_total: None,
                subscriber_queue_depth_max: None,
                attach_channel_sets: false,
            })
        );
    }

    /// A daemon predating the `connected_lan_peers` field (it carries
    /// the metadata fields but not the connection count) must decode as
    /// `0` — "unknown / none", never a crash. Pins the `#[serde(default)]`
    /// back-compat contract so a newer CLI can read an older daemon.
    #[test]
    fn status_defaults_connected_lan_peers_for_pre_field_daemon() {
        let decoded: Response = serde_json::from_str(
            r#"{"kind":"status","peer_id":"07e7ad58-ba56-4535-b4e5-a161a110e487","uptime_seconds":42,"ipc_protocol_version":3}"#,
        )
        .unwrap();
        let Response::Status(status) = decoded else {
            panic!("expected status response");
        };
        assert_eq!(
            status.connected_lan_peers, 0,
            "a daemon without the field must decode as 0 connected peers, not error"
        );
    }

    #[test]
    fn error_carries_message() {
        let error = Response::Error {
            message: "boom".to_string(),
        };
        let encoded = serde_json::to_string(&error).unwrap();
        assert!(encoded.contains("boom"));
        let decoded: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, error);
    }

    // Regression for doctor-health c7873cba: an older daemon's missing snapshot
    // metadata is unknown, while new metadata survives serialization.
    #[test]
    fn delivery_snapshot_metadata_is_backward_compatible() {
        let old: Response =
            serde_json::from_str(r#"{"kind":"delivery_stats","peers":[]}"#).unwrap();
        assert_eq!(
            old,
            Response::DeliveryStats(DeliveryStatsResponse::default())
        );
        let current = Response::DeliveryStats(DeliveryStatsResponse {
            peers: Vec::new(),
            sampled_at_ms: Some(123_000),
            connected_lan_peers: Some(2),
        });
        let json = serde_json::to_string(&current).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), current);
    }

    #[test]
    fn publish_response_roundtrips_with_epoch_counter() {
        let original = Response::Publish(PublishResponse {
            event_id: EventId::from_u128(1),
            epoch: 2,
            counter: 9,
            occurred_at_ms: 1_700_000_000_000,
            channel_id: RoomId::from_u128(4),
        });
        let encoded = serde_json::to_string(&original).unwrap();
        let decoded: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn inbox_response_roundtrips_with_wire_bytes() {
        let original = Response::Inbox(InboxResponse {
            envelopes: vec![vec![1, 2, 3], vec![4, 5, 6, 7]],
            newest: Some(IpcCursor {
                epoch: 1,
                counter: 2,
                event_id: EventId::from_u128(3),
            }),
            has_more: true,
        });
        let encoded = serde_json::to_string(&original).unwrap();
        let decoded: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    /// Card a1562dbc: the EXACT wire bytes of `RoomTip` are pinned per
    /// shape — `kind` tag, `tip` field name, nested cursor field names
    /// all literal. Both shapes covered: a populated tip, and the
    /// empty-room shape where `tip` is ABSENT (not `null`), mirroring
    /// `InboxResponse.newest`.
    #[test]
    fn room_tip_response_wire_bytes_are_pinned_per_shape() {
        for (response, expected) in [
            (
                Response::RoomTip(RoomTipResponse {
                    tip: Some(IpcCursor {
                        epoch: 3,
                        counter: 17,
                        event_id: EventId::from_u128(0xfeed),
                    }),
                }),
                r#"{"kind":"room_tip","tip":{"epoch":3,"counter":17,"event_id":"00000000-0000-0000-0000-00000000feed"}}"#,
            ),
            (
                Response::RoomTip(RoomTipResponse { tip: None }),
                r#"{"kind":"room_tip"}"#,
            ),
        ] {
            let encoded = serde_json::to_string(&response).unwrap();
            assert_eq!(encoded, expected, "wire bytes of {response:?}");
            let decoded: Response = serde_json::from_str(expected).unwrap();
            assert_eq!(decoded, response, "decode of pinned literal");
        }
    }

    // what this catches: the EXACT wire bytes of `PeerIdentityCard` per
    // shape — `kind` tag, `card` field, nested `value_json`/`version`
    // field names all literal. Both shapes covered: a populated card,
    // and the never-published shape where `card` is ABSENT (not `null`),
    // mirroring `RoomTipResponse.tip`. A symmetric rename a round-trip
    // test would miss breaks an attached client ↔ daemon of another
    // version.
    #[test]
    fn peer_identity_card_response_wire_bytes_are_pinned_per_shape() {
        for (response, expected) in [
            (
                Response::PeerIdentityCard(PeerIdentityCardResponse {
                    card: Some(IpcIdentityCard {
                        value_json: r#"{"name":"Claude"}"#.to_string(),
                        version: 1_700_000_000_000,
                    }),
                }),
                r#"{"kind":"peer_identity_card","card":{"value_json":"{\"name\":\"Claude\"}","version":1700000000000}}"#,
            ),
            (
                Response::PeerIdentityCard(PeerIdentityCardResponse { card: None }),
                r#"{"kind":"peer_identity_card"}"#,
            ),
        ] {
            let encoded = serde_json::to_string(&response).unwrap();
            assert_eq!(encoded, expected, "wire bytes of {response:?}");
            let decoded: Response = serde_json::from_str(expected).unwrap();
            assert_eq!(decoded, response, "decode of pinned literal");
        }
    }

    /// Card 4b6a0ffa (#33): the EXACT wire bytes of `RouteEndpoints`
    /// are the cross-version contract — outer `kind` tag, `endpoints`
    /// field, and every endpoint variant's tag + field names pinned as
    /// literals. The endpoint shape deliberately matches
    /// `airc_lib::RouteEndpoint`'s serde shape (`kind`-tagged,
    /// snake_case) so the two sides of the CLI conversion can never
    /// drift apart silently: a rename on either side fails here.
    #[test]
    fn route_endpoints_response_wire_bytes_are_pinned_per_variant() {
        for (response, expected) in [
            (
                Response::RouteEndpoints(RouteEndpointsResponse {
                    endpoints: vec![
                        IpcRouteEndpoint::LanTcp {
                            addr: "10.0.0.2:7717".parse().expect("valid socket addr"),
                        },
                        IpcRouteEndpoint::TailscaleTcp {
                            addr: "100.64.0.7:7717".parse().expect("valid socket addr"),
                        },
                        IpcRouteEndpoint::Udp {
                            addr: "10.0.0.2:7718".parse().expect("valid socket addr"),
                        },
                        IpcRouteEndpoint::Relay {
                            url: "https://relay.example.test".to_string(),
                        },
                        IpcRouteEndpoint::Reticulum {
                            destination: "abcdef0123456789".to_string(),
                        },
                        IpcRouteEndpoint::WebRtcSignaling {
                            url: "wss://signal.example.test".to_string(),
                        },
                    ],
                }),
                r#"{"kind":"route_endpoints","endpoints":[{"kind":"lan_tcp","addr":"10.0.0.2:7717"},{"kind":"tailscale_tcp","addr":"100.64.0.7:7717"},{"kind":"udp","addr":"10.0.0.2:7718"},{"kind":"relay","url":"https://relay.example.test"},{"kind":"reticulum","destination":"abcdef0123456789"},{"kind":"web_rtc_signaling","url":"wss://signal.example.test"}]}"#,
            ),
            (
                Response::RouteEndpoints(RouteEndpointsResponse {
                    endpoints: Vec::new(),
                }),
                r#"{"kind":"route_endpoints","endpoints":[]}"#,
            ),
        ] {
            let encoded = serde_json::to_string(&response).expect("encode");
            assert_eq!(encoded, expected, "wire bytes of {response:?}");
            let decoded: Response = serde_json::from_str(expected).expect("decode");
            assert_eq!(decoded, response, "decode of pinned literal");
        }
    }

    #[test]
    fn event_response_carries_opaque_wire_bytes() {
        let response = Response::Event {
            envelope: vec![0xa, 0xb, 0xc],
        };
        let encoded = serde_json::to_string(&response).unwrap();
        let decoded: Response = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, response);
    }
}

/// Distinct response tag is positive acknowledgment that the filter was honored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanInboxResponse {
    pub envelopes: Vec<Vec<u8>>,
    pub scanned_through: IpcCursor,
    pub has_more: bool,
    /// Whether the store had derived every row the filter could match ([`airc_core::Settlement`]).
    pub settlement: airc_core::Settlement,
}
