//! Recording a merge the board approved. A merge is a fact about a card only when the card is still what its review
//! approved: it links that pull request into the approved base, and its newest submission is the reviewed one at the
//! approved head. Whoever landed the pull request (airc's merger, a resident's `code/github/pr-merge`, a person) asks
//! here, as their own identity; the board re-reads the card under its lifecycle lock, the one airc's own state changes
//! take, so asks at once on one machine publish one fact and a card that changed since its approval publishes none.

use airc_core::RoomId;
use airc_work::model::{BranchName, GitObjectId, PullRequestRef};
use airc_work::{CardState, SubmissionId, WorkCard, WorkCardId};

use crate::{Airc, AircError, MarkPullRequestMerged};

/// A merge GitHub confirmed, with the approval it rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedMerge {
    /// The room whose board holds the card.
    pub room: RoomId,
    pub card_id: WorkCardId,
    /// The reviewed submission, and the commit its review covered.
    pub submission: SubmissionId,
    pub head: GitObjectId,
    /// The pull request as the card links it: repository, number, approved base.
    pub repo: String,
    pub number: u64,
    pub base: BranchName,
    /// GitHub's own merge time, so every node's fact names the same merge.
    pub merged_at_ms: u64,
}

/// What asking did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRecorded {
    /// This ask published the fact.
    Recorded,
    /// The card already read merged: nothing was published again.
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
    #[error(
        "card {card_id}'s newest submission is not the approved {approved} at its approved head"
    )]
    Superseded {
        card_id: WorkCardId,
        approved: SubmissionId,
    },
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

/// Whether `on_board`, read under its lifecycle lock, is still the card `merge` approved. `None` when it already reads
/// merged; else the link the fact names. Pure.
fn as_approved(
    on_board: &WorkCard,
    merge: &ApprovedMerge,
) -> Result<Option<PullRequestRef>, MergeUnrecorded> {
    let link = on_board
        .pull_request
        .as_ref()
        .filter(|pr| {
            pr.number == merge.number
                && pr.repo.as_str().eq_ignore_ascii_case(&merge.repo)
                && pr.base == merge.base
        })
        .ok_or_else(|| MergeUnrecorded::Unlinked {
            card_id: merge.card_id,
            repo: merge.repo.clone(),
            number: merge.number,
            base: merge.base.clone(),
        })?;
    let reviewed = on_board.submissions.first().is_some_and(|newest| {
        newest.submission_id == merge.submission && newest.head.commit() == Some(&merge.head)
    });
    if !reviewed {
        return Err(MergeUnrecorded::Superseded {
            card_id: merge.card_id,
            approved: merge.submission,
        });
    }
    Ok((on_board.state != CardState::Merged).then(|| link.clone()))
}

impl Airc {
    /// Record `merge` on its card as this identity, in its room, only while the card is still what was approved.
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
        let on_board = board.card(card_id).ok_or(MergeUnrecorded::NotOnBoard {
            card_id,
            room: merge.room,
        })?;
        let Some(pull_request) = as_approved(on_board, merge)? else {
            return Ok(MergeRecorded::AlreadyRecorded);
        };
        self.mark_pull_request_merged_in(
            &room,
            MarkPullRequestMerged {
                card_id,
                pull_request,
                merged_at_ms: merge.merged_at_ms,
            },
        )
        .await?;
        Ok(MergeRecorded::Recorded)
    }
}

#[cfg(test)]
mod tests;
