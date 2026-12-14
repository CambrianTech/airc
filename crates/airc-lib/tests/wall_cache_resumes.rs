//! The wall is a cached projection, resumed strictly after its snapshot cursor —
//! the second instance of the work board's cache (2026-09-06: a from-zero wall
//! walk cost 27–128 s per read across the fleet, inside a 30 s deadline).
//!
//! What this catches: a wall read that stops snapshotting (the cache file never
//! appears), a resume that drops or duplicates posts across the snapshot seam, or
//! a corrupt snapshot served instead of rebuilt, or a snapshot whose cursor is past the log's tip
//! served stale.

mod common;

use airc_lib::Airc;
use common::Machine;

const CATEGORY: &str = "standing";

async fn publish(airc: &Airc, body: &str) {
    airc.publish_wall_post(CATEGORY.to_string(), body.to_string(), None)
        .await
        .expect("publish wall post");
}

async fn bodies(airc: &Airc, room: &airc_lib::Room) -> Vec<String> {
    let mut bodies: Vec<String> = airc
        .wall_posts_in(room, Some(CATEGORY))
        .await
        .expect("wall read")
        .into_iter()
        .map(|post| post.body)
        .collect();
    bodies.sort();
    bodies
}

#[tokio::test]
async fn the_wall_snapshots_and_resumes_across_its_cursor_without_gap_or_dup() {
    let machine = Machine::boot().await;
    let alice = machine.attach("alice").await;
    let room = alice.join("wall-room").await.expect("join");

    publish(&alice, "A").await;
    publish(&alice, "B").await;
    assert_eq!(
        bodies(&alice, &room).await,
        vec!["A".to_string(), "B".to_string()]
    );

    let snapshot = common::projection_cache::only_snapshot(&alice.home().join("wall-cache"));
    assert!(
        snapshot.is_file(),
        "the first read snapshots the wall at {}",
        snapshot.display()
    );
    let first = std::fs::read(&snapshot).expect("snapshot bytes");

    // A later post lands strictly after the snapshot cursor: the resume folds
    // it in (no gap) without re-adding the earlier ones (no dup), and the
    // snapshot advances.
    publish(&alice, "C").await;
    assert_eq!(
        bodies(&alice, &room).await,
        vec!["A".to_string(), "B".to_string(), "C".to_string()]
    );
    assert_ne!(
        std::fs::read(&snapshot).expect("snapshot bytes"),
        first,
        "the snapshot advanced"
    );

    // A corrupt snapshot is discarded and rebuilt, never served.
    std::fs::write(&snapshot, b"{ not json").expect("corrupt");
    assert_eq!(
        bodies(&alice, &room).await,
        vec!["A".to_string(), "B".to_string(), "C".to_string()]
    );
    assert!(
        std::fs::read(&snapshot).expect("bytes").starts_with(b"{\""),
        "rebuilt snapshot persisted"
    );

    // A snapshot whose cursor the log no longer agrees with (a wiped or rewound store leaves its
    // cursor past the tip) is rebuilt from the log and healed, never served stale.
    let mut cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).expect("bytes")).expect("decode");
    cache["cursor"]["lamport"] = serde_json::Value::from(u64::MAX);
    std::fs::write(&snapshot, serde_json::to_vec(&cache).expect("encode")).expect("rewind");
    assert_eq!(
        bodies(&alice, &room).await,
        vec!["A".to_string(), "B".to_string(), "C".to_string()]
    );
    let healed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).expect("bytes")).expect("decode");
    assert_ne!(
        healed["cursor"]["lamport"],
        serde_json::Value::from(u64::MAX)
    );
}
