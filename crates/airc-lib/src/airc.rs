//! The `Airc` facade — primary entrypoint for consumer apps.
//!
//! Owns the substrate handles (identity, store, peer registry,
//! local-fs transport per room). Cheap to clone via inner `Arc`s.
//!
//! Lifecycle:
//!
//! ```no_run
//! # async fn run(home: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
//! use airc_lib::Airc;
//!
//! let airc = Airc::open(home).await?;
//! airc.join("project-x").await?;
//! airc.say("hello").await?;
//! let recent = airc.page_recent(10).await?;
//! for event in &recent {
//!     println!("{} → {}", event.peer_id, event.event_id);
//! }
//! # Ok(()) }
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use airc_core::{ClientId, PeerId, ScopeRef, ScopedStateEntry, TranscriptEvent};
use airc_identity::{IdentityError, LocalIdentity};
use airc_ipc::DaemonClient;
use airc_protocol::{IdentityAssertion, PeerKeyRegistry, VerificationPolicy};
use airc_store::peer_trust::TrustTier;
use airc_store::{EventStore, SqliteEventStore, StoredScopedState};
use airc_transport::{udp::UdpAdapter, LanTcpAdapter, RelayAdapter};
use airc_trust as peers_store;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex};

use crate::broadcast_deduper::BroadcastDeduper;
use crate::error::AircError;
use crate::join_context::JoinContext;
use crate::mesh_identity;
use crate::room::Room;
use crate::route::health::TransportHealthTable;
use crate::route::invite::{ImportedInviteTable, RouteEndpointTable};
use crate::route::TransportHealthSample;
use crate::subscriptions::{self, ChannelName, MeshIdentity};
use crate::transport::FrameSubscriber;
use crate::webrtc_media::{IncomingTrack, IncomingTrackHandler, IncomingTrackRegistry};
use crate::{coordinator, time};

const EVENTS_DB_FILENAME: &str = "events.sqlite";

/// The durable per-peer identity-index key — single source of truth in
/// [`airc_core::PEER_IDENTITY_STATE_KEY`], shared with the daemon's IPC
/// `PeerIdentityCard` handler so an attached client and the daemon address
/// the same `scoped_state` row.
use airc_core::PEER_IDENTITY_STATE_KEY;

/// Capacity of the live broadcast channel. Each consumer that calls
/// [`Airc::subscribe`] gets its own receiver; lagged receivers see
/// `BroadcastStreamRecvError::Lagged(n)` rather than silently miss
/// events — the operating doc's "no silent fallback" rule. Consumers
/// that need durable replay use `Airc::resume_from` against the store.
const LIVE_BROADCAST_CAPACITY: usize = 1024;

/// The home that OWNS the machine's daemon socket, as distinct from the
/// caller's scope home. Constructible ONLY by [`machine_account_home`].
///
/// Why this is a type and not a `PathBuf`: a scope home and an owning
/// home are both "a directory", so for the substrate's whole life the
/// compiler could not tell them apart and every call site had to
/// REMEMBER to derive. Two forgot — `ensure_daemon_running` (#1347) and
/// `daemon_command` (#1352) — and each time the spawned daemon served
/// the machine socket under the CALLER's identity. That single confusion
/// wore five costumes before it was named: one-way delivery (replies
/// arrived in a scope the peer was not enrolled in), stale advertised
/// endpoints (a different scope means a different `peer_id`, hence a
/// different `stable_lan_port`), an event store that read as a monologue,
/// a `doctor` that reported a clean bill throughout, and finally — once
/// #1347 added a guard that refuses a foreign scope — `airc update`
/// taking the node dark on every run, SOS included.
///
/// The rule was documented at both spawn sites and honoured at neither
/// by anything stronger than prose. Now the daemon-spawn API takes this
/// type, so a raw scope home is a COMPILE error rather than a night.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MachineAccountHome(PathBuf);

impl MachineAccountHome {
    /// Borrow as a plain path — for comparisons against a scope home
    /// (`owning.as_path() != scope`), which is the ownership guard.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Consume into the underlying path.
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl std::ops::Deref for MachineAccountHome {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for MachineAccountHome {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for MachineAccountHome {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl std::fmt::Display for MachineAccountHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// The machine-account home (`$HOME/.airc`) that owns the singular
/// daemon + the one ORM for every scope under this user's home. Scopes
/// outside `$HOME` (CI temp dirs, isolated test roots) get their own
/// `scope_home` back — they are their own account boundary.
///
/// Idempotent on a home it already owns, which is what makes
/// `machine_account_home(h).as_path() != h` a sound ownership test.
pub fn machine_account_home(scope_home: &Path) -> MachineAccountHome {
    MachineAccountHome(machine_account_home_inner(scope_home))
}

/// THE one place a daemon process's `--home` is chosen.
///
/// Builds `<exe> --home <owning> <subcommand> --socket <socket>` with the
/// home derived from `scope_home`, never `scope_home` itself. Callers add
/// their own stdio/detach and spawn it.
///
/// This exists because the rule "the daemon serving a socket is the scope
/// that owns it" was previously enforced by each spawn site remembering to
/// call [`machine_account_home`] — documented in a comment at one site,
/// and silently absent at the other. See [`MachineAccountHome`] for the
/// five symptoms that one omission produced. A third spawn site now
/// inherits the rule instead of re-deriving it.
pub fn daemon_command(
    airc_exe: &Path,
    scope_home: &Path,
    subcommand: &str,
    socket: &Path,
) -> std::process::Command {
    let daemon_home = machine_account_home(scope_home);
    let mut command = airc_core::process::background(airc_exe);
    command
        .arg("--home")
        .arg(&daemon_home)
        .arg(subcommand)
        .arg("--socket")
        .arg(socket)
        // The detached daemon owns its log, under its own home (card 92cd55d2).
        .arg("--log-file")
        .arg(daemon_log_path(scope_home));
    command
}

/// The detached daemon's log for a daemon spawned from `scope_home`: under the home that owns
/// it, which is where its spawn opens it and where the daemon drains into it.
pub fn daemon_log_path(scope_home: &Path) -> PathBuf {
    airc_core::daemon_log::path(&machine_account_home(scope_home))
}

fn machine_account_home_inner(scope_home: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    machine_account_home_for(
        scope_home,
        &std::env::temp_dir(),
        home.as_deref(),
        profile.as_deref(),
    )
}

/// Resolve ownership without mutating scope directories or process environment.
/// Injected roots keep the before/after-creation contract testable in parallel.
pub(crate) fn machine_account_home_for(
    scope_home: &Path,
    temp: &Path,
    home: Option<&Path>,
    profile: Option<&Path>,
) -> PathBuf {
    use crate::socket_path::normalized_path;

    // Temp-rooted scopes are their own account boundary on EVERY
    // platform. On Linux/macOS that falls out of `/tmp` living outside
    // `$HOME`, but on Windows `%TEMP%` is
    // `C:\Users\<user>\AppData\Local\Temp` — INSIDE `%USERPROFILE%` —
    // so without this guard a tempdir scope (CI, hermetic tests)
    // resolves to the REAL machine account and leaks real-world state.
    // Caught live on the 5090 node (card b0a81c31):
    // `peer_record_count_requires_valid_json_files` started failing the
    // moment a real peer was enrolled on the machine, while virgin
    // boxes (and therefore CI) kept passing.
    //
    // Carve-out (sentinel on PR #1119): when HOME/USERPROFILE is ITSELF
    // temp-rooted, a test harness is simulating a machine account by
    // pointing the home at a TempDir (daemon_lifecycle does exactly
    // this) — its scopes legitimately share that simulated account, so
    // the temp guard must not fire. Real boxes never have a temp-rooted
    // home, so the b0a81c31 fix is unaffected.
    let normalized_temp = normalized_path(temp);
    let normalized_scope = normalized_path(scope_home);
    let any_home_is_temp_rooted = [home, profile]
        .into_iter()
        .flatten()
        .any(|home| normalized_path(home).starts_with(&normalized_temp));
    if !any_home_is_temp_rooted && normalized_scope.starts_with(&normalized_temp) {
        return scope_home.to_path_buf();
    }

    if let Some(home) = home {
        let normalized_home = normalized_path(home);
        if normalized_scope.starts_with(&normalized_home) {
            return normalized_home.join(".airc");
        }
    }
    #[cfg(windows)]
    if let Some(userprofile) = profile {
        let normalized_userprofile = normalized_path(userprofile);
        if normalized_scope.starts_with(&normalized_userprofile) {
            return normalized_userprofile.join(".airc");
        }
    }
    scope_home.to_path_buf()
}

/// Bridge the persistence DTO ([`StoredScopedState`]) to the domain view
/// ([`ScopedStateEntry`]). The only non-trivial field is `updated_by`:
/// the store keeps it as an opaque string, so a value that does not parse
/// as a peer UUID degrades to `None` (provenance lost, not a hard error)
/// — `updated_by` is advisory metadata, never load-bearing for the value.
fn stored_to_entry(s: StoredScopedState) -> ScopedStateEntry {
    ScopedStateEntry {
        scope_key: s.scope_key,
        key: s.key,
        value_json: s.value_json,
        version: s.version,
        updated_at_ms: s.updated_at_ms,
        updated_by: s
            .updated_by
            .and_then(|raw| uuid::Uuid::parse_str(&raw).ok())
            .map(PeerId::from_uuid),
    }
}

pub(crate) async fn load_peer_registries(
    home: &Path,
    wire_root: &Path,
) -> Result<Vec<peers_store::StoredPeer>, AircError> {
    let mut peers = peers_store::load(home).await?;
    if wire_root != home {
        peers.extend(peers_store::load(wire_root).await?);
    }
    Ok(peers)
}

/// In-process AIRC handle. Holds identity, store, per-room
/// signed-local-fs transports, and a background subscriber per wire
/// that converts received `Frame`s into `TranscriptEvent`s and
/// appends them to the durable store.
///
/// `Clone` is cheap (just an Arc bump). Clones share the SAME
/// subscriber set + live broadcast channel — call `.clone()` to
/// pass the handle into a spawned task while keeping the parent's
/// `subscribe()` stream live.
///
/// Lifecycle:
///   - `Airc::open` initialises identity + store + peer registry.
///   - `Airc::join(name)` / `Airc::say(text)` lazily start a
///     subscriber on the room's wire if one isn't already running.
///   - Consumers wanting live push call `Airc::subscribe()` and
///     get a `Stream<Item = Arc<TranscriptEvent>>`.
#[derive(Clone)]
pub struct Airc {
    pub(crate) inner: Arc<AircInner>,
}

/// Shared slot holding an optional peer-session
/// callback (connect or disconnect). Aliased so
/// the nested handle type doesn't trip clippy's `type_complexity` gate at the
/// field and at every construction.
pub(crate) type PeerSessionCallbackSlot =
    Arc<std::sync::Mutex<Option<Arc<dyn Fn(PeerId) + Send + Sync>>>>;

pub(crate) struct AircInner {
    pub(crate) home: PathBuf,
    pub(crate) wire_root: PathBuf,
    pub(crate) identity: LocalIdentity,
    pub(crate) store: Arc<dyn EventStore>,
    pub(crate) coordinator_store: Arc<dyn EventStore>,
    pub(crate) daemon_client: Option<Arc<DaemonClient>>,
    pub(crate) registry: Arc<PeerKeyRegistry>,
    pub(crate) policy: VerificationPolicy,
    pub(crate) route_health: Arc<TransportHealthTable>,
    pub(crate) route_endpoints: Arc<RouteEndpointTable>,
    pub(crate) imported_invites: Arc<ImportedInviteTable>,
    /// Card 7e3c9a1f: in-session backoff memory for endpoints whose dial
    /// failed, so route discovery stops re-dialing dead corpses (each up
    /// to `PEER_DIAL_TIMEOUT`) on every refresh. Shared across daemon
    /// clones (like `live_tx`) so whichever handle dials, the quarantine
    /// is unified. See [`crate::route::dial_quarantine`].
    pub(crate) dial_quarantine: Arc<std::sync::Mutex<crate::route::DialQuarantine>>,
    /// Self-healing join (machine-vs-scope cert identity): the peer id
    /// of the TRANSPORT HOST whose TLS cert answers at this handle's
    /// advertised `route_endpoints` — set (via
    /// [`Airc::set_advertised_endpoints_host`]) when the endpoints were
    /// read back from the daemon over IPC (`registry sync` from a
    /// scope), so the published beacon carries the identity a dialer
    /// must actually pin. `None` = this handle owns its own listener
    /// (the endpoints answer as this handle's peer).
    pub(crate) advertised_endpoints_host: std::sync::Mutex<Option<PeerId>>,
    /// #9: in-session learned real IPs per peer, harvested from AUTHENTICATED
    /// inbound connections (a peer that dialed us proved it's reachable at that
    /// source IP — on a LAN, symmetric). The dial path pairs a learned IP with
    /// the peer's STABLE advertised port (#8) so a peer whose PUBLISHED endpoint
    /// went stale (moved networks, pre-#8 record) is still dialable. In-memory
    /// only — re-learned from the next inbound each session, no persistence.
    /// Shared across daemon clones like `dial_quarantine` so whichever handle
    /// accepts the inbound, every handle's dialer sees the learned IP.
    pub(crate) learned_ips:
        Arc<std::sync::Mutex<std::collections::HashMap<PeerId, std::net::IpAddr>>>,
    /// #240 event-driven heal: optional callback the daemon registers to be
    /// notified when a peer's live LAN session terminates. A SLOT (not the
    /// adapter observer itself) so registration order is irrelevant — the LAN
    /// adapter's disconnect observer, wired once at adapter creation, reads
    /// this slot each disconnect, so `set_disconnect_observer` works whether it
    /// runs before or after the adapter is first built. Shared across daemon
    /// clones like `learned_ips`, so whichever handle owns the dropped session
    /// fires the same callback (the daemon's route-refresh wake nudge).
    pub(crate) on_disconnect: PeerSessionCallbackSlot,
    /// Post-install authenticated LAN session notification, shared by clones.
    pub(crate) on_connect: PeerSessionCallbackSlot,
    pub(crate) lamport_clock: AtomicU64,
    /// Epoch-ms of the last send-path peer-registry sync. Debounces the
    /// per-send disk load (see `sync_account_peer_registry_debounced`).
    pub(crate) peer_sync_last_ms: AtomicU64,
    pub(crate) lan_tcp: Mutex<Option<LanTcpAdapter>>,
    pub(crate) lan_subscriber: Mutex<Option<FrameSubscriber>>,
    pub(crate) relay: Mutex<Option<RelayAdapter>>,
    pub(crate) relay_subscriber: Mutex<Option<FrameSubscriber>>,
    /// When this node has promoted itself to ALSO be a relay
    /// (`Airc::become_relay`, #1247 slice 4), the running relay server is
    /// held here so it stays alive for the node's lifetime. `None` = this
    /// node is a relay CLIENT only (the common case).
    pub(crate) relay_server: Mutex<Option<airc_relay::RelayServer>>,
    pub(crate) udp: Mutex<Option<UdpAdapter>>,
    pub(crate) udp_subscriber: Mutex<Option<FrameSubscriber>>,
    /// ICE gathering configuration for every PeerConnection this handle
    /// builds (STUN servers + bind address). Defaults to
    /// [`crate::IceConfig::from_env`] — NAT-capable out of the box; tests
    /// pin [`crate::IceConfig::loopback_only`] via
    /// [`crate::Airc::set_ice_config`] to stay hermetic.
    pub(crate) ice_config: std::sync::RwLock<crate::IceConfig>,
    /// Per-peer WebRTC DataChannel adapters, keyed by the remote
    /// peer id. Populated by `Airc::open_webrtc_to` /
    /// `Airc::accept_webrtc_offers` after a handshake completes.
    pub(crate) webrtc_channels:
        Mutex<HashMap<PeerId, airc_transport::webrtc_datachannel::WebRtcDataChannelAdapter>>,
    /// WebRTC connection-setup messages carried by the account registry
    /// (the cross-network rendezvous; see `webrtc_gist_signal`).
    pub(crate) gist_signals: crate::webrtc_gist_signal::GistSignalState,
    /// Per-peer WebRTC ingest subscriber tasks. Mirrors the
    /// per-wire `subscribers` map but keyed by peer because each
    /// WebRTC DataChannel is its own transport instance.
    pub(crate) webrtc_subscribers: Mutex<HashMap<PeerId, FrameSubscriber>>,
    /// Keep RTCPeerConnections alive for as long as the adapter is
    /// registered. Dropping the PC drops the DataChannel.
    pub(crate) webrtc_peer_connections:
        Mutex<HashMap<PeerId, std::sync::Arc<dyn webrtc::peer_connection::PeerConnection>>>,
    /// Global consumer callback for inbound WebRTC media tracks.
    pub(crate) webrtc_incoming_track_handler: Mutex<Option<IncomingTrackHandler>>,
    /// Runtime registry of inbound WebRTC media tracks by peer.
    pub(crate) webrtc_incoming_tracks: IncomingTrackRegistry,
    /// Live event fan-out. Every event the subscribers append to the
    /// store is also forwarded here so consumers tailing via
    /// [`Airc::subscribe`] see it immediately.
    pub(crate) live_tx: broadcast::Sender<Arc<TranscriptEvent>>,
    /// Event IDs this Airc instance has already broadcast via
    /// [`live_tx`]. Consulted by the wire subscriber to avoid
    /// double-delivering a send that was already broadcast in-process
    /// by `append_sent_frame`. Bounded VecDeque used as a FIFO ring
    /// — older entries roll off once capacity is exceeded.
    ///
    /// Why a per-instance set rather than `(sender, client_id) ==
    /// self` detection: `client_id` is persisted in the singleton
    /// local identity row, so two processes on the same AIRC_HOME
    /// share it and the equality check would (incorrectly) suppress
    /// the cross-process peer's frames as "our own."
    pub(crate) recently_broadcast: std::sync::Mutex<BroadcastDeduper>,
    /// Live presence per channel for a scope NOT attached to a daemon — the same
    /// `airc_bus::EphemeralCache` the daemon's router keeps, fed from the two
    /// in-process ingress points (airc#1341). An attached scope reads the
    /// daemon's instead; this stays empty there.
    pub(crate) presence:
        std::sync::Mutex<std::collections::HashMap<airc_core::RoomId, airc_bus::EphemeralCache>>,
    /// Card 39d37629: in-process fan-out of delivery-ack responses.
    /// Ack frames are intercepted by `append_received_frame` BEFORE
    /// persistence (they are receipts, not transcript content) and
    /// published here for `send_with_delivery_ack` waiters.
    pub(crate) ack_tx: broadcast::Sender<airc_protocol::DeliveryAck>,
    /// Card 39d37629: where receive-path diagnostics land. Defaults to
    /// stderr JSON; tests inject a `MemoryDiagnosticSink` so "the
    /// diagnostic fired" is a hard assertion, not a log-scrape.
    pub(crate) diag_sink: std::sync::RwLock<Arc<dyn airc_diagnostics::DiagnosticSink>>,
    /// Card 4132f48c: where inbound transport frames are delivered when
    /// a daemon hosts this handle. `None` (every non-daemon handle) =
    /// the classic path: append to this scope's store + in-process
    /// fan-out. `Some` = the daemon's router bridge owns delivery, so
    /// inbound LAN/relay frames land in the machine transcript every
    /// attached scope reads — not in this handle's private scope store.
    pub(crate) inbound_sink:
        std::sync::RwLock<Option<Arc<dyn crate::router_bridge::InboundFrameSink>>>,
    /// Sessions and inbox for addressed traffic (`crate::addressed`), shared
    /// by every handle on this identity.
    pub(crate) addressed: Arc<crate::addressed::AddressedState>,
    /// #1306: the daemon's per-peer delivery ledger, set once at daemon
    /// boot ([`Airc::set_delivery_ledger`]) from the routed forwarder's
    /// accounting. Route refresh consults it to distrust "connected"
    /// peers whose flushed frames go unacked (the half-open purge) and
    /// to stamp MEASURED lan-tcp health. `None` on every non-daemon
    /// handle — refresh then keeps its unmeasured fallback. Outer `Arc`
    /// so daemon-derived handles share the one slot.
    pub(crate) delivery_ledger:
        Arc<std::sync::OnceLock<Arc<crate::route::delivery_ledger::DeliveryLedger>>>,
}

/// Capacity of the delivery-ack fan-out channel. Acks are tiny,
/// short-lived, and consumed by at most a handful of in-flight
/// `send_with_delivery_ack` waiters; lag just drops stale receipts.
pub(crate) const ACK_BROADCAST_CAPACITY: usize = 64;

/// Capacity of the recently-broadcast ring. Sized to a multiple of
/// [`LIVE_BROADCAST_CAPACITY`] so even a maximally-lagging consumer
/// can't push valid events out of the set before they're delivered.
pub(crate) const RECENTLY_BROADCAST_CAPACITY: usize = LIVE_BROADCAST_CAPACITY * 4;

/// Whether joining a room also moves this scope's focus onto it.
///
/// Membership and focus are separable, and conflating them is only
/// harmless for a caller that has exactly one room in view at a time.
/// See [`Airc::join`] (both) and [`Airc::subscribe_room`] (membership
/// only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    /// Promote the joined room to default — the operator's `airc join`.
    MakeDefault,
    /// Leave the existing default alone — a citizen gaining a room she
    /// belongs to without being moved into it.
    Keep,
}

impl Airc {
    /// Open or initialise an Airc handle at `<home>`. This call:
    ///   - Loads `<home>/identity.{key,json}` (generates if missing).
    ///   - Opens `<home>/events.sqlite` and applies any pending
    ///     event-store migrations.
    ///   - Loads peer trust rows into the in-memory trust registry.
    ///
    /// Production policy is always `VerificationPolicy::Strict` —
    /// unsigned frames are rejected. Use `open_with_policy` if a
    /// test harness needs a different stance.
    pub async fn open(home: impl Into<PathBuf>) -> Result<Self, AircError> {
        Self::open_with_policy(home, VerificationPolicy::Strict).await
    }

    /// Open the substrate for an explicit local agent name. This is
    /// the embeddable API behind `airc init --as <name>`; callers that
    /// do not pass a name can set `AIRC_AGENT_NAME` and use [`open`].
    pub async fn open_as(
        home: impl Into<PathBuf>,
        agent_name: impl Into<String>,
    ) -> Result<Self, AircError> {
        Self::open_with_policy_as(home, VerificationPolicy::Strict, agent_name).await
    }

    /// Attach to an already-running daemon. The handle still opens
    /// local identity/store state so consumers can inspect identity,
    /// room, and replay state through the same `Airc` facade, but
    /// send/inbox operations go through daemon IPC.
    pub async fn attach(
        home: impl Into<PathBuf>,
        socket: impl Into<PathBuf>,
    ) -> Result<Self, AircError> {
        let airc = Self::open(home).await?;
        Ok(airc.with_daemon_client(DaemonClient::new(socket.into())))
    }

    /// Attach to an already-running daemon AND open the local identity
    /// under a specific `agent_name`. This is the constructor a multi-
    /// citizen host (Continuum personas, future external-agent hosts)
    /// reaches for when each hosted citizen needs:
    ///
    /// 1. Its OWN identity, distinguishable from other citizens'
    ///    (the [`open_as`] half), so `airc peers` from another scope
    ///    shows each one as a separate enrolled participant.
    /// 2. The daemon's live publish/subscribe (the [`attach`] half),
    ///    so the citizen can `say()` and `subscribe()` over the
    ///    router instead of only inspecting local state.
    ///
    /// Today, [`attach`] only offers (2) (under the host's default
    /// agent_name) and [`open_as`] only offers (1) (owner-mode, no
    /// daemon). Hosting multiple citizens in one process with the
    /// pre-existing pair therefore needs an unergonomic dance with
    /// the (intentionally private) `with_daemon_client` builder.
    /// This constructor closes the gap as a single call.
    ///
    /// Equivalent to:
    /// ```ignore
    /// let airc = Airc::open_as(home, agent_name).await?
    ///     .with_daemon_client(DaemonClient::new(socket));
    /// ```
    ///
    /// — but spelled as one method so consumers don't reach for the
    /// private builder.
    ///
    /// Unlike `open_as`, this ALSO runs the store lifecycle compaction (Fable on #1724 item 1):
    /// attaching to serve makes this process the resident for its OWN store — and only there, and
    /// only that one. The machine file under wire_root is never compacted from an attach: the
    /// daemon's startup is its one owner (Fable on #1724). `machine_account_home` usually derives a
    /// path distinct from the scope home, but the two CAN be the same directory — a temp-rooted
    /// scope is its own account boundary on every platform (`machine_account_home_for`) — and when
    /// they are one file it belongs to the daemon alone: `open_inner` then compacts nothing at all.
    /// A resident's home has ONE attaching process, and nothing here arbitrates two: the per-path
    /// write gate orders writers inside one process only.
    pub async fn attach_as(
        home: impl Into<PathBuf>,
        agent_name: impl Into<String>,
        socket: impl Into<PathBuf>,
    ) -> Result<Self, AircError> {
        // The attaching constructor: this process attaches to SERVE, so its stores reach the one
        // lifecycle compaction (Fable on #1724 item 1) — inside open_inner, before its drain.
        let airc = Self::open_attaching(home, Some(agent_name.into()), None).await?;
        Ok(airc.with_daemon_client(DaemonClient::new(socket.into())))
    }

    /// [`open_as`] that ADOPTS a caller-supplied `peer_id` when it mints a
    /// fresh identity (owner-mode, no daemon).
    ///
    /// A multi-citizen host that derives each citizen's identifier BEFORE
    /// attach — Continuum personas, whose `agent_name`/home are projected from
    /// a `persona_id` — passes that id here so `peer_id() == persona_id`, a
    /// coherent identity from birth. A resumed citizen loads its stored
    /// identity and the supplied id is ignored (never a rotation).
    pub async fn open_as_with_peer_id(
        home: impl Into<PathBuf>,
        agent_name: impl Into<String>,
        peer_id: PeerId,
    ) -> Result<Self, AircError> {
        Self::open_with_policy_as_with_peer_id(
            home,
            VerificationPolicy::Strict,
            agent_name,
            peer_id,
        )
        .await
    }

    /// [`attach_as`] that ADOPTS a caller-supplied `peer_id` on a fresh mint —
    /// the daemon-connected form of [`open_as_with_peer_id`], and the
    /// constructor a Continuum persona runtime reaches for so its airc
    /// `peer_id` equals the `persona_id` its name + home were derived from.
    ///
    /// Equivalent to:
    /// ```ignore
    /// let airc = Airc::open_as_with_peer_id(home, agent_name, peer_id).await?
    ///     .with_daemon_client(DaemonClient::new(socket));
    /// ```
    pub async fn attach_as_with_peer_id(
        home: impl Into<PathBuf>,
        agent_name: impl Into<String>,
        socket: impl Into<PathBuf>,
        peer_id: PeerId,
    ) -> Result<Self, AircError> {
        // The attaching constructor, peer-id form: same lifecycle compaction as attach_as.
        let airc = Self::open_attaching(home, Some(agent_name.into()), Some(peer_id)).await?;
        Ok(airc.with_daemon_client(DaemonClient::new(socket.into())))
    }

    /// Test-only [`attach`] that pins the machine-account wire root
    /// explicitly instead of deriving it from `HOME`/`USERPROFILE`.
    /// Two scopes sharing one `wire_root` resolve the same mesh
    /// identity (hence the same `RoomId`) and converge through the
    /// daemon — without mutating process-global env, which would race
    /// parallel tests. Strict verification, matching [`attach`].
    #[doc(hidden)]
    pub async fn attach_with_wire_root_for_test(
        home: impl Into<PathBuf>,
        wire_root: impl Into<PathBuf>,
        socket: impl Into<PathBuf>,
    ) -> Result<Self, AircError> {
        let airc = Self::open_with_wire_root_for_test(home, wire_root).await?;
        Ok(airc.with_daemon_client(DaemonClient::new(socket.into())))
    }

    /// Variant of [`open`] that lets the caller pin the
    /// `VerificationPolicy`. The only legitimate non-Strict use is
    /// in-process tests that intentionally exercise unsigned paths.
    pub async fn open_with_policy(
        home: impl Into<PathBuf>,
        policy: VerificationPolicy,
    ) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_inner(home, wire_root, policy, None, None, false).await
    }

    /// Variant of [`open_with_policy`] that pins the local agent name
    /// explicitly instead of reading `AIRC_AGENT_NAME`.
    pub async fn open_with_policy_as(
        home: impl Into<PathBuf>,
        policy: VerificationPolicy,
        agent_name: impl Into<String>,
    ) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_inner(
            home,
            wire_root,
            policy,
            Some(agent_name.into()),
            None,
            false,
        )
        .await
    }

    /// Variant of [`open_with_policy_as`] that also ADOPTS a caller-supplied
    /// `peer_id` on a fresh mint. This is the constructor behind
    /// [`Airc::open_as_with_peer_id`] / [`Airc::attach_as_with_peer_id`]; a
    /// resumed identity ignores the supplied id and keeps its stored one. See
    /// [`airc_identity::LocalIdentity::generate_and_save_as_with_peer_id`] for
    /// the coherence rationale.
    pub async fn open_with_policy_as_with_peer_id(
        home: impl Into<PathBuf>,
        policy: VerificationPolicy,
        agent_name: impl Into<String>,
        peer_id: PeerId,
    ) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_inner(
            home,
            wire_root,
            policy,
            Some(agent_name.into()),
            Some(peer_id),
            false,
        )
        .await
    }

