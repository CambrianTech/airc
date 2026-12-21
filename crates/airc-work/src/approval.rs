//! A card's approval as the board alone tells it: the latest submission, at its recorded head, whose latest review
//! by anyone but its author passed (card 950b3093). One owner for every reader that asks whether a card's work was
//! approved: the merger's gate, the fold of an approved merge, and any client gate.
//!
//! Deterministic as of the board it reads: a later submission or a later review changes the answer, so an approval
//! read when a merge is recorded is checked again when that record is folded.

use crate::event::{WorkSubmission, WorkSubmissionReview};
use crate::model::{GitObjectId, WorkCard};
use crate::{WorkBoardProjection, WorkReviewOutcome};

/// Why the board does not show a card's work approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalGap {
    #[error("the card has no submission")]
    NoSubmission,
    #[error("the latest submission predates recorded heads")]
    HeadUnrecorded,
    #[error("no review by anyone but its author on the latest submission")]
    NoIndependentReview,
    #[error("the latest independent review is {0:?}, not Passed")]
    LatestReview(WorkReviewOutcome),
}

/// The board's approval of a card's work: what was approved, at which commit, by which review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Approval<'a> {
    pub submission: &'a WorkSubmission,
    pub head: &'a GitObjectId,
    pub review: &'a WorkSubmissionReview,
}

/// `submission`'s approval among `reviews`: its latest independent review passed, at its recorded head. Pure.
pub fn approval_of<'a>(
    submission: &'a WorkSubmission,
    reviews: impl Iterator<Item = &'a WorkSubmissionReview>,
) -> Result<Approval<'a>, ApprovalGap> {
    let head = submission
        .head
        .commit()
        .ok_or(ApprovalGap::HeadUnrecorded)?;
    let review = reviews
        .filter(|review| {
            review.submission_id == submission.submission_id
                && review.reviewer != submission.publisher
        })
        .max_by_key(|review| review.reviewed_at_ms)
        .ok_or(ApprovalGap::NoIndependentReview)?;
    match review.outcome {
        WorkReviewOutcome::Passed => Ok(Approval {
            submission,
            head,
            review,
        }),
        outcome @ (WorkReviewOutcome::Failed | WorkReviewOutcome::Unknown) => {
            Err(ApprovalGap::LatestReview(outcome))
        }
    }
}

impl WorkBoardProjection {
    /// `card`'s approval on this board: its latest submission's.
    pub fn approval<'a>(&'a self, card: &'a WorkCard) -> Result<Approval<'a>, ApprovalGap> {
        let submission = card.latest_submission().ok_or(ApprovalGap::NoSubmission)?;
        approval_of(
            submission,
            self.submission_reviews_for(submission.submission_id),
        )
    }
}
