use super::*;
use crate::subscriptions::{self, ChannelName, MeshIdentity, SubscriptionSet};
use airc_core::{Body, Headers, MentionTarget, TranscriptKind};
/// An agent whose last read was before every event a test appends: the scenario the
/// history tests model (an outage, a backlog, paging), stated as its read marker.
async fn fixture() -> (tempfile::TempDir, Airc, RoomId) {
    let (dir, airc, room) = fresh_agent().await;
    reset_read_marker(&airc).await;
    (dir, airc, room)
}
/// Put the agent's read marker back at the start (the marker itself only moves forward).
async fn reset_read_marker(airc: &Airc) {
    airc.read_from_start_for_test().await.unwrap();
}
/// An agent that has never read on this scope: no read marker.
async fn fresh_agent() -> (tempfile::TempDir, Airc, RoomId) {
    let dir = tempfile::TempDir::new().unwrap();
    let airc = Airc::open_with_wire_root_for_test(dir.path(), dir.path())
        .await
        .unwrap();
    let mut set = SubscriptionSet::empty();
    let name = ChannelName::new("delivery-test").unwrap();
    let room = set
        .subscribe_with_wire_root(dir.path(), &MeshIdentity::new("test"), name.clone())
        .unwrap()
        .room_id;
    set.set_default(name).unwrap();
    subscriptions::save(airc.coordinator_store_for_test(), &set)
        .await
        .unwrap();
    (dir, airc, room)
}
async fn append(airc: &Airc, room: RoomId, n: u64) {
    say(airc, room, n, &format!("event-{n}")).await;
}
/// Event `n` saying `text` to the whole room (target All).
async fn say(airc: &Airc, room: RoomId, n: u64, text: &str) {
    airc.append_event(TranscriptEvent {
        event_id: EventId::from_u128(n as u128),
        room_id: room,
        peer_id: airc.peer_id(),
        client_id: airc.client_id(),
        kind: TranscriptKind::Message,
        occurred_at_ms: n,
        lamport: n,
        target: MentionTarget::All,
        headers: Headers::new(),
        body: Some(Body::text(text)),
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    })
    .await
    .unwrap();
}
/// The live events a turn would show, by lamport.
fn lamports(turn: &AgentDeliveryTurn) -> Vec<u64> {
    turn.live_events().iter().map(|e| e.lamport).collect()
}
const WINDOW: AddressedWindow = AddressedWindow {
    candidates: 64,
    page: 8,
};
async fn summary(turn: &mut AgentDeliveryTurn, airc: &Airc) -> Option<HistorySummary> {
    let me = airc.addressee().await.unwrap();
    turn.history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, WINDOW)
        .await
        .unwrap()
}
fn counted(count: u64, oldest: u64, newest: u64) -> airc_core::HistoryCount {
    airc_core::HistoryCount {
        count,
        oldest_ms: Some(oldest),
        newest_ms: Some(newest),
        more: false,
        settlement: airc_core::Settlement::Settled,
    }
}
// what this catches: a native reattach counts only what arrived while detached,
// never re-counting what live delivery already showed, and keeps unsettled history.
#[tokio::test]
async fn native_attach_summarizes_only_the_detached_gap() {
    let (_dir, airc, room) = fixture().await;
    let first = airc
        .prepare_native_delivery("native", true, 64, 64)
        .await
        .unwrap();
    assert!(!first.has_history());
    first.acknowledge(0, true).await.unwrap();
    append(&airc, room, 1).await;
    let live = airc
        .prepare_native_delivery("native", false, 64, 64)
        .await
        .unwrap();
    assert_eq!(live.live_events()[0].lamport, 1);
    live.acknowledge(1, true).await.unwrap();
    append(&airc, room, 2).await;
    append(&airc, room, 3).await;
    let mut attached = airc
        .prepare_native_delivery("native", true, 64, 64)
        .await
        .unwrap();
    assert!(attached.live_events().is_empty());
    assert_eq!(
        summary(&mut attached, &airc)
            .await
            .unwrap()
            .counted
            .unwrap(),
        counted(2, 2, 3)
    );
    drop(attached); // summary not shown: it stays unsettled across reattach
    append(&airc, room, 4).await;
    let mut again = airc
        .prepare_native_delivery("native", true, 64, 64)
        .await
        .unwrap();
    assert_eq!(
        summary(&mut again, &airc)
            .await
            .unwrap()
            .counted
            .unwrap()
            .count,
        3
    );
    again.acknowledge(0, true).await.unwrap();
    append(&airc, room, 5).await;
    let fresh = airc
        .prepare_native_delivery("native", false, 64, 64)
        .await
        .unwrap();
    assert!(!fresh.has_history());
    assert_eq!(fresh.live_events()[0].lamport, 5);
}
// what this catches: card ba22c72c. A long backlog is counted by the store once,
// with its original times (header-routed, no event read); with no request
// addressed here, the store's addressee scan finds no candidate and the backlog
// settles on the turn that showed its count, never walking the ambient events;
// the count is never shown twice; only events newer than attachment deliver,
// across a restart.
#[tokio::test]
async fn backlog_is_counted_once_and_settles_when_searched() {
    let (dir, airc, room) = fixture().await;
    for n in 1..=4999 {
        append(&airc, room, n).await;
    }
    airc.append_event(TranscriptEvent {
        event_id: EventId::from_u128(5000),
        room_id: room,
        peer_id: airc.peer_id(),
        client_id: airc.client_id(),
        kind: TranscriptKind::Message,
        occurred_at_ms: 5000,
        lamport: 5000,
        target: MentionTarget::All,
        headers: Headers::from([("airc.test.hidden".to_string(), "1".to_string())]),
        body: Some(Body::text("hidden by its header")),
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    })
    .await
    .unwrap();
    let mut initial = airc
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert!(initial.live_events().is_empty());
    let found = summary(&mut initial, &airc).await.unwrap();
    // 5,000 events: the count stops at the cap, says "more", and its times are the newest it read.
    let cap = airc_core::HISTORY_COUNT_CAP;
    assert_eq!(
        found.counted.unwrap(),
        airc_core::HistoryCount {
            more: true,
            ..counted(cap, 5000 - cap + 1, 5000)
        }
    );
    assert!(found.addressed.is_empty());
    let routed = initial
        .history_summary(
            airc_core::HeaderFilter::Not(Box::new(airc_core::HeaderFilter::Has {
                key: "airc.test.hidden".into(),
            })),
            None,
            |_| true,
            &airc.addressee().await.unwrap(),
            WINDOW,
        )
        .await
        .unwrap()
        .unwrap();
    // The hidden event (5000) is routed out by its header: the newest counted is 4999. It is
    // still one of the newest `cap` rows the count reads, so one fewer is counted: the cap
    // bounds the rows read, and no older row is read to make the number up.
    let routed = routed.counted.unwrap();
    assert_eq!(
        (routed.count, routed.more, routed.newest_ms),
        (cap - 1, true, Some(4999)),
        "header-routed out of the count"
    );
    drop(initial); // output failed: the summary stays due
    append(&airc, room, 5001).await;
    let mut first = airc
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert!(first.has_history());
    assert_eq!(first.live_events()[0].lamport, 5001);
    assert!(summary(&mut first, &airc).await.unwrap().counted.is_some());
    first.acknowledge(1, true).await.unwrap();
    // One candidate scan covered the whole backlog: nothing is left to walk.
    let next = airc
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert!(!next.has_history(), "settled by one addressee scan");
    drop(next);
    assert!(airc
        .load_runtime_cursor("consumer")
        .await
        .unwrap()
        .is_none()); // legacy untouched
    let reopened = Airc::open_with_wire_root_for_test(dir.path(), dir.path())
        .await
        .unwrap();
    let mut settled = reopened
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert!(
        !settled.has_history(),
        "settled once the scan reached the start"
    );
    assert!(summary(&mut settled, &reopened).await.is_none());
    assert!(settled.is_empty());
    drop(settled);
    append(&reopened, room, 5002).await;
    let next = reopened
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert_eq!(next.live_events().len(), 1);
    assert_eq!(next.live_events()[0].lamport, 5002);
}
// what this catches: Codex's review of airc#1774. A count reads only the newest
// `HISTORY_COUNT_CAP` events of its range. When every one of those is routed out and an older
// event matches, the store answers "none counted, more below". Dropped as nothing, the turn
// settled its history with that older event never mentioned. It is kept, and shown once.
#[tokio::test]
async fn a_count_of_none_among_the_newest_rows_still_says_older_history_exists() {
    let (_dir, airc, room) = fixture().await;
    append(&airc, room, 1).await; // the older event the filter matches
    let cap = airc_core::HISTORY_COUNT_CAP;
    for n in 2..=cap + 1 {
        airc.append_event(TranscriptEvent {
            headers: Headers::from([("airc.test.hidden".to_string(), "1".to_string())]),
            ..TranscriptEvent {
                event_id: EventId::from_u128(n as u128),
                room_id: room,
                peer_id: airc.peer_id(),
                client_id: airc.client_id(),
                kind: TranscriptKind::Message,
                occurred_at_ms: n,
                lamport: n,
                target: MentionTarget::All,
                headers: Headers::new(),
                body: Some(Body::text("hidden by its header")),
                attachment: None,
                receipt: None,
                metadata: serde_json::Value::Null,
            }
        })
        .await
        .unwrap();
    }
    let me = airc.addressee().await.unwrap();
    let not_hidden = || {
        airc_core::HeaderFilter::Not(Box::new(airc_core::HeaderFilter::Has {
            key: "airc.test.hidden".into(),
        }))
    };
    let mut turn = airc
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    let found = turn
        .history_summary(not_hidden(), None, |_| true, &me, WINDOW)
        .await
        .unwrap()
        .unwrap();
    let count = found.counted.unwrap();
    assert_eq!(
        (count.count, count.more, count.newest_ms),
        (0, true, None),
        "none among the newest rows, and the range was not read whole"
    );
    assert!(!count.says_nothing());
    turn.acknowledge(0, true).await.unwrap();
    // Shown once: the next turn does not count again.
    let mut next = airc
        .prepare_agent_delivery("consumer", 64, 8)
        .await
        .unwrap();
    assert!(next
        .history_summary(not_hidden(), None, |_| true, &me, WINDOW)
        .await
        .unwrap()
        .is_none_or(|summary| summary.counted.is_none()));
}

