//! Machine leases: one exclusive resource on this machine, one holder (MACHINE-WORKSPACE.md §4,
//! card ff5d9be8). The store swaps holders atomically; this decides who may be taken over: a holder
//! is its incarnation (pid and start time), and only one no longer running is replaced, so a lease
//! ends because its holder ended, never because a timer guessed. A holder that spawns children is
//! the job runner's (slice 2), which keeps its lease until its whole process group has ended.

use airc_core::process_incarnation::Incarnation;
use airc_store::{EventStore, LeaseAcquire, StoreError, StoredLease};
use uuid::Uuid;

/// A request for `resource` by `holder`. `request_id` names the request: delivered twice, it is the
/// same request and the same grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRequest {
    pub resource: String,
    pub holder: Incarnation,
    pub request_id: Uuid,
}

/// Why a lease ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleasedBy {
    /// Its holder released it.
    Holder,
    /// Its holder's process is no longer running (its pid gone, or reused by another process).
    HolderExited,
}

/// What an acquire did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    /// The resource was free, or already this request's.
    Granted,
    /// A running holder has it.
    Held(StoredLease),
    /// Its holder had ended, so the lease passed to this request.
    TookOver { from: StoredLease, by: ReleasedBy },
}

/// Ask for `request.resource` at `now_ms`.
pub async fn acquire(
    store: &dyn EventStore,
    request: &LeaseRequest,
    now_ms: u64,
) -> Result<Acquired, StoreError> {
    let lease = StoredLease {
        resource: request.resource.clone(),
        holder_pid: request.holder.pid,
        holder_started: request.holder.started,
        request_id: request.request_id,
        granted_at_ms: now_ms,
        renewed_at_ms: now_ms,
    };
    let held = match store.try_acquire_lease(lease.clone()).await? {
        LeaseAcquire::Granted => return Ok(Acquired::Granted),
        LeaseAcquire::Held(held) => held,
    };
    if holder_of(&held).is_running() {
        return Ok(Acquired::Held(held));
    }
    if store.take_over_lease(&held, lease.clone()).await? {
        return Ok(Acquired::TookOver {
            from: held,
            by: ReleasedBy::HolderExited,
        });
    }
    // Another request took it over first: whoever holds it now is judged the same way.
    match store.try_acquire_lease(lease).await? {
        LeaseAcquire::Granted => Ok(Acquired::Granted),
        LeaseAcquire::Held(now_held) => Ok(Acquired::Held(now_held)),
    }
}

/// Renew `resource` for `request_id`; false when that request no longer holds it, so a holder that
/// was taken over learns it, typed, instead of reviving the lease.
pub async fn renew(
    store: &dyn EventStore,
    resource: &str,
    request_id: Uuid,
    now_ms: u64,
) -> Result<bool, StoreError> {
    store.renew_lease(resource, request_id, now_ms).await
}

/// Release `resource` if `request_id` holds it; returns whether it did.
pub async fn release(
    store: &dyn EventStore,
    resource: &str,
    request_id: Uuid,
) -> Result<bool, StoreError> {
    store.release_lease(resource, request_id).await
}

/// The machine's leases, at most `limit`, each with whether its holder is still running.
pub async fn list(
    store: &dyn EventStore,
    limit: u64,
) -> Result<Vec<(StoredLease, bool)>, StoreError> {
    Ok(store
        .machine_leases(limit)
        .await?
        .into_iter()
        .map(|lease| {
            let running = holder_of(&lease).is_running();
            (lease, running)
        })
        .collect())
}

fn holder_of(lease: &StoredLease) -> Incarnation {
    Incarnation {
        pid: lease.holder_pid,
        started: lease.holder_started,
    }
}

#[cfg(test)]
#[path = "machine_lease/tests.rs"]
mod tests;
