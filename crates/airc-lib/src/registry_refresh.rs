//! Daemon-resident account-registry publish/refresh loop — the
//! keystone that turns the already-built account-registry machinery
//! into ZERO-human-action cross-machine discovery (card
//! a134b370-10b1-49c6-aa42-e1a05446e887).
//!
//! ## What was unwired
//!
//! `Airc::publish_account_registry` / `refresh_account_registry`
//! (account_registry.rs) and `GhAccountRegistryStore`
//! (gh_account_registry.rs) were both complete and tested, but
//! NOTHING called them on a cadence — only unit tests invoked them.
//! Two machines on the same GitHub account therefore never converged
//! without a human running a manual courier step. This module is the
//! missing cadence.
//!
//! ## Loop shape (mirrors `airc-daemon::server::run`)
//!
//! - First tick fires ~10s after daemon start (let transports settle,
//!   avoid a publish storm on a flapping process).
//! - Subsequent ticks every `cadence` (default 120s). gist writes are
//!   rate-limited by GitHub (per-hour create/update budget), and a
//!   registry beacon that lags peer discovery by ≤2min is well inside
//!   the human-coordination latency this replaces. 120s keeps us far
//!   from any abuse threshold while still feeling instant relative to
//!   the months of manual coordination it deletes.
//! - Completion-to-start sequencing: a single tick runs
//!   publish-then-refresh to completion before the next interval is
//!   armed (`tokio::time::interval` with `MissedTickBehavior::Delay`),
//!   so a slow gh round-trip never overlaps itself.
//! - Shutdown: ONE pinned `Notified`-style future held across the
//!   whole loop (same discipline as `server::run`) so a
//!   `notify_waiters` can't be lost in the window between iterations.
//!
//! ## gh-auth gate
//!
//! The gh gist store is the same-account rendezvous transport. Like
//! every airc transport it is OPTIONAL: if `gh` is not authenticated
//! we emit exactly ONE diagnostic per tick and skip — no crash loop,
//! no repeated spew beyond the per-tick cadence. A Sqlite/in-memory
//! store needs no gate (`RegistryRefreshGate::Always`), which is what
//! the acceptance test uses to prove the wiring without real gh auth.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSink, StderrJsonDiagnosticSink,
};
use tokio::time::Instant;

use crate::account_registry::AccountRegistryStore;
use crate::webrtc_gist_signal::HANDSHAKE_RENDEZVOUS_CADENCE;
use crate::Airc;

/// Default delay before the first publish/refresh after daemon start.
pub const DEFAULT_FIRST_TICK: Duration = Duration::from_secs(10);

/// Default cadence between ticks. See module docs for the 120s rationale.
pub const DEFAULT_CADENCE: Duration = Duration::from_secs(120);

/// Timing knobs for the registry-refresh loop. Defaults are the
/// production cadence; tests shrink them so a bounded run completes
/// fast (hazard d2ba719c — all waits bounded).
#[derive(Debug, Clone, Copy)]
pub struct RegistryRefreshConfig {
    pub first_tick: Duration,
    pub cadence: Duration,
}

impl Default for RegistryRefreshConfig {
    fn default() -> Self {
        Self {
            first_tick: DEFAULT_FIRST_TICK,
            cadence: DEFAULT_CADENCE,
        }
    }
}

/// Whether a tick may touch the account's gists at all.
#[derive(Debug, Clone)]
pub enum RegistryRefreshGate {
    /// The account's gists: skip the tick when the hermetic gate (card d793c242) forbids this
    /// scope from touching the production rendezvous. `scope_home` is the publishing scope's
    /// AIRC_HOME. Authentication is not probed: the tick's own request answers it (a refused
    /// credential is `AccountRegistryError::AuthRequired`), so no request is spent asking.
    Hermetic { scope_home: PathBuf },
    /// No gate — always run the tick. Used by Sqlite/in-memory stores
    /// that need no external auth (acceptance test + manual `registry
    /// sync` against a local store).
    Always,
}