fn request(airc: &Airc, room: RoomId, n: u64) -> TranscriptEvent {
    TranscriptEvent {
        event_id: EventId::from_u128(n as u128),
        room_id: room,
        peer_id: airc.peer_id(),
        client_id: airc.client_id(),
        kind: TranscriptKind::Message,
        occurred_at_ms: n,
        lamport: n,
        target: MentionTarget::Peer(airc.peer_id()),
        headers: Headers::new(),
        body: Some(Body::text(format!("request-{n}"))),
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    }
}
// what this catches (Codex on #1617): summary settlement never buries a direct
// request. 20 addressed pre-attach requests at a page of 8 show 8, 8, then 4,
// newest first, none lost or repeated; the range settles only after the last.
#[tokio::test]
async fn addressed_requests_page_across_turns_until_every_one_is_shown() {
    let (_dir, airc, room) = fixture().await;
    for n in 1..=20 {
        airc.append_event(request(&airc, room, n)).await.unwrap();
    }
    let mut pages = Vec::new();
    for turn_no in 0..3 {
        let mut turn = airc.prepare_agent_delivery("paged", 64, 8).await.unwrap();
        assert!(turn.has_history(), "turn {turn_no} still owes requests");
        let found = summary(&mut turn, &airc).await.unwrap();
        assert_eq!(found.counted.is_some(), turn_no == 0, "count shown once");
        pages.push(
            found
                .addressed
                .iter()
                .map(|e| e.lamport)
                .collect::<Vec<_>>(),
        );
        assert_eq!(found.addressed_complete, turn_no == 2);
        turn.acknowledge(0, true).await.unwrap();
    }
    assert_eq!(
        pages,
        vec![
            (13..=20).rev().collect::<Vec<_>>(),
            (5..=12).rev().collect(),
            (1..=4).rev().collect(),
        ]
    );
    let done = airc.prepare_agent_delivery("paged", 64, 8).await.unwrap();
    assert!(!done.has_history());
}
// what this catches (Codex on #1617): when a turn's candidate budget cannot
// cover the whole range, it never settles past a request it has not reached: an
// old request under 30 newer `@Codex` requests (store candidates, addressed to
// someone else) is shown on the turn that reaches it, and the history settles
// only after that.
#[tokio::test]
async fn an_incomplete_search_never_settles_past_an_unseen_request() {
    let (_dir, airc, room) = fixture().await;
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    for n in 2..=31 {
        say(&airc, room, n, "@Codex take this one").await;
    }
    let narrow = AddressedWindow {
        candidates: 10,
        page: 8,
    };
    let me = airc.addressee().await.unwrap();
    let mut shown = Vec::new();
    for turn_no in 0..4 {
        let mut turn = airc.prepare_agent_delivery("narrow", 64, 8).await.unwrap();
        assert!(
            turn.has_history(),
            "not settled before the request is shown"
        );
        let found = turn
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, narrow)
            .await
            .unwrap();
        if let Some(found) = &found {
            assert_eq!(
                found.addressed_complete,
                turn_no == 3,
                "never claims completeness early"
            );
            shown.extend(found.addressed.iter().map(|e| e.lamport));
        }
        turn.acknowledge(0, true).await.unwrap();
    }
    assert_eq!(shown, vec![1]);
    let done = airc.prepare_agent_delivery("narrow", 64, 8).await.unwrap();
    assert!(!done.has_history());
}
/// Walk summary turns on `consumer` until its history settles; every
/// addressed lamport shown, in order.
async fn walk(airc: &Airc, consumer: &str, window: AddressedWindow, attach: bool) -> Vec<u64> {
    let me = airc.addressee().await.unwrap();
    let mut shown = Vec::new();
    for turn_no in 0..64 {
        let mut turn = airc
            .prepare_native_delivery(consumer, attach && turn_no == 0, 64, 64)
            .await
            .unwrap();
        if !turn.has_history() {
            return shown;
        }
        if let Some(found) = turn
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, window)
            .await
            .unwrap()
        {
            shown.extend(found.addressed.iter().map(|e| e.lamport));
        }
        turn.acknowledge(0, true).await.unwrap();
    }
    panic!("history never settled");
}
// what this catches (Codex (a) on #1617): a request OLDER than the bounded
// candidate tail survives a reattach that is dropped and a process restart, and
// is still emitted.
#[tokio::test]
async fn an_old_request_beyond_the_tail_survives_a_dropped_reattach_and_restart() {
    let (dir, airc, room) = fixture().await;
    airc.prepare_native_delivery("old", true, 64, 64)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    for n in 2..=81 {
        append(&airc, room, n).await; // more than the 64-event candidate tail
    }
    drop(
        airc.prepare_native_delivery("old", true, 64, 64)
            .await
            .unwrap(),
    );
    drop(airc);
    let restarted = Airc::open_with_wire_root_for_test(dir.path(), dir.path())
        .await
        .unwrap();
    assert_eq!(walk(&restarted, "old", WINDOW, true).await, vec![1]);
}
// what this catches (Codex (b) on #1617): the addressed checkpoint moves only
// through the candidates a turn actually scanned; the unscanned rest stays
// unsettled (30 `@Codex` candidates, a budget of 10).
#[tokio::test]
async fn the_addressed_checkpoint_moves_only_through_scanned_ranges() {
    let (_dir, airc, room) = fixture().await;
    for n in 1..=30 {
        say(&airc, room, n, "@Codex take this one").await;
    }
    let narrow = AddressedWindow {
        candidates: 10,
        page: 8,
    };
    let mut turn = airc.prepare_agent_delivery("scan", 64, 8).await.unwrap();
    let start = turn.state.summarized.clone();
    let me = airc.addressee().await.unwrap();
    turn.history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, narrow)
        .await
        .unwrap();
    turn.acknowledge(0, true).await.unwrap();
    let next = airc.prepare_agent_delivery("scan", 64, 8).await.unwrap();
    assert_eq!(
        next.state.summarized, start,
        "nothing below the scan is settled"
    );
    let rest = &next.state.unsearched;
    assert_eq!(rest.len(), 1, "one range left");
    assert_eq!(rest[0].after, start, "nothing below the scan is settled");
    assert_eq!(rest[0].top.lamport, 21, "only 21..=30 were scanned");
    assert!(rest[0].top_exclusive);
    assert!(next.has_history());
}
// what this catches (Codex (c) on #1617): showing the ambient count once does
// not stop the addressed pages that follow it.
#[tokio::test]
async fn the_ambient_count_once_does_not_suppress_later_addressed_pages() {
    let (_dir, airc, room) = fixture().await;
    for n in 1..=12 {
        airc.append_event(request(&airc, room, n)).await.unwrap();
    }
    for n in 13..=20 {
        append(&airc, room, n).await;
    }
    let me = airc.addressee().await.unwrap();
    let mut seen = Vec::new();
    for turn_no in 0..2 {
        let mut turn = airc.prepare_agent_delivery("mixed", 64, 8).await.unwrap();
        let found = turn
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, WINDOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.counted.is_some(), turn_no == 0);
        seen.push(found.addressed.len());
        turn.acknowledge(0, true).await.unwrap();
    }
    assert_eq!(seen, vec![8, 4]);
}
// what this catches (Codex (d) on #1617): output before acknowledgment may
// replay after a crash and never skips: a page shown and then lost to a crash is
// shown again, and the next page follows it.
#[tokio::test]
async fn a_crash_after_output_replays_the_page_and_never_skips() {
    let (_dir, airc, room) = fixture().await;
    for n in 1..=12 {
        airc.append_event(request(&airc, room, n)).await.unwrap();
    }
    let page = |found: Option<HistorySummary>| -> Vec<u64> {
        found
            .map(|f| f.addressed.iter().map(|e| e.lamport).collect())
            .unwrap_or_default()
    };
    let mut crashed = airc.prepare_agent_delivery("crash", 64, 8).await.unwrap();
    let first = page(summary(&mut crashed, &airc).await);
    drop(crashed); // output written, process gone before acknowledge
    let mut replay = airc.prepare_agent_delivery("crash", 64, 8).await.unwrap();
    assert_eq!(page(summary(&mut replay, &airc).await), first, "replayed");
    replay.acknowledge(0, true).await.unwrap();
    let mut next = airc.prepare_agent_delivery("crash", 64, 8).await.unwrap();
    assert_eq!(page(summary(&mut next, &airc).await), vec![4, 3, 2, 1]);
    assert_eq!(first, (5..=12).rev().collect::<Vec<_>>());
}
// what this catches (Cormac on #1617): a request that arrives during a SECOND
// outage, while older addressed pages are still owed, is searched too and
// emitted exactly once, after the older obligations (FIFO over ranges); no
// shown request is emitted again.
#[tokio::test]
async fn a_request_from_a_second_outage_is_emitted_exactly_once() {
    let (_dir, airc, room) = fixture().await;
    for n in 1..=20 {
        airc.append_event(request(&airc, room, n)).await.unwrap();
    }
    let me = airc.addressee().await.unwrap();
    let mut shown = Vec::new();
    let mut first = airc
        .prepare_native_delivery("outages", true, 64, 64)
        .await
        .unwrap();
    let page = first
        .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, WINDOW)
        .await
        .unwrap()
        .unwrap();
    shown.extend(page.addressed.iter().map(|e| e.lamport));
    first.acknowledge(0, true).await.unwrap(); // one page shown, then detach
    airc.append_event(request(&airc, room, 21)).await.unwrap(); // second outage
    shown.extend(walk(&airc, "outages", WINDOW, true).await);
    let mut sorted = shown.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        (1..=21).collect::<Vec<_>>(),
        "every request once: {shown:?}"
    );
    assert_eq!(&shown[..8], (13..=20).rev().collect::<Vec<_>>().as_slice());
    assert_eq!(
        shown[20], 21,
        "the late request follows the older obligations: oldest range first"
    );
}

