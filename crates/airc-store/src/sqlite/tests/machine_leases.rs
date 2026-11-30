#![cfg(test)]
//! Machine leases on both stores (card ff5d9be8, MACHINE-WORKSPACE.md §4).
use super::*;
use crate::{LeaseAcquire, StoredLease};

fn lease(resource: &str, pid: u32, request: u128) -> StoredLease {
    StoredLease {
        resource: resource.into(),
        holder_pid: pid,
        holder_started: 1_000 + u64::from(pid),
        request_id: uuid::Uuid::from_u128(request),
        granted_at_ms: 10,
        renewed_at_ms: 10,
    }
}

/// The lease contract, run against any store.
async fn holds_one_holder_per_resource(store: &dyn EventStore) {
    let first = lease("deploy:continuum", 41, 1);
    assert_eq!(
        store.try_acquire_lease(first.clone()).await.unwrap(),
        LeaseAcquire::Granted,
        "a free resource is granted"
    );
    assert_eq!(
        store.try_acquire_lease(first.clone()).await.unwrap(),
        LeaseAcquire::Granted,
        "the same request delivered twice is the same grant"
    );
    let same_id_other_holder = StoredLease {
        holder_pid: 99,
        holder_started: 7,
        ..first.clone()
    };
    assert_eq!(
        store.try_acquire_lease(same_id_other_holder).await.unwrap(),
        LeaseAcquire::Conflicting(first.clone()),
        "the same request id from another holder conflicts: never a grant, the row unchanged"
    );
    let second = lease("deploy:continuum", 42, 2);
    assert_eq!(
        store.try_acquire_lease(second.clone()).await.unwrap(),
        LeaseAcquire::Held(first.clone()),
        "another request sees the holder"
    );
    assert!(
        store
            .try_acquire_lease(lease("gpu:0", 42, 3))
            .await
            .unwrap()
            == LeaseAcquire::Granted,
        "another resource is independent"
    );

    assert!(
        !store
            .renew_lease("deploy:continuum", second.request_id, 20)
            .await
            .unwrap(),
        "a non-holder cannot renew"
    );
    assert!(
        !store
            .release_lease("deploy:continuum", second.request_id)
            .await
            .unwrap(),
        "a non-holder cannot release"
    );
    assert!(
        store
            .renew_lease("deploy:continuum", first.request_id, 20)
            .await
            .unwrap(),
        "the holder renews"
    );

    // the caller proved `first` gone: the swap happens once, and a takeover from a stale view fails
    assert!(
        store.take_over_lease(&first, second.clone()).await.unwrap(),
        "takeover from the holder seen"
    );
    assert!(
        !store
            .take_over_lease(&first, lease("deploy:continuum", 43, 4))
            .await
            .unwrap(),
        "a stale takeover does not swap"
    );
    assert!(
        !store
            .renew_lease("deploy:continuum", first.request_id, 30)
            .await
            .unwrap(),
        "the taken-over holder renewing late is refused"
    );

    assert!(
        store
            .release_lease("deploy:continuum", second.request_id)
            .await
            .unwrap(),
        "the holder releases"
    );
    let third = lease("deploy:continuum", 44, 5);
    assert_eq!(
        store.try_acquire_lease(third.clone()).await.unwrap(),
        LeaseAcquire::Granted,
        "released, it is free"
    );
    let listed: Vec<String> = store
        .machine_leases(10)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.resource)
        .collect();
    assert_eq!(listed, ["deploy:continuum", "gpu:0"], "listed by resource");
    assert_eq!(
        store.machine_leases(1).await.unwrap().len(),
        1,
        "the listing is bounded"
    );
}

// what this catches: two holders of one exclusive resource, a duplicate delivery taking a second
// grant, a non-holder renewing or releasing, a stale takeover swapping, or an expired holder's late
// renewal reviving its lease (Codex on #1703), on the in-memory store.
#[tokio::test]
async fn the_memory_store_holds_one_holder_per_resource() {
    holds_one_holder_per_resource(&crate::memory::InMemoryEventStore::new()).await;
}

// what this catches: the same on SQLite, where acquire and takeover must be atomic in the database.
#[tokio::test]
async fn the_sqlite_store_holds_one_holder_per_resource() {
    holds_one_holder_per_resource(&SqliteEventStore::in_memory().await.unwrap()).await;
}

// what this catches: a daemon restart losing who holds a resource (MACHINE-WORKSPACE.md §9).
#[tokio::test]
async fn a_lease_survives_reopening_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let held = lease("port:31004", 41, 7);
    {
        let store = SqliteEventStore::open_path(&path).await.unwrap();
        assert_eq!(
            store.try_acquire_lease(held.clone()).await.unwrap(),
            LeaseAcquire::Granted
        );
    }
    let reopened = SqliteEventStore::open_path(&path).await.unwrap();
    assert_eq!(reopened.machine_leases(10).await.unwrap(), [held]);
}
