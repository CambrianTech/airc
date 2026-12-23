//! Putting a checkout's retirement on record (`airc_lib::checkout_retirement`), and saying so when
//! it could not be.
//!
//! Called by the retirement that removed the checkout, while it still holds the card's lifecycle
//! lock. By then the checkout is gone, so nothing here can fail the retirement: every outcome is a
//! [`Record`], and the ones that leave no row say plainly that the checkout's attachments stay.

use std::path::Path;

use airc_lib::checkout_retirement::{self, Retired, Unrecorded};

/// Whether a removed checkout's retirement is on record in the machine's store.
#[derive(Debug)]
pub(crate) enum Record {
    /// Nothing tried to record it.
    NotAttempted,
    Recorded,
    /// The checkout was never stamped (allocated before stamps existed): there is nothing to key
    /// a record by, and none is made up.
    Unstamped,
    /// Removed, and the record was refused.
    Unrecorded(Unrecorded),
}

impl Record {
    /// Say what an owner of attachments needs to know: only a missing record is news.
    pub(crate) fn report(&self, card: airc_lib::WorkCardId) {
        let why = match self {
            Record::Recorded | Record::NotAttempted => return,
            Record::Unstamped => "it was never stamped with an instance".to_owned(),
            Record::Unrecorded(why) => why.to_string(),
        };
        eprintln!("airc: {card} checkout REMOVED BUT UNRECORDED: {why}; its attachments stay");
    }
}

/// Record `retired`, a retirement that has already removed its checkout; `None` is a checkout that
/// carried no stamp.
pub(crate) async fn write(home: &Path, retired: Option<Retired>) -> Record {
    let Some(retired) = retired else {
        return Record::Unstamped;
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
    use airc_lib::checkout_retirement::CheckoutIdentity;
    use airc_lib::work_worktree::CheckoutInstance;
    use airc_work::{RepoId, WorkCardId};

    fn retired(instance: u128, card: u128) -> Retired {
        Retired {
            identity: CheckoutIdentity {
                instance: CheckoutInstance::from(uuid::Uuid::from_u128(instance)),
                repo: RepoId::new("CambrianTech/continuum").unwrap(),
                card: WorkCardId::from_uuid(uuid::Uuid::from_u128(card)),
            },
            claim: None,
            retained_branch: None,
            at_ms: 5,
        }
    }

    // what this catches: an instance mismatch. A second checkout reporting an instance that is
    // already recorded for another card is refused as unrecorded and the first row stays; and a
    // checkout that was never stamped is not given a made-up instance.
    #[tokio::test]
    async fn a_second_card_on_a_recorded_instance_is_unrecorded_and_an_unstamped_one_has_no_row() {
        airc_lib::store_admission::install();
        let home = tempfile::tempdir().unwrap();
        assert!(matches!(write(home.path(), None).await, Record::Unstamped));
        assert!(matches!(
            write(home.path(), Some(retired(1, 10))).await,
            Record::Recorded
        ));
        let refused = write(home.path(), Some(retired(1, 11))).await;
        assert!(
            matches!(&refused, Record::Unrecorded(Unrecorded::Conflicting(first)) if first.card == uuid::Uuid::from_u128(10)),
            "{refused:?}"
        );
    }
}
