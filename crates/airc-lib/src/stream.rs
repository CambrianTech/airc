use std::collections::{BTreeSet, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use airc_core::transcript::TranscriptKind;
use airc_core::{
    ClientId, HeaderFilter, MentionTarget, PeerId, RoomId, SelfFilter, TranscriptCursor,
    TranscriptEvent,
};
use futures::stream::Stream;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream, ReceiverStream};

/// Live transcript-event stream returned by `Airc::subscribe`.
///
/// Two sources, one interface: the in-process **broadcast** fan-out
/// (embedded SDK + cross-machine transports) and the **daemon** path
/// (one IPC attach per subscribed channel, merged into a single
/// receiver). The owner-core router subscribes per channel, so the
/// daemon variant fans N attach streams into one ordered-per-channel
/// feed — the same merge the CLI monitor does, lifted into the SDK.
pub struct EventStream {
    inner: EventStreamInner,
}

enum EventStreamInner {
    Broadcast(BroadcastStream<Arc<TranscriptEvent>>),
    Daemon {
        rx: ReceiverStream<Arc<TranscriptEvent>>,
        /// Aborts the per-channel attach tasks when the stream drops, so
        /// closing a subscription tears down its IPC connections.
        _guard: DaemonAttachGuard,
    },
}

impl EventStream {
    pub(crate) fn from_broadcast(rx: broadcast::Receiver<Arc<TranscriptEvent>>) -> Self {
        Self {
            inner: EventStreamInner::Broadcast(BroadcastStream::new(rx)),
        }
    }

    pub(crate) fn daemon(
        rx: mpsc::Receiver<Arc<TranscriptEvent>>,
        handles: Vec<JoinHandle<()>>,
    ) -> Self {
        Self {
            inner: EventStreamInner::Daemon {
                rx: ReceiverStream::new(rx),
                _guard: DaemonAttachGuard { handles },
            },
        }
    }
}

/// Owns the spawned per-channel attach tasks; aborting on drop keeps the
/// IPC connections tied to the `EventStream`'s lifetime (no detached
/// background work).
struct DaemonAttachGuard {
    handles: Vec<JoinHandle<()>>,
}

impl Drop for DaemonAttachGuard {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

impl Stream for EventStream {
    type Item = Result<Arc<TranscriptEvent>, LiveLag>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.inner {
            EventStreamInner::Broadcast(stream) => match Pin::new(stream).poll_next(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Some(Ok(event))) => Poll::Ready(Some(Ok(event))),
                Poll::Ready(Some(Err(BroadcastStreamRecvError::Lagged(n)))) => {
                    Poll::Ready(Some(Err(LiveLag { skipped: n })))
                }
                Poll::Ready(None) => Poll::Ready(None),
            },
            // The daemon attach loop handles lag internally (resume-from-
            // cursor on the IPC side), so the SDK consumer only ever sees
            // delivered events here.
            EventStreamInner::Daemon { rx, .. } => match Pin::new(rx).poll_next(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Some(event)) => Poll::Ready(Some(Ok(event))),
                Poll::Ready(None) => Poll::Ready(None),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveLag {
    pub skipped: u64,
}

/// One bounded transcript scan, with progress independent of display filters.
/// An empty `events` with `scanned_through: Some(_)` is a filtered page, not
/// exhaustion. Resume from that cursor to reach later matching events.
pub struct EventScan {
    pub events: Vec<TranscriptEvent>,
    pub scanned_through: Option<TranscriptCursor>,
    /// Whether the store had derived every row a filtered scan could match
    /// ([`airc_core::Settlement`]); a scan filtered in memory is always settled.
    pub settlement: airc_core::Settlement,
}

impl std::fmt::Display for LiveLag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "live stream lagged {} events; resume from cursor",
            self.skipped
        )
    }
}

impl std::error::Error for LiveLag {}

/// Consumer-facing filter over persisted transcript events.
///
/// Every field a consumer selects on is required and typed (card 79ca15dc; Joel, 2026-11-30: "routing fields we use to
/// filter need to be required not optional ... you can still default on the cli and other api callers"). There is no
/// `Default` and no field whose absence means "everything": a caller states the rooms, the kinds and the addressee it
/// wants, so a feed selects at the source and nothing downstream parses or drops text. "The current room" is resolved
/// by the caller (the CLI) before a filter is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventFilter {
    pub rooms: Rooms,
    pub kinds: Kinds,
    pub addressed: Addressed,
    pub headers_filter: HeaderFilter,
    /// DISPLAY-only suppression of the receiver's own broadcasts: only a live display feed (e.g. `airc join`) hides
    /// its own sends; events are durably stored before any filter runs, and `page_recent` applies none.
    pub echo: Echo,
}