// what this catches (Cormac on #1617): at the scan cap, "reached the start" is
// read from the candidate scan itself. With --count 4096 and more than 4096
// candidates (`@Codex` requests, someone else's) below an exclusive top, the
// oldest event (a request to me) is still emitted, not settled unseen.
#[tokio::test]
async fn at_the_scan_cap_the_oldest_request_is_still_emitted() {
    let (_dir, airc, room) = fixture().await;
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    for n in 2..=8300 {
        say(&airc, room, n, "@Codex take this one").await;
    }
    let me = airc.addressee().await.unwrap();
    // At the cap, and (Codex) far above it: both clamp to one 4096-event scan.
    for (consumer, candidates) in [("capped", 4096), ("over-cap", 10_000)] {
        // Each consumer models the same condition: the agent last read before event 1.
        reset_read_marker(&airc).await;
        let window = AddressedWindow {
            candidates,
            page: 8,
        };
        // Turn 1 reads the newest 4096 (inclusive top); the rest of the range is
        // preserved as an exclusive unsearched range, never settled.
        let mut first = airc
            .prepare_native_delivery(consumer, false, 64, 64)
            .await
            .unwrap();
        first
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, window)
            .await
            .unwrap();
        first.acknowledge(0, true).await.unwrap();
        let after_first = airc
            .prepare_native_delivery(consumer, false, 64, 64)
            .await
            .unwrap();
        assert!(after_first.has_history(), "{consumer}: capped, not settled");
        let rest = &after_first.state.unsearched;
        assert_eq!(rest.len(), 1, "{consumer}");
        assert!(rest[0].top_exclusive, "{consumer}");
        assert_eq!(rest[0].top.lamport, 8300 - 4096 + 1, "{consumer}");
        drop(after_first);
        // Turn 2 hits the cap on that exclusive range; the request is still
        // emitted on a later turn, never settled unseen.
        assert_eq!(
            walk(&airc, consumer, window, false).await,
            vec![1],
            "{consumer}"
        );
    }
}

