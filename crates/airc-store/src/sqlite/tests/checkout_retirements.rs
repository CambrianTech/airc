#![cfg(test)]
//! Checkout retirements on both stores (continuum card 8f4d85b9).
use super::*;
use crate::{RetirementRecorded, StoredCheckoutRetirement};

fn retirement(instance: u128, repo: &str, card: u128) -> StoredCheckoutRetirement {
    StoredCheckoutRetirement {
        instance: uuid::Uuid::from_u128(instance),
        repo: repo.into(),
        card: uuid::Uuid::from_u128(card),
        claim: Some(uuid::Uuid::from_u128(card + 1)),
        retained_branch: None,
        retired_at_ms: 10,
    }
}

/// The retirement contract, run against any store.
// what this catches: the record is the only evidence a checkout's attachments may be reclaimed on,
// so it must never be rewritten to name another checkout, and an instance nobody retired must read
// as absent (absence is not evidence, and the reader treats it so).
async fn a_retirement_is_recorded_once_and_never_rewritten(store: &dyn EventStore) {
    let first = retirement(1, "CambrianTech/continuum", 100);
    assert_eq!(
        store.checkout_retirement(first.instance).await.unwrap(),
        None,
        "an instance nobody retired has no row"
    );
    assert_eq!(
        store
            .record_checkout_retirement(first.clone())
            .await
            .unwrap(),
        RetirementRecorded::Recorded
    );
    let later_report = StoredCheckoutRetirement {
        claim: None,
        retained_branch: Some("kept".into()),
        retired_at_ms: 99,
        ..first.clone()
    };
    assert_eq!(
        store
            .record_checkout_retirement(later_report)
            .await
            .unwrap(),
        RetirementRecorded::Recorded,
        "the same retirement reported twice is one retirement"
    );
    assert_eq!(
        store.checkout_retirement(first.instance).await.unwrap(),
        Some(first.clone()),
        "and the first report's facts stay"
    );
    for other in [
        retirement(1, "CambrianTech/airc", 100),
        retirement(1, "CambrianTech/continuum", 200),
    ] {
        assert_eq!(
            store.record_checkout_retirement(other).await.unwrap(),
            RetirementRecorded::Conflicting(first.clone()),
            "an instance names one checkout: another repo or card is refused"
        );
    }
    assert_eq!(
        store.checkout_retirement(first.instance).await.unwrap(),
        Some(first),
        "a refused report rewrote nothing"
    );
    assert_eq!(
        store
            .checkout_retirement(uuid::Uuid::from_u128(2))
            .await
            .unwrap(),
        None,
        "the same card's next checkout is another instance, with no row of its own"
    );
}

#[tokio::test]
async fn the_memory_store_records_a_retirement_once() {
    a_retirement_is_recorded_once_and_never_rewritten(&crate::memory::InMemoryEventStore::new())
        .await;
}

#[tokio::test]
async fn the_sqlite_store_records_a_retirement_once() {
    a_retirement_is_recorded_once_and_never_rewritten(
        &SqliteEventStore::in_memory().await.unwrap(),
    )
    .await;
}

// what this catches: evidence lost across a daemon restart, after which a retired checkout's
// attachments could never be reclaimed.
#[tokio::test]
async fn a_retirement_survives_reopening_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let retired = StoredCheckoutRetirement {
        retained_branch: Some("checkout removed; branch kept".into()),
        ..retirement(7, "CambrianTech/continuum", 70)
    };
    {
        let store = SqliteEventStore::open_path(&path).await.unwrap();
        assert_eq!(
            store
                .record_checkout_retirement(retired.clone())
                .await
                .unwrap(),
            RetirementRecorded::Recorded
        );
    }
    let reopened = SqliteEventStore::open_path(&path).await.unwrap();
    assert_eq!(
        reopened
            .checkout_retirement(retired.instance)
            .await
            .unwrap(),
        Some(retired)
    );
}
