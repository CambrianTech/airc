//! Machine leases: one exclusive resource on this machine, one holder (MACHINE-WORKSPACE.md §4,
//! card ff5d9be8). The store swaps holders atomically; this decides who may be taken over: a holder
//! is its incarnation (pid and start time), and only one the OS says has ended is replaced, so a
//! lease ends because its holder ended, never because a timer guessed, and never because a read
//! could not tell (Codex on #1705: an access-denied read keeps the lease). A holder that spawns
//! children is the job runner's (slice 2), which keeps its lease until its whole process group has
//! ended.

use airc_core::process_incarnation::{Incarnation, Liveness, Observed, Unobservable};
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
    /// Its holder could not be observed, so it keeps the lease: nothing is concluded from a read
    /// that could not tell.
    HeldUnobserved {
        lease: StoredLease,
        unobservable: Unobservable,
    },
    /// Its holder had ended, so the lease passed to this request.
    TookOver { from: StoredLease, by: ReleasedBy },
    /// This request id already holds it for another holder: conflicting input, refused; the lease is
    /// unchanged.
    Conflicting(StoredLease),
}

/// How a holder's pid is read: the OS in production ([`OsProbe`]); a test injects the reads it
/// needs (an access-denied one) rather than finding a process it cannot see.
pub trait HolderProbe: Sync {
    fn observe(&self, pid: u32) -> Observed;
}

/// The OS's own answer.
pub struct OsProbe;

impl HolderProbe for OsProbe {
    fn observe(&self, pid: u32) -> Observed {
        Incarnation::observe(pid)
    }
}

/// Ask for `request.resource` at `now_ms`.
pub async fn acquire(
    store: &dyn EventStore,
    probe: &dyn HolderProbe,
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
        LeaseAcquire::Conflicting(held) => return Ok(Acquired::Conflicting(held)),
    };
    match liveness(probe, &held) {
        Liveness::Running => return Ok(Acquired::Held(held)),
        Liveness::Unknown(unobservable) => {
            return Ok(Acquired::HeldUnobserved {
                lease: held,
                unobservable,
            })
        }
        Liveness::Ended => {}
    }
    if store.take_over_lease(&held, lease.clone()).await? {
        return Ok(Acquired::TookOver {
            from: held,
            by: ReleasedBy::HolderExited,
        });
    }
    // Another request took it over first: whoever holds it now is judged the same way next time.
    match store.try_acquire_lease(lease).await? {
        LeaseAcquire::Granted => Ok(Acquired::Granted),
        LeaseAcquire::Held(now_held) => Ok(Acquired::Held(now_held)),
        LeaseAcquire::Conflicting(now_held) => Ok(Acquired::Conflicting(now_held)),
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

/// The machine's leases, at most `limit`, each with its holder's liveness.
pub async fn list(
    store: &dyn EventStore,
    probe: &dyn HolderProbe,
    limit: u64,
) -> Result<Vec<(StoredLease, Liveness)>, StoreError> {
    Ok(store
        .machine_leases(limit)
        .await?
        .into_iter()
        .map(|lease| {
            let liveness = liveness(probe, &lease);
            (lease, liveness)
        })
        .collect())
}

fn liveness(probe: &dyn HolderProbe, lease: &StoredLease) -> Liveness {
    let holder = Incarnation {
        pid: lease.holder_pid,
        started: lease.holder_started,
    };
    holder.liveness_from(probe.observe(holder.pid))
}

#[cfg(test)]
#[path = "machine_lease/tests.rs"]
mod tests;
