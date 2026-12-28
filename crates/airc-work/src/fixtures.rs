//! Boards for tests, built from events (`test-fixtures`): a card its owner claimed, submitted and linked to a pull
//! request, with a review card an independent reviewer holds. One fixture for every crate that tests board rules.

use airc_core::PeerId;

use crate::event::{
    ApprovedPullRequestMerged, CardCreated, PullRequestLinked, PullRequestMerged, WorkCardClaimed,
    WorkSubmission, WorkSubmissionReview,
};
use crate::ids::{ClaimId, RepoId, SubmissionId, WorkCardId, WorkReviewId};
use crate::model::{BranchName, GitObjectId, Priority, PullRequestRef};
use crate::{ClaimOrigin, Fold, SubmissionHead, WorkBoardProjection, WorkEvent, WorkReviewOutcome};

/// 40 of hex digit `digit`: a commit id.
pub fn commit(digit: char) -> GitObjectId {
    GitObjectId::new(digit.to_string().repeat(40)).expect("fixture: a commit id")
}

pub const CARD: u128 = 1;
pub const OWNER: u128 = 2;
pub const CLAIM: u128 = 3;
pub const SUBMISSION: u128 = 4;
pub const REVIEW_CARD: u128 = 7;
pub const REVIEW_CLAIM: u128 = 8;
pub const REVIEWER: u128 = 9;

pub fn created(card: u128, reviews: Option<u128>) -> WorkEvent {
    WorkEvent::CardCreated(CardCreated {
        card_id: WorkCardId::from_u128(card),
        repo: RepoId::new("CambrianTech/airc").expect("fixture: repo"),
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

pub fn claimed(card: u128, claim: u128, owner: u128, at_ms: u64) -> WorkEvent {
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

pub fn artifact() -> airc_blobs::MediaRef {
    airc_blobs::MediaRef {
        hash: airc_blobs::ContentHash::from_bytes(b"fold outcome submission"),
        size_bytes: 100,
        mime: Some("text/x-patch".into()),
    }
}

pub fn submitted() -> WorkEvent {
    submitted_as(SUBMISSION, 'b', 30)
}

/// The owner's submission `submission` at head `head` (40 of that hex digit), at `at_ms`.
pub fn submitted_as(submission: u128, head: char, at_ms: u64) -> WorkEvent {
    WorkEvent::WorkSubmitted(WorkSubmission {
        submission_id: SubmissionId::from_u128(submission),
        card_id: WorkCardId::from_u128(CARD),
        claim_id: ClaimId::from_u128(CLAIM),
        instance: "card".into(),
        base_sha: GitObjectId::new("a".repeat(40)).expect("fixture: base"),
        head: SubmissionHead::At(commit(head)),
        artifact: artifact(),
        publisher: PeerId::from_u128(OWNER),
        submitted_at_ms: at_ms,
    })
}

pub fn reviewed(review: u128) -> WorkEvent {
    reviewed_as(review, WorkReviewOutcome::Passed)
}

/// Review `review` of the submission by the independent reviewer, with `outcome`.
pub fn reviewed_as(review: u128, outcome: WorkReviewOutcome) -> WorkEvent {
    reviewed_by(review, REVIEWER, REVIEW_CARD, REVIEW_CLAIM, outcome)
}

/// Review `review` of the submission by `reviewer`, under its claim `review_claim` on `review_card`, with `outcome`.
pub fn reviewed_by(
    review: u128,
    reviewer: u128,
    review_card: u128,
    review_claim: u128,
    outcome: WorkReviewOutcome,
) -> WorkEvent {
    WorkEvent::WorkSubmissionReviewed(WorkSubmissionReview {
        review_id: WorkReviewId::from_u128(review),
        card_id: WorkCardId::from_u128(CARD),
        submission_id: SubmissionId::from_u128(SUBMISSION),
        artifact: artifact(),
        review_card_id: WorkCardId::from_u128(review_card),
        review_claim_id: ClaimId::from_u128(review_claim),
        reviewer: PeerId::from_u128(reviewer),
        outcome,
        evidence: airc_blobs::MediaRef {
            hash: airc_blobs::ContentHash::from_bytes(b"verdict"),
            size_bytes: 7,
            mime: None,
        },
        evidence_text: None,
        reviewed_at_ms: 60 + review as u64,
    })
}

pub fn pull_request(number: u64) -> PullRequestRef {
    PullRequestRef {
        repo: RepoId::new("CambrianTech/airc").expect("fixture: repo"),
        number,
        head: BranchName::new("feat/fold").expect("fixture: head"),
        base: BranchName::new("canary").expect("fixture: base"),
    }
}

pub fn merged(number: u64, by: u128) -> WorkEvent {
    merged_at(number, by, 90)
}

pub fn merged_at(number: u64, by: u128, at_ms: u64) -> WorkEvent {
    WorkEvent::PullRequestMerged(PullRequestMerged {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        merged_by: PeerId::from_u128(by),
        merged_at_ms: at_ms,
        seen: None,
    })
}

/// PR `number` seen merged from outside at `at_ms`, matched to submission `submission` at head `head`.
pub fn seen_merged(number: u64, submission: u128, head: char, at_ms: u64) -> WorkEvent {
    WorkEvent::PullRequestMerged(PullRequestMerged {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        merged_by: PeerId::from_u128(REVIEWER),
        merged_at_ms: at_ms,
        seen: Some(crate::event::SeenSubmission {
            submission_id: SubmissionId::from_u128(submission),
            head: commit(head),
        }),
    })
}

pub fn linked_at(number: u64, at_ms: u64) -> WorkEvent {
    WorkEvent::PullRequestLinked(PullRequestLinked {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        linked_by: PeerId::from_u128(OWNER),
        linked_at_ms: at_ms,
    })
}

/// A card claimed, submitted, linked to PR 7, and a review card held by the reviewer.
pub fn log() -> Vec<WorkEvent> {
    vec![
        created(CARD, None),
        claimed(CARD, CLAIM, OWNER, 20),
        submitted(),
        linked_at(7, 40),
        created(REVIEW_CARD, Some(CARD)),
        claimed(REVIEW_CARD, REVIEW_CLAIM, REVIEWER, 25),
    ]
}

pub fn folded(board: &mut WorkBoardProjection, event: &WorkEvent) -> Fold {
    board
        .apply(event)
        .expect("fixture: a structurally valid event folds")
}

/// The approved merge of PR `number` on submission `SUBMISSION` at head `b…`, citing review `review`, by `by`.
pub fn approved_merged(number: u64, review: u128, by: u128) -> WorkEvent {
    WorkEvent::ApprovedPullRequestMerged(ApprovedPullRequestMerged {
        card_id: WorkCardId::from_u128(CARD),
        pull_request: pull_request(number),
        submission_id: SubmissionId::from_u128(SUBMISSION),
        head: commit('b'),
        review_id: WorkReviewId::from_u128(review),
        merged_by: PeerId::from_u128(by),
        merged_at_ms: 90,
    })
}
