//! Acceptance test 1 — no-gap cursor (§3.5, §11.1).
//!
//! A subscriber attaching mid-stream with a cursor receives EVERY event after
//! the cursor exactly once, including the replay→live seam, **including** the
//! case where a `Durable` event was evicted-pending from the ring (small ring
//! + delayed sink) — it must come from the sink, never be skipped.

mod common;

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;

use airc_bus::{Clock, Cursor, EventRouter, Filter, InMemoryDurableSink, RouterConfig, SeqSource};
use airc_core::RoomId;

use common::{durable, GatedSink};

/// Helper: drain `n` events from a stream with a timeout so a missed event
/// fails loud (a hang) rather than passing trivially. Items are `Arc<Envelope>`
/// — the zero-copy fan-out yields refcounted handles, not owned envelopes.
async fn take_n<S>(mut stream: S, n: usize) -> Vec<Arc<airc_bus::Envelope>>
where
    S: futures::Stream<Item = Arc<airc_bus::Envelope>> + Unpin,
{
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for an event — a gap/miss would hang here");
        out.push(next.expect("stream ended early — missing events"));
    }
    out
}

#[tokio::test]
async fn mid_stream_attach_sees_every_event_after_cursor_once() {
    let ch = RoomId::from_u128(0xabc);
    let owner = common::Owner::new(RouterConfig {
        ring_capacity: 1024,
        ..Default::default()
    });
    let r = &owner.router;

    // Publish 5 events; remember the cursor of the 2nd.
    let mut cursors = Vec::new();
    for i in 1..=5u128 {
        let seq = r.publish(durable(ch, i, &format!("m{i}"))).await.unwrap();
        cursors.push(Cursor::new(seq, airc_core::EventId::from_u128(i)));
    }
    let from = cursors[1]; // after the 2nd event

    // Attach mid-stream from `from`. Spawn live publishes that race the
    // attach/replay so the seam is genuinely exercised.
    let stream = r.subscribe(Filter::channel(ch), Some(from));
    futures::pin_mut!(stream);

    // Publish 3 more live, interleaved.
    for i in 6..=8u128 {
        r.publish(durable(ch, i, &format!("m{i}"))).await.unwrap();
    }

    // Expect events 3,4,5 (replay) + 6,7,8 (live) = 6 events, each once.
    let got = take_n(&mut stream, 6).await;
    let markers: Vec<u128> = got.iter().map(|e| e.event_id.0.as_u128()).collect();
    assert_eq!(
        markers,
        vec![3, 4, 5, 6, 7, 8],
        "every event strictly after the cursor, in order, exactly once"
    );

    // No-dup: assert no further event is immediately available (no replayed
    // event re-delivered as live).
    let extra = tokio::time::timeout(Duration::from_millis(200), stream.next()).await;
    assert!(extra.is_err(), "no duplicate at the seam");
}

