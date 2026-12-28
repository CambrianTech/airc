use airc_core::PeerId;

use crate::event::{CardStateChanged, PullRequestLinked};
use crate::fixtures::*;
use crate::ids::WorkCardId;
use crate::model::{BranchName, CardState};
use crate::{Fold, Unapplied, WorkBoardProjection, WorkEvent, WorkReviewOutcome};

/// The fixture's card, approved by the independent reviewer's pass `1`.
fn approved() -> WorkBoardProjection {
    WorkBoardProjection::replay(log().into_iter().chain([reviewed(1)])).expect("test: replay")
}

fn card_state(board: &WorkBoardProjection) -> CardState {
    board
        .card(WorkCardId::from_u128(CARD))
        .expect("test: the card")
        .state
}

fn state_changed(state: CardState, at_ms: u64) -> WorkEvent {
    WorkEvent::CardStateChanged(CardStateChanged {
        card_id: WorkCardId::from_u128(CARD),
        state,
        changed_by: PeerId::from_u128(OWNER),
        changed_at_ms: at_ms,
    })
}

// what this catches: an approved merge not landing on the card it approves, landing twice when two peers record it,
// or the live board and a replay after restart disagreeing.
#[test]
fn an_approved_merge_lands_once_live_and_on_replay() {
    let mut live = approved();
    assert_eq!(folded(&mut live, &approved_merged(7, 1, 11)), Fold::Changed);
    assert_eq!(card_state(&live), CardState::Merged);
    assert_eq!(
        folded(&mut live, &approved_merged(7, 1, 12)),
        Fold::Unchanged,
        "another peer, same merge"
    );
    let replayed = WorkBoardProjection::replay(log().into_iter().chain([
        reviewed(1),
        approved_merged(7, 1, 11),
        approved_merged(7, 1, 12),
    ]))
    .expect("test: replay");
    assert_eq!(replayed, live);
}

// what this catches (Codex on airc#1761): a merge recorded on an approval the card has moved past being folded anyway:
// a retarget or relink, a new commit on the same branch, a new submission of the same commit, a revoked review, a
// closed card; and a merge folded before the review it cites, taken for a refusal of the work.
#[test]
fn an_approved_merge_the_card_moved_past_leaves_it_as_it_is() {
    let cases: [(&str, Vec<WorkEvent>, Unapplied); 6] = [
        (
            "relinked to another PR",
            vec![linked_at(8, 50)],
            Unapplied::Superseded,
        ),
        (
            "retargeted to another base",
            vec![WorkEvent::PullRequestLinked(PullRequestLinked {
                card_id: WorkCardId::from_u128(CARD),
                pull_request: crate::model::PullRequestRef {
                    base: BranchName::new("main").expect("test: base"),
                    ..pull_request(7)
                },
                linked_by: PeerId::from_u128(OWNER),
                linked_at_ms: 50,
            })],
            Unapplied::Superseded,
        ),
        (
            "a new commit on the same branch",
            vec![submitted_as(5, 'c', 50)],
            Unapplied::Superseded,
        ),
        (
            "a new submission of the same commit",
            vec![submitted_as(5, 'b', 50)],
            Unapplied::Superseded,
        ),
        (
            "a later independent review failed it",
            vec![reviewed_as(2, WorkReviewOutcome::Failed)],
            Unapplied::Unapproved,
        ),
        (
            "closed",
            vec![state_changed(CardState::Closed, 50)],
            Unapplied::Settled,
        ),
    ];
    for (what, between, why) in cases {
        let mut board = approved();
        for event in &between {
            folded(&mut board, event);
        }
        let before = board.clone();
        assert_eq!(
            folded(&mut board, &approved_merged(7, 1, 11)),
            Fold::Unapplied(why),
            "{what}"
        );
        assert_eq!(board, before, "{what}: the card is left as it is");
    }

    let mut early = WorkBoardProjection::replay(log()).expect("test: replay");
    assert_eq!(
        folded(&mut early, &approved_merged(7, 1, 11)),
        Fold::Unapplied(Unapplied::MissingEvidence),
        "the review it cites is not on the board yet"
    );
}

// what this catches: a card reopened after closing refusing a merge its standing approval allows.
#[test]
fn a_reopened_card_still_approved_takes_its_merge() {
    let mut board = approved();
    folded(&mut board, &state_changed(CardState::Closed, 50));
    folded(&mut board, &state_changed(CardState::Open, 60));
    assert_eq!(
        folded(&mut board, &approved_merged(7, 1, 11)),
        Fold::Changed
    );
    assert_eq!(card_state(&board), CardState::Merged);
}