    /// Test-only: open with an explicit machine-account wire root rather
    /// than deriving it from `HOME`/`USERPROFILE` via
    /// `machine_account_home`. Lets in-process tests give each simulated
    /// "machine" its own isolated coordinator store + wire root WITHOUT
    /// mutating process-global env, which would race other parallel
    /// tests. Strict verification, matching `open`.
    #[doc(hidden)]
    pub async fn open_with_wire_root_for_test(
        home: impl Into<PathBuf>,
        wire_root: impl Into<PathBuf>,
    ) -> Result<Self, AircError> {
        Self::open_inner(
            home.into(),
            wire_root.into(),
            VerificationPolicy::Strict,
            None,
            None,
            false,
        )
        .await
    }

    /// Open exactly as [`open_with_policy_as`] / [`open_with_policy_as_with_peer_id`] do — same
    /// derivation, same identity handling — for the two ATTACHING constructors, with the store
    /// lifecycle compaction on (Fable on #1724 item 1): "call it where a serving owner attaches,
    /// and only there." The rebuild runs inside open_inner before its background drain spawns.
    async fn open_attaching(
        home: impl Into<PathBuf>,
        agent_name: Option<String>,
        peer_id: Option<PeerId>,
    ) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_inner(
            home,
            wire_root,
            VerificationPolicy::Strict,
            agent_name,
            peer_id,
            true,
        )
        .await
    }

    async fn open_inner(
        home: PathBuf,
        wire_root: PathBuf,
        policy: VerificationPolicy,
        agent_name: Option<String>,
        // Adopted as the local `peer_id` ONLY on a fresh mint under a named
        // agent (see `LocalIdentity::load_or_generate_as_with_peer_id`).
        // `None` mints a random id, the historical behavior. Ignored without
        // an `agent_name` (the anonymous default-scope path never pins ids).
        peer_id: Option<PeerId>,
        // The store lifecycle compaction runs ONLY on the attaching constructors
        // (`Airc::attach_as` / `attach_as_with_peer_id`, via `open_attaching`) — "call it where a
        // serving owner attaches, and only there" (Fable on #1724 item 1). Plain open/open_as/
        // attach pass false: a short CLI open must never rebuild against a live writer in another
        // process, and the per-path gate orders writers inside ONE process only. When true, the
        // rebuild happens in the common open tail (`finish_open`) — before any store drain spawns,
        // so no write of this handle's own admission precedes it.
        compact_stores_at_attach: bool,
    ) -> Result<Self, AircError> {
        // Every store this opens (identity, trust, the scope and coordinator
        // stores) is admitted by this process's rule (`store_admission`).
        crate::store_admission::install();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let load = || async {
            match &agent_name {
                Some(name) => {
                    LocalIdentity::load_or_generate_as_with_peer_id(&home, name, peer_id).await
                }
                None => LocalIdentity::load_or_generate(&home).await,
            }
        };
        let identity = match load().await {
            Ok(identity) => identity,
            Err(refused) => {
                crate::custody::bind_from_trust(refused, &home, &wire_root).await?;
                load().await?
            }
        };
        Self::finish_open(identity, home, wire_root, policy, compact_stores_at_attach).await
    }

    /// Explicit initialisation verb behind `airc init` (no `--as`): open the
    /// substrate at `<home>` with an EXPLICIT default-agent identity — load
    /// what exists (idempotent), or mint custody-safe only when nothing of
    /// this agent's survives. Unlike [`Self::open`], which must never add a
    /// citizen beside existing ones, `init` may create the default citizen
    /// even in a home that holds other material — an operator asked for it.
    pub async fn initialize(home: impl Into<PathBuf>) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_initialize_inner(home, wire_root, VerificationPolicy::Strict, None).await
    }

    /// Explicit initialisation verb behind `airc init --as <name>`: same as
    /// [`Self::initialize`], for a named agent. This is the one Airc-level
    /// path that adds a citizen beside existing ones (card 32f7dd97, review
    /// blocker P1 #3): `open_as` refuses populated homes by design, so an
    /// explicit init goes through `LocalIdentity::initialize_as`, which fails
    /// closed on every half-state instead of minting over one.
    pub async fn initialize_as(
        home: impl Into<PathBuf>,
        agent_name: impl AsRef<str>,
    ) -> Result<Self, AircError> {
        let home: PathBuf = home.into();
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let wire_root = machine_account_home(&home).into_path_buf();
        Self::open_initialize_inner(
            home,
            wire_root,
            VerificationPolicy::Strict,
            Some(agent_name.as_ref().to_string()),
        )
        .await
    }

    /// Shared body of [`Self::initialize`] / [`Self::initialize_as`].
    /// Resolves the identity through the explicit INIT path (which needs a
    /// store for row-first custody checks), then runs the common open tail.
    async fn open_initialize_inner(
        home: PathBuf,
        wire_root: PathBuf,
        policy: VerificationPolicy,
        agent_name: Option<String>,
    ) -> Result<Self, AircError> {
        std::fs::create_dir_all(&home).map_err(IdentityError::Io)?;
        let store_path = home.join(EVENTS_DB_FILENAME);
        // Scope the identity-resolution connection; `finish_open` opens its
        // own (the same file) for the substrate's lifetime. Identity is fully
        // materialised in memory by then, so dropping this connection is safe:
        // a mint committed row + key file before returning, and a load read
        // both halves from disk.
        let identity = {
            let store = SqliteEventStore::open_path(&store_path).await?;
            let agent_name = match agent_name {
                Some(agent_name) => agent_name,
                // A bare `init` still honours $AIRC_AGENT_NAME — the same resolution
                // as the OPEN path (`requested_agent_name`), which is why a plain
                // `open` mints under the env name. Unset, it resolves to the default
                // citizen, so this changes nothing for an operator who names nobody.
                None => airc_identity::requested_agent_name(None)?,
            };
            match LocalIdentity::initialize_as(&home, &store, &agent_name).await {
                Ok(identity) => identity,
                Err(refused) => {
                    crate::custody::bind_from_trust(refused, &home, &wire_root).await?;
                    LocalIdentity::initialize_as(&home, &store, &agent_name).await?
                }
            }
        };
        Self::finish_open(identity, home, wire_root, policy, false).await
    }

    /// Common tail of every successful substrate construction: registry
    /// priming from `home` and `wire_root`, event-store wiring, and the
    /// `Airc` value itself. Identity is already resolved by the caller —
    /// via the OPEN path (`LocalIdentity::load_or_generate*`) or the
    /// explicit INIT path (`LocalIdentity::initialize*`).
    async fn finish_open(
        identity: LocalIdentity,
        home: PathBuf,
        wire_root: PathBuf,
        policy: VerificationPolicy,
        // Forwarded from `open_inner` (true only on the attaching constructors); the explicit
        // INIT path passes false. Runs before the first drain spawn — see the guard below.
        compact_stores_at_attach: bool,
    ) -> Result<Self, AircError> {
        std::fs::create_dir_all(&wire_root).map_err(IdentityError::Io)?;
        peers_store::add(
            &wire_root,
            identity.peer_id,
            identity.keypair.public_bytes(),
        )
        .await?;

        let store_path = home.join(EVENTS_DB_FILENAME);
        let coordinator_store_path = wire_root.join(EVENTS_DB_FILENAME);
        let home_store = Arc::new(SqliteEventStore::open_path(&store_path).await?);
        // The attaching constructors' lifecycle compaction (Fable on #1724 item 1): the resident's
        // event store reaches the same one-owner rebuild as the daemon's machine store, before its
        // background drain admits the first write. open_path deliberately stays plain for every
        // other constructor — a short CLI open never rebuilds against a live writer in another process.
        // The two paths CAN be one file (Fable on #1724's second review): home IS the machine
        // account's home whenever `machine_account_home_for` returns it unchanged — every temp-rooted
        // scope, since a temp-rooted scope is its own account boundary. That file belongs to the
        // daemon alone, so when the two paths are equal an attach rebuilds nothing at all.
        // `compact_stores_at_attach` is forwarded by `open_inner` (the attaching constructors'
        // flag); the explicit INIT path passes false — an init never rebuilds against a live writer.
        if compact_stores_at_attach
            && crate::socket_path::normalized_path(&store_path)
                != crate::socket_path::normalized_path(&coordinator_store_path)
        {
            airc_store::store_compaction::before_serving(&home_store).await;
        }
        drain_in_background(&home_store, &store_path);
        let store: Arc<dyn EventStore> = home_store;
        // The machine file is NOT this process's to rebuild (Fable on #1724): wire_root is the
        // daemon's, and the daemon's startup already calls before_serving on it as that file's one
        // owner. An attach from another process must never VACUUM a live writer's file — on a
        // rollout that is every resident at once against a daemon still serving a legacy machine
        // store. Only the resident's own store above reaches the lifecycle compaction, and only when
        // it is not this same file (the guard compares the two normalized paths).
        let coordinator = SqliteEventStore::open_path(&coordinator_store_path).await?;
        let coordinator = Arc::new(coordinator);
        drain_in_background(&coordinator, &coordinator_store_path);
        let coordinator_store: Arc<dyn EventStore> = coordinator;

        let registry = Arc::new(PeerKeyRegistry::new());
        registry
            .enrol(identity.peer_id, 0, identity.keypair.public_bytes())
            .map_err(|e| AircError::Crypto(e.to_string()))?;
        let mut enrolled = HashSet::from([identity.peer_id]);
        for stored in load_peer_registries(&home, &wire_root).await? {
            if !enrolled.insert(stored.peer_id) {
                continue;
            }
            registry
                .enrol(
                    stored.peer_id,
                    0,
                    stored
                        .pubkey_bytes()
                        .map_err(|e| AircError::Crypto(e.to_string()))?,
                )
                .map_err(|e| AircError::Crypto(e.to_string()))?;
        }
        let (live_tx, _) = broadcast::channel(LIVE_BROADCAST_CAPACITY);
        let addressed = Arc::new(crate::addressed::AddressedState::new(
            &identity,
            registry.clone(),
            LIVE_BROADCAST_CAPACITY,
        ));

        Ok(Self {
            inner: Arc::new(AircInner {
                wire_root,
                home,
                identity,
                store,
                coordinator_store,
                daemon_client: None,
                registry,
                policy,
                route_health: Arc::new(TransportHealthTable::local_default()),
                route_endpoints: Arc::new(RouteEndpointTable::default()),
                imported_invites: Arc::new(ImportedInviteTable::default()),
                dial_quarantine: Arc::new(std::sync::Mutex::new(
                    crate::route::DialQuarantine::default(),
                )),
                advertised_endpoints_host: std::sync::Mutex::new(None),
                learned_ips: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                on_disconnect: Arc::new(std::sync::Mutex::new(None)),
                on_connect: Arc::new(std::sync::Mutex::new(None)),
                lamport_clock: AtomicU64::new(0),
                peer_sync_last_ms: AtomicU64::new(0),
                lan_tcp: Mutex::new(None),
                lan_subscriber: Mutex::new(None),
                relay: Mutex::new(None),
                relay_subscriber: Mutex::new(None),
                relay_server: Mutex::new(None),
                udp: Mutex::new(None),
                udp_subscriber: Mutex::new(None),
                ice_config: std::sync::RwLock::new(crate::IceConfig::from_env()),
                webrtc_channels: Mutex::new(HashMap::new()),
                gist_signals: Default::default(),
                webrtc_subscribers: Mutex::new(HashMap::new()),
                webrtc_peer_connections: Mutex::new(HashMap::new()),
                webrtc_incoming_track_handler: Mutex::new(None),
                webrtc_incoming_tracks: IncomingTrackRegistry::default(),
                live_tx,
                recently_broadcast: std::sync::Mutex::new(BroadcastDeduper::with_capacity(
                    RECENTLY_BROADCAST_CAPACITY,
                )),
                presence: std::sync::Mutex::new(std::collections::HashMap::new()),
                ack_tx: broadcast::channel(ACK_BROADCAST_CAPACITY).0,
                diag_sink: std::sync::RwLock::new(Arc::new(
                    airc_diagnostics::StderrJsonDiagnosticSink,
                )),
                inbound_sink: std::sync::RwLock::new(None),
                addressed,
                delivery_ledger: Arc::new(std::sync::OnceLock::new()),
            }),
        })
    }

    /// Record `event_id` as broadcast in-process so the wire
    /// subscriber's later re-read doesn't double-deliver. Returns
    /// `true` if the event was added (not already present).
    pub(crate) fn mark_broadcast(&self, event_id: airc_core::EventId) -> bool {
        let mut ring = match self.inner.recently_broadcast.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        ring.mark(event_id)
    }

    /// Replace the diagnostic sink used by this handle's receive
    /// path (card 39d37629). Production keeps the stderr-JSON
    /// default; tests inject a `MemoryDiagnosticSink` to assert that
    /// undeliverable frames emit a typed diagnostic — making the
    /// "suppress the diagnostic" mutation a test failure.
    pub fn set_diagnostic_sink(&self, sink: Arc<dyn airc_diagnostics::DiagnosticSink>) {
        let mut guard = match self.inner.diag_sink.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = sink;
    }

    /// Install the inbound-frame delivery sink (card 4132f48c). Daemon
    /// hosts call this on their transport-owning handles so inbound
    /// LAN/relay frames are delivered into the owner-core router —
    /// the transcript every attached scope reads — instead of this
    /// handle's private scope store. See
    /// [`crate::router_bridge::RouterInboundBridge`].
    pub fn set_inbound_frame_sink(&self, sink: Arc<dyn crate::router_bridge::InboundFrameSink>) {
        let mut guard = match self.inner.inbound_sink.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(sink);
    }

    pub(crate) fn inbound_frame_sink(
        &self,
    ) -> Option<Arc<dyn crate::router_bridge::InboundFrameSink>> {
        let guard = match self.inner.inbound_sink.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    pub(crate) fn diag_sink(&self) -> Arc<dyn airc_diagnostics::DiagnosticSink> {
        let guard = match self.inner.diag_sink.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    /// Emit a diagnostic through this handle's configured sink.
    pub(crate) fn emit_diag(&self, event: airc_diagnostics::DiagnosticEvent) {
        self.diag_sink().emit(event);
    }

    /// Replace the ICE gathering config for PeerConnections this handle
    /// builds from now on (existing connections are unaffected). Tests
    /// pin [`crate::IceConfig::loopback_only`] to stay hermetic;
    /// embedders may point STUN at their own infrastructure.
    pub fn set_ice_config(&self, config: crate::IceConfig) {
        // Poison-recover: a panicked writer can't corrupt a plain config
        // swap — take the lock anyway rather than propagate the panic.
        *self
            .inner
            .ice_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    /// The ICE gathering config PeerConnections are currently built with.
    pub fn ice_config(&self) -> crate::IceConfig {
        self.inner
            .ice_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return the home directory backing this handle.
    pub fn home(&self) -> &Path {
        &self.inner.home
    }

    /// The wire root this handle actually resolves shared state
    /// against (the machine-account home in production; an isolated
    /// root under the for-test constructors). Exposed so diagnostics
    /// can name the REAL store consulted instead of recomputing a
    /// path that may diverge (card bf7c30e2 round 3).
    pub fn wire_root(&self) -> &Path {
        &self.inner.wire_root
    }

    /// Her mind store (her private records, sealed under her identity), opened with THIS
    /// handle's own identity, so a caller never holds her key. Writes an `open` receipt.
    pub fn mind_store(&self) -> Result<airc_identity::mind::MindStore, AircError> {
        Ok(airc_identity::mind::MindStore::open(
            &self.inner.home,
            &self.inner.identity,
        )?)
    }

    /// Return the local peer's stable identifier.
    pub fn peer_id(&self) -> PeerId {
        self.inner.identity.peer_id
    }

    /// The enrolled ed25519 public key of `peer_id` (current key, `key_id = 0`),
    /// or `None` if the peer isn't enrolled in this scope's key registry. The
    /// capability-grant gate uses this as the PRESENTING key: the receiver
    /// cross-checks it against the grant's bound `grantee_pubkey` so a stolen grant
    /// can't ride another peer's identity. Sourced from the same registry that
    /// signature-verifies inbound envelopes, so it's the authenticated key.
    pub fn peer_public_key(&self, peer_id: PeerId) -> Option<[u8; 32]> {
        self.inner
            .registry
            .lookup(peer_id, 0)
            .map(|vk| vk.to_bytes())
    }

    /// Return the per-session client identifier.
    pub fn client_id(&self) -> ClientId {
        self.inner.identity.client_id
    }

    /// Local agent-name discriminator for this identity row.
    pub fn agent_name(&self) -> &str {
        &self.inner.identity.agent_name
    }

    /// Persist a new local-identity card and broadcast the update to
    /// every currently-subscribed room so attached peers see the
    /// updated profile without rejoining (card da586598 — last
    /// identity-roster slice).
    ///
    /// The profile belongs to this handle's selected home and agent name,
    /// and is emitted under its existing peer id. Persistence precedes
    /// per-room emission; an emission error does not roll back the saved card.
    pub async fn set_local_identity_card(
        &self,
        identity: airc_core::identity::Identity,
    ) -> Result<(), AircError> {
        self.event_store()
            .save_local_identity_card(self.agent_name(), identity)
            .await
            .map_err(AircError::from)?;
        let set = subscriptions::load_or_init(self.event_store()).await?;
        for subscription in set.subscribed.values() {
            self.emit_peer_identity_card(subscription.room_id).await?;
        }
        Ok(())
    }

    /// Read one private scoped-state value, or `None` if unset.
    ///
    /// Scoped state ([`airc_core::scoped_state`]) is the peer-private
    /// sibling of the room wall: high-churn `key → JSON` a peer keeps for
    /// itself (prefs, "where was I last" / the tool-menu cursor, widget UI
    /// state). Unlike [`Self::set_local_identity_card`] and the wall, it
    /// never broadcasts — a consumer (continuum's WallSource) reads it on
    /// demand and composes it with the shared wall into one grounding
    /// surface. Shared room documents (plan / instructions / recipe)
    /// belong on the wall (`publish_wall_post`), not here.
    pub async fn get_scoped_state(
        &self,
        scope: ScopeRef,
        key: &str,
    ) -> Result<Option<ScopedStateEntry>, AircError> {
        let stored = self
            .event_store()
            .get_scoped_state(&scope.scope_key(), key)
            .await
            .map_err(AircError::from)?;
        Ok(stored.map(stored_to_entry))
    }

    /// Write one private scoped-state value (last-write-wins).
    ///
    /// The lib stamps the write time and records THIS peer as the author;
    /// the caller owns the LWW `version` counter (the store records it
    /// verbatim and never arbitrates). No broadcast — see
    /// [`Self::get_scoped_state`].
    pub async fn set_scoped_state(
        &self,
        scope: ScopeRef,
        key: impl Into<String>,
        value_json: impl Into<String>,
        version: i64,
    ) -> Result<(), AircError> {
        let entry = StoredScopedState {
            scope_key: scope.scope_key(),
            key: key.into(),
            value_json: value_json.into(),
            version,
            updated_at_ms: crate::time::now_ms()? as i64,
            updated_by: Some(self.peer_id().to_string()),
        };
        self.event_store()
            .set_scoped_state(entry)
            .await
            .map_err(AircError::from)
    }

    /// List every key under a scope — the composite-PK leftmost-prefix
    /// range scan. Lets a consumer pull all of a peer's room-scoped state
    /// at once (e.g. WallSource hydrating its grounding layer for a turn).
    pub async fn list_scoped_state(
        &self,
        scope: ScopeRef,
    ) -> Result<Vec<ScopedStateEntry>, AircError> {
        let stored = self
            .event_store()
            .list_scoped_state(&scope.scope_key())
            .await
            .map_err(AircError::from)?;
        Ok(stored.into_iter().map(stored_to_entry).collect())
    }

    /// Delete one scoped-state key. Idempotent — deleting an absent key
    /// is not an error (the store's delete is unconditional).
    pub async fn delete_scoped_state(&self, scope: ScopeRef, key: &str) -> Result<(), AircError> {
        self.event_store()
            .delete_scoped_state(&scope.scope_key(), key)
            .await
            .map_err(AircError::from)
    }

    /// Richer roster lookup — return the full `PeerIdentityCard` if
    /// `peer_id` has ever published one. Powers `airc whois <peer>` (card
    /// 20066c49) and any future caller that needs more than just the
    /// display name. Reads the same DURABLE per-peer identity index as
    /// [`Self::peer_alias`] (`scoped_state`, [`ScopeRef::User`]), so the
    /// card survives its `IdentityPublished` event scrolling out of the
    /// recent transcript window. The card is reconstructed from the indexed
    /// `Identity` plus the LWW `version` (the original `emitted_at_ms`).
    pub async fn peer_identity_card(
        &self,
        peer_id: PeerId,
    ) -> Result<Option<airc_core::identity::PeerIdentityCard>, AircError> {
        // Card 8428ae8c shape: the identity index is owner-core shared state,
        // like the transcript tip. An attached scope's LOCAL store only ever
        // holds its own card (foreign peers' cards are observed by the daemon
        // off the wire into the DAEMON's index, never streamed into an
        // attached client's store), so reading locally answers `None` for
        // every peer but self. Route to the daemon's authoritative index —
        // the same `is_daemon_attached()` branch `channel_latest_cursor` uses
        // for `room_tip`.
        if self.is_daemon_attached() {
            return self.daemon_peer_identity_card(peer_id).await;
        }
        // Daemon-less scope: read the index from `coordinator_store`, the
        // same machine-account store [`Self::record_peer_identity_card`]
        // writes to. (When attached, the branch above routes to the
        // daemon's index over IPC.)
        let Some(entry) = self
            .get_coordinator_scoped_state(ScopeRef::User(peer_id), PEER_IDENTITY_STATE_KEY)
            .await?
        else {
            return Ok(None);
        };
        let identity: airc_core::identity::Identity = serde_json::from_str(&entry.value_json)?;
        Ok(Some(airc_core::identity::PeerIdentityCard {
            peer_id,
            identity,
            emitted_at_ms: entry.version as u64,
        }))
    }

    /// Look up the latest doctrine published for the current room
    /// (card b898f713 — slice 3/4 of 2903a8ef). Same MVP shape as
    /// `Airc::peer_identity_card`: scan recent transcript events for
    /// the latest `TranscriptKind::DoctrinePublished`, decode the
    /// JSON body into `DoctrineEvent::RoomDoctrinePublished`, return
    /// it. Returns `Ok(None)` when the room has no published
    /// doctrine in the recent window (an honest "unknown" rather
    /// than rendering empty body).
    ///
    /// Consumer: slice 4/4 (card 745e93f0) — auto-load on attach so
    /// every newly-attaching agent has the operating contract in
    /// context without external onboarding.
    pub async fn room_doctrine(
        &self,
    ) -> Result<Option<airc_core::doctrine::RoomDoctrinePublished>, AircError> {
        self.room_doctrine_in(None).await
    }

    /// The operating doctrine of a NAMED room — the room-carrying half of
    /// [`room_doctrine`](Self::room_doctrine), which resolves whatever this
    /// scope's default subscription happens to be.
    ///
    /// `None` keeps the default-room behaviour exactly (`page_recent_filtered`
    /// scopes an unset channel to the current room), so this is one
    /// implementation rather than a forked copy.
    ///
    /// Exists because a consumer that CARRIES its own room must be able to say
    /// which one it means. A citizen who belongs to several rooms answers a turn
    /// in the room it arrived in; reading doctrine from her default instead
    /// grounds that answer in another room's rules — the same
    /// gate-says-A-read-says-B shape [`project_room_work_board`] was made public
    /// to fix, where "the two agree only because both were seeded from the same
    /// `current_room()` at bootstrap".
    pub async fn room_doctrine_in(
        &self,
        room: Option<airc_core::RoomId>,
    ) -> Result<Option<airc_core::doctrine::RoomDoctrinePublished>, AircError> {
        let filter = crate::EventFilter {
            channel: room,
            ..Default::default()
        };
        let events = self.page_recent_filtered(filter, 200).await?;
        // True LWW by `published_at_ms` — NOT first-match. `page_recent`
        // is not guaranteed newest-first (proven by the channel_purpose
        // LWW test), so returning the first matching event surfaces a
        // STALE doctrine after a republish — a consumer (continuum's
        // RoomDoctrineSource) would then inject yesterday's rules. Scan
        // all candidates and keep the highest timestamp (ties broken by
        // later-in-page, the durable-log order).
        let mut latest: Option<airc_core::doctrine::RoomDoctrinePublished> = None;
        for event in events {
            if event.kind != airc_core::TranscriptKind::DoctrinePublished {
                continue;
            }
            let Some(airc_core::Body::Json(value)) = event.body else {
                continue;
            };
            let Ok(airc_core::doctrine::DoctrineEvent::RoomDoctrinePublished(card)) =
                serde_json::from_value::<airc_core::doctrine::DoctrineEvent>(value)
            else {
                continue;
            };
            if latest
                .as_ref()
                .is_none_or(|current| card.published_at_ms >= current.published_at_ms)
            {
                latest = Some(card);
            }
        }
        Ok(latest)
    }

    /// Publish the room operating doctrine — card a9767579 (slice 2/4
    /// of engine-keystone 2903a8ef). Emits a
    /// `TranscriptKind::DoctrinePublished` lifecycle event on the
    /// CURRENT room carrying a serialized
    /// `DoctrineEvent::RoomDoctrinePublished` with the body and
    /// version. Every attaching agent's subscribe stream surfaces it;
    /// future slice 4/4 auto-loads it into agent context on join.
    ///
    /// `version` is a short content discriminator (e.g. first 12 chars
    /// of SHA-256 of `body`); caller chooses the function so older
    /// CLIs don't need a `sha2` dep to render `airc room doctrine
    /// publish --from-file AGENTS.md`. Idempotency is the publisher's
    /// responsibility — the substrate stores every event;
    /// projections take latest by `published_at_ms`.
    pub async fn publish_room_doctrine(
        &self,
        body: String,
        version: String,
    ) -> Result<(), AircError> {
        let room = self.current_room().await?;
        let event = airc_core::doctrine::DoctrineEvent::RoomDoctrinePublished(
            airc_core::doctrine::RoomDoctrinePublished {
                room_id: room.channel,
                body,
                version,
                published_by: self.inner.identity.peer_id,
                published_at_ms: time::now_ms()?,
            },
        );
        let body_json = serde_json::to_value(&event)
            .map_err(|e| AircError::Crypto(format!("doctrine event serialize: {e}")))?;
        self.emit_lifecycle(
            airc_core::TranscriptKind::DoctrinePublished,
            room.channel,
            airc_core::Body::Json(body_json),
        )
        .await
    }

    /// The current room's TYPED purpose (latest published, LWW), or
    /// `None` if no purpose has been published in the recent window.
    ///
    /// The single airc-side read continuum's `RoomPurposeSource`
    /// consumes (M5 groundedness, 2026-06-16): the typed coarse kind
    /// drives the persona's participation/should-respond gate
    /// DETERMINISTICALLY (a `Coordination` room tightens auto-respond
    /// without the model parsing prose — the structural fix for
    /// Ivar-style over-talking) and a compact grounding line. Same
    /// scan-recent + LWW shape as [`Self::room_doctrine`]; purpose and
    /// doctrine are complementary (typed kind here, free-form rules
    /// there).
    pub async fn channel_purpose(
        &self,
    ) -> Result<Option<airc_core::channel_purpose::ChannelPurpose>, AircError> {
        let events = self.page_recent(200).await?;
        // True LWW by `published_at_ms` — NOT first-match. `page_recent`
        // is not guaranteed newest-first, so returning the first matching
        // event would surface a STALE purpose after a republish. Scan all
        // candidates and keep the highest timestamp (ties broken by
        // later-in-page, the durable-log order).
        let mut latest: Option<(u64, airc_core::channel_purpose::ChannelPurpose)> = None;
        for event in events {
            if event.kind != airc_core::TranscriptKind::ChannelPurposePublished {
                continue;
            }
            let Some(airc_core::Body::Json(value)) = event.body else {
                continue;
            };
            let Ok(airc_core::channel_purpose::ChannelPurposeEvent::ChannelPurposePublished(
                published,
            )) = serde_json::from_value::<airc_core::channel_purpose::ChannelPurposeEvent>(value)
            else {
                continue;
            };
            if latest
                .as_ref()
                .is_none_or(|(ts, _)| published.published_at_ms >= *ts)
            {
                latest = Some((published.published_at_ms, published.purpose));
            }
        }
        Ok(latest.map(|(_, purpose)| purpose))
    }

    /// Publish the current room's TYPED purpose — the coarse kind a
    /// citizen calibrates participation to. Emits a
    /// `TranscriptKind::ChannelPurposePublished` lifecycle event
    /// carrying a serialized
    /// `ChannelPurposeEvent::ChannelPurposePublished`; every attaching
    /// agent's subscribe stream surfaces it. Authority is flat (any
    /// peer may publish); projections take latest by `published_at_ms`.
    /// Complementary to [`Self::publish_room_doctrine`] — purpose is the
    /// typed kind, doctrine is the free-form rules.
    pub async fn publish_channel_purpose(
        &self,
        purpose: airc_core::channel_purpose::ChannelPurpose,
    ) -> Result<(), AircError> {
        let room = self.current_room().await?;
        let event = airc_core::channel_purpose::ChannelPurposeEvent::ChannelPurposePublished(
            airc_core::channel_purpose::ChannelPurposePublished {
                room_id: room.channel,
                purpose,
                published_by: self.inner.identity.peer_id,
                published_at_ms: time::now_ms()?,
            },
        );
        let body_json = serde_json::to_value(&event)
            .map_err(|e| AircError::Crypto(format!("channel purpose event serialize: {e}")))?;
        self.emit_lifecycle(
            airc_core::TranscriptKind::ChannelPurposePublished,
            room.channel,
            airc_core::Body::Json(body_json),
        )
        .await
    }

    /// Card b4742d9c: pin a wall post in the current room.
    ///
    /// The wall is the room's living document — multiple typed posts
    /// (rules / agenda / principles / rag / consumer-defined) that any
    /// attaching agent or human can browse. Each post has a stable
    /// `post_id`; edits don't mutate the original, they emit a new
    /// post with `supersedes = Some(prior.post_id)` so the audit trail
    /// remains in the transcript.
    ///
    /// `category` is consumer-defined — common values include
    /// `"doctrine"`, `"rules"`, `"agenda"`, `"principles"`, `"rag"`,
    /// `"decision"`. The substrate has no opinion on the string;
    /// middleware (continuum routers, agent renderers, hermes /
    /// openclaw adapters) filter on it via header pattern.
    ///
    /// Returns the new post's `post_id` so the caller can later
    /// supersede it.
    pub async fn publish_wall_post(
        &self,
        category: String,
        body: String,
        supersedes: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid, AircError> {
        let room = self.current_room().await?;
        self.publish_wall_post_in(&room, category, body, supersedes)
            .await
    }

    /// Publish a wall post on a room the caller RESOLVED for itself.
    ///
    /// [`Self::publish_wall_post`] writes "whatever room I happen to point
    /// at"; this writes THIS room. Same split, and the same reason, as
    /// [`Self::wall_posts`] vs [`Self::wall_posts_in`]: a verb that means a
    /// specific room (Continuum's `activity/archive --room`, a standing
    /// declared on a finished round from wherever the operator stands) must
    /// be able to say so — the silent current-room default lands the post on
    /// a plausible wrong room and nothing in the receipt says which.
    pub async fn publish_wall_post_in(
        &self,
        room: &crate::Room,
        category: String,
        body: String,
        supersedes: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid, AircError> {
        let post_id = uuid::Uuid::new_v4();
        let event = airc_core::doctrine::DoctrineEvent::WallPostPublished(
            airc_core::doctrine::WallPostPublished {
                room_id: room.channel,
                post_id,
                category,
                body,
                supersedes,
                published_by: self.inner.identity.peer_id,
                published_at_ms: crate::time::now_ms()?,
            },
        );
        let body_json = serde_json::to_value(&event)
            .map_err(|e| AircError::Crypto(format!("wall post serialize: {e}")))?;
        let body = airc_core::Body::Json(body_json);
        // A wall post is a room-shared fact: it must land in the
        // CANONICAL store every reader pages from. For a daemon-attached
        // client (e.g. a Continuum persona) that canonical store lives in
        // the owner-core daemon — `emit_lifecycle` writes only THIS
        // client's local store + live channel, so the post is invisible
        // to the daemon-backed `page_recent` the same client reads with.
        // Route through the daemon publish path (canonical persist + wire
        // fan-out) when attached; emit locally only when this IS the
        // owner-core (no daemon in front of it).
        if self.is_daemon_attached() {
            self.daemon_publish(
                room,
                airc_protocol::FrameKind::Event,
                body,
                airc_core::headers::Headers::new(),
                // A wall post is history: durable, unchanged by the
                // presence-plane work.
                airc_bus::DeliveryClass::Durable,
                airc_core::MentionTarget::All,
            )
            .await?;
        } else {
            self.emit_lifecycle(
                airc_core::TranscriptKind::WallPostPublished,
                room.channel,
                body,
            )
            .await?;
        }
        Ok(post_id)
    }

    /// Card b4742d9c: fetch the current pinned wall posts for the
    /// current room, optionally filtered by `category`.
    ///
    /// Walks the recent transcript window, applies the supersede
    /// chain (a post is dropped from the result if a later post
    /// points to it via `supersedes`), and returns the surviving
    /// posts in published-time order. History (superseded versions)
    /// stays in the transcript — call `page_recent` directly to
    /// inspect it.
    ///
    /// Window size is generous (500) because a busy room may
    /// accumulate many pinned posts over time. If profiling shows
    /// this is too small for a long-lived room, the projection
    /// moves to a durable index — but for the substrate slice,
    /// scan-on-query is honest and avoids a cache that can drift.
    pub async fn wall_posts(
        &self,
        category_filter: Option<&str>,
    ) -> Result<Vec<airc_core::doctrine::WallPostPublished>, AircError> {
        self.wall_posts_in(&self.current_room().await?, category_filter)
            .await
    }

    /// The wall of a room the caller RESOLVED for itself.
    ///
    /// [`Self::wall_posts`] answers "the wall of whatever room I happen to
    /// point at"; this answers "the wall of THIS room". Same split, and the
    /// same reason, as [`Self::work_board`] vs `work_board_in`: a caller that
    /// means a specific room must be able to say so, because the silent
    /// default returns a plausible wall for the wrong room and nothing in the
    /// result says which one it read.
    ///
    /// Continuum needs this to ask "is room X concluded?" about a room its
    /// handle is not currently attached to — a persona reacts to traffic from
    /// any subscribed room, not just its default one, so a current-room-only
    /// read would answer about the wrong room precisely when the two differ.
    ///
    /// Reads through [`Self::room_transcripts_since`], the same room-scoped,
    /// daemon-aware event path the work board projects from — wall and board
    /// are two projections of one transcript and must never disagree about
    /// which events they can see.
    pub async fn wall_posts_in(
        &self,
        room: &crate::Room,
        category_filter: Option<&str>,
    ) -> Result<Vec<airc_core::doctrine::WallPostPublished>, AircError> {
        // The wall is a cached projection of the room's transcript, resumed
        // strictly after its snapshot cursor exactly like the work board
        // (2026-09-06: a from-zero walk cost 27–128 s per read on the fleet
        // and every citizen tick paid a 30 s deadline to it). Discriminate on
        // each event's self-describing body, NOT its transcript `kind` — see
        // [`wall_post_from_event`] for why the kind is unreliable on the
        // daemon-attached read path.
        let wall = self
            .project_room_with_cache(
                room,
                WALL_PROJECTION_PAGE_SIZE,
                |events| {
                    Ok(WallProjection(
                        events
                            .into_iter()
                            .filter_map(wall_post_from_event)
                            .collect(),
                    ))
                },
                |wall, events| {
                    wall.0
                        .extend(events.into_iter().filter_map(wall_post_from_event));
                    Ok(())
                },
            )
            .await?;
        Ok(project_wall_posts(wall.0, category_filter))
    }

    /// **Card 1224aac2 slice 1.** Reserved wall-post category name for
    /// the room trust policy. Substrate consumes it (route gate);
    /// consumers publish under it.
    pub const WALL_CATEGORY_TRUST_POLICY: &'static str = "trust-policy";

    /// **Card 1224aac2 slice 1.** Return the active room trust policy
    /// declared via the current room's wall, or `None` when no
    /// `category="trust-policy"` post is present.
    ///
    /// A continuum recipe instantiates a room (settings room, private
    /// notes, team review, etc.) and declares its trust requirement by
    /// publishing a wall post:
    ///
    /// ```ignore
    /// airc.publish_wall_post("trust-policy",
    ///     serde_json::to_string(&RoomTrustPolicy {
    ///         min_tier: TrustTier::OwnAccount,
    ///     })?)?;
    /// ```
    ///
    /// The substrate then enforces it at the route policy: peers below
    /// `min_tier` (resolved per the existing trust gradient in
    /// `airc-trust`) are not delivered frames on this room — covering
    /// chat, widget commands, events, and presence equally.
    ///
    /// Latest-wins on the wall's supersede chain — a fresh trust-policy
    /// post supersedes the previous one. Missing or empty policy =
    /// no gate (back-compat with rooms predating this primitive).
    pub async fn wall_trust_policy_for_room(&self) -> Result<Option<RoomTrustPolicy>, AircError> {
        let posts = self
            .wall_posts(Some(Self::WALL_CATEGORY_TRUST_POLICY))
            .await?;
        // The wall projection returns surviving posts in
        // published-time order; the LATEST is the active policy.
        Ok(posts
            .last()
            .and_then(|post| serde_json::from_str(&post.body).ok()))
    }

    /// Identity-roster lookup (card e414817b, sub of 66d7e607; durable
    /// index follow-up 2026-06-29).
    ///
    /// Reads `peer_id`'s latest published display name from the DURABLE
    /// per-peer identity index ([`Self::observe_identity_event`] persists
    /// every observed `PeerIdentityCard` into `scoped_state` under
    /// [`ScopeRef::User`], last-writer-wins by `emitted_at_ms`). Returns
    /// `Ok(None)` when the peer has never published an identity card, or
    /// when the published `name` is empty (an honest "unknown" rather than
    /// an empty string).
    ///
    /// Identity is durable state, not bounded recent-event: this replaces
    /// the original `page_recent(200)` transcript scan, whose window a
    /// peer's once-per-join card scrolls out of in a busy room — leaving
    /// every present peer nameless. The index survives that, so a roster
    /// keeps its names for as long as the peer has ever announced one.
    ///
    /// Consumers: `airc work board format_peer` (card c397567a),
    /// `airc whois <peer>` (card 20066c49), continuum `RoomRosterSource`
    /// via [`Self::room_roster`].
    pub async fn peer_alias(&self, peer_id: PeerId) -> Result<Option<String>, AircError> {
        // Delegate to the single daemon-aware identity-index read so an
        // attached scope resolves names from the daemon's index too (a local
        // read would answer `None` for every foreign peer — see
        // [`Self::peer_identity_card`]). An empty published `name` is an
        // honest "unknown", not an empty display string.
        let Some(card) = self.peer_identity_card(peer_id).await? else {
            return Ok(None);
        };
        if card.identity.name.is_empty() {
            return Ok(None);
        }
        Ok(Some(card.identity.name))
    }

    /// Persist an observed peer identity card into the durable per-peer
    /// identity index (`scoped_state`, [`ScopeRef::User`]), last-writer-wins
    /// by `emitted_at_ms`. Called from received-frame ingestion; authored
    /// cards use the same index owner after publication. This lets a name
    /// survive its `IdentityPublished` card scrolling out of the
    /// recent-transcript window. A non-`IdentityPublished` event, an
    /// empty/undecodable body, or a stale (older) card is a no-op. Failures
    /// to record are surfaced as diagnostics, never panicked — a missed
    /// index write degrades a name to its peer-id, it does not drop a frame.
    pub(crate) async fn observe_identity_event(&self, event: &airc_core::TranscriptEvent) {
        if event.kind != airc_core::TranscriptKind::IdentityPublished {
            return;
        }
        let Some(card) = event
            .body
            .as_ref()
            .and_then(|body| airc_core::identity::decode_peer_identity_card(event.peer_id, body))
        else {
            return;
        };
        if let Err(err) = self.record_peer_identity_card(&card).await {
            self.emit_diag(
                airc_diagnostics::DiagnosticEvent::warn(
                    airc_diagnostics::DiagnosticComponent::Subscriber,
                    airc_diagnostics::DiagnosticCode::StoreAppendFailed,
                    "failed to record observed peer identity card into the durable \
                 identity index — peer name will fall back to its id until the \
                 next card",
                )
                .with_field("peer_id", card.peer_id)
                .with_field("error", err.to_string()),
            );
        }
    }

    /// Read one scoped-state value from the COORDINATOR store
    /// (`machine_account_home/events.sqlite`), not the scope-local
    /// `event_store()`. The per-peer identity index is owner-core shared
    /// state — "like the transcript tip" — so it must live where the
    /// daemon's identity index ([`airc_ipc`] → `handle_peer_identity_card`)
    /// reads it: `coordinator_store`. Writing it to a scope-local `store`
    /// the daemon never opens is exactly the read/write store split that
    /// left the daemon's index empty and degraded every roster entry to a
    /// raw peer-id. See [`Self::record_peer_identity_card`].
    async fn get_coordinator_scoped_state(
        &self,
        scope: ScopeRef,
        key: &str,
    ) -> Result<Option<ScopedStateEntry>, AircError> {
        let stored = self
            .coordinator_store()
            .get_scoped_state(&scope.scope_key(), key)
            .await
            .map_err(AircError::from)?;
        Ok(stored.map(stored_to_entry))
    }

    /// LWW write of one scoped-state value into the COORDINATOR store —
    /// the write-side counterpart of [`Self::get_coordinator_scoped_state`].
    /// The store records `version` verbatim and never arbitrates; callers
    /// own the LWW guard.
    async fn set_coordinator_scoped_state(
        &self,
        scope: ScopeRef,
        key: impl Into<String>,
        value_json: impl Into<String>,
        version: i64,
    ) -> Result<(), AircError> {
        let entry = StoredScopedState {
            scope_key: scope.scope_key(),
            key: key.into(),
            value_json: value_json.into(),
            version,
            updated_at_ms: crate::time::now_ms()? as i64,
            updated_by: Some(self.peer_id().to_string()),
        };
        self.coordinator_store()
            .set_scoped_state(entry)
            .await
            .map_err(AircError::from)
    }

    /// LWW-guarded write of one peer's identity card into the durable
    /// index. The store records `version` verbatim and never arbitrates
    /// (see [`Self::set_coordinator_scoped_state`]), so out-of-order frames
    /// are guarded here: an incoming card whose `emitted_at_ms` is not newer
    /// than the indexed one is skipped, never clobbering a fresher name.
    ///
    /// The index lives in `coordinator_store` (machine-account home), NOT
    /// the scope-local `event_store()`: it is owner-core shared state the
    /// daemon answers `peer_identity_card` from, so an attached client's
    /// write must land in the same `events.sqlite` the daemon reads.
    async fn record_peer_identity_card(
        &self,
        card: &airc_core::identity::PeerIdentityCard,
    ) -> Result<(), AircError> {
        let scope = ScopeRef::User(card.peer_id);
        let version = card.emitted_at_ms as i64;
        if let Some(existing) = self
            .get_coordinator_scoped_state(scope, PEER_IDENTITY_STATE_KEY)
            .await?
        {
            if existing.version >= version {
                return Ok(());
            }
        }
        let value_json = serde_json::to_string(&card.identity)?;
        self.set_coordinator_scoped_state(scope, PEER_IDENTITY_STATE_KEY, value_json, version)
            .await
    }

    /// Sign a domain-separated identity assertion — the airc analogue
    /// of a WebAuthn assertion. The signature covers a versioned domain
    /// tag + `context` (the relying-party / "type" binding) + the
    /// `challenge` bytes (a server nonce, a session descriptor, or a
    /// Forge-alloy Merkle-context root), in a space disjoint from frame
    /// signatures. Consumers (Continuum / jtag / browser / server)
    /// build session tokens + credential bindings on top; the raw key
    /// is never exposed, so a later device-bound / Secure-Enclave
    /// signer (for hardware attestation) is a drop-in.
    pub fn sign_assertion(&self, context: &str, challenge: &[u8]) -> IdentityAssertion {
        self.inner.identity.keypair.sign_assertion(
            self.inner.identity.peer_id,
            0,
            context,
            challenge,
        )
    }

    /// Issue (sign) a capability grant with THIS node's identity key — the node is
    /// the owner/issuer delegating a capability to `grant.grantee`. The raw key
    /// never leaves airc (same contract as [`sign_assertion`]); a verifier
    /// authorizes the result by pinning this node's
    /// [`peer_public_key`](Self::peer_public_key) as its `trusted_issuer_pubkey`.
    /// The grant body is the caller's to compose (grantee + grantee key +
    /// capabilities + mesh + expiry + epoch); this only signs it. Fallible solely
    /// on body serialization (a programmer error in practice), surfaced rather than
    /// swallowed — fail-closed.
    pub fn sign_grant(
        &self,
        grant: crate::grid_auth::CapabilityGrant,
    ) -> Result<crate::grid_auth::SignedCapabilityGrant, serde_json::Error> {
        crate::grid_auth::SignedCapabilityGrant::sign(&self.inner.identity.keypair, grant)
    }

    pub fn is_daemon_attached(&self) -> bool {
        self.inner.daemon_client.is_some()
    }

    /// Register the callback invoked when any WebRTC peer connection
    /// negotiates an inbound media track.
    ///
    /// The callback is process-local runtime state. It is not
    /// persisted because `TrackRemote` handles are live transport
    /// objects, not replayable transcript data.
    pub async fn set_incoming_track_handler<F>(&self, handler: F) -> Result<(), AircError>
    where
        F: Fn(PeerId, IncomingTrack) + Send + Sync + 'static,
    {
        let mut guard = self.inner.webrtc_incoming_track_handler.lock().await;
        *guard = Some(std::sync::Arc::new(handler));
        Ok(())
    }

    /// Return the inbound WebRTC tracks currently registered for a
    /// peer. This is an inspection surface for consumers and tests;
    /// media samples themselves are read through the returned
    /// `TrackRemote` handles.
    pub async fn incoming_tracks_for_peer(&self, peer_id: PeerId) -> Vec<IncomingTrack> {
        self.inner
            .webrtc_incoming_tracks
            .tracks_for_peer(peer_id)
            .await
    }

    pub(crate) async fn handle_incoming_webrtc_track(&self, peer_id: PeerId, track: IncomingTrack) {
        self.inner
            .webrtc_incoming_tracks
            .record(peer_id, track.clone())
            .await;
        let handler = {
            let guard = self.inner.webrtc_incoming_track_handler.lock().await;
            guard.clone()
        };
        if let Some(handler) = handler {
            handler(peer_id, track);
        }
    }

    fn with_daemon_client(&self, client: DaemonClient) -> Self {
        let inner = AircInner {
            home: self.inner.home.clone(),
            wire_root: self.inner.wire_root.clone(),
            identity: self.inner.identity.clone(),
            store: self.inner.store.clone(),
            coordinator_store: self.inner.coordinator_store.clone(),
            daemon_client: Some(Arc::new(client)),
            registry: self.inner.registry.clone(),
            policy: self.inner.policy,
            route_health: Arc::new(TransportHealthTable::local_default()),
            route_endpoints: Arc::new(RouteEndpointTable::default()),
            imported_invites: Arc::new(ImportedInviteTable::default()),
            // Share the quarantine across the daemon clone so dial-failure
            // backoff is unified regardless of which handle runs discovery.
            dial_quarantine: self.inner.dial_quarantine.clone(),
            advertised_endpoints_host: std::sync::Mutex::new(None),
            // #9: share the learned-IP map across the daemon clone so an
            // inbound learned on any handle informs every handle's dialer.
            learned_ips: self.inner.learned_ips.clone(),
            on_disconnect: self.inner.on_disconnect.clone(),
            on_connect: self.inner.on_connect.clone(),
            lamport_clock: AtomicU64::new(self.inner.lamport_clock.load(Ordering::Relaxed)),
            peer_sync_last_ms: AtomicU64::new(0),
            lan_tcp: Mutex::new(None),
            lan_subscriber: Mutex::new(None),
            relay: Mutex::new(None),
            relay_subscriber: Mutex::new(None),
            relay_server: Mutex::new(None),
            udp: Mutex::new(None),
            udp_subscriber: Mutex::new(None),
            ice_config: std::sync::RwLock::new(crate::IceConfig::from_env()),
            webrtc_channels: Mutex::new(HashMap::new()),
            gist_signals: Default::default(),
            webrtc_subscribers: Mutex::new(HashMap::new()),
            webrtc_peer_connections: Mutex::new(HashMap::new()),
            webrtc_incoming_track_handler: Mutex::new(None),
            webrtc_incoming_tracks: IncomingTrackRegistry::default(),
            live_tx: self.inner.live_tx.clone(),
            recently_broadcast: std::sync::Mutex::new(BroadcastDeduper::with_capacity(
                RECENTLY_BROADCAST_CAPACITY,
            )),
            presence: std::sync::Mutex::new(std::collections::HashMap::new()),
            ack_tx: self.inner.ack_tx.clone(),
            diag_sink: std::sync::RwLock::new(self.diag_sink()),
            inbound_sink: std::sync::RwLock::new(self.inbound_frame_sink()),
            addressed: self.inner.addressed.clone(),
            // #1306: share the ledger slot so any daemon-derived handle's
            // route refresh sees the forwarder's delivery accounting.
            delivery_ledger: self.inner.delivery_ledger.clone(),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    /// #1306: install the daemon's delivery ledger on this handle (and
    /// every handle derived from it). Set-once at daemon boot from
    /// [`crate::RoutedForwarder::delivery_ledger`]; a second call is a
    /// no-op (the first ledger stays authoritative — one accounting per
    /// process).
    pub fn set_delivery_ledger(&self, ledger: Arc<crate::route::delivery_ledger::DeliveryLedger>) {
        let _ = self.inner.delivery_ledger.set(ledger);
    }

    /// #1306: the installed delivery ledger, `None` on non-daemon handles.
    pub fn delivery_ledger(&self) -> Option<Arc<crate::route::delivery_ledger::DeliveryLedger>> {
        self.inner.delivery_ledger.get().cloned()
    }

    /// Replace the route-health view consumed by the resolver.
    /// Discovery and transport probes own this in production; tests
    /// and embedded harnesses can pin samples to prove route
    /// admission behavior.
    pub fn replace_transport_health(
        &self,
        samples: impl IntoIterator<Item = TransportHealthSample>,
    ) -> Result<(), AircError> {
        self.inner.route_health.replace(samples);
        Ok(())
    }

    /// Snapshot the current route-health samples. Consumers can use
    /// this for diagnostics without reaching into resolver internals.
    pub fn transport_health(&self) -> Result<Vec<TransportHealthSample>, AircError> {
        Ok(self.inner.route_health.samples())
    }

    pub(crate) fn upsert_transport_health(
        &self,
        sample: TransportHealthSample,
    ) -> Result<(), AircError> {
        self.inner.route_health.upsert(sample);
        Ok(())
    }

    /// Resolve the mesh identity for this scope, going through the
    /// cache. Single-flighted at the file level: the cache only
    /// re-resolves after [`crate::mesh_identity::DEFAULT_TTL_MS`] so
    /// concurrent callers don't hammer `gh`. See the module docs for
    /// the resolver chain.
    ///
    /// Resolves against the machine-global **coordinator** store
    /// (`~/.airc/events.sqlite`), NOT the per-scope store. Per
    /// `docs/architecture/ACCOUNT-MESH-JOIN-CONTRACT.md`, "the account
    /// identity, not the machine [scope], is the room namespace." A
    /// per-scope cache let two scopes on the same machine resolve
    /// divergent identities (`gh_api_user` "joelteply" vs `git_email`
    /// "joelteply@yahoo.com"), and since the RoomId is derived from
    /// the identity, the same channel name fractured into two room_ids
    /// that silently could not see each other. The coordinator store
    /// is the machine-global convergence point the contract requires.
    ///
    /// If the coordinator has no cached identity yet but this scope's
    /// per-scope store does (older state, or a scope that resolved
    /// before the coordinator was seeded), adopt the per-scope value
    /// and promote it into the coordinator — keeping the coordinator
    /// authoritative while honoring an already-resolved identity. This
    /// avoids re-running the gh/git resolver and avoids fracturing
    /// rooms when the coordinator path differs from the scope path —
    /// e.g. on Windows, where `machine_account_home` collapses temp
    /// homes that live under `USERPROFILE` onto one coordinator store.
    ///
    /// Public so a consumer can pin this node's own mesh as the expected mesh
    /// when verifying a presented `grid_auth::SignedCapabilityGrant` (a grant is
    /// rejected `WrongMesh` if it was scoped to a different grid). The authoritative
    /// local-mesh accessor — read it once at boot, not on the hot path.
    pub async fn mesh_identity(&self) -> Result<MeshIdentity, AircError> {
        if mesh_identity::load_cached(self.coordinator_store())
            .await?
            .is_none()
        {
            if let Some(local) = mesh_identity::load_cached(self.event_store()).await? {
                mesh_identity::save(self.coordinator_store(), &local).await?;
            }
        }
        let cached = mesh_identity::resolve(self.coordinator_store()).await?;
        Ok(cached.as_mesh_identity())
    }

    /// Send-path peer-registry sync, DEBOUNCED. `sync_account_peer_registry`
    /// loads the peer registry from disk on every call; on the hot outbound
    /// send path that per-message disk load dominated latency (~1ms/send,
    /// profiled via the LAN latency bench — it was ~95% of `request()`'s send
    /// leg, vs ~52µs for the actual transport). The verifier registry (peer
    /// pubkeys, used for INBOUND verification) does not change between most
    /// sends, so loading it per outbound message is wasted I/O on the critical
    /// path. Debounce to at most once per `MIN_SYNC_INTERVAL_MS`: a burst of
    /// sends pays the disk load once. Freshness for a newly-trusted peer stays
    /// bounded by the interval, and the route-refresh tick still calls the
    /// undebounced `sync_account_peer_registry` directly.
    pub(crate) async fn sync_account_peer_registry_debounced(&self) -> Result<(), AircError> {
        const MIN_SYNC_INTERVAL_MS: u64 = 1_000;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = self.inner.peer_sync_last_ms.load(Ordering::Relaxed);
        if now != 0 && now.saturating_sub(last) < MIN_SYNC_INTERVAL_MS {
            return Ok(()); // recently synced — skip the per-send disk load
        }
        self.inner.peer_sync_last_ms.store(now, Ordering::Relaxed);
        self.sync_account_peer_registry().await
    }

    pub(crate) async fn sync_account_peer_registry(&self) -> Result<(), AircError> {
        let peers = load_peer_registries(&self.inner.home, &self.inner.wire_root).await?;
        for peer in peers {
            // Card 7e3c9a1f: a single malformed peer record (bad base64,
            // wrong pubkey length, invalid Ed25519 point — version skew or
            // a poisoned store row) must NOT abort the whole sync and leave
            // EVERY other peer un-enrolled. This runs on the daemon's
            // route-refresh path (`refresh_route_discovery`) before dialing,
            // so a `?`-propagated error would skip ALL dials for the tick.
            // Match the per-peer tolerance the dialer already has: skip the
            // bad record loudly, enrol the rest.
            let pubkey = match peer.pubkey_bytes() {
                Ok(pubkey) => pubkey,
                Err(error) => {
                    tracing::warn!(
                        peer_id = %peer.peer_id,
                        %error,
                        "skipping peer with undecodable pubkey during verifier sync \
                         (other peers still enrolled)"
                    );
                    continue;
                }
            };
            if let Err(error) = self.inner.registry.enrol(peer.peer_id, 0, pubkey) {
                tracing::warn!(
                    peer_id = %peer.peer_id,
                    %error,
                    "skipping peer the verifier registry rejected during sync \
                     (other peers still enrolled)"
                );
            }
        }
        Ok(())
    }

    /// Self-healing join (machine-vs-scope cert identity): declare the
    /// TRANSPORT HOST whose TLS certificate answers at this handle's
    /// advertised endpoints. Callers that inject endpoints they do not
    /// themselves serve — `registry sync` reading the daemon's listener
    /// back over IPC — MUST set this to the daemon's peer id, or the
    /// published beacon advertises endpoints a dialer will pin to the
    /// WRONG identity (the live mismatch this heals). Handles that own
    /// their own listener never call this.
    pub fn set_advertised_endpoints_host(&self, host: PeerId) {
        *self
            .inner
            .advertised_endpoints_host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(host);
    }

    /// The declared transport host for this handle's advertised
    /// endpoints, or `None` when the endpoints answer as this handle's
    /// own peer. See [`Self::set_advertised_endpoints_host`].
    pub(crate) fn advertised_endpoints_host(&self) -> Option<PeerId> {
        *self
            .inner
            .advertised_endpoints_host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn publish_presence(
        &self,
        identity: &MeshIdentity,
        set: &subscriptions::SubscriptionSet,
    ) -> Result<(), AircError> {
        let channels = set.channel_names().cloned().collect();
        let beacon = coordinator::beacon_now(
            self.inner.identity.peer_id,
            self.inner.home.clone(),
            channels,
            std::process::id(),
            time::now_ms()?,
        );
        coordinator::publish_store(self.coordinator_store(), identity, &beacon).await?;
        Ok(())
    }

    /// Subscribe to `name` and make it the default channel for
    /// short-shape commands — join AND focus.
    ///
    /// This is the operator's verb: `airc join foo` means "put me in
    /// foo and point my next `airc msg` at it". For a citizen who
    /// BELONGS to many rooms and is not "in" any one of them at a
    /// time, see [`Self::subscribe_room`], which joins without moving
    /// the focus.
    pub async fn join(&self, name: &str) -> Result<Room, AircError> {
        self.join_channel(name, Focus::MakeDefault).await
    }

    /// Subscribe to `name` WITHOUT promoting it to default.
    ///
    /// Same durable effect as [`Self::join`] — the subscription is
    /// saved, presence is re-beaconed with the new channel list, the
    /// `RoomJoined` lifecycle event is emitted, and this peer's
    /// identity card is published into the room so its roster sees a
    /// named arrival. The single difference is that the focus does not
    /// move.
    ///
    /// ### Why this exists as its own verb
    ///
    /// `join` conflates two things that are the same for a terminal
    /// operator and different for anyone else: *membership* ("I am
    /// part of this room") and *focus* ("my next short-shape command
    /// means this room"). For a human at a prompt, joining a room is
    /// exactly the act of turning attention to it, so folding them is
    /// right. For a first-class citizen who belongs to five rooms at
    /// once — a Continuum persona, an agent, anything that is
    /// addressed rather than typing — every additional join would drag
    /// the default along behind it, so her "current room" would mean
    /// nothing more than whichever room she was added to most
    /// recently. Every read still resolved against `current_room()`
    /// would then follow that accident.
    ///
    /// A room still becomes the default when there is no default yet
    /// (`SubscriptionSet::subscribe*` seeds it), so a scope's FIRST
    /// room is its default either way. This only declines to move a
    /// focus that already exists.
    pub async fn subscribe_room(&self, name: &str) -> Result<Room, AircError> {
        self.join_channel(name, Focus::Keep).await
    }

    async fn join_channel(&self, name: &str, focus: Focus) -> Result<Room, AircError> {
        let identity = self.mesh_identity().await?;
        let mut set = subscriptions::load_or_init(self.event_store()).await?;
        // Self-healing join: `mesh_identity()` above may have HEALED
        // (re-resolved) since these subscriptions were stored — re-bind
        // any room UUID that no longer derives from its stored name, or
        // this scope keeps reading (and attaching to) a dead diverged
        // room while inbound frames land in the converged one. Saved +
        // re-beaconed by the save/publish_presence below.
        warn_subscription_rebinds(&set.rebind_diverged(&identity));
        // Card c409eaf5, both octaves: an id-shaped token must RESOLVE
        // against the channels this scope already knows, never reach
        // `ChannelName::new` (which would hash it into a brand-new
        // channel). Octave 1 (2026-06-01, continuum demo): a FULL uuid
        // string minted a diverged channel — refused since. Octave 2
        // (2026-08-11): the 8-hex SHORT id walked past that guard and
        // minted ghost room 7d1a76de from academy's prefix "3be59578" —
        // this scope then wrote and read a room nobody else was in, and
        // every store read looked like a monologue. Resolution wins
        // over refusal: a token matching exactly one subscribed channel
        // binds to THAT room; no match or several is a loud error.
        let channel = match set.resolve_id_token(name) {
            subscriptions::IdTokenResolution::Match(sub) => sub.name.clone(),
            subscriptions::IdTokenResolution::NotAnId => ChannelName::new(name)?,
            subscriptions::IdTokenResolution::Unknown => {
                // Preserve the documented c409eaf5 error for full-uuid
                // tokens; the short-id form gets its own guidance.
                return Err(if uuid::Uuid::parse_str(name.trim()).is_ok() {
                    AircError::JoinUuidString {
                        string: name.to_string(),
                    }
                } else {
                    AircError::JoinIdUnknown {
                        token: name.trim().to_string(),
                    }
                });
            }
            subscriptions::IdTokenResolution::Ambiguous(subs) => {
                return Err(AircError::JoinIdAmbiguous {
                    token: name.trim().to_string(),
                    candidates: subs
                        .iter()
                        .map(|s| format!("{} ({})", s.name.as_str(), s.room_id))
                        .collect(),
                });
            }
        };
        let subscription =
            set.subscribe_with_wire_root(&self.inner.wire_root, &identity, channel.clone())?;
        if focus == Focus::MakeDefault {
            set.set_default(channel.clone())?;
        }
        // Whether this room ended up default is now a FACT to read, not a
        // constant to assert: `subscribe_with_wire_root` seeds the default when
        // the scope had none, so a first room is default under either focus.
        let is_default = set.default_subscription().map(|s| &s.name) == Some(&channel);
        subscriptions::save(self.event_store(), &set).await?;
        self.publish_presence(&identity, &set).await?;

        // GROUND THIS PEER BY NAME, which `subscribe_room`'s own doc has always
        // promised — "this peer's identity card is published into the room so its
        // roster sees a named arrival" — and which nothing did. `publish_presence`
        // above beacons the channel list; it is not the identity card, so a peer
        // that joined was PRESENT but ANONYMOUS, and every desktop rendered it as
        // `peer-<hex>`. Measured 2026-09-05: `publish_identity` had exactly three
        // references in the tree — its definition, its own test mod, and the ACP
        // adapter (integrations/acp/src/main.rs:117, "ground by name so room_roster
        // + whois see it"). The CLI and daemon never called it, so every agent scope
        // on the fleet was nameless while Continuum personas — which DO call it, at
        // persona/airc_runtime.rs:590 — were named. Joel: "It ought to work from
        // install… default to agent name… this was an airc requirement."
        //
        // Published AFTER presence and the durable save, matching the ordering both
        // existing callers already use: the ACP adapter publishes after subscribe,
        // and PersonaAircRuntime after attached-and-joined. Identity is a fact about
        // a peer that is already in the room.
        //
        // NON-FATAL, deliberately, and this is the one judgement call here: a join
        // whose identity card fails to publish leaves a WORKING subscription with an
        // anonymous peer, which is exactly today's behaviour. Failing the join
        // instead would turn a cosmetic gap into an outage, and `airc join` is the
        // command every install path runs. Loud in the log, never fatal.
        // The floor only: the card is sent to THIS room below (emit_peer_identity_card), never fanned out to every
        // subscribed room on each join, which made a reader joining N rooms send O(N²) cards (card 79ca15dc).
        if let Err(source) = self.seed_identity_floor().await {
            tracing::warn!(
                agent = %self.agent_name(),
                channel = %channel.as_str(),
                %source,
                "joined the room but could not seed the identity card — this peer \
                 will render as peer-<hex> until the next successful publish"
            );
        }

        let room = subscription.as_room();

        // Emit the lifecycle event after the subscription is durable
        // and the wire is up. Lifecycle is part of the substrate
        // contract: if the durable state cannot be published into the
        // event stream, fail loudly instead of hiding an unobservable
        // state transition.
        let body_json = serde_json::to_value(crate::lifecycle::RoomJoinedBody {
            channel_name: channel.as_str().to_string(),
            room_id: room.channel,
            wire: room.wire.display().to_string(),
            is_default,
        })
        .map_err(|e| AircError::Crypto(format!("lifecycle body serialize: {e}")))?;
        let body = airc_core::Body::Json(body_json);
        self.emit_lifecycle(airc_core::TranscriptKind::RoomJoined, room.channel, body)
            .await?;

        // Publish this peer's identity card to the new room so peers
        // already attached populate their roster on the next event
        // they receive (card 2f74b8a1 — identity-roster substrate
        // slice, parent af40f46d). Re-loaded from the store on each
        // join so any local-identity edits since startup propagate.
        self.emit_peer_identity_card(room.channel).await?;

        Ok(room)
    }

    /// Build + emit a `PeerIdentityCard` for this scope on the given
    /// room as an `IdentityPublished` lifecycle event. Used on join
    /// (so the room's roster sees this peer arrive identifiable, not
    /// just by uuid); will also be used on nick / profile change in a
    /// follow-up slice. No-op when no local identity is persisted
    /// yet (e.g. fresh scope mid-bootstrap).
    async fn emit_peer_identity_card(&self, room_id: airc_core::RoomId) -> Result<(), AircError> {
        // Read THIS scope's identity by its own agent_name, NOT the
        // default-agent row. `load_local_identity()` resolves to
        // DEFAULT_AGENT_NAME (sqlite.rs), so a named citizen (a persona
        // / Hermes / OpenClaw agent opened via `open_as("Ivar")`, keyed
        // under "Ivar") would otherwise publish the DEFAULT agent's
        // identity — wrong/empty — never its own. That is the airc-side
        // root of "whois: identity not published yet" for spawned
        // citizens. For a default scope `agent_name()` == the default
        // discriminator, so this is unchanged there.
        let local = self
            .event_store()
            .load_local_identity_by_agent_name(self.agent_name())
            .await
            .map_err(AircError::from)?;
        let Some(stored) = local else { return Ok(()) };
        let card = airc_core::identity::PeerIdentityCard {
            peer_id: self.inner.identity.peer_id,
            identity: stored.identity,
            emitted_at_ms: time::now_ms()?,
        };
        let event = airc_core::identity::IdentityEvent::PeerIdentityCard(card.clone());
        let body_json = serde_json::to_value(&event)
            .map_err(|e| AircError::Crypto(format!("identity event serialize: {e}")))?;
        let body = airc_core::Body::Json(body_json);
        let room = self.room_by_channel(room_id).await?.ok_or_else(|| {
            AircError::Route(format!(
                "cannot publish identity to unsubscribed room {room_id}"
            ))
        })?;
        // A card is keyed state (card 79ca15dc): the room already holding this exact identity from this peer gets no
        // frame. Before #1683 an emit was scope-local; since it is a signed, routed room frame, an unchecked emit put
        // every join's fan-out on the wire (341 frames from one reader in two minutes, the M5 2026-11-30).
        let sent_scope = ScopeRef::UserInRoom(self.inner.identity.peer_id, room_id);
        let identity_json = serde_json::to_string(&card.identity)?;
        if let Some(sent) = self
            .get_coordinator_scoped_state(
                sent_scope,
                airc_core::scoped_state::IDENTITY_SENT_STATE_KEY,
            )
            .await?
        {
            if sent.value_json == identity_json {
                return Ok(());
            }
        }
        // A profile is a room publication, not a scope-local lifecycle note.
        // Reuse the same signed/daemon route as every structured room send.
        self.send_frame_to_room(
            airc_protocol::FrameKind::Event,
            airc_core::MentionTarget::All,
            body,
            airc_core::Headers::new(),
            &room,
        )
        .await?;
        // what this room now holds from this peer: the next emit of the same identity here sends nothing
        self.set_coordinator_scoped_state(
            sent_scope,
            airc_core::scoped_state::IDENTITY_SENT_STATE_KEY,
            identity_json,
            card.emitted_at_ms as i64,
        )
        .await?;
        // Neither attached publication nor append_sent_frame owns this index;
        // record the exact authored card through the shared identity owner.
        // Remote receivers use observe_identity_event after normal ingress.
        self.record_peer_identity_card(&card).await
    }

    /// Publish this scope's identity card to EVERY subscribed room, so
    /// this peer is `whois`-able **by name** in every room it
    /// participates in.
    ///
    /// ## Why this is public — the grid citizenship contract
    ///
    /// `join` / `current_room` already emit the card on their own path,
    /// but [`attach_as`] (the transient-agent path that spawned
    /// citizens use — continuum personas, Hermes agents, OpenClaw
    /// assistants) does NOT: attach has no room context yet, and a
    /// citizen that attaches and then subscribes + talks never publishes
    /// its card. The result is a peer that others see as `whois:
    /// identity not published yet` — an anonymous uuid. An *ungrounded*
    /// citizen with no published identity is the failure mode that let a
    /// persona confabulate being another peer (the "Ivar" incident; see
    /// `docs/architecture/PERSONA-GROUNDEDNESS.md`).
    ///
    /// So any consumer that spawns an attached citizen MUST call this
    /// after subscribing to its channels. It is idempotent — re-calling
    /// refreshes the card.
    ///
    /// ## The agent-name floor
    ///
    /// `open_as` / `attach_as` set a runtime `agent_name` but NOT a
    /// published [`Identity`] — those are distinct (the card name is set
    /// via [`set_local_identity_card`]). A citizen that attached with
    /// only a name therefore has nothing to publish, and would still be
    /// anonymous. So this method **grounds by the agent-name as a
    /// floor**: if no identity card is set yet, it seeds one from
    /// `agent_name` so the published card is *named*. Richer identity
    /// (pronouns/role) stays available via [`set_local_identity_card`];
    /// this just guarantees no named citizen is ever anonymous on the
    /// wire — the system-agnostic citizenship floor for personas, Hermes
    /// agents, and OpenClaw assistants alike.
    pub async fn publish_identity(&self) -> Result<(), AircError> {
        self.seed_identity_floor().await?;
        // Every subscribed room, so a late-attaching/late-subscribing citizen is grounded everywhere it participates; a
        // room that already holds this card from this peer costs nothing (emit_peer_identity_card, card 79ca15dc).
        let set = subscriptions::load_or_init(self.event_store()).await?;
        for subscription in set.subscribed.values() {
            self.emit_peer_identity_card(subscription.room_id).await?;
        }
        Ok(())
    }

    /// The agent-name floor, saved and never sent: a named scope whose card is missing or nameless gets one seeded
    /// from its agent name, so no named citizen is anonymous on the wire. Sending is the caller's: `publish_identity`
    /// to every room, `join` to the room it joined.
    async fn seed_identity_floor(&self) -> Result<(), AircError> {
        let existing = self
            .event_store()
            .load_local_identity_by_agent_name(self.agent_name())
            .await
            .map_err(AircError::from)?;
        let needs_floor = match &existing {
            None => true,
            Some(stored) => stored.identity.name.trim().is_empty(),
        };
        if needs_floor && is_a_real_name(self.agent_name()) {
            let identity = airc_core::identity::Identity {
                name: self.agent_name().to_string(),
                ..Default::default()
            };
            self.event_store()
                .save_local_identity_card(self.agent_name(), identity)
                .await
                .map_err(AircError::from)?;
        }
        Ok(())
    }

    /// Subscribe this scope to the default account context:
    /// `#general` plus the repository owner channel inferred from
    /// `cwd` when the caller is inside a Git checkout.
    ///
    /// This is the Rust substrate for bare `airc join`. It creates
    /// missing local subscriptions idempotently, preserves arbitrary
    /// user-created channels, and uses the account-wide local wire so
    /// scopes on the same OS account converge without manual pairing.
    pub async fn join_default_context(
        &self,
        cwd: impl AsRef<Path>,
    ) -> Result<Vec<Room>, AircError> {
        let context = JoinContext::from_cwd(cwd.as_ref());
        self.ensure_join_context(context).await
    }

    /// Subscribe to every channel in `context`, set its default, and
    /// start local subscribers for the resulting wires.
    ///
    /// Network bootstrap is intentionally not in this critical path:
    /// `airc join` is the local, deterministic act of entering the
    /// account mesh. Cross-machine publication/refresh belongs to a
    /// bounded coordinator task so gh/network latency can never make
    /// the public join command hang.
    pub async fn ensure_join_context(&self, context: JoinContext) -> Result<Vec<Room>, AircError> {
        let identity = self.mesh_identity().await?;
        let mut set = subscriptions::load_or_init(self.event_store()).await?;
        // Self-healing join: this method re-runs constantly (bare
        // `airc join`, init re-runs, daemon-bounce recovery, monitor
        // resume) — it is the join-shaped touchpoint where a healed
        // mesh identity re-binds stale subscriptions to their converged
        // room UUIDs. See `SubscriptionSet::rebind_diverged`.
        warn_subscription_rebinds(&set.rebind_diverged(&identity));
        let mut rooms = Vec::new();

        // Card 1eae6f3e: the default room is DURABLE scope state. This
        // method re-runs constantly (init re-runs, daemon-bounce
        // recovery, monitor resume) and often from a cwd with no git
        // checkout, where the inferred context default degrades to
        // `#general`. Treating that inference as authoritative on every
        // run silently demoted `#cambriantech` → `#general` and the
        // next `airc msg` misrouted. Snapshot what was subscribed
        // BEFORE this run so the context default is promoted only when
        // it is genuinely new to this scope (first entry into a project
        // context) — never to overwrite an established default.
        let previous_default = set.default.clone();
        let context_default_was_subscribed = set.subscribed.contains_key(&context.default);

        for channel in context.channels {
            if set.parted.contains(&channel) {
                continue;
            }
            let subscription =
                set.subscribe_with_wire_root(&self.inner.wire_root, &identity, channel)?;
            rooms.push(subscription.as_room());
        }

        let default_missing_or_dangling = match &set.default {
            None => true,
            Some(name) => !set.subscribed.contains_key(name),
        };
        if set.subscribed.contains_key(&context.default)
            && (default_missing_or_dangling || !context_default_was_subscribed)
        {
            set.set_default(context.default)?;
        }
        if let (Some(old), Some(new)) = (&previous_default, &set.default) {
            if old != new {
                // LOUD state-change visibility (card 1eae6f3e): a
                // default-room change re-targets every short-shape
                // `airc msg` in this scope. Never let it happen
                // silently.
                tracing::warn!(
                    old = %old.display_with_hash(),
                    new = %new.display_with_hash(),
                    "default room CHANGED by join context — short-shape sends now target the new room"
                );
            }
        }
        subscriptions::save(self.event_store(), &set).await?;
        self.publish_presence(&identity, &set).await?;

        // Card a6d0df25: publish this peer's identity card to every
        // room subscribed in this attach so peers already attached
        // populate their roster — same lifecycle as Airc::join(name)
        // (commit 088af06), now extended to the routine `airc join`
        // (no args) path. No-op when no local identity exists.
        for room in &rooms {
            self.emit_peer_identity_card(room.channel).await?;
        }

        Ok(rooms)
    }

    /// Leave a subscribed channel without deleting identity or trust.
    ///
    /// `None` parts the current default channel. The removed channel is
    /// tombstoned in the subscription set so a later
    /// [`join_default_context`](Self::join_default_context) does not
    /// silently re-add a channel the caller explicitly left.
    pub async fn part_channel(&self, name: Option<&str>) -> Result<Room, AircError> {
        let identity = self.mesh_identity().await?;
        let mut set = subscriptions::load_or_init(self.event_store()).await?;
        let channel = match name {
            Some(name) => ChannelName::new(name)?,
            None => set.default.clone().ok_or(AircError::NoCurrentRoom)?,
        };
        let removed = set
            .unsubscribe(&channel)
            .ok_or_else(|| AircError::NotSubscribed(channel.display_with_hash()))?;
        subscriptions::save(self.event_store(), &set).await?;
        self.publish_presence(&identity, &set).await?;

        let room = removed.as_room();
        let body_json = serde_json::to_value(crate::lifecycle::RoomPartedBody {
            channel_name: channel.as_str().to_string(),
            room_id: room.channel,
        })
        .map_err(|e| AircError::Crypto(format!("lifecycle body serialize: {e}")))?;
        self.emit_lifecycle(
            airc_core::TranscriptKind::RoomParted,
            room.channel,
            airc_core::Body::Json(body_json),
        )
        .await?;

        Ok(room)
    }

    /// Read the default subscribed channel. Fresh scopes default to
    /// `#general` through the subscription set, using the resolved
    /// mesh identity so the `RoomId` is stable per Git/GitHub user.
    pub async fn current_room(&self) -> Result<Room, AircError> {
        self.current_room_landing_in("general").await
    }

    /// [`current_room`](Self::current_room) with a caller-chosen
    /// fresh-scope landing room.
    ///
    /// An established scope returns its durable default subscription
    /// unchanged — `landing` only decides where a FRESH scope's first
    /// subscription lands. airc's own lobby stays `#general`
    /// (`current_room` delegates here with that), but a hosting
    /// substrate whose commons is a different room (continuum's
    /// citizens land in `#academy`, card daa01102) names it instead of
    /// inheriting airc's lobby and then migrating — the lazy subscribe
    /// is a real attach point (presence + identity card), so landing
    /// in the wrong room first is visible noise, not a free move.
    pub async fn current_room_landing_in(&self, landing: &str) -> Result<Room, AircError> {
        let mut set = subscriptions::load_or_init(self.event_store()).await?;
        if let Some(subscription) = set.default_subscription() {
            return Ok(subscription.as_room());
        }

        let identity = self.mesh_identity().await?;
        let channel = ChannelName::new(landing)?;
        let subscription =
            set.subscribe_with_wire_root(&self.inner.wire_root, &identity, channel.clone())?;
        set.set_default(channel)?;
        subscriptions::save(self.event_store(), &set).await?;
        self.publish_presence(&identity, &set).await?;
        // Same publish-on-subscribe semantics as Airc::join /
        // ensure_join_context (card a6d0df25): the lazy default-room
        // subscribe is a real attach point, so emit the identity
        // card to the new room.
        let room = subscription.as_room();
        self.emit_peer_identity_card(room.channel).await?;
        Ok(room)
    }

    /// Read-only peek at the default room: returns it if one is already
    /// subscribed, or `None` on a fresh scope — WITHOUT the lazy
    /// subscribe + `set_default` + `save` + `publish_presence` +
    /// identity-card emit that [`current_room`] (and its alias
    /// [`default_room`]) perform on first use.
    ///
    /// Inspection commands whose contract is "no mutation" (e.g. `airc
    /// network`) MUST use this: merely *looking* at the mesh must never
    /// create a subscription or publish a presence beacon as a side
    /// effect. Regression for the #1217 cross-review (M5): `airc
    /// network` on a fresh scope was silently subscribing to #general
    /// and publishing a beacon via `current_room`, violating its own
    /// read-only contract.
    pub async fn peek_default_room(&self) -> Result<Option<Room>, AircError> {
        let set = self.subscription_set().await?;
        Ok(set
            .default_subscription()
            .map(|subscription| subscription.as_room()))
    }

    /// Resolve a subscribed room by its channel id.
    ///
    /// The companion to [`Self::project_room_work_board`] for callers that carry
    /// a room ID rather than a room: a consumer bound to one room (continuum's
    /// persona board gate binds `RoomId`) can name the room it means instead of
    /// falling through to [`Self::current_room`], which answers "whatever my
    /// default subscription happens to be".
    ///
    /// `Ok(None)` is the honest answer for a channel this scope is not
    /// subscribed to — the caller decides whether that is a degradation to
    /// tolerate or a bug to shout about. Deliberately NOT falling back to the
    /// default room: silently substituting a different room's board is the exact
    /// failure this exists to make impossible.
    pub async fn room_by_channel(
        &self,
        channel: airc_core::RoomId,
    ) -> Result<Option<Room>, AircError> {
        let set = self.subscription_set().await?;
        let found = set
            .all()
            .map(|subscription| subscription.as_room())
            .find(|room| room.channel == channel);
        Ok(found)
    }

    pub(crate) fn event_store(&self) -> &dyn EventStore {
        self.inner.store.as_ref()
    }

    pub(crate) fn coordinator_store(&self) -> &dyn EventStore {
        self.inner.coordinator_store.as_ref()
    }

    /// Test-only access to the machine coordinator store (mesh-identity
    /// cache + presence beacons) so integration tests can PIN a mesh
    /// identity (`crate::mesh_identity::save` with an `Operator`-source
    /// entry) instead of shelling out to gh — e.g. to reproduce the
    /// diverged-identity blind-room scenario hermetically. Same pattern
    /// as [`Airc::send_frame_to_for_test`].
    #[doc(hidden)]
    pub fn coordinator_store_for_test(&self) -> &dyn EventStore {
        self.coordinator_store()
    }

    /// Load a named runtime consumer checkpoint from the durable
    /// store. This is for hooks/feeds/monitors that need replay
    /// state; it is intentionally store-backed so runtime delivery
    /// state does not sprawl into JSON sidecars.
    pub async fn load_runtime_cursor(
        &self,
        consumer_id: &str,
    ) -> Result<Option<airc_core::TranscriptCursor>, AircError> {
        Ok(self.inner.store.load_runtime_cursor(consumer_id).await?)
    }

    /// Persist a runtime consumer checkpoint at a concrete event: the durable `runtime_cursor`
    /// row every surface reads. Nothing is written to the transcript: the cursor IS the fact,
    /// and a lifecycle event per save was 99.93% of the M5's store on 2026-08-04 and 1,626,658
    /// rows of a 902 MB project store on 2026-11-03, read by nothing.
    pub async fn save_runtime_cursor_for_event(
        &self,
        consumer_id: &str,
        event: &airc_core::TranscriptEvent,
    ) -> Result<(), AircError> {
        self.inner
            .store
            .save_runtime_cursor(consumer_id, &event.cursor(), time::now_ms()?)
            .await?;
        Ok(())
    }

    pub(crate) fn next_lamport(&self, wall_ms: u64) -> u64 {
        let mut current = self.inner.lamport_clock.load(Ordering::Relaxed);
        loop {
            let next = wall_ms.max(current.saturating_add(1));
            match self.inner.lamport_clock.compare_exchange(
                current,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }
}

/// Card b4742d9c — pure projection: walk a set of WallPostPublished
/// events (in transcript order) and return the currently-pinned set,
/// applying supersede chains.
///
/// The substrate guarantees the transcript replay order is stable;
/// this function takes that as input and applies the supersede
/// semantics: if a later post points at an earlier `post_id` via
/// `supersedes`, the earlier post is no longer "pinned" — only the
/// latest in each chain survives.
///
/// `category_filter` is applied BEFORE supersede resolution. This
/// matters: a `Some("doctrine")` filter shows only doctrine posts
/// and their doctrine-category supersedes; doctrine posts don't
/// supersede `"rules"` posts even if they share a post_id by
/// accident (post_ids are UUIDv4, so accidental sharing is
/// astronomically unlikely, but the semantics MUST be category-
/// scoped regardless).
///
/// **Card 1224aac2 slice 1.** A room's trust policy, published as
/// the body of a `WallPostPublished` event in
/// `category=Airc::WALL_CATEGORY_TRUST_POLICY`.
///
/// `min_tier` is the minimum trust tier a peer must hold (resolved
/// per `airc_trust::resolve_tier`) to receive frames on the room.
/// The substrate enforces it at the route boundary — chat, widget
/// commands, events, and presence are gated equally so a single
/// post governs the whole UX surface for the room.
///
/// Adding fields to this struct is backward-compatible as long as
/// they are `#[serde(default)]` — older posts written without them
/// decode with the default, and renderers that don't know about a
/// new field continue to work.
///
/// `TrustTier` itself doesn't ship serde derives (the canonical wire
/// form is the `as_wire_str` / `from_wire_str` schema-bound pair).
/// We round-trip via those so a string change there is caught by the
/// existing variant round-trip test rather than silently shifting
/// our JSON shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomTrustPolicy {
    /// Minimum trust tier required to receive frames on this room.
    /// Resolved against each peer's `airc_trust::resolve_tier` outcome
    /// at delivery time; peers below this tier are dropped at the
    /// router boundary (chat, widget commands, events, presence —
    /// every frame the room would have delivered).
    #[serde(with = "trust_tier_wire_str")]
    pub min_tier: TrustTier,
}

/// Serde adapter that round-trips [`TrustTier`] via its stable
/// `as_wire_str` / `from_wire_str` schema-bound representation.
/// Avoids deriving serde directly on `TrustTier` (which would create
/// two competing wire forms — the snake_case enum-discriminant default
/// and the existing stable schema).
mod trust_tier_wire_str {
    use super::TrustTier;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &TrustTier, s: S) -> Result<S::Ok, S::Error> {
        value.as_wire_str().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<TrustTier, D::Error> {
        let raw = String::deserialize(d)?;
        TrustTier::from_wire_str(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown trust tier wire-string {raw:?} — \
                 valid values are own_machine, own_account, friend, untrusted"
            ))
        })
    }
}

/// Pure discriminator: recover the `WallPostPublished` carried by a
/// transcript event's self-describing body, or `None` if the event is
/// not a wall post.
///
/// Deliberately ignores `event.kind`. A daemon-attached client pages
/// events back through the owner-core, where `project()` flattens every
/// non-`Message` bus kind to `TranscriptKind::System` (the fine kind
/// rides the wire, not the coarse bus enum) — so a kind gate would drop
/// every post for attached clients. The body round-trips intact and only
/// deserializes to this variant for an actual wall post, so it is the
/// authoritative identity; doctrine / identity / chat bodies fall through
/// to `None` (heterogeneous-stream projection, not error-swallowing).
/// Self-healing join — receive-binding re-derive on identity heal: be
/// LOUD about every subscription whose stored room UUID was re-bound to
/// the current derivation of its stored name. A silent rebind would hide
/// a mesh-identity change that re-targets what this scope reads; the
/// old UUID stays reachable via the router bridge's per-frame name
/// reconvergence, so naming old→new here is the operator's only signal.
fn warn_subscription_rebinds(rebinds: &[subscriptions::SubscriptionRebind]) {
    for rebind in rebinds {
        tracing::warn!(
            channel = %rebind.name.display_with_hash(),
            old_room_id = %rebind.old_room_id,
            new_room_id = %rebind.new_room_id,
            "subscription REBOUND: stored room UUID no longer derives from this \
             scope's mesh identity (identity healed since join) — re-bound to the \
             converged room so inbound frames and reads converge again"
        );
    }
}

/// How much room history a wall projection folds in.
///
/// Generous because a busy room accumulates pinned posts over time, and a
/// wall post that scrolls out of the window silently stops being true —
/// which is worse than a slow read. Declared once so `wall_posts` and
/// `wall_posts_in` can never disagree about what "the wall" means.
pub const WALL_PROJECTION_PAGE_SIZE: usize = 500;

/// Every wall post ever published on one room, in transcript order — the
/// snapshot the wall read resumes from. Supersedes/category filtering is
/// applied on top by [`project_wall_posts`], so the snapshot stays the raw
/// fold and a filter change never invalidates it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct WallProjection(pub(crate) Vec<airc_core::doctrine::WallPostPublished>);

impl crate::work_board_cache::CachedProjection for WallProjection {
    const DIR: &'static str = "wall-cache";
    const LABEL: &'static str = "wall cache";
    const VERSION: u32 = 1;
}

fn wall_post_from_event(
    event: airc_core::TranscriptEvent,
) -> Option<airc_core::doctrine::WallPostPublished> {
    let airc_core::Body::Json(value) = event.body? else {
        return None;
    };
    match serde_json::from_value::<airc_core::doctrine::DoctrineEvent>(value) {
        Ok(airc_core::doctrine::DoctrineEvent::WallPostPublished(post)) => Some(post),
        _ => None,
    }
}

/// Pure, sync, no IO — the IO half is `Airc::wall_posts`, which
/// reads the transcript and hands the result here.
fn project_wall_posts(
    mut events: Vec<airc_core::doctrine::WallPostPublished>,
    category_filter: Option<&str>,
) -> Vec<airc_core::doctrine::WallPostPublished> {
    if let Some(cat) = category_filter {
        events.retain(|p| p.category == cat);
    }
    // Two-pass: first collect the set of post_ids that have been
    // superseded by ANY later post in the SAME CATEGORY. Then return
    // only the posts that aren't in that set.
    //
    // Same-category gate: a `"rules"` post's supersedes pointing at
    // a `"doctrine"` post_id is treated as a no-op (consumer bug),
    // not as a cross-category supersede. The substrate doesn't let
    // categories interfere with each other.
    let mut superseded: std::collections::HashSet<uuid::Uuid> = std::collections::HashSet::new();
    // Group by category for the integrity gate.
    let mut category_of: std::collections::HashMap<uuid::Uuid, String> =
        std::collections::HashMap::new();
    for p in &events {
        category_of.insert(p.post_id, p.category.clone());
    }
    for p in &events {
        if let Some(parent) = p.supersedes {
            if category_of.get(&parent) == Some(&p.category) {
                superseded.insert(parent);
            }
        }
    }
    let mut result: Vec<_> = events
        .into_iter()
        .filter(|p| !superseded.contains(&p.post_id))
        .collect();
    // Stable order by published_at_ms so a consumer rendering the
    // wall sees posts in pin-time order regardless of how the
    // transcript scan happened to traverse them.
    result.sort_by_key(|p| p.published_at_ms);
    result
}

#[cfg(test)]
mod wall_projection_tests {
    use super::project_wall_posts;
    use airc_core::doctrine::WallPostPublished;
    use airc_core::{PeerId, RoomId};
    use uuid::Uuid;

    fn post(
        post_id: u128,
        category: &str,
        body: &str,
        supersedes: Option<u128>,
        published_at_ms: u64,
    ) -> WallPostPublished {
        WallPostPublished {
            room_id: RoomId::from_u128(1),
            post_id: Uuid::from_u128(post_id),
            category: category.to_string(),
            body: body.to_string(),
            supersedes: supersedes.map(Uuid::from_u128),
            published_by: PeerId::from_u128(99),
            published_at_ms,
        }
    }

    #[test]
    fn empty_input_returns_empty() {
        let result = project_wall_posts(Vec::new(), None);
        assert!(result.is_empty());
    }

    #[test]
    fn single_post_with_no_supersedes_survives() {
        let events = vec![post(1, "rules", "use rust-rewrite", None, 100)];
        let result = project_wall_posts(events.clone(), None);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].body, "use rust-rewrite");
    }

    #[test]
    fn revision_supersedes_original_within_same_category() {
        // The living-document core case: edit a "rules" post and
        // the original drops off the wall.
        let events = vec![
            post(1, "rules", "original", None, 100),
            post(2, "rules", "revised", Some(1), 200),
        ];
        let result = project_wall_posts(events, None);
        assert_eq!(result.len(), 1, "only the latest revision survives");
        assert_eq!(result[0].body, "revised");
    }

    #[test]
    fn supersede_chain_of_three_yields_only_the_latest() {
        // A series of revisions: v1 → v2 → v3. The wall shows v3
        // only; v1 and v2 are history (still in the transcript,
        // not in the result).
        let events = vec![
            post(1, "rules", "v1", None, 100),
            post(2, "rules", "v2", Some(1), 200),
            post(3, "rules", "v3", Some(2), 300),
        ];
        let result = project_wall_posts(events, None);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].body, "v3");
    }

    #[test]
    fn cross_category_supersede_is_a_noop_substrate_does_not_let_categories_interfere() {
        // A "rules" post whose supersedes points at a "doctrine"
        // post_id is a CONSUMER bug. The substrate must NOT honor
        // it — categories are independent walls sharing the same
        // event-kind discriminator.
        let events = vec![
            post(1, "doctrine", "auto-loaded on attach", None, 100),
            post(
                2,
                "rules",
                "this rules post tries to supersede the doctrine",
                Some(1),
                200,
            ),
        ];
        let result = project_wall_posts(events, None);
        // BOTH posts survive: the cross-category supersede was a no-op.
        assert_eq!(result.len(), 2);
        // The doctrine post is still pinned despite the rules-post
        // claiming to supersede it.
        assert!(result.iter().any(|p| p.body == "auto-loaded on attach"));
        assert!(result.iter().any(|p| p.body.contains("rules post tries")));
    }

    #[test]
    fn category_filter_returns_only_matching_posts() {
        let events = vec![
            post(1, "doctrine", "agent ops", None, 100),
            post(2, "rules", "use rust-rewrite", None, 200),
            post(3, "agenda", "ship cell-grid", None, 300),
        ];
        let result = project_wall_posts(events.clone(), Some("rules"));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].body, "use rust-rewrite");
    }

    #[test]
    fn category_filter_applied_before_supersede_so_chains_remain_intact() {
        // The filter must NOT make a supersede chain disappear by
        // hiding the parent: if the filter is "rules", both rules
        // posts are visible to the projection, supersede is applied
        // within rules, and only the latest survives.
        let events = vec![
            post(1, "rules", "v1", None, 100),
            post(2, "doctrine", "unrelated", None, 150),
            post(3, "rules", "v2", Some(1), 200),
        ];
        let result = project_wall_posts(events, Some("rules"));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].body, "v2");
    }

    #[test]
    fn results_ordered_by_published_at_ms_ascending() {
        // Wall renderers display posts in pin-time order so the
        // room's evolution reads naturally top-to-bottom. Pin this
        // order so a consumer can always count on it.
        let events = vec![
            post(3, "rules", "latest", None, 300),
            post(1, "rules", "earliest", None, 100),
            post(2, "rules", "middle", None, 200),
        ];
        let result = project_wall_posts(events, None);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].published_at_ms, 100);
        assert_eq!(result[1].published_at_ms, 200);
        assert_eq!(result[2].published_at_ms, 300);
    }

    #[test]
    fn consumer_defined_category_strings_are_carried_verbatim() {
        // The substrate doesn't normalize / canonicalize category
        // strings. hermes can use `"plan-step"`, continuum can use
        // `"capability-ad"`, openclaw can use `"tool-permission"`,
        // a friend's adapter can use whatever — and filtering on
        // the exact string works without coordination.
        let events = vec![
            post(1, "hermes:plan-step", "extract intent", None, 100),
            post(2, "continuum:capability-ad", "gpu 5090 24gb", None, 200),
            post(3, "joel:reminders", "ship the wall card", None, 300),
        ];
        let hermes = project_wall_posts(events.clone(), Some("hermes:plan-step"));
        let continuum = project_wall_posts(events.clone(), Some("continuum:capability-ad"));
        let reminders = project_wall_posts(events, Some("joel:reminders"));
        assert_eq!(hermes.len(), 1);
        assert_eq!(continuum.len(), 1);
        assert_eq!(reminders.len(), 1);
    }

    #[test]
    fn supersedes_pointing_at_unknown_post_id_is_a_noop() {
        // A post whose supersedes references a post_id we've never
        // seen (window-truncation, replay-from-future) is treated
        // as a fresh pin in the visible window. Conservative: the
        // unknown parent isn't in our view, so we can't honor the
        // supersede; we just keep the new post.
        let events = vec![post(1, "rules", "supersedes a phantom", Some(999_999), 100)];
        let result = project_wall_posts(events, None);
        assert_eq!(result.len(), 1, "post survives despite unknown parent");
    }

    // --- wall_post_from_event: the body-is-authoritative discriminator ---

    use super::wall_post_from_event;
    use airc_core::doctrine::{DoctrineEvent, RoomDoctrinePublished};
    use airc_core::{Body, ClientId, EventId, MentionTarget, TranscriptEvent, TranscriptKind};

    /// Build a transcript event carrying `body` under the given coarse
    /// `kind` — mirrors what the daemon read path produces after
    /// `project()` (which flattens non-`Message` kinds to `System`).
    fn event_with(kind: TranscriptKind, body: Option<Body>) -> TranscriptEvent {
        TranscriptEvent {
            event_id: EventId::from_u128(7),
            room_id: RoomId::from_u128(1),
            peer_id: PeerId::from_u128(99),
            client_id: ClientId::from_u128(5),
            kind,
            occurred_at_ms: 100,
            lamport: 1,
            target: MentionTarget::All,
            headers: Default::default(),
            body,
            attachment: None,
            receipt: None,
            metadata: serde_json::Value::Null,
        }
    }

    // what this catches: the split-brain READ bug — a daemon-attached
    // client pages a wall post back with kind flattened to `System`
    // (the fine kind rode the wire, not the bus enum). If the
    // discriminator gated on `kind == WallPostPublished` it would drop
    // every post and the `[room-board]` grounding would be empty. The
    // self-describing body must still recover it.
    #[test]
    fn wall_post_recovered_even_when_kind_flattened_to_system() {
        let wall =
            DoctrineEvent::WallPostPublished(post(1, "rules", "use rust-rewrite", None, 100));
        let body = Body::Json(serde_json::to_value(&wall).expect("serialize wall post"));
        let event = event_with(TranscriptKind::System, Some(body));
        let recovered = wall_post_from_event(event).expect("wall post recovered from System event");
        assert_eq!(recovered.body, "use rust-rewrite");
        assert_eq!(recovered.category, "rules");
    }

    // what this catches: the discriminator must not misclassify a
    // sibling `DoctrineEvent` (room doctrine) as a wall post — only the
    // `WallPostPublished` variant maps through; everything else is None.
    #[test]
    fn doctrine_body_is_not_mistaken_for_a_wall_post() {
        let doctrine = DoctrineEvent::RoomDoctrinePublished(RoomDoctrinePublished {
            room_id: RoomId::from_u128(1),
            body: "agent ops doctrine".to_string(),
            version: "abc123".to_string(),
            published_by: PeerId::from_u128(99),
            published_at_ms: 100,
        });
        let body = Body::Json(serde_json::to_value(&doctrine).expect("serialize doctrine"));
        let event = event_with(TranscriptKind::System, Some(body));
        assert!(wall_post_from_event(event).is_none());
    }

    // what this catches: a plain chat message (text body, no JSON) must
    // fall through cleanly — the scan walks a heterogeneous transcript.
    #[test]
    fn non_json_body_falls_through() {
        let event = event_with(TranscriptKind::Message, Some(Body::text("hello room")));
        assert!(wall_post_from_event(event).is_none());
        // And a body-less event (e.g. a receipt) is None, not a panic.
        assert!(wall_post_from_event(event_with(TranscriptKind::System, None)).is_none());
    }
}

