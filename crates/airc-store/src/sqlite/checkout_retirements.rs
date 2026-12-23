//! Checkout retirements on SQLite: insert-if-absent, then the stored row answers a repeat.

use super::*;
use crate::checkout_retirement::{RetirementRecorded, StoredCheckoutRetirement};
use crate::entities::checkout_retirement;
use uuid::Uuid;

impl SqliteEventStore {
    pub async fn record_checkout_retirement(
        &self,
        retirement: StoredCheckoutRetirement,
    ) -> Result<RetirementRecorded, StoreError> {
        let _write = self.admit_write().await?;
        let inserted = checkout_retirement::Entity::insert(retirement_row(&retirement)?)
            .on_conflict(
                OnConflict::column(checkout_retirement::Column::Instance)
                    .do_nothing()
                    .to_owned(),
            )
            .exec(&self.db)
            .await;
        match inserted {
            Ok(_) => return Ok(RetirementRecorded::Recorded),
            Err(sea_orm::DbErr::RecordNotInserted) => {}
            Err(error) => return Err(StoreError::Database(error)),
        }
        // Rows are never deleted, so the row that refused the insert is there to read.
        let stored =
            self.checkout_retirement(retirement.instance)
                .await?
                .ok_or(StoreError::NotFound(
                    "checkout_retirements: the row that refused an insert is gone",
                ))?;
        Ok(stored.answer(&retirement))
    }

    pub async fn checkout_retirement(
        &self,
        instance: Uuid,
    ) -> Result<Option<StoredCheckoutRetirement>, StoreError> {
        checkout_retirement::Entity::find_by_id(instance)
            .one(&self.db)
            .await?
            .map(stored_retirement)
            .transpose()
    }
}

fn retirement_row(
    retirement: &StoredCheckoutRetirement,
) -> Result<checkout_retirement::ActiveModel, StoreError> {
    Ok(checkout_retirement::ActiveModel {
        instance: Set(retirement.instance),
        repo: Set(retirement.repo.clone()),
        card: Set(retirement.card),
        claim: Set(retirement.claim),
        retained_branch: Set(retirement.retained_branch.clone()),
        retired_at_ms: Set(u64_to_i64(
            "checkout_retirements.retired_at_ms",
            retirement.retired_at_ms,
        )?),
    })
}

fn stored_retirement(
    row: checkout_retirement::Model,
) -> Result<StoredCheckoutRetirement, StoreError> {
    Ok(StoredCheckoutRetirement {
        instance: row.instance,
        repo: row.repo,
        card: row.card,
        claim: row.claim,
        retained_branch: row.retained_branch,
        retired_at_ms: i64_to_u64("checkout_retirements.retired_at_ms", row.retired_at_ms)?,
    })
}