// what this catches (Codex on 07636819): a merge citing a pass the board has since revoked (pass A, fail B, pass C)
// applying because a later pass C approves the same work; and a self-pass cited beside a real independent pass being
// credited. Exactly the cited review must be the board's approval: the card is left byte-identical otherwise, and the
// merge citing C applies.
#[test]
fn only_the_review_that_approves_the_work_now_admits_its_merge() {
    let mut board = WorkBoardProjection::replay(log().into_iter().chain([
        reviewed(1),
        reviewed_as(2, WorkReviewOutcome::Failed),
        reviewed_as(3, WorkReviewOutcome::Passed),
    ]))
    .expect("test: replay");
    let before = board.clone();
    assert_eq!(
        folded(&mut board, &approved_merged(7, 1, 11)),
        Fold::Unapplied(Unapplied::Unapproved),
        "pass A was revoked by B; C is the approval now"
    );
    assert_eq!(board, before);
    assert_eq!(
        folded(&mut board, &approved_merged(7, 3, 11)),
        Fold::Changed
    );
    assert_eq!(
        folded(&mut board, &approved_merged(7, 3, 12)),
        Fold::Unchanged
    );

    const SELF_CARD: u128 = 17;
    const SELF_CLAIM: u128 = 18;
    let mut board = WorkBoardProjection::replay(log().into_iter().chain([
        created(SELF_CARD, Some(CARD)),
        claimed(SELF_CARD, SELF_CLAIM, OWNER, 26),
        reviewed(1),
        reviewed_by(4, OWNER, SELF_CARD, SELF_CLAIM, WorkReviewOutcome::Passed),
    ]))
    .expect("test: replay");
    let before = board.clone();
    assert_eq!(
        folded(&mut board, &approved_merged(7, 4, 11)),
        Fold::Unapplied(Unapplied::Unapproved),
        "her own pass is not an approval, however late"
    );
    assert_eq!(board, before);
    assert_eq!(
        folded(&mut board, &approved_merged(7, 1, 11)),
        Fold::Changed
    );
}

// what this catches: a merge seen from outside (GitHub's page, a raw `gh pr merge`) settling a card
// that moved while the publisher was asking GitHub: resubmitted at a new commit, linked to another
// pull request, or closed. The publisher read the board before it asked, so only the fold, at the
// event's own place in the log, can tell (Codex's review of airc#1776, card 00d2fb63).
#[test]
fn a_merge_seen_from_outside_settles_only_the_card_it_was_seen_for() {
    let board = || WorkBoardProjection::replay(log()).expect("fixture: the log replays");

    let mut as_seen = board();
    assert_eq!(card_state(&as_seen), CardState::Review);
    assert_eq!(
        folded(&mut as_seen, &seen_merged(7, SUBMISSION, 'b', 90)),
        Fold::Changed
    );
    assert_eq!(card_state(&as_seen), CardState::Merged);
    assert_eq!(
        folded(&mut as_seen, &seen_merged(7, SUBMISSION, 'b', 91)),
        Fold::Unchanged,
        "the same merge seen again is not news"
    );

    let mut resubmitted = board();
    folded(&mut resubmitted, &submitted_as(5, 'c', 50));
    assert_eq!(
        folded(&mut resubmitted, &seen_merged(7, SUBMISSION, 'b', 90)),
        Fold::Unapplied(Unapplied::Superseded),
        "a newer submission arrived while GitHub was being asked"
    );
    assert_eq!(card_state(&resubmitted), CardState::Review);

    let mut relinked = board();
    folded(&mut relinked, &linked_at(8, 50));
    assert_eq!(
        folded(&mut relinked, &seen_merged(7, SUBMISSION, 'b', 90)),
        Fold::Unapplied(Unapplied::Superseded),
        "the card follows another pull request now"
    );

    let mut another_commit = board();
    assert_eq!(
        folded(&mut another_commit, &seen_merged(7, SUBMISSION, 'c', 90)),
        Fold::Unapplied(Unapplied::Superseded),
        "the commit matched is not the one the submission ends at"
    );

    let mut closed = board();
    folded(&mut closed, &state_changed(CardState::Closed, 50));
    assert_eq!(
        folded(&mut closed, &seen_merged(7, SUBMISSION, 'b', 90)),
        Fold::Unapplied(Unapplied::Settled)
    );
    assert_eq!(card_state(&closed), CardState::Closed);

    // A merge the publisher made itself is applied as it always was.
    let mut own = board();
    folded(&mut own, &submitted_as(5, 'c', 50));
    assert_eq!(folded(&mut own, &merged(7, OWNER)), Fold::Changed);
    assert_eq!(card_state(&own), CardState::Merged);
}