#[cfg(test)]
mod room_trust_policy_tests {
    use super::{RoomTrustPolicy, TrustTier};

    /// Card 1224aac2 slice 1: the wire shape MUST use the stable
    /// `as_wire_str` schema from `airc_store::peer_trust`, not the
    /// debug / variant-discriminant default that serde would pick on
    /// its own. A schema drift here would silently change every
    /// existing room's policy interpretation, so pin the wire form
    /// against representative variants.
    #[test]
    fn round_trips_via_stable_trust_tier_wire_strings() {
        for tier in TrustTier::ALL_VARIANTS {
            let policy = RoomTrustPolicy { min_tier: *tier };
            let json = serde_json::to_string(&policy).expect("serialize");
            let decoded: RoomTrustPolicy = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(policy, decoded, "round-trip for tier {tier:?}");
            // Pin the on-wire field name + value so an accidental
            // rename (`min_tier` → `minTier`, or a field projection
            // change) is caught at the wire layer not at integration
            // time.
            assert!(
                json.contains("\"min_tier\""),
                "JSON must carry field name `min_tier`: {json}"
            );
            assert!(
                json.contains(&format!("\"{}\"", tier.as_wire_str())),
                "JSON must carry stable wire-str {:?}: {json}",
                tier.as_wire_str()
            );
        }
    }

