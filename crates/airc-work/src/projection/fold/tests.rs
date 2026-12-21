use airc_core::PeerId;

use crate::event::{CardUpdated, ClaimHeartbeat};
use crate::fixtures::*;
use crate::ids::{ClaimId, WorkCardId};
use crate::{Fold, Unapplied, WorkBoardProjection, WorkEvent};

// what this catches: the same merge recorded by two nodes (card 35da3775) reaching a mind as two pieces of news, on
// the live board or after a restart that replays the log; and a distinct merge being taken for a copy.
#[test]
fn a_merge_recorded_again_by_another_peer_is_not_news() {
    let mut live = WorkBoardProjection::replay(log()).expect("test: replay");
    assert_eq!(folded(&mut live, &merged(7, 11)), Fold::Changed);
    assert_eq!(
        folded(&mut live, &merged(7, 12)),
        Fold::Unchanged,
        "another actor, same merge"
    );

    let mut restarted = WorkBoardProjection::replay(log().into_iter().chain([merged(7, 11)]))
        .expect("test: replay");
    assert_eq!(
        folded(&mut restarted, &merged(7, 12)),
        Fold::Unchanged,
        "after a restart"
    );
    assert_eq!(restarted, live, "live and replayed boards agree");

    assert_eq!(
        folded(&mut live, &merged(8, 11)),
        Fold::Changed,
        "a different pull request is news"
    );
}

// what this catches: a second, independent review with the same verdict swallowed as a duplicate, and the same review
// replayed counted twice.
#[test]
fn two_reviews_of_the_same_verdict_are_each_news_and_a_replayed_review_is_not() {
    let mut board = WorkBoardProjection::replay(log()).expect("test: replay");
    assert_eq!(folded(&mut board, &reviewed(1)), Fold::Changed);
    assert_eq!(folded(&mut board, &reviewed(1)), Fold::Unchanged);
    assert_eq!(folded(&mut board, &reviewed(2)), Fold::Changed);
}

// what this catches: a dropped claim or heartbeat reported as news or as a copy, when the board refused it.
#[test]
fn a_refused_claim_or_heartbeat_says_why_it_did_nothing() {
    let mut board = WorkBoardProjection::replay(log()).expect("test: replay");
    assert_eq!(
        folded(&mut board, &claimed(CARD, CLAIM, OWNER, 20)),
        Fold::Unchanged,
        "the same claim again"
    );
    assert_eq!(
        folded(&mut board, &claimed(CARD, 99, 50, 30)),
        Fold::Unapplied(Unapplied::LeaseLive),
        "a stranger while her lease holds"
    );
    let ghost = WorkEvent::ClaimHeartbeat(ClaimHeartbeat {
        card_id: WorkCardId::from_u128(CARD),
        claim_id: ClaimId::from_u128(99),
        owner: PeerId::from_u128(50),
        heartbeat_at_ms: 31,
        ttl_ms: 1_000,
    });
    assert_eq!(
        folded(&mut board, &ghost),
        Fold::Unapplied(Unapplied::NotTheActiveClaim)
    );
}

// what this catches: an `Unchanged` fold skipping the bookkeeping the fold always did (Codex's review of b20f36de):
// a repeated link or merge, including one corrected in time and one after an unrelated card update, still moves the
// card's `updated_at_ms` exactly as before; only the news answer differs.
#[test]
fn a_repeated_link_or_merge_is_not_news_and_still_folds_its_time() {
    let card = WorkCardId::from_u128(CARD);
    let mut board = WorkBoardProjection::replay(log()).expect("test: replay");
    assert_eq!(folded(&mut board, &linked_at(7, 50)), Fold::Unchanged);
    assert_eq!(board.card(card).expect("test: card").updated_at_ms, 50);

    assert_eq!(folded(&mut board, &merged_at(7, 11, 90)), Fold::Changed);
    let update = WorkEvent::CardUpdated(CardUpdated {
        claim_selection: None,
        card_id: card,
        title: Some("retitled".into()),
        body: None,
        priority: None,
        updated_by: PeerId::from_u128(OWNER),
        updated_at_ms: 95,
    });
    assert_eq!(folded(&mut board, &update), Fold::Changed);
    assert_eq!(
        folded(&mut board, &merged_at(7, 12, 91)),
        Fold::Unchanged,
        "corrected time, after an update"
    );
    assert_eq!(board.card(card).expect("test: card").updated_at_ms, 91);
}
