//! Daemon's shared state — peer identity, registry, the owner-core
//! event router, the coordinator store, shutdown notifier.
//!
//! `DaemonState` is constructed once at startup and passed (via Arc) to
//! every per-connection handler. Handlers read fields directly; the
//! substrate enforces its own internal locking.
//!
//! Owner-core model (§3 of `AIRC-EVENT-SERVER.md`): the daemon owns ONE
//! [`EventRouter`] backed by ONE machine ORM ([`SqliteDurableSink`] +
//! persisted epoch). Same-machine delivery is the router's in-memory
//! fan-out — there is no `frames.jsonl`, no `LocalFsAdapter`, no
//! per-wire subscriber task, no `broadcast` live channel. The durable
//! transcript lives in the router's sink; the `coordinator_store` keeps
//! only the non-transcript rows (subscriptions, beacons, mesh identity).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{Mutex, Notify, RwLock};

use airc_bus::{BusError, Clock, EventRouter, RouterConfig, SeqSource, SystemClock};
use airc_core::PeerId;
use airc_diagnostics::StderrJsonDiagnosticSink;
use airc_ipc::{DeliveryStatsResponse, IpcRouteEndpoint};
use airc_protocol::{PeerKeyRegistry, PeerKeypair, VerificationPolicy};
use airc_store::{EventStore, SqliteDurableSink};

/// Everything a daemon needs at runtime. Cheap to clone via Arc; the
/// underlying handles (registry, router, store) do their own interior
/// locking.
pub struct DaemonState {
    pub addressed: Arc<crate::addressed_switch::AddressedSwitch>,
    pub(crate) shared_frames: crate::shared_frames::SharedFrames,
    pub peer_id: PeerId,
    pub keypair: PeerKeypair,
    pub registry: Arc<PeerKeyRegistry>,
    pub policy: VerificationPolicy,
    /// Machine-account home the daemon owns. One daemon per machine
    /// account → one home, one ORM, one identity, one room set.
    pub home: PathBuf,
    /// When the daemon started — used for the Status uptime field.
    pub started_at: Instant,
    /// The owner-core engine: sharded router + hot ring + generational
    /// cursor + write-behind to the machine ORM. The single source of
    /// truth for same-machine delivery and durable transcript.
    pub router: EventRouter,
    /// Non-transcript durable rows: subscriptions (room membership),
    /// beacons (presence), mesh identity. The durable *event* transcript
    /// is the router's sink, not this store.
    pub coordinator_store: Arc<dyn EventStore>,
    /// The one handle addressed admission reads durable trust through, opened at start on
    /// `home`'s store: a per-frame open was ~24 SQLite connections a second (card 0dc9af03).
    pub(crate) trust: airc_trust::TrustStore,
    /// Trust roots already watched by this daemon (cross-machine peer
    /// trust; same-machine publishers are in-process trusted).
    pub trusted_roots: Mutex<HashMap<PathBuf, ()>>,
    /// Notified when the daemon should stop accepting + exit cleanly.
    pub shutdown: Arc<Notify>,
    /// Runtime metadata reported through IPC status so clients can
    /// replace stale daemons after updates.
    pub runtime: DaemonRuntimeInfo,
    /// Card 4b6a0ffa (#33): the dialable endpoints this daemon
    /// currently advertises in its account-registry beacon. Written by
    /// the registry glue after it binds its LAN listener; served to
    /// clients via `Request::RouteEndpoints` so a short-lived CLI
    /// publisher (`airc registry sync`) can publish the daemon's LIVE
    /// endpoints instead of an endpoint-less beacon. Empty = this
    /// daemon is not dialable (no listener bound).
    pub route_endpoints: RwLock<Vec<IpcRouteEndpoint>>,
    /// The recovery owner's adapter for `Request::ReopenBackfill`, set once by
    /// the process that installs the routed forwarder. Unset: no owner.
    pub backfill_repair: std::sync::OnceLock<Arc<dyn crate::BackfillRepair>>,
    /// Remote peers (by route: LAN, datachannel) the daemon's routing handle
    /// currently holds a live connection to — the set room broadcast actually fans
    /// out to. Reported via `Status` so a client can tell whether a room
    /// send can reach anyone (vs. the enrolled-peer "address book" count,
    /// which says nothing about live reach). The concrete connection
    /// state lives on an `airc-lib` `Airc` handle, and this crate must
    /// not depend on `airc-lib` (same boundary as the route-refresh
    /// closure), so the host's route-refresh loop writes this shared
    /// counter each tick — exactly the wiring split used for
    /// `route_endpoints`. `0` until the first refresh completes.
    pub live_peers: Arc<tokio::sync::watch::Sender<airc_ipc::LivePeers>>,
    /// Live IPC connections the daemon holds right now: request sockets
    /// in flight plus attach streams. ONE counter, owned here — the
    /// temp-home idle watchdog reads it and `Status` reports it, so an
    /// operator can see a daemon whose streams outlive their clients
    /// (card e28889cc: 4,190 sockets on one daemon, ~3,500 with no peer,
    /// measured 2026-09-12).
    pub connections: AtomicUsize,
    /// #1306 slice 2: per-peer delivery-ledger snapshot, served via
    /// `Request::DeliveryStats`. Same wiring split as
    /// `live_peers`: the concrete ledger lives on an
    /// `airc-lib` handle this crate must not depend on, so the host's
    /// route-refresh loop writes rows, timestamp and connected count together
    /// each tick. No timestamp until the first completed refresh.
    pub delivery_stats: Arc<RwLock<DeliveryStatsResponse>>,
    /// Edge-triggered resync nudge for the account-registry loop. The
    /// route-refresh loop detects this node's own LAN/Tailscale IP
    /// changing (router swap, DHCP renew, Tailscale toggle) and, ONLY when
    /// the advertised endpoint actually changed, notifies this so the
    /// registry loop republishes the corrected gist card immediately
    /// instead of waiting up to a full cadence. No change ⇒ no notify ⇒ no
    /// extra gist write (no spam). Shared like `live_peers`: the
    /// airc-lib-owning host loops hold the `Airc` handle, this crate does
    /// not depend on airc-lib.
    pub endpoint_resync: Arc<Notify>,
    /// Edge-triggered wake nudge for the route-refresh loop — the MIRROR of
    /// [`Self::endpoint_resync`]. The account-registry loop notifies this the
    /// moment it completes an import (fresh beacons / endpoints just landed in
    /// the trust store), so freshly-advertised endpoints for a currently-
    /// disconnected peer are DIALED immediately instead of waiting up to a full
    /// route-refresh interval (#240 event-driven heal). In steady state (every
    /// peer already connected) the nudged refresh is a cheap no-op — connected
    /// peers are skipped and the quarantine/ghost gates still apply — so it does
    /// real work only when a reconnect is actually pending. Shared like
    /// `endpoint_resync`: both loops live in the airc-lib-owning host, and this
    /// crate does not depend on airc-lib.
    pub route_wake: Arc<Notify>,
}