// what this catches (Codex on #1617): `live` is the delivery proof. A reattach
// after an outage that is dropped before any output leaves it where it was; the
// outage events are history, never marked delivered by the attach.
#[tokio::test]
async fn a_dropped_reattach_does_not_move_the_delivered_position() {
    let (_dir, airc, room) = fixture().await;
    airc.prepare_native_delivery("outage", true, 64, 64)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    append(&airc, room, 1).await;
    let live = airc
        .prepare_native_delivery("outage", false, 64, 64)
        .await
        .unwrap();
    assert_eq!(live.live_events()[0].lamport, 1);
    live.acknowledge(1, true).await.unwrap(); // delivered through 1
    append(&airc, room, 2).await; // the outage
    append(&airc, room, 3).await;
    let reattach = airc
        .prepare_native_delivery("outage", true, 64, 64)
        .await
        .unwrap();
    assert!(
        reattach.live_events().is_empty(),
        "2..3 are history, not live"
    );
    drop(reattach); // no output, no acknowledgment
    let after = airc
        .prepare_native_delivery("outage", false, 64, 64)
        .await
        .unwrap();
    assert_eq!(after.state.live.lamport, 1, "delivered is still 1");
    assert!(after.has_history(), "2..3 remain unsettled history");
    assert!(after.live_events().is_empty());
}
// what this catches (#1617 CI, red on 3 OSes): the history count and the
// addressed page apply the SAME self-echo rule as live delivery, translated by
// the store: an unstamped own send is left out, and a send stamped by another
// runtime on this shared client still counts.
#[tokio::test]
async fn history_applies_the_one_self_echo_rule_in_the_store() {
    let (_dir, airc, room) = fixture().await;
    let send = |n: u64, stamp: Option<&str>, target: MentionTarget| TranscriptEvent {
        event_id: EventId::from_u128(n as u128),
        room_id: room,
        peer_id: airc.peer_id(),
        client_id: airc.client_id(),
        kind: TranscriptKind::Message,
        occurred_at_ms: n,
        lamport: n,
        target,
        headers: stamp
            .map(|tag| {
                Headers::from([(
                    airc_core::headers::HEADER_AIRC_CLIENT.to_string(),
                    tag.to_string(),
                )])
            })
            .unwrap_or_default(),
        body: Some(Body::text(format!("send-{n}"))),
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    };
    let me_peer = MentionTarget::Peer(airc.peer_id());
    airc.append_event(send(1, None, MentionTarget::All))
        .await
        .unwrap();
    airc.append_event(send(2, Some("codex:other"), MentionTarget::All))
        .await
        .unwrap();
    airc.append_event(send(3, None, me_peer.clone()))
        .await
        .unwrap();
    airc.append_event(send(4, Some("codex:other"), me_peer))
        .await
        .unwrap();
    let mut turn = airc
        .prepare_agent_delivery("self-rule", 64, 8)
        .await
        .unwrap();
    let me = airc.addressee().await.unwrap();
    let own = airc_core::RuntimeSelf::new(airc.client_id(), None);
    let found = turn
        .history_summary(
            airc_core::HeaderFilter::Any,
            Some(&own),
            |_| true,
            &me,
            WINDOW,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.counted.unwrap().count,
        2,
        "the two other-runtime sends"
    );
    let lamports: Vec<_> = found.addressed.iter().map(|e| e.lamport).collect();
    assert_eq!(
        lamports,
        [4],
        "the own request is hidden, the other runtime's shown"
    );
    let everything = summary(&mut turn, &airc).await.unwrap();
    assert_eq!(everything.counted.unwrap().count, 4);
}
// what this catches (Codex on #1617): the summary watermark and the delivery
// proof are separate persisted fields. Settling a summary marks no live event
// delivered, and delivering live events marks no history summarized.
#[tokio::test]
async fn settling_a_summary_and_delivering_live_move_separate_watermarks() {
    let (_dir, airc, room) = fixture().await;
    append(&airc, room, 1).await;
    let first = airc.prepare_agent_delivery("marks", 64, 8).await.unwrap();
    let (summarized, live) = (first.state.summarized.clone(), first.state.live.clone());
    assert!(first.has_history());
    drop(first);
    append(&airc, room, 2).await;
    // Settle the summary but deliver nothing: live 2 stays undelivered.
    let mut settle = airc.prepare_agent_delivery("marks", 64, 8).await.unwrap();
    assert_eq!(settle.live_events()[0].lamport, 2);
    assert!(summary(&mut settle, &airc).await.is_some());
    settle.acknowledge(0, true).await.unwrap();
    let after_settle = airc.prepare_agent_delivery("marks", 64, 8).await.unwrap();
    assert!(!after_settle.has_history());
    assert_eq!(
        after_settle.state.live.lamport, live.lamport,
        "nothing delivered"
    );
    assert_eq!(after_settle.live_events()[0].lamport, 2, "live 2 still due");
    assert!(key(&after_settle.state.summarized) > key(&summarized));
    drop(after_settle);
    // A fresh consumer delivers live without settling: history stays due.
    let other = airc.prepare_agent_delivery("marks-2", 64, 8).await.unwrap();
    let summarized = other.state.summarized.clone();
    drop(other);
    append(&airc, room, 3).await;
    let deliver = airc.prepare_agent_delivery("marks-2", 64, 8).await.unwrap();
    assert_eq!(deliver.live_events()[0].lamport, 3);
    deliver.acknowledge(1, false).await.unwrap();
    let after_deliver = airc.prepare_agent_delivery("marks-2", 64, 8).await.unwrap();
    assert!(after_deliver.has_history(), "history still unsummarized");
    assert_eq!(after_deliver.state.summarized.lamport, summarized.lamport);
    assert_eq!(after_deliver.state.live.lamport, 3, "delivered");
    // The persisted key is unchanged, so rows written before the rename load.
    let row = airc
        .inner
        .store
        .get_scoped_state(SCOPE, "marks-2")
        .await
        .unwrap()
        .unwrap();
    assert!(row.value_json.contains("\"backlog\""));
}
// what this catches: output that failed before acknowledgment replays (at least once).
#[tokio::test]
async fn unacknowledged_output_replays() {
    let (_dir, airc, room) = fixture().await;
    airc.prepare_agent_delivery("one", 8, 1)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    append(&airc, room, 1).await;
    append(&airc, room, 2).await;
    let first = airc.prepare_agent_delivery("one", 8, 1).await.unwrap();
    assert!(first.has_pending(1));
    drop(first); // includes crash-after-output: at-least-once, not silent loss
    let replay = airc.prepare_agent_delivery("one", 8, 1).await.unwrap();
    assert_eq!(replay.live_events()[0].lamport, 1);
    replay.acknowledge(1, false).await.unwrap();
    let second = airc.prepare_agent_delivery("one", 8, 1).await.unwrap();
    assert_eq!(second.live_events()[0].lamport, 2);
}
#[tokio::test]
async fn aliases_share_ownership_and_a_concurrent_prepare_waits() {
    let (dir, airc, room) = fixture().await;
    append(&airc, room, 1).await;
    let turn = airc.prepare_agent_delivery("same", 8, 8).await.unwrap();
    assert!(try_lock(&dir.path().join("."), "same").is_err());
    // a second turn for the same consumer waits for the first, it neither fails nor proceeds
    let waiting = {
        let airc = airc.clone();
        tokio::spawn(async move { airc.prepare_agent_delivery("same", 8, 8).await.map(drop) })
    };
    assert!(try_lock(dir.path(), "different").is_ok());
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        assert!(try_lock(&alias, "same").is_err());
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agent_delivery::tests::lock_child",
            "--nocapture",
        ])
        .env("AIRC_DELIVERY_LOCK_TEST_HOME", dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        !waiting.is_finished(),
        "a second turn proceeded while the first held the lock"
    );
    drop(turn);
    waiting
        .await
        .unwrap()
        .expect("the waiting turn runs once the first ends");
    assert!(try_lock(dir.path(), "same").is_ok());
}
// what this catches: a consumer's delivery follows the rooms its scope is subscribed to. Its
// stored room list used to be compared and never rewritten, so one room joined (by this session
// or any other in the scope) refused every later turn of every consumer there, for good, and a
// hook's refusal is stderr the agent never sees (the M5's operator agent, deaf for a day,
// 2026-12-24). The decided reading: a room joined later is read from the consumer's own position
// on (its older events are history, a pull); a room left is no longer read.
#[tokio::test]
async fn a_room_joined_later_is_read_from_the_consumers_position_and_a_room_left_is_not_read() {
    let (dir, airc, room) = fixture().await;
    airc.prepare_agent_delivery("rooms", 8, 8)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    append(&airc, room, 5).await;
    let turn = airc.prepare_agent_delivery("rooms", 8, 8).await.unwrap();
    assert_eq!(lamports(&turn), [5]);
    turn.acknowledge(1, false).await.unwrap();

    let name = ChannelName::new("added-room").unwrap();
    let mut set = airc.subscription_set().await.unwrap();
    let added = set
        .subscribe_with_wire_root(dir.path(), &MeshIdentity::new("test"), name.clone())
        .unwrap()
        .room_id;
    subscriptions::save(airc.coordinator_store_for_test(), &set)
        .await
        .unwrap();
    append(&airc, added, 3).await; // older than this consumer's position: history
    append(&airc, added, 7).await;
    append(&airc, room, 8).await;
    let turn = airc.prepare_agent_delivery("rooms", 8, 8).await.unwrap();
    assert_eq!(lamports(&turn), [7, 8]);
    turn.acknowledge(2, false).await.unwrap();

    let mut set = airc.subscription_set().await.unwrap();
    assert!(set.unsubscribe(&name).is_some());
    subscriptions::save(airc.coordinator_store_for_test(), &set)
        .await
        .unwrap();
    append(&airc, added, 9).await;
    append(&airc, room, 10).await;
    let turn = airc.prepare_agent_delivery("rooms", 8, 8).await.unwrap();
    assert_eq!(lamports(&turn), [10]);
    turn.acknowledge(1, false).await.unwrap();
}
#[cfg(unix)]
#[tokio::test]
async fn dropping_turn_releases_lock_even_with_a_duplicated_descriptor() {
    let (dir, airc, _) = fixture().await;
    let turn = airc
        .prepare_agent_delivery("duplicated", 8, 8)
        .await
        .unwrap();
    let duplicate = turn._guard.0.try_clone().unwrap();
    assert!(try_lock(dir.path(), "duplicated").is_err());
    drop(turn);
    // The duplicate remains open: close-only ownership fails this assertion.
    let next = try_lock(dir.path(), "duplicated").unwrap();
    drop(duplicate);
    assert!(try_lock(dir.path(), "duplicated").is_err());
    drop(next);
    assert!(try_lock(dir.path(), "duplicated").is_ok());
}
#[test]
fn lock_child() {
    if let Some(home) = std::env::var_os("AIRC_DELIVERY_LOCK_TEST_HOME") {
        assert!(try_lock(Path::new(&home), "same").is_err());
    }
}
#[tokio::test]
async fn unknown_state_version_refuses_without_overwriting() {
    let (_dir, airc, _) = fixture().await;
    let turn = airc.prepare_agent_delivery("future", 8, 8).await.unwrap();
    let mut state = turn.state.clone();
    state.version = 99;
    drop(turn);
    persist(&airc, "future", &state).await.unwrap();
    assert!(airc.prepare_agent_delivery("future", 8, 8).await.is_err());
    let row = airc
        .inner
        .store
        .get_scoped_state(SCOPE, "future")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<State>(&row.value_json)
            .unwrap()
            .version,
        99
    );
}
// what this catches: a hook that never catches up. Paged oldest first, a consumer whose peers
// posted faster than its page read a three-day-old backlog nine events a call, and everything
// addressed to it that day stayed out of reach (a Claude Code session, 2026-10-29). Further
// behind than one turn can read, it re-attaches: the backlog is counted as history, nothing of
// it replays as live, the delivery proof `live` does not move past output never shown, and the
// next message is delivered live.
#[tokio::test]
async fn a_consumer_further_behind_than_a_turn_reattaches_at_the_present() {
    let (_dir, airc, room) = fixture().await;
    let first = airc.prepare_agent_delivery("hook", 4, 4).await.unwrap();
    let delivered = first.state.live.clone();
    first.acknowledge(0, true).await.unwrap();
    for n in 1..=10 {
        append(&airc, room, n).await;
    }
    let mut behind = airc.prepare_agent_delivery("hook", 4, 4).await.unwrap();
    assert!(
        behind.live_events().is_empty(),
        "the backlog never replays as live"
    );
    assert_eq!(
        summary(&mut behind, &airc).await.unwrap().counted.unwrap(),
        counted(10, 1, 10)
    );
    assert_eq!(
        behind.state.live, delivered,
        "the re-attach never advances the delivery proof"
    );
    behind.acknowledge(0, true).await.unwrap();
    append(&airc, room, 11).await;
    let present = airc.prepare_agent_delivery("hook", 4, 4).await.unwrap();
    assert_eq!(
        present.state.live, delivered,
        "nothing of the backlog was shown live, so nothing is marked delivered"
    );
    assert_eq!(
        present
            .live_events()
            .iter()
            .map(|e| e.lamport)
            .collect::<Vec<_>>(),
        vec![11]
    );
}
// what this catches (Codex on the addressee index): the store pre-filter keeps
// the exact Addressee semantics. A typed-target request, my name in another case
// and my shown id are shown; `@Codex` (a store candidate, someone else's) and my
// name mid-sentence are not, under a range of ambient events.
#[tokio::test]
async fn the_addressee_index_keeps_exact_addressing() {
    let (_dir, airc, room) = fixture().await;
    let name = airc.agent_name().to_uppercase();
    let shown = airc.peer_id().shown();
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    say(&airc, room, 2, &format!("@{name} please look")).await;
    say(&airc, room, 3, &format!(" ,@{shown} ping")).await;
    say(&airc, room, 4, "@Codex not for you").await;
    say(&airc, room, 5, &format!("ask @{name} later")).await;
    for n in 6..=200 {
        append(&airc, room, n).await;
    }
    assert_eq!(walk(&airc, "exact", WINDOW, false).await, vec![3, 2, 1]);
}
// what this catches (Codex on #1618): an addressed obligation survives output
// that is never acknowledged: a turn that showed the request is dropped, the
// consumer re-attaches, then the process restarts, and the request is shown
// each time until a turn acknowledges it.
#[tokio::test]
async fn a_request_shown_without_ack_survives_reattach_and_restart() {
    let (dir, airc, room) = fixture().await;
    airc.prepare_native_delivery("pending", true, 64, 64)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    for n in 2..=100 {
        append(&airc, room, n).await;
    }
    let addressed = |found: Option<HistorySummary>| -> Vec<u64> {
        found
            .map(|f| f.addressed.iter().map(|e| e.lamport).collect())
            .unwrap_or_default()
    };
    let mut first = airc
        .prepare_native_delivery("pending", true, 64, 64)
        .await
        .unwrap();
    assert_eq!(addressed(summary(&mut first, &airc).await), vec![1]);
    drop(first); // shown, never acknowledged
    let mut again = airc
        .prepare_native_delivery("pending", true, 64, 64)
        .await
        .unwrap();
    assert_eq!(
        addressed(summary(&mut again, &airc).await),
        vec![1],
        "a re-attach keeps it"
    );
    drop(again);
    drop(airc);
    let restarted = Airc::open_with_wire_root_for_test(dir.path(), dir.path())
        .await
        .unwrap();
    let mut after = restarted
        .prepare_native_delivery("pending", true, 64, 64)
        .await
        .unwrap();
    assert_eq!(
        addressed(summary(&mut after, &restarted).await),
        vec![1],
        "a restart keeps it"
    );
    after.acknowledge(0, true).await.unwrap();
    let done = restarted
        .prepare_native_delivery("pending", false, 64, 64)
        .await
        .unwrap();
    assert!(!done.has_history(), "acknowledged, it settles");
}
// what this catches (Codex on #1618): under sustained ambient traffic every poll
// re-attaches and appends a new unsearched range; when the flood per poll exceeds
// the candidate budget, an older request stayed below the newest range forever.
// With the store selecting candidates, the old request is shown on the first
// poll, and a request arriving mid-flood is shown on the very next poll.
#[tokio::test]
async fn an_old_request_is_shown_under_a_flood_before_every_poll() {
    let (_dir, airc, room) = fixture().await;
    airc.prepare_native_delivery("flood", true, 64, 64)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    let me = airc.addressee().await.unwrap();
    let mut n = 1;
    let mut late = None;
    let mut shown = Vec::new(); // (poll, lamport)
    for poll in 0..6 {
        // More than the candidate budget (64) and the scan limit, every poll.
        for _ in 0..200 {
            n += 1;
            append(&airc, room, n).await;
        }
        if poll == 3 {
            n += 1;
            airc.append_event(request(&airc, room, n)).await.unwrap();
            late = Some(n);
            for _ in 0..200 {
                n += 1;
                append(&airc, room, n).await;
            }
        }
        let mut turn = airc
            .prepare_native_delivery("flood", false, 64, 64)
            .await
            .unwrap();
        shown.extend(
            turn.live_events()
                .iter()
                .filter(|e| me.is_addressed(e))
                .map(|e| (poll, e.lamport)),
        );
        if let Some(found) = turn
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, WINDOW)
            .await
            .unwrap()
        {
            shown.extend(found.addressed.iter().map(|e| (poll, e.lamport)));
        }
        let live_end = turn.live_events().len();
        turn.acknowledge(live_end, true).await.unwrap();
    }
    assert_eq!(shown, vec![(0, 1), (3, late.unwrap())]);
}
// what this catches (Codex on #1618): starvation by NEW addressed traffic. With the
// newest range served first, every re-attach's fresh requests took the page and an older
// pending request R0 was never reached. Before every poll a flood arrives with three new
// requests and 200 ambient events (a re-attach each time) at a page of two: R0 is emitted by
// the second poll, and once the floods stop every request is emitted exactly once.
#[tokio::test]
async fn new_addressed_traffic_never_starves_an_older_pending_request() {
    let (_dir, airc, room) = fixture().await;
    airc.prepare_native_delivery("fifo", true, 64, 64)
        .await
        .unwrap()
        .acknowledge(0, true)
        .await
        .unwrap();
    airc.append_event(request(&airc, room, 1)).await.unwrap();
    let me = airc.addressee().await.unwrap();
    let small = AddressedWindow {
        candidates: 64,
        page: 2,
    };
    let mut n = 1;
    let mut requests = vec![1];
    let mut shown = Vec::new(); // (poll, lamport)
    for poll in 0..40 {
        if poll < 6 {
            for k in 0..203 {
                n += 1;
                if k % 70 == 0 {
                    airc.append_event(request(&airc, room, n)).await.unwrap();
                    requests.push(n);
                } else {
                    append(&airc, room, n).await;
                }
            }
        }
        let mut turn = airc
            .prepare_native_delivery("fifo", false, 64, 64)
            .await
            .unwrap();
        if poll >= 6 && !turn.has_history() {
            break;
        }
        shown.extend(
            turn.live_events()
                .iter()
                .filter(|e| me.is_addressed(e))
                .map(|e| (poll, e.lamport)),
        );
        if let Some(found) = turn
            .history_summary(airc_core::HeaderFilter::Any, None, |_| true, &me, small)
            .await
            .unwrap()
        {
            shown.extend(found.addressed.iter().map(|e| (poll, e.lamport)));
        }
        let live_end = turn.live_events().len();
        turn.acknowledge(live_end, true).await.unwrap();
    }
    let r0 = shown.iter().find(|(_, lamport)| *lamport == 1);
    assert!(
        r0.is_some_and(|(poll, _)| *poll <= 1),
        "R0 within two polls: {shown:?}"
    );
    let mut emitted: Vec<u64> = shown.iter().map(|(_, lamport)| *lamport).collect();
    emitted.sort_unstable();
    assert_eq!(emitted, requests, "every request exactly once: {shown:?}");
}

