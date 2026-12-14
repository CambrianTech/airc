use std::sync::Arc;

use airc_bus::envelope::{DeliveryClass, Kind};
use airc_bus::DurableSink;
use airc_core::{ClientId, PeerId};
use airc_work::{
    encode_work_event, BoardRecords, Touches, WorkBoardProjection, WorkCardId, WorkEvent,
};
use bytes::Bytes;

use super::*;
use crate::tests::{card_claimed, card_created, card_state_changed};

fn room() -> RoomId {
    RoomId::from_u128(0x0b0a)
}

/// A work event as the bus stores it, at `(1, counter)` in `ROOM`.
fn at(counter: u64, event: &WorkEvent) -> Envelope {
    let (headers, body) = encode_work_event(event).unwrap();
    let mut envelope = Envelope::new(
        room(),
        (PeerId::from_u128(2), ClientId::from_u128(3)),
        Kind::Event,
        DeliveryClass::Durable,
        Bytes::from(body.to_payload()),
    )
    .with_event_id(EventId::from_u128(0xe000 + u128::from(counter)));
    envelope.headers = headers;
    envelope.seq = Seq::new(1, counter);
    envelope.occurred_at_ms = event.occurred_at_ms();
    envelope
}

async fn sink() -> SqliteDurableSink {
    SqliteDurableSink::in_memory()
        .await
        .unwrap()
        .deriving(airc_store::Derivations::default().with(Arc::new(WorkRows::new(Arc::default()))))
}

async fn append(sink: &SqliteDurableSink, events: &[&Envelope]) {
    sink.append_batch(events).await.unwrap();
}

async fn cursor(sink: &SqliteDurableSink) -> RoomCursor {
    room_cursor(sink.fixture_connection(), room())
        .await
        .unwrap()
        .unwrap()
}

async fn rebuild(sink: &SqliteDurableSink, chunk: u64) {
    while WorkRows::rebuild_chunk(sink, room(), chunk).await.unwrap() == RowsState::Rebuilding {}
}

/// The rows equal the in-memory fold of `events` in owner order, for every record they touch.
async fn assert_rows_fold(sink: &SqliteDurableSink, events: &[&Envelope]) {
    let mut ordered = events.to_vec();
    ordered.sort_by_key(|e| Position::of(e));
    let mut memory = WorkBoardProjection::new();
    let mut touched = Touches::default();
    for envelope in ordered {
        let body = Body::from_payload(&envelope.payload).ok();
        let work = decode_work_source(WorkSource {
            event_id: envelope.event_id,
            peer_id: envelope.from.0,
            headers: &envelope.headers,
            body: body.as_ref(),
        })
        .unwrap();
        touched.extend(work.touches());
        fold(&mut memory, &work).await.unwrap();
    }
    assert_eq!(
        BoardRows::new(sink.fixture_connection(), room())
            .load(&touched)
            .await
            .unwrap(),
        memory.load(&touched).await.unwrap()
    );
}

// what this catches: a room's rows starting from its newest event instead of its log (a room never
// derived must rebuild before any append folds into it), or never going live.
#[tokio::test]
async fn a_room_rebuilds_from_its_log_then_folds_live() {
    let card = WorkCardId::from_u128(0xca1);
    let (created, claimed) = (
        at(1, &card_created(card)),
        at(2, &card_claimed(card, 7, 2, 1500)),
    );
    let sink = sink().await;
    append(&sink, &[&created]).await;
    assert_eq!(cursor(&sink).await, RoomCursor::RESTART);
    append(&sink, &[&claimed]).await;
    assert_eq!(cursor(&sink).await.state, RowsState::Rebuilding);
    rebuild(&sink, 1).await;
    assert_eq!(
        cursor(&sink).await,
        RoomCursor {
            through: Some(Position::of(&claimed)),
            state: RowsState::Live,
        }
    );
    let changed = at(3, &card_state_changed(card));
    append(&sink, &[&changed]).await;
    assert_eq!(cursor(&sink).await.through, Some(Position::of(&changed)));
    assert_rows_fold(&sink, &[&created, &claimed, &changed]).await;
}

