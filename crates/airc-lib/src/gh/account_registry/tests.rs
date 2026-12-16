use std::sync::Arc;

use super::super::*;
use super::*;
use crate::account_registry::{
    AccountRegistryError, AccountRegistryStore, DEFAULT_PEER_FRESHNESS_TTL_MS,
};
use crate::subscriptions::MeshIdentity;

#[test]
fn writer_filename_is_marked_and_stable() {
    let filename = writer_filename();
    assert!(filename.starts_with("airc-account-mesh-registry."));
    assert!(filename.ends_with(".json"));
    // Stable across calls in one process — the find-or-update key.
    assert_eq!(filename, writer_filename());
}

// what this catches: registry gc must delete ONLY the two provably-
// junk categories (identity-less `unknown-user` publishers + legacy
// pre-writer-key duplicates) and never a real machine's gist — the
// exact policy that cleaned 80 phantom gists off a real account.
// Mutation check: flipping any Keep<->Delete arm fails an assert.
#[test]
fn classify_registry_gc_deletes_only_provable_junk() {
    let gists = vec![
        (
            "real".to_string(),
            "airc-account-mesh-registry.bigmama-joelt.json".to_string(),
        ),
        (
            "ci".to_string(),
            "airc-account-mesh-registry.05c0fc93ce40-unknown-user.json".to_string(),
        ),
        (
            "legacy".to_string(),
            "airc-account-mesh-registry.json".to_string(),
        ),
        ("weird".to_string(), "something-else.json".to_string()),
    ];
    let verdicts = classify_registry_gc(&gists);
    let action_of = |id: &str| {
        verdicts
            .iter()
            .find(|v| v.id == id)
            .unwrap_or_else(|| panic!("missing verdict for {id}"))
            .action
            .clone()
    };
    assert_eq!(action_of("real"), GcAction::Keep, "real machine gist kept");
    assert_eq!(action_of("ci"), GcAction::Delete, "unknown-user is junk");
    assert_eq!(
        action_of("legacy"),
        GcAction::Delete,
        "legacy unnamed is junk"
    );
    assert_eq!(
        action_of("weird"),
        GcAction::Keep,
        "unrecognized filename must NOT be deleted"
    );
    let to_delete = verdicts
        .iter()
        .filter(|v| v.action == GcAction::Delete)
        .count();
    assert_eq!(to_delete, 2);
}

// Hermetic gate inputs (env-set arm is pinned by the CLI
// subprocess tests in crates/airc-cli/tests/registry_hermetic.rs,
// where the env can be set without racing parallel tests).
#[test]
fn account_registry_block_states() {
    assert_eq!(account_registry_block(Path::new("/Users/joel/.airc")), None);
    let dir = tempfile::tempdir().unwrap();
    match account_registry_block(dir.path()) {
        Some(AccountRegistryBlock::TempScopeHome { scope_home }) => {
            assert_eq!(scope_home, dir.path());
        }
        other => panic!("temp scope must be blocked, got {other:?}"),
    }
}

#[tokio::test]
async fn save_and_load_gist_id_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let event_store = airc_store::SqliteEventStore::open_path(&dir.path().join("events.sqlite"))
        .await
        .unwrap();
    let store = GhAccountRegistryStore::new(
        Arc::new(event_store),
        "/machine/a/.airc",
        Arc::new(airc_transport::MemoryGists::default()),
    );
    let mesh = MeshIdentity::new("joelteply");
    assert!(store.load_gist_id(&mesh).await.unwrap().is_none());
    store.save_gist_id(&mesh, "abc123").await.unwrap();
    assert_eq!(
        store.load_gist_id(&mesh).await.unwrap().as_deref(),
        Some("abc123")
    );
    store.clear_gist_id(&mesh).await.unwrap();
    assert!(store.load_gist_id(&mesh).await.unwrap().is_none());
}

// The store's publish/refresh round-trips on the gist contract held in memory
// (`MemoryGists`): every behaviour the store owns, with no GitHub reached.
mod on_gists {
    use super::*;
    use crate::account_registry::AccountPeerBeacon;
    use crate::registry::PeerSpec;
    use crate::route::RouteEndpoint;
    use airc_core::PeerId;
    use airc_protocol::PeerKeypair;
    use airc_transport::{GistClient, MemoryGists, WriteRefusal};

    async fn store_at(
        gists: &Arc<MemoryGists>,
        db_dir: &Path,
        scope_home: &str,
    ) -> GhAccountRegistryStore {
        std::fs::create_dir_all(db_dir).unwrap();
        let event_store = airc_store::SqliteEventStore::open_path(&db_dir.join("events.sqlite"))
            .await
            .unwrap();
        GhAccountRegistryStore::new(Arc::new(event_store), scope_home, gists.clone())
    }