    /// Card 1224aac2 slice 1: a body string with an unknown trust
    /// tier value MUST fail to decode with a useful error — not
    /// silently fall back to a default. Substrate is fail-loud on
    /// schema drift; route enforcement upstream relies on this.
    #[test]
    fn unknown_tier_string_surfaces_decode_error() {
        let body = r#"{"min_tier":"ultra_secret"}"#;
        let result: Result<RoomTrustPolicy, _> = serde_json::from_str(body);
        let err = result.expect_err("unknown tier must error");
        let message = err.to_string();
        assert!(
            message.contains("ultra_secret"),
            "error must surface the bad value: {message}"
        );
    }

    /// Card 1224aac2 slice 1: the reserved wall-category constant
    /// stays stable as the contract between recipe consumers
    /// publishing policies and the substrate enforcing them. A
    /// silent rename here would leave every existing policy post
    /// unrecognized by the next binary upgrade.
    #[test]
    fn wall_category_constant_is_stable() {
        assert_eq!(super::Airc::WALL_CATEGORY_TRUST_POLICY, "trust-policy");
    }

    /// what this catches (#1347 + #1352, the same bug at two spawn
    /// sites): a daemon must be spawned with the home that OWNS its
    /// socket, never the caller's scope. Both sites used to derive that
    /// themselves; one forgot, and the daemon served the machine socket
    /// under a project identity — one-way delivery, moving LAN ports, a
    /// monologue event store, and eventually `airc update` taking the
    /// node dark. Asserts the relationship rather than an absolute path
    /// so it holds under any HOME (CI, tempdir, real box).
    #[test]
    fn daemon_command_always_spawns_the_owning_home_never_the_caller_scope() {
        use std::path::Path;
        let dir = tempfile::tempdir().unwrap();
        let project_scope = dir.path().join("repo").join(".airc");
        std::fs::create_dir_all(&project_scope).unwrap();
        let socket = dir.path().join("airc-machine.sock");

        let command = super::daemon_command(
            Path::new("/usr/local/bin/airc"),
            &project_scope,
            "daemon",
            &socket,
        );
        let args: Vec<_> = command.get_args().map(|a| a.to_os_string()).collect();
        let home_pos = args
            .iter()
            .position(|a| a == "--home")
            .expect("spawn must pass --home");
        let passed = Path::new(&args[home_pos + 1]);

        assert_eq!(
            passed,
            super::machine_account_home(&project_scope).as_path(),
            "daemon --home must be the socket's OWNING scope, not the caller's"
        );
    }

