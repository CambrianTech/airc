//! Putting a checkout's retirement on record (`airc_lib::checkout_retirement`), and saying so when
//! it could not be.
//!
//! Called by the retirement that removed the checkout, while it still holds the card's lifecycle
//! lock. By then the checkout is gone, so nothing here can fail the retirement: every outcome is a
//! [`Record`], and the three that leave no row say plainly that the checkout's attachments stay.

use std::path::Path;

use airc_lib::checkout_retirement::{self, CheckoutIdentity, Retired, Unrecorded};
use airc_work::{ClaimId, WorkCardId};

/// Whether a removed checkout's retirement is on record in the machine's store.
#[derive(Debug)]
pub(crate) enum Record {
    /// Nothing tried to record it.
    NotAttempted,
    Recorded,
    /// The checkout carried no instance (allocated before instances existed): there is nothing
    /// to key a record by, and none is made up.
    NoInstance,
    /// Its allocation evidence could not be read before removal.
    Unidentified(String),
    /// Removed, and the record was refused.
    Unrecorded(Unrecorded),
}

impl Record {
    /// Say what an owner of attachments needs to know: only a missing record is news.
    pub(crate) fn report(&self, card: airc_lib::WorkCardId) {
        let why = match self {
            Record::Recorded | Record::NotAttempted => return,
            Record::NoInstance => "it carried no instance".to_owned(),
            Record::Unidentified(why) => format!("its allocation evidence was unreadable ({why})"),
            Record::Unrecorded(why) => why.to_string(),
        };
        eprintln!("airc: {card} checkout REMOVED BUT UNRECORDED: {why}; its attachments stay");
    }
}

/// Who the retirement was for, as the board showed the card under the lock.
pub(crate) struct For {
    pub(crate) card: WorkCardId,
    pub(crate) claim: Option<ClaimId>,
}

/// Record the retirement of the checkout `identity` named. `identity` is what was read before
/// the removal.
pub(crate) async fn write(
    home: &Path,
    identity: Result<Option<CheckoutIdentity>, String>,
    whom: For,
    retained_branch: Option<String>,
    at_ms: u64,
) -> Record {
    let identity = match identity {
        Ok(Some(identity)) => identity,
        Ok(None) => return Record::NoInstance,
        Err(why) => return Record::Unidentified(why),
    };
    let retired = Retired {
        identity,
        card: whom.card,
        claim: whom.claim,
        retained_branch,
        at_ms,
    };
    match in_machine_store(home, retired).await {
        Ok(()) => Record::Recorded,
        Err(why) => Record::Unrecorded(why),
    }
}

async fn in_machine_store(home: &Path, retired: Retired) -> Result<(), Unrecorded> {
    let store = airc_store::SqliteEventStore::open_path(
        &airc_lib::machine_account_home(home).join("events.sqlite"),
    )
    .await?;
    checkout_retirement::record(&store, retired).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_lib::work_worktree::CheckoutInstance;
    use airc_work::RepoId;

    fn identity(instance: u128) -> CheckoutIdentity {
        CheckoutIdentity {
            instance: CheckoutInstance::from(uuid::Uuid::from_u128(instance)),
            repo: RepoId::new("CambrianTech/continuum").unwrap(),
        }
    }

    fn retired(instance: u128, card: u128) -> Retired {
        Retired {
            identity: identity(instance),
            card: WorkCardId::from_uuid(uuid::Uuid::from_u128(card)),
            claim: None,
            retained_branch: None,
            at_ms: 5,
        }
    }

    async fn stored(home: &Path, instance: u128) -> Option<airc_store::StoredCheckoutRetirement> {
        let store = airc_store::SqliteEventStore::open_path(
            &airc_lib::machine_account_home(home).join("events.sqlite"),
        )
        .await
        .unwrap();
        checkout_retirement::retirement_of(
            &store,
            CheckoutInstance::from(uuid::Uuid::from_u128(instance)),
        )
        .await
        .unwrap()
    }

    // what this catches: the evidence a checkout's attachments are reclaimed on must be exactly
    // what was read before removal, and must be readable back from the machine's store by the
    // instance alone. And an instance mismatch: a second checkout claiming a retired instance for
    // another card is refused, reported as unrecorded, and the first row stays.
    #[tokio::test]
    async fn a_retirement_is_readable_by_its_instance_and_a_second_claim_on_it_is_unrecorded() {
        airc_lib::store_admission::install();
        let home = tempfile::tempdir().unwrap();
        in_machine_store(home.path(), retired(1, 10)).await.unwrap();
        let row = stored(home.path(), 1).await.expect("recorded");
        assert_eq!(
            (row.repo.as_str(), row.card),
            ("CambrianTech/continuum", uuid::Uuid::from_u128(10))
        );
        assert_eq!(
            stored(home.path(), 2).await,
            None,
            "another instance has no row"
        );

        let refused = in_machine_store(home.path(), retired(1, 11)).await;
        assert!(
            matches!(&refused, Err(Unrecorded::Conflicting(first)) if first.card == uuid::Uuid::from_u128(10)),
            "{refused:?}"
        );
        assert_eq!(
            stored(home.path(), 1).await,
            Some(row),
            "the first row is untouched"
        );
    }

    // what this catches (Codex on continuum 8f4d85b9): a record write that fails after the
    // checkout is already removed must be reported as removed-but-unrecorded and must leave no
    // row, so nothing is reclaimed on it; and a checkout with no instance, or whose evidence was
    // unreadable, is never given a made-up one.
    #[tokio::test]
    async fn a_failed_write_and_a_checkout_without_identity_leave_no_row() {
        airc_lib::store_admission::install();
        let home = tempfile::tempdir().unwrap();
        let whom = || For {
            card: WorkCardId::from_uuid(uuid::Uuid::from_u128(20)),
            claim: None,
        };
        assert!(matches!(
            write(home.path(), Ok(None), whom(), None, 5).await,
            Record::NoInstance
        ));
        assert!(matches!(
            write(home.path(), Err("unreadable".into()), whom(), None, 5).await,
            Record::Unidentified(_)
        ));

        // The machine's store cannot be opened: its database path is a directory.
        let broken = tempfile::tempdir().unwrap();
        let machine = airc_lib::machine_account_home(broken.path());
        std::fs::create_dir_all(machine.as_path().join("events.sqlite")).unwrap();
        let outcome = write(broken.path(), Ok(Some(identity(3))), whom(), None, 5).await;
        assert!(
            matches!(outcome, Record::Unrecorded(Unrecorded::Store(_))),
            "{outcome:?}"
        );
    }
}