// what this catches: a new agent owing the whole history (Joel, 2026-11-01: "who the fuck is
// gonna want four year old messages as default behavior"), and the opposite failure, a DM sent
// before its first read never reaching it. It gets ONE newest-first page (a capped count of the
// rest), shown once; then only new events deliver.
#[tokio::test]
async fn an_agent_that_never_read_gets_one_page_then_the_present() {
    let (_dir, airc, room) = fresh_agent().await;
    for n in 1..=50 {
        append(&airc, room, n).await;
    }
    let mut first = airc
        .prepare_agent_delivery("session-a", 64, 8)
        .await
        .unwrap();
    assert!(first.live_events().is_empty());
    let shown = summary(&mut first, &airc)
        .await
        .expect("one page of history");
    assert_eq!(shown.counted.unwrap().count, 50);
    first.acknowledge(0, true).await.unwrap();
    let mut again = airc
        .prepare_agent_delivery("session-a", 64, 8)
        .await
        .unwrap();
    assert!(
        summary(&mut again, &airc).await.is_none(),
        "the page is shown once, the backlog never walked"
    );
    again.acknowledge(0, true).await.unwrap();
    append(&airc, room, 51).await;
    let next = airc
        .prepare_agent_delivery("session-a", 64, 8)
        .await
        .unwrap();
    assert_eq!(next.live_events()[0].lamport, 51);
}