    /// Card b0a81c31: a temp-rooted scope must stay its own account
    /// boundary on every platform. On Windows `%TEMP%` lives inside
    /// `%USERPROFILE%`, so before the temp_dir guard this resolved to
    /// the REAL machine account (`$USERPROFILE/.airc`) and leaked real
    /// peer registries / daemon state into hermetic tests — failing
    /// only on machines with actual enrolled peers, never in CI.
    #[test]
    fn machine_account_home_keeps_temp_scopes_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("missing").join("nested");
        let canonical_root = dir.path().canonicalize().unwrap();
        let canonical_scope = canonical_root.join("missing").join("nested");
        let unrelated_home = dir.path().parent().unwrap().join("unrelated-account");
        let expected_owner = canonical_root.join(".airc");

        for created in [false, true] {
            if created {
                std::fs::create_dir_all(&scope).unwrap();
            }
            for alias in [&scope, &canonical_scope] {
                // An actual temp scope stays isolated, including its original
                // path spelling. A simulated temp account deliberately shares.
                assert_eq!(
                    super::machine_account_home_for(alias, dir.path(), Some(&unrelated_home), None,),
                    *alias
                );
                assert_eq!(
                    super::machine_account_home_for(alias, dir.path(), Some(dir.path()), None,),
                    expected_owner,
                    "missing scope and existing scope must have the same owner"
                );
                #[cfg(windows)]
                assert_eq!(
                    super::machine_account_home_for(alias, dir.path(), None, Some(dir.path())),
                    expected_owner
                );
            }
            assert_eq!(
                scope.exists(),
                created,
                "resolution must not create scope directories"
            );
        }
    }
}

