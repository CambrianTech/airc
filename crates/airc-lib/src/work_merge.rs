//! Recording a merge the board approved. Whoever landed the pull request (airc's merger, a resident's
//! `code/github/pr-merge`, a person) asks here, as their own identity, with the approval they merged on. Under the
//! card's lifecycle lock this reads the board once, builds the fact from the board's own link and approving review,
//! and publishes it only when the fold would apply it (`WorkBoardProjection::judge_approved_merge`): asks at once on
//! one machine publish one fact, and a merge the board would refuse is never published. The fold judges again as of
//! the event, so a writer elsewhere that moved the card in between leaves it as it is.

use airc_core::RoomId;
use airc_work::model::{BranchName, GitObjectId};
use airc_work::{
    ApprovalGap, ApprovedPullRequestMerged, Fold, SubmissionId, Unapplied, WorkBoardProjection,
    WorkCardId, WorkEvent, WorkReviewId,
};

use crate::{Airc, AircError};

/// A merge GitHub confirmed, with the approval it was merged on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedMerge {
    /// The room whose board holds the card.
    pub room: RoomId,
    pub card_id: WorkCardId,
    /// The reviewed submission, and the commit its review covered.
    pub submission: SubmissionId,
    pub head: GitObjectId,
    /// The review the merge was approved on: the board's approval must still be exactly this review.
    pub review: WorkReviewId,
    /// The pull request as the card links it: repository, number, approved base.
    pub repo: String,
    pub number: u64,
    pub base: BranchName,
    /// GitHub's own merge time, so every node's fact names the same merge.
    pub merged_at_ms: u64,
}

/// What asking did. Publishing is not applying: the fold applies the fact as of its place in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRecorded {
    /// This ask published the fact, as this event; the board judged it applicable when it was published.
    Published { event: airc_core::EventId },
    /// The board already reads this merge: nothing was published again.
    AlreadyRecorded,
}

/// Why no fact was published. Each is a typed cause the caller can act on, never a quiet nothing.
#[derive(Debug, thiserror::Error)]
pub enum MergeUnrecorded {
    #[error("this identity is not subscribed to room {room}")]
    RoomNotSubscribed { room: RoomId },
    #[error("card {card_id} is not on room {room}'s board")]
    NotOnBoard { card_id: WorkCardId, room: RoomId },
    #[error("card {card_id} does not link {repo}#{number} into {base}")]
    Unlinked {
        card_id: WorkCardId,
        repo: String,
        number: u64,
        base: BranchName,
    },
    #[error("the board does not approve card {card_id}'s work: {gap}")]
    Unapproved {
        card_id: WorkCardId,
        gap: ApprovalGap,
    },
    #[error("card {card_id}'s approval is not review {review} of submission {approved} at the head merged")]
    Superseded {
        card_id: WorkCardId,
        approved: SubmissionId,
        review: WorkReviewId,
    },
    #[error("the board refuses card {card_id}'s merge: {why:?}")]
    Refused { card_id: WorkCardId, why: Unapplied },
    #[error("card {card_id}'s lifecycle lock could not be taken: {why}")]
    Lock { card_id: WorkCardId, why: String },
    #[error("the lifecycle lock's worker for card {card_id} ended without an answer: {source}")]
    LockWorker {
        card_id: WorkCardId,
        source: tokio::task::JoinError,
    },
    #[error(transparent)]
    Airc(#[from] AircError),
}

/// What recording `merge` publishes on `board`, read under the card's lifecycle lock: the fact built from the board's
/// own link and approving review, `None` when the board already reads this merge (nothing to publish again), or why
/// the board refuses it. Pure: the lock serializes asks on one machine, and this decides each against the board the
/// previous ask left.
fn to_publish(
    board: &WorkBoardProjection,
    merge: &ApprovedMerge,
    by: airc_core::PeerId,
) -> Result<Option<ApprovedPullRequestMerged>, MergeUnrecorded> {
    let card_id = merge.card_id;
    let card = board.card(card_id).ok_or(MergeUnrecorded::NotOnBoard {
        card_id,
        room: merge.room,
    })?;
    let link = card
        .pull_request
        .as_ref()
        .filter(|pr| {
            pr.number == merge.number
                && pr.repo.as_str().eq_ignore_ascii_case(&merge.repo)
                && pr.base == merge.base
        })
        .ok_or_else(|| MergeUnrecorded::Unlinked {
            card_id,
            repo: merge.repo.clone(),
            number: merge.number,
            base: merge.base.clone(),
        })?;
    let approval = board
        .approval(card)
        .map_err(|gap| MergeUnrecorded::Unapproved { card_id, gap })?;
    if approval.submission.submission_id != merge.submission
        || approval.head != &merge.head
        || approval.review.review_id != merge.review
    {
        return Err(MergeUnrecorded::Superseded {
            card_id,
            approved: merge.submission,
            review: merge.review,
        });
    }
    let fact = ApprovedPullRequestMerged {
        card_id,
        pull_request: link.clone(),
        submission_id: merge.submission,
        head: merge.head.clone(),
        review_id: merge.review,
        merged_by: by,
        merged_at_ms: merge.merged_at_ms,
    };
    match board.judge_approved_merge(&fact).map_err(AircError::from)? {
        Fold::Changed => Ok(Some(fact)),
        Fold::Unchanged => Ok(None),
        Fold::Unapplied(why) => Err(MergeUnrecorded::Refused { card_id, why }),
    }
}

impl Airc {
    /// Record `merge` on its card as this identity, in its room, only while the board approves the work it merged.
    pub async fn record_approved_merge(
        &self,
        merge: &ApprovedMerge,
    ) -> Result<MergeRecorded, MergeUnrecorded> {
        let card_id = merge.card_id;
        let room = self
            .room_by_channel(merge.room)
            .await?
            .ok_or(MergeUnrecorded::RoomNotSubscribed { room: merge.room })?;
        let _lifecycle =
            tokio::task::spawn_blocking(move || crate::work_worktree::lifecycle_lock(card_id))
                .await
                .map_err(|source| MergeUnrecorded::LockWorker { card_id, source })?
                .map_err(|why| MergeUnrecorded::Lock { card_id, why })?;
        let board = self.work_board_in(&room).await?;
        let Some(fact) = to_publish(&board, merge, self.peer_id())? else {
            return Ok(MergeRecorded::AlreadyRecorded);
        };
        let event = self
            .publish_work_event_in(&room, &WorkEvent::ApprovedPullRequestMerged(fact))
            .await?;
        Ok(MergeRecorded::Published { event })
    }
}

#[cfg(test)]
mod tests;