#[tokio::test]
async fn evicted_pending_durable_is_served_from_sink_not_skipped() {
    // The §3.8 teeth: small ring + delayed sink. Events stay pinned (not
    // evictable) while the sink gate is shut; once opened, write-behind
    // persists + unpins, then capacity pressure evicts them from the ring.
    // A subscriber attaching from the very start must still get them — now
    // from the SINK, because the ring no longer holds them.
    let ch = RoomId::from_u128(0xeee);

    let backing = Arc::new(InMemoryDurableSink::new());
    let gated = Arc::new(GatedSink::new(backing.clone()));

    // Build a router with a TINY ring directly against the gated sink.
    let epoch_store = airc_bus::InMemoryEpochStore::new();
    let clock = airc_bus::ManualClock::new(1_700_000_000_000);
    let seq = Arc::new(SeqSource::start(&epoch_store));
    let r = EventRouter::new(
        RouterConfig {
            ring_capacity: 2, // tiny: forces eviction once unpinned
            ..Default::default()
        },
        Arc::new(clock) as Arc<dyn Clock>,
        seq,
        gated.clone(),
    );

    // Publish 6 durable events while the sink gate is SHUT. They fan out and
    // ring, but write-behind blocks on append → all 6 stay pinned in the ring
    // (the §3.8 floor: ring grows past capacity 2 rather than drop unpersisted
    // durables).
    for i in 1..=6u128 {
        r.publish(durable(ch, i, &format!("m{i}"))).await.unwrap();
    }
    assert_eq!(
        r.pinned_in_ring(ch),
        6,
        "all unpersisted durables are pinned — ring exceeds capacity (§3.8 floor)"
    );
    assert_eq!(r.ring_len(ch), 6, "ring held all 6 above its nominal 2");

    // Open the gate: write-behind drains, persists all 6, unpins them, and the
    // ring evicts down toward capacity. Wait until the sink has all 6 and the
    // ring has shrunk (the eviction we need for the test to mean something).
    gated.open();
    let mut waited = 0;
    while (backing.len(ch) < 6 || r.ring_len(ch) > 2) && waited < 5000 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        waited += 5;
    }
    assert_eq!(backing.len(ch), 6, "all durables persisted after gate open");
    assert!(
        r.ring_len(ch) <= 2,
        "ring evicted the now-persisted durables (so they are NOT in RAM)"
    );

    // Now attach from the beginning. The early events (1..=4) are gone from
    // the ring; they MUST be served from the sink. If the deep-replay leg were
    // removed (or the ring weren't authoritative-then-deep), they'd be skipped.
    let stream = r.subscribe(Filter::channel(ch), None);
    futures::pin_mut!(stream);
    let got = take_n(&mut stream, 6).await;
    let markers: Vec<u128> = got.iter().map(|e| e.event_id.0.as_u128()).collect();
    assert_eq!(
        markers,
        vec![1, 2, 3, 4, 5, 6],
        "evicted-pending durables come from the sink — none skipped (§3.8 no-gap)"
    );
}