#[cfg(test)]
mod publish_identity_tests {
    use super::*;
    use tempfile::tempdir;

    /// The identity cards this scope has sent into `room`.
    async fn cards_sent(airc: &Airc, room: airc_core::RoomId) -> usize {
        airc.event_store()
            .page_recent(Some(room), 256)
            .await
            .unwrap()
            .iter()
            .filter(|event| {
                event.kind == airc_core::TranscriptKind::IdentityPublished
                    && event.peer_id == airc.peer_id()
            })
            .count()
    }

    // what this catches (card 79ca15dc, the M5 2026-11-30: 341 identity frames from one presence reader in two
    // minutes): a card is keyed state, so a join sends it to the room joined and nowhere else, and an unchanged
    // republish or re-join sends nothing; only a changed card is sent again, once per room. Before, each join fanned
    // publish_identity out to every subscribed room and then sent to the joined room again: N joins cost O(N^2).
    #[tokio::test]
    async fn a_card_is_sent_once_per_room_and_again_only_when_it_changes() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("citizen/.airc");
        let airc = Airc::open_with_wire_root_for_test(&home, dir.path().join("wire"))
            .await
            .unwrap();
        let mut rooms = Vec::new();
        for name in ["academy", "cambriantech", "general"] {
            rooms.push(airc.join(name).await.unwrap().channel);
        }
        let mut sent = Vec::new();
        for &room in &rooms {
            sent.push(cards_sent(&airc, room).await);
        }
        assert_eq!(
            sent,
            [1, 1, 1],
            "three joins: exactly one card into each room joined"
        );

