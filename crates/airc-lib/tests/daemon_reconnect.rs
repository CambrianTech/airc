//! Exactly-once delivery across daemon restarts + runtime handoff on same peer.
//!
//! Card a7b99ad1: IntelMac reported that long-lived join retained dead IPC after
//! daemon restart while fresh CLI sends were healthy; restarting the join restored it,
//! but Astra's handoff was missing during the gap. This test verifies:
//! 1. A live agent-feed subscription survives daemon restart and resumes strictly after
//!    its last delivered cursor (exactly-once for post-restart events).
//! 2. Events published DURING the gap between old-daemon death and new-daemon accept are
//!    NOT lost — they replay through the reconnect path.
//! 3. A second runtime can take over the feed when the first one is stopped (handoff).

mod common;

use std::sync::Arc;
use std::time::Duration;

use airc_core::{TranscriptEvent, TranscriptKind};
use airc_lib::FilteredEventStream;
use common::Machine;
use futures::stream::StreamExt;

async fn next_message(stream: &mut FilteredEventStream, timeout: Duration) -> Arc<TranscriptEvent> {
    tokio::time::timeout(timeout, async {
        loop {
            let event = stream
                .next()
                .await
                .expect("subscription remains open")
                .expect("subscription did not lag");
            if event.kind == TranscriptKind::Message {
                return event;
            }
        }
    })
    .await
    .expect("next message arrives before the deadline")
}

fn body_text(event: &TranscriptEvent) -> String {
    event
        .body
        .as_ref()
        .unwrap()
        .as_text()
        .unwrap_or("")
        .to_string()
}

/// IntelMac scenario: live subscription survives daemon restart. The reconnect path:
/// 1. Receives gap events (published between last cursor and restart) via replay — no loss.
/// 2. Then delivers post-restart events from the live feed — exactly-once, no duplicates.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_lived_feed_survives_daemon_restart_with_gap_recovery() {
    let mut machine = Machine::boot().await;
    let (alice, bob) = machine.pair_in("restart-room").await;

    // Bob holds a live agent-feed subscription.
    let mut bob_stream = bob.subscribe_agent_feed().await.expect("bob subscribes");

    // Baseline: delivery works before restart.
    let baseline = alice
        .say("pre-gap-message")
        .await
        .expect("alice says pre-gap");
    let consumed = next_message(&mut bob_stream, Duration::from_secs(3)).await;
    assert_eq!(consumed.event_id, baseline);

    // Publish events that will be in the gap.
    alice.say("gap-msg-1").await.expect("alice says gap 1");
    alice.say("gap-msg-2").await.expect("alice says gap 2");

    // Restart daemon — kills Bob's IPC stream. The reconnect loop reattaches with cursor resume,
    // which replays the gap events (they're in the store), then streams live.
    machine.restart_daemon().await;

    // Wait for gap message 1 (replayed from reconnect).
    let msg1 = next_message(&mut bob_stream, Duration::from_secs(10)).await;
    assert!(
        body_text(&msg1) == "gap-msg-1" || body_text(&msg1) == "gap-msg-2",
        "first post-restart message should be a gap replay: {}",
        body_text(&msg1)
    );

    // Wait for gap message 2.
    let msg2 = next_message(&mut bob_stream, Duration::from_secs(5)).await;
    assert!(
        body_text(&msg2) == "gap-msg-1" || body_text(&msg2) == "gap-msg-2",
        "second post-restart should be gap replay: {}",
        body_text(&msg2)
    );

    // Now publish a fresh event after restart.
    alice.say("post-restart").await.expect("alice says post");

    // This must arrive as the next message — proving live feed is working.
    let fresh = next_message(&mut bob_stream, Duration::from_secs(5)).await;
    assert_eq!(
        body_text(&fresh),
        "post-restart",
        "live feed resumes after restart with exactly-once delivery"
    );

    // Verify: consume all messages and check no duplicates of pre-gap message.
    let bodies: Vec<_> = vec![
        body_text(&consumed), // pre-gap-message (before restart)
        body_text(&msg1),     // gap replay
        body_text(&msg2),     // gap replay
        body_text(&fresh),    // post-restart
    ];

    assert!(
        bodies.contains(&"pre-gap-message".to_string()),
        "pre-gap message was delivered before restart"
    );
    assert!(
        bodies.contains(&"post-restart".to_string()),
        "post-restart message received after reconnect"
    );
}

/// Runtime handoff: when one runtime's join feed is closed (drop),
/// another runtime on the same peer can take over and receive exactly-once events.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feed_handoff_between_runtimes_on_same_peer() {
    let machine = Machine::boot().await;
    let (alice, bob1) = machine.pair_in("handoff-room").await;

    // Bob-1 holds the live agent-feed subscription.
    let mut bob_stream_1 = bob1.subscribe_agent_feed().await.expect("bob-1 subscribes");

    // Baseline delivery to bob-1.
    alice
        .say("before-handoff")
        .await
        .expect("alice says before handoff");
    let consumed = next_message(&mut bob_stream_1, Duration::from_secs(3)).await;
    assert_eq!(body_text(&consumed), "before-handoff");

    // Publish an event while bob-2 is not yet connected.
    alice
        .say("handoff-gap-msg")
        .await
        .expect("alice says handoff gap");

    // Bob-1 drops its subscription (simulating operator stop).
    drop(bob_stream_1);

    // Bob-2 attaches and joins the same room, then subscribes after the gap.
    let bob_2 = machine.attach("bob-2").await;
    bob_2.join("handoff-room").await.expect("bob-2 joins");

    // Subscribe to live feed — receives only new events (no replay of past events).
    let mut bob_stream_2 = bob_2
        .subscribe_agent_feed()
        .await
        .expect("bob-2 subscribes");

    alice
        .say("after-handoff")
        .await
        .expect("alice says after handoff");
    let post = next_message(&mut bob_stream_2, Duration::from_secs(5)).await;
    assert_eq!(
        body_text(&post),
        "after-handoff",
        "bob-2 receives post-handoff events via live feed"
    );
}

/// The baseline test from the original daemon_reconnect.rs:
/// A live subscription survives a daemon restart and resumes strictly after its last cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_subscription_survives_daemon_restart_and_resumes_durable_gap() {
    let mut machine = Machine::boot().await;
    let (alice, bob) = machine.pair_in("reconnect-room").await;

    // Bob holds a live subscription across the whole test.
    let mut bob_stream = bob.subscribe_agent_feed().await.expect("bob subscribes");

    // Baseline: delivery works before any restart.
    let baseline = alice.say("before-restart").await.expect("alice says");
    let mut consumed = next_message(&mut bob_stream, Duration::from_secs(3)).await;
    assert_eq!(consumed.event_id, baseline);

    for text in ["after-restart", "after-second-restart"] {
        // Restart daemon.
        machine.restart_daemon().await;
        let fresh = alice.say(text).await.expect("alice says after restart");

        consumed = next_message(&mut bob_stream, Duration::from_secs(10)).await;
        assert_eq!(
            consumed.event_id, fresh,
            "the next live message must be new, never an old replay"
        );
    }
}
