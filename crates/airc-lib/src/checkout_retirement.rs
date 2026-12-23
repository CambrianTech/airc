//! The record that a card checkout on this machine was retired, and the one reader of it.
//!
//! A checkout's attachments (the build tree continuum records for it) outlive it until their owner
//! has affirmative evidence the checkout is gone. That evidence is the row written here, never a
//! missing path. The order is the contract:
//!
//! 1. under the card's lifecycle lock and before anything is removed, [`identity_of`] reads the
//!    checkout's own allocation evidence (its instance, repository and card), and the caller
//!    retains the checkout unless that names the card and repository it is retiring;
//! 2. the retirement removes the checkout;
//! 3. still under the lock, [`record`] writes the row to the machine's store.
//!
//! A checkout allocated before instances existed has no identity and leaves no row. A write that
//! fails leaves no row either: the checkout is removed, the caller says so, and nothing is ever
//! reconstructed afterwards from the path that is no longer there.

use std::path::Path;

use airc_store::{EventStore, RetirementRecorded, StoreError, StoredCheckoutRetirement};
use airc_work::{ClaimId, RepoId, WorkCardId};

use crate::work_worktree::{allocation_evidence, CheckoutInstance};

/// What a checkout's own evidence says it is. Read it before the checkout is removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutIdentity {
    pub instance: CheckoutInstance,
    pub repo: RepoId,
    pub card: WorkCardId,
}

/// The identity `checkout` carries. `None`: it was allocated before instances existed, or by
/// something other than airc; its retirement is not recordable.
pub fn identity_of(checkout: &Path) -> Result<Option<CheckoutIdentity>, String> {
    Ok(allocation_evidence(checkout)?.and_then(|evidence| {
        evidence.checkout.map(|stamp| CheckoutIdentity {
            instance: stamp.instance,
            repo: evidence.repo,
            card: stamp.card,
        })
    }))
}

/// A retirement that removed its checkout, as it is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retired {
    pub identity: CheckoutIdentity,
    /// The card's claim on the board when the checkout was retired.
    pub claim: Option<ClaimId>,
    /// The diagnostic of a retirement that removed the checkout and kept its branch.
    pub retained_branch: Option<String>,
    pub at_ms: u64,
}

/// Why a removed checkout has no record. Its attachments are not reclaimable.
#[derive(Debug, thiserror::Error)]
pub enum Unrecorded {
    #[error("the machine's store refused the retirement record: {0}")]
    Store(#[from] StoreError),
    #[error(
        "instance {instance} is already recorded as retired for {repo} card {card}",
        instance = .0.instance, repo = .0.repo, card = .0.card
    )]
    Conflicting(StoredCheckoutRetirement),
}

/// Record `retired` in the machine's store. Call it after the removal succeeded and before the
/// card's lifecycle lock is released.
pub async fn record(store: &dyn EventStore, retired: Retired) -> Result<(), Unrecorded> {
    let row = StoredCheckoutRetirement {
        instance: retired.identity.instance.as_uuid(),
        repo: retired.identity.repo.to_string(),
        card: retired.identity.card.as_uuid(),
        claim: retired.claim.map(ClaimId::as_uuid),
        retained_branch: retired.retained_branch,
        retired_at_ms: retired.at_ms,
    };
    match store.record_checkout_retirement(row).await? {
        RetirementRecorded::Recorded => Ok(()),
        RetirementRecorded::Conflicting(stored) => Err(Unrecorded::Conflicting(stored)),
    }
}

/// The retirement recorded for `instance` on this machine. `None` is not evidence of anything:
/// the checkout may be live, may never have existed, or may have been removed without a record.
pub async fn retirement_of(
    store: &dyn EventStore,
    instance: CheckoutInstance,
) -> Result<Option<StoredCheckoutRetirement>, StoreError> {
    store.checkout_retirement(instance.as_uuid()).await
}
