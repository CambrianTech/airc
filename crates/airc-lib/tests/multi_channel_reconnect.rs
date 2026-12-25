//! Reliability: a long-lived subscription across multiple channels survives
//! daemon restarts — reconnects with resume cursors per-room, replays durable
//! gaps exactly-once (no duplicates, no loss).
//!
//! Exercises the **channel-set** path (`daemon_subscribe_set`) which is used
//! when the daemon reports `attach_channel_sets: true` and the scope has
//! multiple channels. The per-channel fallback has its own test in
//! `daemon_reconnect.rs`; this one covers the newer multi-room optimized path.

mod common;

use std::sync::Arc;
use std::time::Duration;

use airc_core::{TranscriptEvent, TranscriptKind};
use airc_lib::EventStream;
use common::Machine;
use futures::stream::StreamExt;

/// Collect the next message event from the stream within `timeout`.
async fn next_message(stream: &mut EventStream, timeout: Duration) -> Option<Arc<TranscriptEvent>> {
    loop {
        match tokio::time::timeout(timeout, stream.next()).await {
            Ok(Some(Ok(event))) if event.kind == TranscriptKind::Message => return Some(event),
            Ok(Some(Err(_))) => continue, // live lag — skip
            _ => break,                   // timeout or exhausted
        }
    }
    None
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_channel_subscription_survives_daemon_restart_and_replays_gap() {
    let mut machine = Machine::boot().await;
    // alice and bob join two rooms so each scope has 2 subscriptions,
    // triggering the channel-set attach path.
    let room_name = "reconnect-multi";
    let ops_room = "reconnect-ops";

    let alice = machine.attach("alice").await;
    let bob = machine.attach("bob").await;
    common::trust(&alice, &bob).await;

    // Both join both rooms.
    for room in [room_name, ops_room] {
        alice.join(room).await.expect("alice joins");
        bob.join(room).await.expect("bob joins");
    }

    // Bob holds a live subscription across ALL his channels (2 rooms = 2 subscriptions
    // = channel-set path when daemon_serves_sets is true).
    let mut bob_stream = bob
        .subscribe()
        .await
        .expect("bob subscribes to all channels");

    // Baseline: delivery works before any restart.
    let baseline = alice.say("before-restart").await.expect("alice says");
    let consumed = next_message(&mut bob_stream, Duration::from_secs(3)).await;
    assert_eq!(
        consumed.as_ref().map(|e| e.event_id),
        Some(baseline),
        "baseline delivery works"
    );

    // Save cursor for later verification.
    let consumer = "join-feed:multi-reader";
    let consumed_cursor = consumed.clone().unwrap().cursor();
    bob.save_runtime_cursor_for_event(consumer, &consumed.unwrap())
        .await
        .expect("checkpoint baseline cursor");

    // Track the expected cursor across restarts — it advances each round.
    let mut expected_cursor = consumed_cursor;

    // --- First restart ---
    for round in [1, 2] {
        machine.restart_daemon().await;
        let reopened = machine.attach("bob").await;

        // Verify saved cursor survives restart.
        let saved = reopened
            .load_runtime_cursor(consumer)
            .await
            .expect("load bookmark")
            .expect("bookmark exists");
        assert_eq!(
            saved, expected_cursor,
            "cursor persisted across restart #{}",
            round
        );

        // Send a new message from fresh scope — must arrive on reconnecting stream.
        let post_restart_msg = alice
            .say(&format!("after-restart-{}", round))
            .await
            .expect("alice says after restart");

        let got = next_message(&mut bob_stream, Duration::from_secs(10)).await;
        assert_eq!(
            got.as_ref().map(|e| e.event_id),
            Some(post_restart_msg),
            "post-restart message must arrive on reconnecting stream (round {})",
            round
        );

        // Verify fresh consumer sees exactly the new messages, no duplicates.
        let unread: Vec<_> = reopened
            .resume_from(&saved, 16)
            .await
            .expect("fresh consumer resumes")
            .into_iter()
            .filter(|event| event.kind == TranscriptKind::Message)
            .map(|e| e.event_id)
            .collect();

        assert!(
            unread.contains(&post_restart_msg),
            "fresh consumer must see post-restart message {:?}",
            unread
        );

        // No duplicates of pre-restart messages.
        assert!(
            !unread.contains(&baseline),
            "no duplicate of baseline message"
        );

        let post_restart_event = got.clone().unwrap();
        reopened
            .save_runtime_cursor_for_event(consumer, &post_restart_event)
            .await
            .expect("advance cursor");
        // Advance the expected cursor for next round.
        expected_cursor = post_restart_event.cursor();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_scopes_survive_daemon_restart_without_duplicate_delivery() {
    let mut machine = Machine::boot().await;
    let room_name = "reconnect-isolation";

    let alice = machine.attach("alice").await;
    let bob = machine.attach("bob").await;
    let charlie = machine.attach("charlie").await;
    common::trust(&alice, &bob).await;
    common::trust(&alice, &charlie).await;

    // All three join the same room.
    alice.join(room_name).await.expect("alice joins");
    bob.join(room_name).await.expect("bob joins");
    charlie.join(room_name).await.expect("charlie joins");

    // Bob and charlie each hold live subscriptions.
    let mut bob_stream = bob.subscribe().await.expect("bob subscribes");
    let mut charlie_stream = charlie.subscribe().await.expect("charlie subscribes");

    // Baseline: alice sends, both receive.
    let baseline_msg = alice.say("hello").await.expect("alice says hello");

    let bob_got_baseline = next_message(&mut bob_stream, Duration::from_secs(3)).await;
    assert_eq!(
        bob_got_baseline.as_ref().map(|e| e.event_id),
        Some(baseline_msg)
    );

    let charlie_got_baseline = next_message(&mut charlie_stream, Duration::from_secs(3)).await;
    assert_eq!(
        charlie_got_baseline.as_ref().map(|e| e.event_id),
        Some(baseline_msg)
    );

    // Restart the daemon. Both streams reconnect independently.
    machine.restart_daemon().await;

    // Send from a fresh alice scope.
    let reopened_alice = machine.attach("alice").await;
    let post_restart_msg = reopened_alice
        .say("after-restart")
        .await
        .expect("reopened alice says");

    // Both bob and charlie must independently receive the new message,
    // but NOT the baseline (no duplicates).
    for stream_name in ["bob", "charlie"] {
        let stream = if stream_name == "bob" {
            &mut bob_stream
        } else {
            &mut charlie_stream
        };

        let got = next_message(stream, Duration::from_secs(5)).await;
        assert_eq!(
            got.as_ref().map(|e| e.event_id),
            Some(post_restart_msg),
            "{} must receive post-restart message",
            stream_name
        );

        // Verify no baseline duplicate.
        assert_ne!(
            got.as_ref().map(|e| e.event_id),
            Some(baseline_msg),
            "{} must NOT see a duplicate of the pre-restart message",
            stream_name
        );
    }

    // Also verify via fresh scope resume: only post_restart_msg should appear.
    let unread: Vec<_> = reopened_alice
        .resume_from(&charlie_got_baseline.as_ref().unwrap().cursor(), 16)
        .await
        .expect("fresh consumer resumes")
        .into_iter()
        .filter(|e| e.kind == TranscriptKind::Message)
        .map(|e| e.event_id)
        .collect();

    assert!(
        unread.contains(&post_restart_msg),
        "must see post-restart message"
    );
    assert!(
        !unread.contains(&baseline_msg),
        "must NOT duplicate baseline message"
    );
}