// what this catches: every new Claude Code or Codex session reading as a stranger. A new
// session of the same agent continues from where the agent last read, like a chat client
// reopening at its read marker: what it already saw is neither replayed nor owed.
#[tokio::test]
async fn a_new_session_continues_from_the_agents_read_marker() {
    let (_dir, airc, room) = fresh_agent().await;
    let first = airc
        .prepare_agent_delivery("session-a", 64, 8)
        .await
        .unwrap();
    first.acknowledge(0, true).await.unwrap();
    append(&airc, room, 1).await;
    append(&airc, room, 2).await;
    let seen = airc
        .prepare_agent_delivery("session-a", 64, 8)
        .await
        .unwrap();
    assert_eq!(seen.live_events().len(), 2);
    seen.acknowledge(2, true).await.unwrap();
    append(&airc, room, 3).await;
    let mut other = airc
        .prepare_agent_delivery("session-b", 64, 8)
        .await
        .unwrap();
    let history = summary(&mut other, &airc).await;
    assert!(
        history
            .as_ref()
            .and_then(|h| h.counted.as_ref())
            .is_none_or(|c| c.count <= 1),
        "session b owes at most what arrived after the agent's marker"
    );
    other.acknowledge(0, true).await.unwrap();
    append(&airc, room, 4).await;
    let live = airc
        .prepare_agent_delivery("session-b", 64, 8)
        .await
        .unwrap();
    assert_eq!(live.live_events()[0].lamport, 4);
}