/// Why a tick was skipped: a clean skip, NOT an error, but a LOUD one — every caller logs
/// the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateBlock {
    /// Hermetic gate (card d793c242): this scope must never touch the
    /// gh account rendezvous. The payload says exactly why.
    Hermetic(crate::gh::account_registry::AccountRegistryBlock),
}

impl std::fmt::Display for GateBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hermetic(block) => write!(f, "{block}"),
        }
    }
}

impl RegistryRefreshGate {
    /// Returns `None` if a tick should proceed, or the reason it must not. Public so the
    /// manual `registry sync` CLI verb can order its checks: the gate first, then the
    /// dialable-endpoint requirement (card 4b6a0ffa / #33).
    pub fn block(&self) -> Option<GateBlock> {
        match self {
            RegistryRefreshGate::Hermetic { scope_home } => {
                crate::gh::account_registry::account_registry_block(scope_home)
                    .map(GateBlock::Hermetic)
            }
            RegistryRefreshGate::Always => None,
        }
    }
}

/// Run ONE publish+refresh tick. Returns the count of peers enrolled
/// from the refreshed document (0 if the store had no document yet).
/// On any failure, emits a typed diagnostic and returns the error so
/// callers (the CLI verb) can surface it; the loop logs-and-continues.
async fn run_tick(
    airc: &Airc,
    store: &dyn AccountRegistryStore,
    sink: &dyn DiagnosticSink,
) -> Result<TickReport, crate::error::AircError> {
    let published = match airc.publish_account_registry(store).await {
        Ok(doc) => doc,
        Err(error) => {
            sink.emit(
                DiagnosticEvent::error(
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::AccountRegistryPublishFailed,
                    "account registry publish failed",
                )
                .with_field("error", &error),
            );
            return Err(error);
        }
    };
    // The publish reached the registry's account, so a provisional mesh identity takes its login
    // before this tick's refresh reads under it.
    heal_mesh_identity(airc, store).await;
    let refreshed = match airc.refresh_account_registry(store).await {
        Ok(doc) => doc,
        Err(error) => {
            sink.emit(
                DiagnosticEvent::error(
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::AccountRegistryRefreshFailed,
                    "account registry refresh failed",
                )
                .with_field("error", &error),
            );
            return Err(error);
        }
    };
    let enrolled = refreshed.as_ref().map(|doc| doc.peers.len()).unwrap_or(0);
    Ok(TickReport {
        published_peers: published.peers.len(),
        enrolled_peers: enrolled,
    })
}

/// One-tick outcome, surfaced by the `registry sync` CLI verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    /// Peers carried in the document this node published.
    pub published_peers: usize,
    /// Peers present in the merged document refreshed back from the
    /// store (the set this node enrolled / re-confirmed).
    pub enrolled_peers: usize,
}

/// Outcome of [`sync_once`]: the tick either ran, or was skipped for
/// a typed, printable reason. The reason is part of the contract —
/// callers MUST surface it (no silent skips, card d793c242).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Ran(TickReport),
    Skipped(GateBlock),
}

/// Run exactly one publish+refresh, honoring the gate. Used by the
/// `registry sync` CLI verb (manual proof + Mac bootstrap surface) and
/// composable into the loop. A gate-skip returns
/// `Ok(SyncOutcome::Skipped(reason))`.
pub async fn sync_once(
    airc: &Airc,
    store: &dyn AccountRegistryStore,
    gate: &RegistryRefreshGate,
) -> Result<SyncOutcome, crate::error::AircError> {
    if let Some(block) = gate.block() {
        return Ok(SyncOutcome::Skipped(block));
    }
    let report = run_tick(airc, store, &StderrJsonDiagnosticSink).await?;
    Ok(SyncOutcome::Ran(report))
}

