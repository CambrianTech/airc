//! A submission's artifact reaches a reviewer's node by itself (card 8b2c0118): two `Airc` scopes on separate homes
//! over loopback LAN; the publisher stores a patch and submits it, the reviewer's fetcher hears the submission and
//! fetches the bytes in pieces, verified against the typed reference. Fail closed: a peer this account does not own is
//! refused, and a revocation between pieces refuses the next.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use airc_blobs::{ContentAddressedStore, ContentHash, MediaRef};
use airc_lib::blob_fetch::FetchStats;
use airc_lib::work::{ClaimWorkCard, CreateWorkCard, SubmitWork};
use airc_lib::Airc;
use airc_store::TrustTier;
use airc_work::{GitObjectId, Priority, RepoId, SubmissionId};
use tempfile::TempDir;

struct Pair {
    _homes: (TempDir, TempDir),
    publisher: Airc,
    reviewer: Airc,
    room: airc_lib::room::Room,
}

async fn pair(room: &str, reviewer_tier: TrustTier) -> Pair {
    let homes = (
        TempDir::new().expect("publisher home"),
        TempDir::new().expect("reviewer home"),
    );
    let publisher = Airc::open(homes.0.path()).await.expect("publisher opens");
    let reviewer = Airc::open(homes.1.path()).await.expect("reviewer opens");
    publisher
        .add_peer(reviewer.peer_spec().parse().expect("spec"))
        .await
        .expect("publisher enrols reviewer");
    reviewer
        .add_peer(publisher.peer_spec().parse().expect("spec"))
        .await
        .expect("reviewer enrols publisher");
    airc_trust::set_tier(homes.0.path(), reviewer.peer_id(), reviewer_tier)
        .await
        .expect("reviewer's tier at the publisher");
    let joined = publisher.join(room).await.expect("publisher joins");
    reviewer.join(room).await.expect("reviewer joins");
    let addr = reviewer
        .listen_lan(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("reviewer listens");
    publisher
        .connect_lan(addr, reviewer.peer_id())
        .await
        .expect("publisher connects");
    Pair {
        _homes: homes,
        publisher,
        reviewer,
        room: joined,
    }
}

fn commit(c: char) -> GitObjectId {
    GitObjectId::new(c.to_string().repeat(40)).expect("commit")
}

/// The publisher stores `bytes` and submits them on a fresh card; the typed reference it published.
async fn submit(pair: &Pair, bytes: &[u8]) -> MediaRef {
    submit_as(&pair.publisher, &pair.room, bytes).await
}

async fn submit_as(publisher: &Airc, room: &airc_lib::room::Room, bytes: &[u8]) -> MediaRef {
    let store = publisher.blob_store().expect("publisher store");
    let hash = store.put(bytes).expect("publisher stores the patch");
    let artifact = MediaRef {
        hash,
        size_bytes: bytes.len() as u64,
        mime: Some("text/x-patch".into()),
    };
    let card_id = publisher
        .create_work_card(CreateWorkCard::new(
            RepoId::new("acme/widgets").expect("repo"),
            "a patch to review",
            Priority::P1,
        ))
        .await
        .expect("card");
    let claim_id = publisher
        .claim_work_card(ClaimWorkCard {
            card_id,
            ttl_ms: 600_000,
        })
        .await
        .expect("claim");
    publisher
        .submit_work_in(
            room,
            SubmitWork {
                submission_id: SubmissionId::new(),
                card_id,
                claim_id,
                instance: "blob-fetch".into(),
                base_sha: commit('a'),
                head: commit('c'),
                artifact: artifact.clone(),
            },
        )
        .await
        .expect("submission");
    artifact
}

/// Wait until the stats satisfy `done`, or fail the test after a generous guard (the wait itself is the watch).
async fn until(
    stats: &mut tokio::sync::watch::Receiver<FetchStats>,
    done: impl Fn(&FetchStats) -> bool,
) -> FetchStats {
    tokio::time::timeout(Duration::from_secs(30), stats.wait_for(|stats| done(stats)))
        .await
        .expect("test guard: the fetcher settled")
        .expect("fetcher alive")
        .clone()
}

// what this catches: the whole path, publisher store to reviewer store, both ways a want arises: a submission made
// before the fetcher started (the start scan) and one made while it runs (the live event). No command from anyone; it fetches the 24,489-byte patch in pieces, and stores bytes that verify against
// the typed reference; the publisher served every piece.
#[tokio::test(flavor = "multi_thread")]
async fn a_reviewer_node_fetches_a_submitted_patch_by_itself() {
    let pair = pair("blob-fetch-own-account", TrustTier::OwnAccount).await;
    let bytes: Vec<u8> = (0..24_489u32).map(|i| (i * 7 % 251) as u8).collect();
    let artifact = submit(&pair, &bytes).await;
    let serving = pair
        .publisher
        .start_blob_fetcher()
        .await
        .expect("publisher fetcher");
    let fetching = pair
        .reviewer
        .start_blob_fetcher()
        .await
        .expect("reviewer fetcher");
    let settled = until(&mut fetching.stats(), |stats| {
        stats.stored + stats.refused > 0
    })
    .await;
    assert_eq!((settled.stored, settled.refused), (1, 0), "{settled:?}");
    assert_eq!(settled.bytes_received, bytes.len() as u64);
    let held = pair
        .reviewer
        .blob_store()
        .expect("reviewer store")
        .get_verified(&artifact, artifact.size_bytes)
        .expect("verified");
    assert_eq!(held, bytes);
    // a submission made while the fetcher runs arrives on the live event stream, not the start scan
    let later: Vec<u8> = (0..5_000u32).map(|i| (i % 97) as u8).collect();
    let live = submit(&pair, &later).await;
    let settled = until(&mut fetching.stats(), |stats| {
        stats.stored + stats.refused > 1
    })
    .await;
    assert_eq!((settled.stored, settled.refused), (2, 0), "{settled:?}");
    let held = pair
        .reviewer
        .blob_store()
        .expect("reviewer store")
        .get_verified(&live, live.size_bytes)
        .expect("verified");
    assert_eq!(held, later);
    let served = serving.stats().borrow().clone();
    assert_eq!(
        served.bytes_served,
        (bytes.len() + later.len()) as u64,
        "{served:?}"
    );
    fetching.shutdown().await;
    serving.shutdown().await;
}

// what this catches: fail closed. An enrolled peer the account does not own (Friend or Untrusted) is refused, the
// want ends typed and counted, and nothing reaches its store.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_this_account_does_not_own_is_refused() {
    for tier in [TrustTier::Friend, TrustTier::Untrusted] {
        let pair = pair(&format!("blob-fetch-{tier:?}"), tier).await;
        let artifact = submit(&pair, b"a small patch").await;
        let serving = pair
            .publisher
            .start_blob_fetcher()
            .await
            .expect("publisher fetcher");
        let fetching = pair
            .reviewer
            .start_blob_fetcher()
            .await
            .expect("reviewer fetcher");
        let settled = until(&mut fetching.stats(), |stats| {
            stats.stored + stats.refused > 0
        })
        .await;
        assert_eq!(
            (settled.stored, settled.refused),
            (0, 1),
            "{tier:?}: {settled:?}"
        );
        assert!(
            !pair
                .reviewer
                .blob_store()
                .expect("store")
                .exists(&artifact.hash)
                .expect("exists"),
            "{tier:?}"
        );
        fetching.shutdown().await;
        serving.shutdown().await;
    }
}