// what this catches: a live request handle must not scan historical payloads;
// explicit resume must still replay the gap before joining the same live index.
#[tokio::test]
async fn exact_live_handles_skip_history_while_explicit_resume_keeps_it() {
    use airc_bus::DurableSink;
    use airc_core::HeaderFilter;
    let owner = common::Owner::new(RouterConfig::default());
    let room = RoomId::new();
    let historical = durable(room, 1, "old body");
    owner.sink.append(&historical).await.unwrap();
    let filter = Filter::channel(room).with_headers(HeaderFilter::Exact {
        key: "airc.correlation_id".into(),
        value: "wanted".into(),
    });
    let (live, _) = owner.router.subscribe_live_with_lag(filter.clone());
    futures::pin_mut!(live);
    let mut answer = durable(room, 2, "answer");
    answer
        .headers
        .insert("airc.correlation_id".into(), "wanted".into());
    owner.router.publish(answer).await.unwrap();
    assert_eq!(take_n(&mut live, 1).await[0].event_id.0.as_u128(), 2);
    assert_eq!(owner.sink.page_count(), 0);
    let replay = owner.router.subscribe(Filter::channel(room), None);
    futures::pin_mut!(replay);
    let events = take_n(&mut replay, 2).await;
    assert_eq!(
        events
            .iter()
            .map(|e| e.event_id.0.as_u128())
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(owner.sink.page_count(), 1);
}

/// A full persistence queue must reject before publishing to memory or readers.
/// Current-thread execution deliberately leaves the drain task unpolled until
/// after admission assertions: capacity one is deterministically exhausted.
#[tokio::test]
async fn saturated_publish_has_no_visible_state_and_can_retry() {
    use airc_bus::{BusError, InMemoryEpochStore, ManualClock, PublishIfNew};
    let backing = Arc::new(InMemoryDurableSink::new());
    let gated = Arc::new(GatedSink::new(backing.clone()));
    let r = EventRouter::new(
        RouterConfig {
            write_behind_buffer: 1,
            ..RouterConfig::default()
        },
        Arc::new(ManualClock::new(1)),
        Arc::new(SeqSource::start(&InMemoryEpochStore::new())),
        gated.clone(),
    );
    let ch = RoomId::new();
    let (live, _) = r.subscribe_live_with_lag(Filter::channel(ch));
    futures::pin_mut!(live);
    let (indexed, _) = r.subscribe_live_with_lag(Filter::channel(ch).with_headers(
        airc_core::HeaderFilter::Exact {
            key: "holder".into(),
            value: "indexed".into(),
        },
    ));
    r.publish(durable(ch, 1, "accepted").with_header("holder", "indexed"))
        .await
        .unwrap();
    // Same fixture verifies general + exact-header holder enumeration and the
    // deterministic current-thread admission queue before the writer runs.
    let retained = r.retention_snapshot();
    assert_eq!(retained.ring_entries_total, 1);
    assert_eq!(retained.ring_pinned_total, 1);
    assert_eq!(retained.write_behind_queued, 1);
    assert_eq!(retained.subscriber_queue_depth_total, 2);
    assert_eq!(retained.subscriber_queue_depth_max, 1);
    drop(indexed);
    assert_eq!(r.retention_snapshot().subscriber_queue_depth_total, 1);
    let before = r.head_cursor(ch);
    for marker in [2, 3] {
        let result = if marker == 2 {
            r.publish(durable(ch, marker, "rejected")).await.map(|_| ())
        } else {
            r.publish_if_new(durable(ch, marker, "rejected"))
                .await
                .map(|_| ())
        };
        assert!(matches!(result, Err(BusError::WriteBehindSaturated)));
    }
    assert_eq!(
        r.head_cursor(ch),
        before,
        "rejection must not advance the visible cursor"
    );
    assert_eq!(
        r.pinned_in_ring(ch),
        1,
        "only accepted event can occupy the ring"
    );
    assert_eq!(r.ring_len(ch), 1);
    assert_eq!(r.shed_count(), 2);
    assert_eq!(take_n(&mut live, 1).await[0].event_id.0.as_u128(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), live.next())
            .await
            .is_err(),
        "rejected events must not reach live readers"
    );
    let retained = r.retention_snapshot();
    assert_eq!(
        retained.write_behind_queued, 0,
        "in-flight gated batch is not a queue slot"
    );
    assert_eq!(retained.ring_pinned_total, 1);
    assert_eq!(retained.subscriber_queue_depth_total, 0);
    gated.open();
    for marker in [2, 3] {
        tokio::time::timeout(Duration::from_secs(5), async {
            while r.pinned_in_ring(ch) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(
                r.publish_if_new(durable(ch, marker, "retry"))
                    .await
                    .unwrap(),
                PublishIfNew::Published(_)
            ),
            "rejection must not poison deduplication"
        );
        assert_eq!(take_n(&mut live, 1).await[0].event_id.0.as_u128(), marker);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while r.pinned_in_ring(ch) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(backing.len(ch), 3);
}

// what this catches: a read of what the sink derives (the work board's rows) answered before the
// reader's own publish reached the sink, because the router writes behind its ring (a `work close`
// then read a board that still had the card open). `written` returns only once every durable
// publish before it is committed.
#[tokio::test]
async fn written_returns_only_once_every_earlier_publish_is_in_the_sink() {
    let ch = RoomId::from_u128(0x3a1);
    let backing = Arc::new(InMemoryDurableSink::new());
    let gated = Arc::new(GatedSink::new(backing.clone()));
    let epoch_store = airc_bus::InMemoryEpochStore::new();
    let clock = airc_bus::ManualClock::new(1_700_000_000_000);
    let r = Arc::new(EventRouter::new(
        RouterConfig::default(),
        Arc::new(clock) as Arc<dyn Clock>,
        Arc::new(SeqSource::start(&epoch_store)),
        gated.clone(),
    ));
    r.written().await.unwrap();
    r.publish(durable(ch, 1, "m1")).await.unwrap();
    let barrier = tokio::spawn({
        let r = r.clone();
        async move { r.written().await }
    });
    tokio::task::yield_now().await;
    assert!(
        !barrier.is_finished(),
        "nothing is committed while the sink is shut"
    );
    gated.open();
    barrier.await.unwrap().unwrap();
    assert_eq!(
        airc_bus::DurableSink::page(backing.as_ref(), ch, None, 8)
            .await
            .unwrap()
            .len(),
        1,
        "the publish is in the sink when the barrier returns"
    );
}
