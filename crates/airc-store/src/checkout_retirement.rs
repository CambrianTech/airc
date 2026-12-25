//! Checkout retirements: the record that one checkout on this machine was removed.
//!
//! A card checkout's build tree and other attachments are kept by their owners until the checkout
//! is gone. "Gone" is never read from a missing path: a path is missing before a checkout is made,
//! after a crash, and when a volume is unmounted. This row is the affirmative evidence. It is
//! written by the retirement that removed the checkout, after the removal succeeded and while the
//! card's lifecycle lock is still held, keyed by the checkout's own instance id (minted at
//! creation, so a checkout made again at the same path is another instance).
//!
//! A machine-local fact: it is a row of this machine's store and is never published to a room.

use uuid::Uuid;

/// One retired checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCheckoutRetirement {
    /// The checkout's instance id, from its allocation evidence.
    pub instance: Uuid,
    /// `owner/name` of the repository the checkout was of.
    pub repo: String,
    /// The card it was made for.
    pub card: Uuid,
    /// The claim the card carried when its checkout was retired, read under the lifecycle lock.
    /// `None`: the board showed the terminal card with no claim.
    pub claim: Option<Uuid>,
    /// Set when the checkout was removed but git kept its branch: the diagnostic retirement gave.
    pub retained_branch: Option<String>,
    pub retired_at_ms: u64,
}

/// What recording a retirement found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetirementRecorded {
    /// The row is in the store: written now, or already there with the same repo and card (the
    /// same retirement reported twice).
    Recorded,
    /// This instance is already recorded for another repo or card: an instance id names one
    /// checkout, so the second claim on it is refused and nothing is overwritten.
    Conflicting(StoredCheckoutRetirement),
}

impl StoredCheckoutRetirement {
    /// What `reported` finds against this row, already stored for the same instance: one rule for
    /// both backends. When it was retired, under which claim, and what git said of its branch are the first report's.
    pub fn answer(&self, reported: &StoredCheckoutRetirement) -> RetirementRecorded {
        if (self.repo.as_str(), self.card) == (reported.repo.as_str(), reported.card) {
            RetirementRecorded::Recorded
        } else {
            RetirementRecorded::Conflicting(self.clone())
        }
    }
}