impl DaemonState {
    /// Build the daemon state, opening the machine ORM and standing up
    /// the owner-core router against it.
    ///
    /// - `db_path` is the single machine-account event database
    ///   (`<machine_home>/events.sqlite`); the durable transcript and the
    ///   generational epoch both live here (one ORM, single writer).
    /// - `coordinator_store` holds subscriptions / beacons / identity.
    ///
    /// The epoch is bumped once here (per-start), so post-restart events
    /// sort strictly after pre-restart ones with no counter reissue
    /// (§3.8) — that's why `SeqSource::start` needs no durable-max rebuild.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        peer_id: PeerId,
        keypair: PeerKeypair,
        registry: Arc<PeerKeyRegistry>,
        policy: VerificationPolicy,
        home: PathBuf,
        db_path: &Path,
        coordinator_store: Arc<dyn EventStore>,
        runtime: DaemonRuntimeInfo,
    ) -> Result<Self, BusError> {
        #[cfg(unix)]
        crate::file_capacity::prepare();
        let sink = Arc::new(SqliteDurableSink::open_path(db_path).await?);
        let trust = airc_trust::TrustStore::open(&home)
            .await
            .map_err(|error| BusError::SinkSource(Box::new(error)))?;
        let epoch_store = sink.bump_epoch().await?;
        let seq = Arc::new(SeqSource::start(&epoch_store));
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let router = EventRouter::new_with_diagnostics(
            RouterConfig::default(),
            clock,
            seq,
            sink,
            Arc::new(StderrJsonDiagnosticSink),
        );
        Ok(Self {
            // Explicit addressed admission: at most 64 recipients and 16 in-flight
            // frames node-wide (IPC limits each frame to 16 MiB), four per peer.
            addressed: crate::addressed_switch::AddressedSwitch::new(
                std::num::NonZeroUsize::MIN.saturating_add(63),
                std::num::NonZeroUsize::MIN.saturating_add(15),
                std::num::NonZeroUsize::MIN.saturating_add(3),
            ),
            shared_frames: crate::shared_frames::SharedFrames::default(),
            peer_id,
            keypair,
            registry,
            policy,
            home,
            started_at: Instant::now(),
            router,
            coordinator_store,
            trust,
            trusted_roots: Mutex::new(HashMap::new()),
            shutdown: Arc::new(Notify::new()),
            runtime,
            route_endpoints: RwLock::new(Vec::new()),
            backfill_repair: std::sync::OnceLock::new(),
            live_peers: Arc::new(tokio::sync::watch::channel(airc_ipc::LivePeers::default()).0),
            connections: AtomicUsize::new(0),
            delivery_stats: Arc::new(RwLock::new(DeliveryStatsResponse::default())),
            endpoint_resync: Arc::new(Notify::new()),
            route_wake: Arc::new(Notify::new()),
        })
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

#[derive(Debug, Clone, Default)]
pub struct DaemonRuntimeInfo {
    pub ipc_protocol_version: Option<u32>,
    pub build_commit: Option<String>,
    pub build_branch: Option<String>,
    pub executable: Option<String>,
}

impl DaemonRuntimeInfo {
    pub fn unknown() -> Self {
        Self::default()
    }
}
