use airc_core::PeerId;

use crate::event::{
    CardCreated, CardUpdated, ClaimHeartbeat, PullRequestLinked, PullRequestMerged,
    WorkCardClaimed, WorkSubmission, WorkSubmissionReview,
};
use crate::ids::{ClaimId, RepoId, SubmissionId, WorkCardId, WorkReviewId};
use crate::model::{BranchName, GitObjectId, Priority, PullRequestRef};
use crate::{
    ClaimOrigin, Fold, SubmissionHead, Unapplied, WorkBoardProjection, WorkEvent, WorkReviewOutcome,
};

const CARD: u128 = 1;
const OWNER: u128 = 2;
const CLAIM: u128 = 3;
const SUBMISSION: u128 = 4;
const REVIEW_CARD: u128 = 7;
const REVIEW_CLAIM: u128 = 8;
const REVIEWER: u128 = 9;

fn created(card: u128, reviews: Option<u128>) -> WorkEvent {
    WorkEvent::CardCreated(CardCreated {
        card_id: WorkCardId::from_u128(card),
        repo: RepoId::new("CambrianTech/airc").expect("test: repo"),
        title: "fold outcome".into(),
        body: None,
        priority: Priority::P2,
        lane_id: None,
        created_by: PeerId::from_u128(OWNER),
        created_at_ms: 10,
        reviews: reviews.map(WorkCardId::from_u128),
        origin: None,
    })
}

fn claimed(card: u128, claim: u128, owner: u128, at_ms: u64) -> WorkEvent {
    WorkEvent::CardClaimed(WorkCardClaimed {
        card_id: WorkCardId::from_u128(card),
        claim_id: ClaimId::from_u128(claim),
        owner: PeerId::from_u128(owner),
        ttl_ms: 1_000,
        claimed_at_ms: at_ms,
        origin: ClaimOrigin::Automatic,
        selected_at_ms: None,
    })
}

fn artifact() -> airc_blobs::MediaRef {
    airc_blobs::MediaRef {
        hash: airc_blobs::ContentHash::from_bytes(b"fold outcome submission"),
        size_bytes: 100,
        mime: Some("text/x-patch".into()),
    }
}

fn submitted() -> WorkEvent {
    WorkEvent::WorkSubmitted(WorkSubmission {
        submission_id: SubmissionId::from_u128(SUBMISSION),
        card_id: WorkCardId::from_u128(CARD),
        claim_id: ClaimId::from_u128(CLAIM),
        instance: "card".into(),
        base_sha: GitObjectId::new("a".repeat(40)).expect("test: base"),
        head: SubmissionHead::At(GitObjectId::new("b".repeat(40)).expect("test: head")),
        artifact: artifact(),
        publisher: PeerId::from_u128(OWNER),
        submitted_at_ms: 30,
    })
}

fn reviewed(review: u128) -> WorkEvent {
    WorkEvent::WorkSubmissionReviewed(WorkSubmissionReview {
        review_id: WorkReviewId::from_u128(review),
        card_id: WorkCardId::from_u128(CARD),
        submission_id: SubmissionId::from_u128(SUBMISSION),
        artifact: artifact(),
        review_card_id: WorkCardId::from_u128(REVIEW_CARD),
        review_claim_id: ClaimId::from_u128(REVIEW_CLAIM),
        reviewer: PeerId::from_u128(REVIEWER),
        outcome: WorkReviewOutcome::Passed,
        evidence: airc_blobs::MediaRef {
            hash: airc_blobs::ContentHash::from_bytes(b"verdict"),
            size_bytes: 7,
            mime: None,
        },
        evidence_text: None,
        reviewed_at_ms: 60 + review as u64,
    })
}

fn pull_request(number: u64) -> PullRequestRef {
    PullRequestRef {
        repo: RepoId::new("CambrianTech/airc").expect("test: repo"),
        number,
        head: BranchName::new("feat/fold").expect("test: head"),
        base: BranchName::new("canary").expect("test: base"),
    }
}

fn merged(number: u64, by: u128) -> WorkEvent {
    merged_at(number, by, 90)
}

fn merged_at(number: u64, by: u128, at_ms: u64) -> WorkEvent {
    WorkEvent::PullRequestMerged(PullRequestMerged {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        merged_by: PeerId::from_u128(by),
        merged_at_ms: at_ms,
    })
}

fn linked_at(number: u64, at_ms: u64) -> WorkEvent {
    WorkEvent::PullRequestLinked(PullRequestLinked {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        linked_by: PeerId::from_u128(OWNER),
        linked_at_ms: at_ms,
    })
}

/// A card claimed, submitted, linked to PR 7, and a review card held by the reviewer.
fn log() -> Vec<WorkEvent> {
    vec![
        created(CARD, None),
        claimed(CARD, CLAIM, OWNER, 20),
        submitted(),
        linked_at(7, 40),
        created(REVIEW_CARD, Some(CARD)),
        claimed(REVIEW_CARD, REVIEW_CLAIM, REVIEWER, 25),
    ]
}

fn folded(board: &mut WorkBoardProjection, event: &WorkEvent) -> Fold {
    board
        .apply(event)
        .expect("test: a structurally valid event folds")
}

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