    /// A registry gist another writer already published.
    fn seed(gists: &MemoryGists, id: &str, filename: &str, document: &AccountRegistryDocument) {
        gists.seed(
            id,
            REGISTRY_DESCRIPTION,
            filename,
            &serde_json::to_string(document).unwrap(),
        );
    }

    fn creates(gists: &MemoryGists) -> usize {
        gists
            .operations()
            .iter()
            .filter(|operation| operation.starts_with("create "))
            .count()
    }

    fn mesh() -> MeshIdentity {
        MeshIdentity::new("joelteply")
    }

    /// Real wall-clock now, in ms. `refresh` prunes peers whose
    /// freshest beacon is older than `DEFAULT_PEER_FRESHNESS_TTL_MS`
    /// against this clock, so a beacon that must SURVIVE a refresh
    /// has to carry a near-now heartbeat (a live peer). Tests anchor
    /// surviving beacons at `now() - small_offset`.
    fn now() -> u64 {
        crate::time::now_ms().expect("system clock available in test")
    }

    fn beacon(scope_home: &str, heartbeat_ms: u64, relay: &str) -> AccountPeerBeacon {
        let peer_id = PeerId::new();
        beacon_for(peer_id, scope_home, heartbeat_ms, relay)
    }

    fn beacon_for(
        peer_id: PeerId,
        scope_home: &str,
        heartbeat_ms: u64,
        relay: &str,
    ) -> AccountPeerBeacon {
        let keypair = PeerKeypair::generate();
        AccountPeerBeacon {
            signals: Vec::new(),
            webrtc_rendezvous: Default::default(),
            endpoints_advertised_at_ms: None,
            endpoints_peer_id: None,
            presence: crate::coordinator::beacon_now(
                peer_id,
                scope_home.into(),
                Vec::new(),
                123,
                heartbeat_ms,
            ),
            peer_spec: PeerSpec {
                peer_id,
                pubkey: keypair.public_bytes(),
            },
            endpoints: vec![RouteEndpoint::Relay {
                url: relay.to_string(),
            }],
        }
    }

    fn document(generated_at_ms: u64, peers: Vec<AccountPeerBeacon>) -> AccountRegistryDocument {
        AccountRegistryDocument::new(mesh(), generated_at_ms, Vec::new(), peers)
    }

    // what this catches: the #5 part-2 reaper predicate. A gist with any
    // fresh beacon must be KEPT; one that carries beacons ALL older than
    // the TTL (an orphaned pre-machine-id `<host>-<user>` gist, or a dead
    // box) must read reapable so the opt-in gc cleans it. An EMPTY document
    // is conservatively NOT reapable — never delete on ambiguity.
    #[test]
    fn has_only_stale_beacons_reaps_all_stale_but_never_fresh_or_empty() {
        let now = 10_000_000u64;
        let ttl = DEFAULT_PEER_FRESHNESS_TTL_MS;
        let fresh = beacon("/m/a/.airc", now - 1_000, "relay-a");
        let stale1 = beacon("/m/b/.airc", now - ttl - 1, "relay-b");
        let stale2 = beacon("/m/c/.airc", now - ttl - 1, "relay-c");

        assert!(
            !has_only_stale_beacons(&document(now, vec![fresh, stale1]), now, ttl),
            "one fresh beacon must keep the gist — never reap a live machine"
        );
        assert!(
            has_only_stale_beacons(&document(now, vec![stale2]), now, ttl),
            "every beacon past the TTL reads as reapable"
        );
        assert!(
            !has_only_stale_beacons(&document(now, vec![]), now, ttl),
            "an empty document is NOT reapable — never delete on ambiguity"
        );
    }

    // what this catches: `gc` dry-run reports the junk plan without
    // deleting; `gc --apply` removes ONLY the junk (unknown-user +
    // legacy) and leaves the real machine gist — the first-class
    // version of the manual cleanup that cleared 80 phantom gists off
    // a real account. Mutation check: dropping the apply delete-loop
    // leaves all 3 gists and `deleted` == 0.
    #[tokio::test]
    async fn gc_deletes_only_junk_on_apply_not_dry_run() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;

        seed(
            &gists,
            "real",
            "airc-account-mesh-registry.bigmama-joelt.json",
            &document(1, vec![]),
        );
        seed(
            &gists,
            "ci",
            "airc-account-mesh-registry.05c0fc93ce40-unknown-user.json",
            &document(1, vec![]),
        );
        seed(
            &gists,
            "legacy",
            "airc-account-mesh-registry.json",
            &document(1, vec![]),
        );

