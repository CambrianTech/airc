//! Machine leases on SQLite: insert-if-absent to acquire, compare-and-set on the holder's request
//! to take over, renew and release (MACHINE-WORKSPACE.md §4, card ff5d9be8).

use super::*;
use crate::entities::machine_lease;
use crate::machine_lease::{LeaseAcquire, StoredLease};
use uuid::Uuid;

impl SqliteEventStore {
    pub async fn try_acquire_lease(&self, lease: StoredLease) -> Result<LeaseAcquire, StoreError> {
        let _write = self.admit_write().await?;
        // A holder that releases between the refused insert and the read leaves nothing to read: the
        // insert is tried again. Each pass either inserts or reads a holder, so two settle it; the
        // third is the bound a release racing every pass would need.
        for _ in 0..3 {
            let inserted = machine_lease::Entity::insert(lease_row(&lease)?)
                .on_conflict(
                    OnConflict::column(machine_lease::Column::Resource)
                        .do_nothing()
                        .to_owned(),
                )
                .exec(&self.db)
                .await;
            match inserted {
                Ok(_) => return Ok(LeaseAcquire::Granted),
                Err(sea_orm::DbErr::RecordNotInserted) => {}
                Err(error) => return Err(StoreError::Database(error)),
            }
            if let Some(held) = machine_lease::Entity::find_by_id(lease.resource.clone())
                .one(&self.db)
                .await?
            {
                let held = stored_lease(held)?;
                return Ok(if held.request_id == lease.request_id {
                    LeaseAcquire::Granted
                } else {
                    LeaseAcquire::Held(held)
                });
            }
        }
        Err(StoreError::NotFound(
            "machine_leases: released and retaken on every attempt",
        ))
    }

    pub async fn take_over_lease(
        &self,
        held: &StoredLease,
        lease: StoredLease,
    ) -> Result<bool, StoreError> {
        let _write = self.admit_write().await?;
        let swapped = machine_lease::Entity::update_many()
            .col_expr(
                machine_lease::Column::HolderPid,
                Expr::value(u64_to_i64(
                    "machine_leases.holder_pid",
                    u64::from(lease.holder_pid),
                )?),
            )
            .col_expr(
                machine_lease::Column::HolderStarted,
                Expr::value(u64_to_i64(
                    "machine_leases.holder_started",
                    lease.holder_started,
                )?),
            )
            .col_expr(
                machine_lease::Column::RequestId,
                Expr::value(lease.request_id),
            )
            .col_expr(
                machine_lease::Column::GrantedAtMs,
                Expr::value(u64_to_i64(
                    "machine_leases.granted_at_ms",
                    lease.granted_at_ms,
                )?),
            )
            .col_expr(
                machine_lease::Column::RenewedAtMs,
                Expr::value(u64_to_i64(
                    "machine_leases.renewed_at_ms",
                    lease.renewed_at_ms,
                )?),
            )
            .filter(machine_lease::Column::Resource.eq(held.resource.as_str()))
            .filter(machine_lease::Column::RequestId.eq(held.request_id))
            .exec(&self.db)
            .await?;
        Ok(swapped.rows_affected == 1)
    }

    pub async fn renew_lease(
        &self,
        resource: &str,
        request_id: Uuid,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let _write = self.admit_write().await?;
        let renewed = machine_lease::Entity::update_many()
            .col_expr(
                machine_lease::Column::RenewedAtMs,
                Expr::value(u64_to_i64("machine_leases.renewed_at_ms", now_ms)?),
            )
            .filter(machine_lease::Column::Resource.eq(resource))
            .filter(machine_lease::Column::RequestId.eq(request_id))
            .exec(&self.db)
            .await?;
        Ok(renewed.rows_affected == 1)
    }

    pub async fn release_lease(
        &self,
        resource: &str,
        request_id: Uuid,
    ) -> Result<bool, StoreError> {
        let _write = self.admit_write().await?;
        let released = machine_lease::Entity::delete_many()
            .filter(machine_lease::Column::Resource.eq(resource))
            .filter(machine_lease::Column::RequestId.eq(request_id))
            .exec(&self.db)
            .await?;
        Ok(released.rows_affected == 1)
    }

    pub async fn machine_leases(&self, limit: u64) -> Result<Vec<StoredLease>, StoreError> {
        machine_lease::Entity::find()
            .order_by_asc(machine_lease::Column::Resource)
            .limit(limit)
            .all(&self.db)
            .await?
            .into_iter()
            .map(stored_lease)
            .collect()
    }
}

fn lease_row(lease: &StoredLease) -> Result<machine_lease::ActiveModel, StoreError> {
    Ok(machine_lease::ActiveModel {
        resource: Set(lease.resource.clone()),
        holder_pid: Set(u64_to_i64(
            "machine_leases.holder_pid",
            u64::from(lease.holder_pid),
        )?),
        holder_started: Set(u64_to_i64(
            "machine_leases.holder_started",
            lease.holder_started,
        )?),
        request_id: Set(lease.request_id),
        granted_at_ms: Set(u64_to_i64(
            "machine_leases.granted_at_ms",
            lease.granted_at_ms,
        )?),
        renewed_at_ms: Set(u64_to_i64(
            "machine_leases.renewed_at_ms",
            lease.renewed_at_ms,
        )?),
    })
}

fn stored_lease(row: machine_lease::Model) -> Result<StoredLease, StoreError> {
    let holder_pid = i64_to_u64("machine_leases.holder_pid", row.holder_pid)?;
    Ok(StoredLease {
        resource: row.resource,
        holder_pid: u32::try_from(holder_pid).map_err(|_| StoreError::InvalidStoredValue {
            field: "machine_leases.holder_pid",
            value: i128::from(holder_pid),
        })?,
        holder_started: i64_to_u64("machine_leases.holder_started", row.holder_started)?,
        request_id: row.request_id,
        granted_at_ms: i64_to_u64("machine_leases.granted_at_ms", row.granted_at_ms)?,
        renewed_at_ms: i64_to_u64("machine_leases.renewed_at_ms", row.renewed_at_ms)?,
    })
}
