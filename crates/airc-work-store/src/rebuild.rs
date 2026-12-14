//! The driver that rebuilds rooms whose work rows cannot follow their log
//! ([`crate::WorkRows`] leaves them rebuilding and wakes it). Event-driven: it waits for the
//! store's file to settle (a filtered read of the log is exact only then), then for a wake.

use std::sync::Arc;

use airc_bus::BusError;
use airc_core::{RoomId, Settlement};
use airc_store::entities::work_projection_cursor;
use airc_store::{DerivationError, Gated, SqliteDurableSink};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use tokio::sync::Notify;

use crate::{DerivationRowError, RowsState, WorkRows};

/// Events one rebuild chunk folds while it holds the write gate. Unmeasured: the first live rebuild
/// on the M5 sets it from its chunk times (follow-up on #1731).
pub const REBUILD_CHUNK: u64 = 256;

#[derive(Debug, thiserror::Error)]
pub enum RebuildError {
    #[error("work rebuild: {0}")]
    Store(#[from] BusError),
    #[error("work rebuild: the store's settlement feed closed")]
    SettlementClosed,
}

/// Rebuilds every rebuilding room, then waits for the next wake; forever, until the store fails.
/// A room whose rebuild an event refuses is reported and left rebuilding for the next wake.
pub async fn rebuild_rooms(sink: Arc<SqliteDurableSink>, wake: Arc<Notify>) -> RebuildError {
    loop {
        if let Err(error) = settled(&sink).await {
            return error;
        }
        let rooms = match sink
            .gated(async |gated: &Gated<'_>| {
                rebuilding(gated)
                    .await
                    .map_err(|error| Box::new(error) as DerivationError)
            })
            .await
        {
            Ok(rooms) => rooms,
            Err(error) => return error.into(),
        };
        for room in rooms {
            loop {
                match WorkRows::rebuild_chunk(&sink, room, REBUILD_CHUNK).await {
                    Ok(RowsState::Rebuilding) => continue,
                    Ok(RowsState::Live) => break,
                    Err(error) => {
                        eprintln!("airc work rows: room {room} stays rebuilding: {error}");
                        break;
                    }
                }
            }
        }
        wake.notified().await;
    }
}

async fn settled(sink: &SqliteDurableSink) -> Result<(), RebuildError> {
    let mut changes = sink.settlement_changes();
    while *changes.borrow_and_update() != Settlement::Settled {
        changes
            .changed()
            .await
            .map_err(|_| RebuildError::SettlementClosed)?;
    }
    Ok(())
}

async fn rebuilding(gated: &Gated<'_>) -> Result<Vec<RoomId>, DerivationRowError> {
    Ok(work_projection_cursor::Entity::find()
        .select_only()
        .column(work_projection_cursor::Column::RoomId)
        .filter(work_projection_cursor::Column::State.eq(RowsState::Rebuilding.code()))
        .into_tuple::<uuid::Uuid>()
        .all(gated.txn())
        .await?
        .into_iter()
        .map(RoomId::from_uuid)
        .collect())
}