// what this catches: a late event (behind the cursor) dropped from live rows, or a rebuild resuming
// past it: the room restarts from nothing and its rows equal the whole log folded in owner order.
#[tokio::test]
async fn a_late_event_restarts_the_rebuild_and_the_rows_hold_it() {
    let card = WorkCardId::from_u128(0xca2);
    let created = at(1, &card_created(card));
    let changed = at(3, &card_state_changed(card));
    let sink = sink().await;
    append(&sink, &[&created, &changed]).await;
    rebuild(&sink, 10).await;
    assert_eq!(cursor(&sink).await.state, RowsState::Live);
    let late = at(2, &card_claimed(card, 7, 2, 1500));
    append(&sink, &[&late]).await;
    assert_eq!(cursor(&sink).await, RoomCursor::RESTART);
    rebuild(&sink, 1).await;
    assert_rows_fold(&sink, &[&created, &late, &changed]).await;
}

// what this catches: an append arriving between rebuild chunks lost (the rebuild must reach it) or
// folded twice (appends leave a rebuilding room to the rebuild); a late one mid-rebuild restarts.
#[tokio::test]
async fn appends_between_rebuild_chunks_are_held_once() {
    let card = WorkCardId::from_u128(0xca3);
    let created = at(1, &card_created(card));
    let claimed = at(3, &card_claimed(card, 7, 2, 1500));
    let sink = sink().await;
    append(&sink, &[&created, &claimed]).await;
    assert_eq!(
        WorkRows::rebuild_chunk(&sink, room(), 2).await.unwrap(),
        RowsState::Rebuilding,
        "a full chunk has not seen the tip"
    );
    assert_eq!(cursor(&sink).await.through, Some(Position::of(&claimed)));
    let ahead = at(4, &card_state_changed(card));
    append(&sink, &[&ahead]).await;
    assert_eq!(
        cursor(&sink).await.through,
        Some(Position::of(&claimed)),
        "an event ahead of the rebuild is left to it"
    );
    let late = at(2, &card_claimed(card, 8, 2, 1400));
    append(&sink, &[&late]).await;
    assert_eq!(cursor(&sink).await, RoomCursor::RESTART);
    rebuild(&sink, 1).await;
    assert_rows_fold(&sink, &[&created, &late, &claimed, &ahead]).await;
}

/// A derivation after the work rows that refuses every append.
struct Refusing;

#[derive(Debug, thiserror::Error)]
#[error("refused")]
struct Refused;

#[async_trait]
impl AppendDerivation for Refusing {
    async fn derive(
        &self,
        _txn: &DatabaseTransaction,
        _inserted: &[&Envelope],
    ) -> Result<(), DerivationError> {
        Err(Box::new(Refused))
    }
}

// what this catches: a failed append leaving part of a fold behind: every record it wrote, and the
// cursor it advanced, roll back with the event (Codex on #1731: rollback with the watermark).
#[tokio::test]
async fn a_refused_append_rolls_back_every_record_and_the_cursor() {
    let card = WorkCardId::from_u128(0xca4);
    let created = at(1, &card_created(card));
    let live = sink().await;
    append(&live, &[&created]).await;
    rebuild(&live, 10).await;
    let before = cursor(&live).await;
    let refusing = live.deriving(
        airc_store::Derivations::default()
            .with(Arc::new(WorkRows::new(Arc::default())))
            .with(Arc::new(Refusing)),
    );
    let claimed = at(2, &card_claimed(card, 7, 2, 1500));
    assert!(refusing.append_batch(&[&claimed]).await.is_err());
    assert_eq!(cursor(&refusing).await, before);
    assert_rows_fold(&refusing, &[&created]).await;
}