// what this catches: an upgrade leaving existing sessions owing their whole history. A row
// from before read markers (history reaching back to the start of time, its delivery
// positions stale because a hook killed at its timeout never acknowledged) gets one
// newest-first page, then the present.
#[tokio::test]
async fn a_legacy_session_gets_one_page_then_the_present() {
    let (_dir, airc, room) = fresh_agent().await;
    for n in 1..=25 {
        append(&airc, room, n).await;
    }
    let tip = airc.channel_latest_cursor(room).await.unwrap().unwrap();
    let channels = rooms(&airc).await.unwrap();
    let source = {
        let probe = airc.prepare_agent_delivery("probe", 64, 8).await.unwrap();
        let source = probe.state.source.clone();
        drop(probe);
        airc.inner
            .store
            .delete_scoped_state(SCOPE, "probe")
            .await
            .unwrap();
        airc.inner
            .store
            .delete_scoped_state(SCOPE, READ_MARKER)
            .await
            .unwrap();
        source
    };
    let at = |n: u64| TranscriptCursor {
        lamport: n,
        event_id: EventId::from_u128(n as u128),
    };
    // the legacy reader delivered through 20; the legacy owing session reaches back to zero
    for (name, live, summarized) in [
        ("legacy-reader", at(20), at(20)),
        ("legacy-owing", tip.clone(), zero()),
    ] {
        let state = State {
            version: 1,
            boundary: tip.clone(),
            summarized,
            live,
            rooms: channels.clone(),
            source: source.clone(),
            history_counted: false,
            unsearched: Vec::new(),
            starts_at_marker: false,
            one_page: false,
        };
        persist(&airc, name, &state).await.unwrap();
    }
    // one newest-first page, then nothing old is owed
    let mut once = airc
        .prepare_agent_delivery("legacy-owing", 64, 8)
        .await
        .unwrap();
    assert!(summary(&mut once, &airc).await.is_some(), "one page");
    once.acknowledge(0, true).await.unwrap();
    let mut again = airc
        .prepare_agent_delivery("legacy-owing", 64, 8)
        .await
        .unwrap();
    assert!(
        summary(&mut again, &airc).await.is_none(),
        "the backlog is never walked"
    );
}