/// The daemon-resident loop. Ticks publish+refresh on a cadence until
/// `shutdown` resolves. Each tick:
///   1. checks the gate (one diagnostic + skip if the transport isn't
///      ready — no crash loop);
///   2. publishes this node's account-registry document;
///   3. refreshes (fetch + import) — auto-enrolling same-account peers.
///
/// Failures are logged via typed diagnostics and the loop continues —
/// this is satellite-grade umbilical infra (self-heal, no human in the
/// loop). `shutdown` is awaited via a single pinned future so a
/// `notify_waiters()` landing between ticks is never lost (the exact
/// hazard `server::run` documents).
/// `route_wake` is the MIRROR of `resync` (#240 event-driven heal): after
/// every tick that actually imports (fresh beacons/endpoints just landed in
/// the trust store), this notifies the route-refresh loop so it dials those
/// endpoints IMMEDIATELY instead of waiting out the remainder of its own
/// interval. Only fires on a real import (not a gate-skip or failed tick), so
/// steady-state adds at most one nudge per cadence, and the woken refresh is a
/// cheap no-op when every peer is already connected.
pub async fn run_loop<S>(
    airc: Airc,
    store: S,
    gate: RegistryRefreshGate,
    config: RegistryRefreshConfig,
    resync: &tokio::sync::Notify,
    route_wake: &tokio::sync::Notify,
    shutdown: impl Future<Output = ()>,
) where
    S: AccountRegistryStore,
{
    let sink = StderrJsonDiagnosticSink;
    // Completion-to-start: the next tick is armed a full cadence from the
    // COMPLETION of the last one, never to "catch up" (which would risk
    // back-to-back gist writes).
    let mut next_tick = Instant::now() + config.first_tick;
    // Woken when this node posts a WebRTC setup message in its beacon: publish
    // it now, not at the next cadence tick (cross-network rendezvous).
    let signal_wake = airc.webrtc_signal_wake();

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            // Edge-triggered resync: the route-refresh loop detected this
            // node's advertised endpoint change (IP move / Tailscale
            // toggle) and nudged us to republish the corrected card NOW,
            // rather than waiting up to a full cadence. Only fires on an
            // actual change, so it adds no steady-state gist writes (no
            // spam). `Notify` stores one permit if the nudge lands during
            // a tick, so the wakeup is never lost.
            _ = resync.notified() => {
            }
            _ = signal_wake.notified() => {
            }
            _ = tokio::time::sleep_until(next_tick) => {
            }
        }
        // The selected tick covers every request already pending. Requests
        // arriving during the sweep retain their permit for a subsequent run.
        use futures::FutureExt;
        let _ = resync.notified().now_or_never();
        let _ = signal_wake.notified().now_or_never();
        // Finish an admitted registry write before exiting. Backoff, however,
        // owns no write: waiting out a 60s denial during shutdown exceeds the
        // updater's process-exit deadline and leaves service stopped.
        let outcome = gated_tick(&gate, &airc, &store, &sink).await;
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = honor(outcome, route_wake) => {}
        }
        // Cadence is measured from completed work, including event-triggered
        // sweeps. A denial retries when its shared backoff expires.
        next_tick = Instant::now()
            + if matches!(outcome, TickOutcome::RateLimited { .. }) {
                Duration::ZERO
            } else {
                next_wait(&config, &airc)
            };
    }
}

/// The wait before the next tick. While a WebRTC handshake waits on the
/// registry (a setup message posted, its channel not yet open) the loop runs at
/// [`HANDSHAKE_RENDEZVOUS_CADENCE`] so the peer's reply is read within seconds,
/// not two minutes; it returns to the normal cadence the tick after the channel
/// opens or the message expires. The gh governor still bounds the rate: a
/// refused tick sleeps out its own retry-after.
fn next_wait(config: &RegistryRefreshConfig, airc: &Airc) -> Duration {
    if airc.webrtc_handshake_pending() {
        config.cadence.min(HANDSHAKE_RENDEZVOUS_CADENCE)
    } else {
        config.cadence
    }
}

/// Act on a tick's outcome: nudge route-refresh when something landed,
/// and — the part that was missing — actually SLEEP OUT a governor denial.
///
/// The governor already computed "retry in N seconds" and the loop used to
/// throw it away, coming back on its own cadence to be refused again. The
/// account registry is how peers discover each other, so a permanently
/// refused registry is a permanently blind node. Sleeping here is what
/// turns the governor's advice into backpressure.
async fn honor(outcome: TickOutcome, route_wake: &tokio::sync::Notify) {
    match outcome {
        TickOutcome::Imported => route_wake.notify_one(),
        TickOutcome::NoChange => {}
        TickOutcome::RateLimited { retry_after_secs } => {
            tokio::time::sleep(Duration::from_secs(retry_after_secs)).await;
        }
    }
}