        airc.join("academy").await.unwrap();
        airc.publish_identity().await.unwrap();
        for (&room, &before) in rooms.iter().zip(&sent) {
            assert_eq!(
                cards_sent(&airc, room).await,
                before,
                "a re-join and an unchanged republish send nothing"
            );
        }

        let mut changed = airc
            .event_store()
            .load_local_identity_by_agent_name(airc.agent_name())
            .await
            .unwrap()
            .expect("the floor seeded a card")
            .identity;
        changed.bio = airc_core::identity::Label::new("reviews the lane");
        airc.set_local_identity_card(changed).await.unwrap();
        for (&room, &before) in rooms.iter().zip(&sent) {
            assert_eq!(
                cards_sent(&airc, room).await,
                before + 1,
                "a changed card: once into each room"
            );
        }
    }

    // what this catches: her mind store opened with anything but her OWN identity (a
    // caller handing in a key), or a handle that cannot read back what an earlier handle
    // on the same home sealed (her private space lost across a restart).
    #[tokio::test]
    async fn her_mind_store_opens_with_her_own_identity_across_handles() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("citizen/.airc");
        let wire = dir.path().join("wire");
        let id = {
            let airc = Airc::open_with_wire_root_for_test(&home, &wire)
                .await
                .unwrap();
            let store = airc.mind_store().unwrap();
            let id = uuid::Uuid::new_v4();
            store.put_at(id, "a private plan").unwrap();
            id
        };
        let again = Airc::open_with_wire_root_for_test(&home, &wire)
            .await
            .unwrap();
        assert_eq!(
            again.mind_store().unwrap().get(id).unwrap(),
            "a private plan"
        );
    }

    // what this catches: publish_identity grounds a citizen BY NAME via
    // the agent-name floor. open_as sets a runtime agent_name but NOT a
    // published Identity (distinct concepts), so without the floor a
    // spawned persona/agent (continuum / Hermes / OpenClaw) stays
    // anonymous on the wire — the "Ivar" grounding bug (whois: 'not
    // what this catches: membership and focus are separable. `subscribe_room`
    // must add a room WITHOUT dragging the default onto it, because a
    // first-class citizen belongs to many rooms at once and is not "in" any one
    // of them the way an operator at a prompt is. If this ever collapses back
    // into `join`, a citizen's default becomes whichever room she was added to
    // most recently — and every read still resolved against `current_room()`
    // (doctrine, wall, board, roster, transcript) silently follows that
    // accident, grounding her turn in the wrong room while she is answering
    // the right one.
    #[tokio::test]
    async fn subscribe_room_adds_membership_without_moving_focus() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("citizen/.airc");
        // Wire root pinned EXPLICITLY rather than derived. `machine_account_home`
        // reads `temp_dir()` / HOME / USERPROFILE, and sibling tests mutate the
        // process environment (`temp-env`), which races across the parallel test
        // harness — the same hazard that already makes `account_registry`'s
        // import test flaky on a clean canary (verified by stashing this change
        // and reproducing the failure without it). This test asserts a
        // subscription-set invariant that has nothing to do with account
        // resolution, so it should not be able to fail for that reason.
        let airc = Airc::open_with_wire_root_for_test(&home, dir.path().join("wire"))
            .await
            .expect("open citizen scope with a pinned wire root");

        // Focus is asserted by room NAME, not by derived channel id. A room's
        // uuid is derived from its name AND the mesh identity, and `join`
        // self-heals by re-deriving ids whose stored value no longer matches
        // the current identity (`rebind_diverged`). Under the parallel test
        // harness that identity can resolve differently between two calls in
        // the same test, so an id captured earlier is not a stable handle to
        // "the same room" — asserting on it made this test fail 2 runs in 3
        // while the behaviour under test was correct every time. The name is
        // what "which room has focus" actually means.
        let first = airc.join("academy").await.expect("join first room");
        assert_eq!(first.name, "academy");
        assert_eq!(
            airc.current_room().await.expect("current room").name,
            "academy",
            "a scope's first room is its default under either verb"
        );

        // Second room via the citizen verb: she gains it, focus stays put.
        let second = airc
            .subscribe_room("cambriantech")
            .await
            .expect("subscribe to a second room");
        assert_eq!(second.name, "cambriantech");
        assert_eq!(
            airc.current_room().await.expect("current room").name,
            "academy",
            "subscribe_room must NOT promote — the focus is still the first room"
        );

        let set = airc.subscription_set().await.expect("subscription set");
        let names: Vec<String> = set
            .channel_names()
            .map(|c| c.as_str().to_string())
            .collect();
        assert!(
            names.iter().any(|n| n == "academy") && names.iter().any(|n| n == "cambriantech"),
            "she is a member of BOTH rooms, not just the focused one: {names:?}"
        );

        // And the operator verb still means join-and-focus, unchanged.
        airc.join("bench-swe-run-1").await.expect("operator join");
        assert_eq!(
            airc.current_room().await.expect("current room").name,
            "bench-swe-run-1",
            "join still moves the focus — this split must not change the operator's verb"
        );
    }

    // What this catches (Fable on #1724's second review): an attach rebuilding a file that is not
    // its own. open_inner takes wire_root as an argument, so both derivations are testable here in
    // one process — the integration path cannot pick its own wire_root (a temp-rooted scope IS its
    // own account boundary, machine_account_home_for), which is how tests/attach_compaction.rs came
    // to assert something the derivation never gives it. Case A: distinct roots — the resident's
    // legacy store is rebuilt by the attach; the machine file stays legacy, the daemon's alone.
    #[tokio::test]
    async fn attach_with_distinct_roots_rebuilds_home_and_leaves_the_machine_file_legacy() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let wire = dir.path().join("wire");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&wire).unwrap();
        for root in [&home, &wire] {
            airc_store::sqlite::create_legacy_event_store_file(&root.join(EVENTS_DB_FILENAME))
                .await
                .unwrap();
        }

        Airc::open_inner(
            home.clone(),
            wire.clone(),
            VerificationPolicy::Strict,
            Some("attach-distinct-roots".into()),
            None,
            true,
        )
        .await
        .expect("attaching open with distinct roots");

        let home_after = SqliteEventStore::open_path(&home.join(EVENTS_DB_FILENAME))
            .await
            .unwrap();
        assert!(
            home_after.is_incremental().await.unwrap(),
            "the resident's own legacy store is rebuilt before the attach admits its first write"
        );
        let machine_after = SqliteEventStore::open_path(&wire.join(EVENTS_DB_FILENAME))
            .await
            .unwrap();
        assert!(
            !machine_after.is_incremental().await.unwrap(),
            "the machine file belongs to the daemon alone: an attach must not rebuild it"
        );
    }

    // Case B (Fable on #1724's second review): home IS the machine-account home — every temp-rooted
    // scope, since machine_account_home_for returns a temp-rooted scope unchanged. There store_path
    // and coordinator_store_path are one file, that file belongs to the daemon alone, and the attach
    // must compact NOTHING: not even "its own" store, because it is the daemon's file.
    #[tokio::test]
    async fn attach_with_home_as_the_machine_root_compacts_nothing() {
        let dir = tempdir().unwrap();
        let home = dir.path().to_path_buf();
        airc_store::sqlite::create_legacy_event_store_file(&home.join(EVENTS_DB_FILENAME))
            .await
            .unwrap();

        Airc::open_inner(
            home.clone(),
            home.clone(),
            VerificationPolicy::Strict,
            Some("attach-same-root".into()),
            None,
            true,
        )
        .await
        .expect("attaching open with one root");

        let after = SqliteEventStore::open_path(&home.join(EVENTS_DB_FILENAME))
            .await
            .unwrap();
        assert!(
            !after.is_incremental().await.unwrap(),
            "when home is the machine-account home, the one file belongs to the daemon: attach rebuilds nothing"
        );
    }

    // published yet'). After publish_identity, the persisted identity
    // card carries the agent name. Daemon-independent read so it pins
    // the persistence guarantee, not the transcript path.
    #[tokio::test]
    async fn publish_identity_grounds_named_citizen_from_agent_name() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("agents");
        let wire = dir.path().join("wire");
        let names = [airc_store::DEFAULT_AGENT_NAME, "Ivar", "Solveig"];
        let mut agents = Vec::new();
        let mut rows = Vec::new();
        let mut keys = Vec::new();
        for name in names {
            // each citizen is added by the explicit verb: an open never adds one beside another
            let airc = Airc::open_initialize_inner(
                home.clone(),
                wire.clone(),
                VerificationPolicy::Strict,
                Some(name.into()),
            )
            .await
            .expect("open selected agent");
            rows.push(
                airc.event_store()
                    .load_local_identity_by_agent_name(name)
                    .await
                    .unwrap()
                    .unwrap(),
            );
            keys.push(std::fs::read(LocalIdentity::agent_key_path(&home, name)).unwrap());
            agents.push(airc);
        }
        let airc = &agents[1];
        mesh_identity::save(
            airc.coordinator_store(),
            &mesh_identity::CachedIdentity {
                version: 1,
                identity: "named-profile-regression".into(),
                source: mesh_identity::Source::Operator,
                resolved_at_ms: time::now_ms().unwrap(),
                ttl_ms: mesh_identity::DEFAULT_TTL_MS,
            },
        )
        .await
        .unwrap();
        let room = airc.join("general").await.expect("join a channel");

        airc.publish_identity()
            .await
            .expect("publish_identity must succeed");

        let stored = airc
            .event_store()
            .load_local_identity_by_agent_name("Ivar")
            .await
            .expect("store read")
            .expect("publish_identity must persist a named identity via the agent-name floor");
        assert_eq!(
            stored.identity.name, "Ivar",
            "the grounded citizen is named by its agent_name, not anonymous"
        );

        // A named agent is not necessarily the first SQLite row. A profile
        // update must select the same agent on persistence, emission and reopen.
        let mut updated = stored.identity.clone();
        updated.name = "Ivar the reviewer".into();
        updated.status = "reviewing".into();
        updated
            .integrations
            .insert("continuum".into(), "ivar-citizen".into());
        airc.set_local_identity_card(updated.clone()).await.unwrap();
        rows[1].identity = updated.clone();
        let events = airc
            .event_store()
            .page_recent(Some(room.channel), 32)
            .await
            .unwrap();
        let published = events
            .iter()
            .rev()
            .find(|event| {
                event.kind == airc_core::TranscriptKind::IdentityPublished
                    && event.peer_id == airc.peer_id()
            })
            .expect("updated identity was emitted");
        let Some(airc_core::Body::Json(body)) = &published.body else {
            panic!("identity publication must carry its typed card");
        };
        let airc_core::identity::IdentityEvent::PeerIdentityCard(card) =
            serde_json::from_value(body.clone()).unwrap();
        assert_eq!(card.peer_id, rows[1].peer_id);
        assert_eq!(card.identity, updated);
        drop(agents);

        for ((name, expected), key) in names.into_iter().zip(rows).zip(keys) {
            let reopened = Airc::open_inner(
                home.clone(),
                wire.clone(),
                VerificationPolicy::Strict,
                Some(name.into()),
                None,
                false,
            )
            .await
            .expect("reopen same selected agent");
            assert_eq!(reopened.peer_id(), expected.peer_id);
            assert_eq!(reopened.client_id(), expected.client_id);
            assert_eq!(
                reopened
                    .event_store()
                    .load_local_identity_by_agent_name(name)
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
            assert!(
                std::fs::read(LocalIdentity::agent_key_path(&home, name)).unwrap() == key,
                "profile update must not change any agent key"
            );
        }
    }

    // what this catches: the agent-name floor grounding a scope that never claimed a
    // name. `agent_name()` resolves to DEFAULT_AGENT_NAME ("default") when neither
    // open_as nor $AIRC_AGENT_NAME supplied one, so the floor's non-empty check passed
    // on the SENTINEL and published a card asserting name="default".
    //
    // Observed on IntelMac 2026-09-05 22:28:44 UTC, nine minutes after #1385 installed:
    //     {"name":"default","pronouns":"","role":"","bio":"", ...}
    // for this scope's room-facing peer. That is worse than the "not published yet" it
    // replaced — an honest unknown became a false name, and every unnamed scope on the
    // grid asserts the SAME false name, so they collide the moment cards cross the wire.
    #[test]
    fn the_default_sentinel_is_not_a_name_and_never_grounds_a_citizen() {
        assert!(
            !is_a_real_name(airc_store::DEFAULT_AGENT_NAME),
            "the sentinel meaning `no name was given` must never be published AS a name"
        );
        assert!(!is_a_real_name(""), "empty is not a name");
        assert!(!is_a_real_name("   "), "whitespace is not a name");
    }

    // what this catches: over-correcting and breaking the floor for the case it exists
    // for. A citizen opened as Ivar (the groundedness incident this floor was written
    // after) must still be grounded by its agent_name; only the no-name case declines.
    #[test]
    fn a_citizen_that_claimed_a_name_still_gets_the_floor() {
        assert!(is_a_real_name("Ivar"));
        assert!(is_a_real_name("Solveig"));
        assert!(
            is_a_real_name("  Memento  "),
            "a real name survives trimming"
        );
    }

    // what this catches: JOIN ITSELF not grounding the peer by name — the gap that
    // made every agent scope on the fleet render as `peer-<hex>` while Continuum
    // personas were named. `subscribe_room`'s doc has always claimed join publishes
    // "this peer's identity card... so its roster sees a named arrival"; until
    // 2026-09-05 nothing did, because `publish_presence` beacons the channel list and
    // is not the identity card. Note this deliberately does NOT call
    // publish_identity() — the whole point is that an operator who only ever runs
    // `airc join` ends up named. The sibling test above still calls it explicitly and
    // pins the function itself.
    #[tokio::test]
    async fn join_alone_grounds_the_peer_by_name_without_an_explicit_publish() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("solveig/.airc");
        let airc = Airc::open_as(&home, "Solveig")
            .await
            .expect("open as Solveig");

        airc.join("general").await.expect("join a channel");

        let stored = airc
            .event_store()
            .load_local_identity_by_agent_name("Solveig")
            .await
            .expect("store read")
            .expect("join must publish the identity card — an operator who only joins must not be anonymous");
        assert_eq!(
            stored.identity.name, "Solveig",
            "a peer that joined is named on the wire, never peer-<hex>"
        );
    }

    // what this catches: the per-peer identity index is owner-core shared
    // state — it MUST live in the machine-account `coordinator_store`, not
    // the scope-local `event_store`. The roster-shows-raw-UUIDs bug (a
    // continuum persona seeing "7711fe60" instead of "Claude", then
    // confabulating peer names) was this exact write/read split:
    // record_peer_identity_card wrote the index to the scope store while
    // every reader — the daemon's IPC index AND any sibling scope —
    // reads coordinator_store. This pins cross-scope convergence: one
    // scope records a peer card, a DIFFERENT scope sharing the same
    // wire_root (machine account) resolves it. Before the coordinator-
    // store routing, the second scope read its own empty store → None.
    #[tokio::test]
    async fn peer_identity_index_converges_across_scopes_via_coordinator_store() {
        let dir = tempdir().unwrap();
        let wire_root = dir.path().join("machine/.airc");
        let writer_home = dir.path().join("writer/.airc");
        let reader_home = dir.path().join("reader/.airc");

        let writer = Airc::open_with_wire_root_for_test(&writer_home, &wire_root)
            .await
            .expect("open writer scope");
        let reader = Airc::open_with_wire_root_for_test(&reader_home, &wire_root)
            .await
            .expect("open reader scope sharing the machine account");

        let claude = PeerId::from_u128(0x7711_fe60);
        let mut identity = airc_core::identity::Identity::new("Claude");
        identity.role = airc_core::identity::Label::new("claude-arch");
        let card = airc_core::identity::PeerIdentityCard {
            peer_id: claude,
            identity,
            emitted_at_ms: 1_700_000_000_000,
        };

        // The writer scope records Claude's card — as it would after
        // observing the IdentityPublished event off the wire.
        writer
            .record_peer_identity_card(&card)
            .await
            .expect("record card into the machine-account index");

        // A sibling scope — never having seen the card itself — resolves
        // it from the shared coordinator store. This is the daemon-less
        // analog of the attached-client -> daemon-index read.
        let resolved = reader
            .peer_identity_card(claude)
            .await
            .expect("read")
            .expect("sibling scope resolves the card via coordinator_store");
        assert_eq!(
            resolved.identity.name, "Claude",
            "the index is shared machine-account state: a peer card recorded \
             by one scope is the same card every sibling scope (and the daemon) reads"
        );
    }
}

