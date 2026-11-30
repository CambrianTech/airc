//! `airc lease` over the machine account's store (card ff5d9be8): the same `events.sqlite` the
//! daemon owns, so every scope and every project on this machine account sees one lease table.

use std::error::Error;
use std::path::Path;

use airc_core::process_incarnation::{Incarnation, Liveness, Observed, Unobservable};
use airc_lib::machine_lease::{self, Acquired, LeaseRequest, OsProbe};
use airc_store::{EventStore, SqliteEventStore, StoredLease};
use uuid::Uuid;

use crate::machine_lease_cli::{LeaseAction, LeaseArgs};
use crate::work_commands::now_ms;

/// The exit status of an acquire whose resource is held: EX_TEMPFAIL, "try again later", the same
/// status a held GitHub call exits with.
const HELD_EXIT: u8 = 75;

/// Why a lease command did not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum LeaseRefused {
    #[error("{resource} is held by pid {} (request {}, since {} ms)", .lease.holder_pid, .lease.request_id, .lease.granted_at_ms)]
    Held {
        resource: String,
        lease: StoredLease,
    },
    #[error("{resource} is held by pid {} (request {}), whose process could not be observed ({unobservable}); the lease stays until its exit is confirmed", .lease.holder_pid, .lease.request_id)]
    HeldUnobserved {
        resource: String,
        lease: StoredLease,
        unobservable: Unobservable,
    },
    #[error("no running process has pid {0}: a lease needs a live holder")]
    NoHolder(u32),
    #[error("{0}: a lease needs a holder that can be observed")]
    HolderUnobservable(Unobservable),
    #[error("request {} already holds {resource} for pid {}: the same request id from another process is conflicting input", .lease.request_id, .lease.holder_pid)]
    Conflicting {
        resource: String,
        lease: StoredLease,
    },
    #[error("request {request_id} does not hold {resource}")]
    NotHolder { resource: String, request_id: Uuid },
}

/// The exit status for `error` when it is a lease refusal: 75 for a held resource, 1 otherwise.
pub fn command_exit_code(error: &(dyn Error + 'static)) -> Option<u8> {
    match error.downcast_ref::<LeaseRefused>()? {
        LeaseRefused::Held { .. } | LeaseRefused::HeldUnobserved { .. } => Some(HELD_EXIT),
        LeaseRefused::NoHolder(_)
        | LeaseRefused::HolderUnobservable(_)
        | LeaseRefused::Conflicting { .. }
        | LeaseRefused::NotHolder { .. } => Some(1),
    }
}

pub async fn run(home: &Path, args: LeaseArgs) -> Result<(), Box<dyn Error>> {
    let store =
        SqliteEventStore::open_path(&airc_lib::machine_account_home(home).join("events.sqlite"))
            .await?;
    run_on(&store, args.action).await
}

async fn run_on(store: &dyn EventStore, action: LeaseAction) -> Result<(), Box<dyn Error>> {
    match action {
        LeaseAction::Acquire {
            resource,
            holder_pid,
            request_id,
        } => {
            let holder = match Incarnation::observe(holder_pid) {
                Observed::Running(holder) => holder,
                Observed::Gone => return Err(LeaseRefused::NoHolder(holder_pid).into()),
                Observed::Unobservable(unobservable) => {
                    return Err(LeaseRefused::HolderUnobservable(unobservable).into())
                }
            };
            let request = LeaseRequest {
                resource: resource.clone(),
                holder,
                request_id: request_id.unwrap_or_else(Uuid::new_v4),
            };
            match machine_lease::acquire(store, &OsProbe, &request, now_ms()).await? {
                Acquired::Granted => {
                    println!("granted {resource} request_id={}", request.request_id)
                }
                Acquired::TookOver { from, by } => println!(
                    "granted {resource} request_id={} (took over from pid {}: {by:?})",
                    request.request_id, from.holder_pid
                ),
                Acquired::Held(lease) => return Err(LeaseRefused::Held { resource, lease }.into()),
                Acquired::Conflicting(lease) => {
                    return Err(LeaseRefused::Conflicting { resource, lease }.into())
                }
                Acquired::HeldUnobserved {
                    lease,
                    unobservable,
                } => {
                    return Err(LeaseRefused::HeldUnobserved {
                        resource,
                        lease,
                        unobservable,
                    }
                    .into())
                }
            }
        }
        LeaseAction::Renew {
            resource,
            request_id,
        } => {
            if !machine_lease::renew(store, &resource, request_id, now_ms()).await? {
                return Err(LeaseRefused::NotHolder {
                    resource,
                    request_id,
                }
                .into());
            }
            println!("renewed {resource} request_id={request_id}");
        }
        LeaseAction::Release {
            resource,
            request_id,
        } => {
            if !machine_lease::release(store, &resource, request_id).await? {
                return Err(LeaseRefused::NotHolder {
                    resource,
                    request_id,
                }
                .into());
            }
            println!("released {resource} request_id={request_id}");
        }
        LeaseAction::List { limit } => {
            for (lease, liveness) in machine_lease::list(store, &OsProbe, limit).await? {
                let holder = match liveness {
                    Liveness::Running => "running".to_string(),
                    Liveness::Ended => "ended".to_string(),
                    Liveness::Unknown(unobservable) => format!("unknown ({})", unobservable.reason),
                };
                println!(
                    "{}  pid={} {}  request_id={}  granted_at_ms={}  renewed_at_ms={}",
                    lease.resource,
                    lease.holder_pid,
                    holder,
                    lease.request_id,
                    lease.granted_at_ms,
                    lease.renewed_at_ms
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "machine_lease_commands/tests.rs"]
mod tests;