/// One gated publish/refresh tick: skip LOUDLY if the transport gate
/// blocks, else run the tick. `run_tick` already emits typed diagnostics
/// on failure; callers deliberately swallow the `Err` and keep ticking
/// (self-heal: a transient gh failure must not kill discovery for the
/// daemon's lifetime).
///
/// Returns `true` iff a publish+refresh actually RAN AND SUCCEEDED — i.e.
/// fresh beacons/endpoints were imported into the trust store this tick.
/// The loop uses that to nudge the route-refresh loop (#240 event-driven
/// heal): a gate-skip or a failed import imported nothing, so there is
/// nothing newly-dialable to wake for.
/// What one gated tick did, for a caller that must react differently to
/// "nothing changed" and "the door is shut for N seconds".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// Publish+refresh ran and succeeded — fresh beacons/endpoints landed
    /// in the trust store, so there is something newly dialable.
    Imported,
    /// Skipped or failed without a governor denial. Next tick on cadence.
    NoChange,
    /// The gh governor refused: its window is full. The caller MUST wait
    /// this long before the next attempt — retrying sooner is what kept
    /// the budget permanently exhausted and discovery permanently starved.
    RateLimited { retry_after_secs: u64 },
}

async fn gated_tick<S>(
    gate: &RegistryRefreshGate,
    airc: &Airc,
    store: &S,
    sink: &StderrJsonDiagnosticSink,
) -> TickOutcome
where
    S: AccountRegistryStore,
{
    if let Some(block) = gate.block() {
        sink.emit(DiagnosticEvent::warn(
            DiagnosticComponent::Daemon,
            DiagnosticCode::AccountRegistryHermeticSkip,
            format!("account registry tick skipped: {block}"),
        ));
        return TickOutcome::NoChange;
    }
    match run_tick(airc, store, sink).await {
        Ok(_) => TickOutcome::Imported,
        Err(crate::AircError::AccountRegistry(
            crate::account_registry::AccountRegistryError::RateLimited {
                retry_after_secs, ..
            },
        )) => TickOutcome::RateLimited { retry_after_secs },
        Err(_) => TickOutcome::NoChange,
    }
}

