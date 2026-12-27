//! Shared adapter state — held inside `Arc<Inner>` and reachable from
//! every spawned task (accept loop, per-connection read/write loops,
//! subscriber dispatch).
//!
//! Centralises constants + the SubscriberHandle / OutboundTx type
//! aliases so siblings (`connection.rs`, `dispatch.rs`, parent
//! `mod.rs`) can reference one canonical source.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, Mutex};

use airc_core::PeerId;
use airc_protocol::{Frame, PeerKeyRegistry, PeerKeypair, Subscription};

use crate::lan_tcp::adapter::error::LanTcpError;

/// Per-frame payload size limit. Defense against a malicious or
/// misconfigured peer sending an absurd length prefix. Honest senders
/// stay well under via the body-lift policy (default 16 KiB ceiling).
pub(super) const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Outbound channel depth per connection. Slow remote → senders
/// applying backpressure pile up here before the Transport's
/// kind-aware dispatch kicks in.
pub(super) const OUTBOUND_CHANNEL_DEPTH: usize = 256;

/// Subscriber inbound channel depth — matches local-fs.
pub(super) const SUBSCRIBER_CHANNEL_DEPTH: usize = 64;

/// One queued outbound payload plus a completion signal the write loop
/// fires AFTER it has flushed the bytes to the TLS stream.
///
/// `send()` awaits `flushed` so it returns only once the frame is on the
/// wire (in the kernel send buffer), not merely enqueued. Without this a
/// one-shot caller — e.g. the `lan-send` CLI — could enqueue, see `Ok`,
/// print "sent", and exit, aborting the background write task before it
/// flushed, silently losing the frame. (Enqueue-only `Ok` was a real
/// intermittent frame drop under load.) The payload is pre-validated
/// bytes (length-checked + serialized in `send()`), so the write loop
/// still has no post-acceptance failure mode beyond a dead socket —
/// grievance §9 / Codex audit 2026-05-19.
pub(super) struct Outbound {
    pub(super) payload: Vec<u8>,
    pub(super) flushed: oneshot::Sender<()>,
}

/// Active connection's sender half — the write task receives
/// [`Outbound`] items from this and pushes the framed bytes onto the
/// TLS stream, signalling `flushed` once each is on the wire.
pub(super) type OutboundTx = mpsc::Sender<Outbound>;

/// One live, authenticated session to a peer: the only owner of its socket. Replacing or
/// dropping it ends the session: `outbound` closes the write loop and `reader` is aborted,
/// so both TLS halves drop and the socket closes. Before this, a replaced session's read
/// loop kept its half (and the socket) open for good: 56 such sockets on the M5 and 69 on
/// BigMama, 2026-10-03, one per redial.
pub(super) struct Session {
    pub(super) authenticated_key: [u8; 32],
    pub(super) outbound: OutboundTx,
    /// Unique per installed session, so a read loop that ends removes only its own entry,
    /// never a newer session for the same peer.
    pub(super) id: u64,
    pub(super) reader: tokio::task::AbortHandle,
    /// The write loop. Dropping `outbound` ends it only when it is idle in `recv`; a writer
    /// blocked in `write_all`/`flush` on a peer that stopped reading holds the TLS write
    /// half (and the socket) until aborted (Astra's review of #1511).
    pub(super) writer: tokio::task::AbortHandle,
}

impl Session {
    /// End this session: abort both I/O tasks, so both TLS halves drop and the socket
    /// closes whatever either loop was blocked on.
    pub(super) fn end(self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// One subscriber's filtered inbound channel + matching predicate.
pub(super) struct SubscriberHandle {
    pub(super) id: u64,
    pub(super) subscription: Subscription,
    pub(super) tx: mpsc::Sender<Result<Frame, LanTcpError>>,
}

/// Everything shared across the accept loop, per-connection tasks,
/// and subscriber dispatch. Constructed once at `LanTcpAdapter::new`
/// and threaded via `Arc`.
pub(super) struct Inner {
    pub(super) self_peer_id: PeerId,
    pub(super) keypair: PeerKeypair,
    pub(super) registry: Arc<PeerKeyRegistry>,
    pub(super) server_config: Arc<rustls::ServerConfig>,
    /// Active connections keyed by remote `PeerId`. Filled by both
    /// the accept loop (server-side handshakes) and `connect()`
    /// (client-side dials). Entries removed when the read loop
    /// detects a closed connection.
    pub(super) connections: Mutex<HashMap<PeerId, Session>>,
    pub(super) next_session_id: AtomicU64,
    /// Where the one listener is bound, while it accepts. A second `listen()` is refused rather
    /// than silently spawning another accept loop.
    pub(super) bound: Mutex<Option<std::net::SocketAddr>>,
    pub(super) subscribers: Mutex<Vec<SubscriberHandle>>,
    pub(super) next_sub_id: AtomicU64,
    /// #9: optional observer invoked once per AUTHENTICATED inbound
    /// connection with `(peer_id, source_ip)`. Purely transport-level
    /// reachability info — a peer that dialed us proves it's reachable at
    /// that source IP (on a LAN, symmetric). The airc-lib layer uses it to
    /// LEARN a peer's real address (combined with its stable advertised
    /// port) so a peer whose published endpoint went stale is still
    /// dialable. Generic: the pipe reports who connected from where; it has
    /// no idea what the layer above does with it. `std::sync::Mutex` —
    /// set-once at adapter wiring, read briefly on each accept, never held
    /// across an await.
    pub(super) on_inbound: std::sync::Mutex<Option<InboundObserver>>,
    /// #240 event-driven heal: optional observer invoked once per peer whose
    /// live session TERMINATES (clean EOF, I/O error, or a malformed/oversized
    /// frame) — i.e. the moment `connections` loses that peer. Symmetric with
    /// `on_inbound`: the pipe reports that a link went away; it has no idea
    /// what the layer above does with it. The daemon uses it to nudge the
    /// route-refresh loop so a dropped-but-still-reachable peer is re-dialed
    /// AT ONCE instead of up to a full refresh interval later. Same discipline
    /// as `on_inbound` — brief lock, never held across an await or the removal.
    pub(super) on_disconnect: std::sync::Mutex<Option<PeerSessionObserver>>,
    /// Authenticated session ready for sends, for both accept and dial paths.
    pub(super) on_connect: std::sync::Mutex<Option<PeerSessionObserver>>,
}

/// #9: callback the airc-lib layer registers to learn `(peer_id, source_ip)`
/// from authenticated inbound connections. `Send + Sync` so the accept loop
/// can invoke it from any connection task.
pub(super) type InboundObserver = std::sync::Arc<dyn Fn(PeerId, std::net::IpAddr) + Send + Sync>;

/// Callback identifying the peer whose session became ready or terminated.
/// `Send + Sync` so either connection task can fire its registered observer.
pub(super) type PeerSessionObserver = std::sync::Arc<dyn Fn(PeerId) + Send + Sync>;
