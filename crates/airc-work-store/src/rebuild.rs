//! The driver that rebuilds rooms whose work rows cannot follow their log
//! ([`crate::WorkRows`] leaves them rebuilding and wakes it). Event-driven: it waits for the
//! store's file to settle (a filtered read of the log is exact only then), then for a wake.

use std::sync::Arc;

use airc_bus::BusError;
use airc_core::{RoomId, Settlement};
use airc_store::entities::work_projection_cursor;
use airc_store::{DerivationError, Gated, SqliteDurableSink};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use tokio::sync::Notify;

use crate::{DerivationRowError, RowsState, WorkRows};

/// Events one rebuild chunk folds while it holds the write gate (appends wait that long). Measured
/// 2026-12-14 on a VACUUM INTO copy of the M5's store (rows_parity, release, room 11c1a7ac, 118,609
/// work events): a chunk costs ~41 us per event, the whole rebuild is flat in chunk size (32: 5.9 s,
/// 64: 5.4 s, 128: 4.9 s, 256: 5.1 s, 1024: 4.8 s), and 128 holds the gate least at its worst
/// (p50 5.2 ms, max 13.8 ms; 256: max 38.3 ms; 1024: p50 40.7 ms).
pub const REBUILD_CHUNK: u64 = 128;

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
        // one rebuilding room at a time, in room order: a room a refusal leaves rebuilding is passed, not re-read
        let mut after = None;
        loop {
            let room = match sink
                .gated(async |gated: &Gated<'_>| {
                    next_rebuilding(gated, after)
                        .await
                        .map_err(|error| Box::new(error) as DerivationError)
                })
                .await
            {
                Ok(Some(room)) => room,
                Ok(None) => break,
                Err(error) => return error.into(),
            };
            after = Some(room);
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

/// The first rebuilding room after `after`, in room order.
async fn next_rebuilding(
    gated: &Gated<'_>,
    after: Option<RoomId>,
) -> Result<Option<RoomId>, DerivationRowError> {
    let mut query = work_projection_cursor::Entity::find()
        .select_only()
        .column(work_projection_cursor::Column::RoomId)
        .filter(work_projection_cursor::Column::State.eq(RowsState::Rebuilding.code()))
        .order_by_asc(work_projection_cursor::Column::RoomId);
    if let Some(after) = after {
        query = query.filter(work_projection_cursor::Column::RoomId.gt(after.as_uuid()));
    }
    Ok(query
        .into_tuple::<uuid::Uuid>()
        .one(gated.txn())
        .await?
        .map(RoomId::from_uuid))
}