// what this catches (airc#1689; Codex on airc#1690): a read marker in the form written before #1640
// made every `airc join` exit 1 and the forward-only advance could never replace it; it migrates once,
// and a second migrator that read the old bytes before the first migrated can never rewind an advance
// that landed in between (A and B read X; A migrates; the marker advances to Y; B's migration must not
// write X back). Anything else stays a refusal and read_marker never writes.
#[tokio::test]
async fn an_older_read_marker_migrates_once_and_a_stale_migrator_never_rewinds() {
    let (_dir, airc, _room) = fresh_agent().await;
    let older = TranscriptCursor {
        lamport: 663_005_511_549_344,
        event_id: EventId::from_u128(0x67af_ea96_54b9_43a8_b9e9_8724_d1b7_0193),
    };
    let write = |value_json: String| StoredScopedState {
        scope_key: SCOPE.into(),
        key: READ_MARKER.into(),
        value_json,
        version: 1,
        updated_at_ms: 0,
        updated_by: None,
    };
    let old_bytes = serde_json::to_string(&older).unwrap();
    airc.inner
        .store
        .set_scoped_state(write(old_bytes.clone()))
        .await
        .unwrap();
    assert!(
        read_marker(&airc).await.is_err(),
        "read_marker never migrates: it only reads"
    );
    // A migrates
    migrate_read_marker(&airc).await.unwrap();
    assert_eq!(
        read_marker(&airc).await.unwrap(),
        Some(older.clone()),
        "the older form now reads as the cursor it named"
    );
    // a delivery advances past it
    let later = TranscriptCursor {
        lamport: older.lamport + 10,
        event_id: older.event_id,
    };
    advance_read_marker(&airc, &later).await.unwrap();
    // B, holding the old bytes it read before A migrated, replaces only if they are still stored
    let stale = airc
        .inner
        .store
        .replace_scoped_state_if(write(encode_marker(&older)), &old_bytes)
        .await
        .unwrap();
    assert!(!stale, "a stale migrator does not replace");
    assert_eq!(
        read_marker(&airc).await.unwrap(),
        Some(later),
        "the advance stands"
    );
    // a marker of neither form is left for read_marker to refuse
    airc.inner
        .store
        .set_scoped_state(write("{\"stranger\":1}".into()))
        .await
        .unwrap();
    migrate_read_marker(&airc).await.unwrap();
    assert!(
        read_marker(&airc).await.is_err(),
        "a stranger is refused, never guessed"
    );
}
/// The lock as a non-blocking probe: which scope spellings share one lock, proven without waiting.
fn try_lock(home: &Path, consumer: &str) -> Result<DeliveryLock, AircError> {
    let file = lock_file(home, consumer)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(fail)?;
    Ok(DeliveryLock(file))
}
// what this catches (card bc947b16): a consumer shown messages addressed to it never told their
// senders. Acknowledging a turn that handed out addressed history answers each request from
// another peer with one receipt addressed back to that sender, keyed by the request's id; a
// turn that showed nothing (settle_history false) answers none.
#[tokio::test]
async fn acknowledging_shown_requests_sends_each_sender_a_read_receipt() {
    let (_dir, airc, room) = fixture().await;
    let sender = airc_core::PeerId::new();
    for n in 1..=3 {
        let mut asked = request(&airc, room, n);
        asked.peer_id = sender;
        airc.append_event(asked).await.unwrap();
    }
    let receipts = |airc: Airc| async move {
        let there = airc
            .room_by_name_or_channel("delivery-test", "read")
            .await
            .unwrap();
        let mut found: Vec<(String, MentionTarget)> = airc
            .page_recent_in(&there, 64)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == TranscriptKind::Receipt)
            .map(|event| {
                (
                    event.receipt_evidence().unwrap().event_id.to_string(),
                    event.target,
                )
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    };
    let mut unshown = airc
        .prepare_agent_delivery("receipts", 64, 8)
        .await
        .unwrap();
    summary(&mut unshown, &airc).await.unwrap();
    unshown.acknowledge(0, false).await.unwrap();
    assert!(
        receipts(airc.clone()).await.is_empty(),
        "nothing shown: no receipts"
    );
    let mut turn = airc
        .prepare_agent_delivery("receipts", 64, 8)
        .await
        .unwrap();
    assert_eq!(summary(&mut turn, &airc).await.unwrap().addressed.len(), 3);
    turn.acknowledge(0, true).await.unwrap();
    let mut expected: Vec<(String, MentionTarget)> = (1..=3)
        .map(|n| {
            (
                EventId::from_u128(n).to_string(),
                MentionTarget::Peer(sender),
            )
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(receipts(airc).await, expected);
}