        // Dry run: plan only, nothing deleted, all 3 still present.
        let dry = store.gc(false).await.unwrap();
        assert_eq!(dry.to_delete, 2, "two junk gists planned for deletion");
        assert_eq!(dry.kept, 1, "the real machine gist is kept");
        assert_eq!(dry.deleted, 0, "dry run deletes nothing");
        assert!(!dry.applied);
        assert_eq!(store.list_registry_gists().await.unwrap().len(), 3);

        // Apply: junk gone, real machine gist survives.
        let applied = store.gc(true).await.unwrap();
        assert_eq!(applied.deleted, 2);
        assert_eq!(applied.kept, 1);
        assert!(applied.applied);
        let remaining = store.list_registry_gists().await.unwrap();
        assert_eq!(remaining.len(), 1, "only the real machine gist remains");
        assert_eq!(
            remaining[0].filename,
            "airc-account-mesh-registry.bigmama-joelt.json"
        );
    }

    // Production-shaped home + env unset → publish goes through
    // (on the in-memory gists), AND two ticks land on the SAME gist: one create,
    // then edit in place. Mutation check (find-or-update broken to
    // always-create): the second tick creates gist2 and the
    // create_count assert fails.
    #[tokio::test]
    async fn publish_creates_once_then_edits_same_gist() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;

        store.publish(&document(1_000, Vec::new())).await.unwrap();
        let tick_two = document(2_000, Vec::new());
        store.publish(&tick_two).await.unwrap();

        assert_eq!(
            creates(&gists),
            1,
            "same writer -> same gist, no duplicates"
        );
        assert!(
            gists
                .operations()
                .iter()
                .any(|line| line.starts_with("write gist1 ")),
            "second tick must edit the first gist in place: {:?}",
            gists.operations()
        );
        // The gist carries the latest document, under this
        // writer's stable filename marker.
        let stored: AccountRegistryDocument =
            serde_json::from_str(&gists.content("gist1", &writer_filename()).unwrap()).unwrap();
        assert_eq!(stored, tick_two);
        assert_eq!(gists.ids(), vec!["gist1".to_string()]);
    }

    #[tokio::test]
    async fn transient_edit_retains_sentinel_and_missing_gist_recreates() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;
        let doc = document(1_000, Vec::new());
        store.publish(&doc).await.unwrap();
        gists.refuse_writes(Some(WriteRefusal::ServerError));
        assert!(store.publish(&doc).await.is_err());
        assert_eq!(
            store
                .load_gist_id(&doc.mesh_identity)
                .await
                .unwrap()
                .as_deref(),
            Some("gist1")
        );
        gists.refuse_writes(None);
        store.publish(&doc).await.unwrap();
        assert_eq!(creates(&gists), 1);
        gists.delete("gist1").await.unwrap();
        // An unchanged document inside a third of the freshness TTL is not republished
        // (what stopped the Registry budget starving, the M5 2026-10-18), so the deletion
        // is not seen yet; once the window passes the next publish finds and recreates it.
        store.publish(&doc).await.unwrap();
        assert_eq!(creates(&gists), 1, "unchanged inside the window: skipped");
        store.age_out_last_publish();
        store.publish(&doc).await.unwrap();
        assert_eq!(creates(&gists), 2);
        assert_eq!(
            store
                .load_gist_id(&doc.mesh_identity)
                .await
                .unwrap()
                .as_deref(),
            Some("gist2")
        );
    }

    #[tokio::test]
    async fn throttled_write_preserves_typed_backoff_and_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;
        let doc = document(1_000, Vec::new());
        store.publish(&doc).await.unwrap();
        store.age_out_last_publish();
        gists.refuse_writes(Some(WriteRefusal::Throttled {
            retry_after_secs: 37,
        }));
        assert!(matches!(
            store.publish(&document(2_000, Vec::new())).await,
            Err(AccountRegistryError::RateLimited {
                retry_after_secs: 37,
                ..
            })
        ));
        assert_eq!(
            store
                .load_gist_id(&doc.mesh_identity)
                .await
                .unwrap()
                .as_deref(),
            Some("gist1")
        );
    }

    // PROLIFERATION PIN (card d793c242 item 2): when the local
    // sentinel is GONE (fresh events.sqlite — the rotated-identity
    // case that minted 5+ duplicate gists under joelteply), the
    // publisher re-finds its own gist by writer filename and
    // updates it instead of creating another. Mutation check:
    // removing the find step creates gist2 here.
    #[tokio::test]
    async fn sentinel_loss_refinds_own_gist_instead_of_creating() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());

        let first = store_at(&gists, &dir.path().join("db-a"), "/machine/prod/.airc").await;
        first.publish(&document(1_000, Vec::new())).await.unwrap();
        assert_eq!(creates(&gists), 1);

        // Same machine, same account gists — but a FRESH sqlite store,
        // so the gist-id sentinel is gone.
        let reborn = store_at(&gists, &dir.path().join("db-b"), "/machine/prod/.airc").await;
        let tick = document(2_000, Vec::new());
        reborn.publish(&tick).await.unwrap();

        assert_eq!(
            creates(&gists),
            1,
            "sentinel loss must NOT create a duplicate gist: {:?}",
            gists.operations()
        );
        assert!(
            gists
                .operations()
                .iter()
                .any(|line| line.starts_with("write gist1 ")),
            "the writer's existing gist must be adopted and edited: {:?}",
            gists.operations()
        );
        let stored: AccountRegistryDocument =
            serde_json::from_str(&gists.content("gist1", &writer_filename()).unwrap()).unwrap();
        assert_eq!(stored, tick);
    }

    // HERMETIC GATE, innermost layer (card d793c242 item 1): a
    // temp-rooted scope home refuses BOTH publish and refresh with
    // a loud, reasoned error — and no gist is touched. Mutation
    // check: removing the gate from publish/refresh makes the gist
    // log non-empty (and publish succeed), failing every assert.
    #[tokio::test]
    async fn temp_scope_home_never_touches_the_gists() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let scope_home = dir.path().join("scope/.airc");
        let store = store_at(
            &gists,
            &dir.path().join("db"),
            &scope_home.to_string_lossy(),
        )
        .await;

        let publish_error = store
            .publish(&document(1_000, Vec::new()))
            .await
            .expect_err("temp-rooted scope must refuse to publish");
        let message = publish_error.to_string();
        assert!(
            message.contains("HERMETIC GATE"),
            "loud refusal, got: {message}"
        );
        assert!(
            message.contains("temp-rooted"),
            "reason named, got: {message}"
        );

        let refresh_error = store
            .refresh(&mesh())
            .await
            .expect_err("temp-rooted scope must refuse to refresh");
        assert!(refresh_error.to_string().contains("HERMETIC GATE"));

        assert!(
            gists.operations().is_empty(),
            "no gist operation for a hermetic scope: {:?}",
            gists.operations()
        );
    }

    // Reader-side (card d793c242 item 3) through the REAL gh-store
    // refresh: documents from multiple writer gists merge with
    // freshest-beacon-per-peer, and temp-scoped phantom beacons in
    // old polluted documents are dropped.
    #[tokio::test]
    async fn refresh_merges_writer_gists_and_drops_temp_beacons() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;

        let shared = PeerId::new();
        // Both heartbeats are near-now (live peer): refresh prunes
        // beacons older than the freshness TTL, so the peer must be
        // fresh to survive — `fresh` is more recent than `stale` so
        // the freshest-wins dedup is still exercised.
        let stale = beacon_for(
            shared,
            "/machine/a/.airc",
            now() - 5_000,
            "https://stale.example.test",
        );
        let fresh = beacon_for(
            shared,
            "/machine/a/.airc",
            now() - 1_000,
            "https://fresh.example.test",
        );
        // Phantom is temp-scoped → dropped by the merge temp filter
        // before prune, so its heartbeat is irrelevant.
        let phantom = beacon(
            r"C:\Users\green\AppData\Local\Temp\tmp.YYavgmVUxz\.airc",
            9_000,
            "https://phantom.example.test",
        );

        // Legacy-filename gist (old writer) with a stale beacon +
        // a temp-scoped phantom; writer-keyed gist with the fresh
        // beacon.
        seed(
            &gists,
            "g1",
            "airc-account-mesh-registry.json",
            &document(2_000, vec![stale, phantom]),
        );
        seed(
            &gists,
            "g2",
            &writer_filename(),
            &document(6_000, vec![fresh.clone()]),
        );

        let merged = store
            .refresh(&mesh())
            .await
            .unwrap()
            .expect("documents must merge");

        assert_eq!(
            merged.peers.len(),
            1,
            "phantom dropped, shared peer deduped"
        );
        assert_eq!(merged.peers[0].peer_id(), shared);
        assert_eq!(
            merged.peers[0].endpoints, fresh.endpoints,
            "freshest beacon wins"
        );
    }

    // what this catches (Cormac on #1743, F3): one gist GitHub serves truncated (over 1 MB)
    // failing every refresh on the account; it is skipped and the others still merge.
    #[tokio::test]
    async fn an_oversized_gist_is_skipped_and_the_rest_merge() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;
        let peer = PeerId::new();
        let live = beacon_for(
            peer,
            "/machine/a/.airc",
            now() - 1_000,
            "https://live.example.test",
        );
        gists.seed_oversized("huge", REGISTRY_DESCRIPTION, "airc-mesh-huge.json");
        seed(
            &gists,
            "g1",
            &writer_filename(),
            &document(6_000, vec![live.clone()]),
        );

        let merged = store
            .refresh(&mesh())
            .await
            .expect("an oversized gist never fails the refresh")
            .expect("the readable document merges");

        assert_eq!(merged.peers.len(), 1);
        assert_eq!(merged.peers[0].peer_id(), peer);
    }

    // Card 4b6a0ffa item 1 (post-#1146 audit): refresh is a UNION
    // across per-machine writer gists, exactly as the module doc
    // promises — a peer present only in an OLDER writer's document
    // (with its endpoints) survives a refresh even when a newer
    // writer's document lacks it. Mutation check: reverting
    // `refresh` to pick the single newest document drops peer A
    // entirely and both asserts fail.
    #[tokio::test]
    async fn refresh_unions_peers_across_writer_gists_keeping_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;

        // Both live (near-now heartbeats) so neither is pruned by
        // the refresh freshness pass — the test is about the UNION
        // across writer gists, not freshness.
        let peer_a = beacon_for(
            PeerId::new(),
            "/machine/a/.airc",
            now() - 5_000,
            "https://machine-a.example.test",
        );
        let peer_b = beacon_for(
            PeerId::new(),
            "/machine/b/.airc",
            now() - 1_000,
            "https://machine-b.example.test",
        );

        // Older writer gist carries peer A (with endpoints); the
        // NEWER writer gist does not mention A at all.
        seed(
            &gists,
            "older-writer",
            "airc-account-mesh-registry.older-machine.json",
            &document(2_000, vec![peer_a.clone()]),
        );
        seed(
            &gists,
            "newer-writer",
            "airc-account-mesh-registry.newer-machine.json",
            &document(6_000, vec![peer_b.clone()]),
        );

        let merged = store
            .refresh(&mesh())
            .await
            .unwrap()
            .expect("documents must merge");

        assert_eq!(
            merged.peers.len(),
            2,
            "refresh must union per-machine documents, not pick the newest"
        );
        let merged_a = merged
            .peers
            .iter()
            .find(|peer| peer.peer_id() == peer_a.peer_id())
            .expect("peer A from the older writer must survive the merge");
        assert_eq!(
            merged_a.endpoints, peer_a.endpoints,
            "peer A's dialable endpoints must survive the merge"
        );
    }

    // what this catches: refresh PRUNES a peer whose freshest
    // surviving gist beacon is older than the freshness TTL (a dead
    // publisher whose gist was never cleaned) while keeping a live
    // peer — the stale-route orphan path. Mutation check: removing
    // the prune wiring in `refresh` keeps the dead peer and the
    // len/identity asserts fail.
    #[tokio::test]
    async fn refresh_prunes_stale_peer_keeping_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let gists = Arc::new(MemoryGists::default());
        let store = store_at(&gists, &dir.path().join("db"), "/machine/prod/.airc").await;

        let live = beacon_for(
            PeerId::new(),
            "/machine/live/.airc",
            now() - 30_000, // 30s old — well inside the TTL
            "https://live.example.test",
        );
        let dead = beacon_for(
            PeerId::new(),
            "/machine/dead/.airc",
            // Older than DEFAULT_PEER_FRESHNESS_TTL_MS (10min) — a
            // publisher that has been gone for an hour.
            now() - (DEFAULT_PEER_FRESHNESS_TTL_MS + 3_600_000),
            "https://dead.example.test",
        );
        seed(
            &gists,
            "live-writer",
            "airc-account-mesh-registry.live.json",
            &document(2_000, vec![live.clone()]),
        );
        seed(
            &gists,
            "dead-writer",
            "airc-account-mesh-registry.dead.json",
            &document(2_000, vec![dead.clone()]),
        );

        let merged = store
            .refresh(&mesh())
            .await
            .unwrap()
            .expect("documents must merge");

        assert_eq!(merged.peers.len(), 1, "the dead-route peer is pruned");
        assert_eq!(
            merged.peers[0].peer_id(),
            live.peer_id(),
            "only the live peer is enrolled"
        );
    }
}