/// Which rooms a filter selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rooms {
    One(RoomId),
    /// One or more rooms (never empty: see [`RoomSet::new`]).
    Set(RoomSet),
    /// Every room this scope is subscribed to: every read resolves it to the subscription set, never to the current room alone and never to every room in the store.
    Every,
}

impl Rooms {
    /// The single room a store read can be narrowed to at the source; `None` for a set or every room, which the
    /// caller's `matches` then selects.
    pub fn single(&self) -> Option<RoomId> {
        match self {
            Self::One(room) => Some(*room),
            Self::Set(_) | Self::Every => None,
        }
    }
}

/// A non-empty set of rooms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomSet(HashSet<RoomId>);

impl RoomSet {
    /// `None` for an empty set: a filter over no room is a caller's mistake, never "every room".
    pub fn new(rooms: HashSet<RoomId>) -> Option<Self> {
        match rooms.is_empty() {
            true => None,
            false => Some(Self(rooms)),
        }
    }

    pub fn contains(&self, room: &RoomId) -> bool {
        self.0.contains(room)
    }
}

/// Which transcript kinds a filter selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kinds {
    /// These kinds only (never empty: see [`KindSet::new`]).
    Only(KindSet),
    Every,
}

/// A non-empty set of transcript kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindSet(BTreeSet<TranscriptKind>);

impl KindSet {
    /// `None` for an empty set: selecting no kind is a caller's mistake, never "every kind".
    pub fn new(kinds: BTreeSet<TranscriptKind>) -> Option<Self> {
        match kinds.is_empty() {
            true => None,
            false => Some(Self(kinds)),
        }
    }

    pub fn contains(&self, kind: &TranscriptKind) -> bool {
        self.0.contains(kind)
    }

    /// The set holding exactly `kind` (non-empty by construction).
    pub fn one(kind: TranscriptKind) -> Self {
        Self(BTreeSet::from([kind]))
    }

    /// This set plus `kind`.
    pub fn with(mut self, kind: TranscriptKind) -> Self {
        self.0.insert(kind);
        self
    }

    pub fn kinds(&self) -> &BTreeSet<TranscriptKind> {
        &self.0
    }
}

/// Whom the events a filter selects are addressed to (the event's [`MentionTarget`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressed {
    /// Only events addressed to this peer directly.
    ToMe(PeerId),
    /// Any addressee: broadcasts, direct addresses to anyone, cross-room references.
    Anyone,
}

/// Whether a display feed shows the receiver's own sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Echo {
    Shown,
    Hidden(SelfEcho),
}

/// Receiver identity + policy for hiding the receiver's own events from a
/// display feed. See [`EventFilter::echo`] — display-only, never a
/// persistence or RAG concern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfEcho {
    pub peer_id: PeerId,
    pub client_id: ClientId,
    pub filter: SelfFilter,
}

impl EventFilter {
    /// A filter over `rooms`, `kinds` and `addressed`, every header and the receiver's own sends shown: each field
    /// stated by the caller.
    pub fn new(rooms: Rooms, kinds: Kinds, addressed: Addressed) -> Self {
        Self {
            rooms,
            kinds,
            addressed,
            headers_filter: HeaderFilter::Any,
            echo: Echo::Shown,
        }
    }

    /// Only events whose headers match `headers_filter`.
    pub fn with_headers(mut self, headers_filter: HeaderFilter) -> Self {
        self.headers_filter = headers_filter;
        self
    }

    /// Opt this (display) feed into suppressing the receiver's own
    /// broadcasts. Use [`SelfFilter::ExcludeSamePeer`] for an agent's own
    /// live feed (hide all of my sends regardless of which CLI process
    /// emitted them) or [`SelfFilter::ExcludeSameClient`] to keep cross-tab
    /// visibility.
    pub fn excluding_self_echo(
        mut self,
        peer_id: PeerId,
        client_id: ClientId,
        filter: SelfFilter,
    ) -> Self {
        self.echo = Echo::Hidden(SelfEcho {
            peer_id,
            client_id,
            filter,
        });
        self
    }

    pub fn matches(&self, event: &TranscriptEvent) -> bool {
        let in_rooms = match &self.rooms {
            Rooms::One(room) => event.room_id == *room,
            Rooms::Set(rooms) => rooms.contains(&event.room_id),
            Rooms::Every => true,
        };
        let of_kind = match &self.kinds {
            Kinds::Only(kinds) => kinds.contains(&event.kind),
            Kinds::Every => true,
        };
        let addressed = match self.addressed {
            Addressed::ToMe(me) => event.target == MentionTarget::Peer(me),
            Addressed::Anyone => true,
        };
        let shown = match self.echo {
            Echo::Hidden(se) => !event.is_self_echo(&se.peer_id, &se.client_id, se.filter),
            Echo::Shown => true,
        };
        in_rooms && of_kind && addressed && shown && self.headers_filter.matches(&event.headers)
    }
}

