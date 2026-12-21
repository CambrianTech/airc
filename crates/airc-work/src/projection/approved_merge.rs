//! The fold of an approved merge: a card becomes Merged on an [`ApprovedPullRequestMerged`] only while the board, as of
//! that event, still shows the approval the merge was recorded on. A retarget, a relink or a newer submission between
//! the approval and the merge leaves the card as it is, whoever wrote in between and whatever lock they held; the
//! event stays in the log as the historical fact.

use super::fold::{Fold, Unapplied};
use super::{ProjectionError, WorkBoardProjection};
use crate::model::CardState;
use crate::ApprovedPullRequestMerged;

impl WorkBoardProjection {
    /// What folding `merge` does on this board, without folding it: the fold's own judgement, and the one a writer asks
    /// before it publishes, so it never publishes a merge already on the board or one the board would refuse.
    pub fn judge_approved_merge(
        &self,
        merge: &ApprovedPullRequestMerged,
    ) -> Result<Fold, ProjectionError> {
        let card = self
            .card(merge.card_id)
            .ok_or(ProjectionError::UnknownCard(merge.card_id))?;
        if card.pull_request.as_ref() != Some(&merge.pull_request) {
            return Ok(Fold::Unapplied(Unapplied::Superseded));
        }
        match card.state {
            CardState::Merged => return Ok(Fold::Unchanged),
            CardState::Closed => return Ok(Fold::Unapplied(Unapplied::Settled)),
            CardState::Open
            | CardState::Claimed
            | CardState::InProgress
            | CardState::Blocked
            | CardState::Review => {}
        }
        let latest = card.latest_submission();
        if latest.map(|submission| (submission.submission_id, submission.head.commit()))
            != Some((merge.submission_id, Some(&merge.head)))
        {
            return Ok(Fold::Unapplied(Unapplied::Superseded));
        }
        if self.submission_review(merge.review_id).is_none() {
            return Ok(Fold::Unapplied(Unapplied::MissingEvidence));
        }
        // Exactly the cited review must be the board's approval now: a pass revoked by a later failure and passed
        // again by another review, or a self-pass cited beside an independent one, is not the approval it claims.
        Ok(match self.approval(card) {
            Ok(approval) if approval.review.review_id == merge.review_id => Fold::Changed,
            Ok(_) | Err(_) => Fold::Unapplied(Unapplied::Unapproved),
        })
    }

    /// Fold `merge`: the card becomes Merged only when [`Self::judge_approved_merge`] says so. A merge already on the
    /// board keeps its first record's time.
    pub(super) fn apply_approved_pull_request_merged(
        &mut self,
        merge: &ApprovedPullRequestMerged,
    ) -> Result<Fold, ProjectionError> {
        let fold = self.judge_approved_merge(merge)?;
        if fold == Fold::Changed {
            let card = self
                .cards
                .get_mut(&merge.card_id)
                .ok_or(ProjectionError::UnknownCard(merge.card_id))?;
            card.state = CardState::Merged;
            card.updated_at_ms = merge.merged_at_ms;
        }
        Ok(fold)
    }
}

#[cfg(test)]
mod tests;