// what this catches: trust is read on every piece, so revoking the reviewer after its first piece arrived refuses the
// next one, and the partial assembly is discarded rather than stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_between_pieces_refuses_the_next_and_stores_nothing() {
    let pair = pair("blob-fetch-revoked", TrustTier::OwnAccount).await;
    let bytes: Vec<u8> = (0..(8u32 << 20)).map(|i| (i % 253) as u8).collect();
    let artifact = submit(&pair, &bytes).await;
    let serving = pair
        .publisher
        .start_blob_fetcher()
        .await
        .expect("publisher fetcher");
    let fetching = pair
        .reviewer
        .start_blob_fetcher()
        .await
        .expect("reviewer fetcher");
    until(&mut fetching.stats(), |stats| stats.bytes_received > 0).await;
    airc_trust::set_tier(
        pair._homes.0.path(),
        pair.reviewer.peer_id(),
        TrustTier::Untrusted,
    )
    .await
    .expect("revoke");
    let settled = until(&mut fetching.stats(), |stats| {
        stats.stored + stats.refused > 0
    })
    .await;
    assert_eq!((settled.stored, settled.refused), (0, 1), "{settled:?}");
    assert!(settled.bytes_received < bytes.len() as u64, "{settled:?}");
    assert!(!pair
        .reviewer
        .blob_store()
        .expect("store")
        .exists(&ContentHash::from_bytes(&bytes))
        .expect("exists"));
    let _ = artifact;
    fetching.shutdown().await;
    serving.shutdown().await;
}

// what this catches: the way residents run. Each persona is its own scope attached to its node's daemon; a piece
// request addressed to the publisher's scope must pass the daemon's addressed switch both ways, and the holder must
// read the node's one trust store (wire_root), where the account's tiers live, not the scope's own empty home.
#[tokio::test(flavor = "multi_thread")]
async fn attached_scopes_fetch_through_their_daemon() {
    let machine = common::Machine::boot().await;
    machine.pin_identity("blob-fetch-attached").await;
    let (publisher, reviewer) = machine.pair_in("blob-fetch-attached").await;
    airc_trust::set_tier(
        machine.wire_root(),
        reviewer.peer_id(),
        TrustTier::OwnMachine,
    )
    .await
    .expect("reviewer's tier in the node's store");
    let room = publisher
        .subscriptions()
        .await
        .expect("subscriptions")
        .into_iter()
        .find(|subscription| subscription.name.as_str() == "blob-fetch-attached")
        .expect("the room")
        .as_room();
    let bytes: Vec<u8> = (0..24_489u32).map(|i| (i * 13 % 241) as u8).collect();
    let serving = publisher
        .start_blob_fetcher()
        .await
        .expect("publisher fetcher");
    let fetching = reviewer
        .start_blob_fetcher()
        .await
        .expect("reviewer fetcher");
    let artifact = submit_as(&publisher, &room, &bytes).await;
    let settled = until(&mut fetching.stats(), |stats| {
        stats.stored + stats.refused > 0
    })
    .await;
    assert_eq!((settled.stored, settled.refused), (1, 0), "{settled:?}");
    let held = reviewer
        .blob_store()
        .expect("reviewer store")
        .get_verified(&artifact, artifact.size_bytes)
        .expect("verified");
    assert_eq!(held, bytes);
    fetching.shutdown().await;
    serving.shutdown().await;
}