/// A publish reached the registry: a provisional mesh identity (cached while GitHub was unreachable) takes
/// the registry account's login. The store answers it, so a store with no GitHub account behind
/// it asks nothing; a canonical identity asks nothing either ([`crate::mesh_identity::heal_provisional`]).
async fn heal_mesh_identity(airc: &Airc, store: &dyn AccountRegistryStore) {
    let now_ms = match crate::time::now_ms() {
        Ok(now_ms) => now_ms,
        Err(error) => {
            tracing::warn!(%error, "mesh identity: no clock to stamp a healed identity");
            return;
        }
    };
    let healed = crate::mesh_identity::heal_provisional(
        airc.coordinator_store(),
        || async {
            match store.account_login().await {
                Ok(login) => login.map(|login| (login, crate::mesh_identity::Source::GhApiUser)),
                Err(error) => {
                    tracing::warn!(%error, "mesh identity: registry account login unavailable");
                    None
                }
            }
        },
        now_ms,
    )
    .await;
    if let Err(error) = healed {
        tracing::warn!(%error, "mesh identity: provisional value not healed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_registry::SqliteAccountRegistryStore;
    use crate::route::RouteEndpoint;
    use std::sync::Arc;
    use tempfile::tempdir;

    async fn write_identity(home: &std::path::Path) {
        let store = airc_store::SqliteEventStore::open_path(&home.join("events.sqlite"))
            .await
            .unwrap();
        crate::mesh_identity::resolve_with(
            &store,
            || async {
                Some((
                    "joelteply".to_string(),
                    crate::mesh_identity::Source::Operator,
                ))
            },
            4_102_444_800_000,
        )
        .await
        .unwrap();
    }

    async fn sqlite_registry_store_at(dir: &std::path::Path) -> SqliteAccountRegistryStore {
        let path = dir.join("events.sqlite");
        let event_store = airc_store::SqliteEventStore::open_path(&path)
            .await
            .unwrap();
        SqliteAccountRegistryStore::new(Arc::new(event_store))
    }

    // THE ACCEPTANCE TEST (zero-manual-enrol proof).
    //
    // Two Airc handles, SAME mesh identity (joelteply), SEPARATE
    // tempdir homes + SEPARATE wire roots, bridged ONLY by a shared
    // Sqlite AccountRegistryStore (NOT the gh store — needs no real gh
    // auth, so the proof stands even while every other machine is
    // dark). Handle A publishes its endpoints; handle B refreshes and
    // is asserted to have auto-enrolled A as a trusted peer AND stored
    // A's endpoints — with ZERO manual add_peer anywhere in the test.
    // Driven through `sync_once` (the same entry the CLI verb + loop
    // use) with `RegistryRefreshGate::Always`.
    #[tokio::test]
    async fn sync_once_auto_enrols_same_account_peer_zero_manual_add() {
        let dir = tempdir().unwrap();
        let machine_a = dir.path().join("machine-a/.airc");
        let machine_b = dir.path().join("machine-b/.airc");
        let wire_a = dir.path().join("wire-a");
        let wire_b = dir.path().join("wire-b");
        write_identity(&wire_a).await;
        write_identity(&wire_b).await;
        let store = sqlite_registry_store_at(&dir.path().join("rendezvous")).await;

        let airc_a = Airc::open_with_wire_root_for_test(&machine_a, &wire_a)
            .await
            .unwrap();
        airc_a.join("general").await.unwrap();
        // Give A a routable endpoint so the beacon carries something to
        // store (proves endpoints survive the bridge, not just the key).
        airc_a
            .upsert_route_endpoint(RouteEndpoint::Relay {
                url: "https://relay.example.test".to_string(),
            })
            .unwrap();

        let airc_b = Airc::open_with_wire_root_for_test(&machine_b, &wire_b)
            .await
            .unwrap();

        // A runs the FULL wired tick (publish + refresh) through the
        // same `sync_once` the daemon loop and CLI verb call. This
        // proves the wired publish lands A's beacon on the rendezvous.
        //
        // NOTE on store choice: the SqliteAccountRegistryStore keys ONE
        // row per mesh identity (A and B share `joelteply`), so it
        // models a SINGLE shared rendezvous slot — if B also published
        // it would clobber A's row before reading it. The PRODUCTION
        // rendezvous (`GhAccountRegistryStore`) sidesteps this with
        // per-MACHINE gists that the reader merges, so both directions
        // converge there. For this network-free proof we therefore
        // drive A's publish and B's REFRESH (the import path that does
        // the auto-enrol) — exactly the bridge the existing
        // `sqlite_registry_bridges_two_isolated_machine_homes` test
        // models, now asserted through the wired `sync_once` entry.
        let gate = RegistryRefreshGate::Always;
        let a_report = match sync_once(&airc_a, &store, &gate).await.unwrap() {
            SyncOutcome::Ran(report) => report,
            SyncOutcome::Skipped(block) => panic!("gate Always must run A's tick: {block}"),
        };
        assert!(
            a_report.published_peers >= 1,
            "A must publish at least its own beacon"
        );

        // B refreshes from the rendezvous — auto-enrolling A with ZERO
        // manual add_peer. This is the keystone behaviour.
        let refreshed = airc_b.refresh_account_registry(&store).await.unwrap();
        assert!(
            refreshed.is_some(),
            "B must find A's published document on the rendezvous"
        );

        // PROOF 1: B trusts A's peer key with no manual add_peer.
        let trusted = airc_trust::load(airc_b.wire_root()).await.unwrap();
        assert!(
            trusted.iter().any(|p| p.peer_id == airc_a.peer_id()),
            "B must auto-enrol A as a trusted peer via the registry — zero manual add"
        );

        // PROOF 2: B stored A's endpoints (the route can form post-restart).
        let a_record = trusted
            .iter()
            .find(|p| p.peer_id == airc_a.peer_id())
            .expect("A present in B's trust store");
        let endpoints_json = a_record
            .endpoints_json
            .as_deref()
            .expect("A's endpoints must be persisted on B's trust record");
        assert!(
            endpoints_json.contains("relay.example.test"),
            "B must have stored A's relay endpoint, got: {endpoints_json}"
        );

        // PROOF 3: B's coordinator now sees A's presence beacon (the
        // route-discovery input), again with zero manual action.
        let snapshot = crate::coordinator::snapshot_store(
            airc_b.coordinator_store(),
            &crate::subscriptions::MeshIdentity::new("joelteply"),
            &Default::default(),
            u64::MAX,
        )
        .await
        .unwrap();
        assert!(
            snapshot
                .stale
                .iter()
                .chain(snapshot.live.iter())
                .any(|p| p.peer_id == airc_a.peer_id()),
            "B's coordinator must carry A's beacon after auto-discovery"
        );
    }

    // HERMETIC GATE (card d793c242): a gated scope whose home is
    // temp-rooted must skip the tick with the hermetic reason — GitHub is
    // never asked, nothing is published. Mutation check: removing the
    // hermetic arm from `RegistryRefreshGate::block` makes the tick run,
    // failing the assert.
    #[tokio::test]
    async fn sync_once_skips_hermetically_for_temp_scope_home() {
        let dir = tempdir().unwrap();
        let machine = dir.path().join("machine/.airc");
        let wire = dir.path().join("wire");
        write_identity(&wire).await;
        let store = sqlite_registry_store_at(&dir.path().join("rendezvous")).await;
        let airc = Airc::open_with_wire_root_for_test(&machine, &wire)
            .await
            .unwrap();

        let gate = RegistryRefreshGate::Hermetic {
            scope_home: machine.clone(),
        };
        match sync_once(&airc, &store, &gate).await.unwrap() {
            SyncOutcome::Skipped(GateBlock::Hermetic(
                crate::gh::account_registry::AccountRegistryBlock::TempScopeHome { scope_home },
            )) => assert_eq!(scope_home, machine),
            other => panic!("temp-rooted scope must skip hermetically, got {other:?}"),
        }
    }

    // Self-healing join — publish-on-bind. The daemon nudges
    // `endpoint_resync` the moment it binds a listen socket (restart on
    // a possibly-NEW port); `Notify` stores that permit, so the loop
    // must publish IMMEDIATELY on start instead of sitting out the
    // first_tick/cadence while every peer keeps dialing the dead port.
    //
    // what this catches: a restart's fresh advertisement waiting a full
    // first-tick (or worse, a cadence) before reaching the rendezvous.
    // Both first_tick and cadence are set far beyond the test budget,
    // so the ONLY way the document can appear on the store in time is
    // the pre-loop resync permit. Mutation check: dropping the
    // `resync.notified()` arm from `run_loop`'s select (or notifying
    // after the permit is lost) times the wait out.
    #[tokio::test]
    async fn pre_loop_resync_permit_publishes_immediately_not_at_first_tick() {
        let dir = tempdir().unwrap();
        let machine = dir.path().join("machine/.airc");
        let wire = dir.path().join("wire");
        write_identity(&wire).await;
        let store = sqlite_registry_store_at(&dir.path().join("rendezvous")).await;
        let airc = Airc::open_with_wire_root_for_test(&machine, &wire)
            .await
            .unwrap();
        airc.join("general").await.unwrap();

        let resync = Arc::new(tokio::sync::Notify::new());
        // The bind site nudges BEFORE the loop starts — the permit must
        // not be lost.
        resync.notify_one();

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let config = RegistryRefreshConfig {
            // Far beyond the bounded wait below: only the resync permit
            // can publish in time.
            first_tick: Duration::from_secs(3600),
            cadence: Duration::from_secs(3600),
        };
        let loop_airc = airc.clone();
        let loop_store = store.clone();
        let loop_resync = resync.clone();
        let handle = tokio::spawn(async move {
            let loop_wake = tokio::sync::Notify::new();
            run_loop(
                loop_airc,
                loop_store,
                RegistryRefreshGate::Always,
                config,
                &loop_resync,
                &loop_wake,
                async move {
                    let _ = rx.await;
                },
            )
            .await;
        });

        // Bounded poll: the published document must land well before the
        // 3600s first tick could ever fire.
        let mesh = crate::subscriptions::MeshIdentity::new("joelteply");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut published = None;
        while tokio::time::Instant::now() < deadline {
            if let Some(doc) = store.refresh(&mesh).await.unwrap() {
                published = Some(doc);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let doc = published.expect(
            "a pre-loop resync permit (publish-on-bind) must publish immediately, \
             not at the first cadence tick",
        );
        assert!(
            doc.peers.iter().any(|p| p.peer_id() == airc.peer_id()),
            "the immediate publish must carry this node's own beacon"
        );

        tx.send(()).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn periodic_and_healing_requests_coalesce_but_new_work_is_retained() {
        use crate::account_registry::{AccountRegistryDocument, AccountRegistryError};
        use crate::subscriptions::MeshIdentity;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountedStore {
            calls: Arc<AtomicUsize>,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Semaphore>,
            imported: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl AccountRegistryStore for CountedStore {
            async fn publish(
                &self,
                _: &AccountRegistryDocument,
            ) -> Result<(), AccountRegistryError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn refresh(
                &self,
                _: &MeshIdentity,
            ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
                self.entered.notify_one();
                self.release.acquire().await.unwrap().forget();
                self.imported.notify_one();
                Ok(None)
            }

            async fn account_login(&self) -> Result<Option<String>, AccountRegistryError> {
                Ok(None)
            }
        }
        let dir = tempdir().unwrap();
        let wire = dir.path().join("wire");
        write_identity(&wire).await;
        let airc = Airc::open_with_wire_root_for_test(&dir.path().join("machine/.airc"), &wire)
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let imported = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let store = CountedStore {
            calls: calls.clone(),
            entered: entered.clone(),
            release: release.clone(),
            imported: imported.clone(),
        };
        let resync = Arc::new(tokio::sync::Notify::new());
        resync.notify_one();
        resync.notify_one();
        let trigger = resync.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            run_loop(
                airc,
                store,
                RegistryRefreshGate::Always,
                RegistryRefreshConfig {
                    first_tick: Duration::ZERO,
                    cadence: Duration::from_secs(3600),
                },
                &trigger,
                &tokio::sync::Notify::new(),
                async {
                    let _ = rx.await;
                },
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        release.add_permits(1);
        imported.notified().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        resync.notify_one();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // These arrive while refresh is suspended, not after import.
        resync.notify_one();
        resync.notify_one();
        release.add_permits(1);
        imported.notified().await;
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "work arriving during sweep survives"
        );
        release.add_permits(1);
        imported.notified().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "periodic convergence continues without new failures"
        );
        release.add_permits(1);
        imported.notified().await;
        tx.send(()).unwrap();
        handle.await.unwrap();
    }

    // The loop honors shutdown promptly even with a long cadence —
    // proves the pinned-shutdown wiring (bounded by the 1s test budget).
    #[tokio::test]
    async fn run_loop_exits_on_shutdown() {
        for stop_during_initialization in [false, true] {
            let dir = tempdir().unwrap();
            let machine = dir.path().join("machine/.airc");
            let wire = dir.path().join("wire");
            write_identity(&wire).await;
            let store = sqlite_registry_store_at(&dir.path().join("rendezvous")).await;
            let airc = Airc::open_with_wire_root_for_test(&machine, &wire)
                .await
                .unwrap();

            // Same ownership boundary as daemon startup: subscribe before the
            // task is spawned, then preserve that future through initialization.
            let shutdown = Arc::new(tokio::sync::Notify::new());
            let shutdown_waiter = shutdown.clone().notified_owned();
            let (initialized, initialization) = tokio::sync::oneshot::channel::<()>();
            let config = RegistryRefreshConfig {
                first_tick: Duration::from_millis(10),
                cadence: Duration::from_secs(3600),
            };
            let handle = tokio::spawn(async move {
                initialization.await.unwrap();
                let resync = tokio::sync::Notify::new();
                let route_wake = tokio::sync::Notify::new();
                run_loop(
                    airc,
                    store,
                    RegistryRefreshGate::Always,
                    config,
                    &resync,
                    &route_wake,
                    shutdown_waiter,
                )
                .await;
            });
            if stop_during_initialization {
                // Deterministic lost-wakeup regression: no loop exists yet,
                // and notify_waiters has no permit for a later subscriber.
                shutdown.notify_waiters();
                initialized.send(()).unwrap();
            } else {
                initialized.send(()).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                shutdown.notify_waiters();
            }
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("loop must honor Stop during initialization or steady state")
                .unwrap();
        }
    }
    #[tokio::test]
    async fn shutdown_interrupts_registry_backoff_without_retrying() {
        use crate::account_registry::{AccountRegistryDocument, AccountRegistryError};
        use crate::subscriptions::MeshIdentity;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DeniedStore {
            attempts: Arc<AtomicUsize>,
            entered: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl AccountRegistryStore for DeniedStore {
            async fn publish(
                &self,
                _: &AccountRegistryDocument,
            ) -> Result<(), AccountRegistryError> {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                Err(AccountRegistryError::RateLimited {
                    retry_after_secs: 60,
                    reason: "test registry window exhausted".into(),
                })
            }

            async fn refresh(
                &self,
                _: &MeshIdentity,
            ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
                panic!("a denied publish must not proceed to refresh")
            }

            async fn account_login(&self) -> Result<Option<String>, AccountRegistryError> {
                Ok(None)
            }
        }

        let dir = tempdir().unwrap();
        let wire = dir.path().join("wire");
        write_identity(&wire).await;
        let airc = Airc::open_with_wire_root_for_test(&dir.path().join("machine/.airc"), &wire)
            .await
            .unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let store = DeniedStore {
            attempts: attempts.clone(),
            entered: entered.clone(),
        };
        let resync = Arc::new(tokio::sync::Notify::new());
        let loop_resync = resync.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            run_loop(
                airc,
                store,
                RegistryRefreshGate::Always,
                RegistryRefreshConfig {
                    first_tick: Duration::ZERO,
                    cadence: Duration::from_secs(3600),
                },
                &loop_resync,
                &tokio::sync::Notify::new(),
                async {
                    let _ = rx.await;
                },
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("registry publish must run");
        resync.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "healing requests cannot bypass registry backoff"
        );
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("shutdown must not wait for the 60s retry window")
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// what this catches: the starvation half of the 2026-08-04 M5 ghost —
    /// 4,951 governor denials in one daemon log while the account registry
    /// (how peers FIND each other) stayed permanently refused. The governor
    /// had already computed "retry in N seconds"; the loop threw it away and
    /// came back on its own cadence to be refused again. Advisory backoff is
    /// not backoff. `honor` must actually SLEEP the requested window.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limited_tick_actually_waits_out_the_governors_window() {
        let wake = tokio::sync::Notify::new();
        let start = tokio::time::Instant::now();
        honor(
            TickOutcome::RateLimited {
                retry_after_secs: 60,
            },
            &wake,
        )
        .await;
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(60),
            "a governor denial must be waited out, not logged and retried"
        );
    }

    /// what this catches: the backoff must not become a stall. A tick that
    /// imported (or simply changed nothing) returns immediately — only a
    /// denial costs wall-clock.
    #[tokio::test(start_paused = true)]
    async fn a_normal_tick_costs_no_wall_clock() {
        let wake = tokio::sync::Notify::new();
        let start = tokio::time::Instant::now();
        honor(TickOutcome::Imported, &wake).await;
        honor(TickOutcome::NoChange, &wake).await;
        assert_eq!(start.elapsed(), Duration::from_secs(0));
    }
}