// what this catches: the cursor or its state lost across a restart: a reopened store resumes the
// room live where it stood, and folds the next event onto the rows it kept.
#[tokio::test]
async fn the_rows_and_cursor_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let open = || async {
        SqliteDurableSink::open_path(&path).await.unwrap().deriving(
            airc_store::Derivations::default().with(Arc::new(WorkRows::new(Arc::default()))),
        )
    };
    let card = WorkCardId::from_u128(0xca5);
    let created = at(1, &card_created(card));
    let first = open().await;
    append(&first, &[&created]).await;
    rebuild(&first, 10).await;
    let held = cursor(&first).await;
    drop(first);
    let reopened = open().await;
    assert_eq!(cursor(&reopened).await, held);
    let claimed = at(2, &card_claimed(card, 7, 2, 1500));
    append(&reopened, &[&claimed]).await;
    assert_eq!(
        cursor(&reopened).await.through,
        Some(Position::of(&claimed))
    );
    assert_rows_fold(&reopened, &[&created, &claimed]).await;
}

// what this catches: a room left rebuilding with no one to rebuild it (the derivation's wake lost,
// or the driver listing rooms before the append that woke it committed). The driver alone takes a
// new room live, and live again after a late event.
#[tokio::test]
async fn the_driver_rebuilds_every_room_the_derivation_leaves_rebuilding() {
    let wake = Arc::new(tokio::sync::Notify::new());
    let sink =
        Arc::new(SqliteDurableSink::in_memory().await.unwrap().deriving(
            airc_store::Derivations::default().with(Arc::new(WorkRows::new(wake.clone()))),
        ));
    let driver = tokio::spawn(crate::rebuild_rooms(sink.clone(), wake));
    let live = async |sink: &SqliteDurableSink| {
        for _ in 0..400 {
            if cursor(sink).await.state == RowsState::Live {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the room never went live");
    };
    let card = WorkCardId::from_u128(0xca6);
    let (created, changed) = (at(1, &card_created(card)), at(3, &card_state_changed(card)));
    append(&sink, &[&created, &changed]).await;
    live(&sink).await;
    let late = at(2, &card_claimed(card, 7, 2, 1500));
    append(&sink, &[&late]).await;
    live(&sink).await;
    assert_rows_fold(&sink, &[&created, &late, &changed]).await;
    driver.abort();
}

// what this catches: a board read from rows that differs from the log's fold (a kind left out of
// the wire form, history out of order), or rows served while rebuilding.
#[tokio::test]
async fn a_board_read_from_rows_equals_the_fold_of_its_log() {
    let card = WorkCardId::from_u128(0xca7);
    let events = [
        at(1, &card_created(card)),
        at(2, &card_claimed(card, 7, 2, 1500)),
        at(3, &card_state_changed(card)),
    ];
    let sink = sink().await;
    let read = async |sink: &SqliteDurableSink| {
        sink.snapshot(async |txn: &DatabaseTransaction| {
            crate::read_board_rows(txn, room())
                .await
                .map_err(|error| Box::new(error) as DerivationError)
        })
        .await
        .unwrap()
    };
    append(&sink, &events.iter().collect::<Vec<_>>()).await;
    assert_eq!(read(&sink).await, crate::BoardRead::Rebuilding);
    rebuild(&sink, 2).await;
    let crate::BoardRead::Live(bytes) = read(&sink).await else {
        panic!("a rebuilt room reads live");
    };
    let mut memory = WorkBoardProjection::new();
    for envelope in &events {
        let body = Body::from_payload(&envelope.payload).ok();
        let work = decode_work_source(WorkSource {
            event_id: envelope.event_id,
            peer_id: envelope.from.0,
            headers: &envelope.headers,
            body: body.as_ref(),
        })
        .unwrap();
        fold(&mut memory, &work).await.unwrap();
    }
    assert_eq!(
        serde_json::to_value(crate::board_from_rows(&bytes).unwrap().snapshot()).unwrap(),
        serde_json::to_value(memory.snapshot()).unwrap()
    );
}

// what this catches: a listing that plans a temp B-tree sort (every matching card sorted per read)
// instead of an ordered walk of the listing index, or a merged page out of index order, or counts
// that cover only the page.
#[tokio::test]
async fn a_listing_walks_its_index_per_state_and_counts_every_card() {
    let sink = sink().await;
    let (a, b, c) = (
        WorkCardId::from_u128(0xa1),
        WorkCardId::from_u128(0xa2),
        WorkCardId::from_u128(0xa3),
    );
    let events = [
        at(1, &card_created(a)),
        at(2, &card_created(b)),
        at(3, &card_created(c)),
        at(4, &card_state_changed(b)),
    ];
    append(&sink, &events.iter().collect::<Vec<_>>()).await;
    rebuild(&sink, 16).await;
    let states = [airc_work::CardState::Open, airc_work::CardState::Review];
    let listing = sink
        .snapshot(async |txn: &DatabaseTransaction| {
            crate::list_cards(txn, room(), &states, 2)
                .await
                .map_err(|error| Box::new(error) as DerivationError)
        })
        .await
        .unwrap();
    let crate::CardListing::Live { cards, counts } = listing else {
        panic!("a rebuilt room lists live");
    };
    assert_eq!(cards.len(), 2);
    let total: u64 = counts.iter().map(|(_, n)| n).sum();
    assert_eq!(total, 3);
    for state in states {
        let plan = sink
            .fixture_query_plan(sea_orm::QueryTrait::build(
                &crate::state_seek(room(), state, 2),
                sea_orm::DbBackend::Sqlite,
            ))
            .await
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_work_cards_listing")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }
}

/// `event` as a detached scope's store holds it: a transcript in the `events` log.
fn detached(event_id: EventId, event: &WorkEvent) -> airc_core::TranscriptEvent {
    let (headers, body) = encode_work_event(event).unwrap();
    airc_core::TranscriptEvent {
        event_id,
        room_id: room(),
        peer_id: PeerId::from_u128(2),
        client_id: ClientId::from_u128(3),
        kind: airc_core::TranscriptKind::System,
        occurred_at_ms: event.occurred_at_ms(),
        lamport: 1,
        target: airc_core::MentionTarget::All,
        headers,
        body: Some(body),
        attachment: None,
        receipt: None,
        metadata: serde_json::Value::Null,
    }
}

fn card_ids(board: &WorkBoardProjection) -> Vec<WorkCardId> {
    let mut ids: Vec<WorkCardId> = board
        .snapshot()
        .cards
        .into_iter()
        .map(|card| card.card_id)
        .collect();
    ids.sort();
    ids
}

// what this catches (#1731, the two logs): rows that take a detached scope's work (the `events` log a
// scope with no daemon writes, which an attached board never showed), rows that fold an event twice
// when both logs hold it, or a restart that changes either. An attached board holds the bus log's
// cards and a detached board its own log's, as before the rows.
#[tokio::test]
async fn the_rows_hold_the_bus_log_alone_and_both_boards_keep_their_visibility_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let open = async || {
        SqliteDurableSink::open_path(&path).await.unwrap().deriving(
            airc_store::Derivations::default().with(Arc::new(WorkRows::new(Arc::default()))),
        )
    };
    let (both, detached_only) = (WorkCardId::from_u128(0xd1), WorkCardId::from_u128(0xd2));
    let in_both = at(1, &card_created(both));
    let store = airc_store::SqliteEventStore::open_path(&path)
        .await
        .unwrap();
    airc_store::EventStore::append(&store, detached(in_both.event_id, &card_created(both)))
        .await
        .unwrap();
    airc_store::EventStore::append(
        &store,
        detached(EventId::from_u128(0xd2e), &card_created(detached_only)),
    )
    .await
    .unwrap();
    let sink = open().await;
    append(&sink, &[&in_both]).await;
    rebuild(&sink, 16).await;
    let attached = async |sink: &SqliteDurableSink| {
        let crate::BoardRead::Live(rows) = crate::read_board(sink, room()).await.unwrap() else {
            panic!("rebuilt rows read live");
        };
        crate::board_from_rows(&rows).unwrap()
    };
    let detached_board = async |store: &airc_store::SqliteEventStore| {
        let page = crate::WorkEventStore::new(store)
            .page_recent(Some(room()), 64)
            .await
            .unwrap();
        let mut board = WorkBoardProjection::new();
        for event in &page.events {
            board.apply_windowed(event).unwrap();
        }
        board
    };
    assert_eq!(card_ids(&attached(&sink).await), vec![both]);
    assert_eq!(
        card_ids(&detached_board(&store).await),
        vec![both, detached_only]
    );
    let before = cursor(&sink).await;
    drop((sink, store));

    let (sink, store) = (
        open().await,
        airc_store::SqliteEventStore::open_path(&path)
            .await
            .unwrap(),
    );
    assert_eq!(cursor(&sink).await, before);
    assert_eq!(card_ids(&attached(&sink).await), vec![both]);
    assert_eq!(
        card_ids(&detached_board(&store).await),
        vec![both, detached_only]
    );
}

fn heartbeat(card: WorkCardId, claim: u128, owner: u128, at_ms: u64) -> WorkEvent {
    WorkEvent::ClaimHeartbeat(airc_work::ClaimHeartbeat {
        card_id: card,
        claim_id: airc_work::ClaimId::from_u128(claim),
        owner: PeerId::from_u128(owner),
        ttl_ms: 600_000,
        heartbeat_at_ms: at_ms,
    })
}

fn released(card: WorkCardId, claim: u128, owner: u128, at_ms: u64) -> WorkEvent {
    WorkEvent::ClaimReleased(airc_work::ClaimReleased {
        card_id: card,
        claim_id: airc_work::ClaimId::from_u128(claim),
        owner: PeerId::from_u128(owner),
        reason: None,
        released_at_ms: at_ms,
        taken_over_from: None,
    })
}

// what this catches (Codex, 2026-12-14: lease semantics before any heartbeat fast path): rows whose
// lease differs from the full fold when a heartbeat lands on an expired lease, after its claim was
// released, or after the card was reclaimed by another peer, delivered in order or late (behind the
// rows' watermark, so the room restarts). Any future fast-applied late heartbeat must keep this green.
#[tokio::test]
async fn leases_equal_the_full_fold_for_expired_released_and_reclaimed_claims_in_any_arrival() {
    let card = WorkCardId::from_u128(0x1ea5e);
    let created = at(1, &card_created(card));
    let claimed = at(2, &card_claimed(card, 7, 2, 1_500));
    let on_expired = at(3, &heartbeat(card, 7, 2, 1_500 + 600_000 + 1));
    let release = at(4, &released(card, 7, 2, 700_000));
    let after_release = at(5, &heartbeat(card, 7, 2, 700_001));
    let reclaimed = at(6, &card_claimed(card, 8, 3, 700_100));
    let stale_claim = at(7, &heartbeat(card, 7, 2, 700_200));
    let current = at(8, &heartbeat(card, 8, 3, 700_300));
    let renewed = at(9, &heartbeat(card, 8, 3, 900_000));
    let log = [
        &created,
        &claimed,
        &on_expired,
        &release,
        &after_release,
        &reclaimed,
        &stale_claim,
        &current,
        &renewed,
    ];

    let in_order = sink().await;
    append(&in_order, &log).await;
    rebuild(&in_order, 3).await;
    assert_rows_fold(&in_order, &log).await;

    // each heartbeat arrives last, behind everything after it in the log
    for late in [&on_expired, &after_release, &stale_claim, &current] {
        let sink = sink().await;
        let rest: Vec<&Envelope> = log
            .iter()
            .copied()
            .filter(|e| e.event_id != late.event_id)
            .collect();
        append(&sink, &rest).await;
        rebuild(&sink, 3).await;
        append(&sink, &[late]).await;
        assert_eq!(
            cursor(&sink).await,
            RoomCursor::RESTART,
            "a late heartbeat restarts its room"
        );
        rebuild(&sink, 3).await;
        assert_rows_fold(&sink, &log).await;
    }
}