pub struct FilteredEventStream {
    pub(crate) inner: EventStream,
    pub(crate) filter: EventFilter,
}

impl Stream for FilteredEventStream {
    type Item = Result<Arc<TranscriptEvent>, LiveLag>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(event))) => {
                    if this.filter.matches(event.as_ref()) {
                        return Poll::Ready(Some(Ok(event)));
                    }
                }
                Poll::Ready(Some(Err(lag))) => return Poll::Ready(Some(Err(lag))),
                Poll::Ready(None) => return Poll::Ready(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use airc_core::{Body, ClientId, EventId, Headers, MentionTarget, PeerId};

    use super::*;

    fn event(room_id: RoomId, kind: TranscriptKind) -> TranscriptEvent {
        TranscriptEvent {
            event_id: EventId::new(),
            room_id,
            peer_id: PeerId::from_u128(0xa1),
            client_id: ClientId::from_u128(0xc1),
            kind,
            occurred_at_ms: 1,
            lamport: 1,
            target: MentionTarget::All,
            headers: Headers::new(),
            body: Some(Body::text("test")),
            attachment: None,
            receipt: None,
            metadata: serde_json::Value::Null,
        }
    }

    fn event_from(room_id: RoomId, peer: PeerId, client: ClientId) -> TranscriptEvent {
        let mut ev = event(room_id, TranscriptKind::Message);
        ev.peer_id = peer;
        ev.client_id = client;
        ev
    }

    fn every_event() -> EventFilter {
        EventFilter::new(Rooms::Every, Kinds::Every, Addressed::Anyone)
    }

    #[test]
    fn event_filter_uses_channel_membership_set() {
        let admitted = RoomId::from_u128(0x01);
        let other = RoomId::from_u128(0x02);
        let filter = EventFilter::new(
            Rooms::Set(RoomSet::new(HashSet::from([admitted])).expect("test: non-empty set")),
            Kinds::Every,
            Addressed::Anyone,
        );

        assert!(filter.matches(&event(admitted, TranscriptKind::Message)));
        assert!(!filter.matches(&event(other, TranscriptKind::Message)));
    }

    // what this catches: the "addressed to you" selection (what wakes an agent) taking a broadcast or a line
    // addressed to another peer as addressed to me. It selects a wake, never what anyone sees: a room is a chat and
    // every member reads every line in it, whoever it is addressed to (Addressed::Anyone).
    #[test]
    fn addressed_to_me_selects_only_direct_addresses_to_me() {
        let room = RoomId::from_u128(0x20);
        let me = PeerId::from_u128(0xaaaa);
        let someone_else = PeerId::from_u128(0xbbbb);
        let filter = EventFilter::new(Rooms::Every, Kinds::Every, Addressed::ToMe(me));
        let addressed = |target| {
            let mut ev = event(room, TranscriptKind::Message);
            ev.target = target;
            ev
        };

        assert!(filter.matches(&addressed(MentionTarget::Peer(me))));
        assert!(!filter.matches(&addressed(MentionTarget::Peer(someone_else))));
        assert!(!filter.matches(&addressed(MentionTarget::All)));
        assert!(
            every_event().matches(&addressed(MentionTarget::Peer(someone_else))),
            "Anyone selects every addressee"
        );
    }

    // what this catches: the DISPLAY-only self-echo suppression. An agent's
    // `airc join` feed must not render its own broadcasts back at it (the
    // Monitor-echo noise), but must still show peers — and the default filter
    // (no self_echo) must keep showing everything so RAG/Continuum are
    // unaffected. Regression here = either the agent sees its own sends again
    // or a default consumer silently loses events.
    #[test]
    fn self_echo_filter_hides_own_peer_only_when_opted_in() {
        let room = RoomId::from_u128(0x10);
        let me = PeerId::from_u128(0xaaaa);
        let my_join_client = ClientId::from_u128(0x1);
        let my_msg_client = ClientId::from_u128(0x2); // separate `airc msg` process
        let peer = PeerId::from_u128(0xbbbb);
        let peer_client = ClientId::from_u128(0x3);

        let my_send = event_from(room, me, my_msg_client);
        let peer_send = event_from(room, peer, peer_client);

        // Default filter: shows everything, including our own send (so RAG and
        // any non-opted-in consumer is untouched).
        let default = every_event();
        assert!(default.matches(&my_send));
        assert!(default.matches(&peer_send));

        // Agent feed: ExcludeSamePeer hides our own send even though it came
        // from a DIFFERENT client id than the join feed, and still shows peers.
        let agent_feed =
            every_event().excluding_self_echo(me, my_join_client, SelfFilter::ExcludeSamePeer);
        assert!(
            !agent_feed.matches(&my_send),
            "own broadcast must be hidden"
        );
        assert!(agent_feed.matches(&peer_send), "peer messages stay visible");
    }
}
