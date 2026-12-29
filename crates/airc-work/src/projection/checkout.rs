//! What a card's checkout is for, read with the board that holds the card: the one owner of
//! "may it be retired".
//!
//! A work card is judged by its state ([`WorkCard::checkout_use`]). A review card is judged
//! further, because its state never says its review ended: nothing folds a verdict into the
//! card, and its work is the verdict, so it has nothing of its own to push. On the M5,
//! 2026-12-28, 173 of 397 card checkouts were review cards' (76 GB), 86 of them Claimed under
//! a lapsed lease, and no drain could take one.

use std::collections::BTreeSet;
use std::ops::Deref;

use super::WorkBoardProjection;
use crate::ids::{SubmissionId, WorkCardId};
use crate::model::{CardState, CheckoutUse, WorkCard};

/// A card with what its checkout is for ([`WorkBoardProjection::checkout_cards`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutCard {
    pub card: WorkCard,
    pub checkout_use: CheckoutUse,
}

impl Deref for CheckoutCard {
    type Target = WorkCard;

    fn deref(&self) -> &WorkCard {
        &self.card
    }
}

impl WorkBoardProjection {
    /// Every card on this board with what its checkout is for. The filed verdicts are indexed once
    /// for the whole batch.
    pub fn checkout_cards(&self) -> Vec<CheckoutCard> {
        let judged: BTreeSet<(WorkCardId, SubmissionId)> = self
            .submission_reviews
            .values()
            .map(|verdict| (verdict.review_card_id, verdict.submission_id))
            .collect();
        self.cards
            .values()
            .map(|card| CheckoutCard {
                checkout_use: self.checkout_use(card, |review, submission| {
                    judged.contains(&(review, submission))
                }),
                card: card.clone(),
            })
            .collect()
    }

    /// What one card's checkout is for; `None` when this board does not hold the card. Reads that
    /// card alone.
    pub fn checkout_use_of(&self, card_id: WorkCardId) -> Option<CheckoutUse> {
        let card = self.card(card_id)?;
        Some(self.checkout_use(card, |review, submission| {
            self.submission_reviews.values().any(|verdict| {
                verdict.review_card_id == review && verdict.submission_id == submission
            })
        }))
    }

    fn checkout_use(
        &self,
        card: &WorkCard,
        judged: impl FnOnce(WorkCardId, SubmissionId) -> bool,
    ) -> CheckoutUse {
        match card.reviews {
            Some(parent) if self.review_is_over(card.card_id, parent, judged) => {
                CheckoutUse::Finished
            }
            Some(_) | None => card.checkout_use(),
        }
    }

    /// A review is over when the card it reviews is Merged or Closed, or when the verdict on the
    /// submission it is bound to is filed. An unbound review card is its parent's for every later
    /// submission too, so a verdict does not end it. A parent this board does not hold ends
    /// nothing: unknown is never finished.
    fn review_is_over(
        &self,
        review: WorkCardId,
        parent: WorkCardId,
        judged: impl FnOnce(WorkCardId, SubmissionId) -> bool,
    ) -> bool {
        let parent_is_finished = self
            .card(parent)
            .is_some_and(|parent| matches!(parent.state, CardState::Merged | CardState::Closed));
        parent_is_finished
            || self
                .review_request(review)
                .is_some_and(|bound| judged(review, bound.submission_id))
    }
}