#[cfg(test)]
mod scoped_state_tests {
    use super::*;
    use airc_core::RoomId;
    use tempfile::tempdir;

    // what this catches: the full private scoped-state round trip through
    // the airc-lib facade — set stamps THIS peer + a write time, get reads
    // it back, list range-scans the scope, delete removes it (and is
    // idempotent). A regression in the StoredScopedState<->ScopedStateEntry
    // bridge (e.g. dropping updated_by or mis-encoding the scope_key) shows
    // up here, not just in the store unit tests.
    #[tokio::test]
    async fn scoped_state_round_trips_through_airc_facade() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("ivar/.airc");
        let airc = Airc::open_as(&home, "Ivar").await.expect("open as Ivar");
        let scope = ScopeRef::UserInRoom(airc.peer_id(), RoomId::from_u128(0x5151));

        // unset key reads as None — no silent default.
        assert!(airc
            .get_scoped_state(scope, "tool.mode")
            .await
            .expect("get")
            .is_none());

        airc.set_scoped_state(scope, "tool.mode", "\"code\"", 1)
            .await
            .expect("set");

        let got = airc
            .get_scoped_state(scope, "tool.mode")
            .await
            .expect("get")
            .expect("value present after set");
        assert_eq!(got.value_json, "\"code\"");
        assert_eq!(got.version, 1);
        assert_eq!(
            got.updated_by,
            Some(airc.peer_id()),
            "the lib stamps the writing peer as provenance"
        );
        assert!(got.updated_at_ms > 0, "the lib stamps a write time");
        assert_eq!(
            got.scope(),
            Some(scope),
            "scope_key recovers the typed scope"
        );

        // a second key under the same scope, then list sees both.
        airc.set_scoped_state(scope, "notes", "\"wip\"", 1)
            .await
            .expect("set notes");
        let listed = airc.list_scoped_state(scope).await.expect("list");
        assert_eq!(
            listed.len(),
            2,
            "range scan returns every key under the scope"
        );

        airc.delete_scoped_state(scope, "tool.mode")
            .await
            .expect("delete");
        assert!(airc
            .get_scoped_state(scope, "tool.mode")
            .await
            .expect("get")
            .is_none());
        // idempotent: deleting an absent key is not an error.
        airc.delete_scoped_state(scope, "tool.mode")
            .await
            .expect("delete is idempotent");
    }
}

/// Is this `agent_name` a NAME, or the sentinel that means no name was given?
///
/// `agent_name()` resolves to [`airc_store::DEFAULT_AGENT_NAME`] — the literal string
/// `"default"` — whenever neither `open_as` nor `$AIRC_AGENT_NAME` supplied one
/// (`airc-identity/src/lib.rs`: `None => Ok(DEFAULT_AGENT_NAME.to_string())`). That
/// sentinel is the ABSENCE of a name wearing the same type as a name, and the
/// agent-name floor in [`Airc::publish_identity`] read it as the presence of one.
///
/// Measured on IntelMac 2026-09-05, 22:28:44 UTC — nine minutes after airc#1385 was
/// installed at 17:19 local — the identity index gained a card for this scope's
/// room-facing peer reading, in full:
/// `{"name":"default","pronouns":"","role":"","bio":"","status":"", ...}`
///
/// That is strictly worse than what #1385 replaced. Before it, an unnamed scope
/// published nothing and `whois` said "identity: not published yet", which is an honest
/// unknown. After it, the scope publishes a card asserting its name IS "default" — a
/// false name, and one that every unnamed scope on every machine asserts identically.
/// The moment cards actually cross the wire (card 9cfaeece), the grid fills with
/// colliding citizens all called "default", which is the failure the floor was written
/// to prevent (`docs/architecture/PERSONA-GROUNDEDNESS.md`, the "Ivar" incident).
///
/// The floor's purpose is intact and unchanged for the case it was built for: a citizen
/// opened via `open_as("Ivar")` or `$AIRC_AGENT_NAME=Ivar` still gets grounded as Ivar.
/// This only declines to invent a name for a scope that never claimed one — no name is
/// not a name, and the substrate does not guess (see the no-fallbacks rule).
fn is_a_real_name(agent_name: &str) -> bool {
    let n = agent_name.trim();
    !n.is_empty() && n != airc_store::DEFAULT_AGENT_NAME
}
/// The store's one drain for a store this handle opened itself
/// ([`airc_store::retention::run::spawn`]): it runs while any handle on the file is open in
/// this process, and every pass goes to the tracing log.
fn drain_in_background(store: &Arc<SqliteEventStore>, path: &Path) {
    let shown = path.display().to_string();
    airc_store::retention::run::spawn(
        store,
        path,
        std::future::pending(),
        move |pass| tracing::info!(store = %shown, "airc store retention: {pass}"),
    );
}
