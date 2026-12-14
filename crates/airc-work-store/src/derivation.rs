//! The work board's rows, derived in the append that stores each work event
//! (`rust-sqlite-substrate.md`, "The work board is rows"; the store's seam is
//! `airc_store::AppendDerivation`), and rebuilt from the room's log when they cannot follow it.
//!
//! Each room's cursor row holds the last event its rows hold and their state:
//! - **Live**: an append folds each new work event after the cursor and moves the cursor to it.
//! - **Rebuilding**: the rows hold the room's log through the cursor (nothing, for none); appends
//!   leave them to the rebuild, which folds the log a chunk at a time, each chunk its own
//!   transaction under the store's write gate, and goes live in the chunk that reaches the tip, so
//!   no event can arrive between reaching the tip and going live.
//!
//! A room enters Rebuilding from nothing, in the transaction that finds it so: a room never
//! derived, an event at or behind the cursor (late), or an event the fold refuses. A late event
//! during a rebuild restarts it, since the rows it already holds lack that event.

use std::collections::HashMap;

use airc_bus::envelope::{Cursor, Envelope};
use airc_bus::Seq;
use airc_core::{Body, EventId, RoomId};
use airc_store::entities::work_projection_cursor;
use airc_store::{AppendDerivation, DerivationError, Gated, SqliteDurableSink};
use airc_work::{
    decode_work_source, fold, is_work_event, work_event_subscription, FoldError, WorkReplayError,
    WorkSource,
};
use async_trait::async_trait;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseTransaction, EntityTrait};

use crate::BoardRows;

/// A room's board rows: live through their cursor, or being rebuilt from the room's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowsState {
    Live,
    Rebuilding,
}

impl RowsState {
    /// The stored code. Stored, so never renumbered.
    pub fn code(self) -> i16 {
        match self {
            Self::Live => 0,
            Self::Rebuilding => 1,
        }
    }

    pub fn from_code(code: i16) -> Option<Self> {
        match code {
            0 => Some(Self::Live),
            1 => Some(Self::Rebuilding),
            _ => None,
        }
    }
}

/// An event's position in its room's owner order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub epoch: u64,
    pub counter: u64,
    pub event_id: uuid::Uuid,
}

impl Position {
    fn of(event: &Envelope) -> Self {
        Self {
            epoch: event.seq.epoch,
            counter: event.seq.counter,
            event_id: event.event_id.as_uuid(),
        }
    }

    fn cursor(self) -> Cursor {
        Cursor::new(
            Seq::new(self.epoch, self.counter),
            EventId::from_uuid(self.event_id),
        )
    }
}

/// A room's cursor row, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoomCursor {
    /// The last event the rows hold; `None` while a rebuild has folded nothing.
    pub through: Option<Position>,
    pub state: RowsState,
}

impl RoomCursor {
    /// Rows that hold nothing and rebuild from the start of the room's log.
    pub const RESTART: Self = Self {
        through: None,
        state: RowsState::Rebuilding,
    };
}

#[derive(Debug, thiserror::Error)]
pub enum DerivationRowError {
    #[error("work rows: {0}")]
    Db(#[from] sea_orm::DbErr),
    #[error("work rows: {0}")]
    Rows(#[from] crate::BoardRowsError),
    #[error("work rows: {0}")]
    Log(#[from] airc_bus::BusError),
    #[error("work_projection_cursors.state {0} is not a known rows state")]
    UnknownState(i16),
    #[error("work_projection_cursors holds part of a position: {0:?}")]
    PartialPosition((Option<i64>, Option<i64>, Option<uuid::Uuid>)),
    #[error("work_projection_cursors position does not fit: {0}")]
    Position(#[from] std::num::TryFromIntError),
    #[error("the rebuild of room {room} cannot fold event {event_id}: {refusal}")]
    Refused {
        room: RoomId,
        event_id: EventId,
        refusal: Refusal,
    },
}

/// Why the fold cannot follow a work event.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("{0}")]
    Decode(WorkReplayError),
    #[error("{0}")]
    Fold(airc_work::ProjectionError),
}

pub async fn room_cursor<C: ConnectionTrait>(
    conn: &C,
    room: RoomId,
) -> Result<Option<RoomCursor>, DerivationRowError> {
    let Some(row) = work_projection_cursor::Entity::find_by_id(room.as_uuid())
        .one(conn)
        .await?
    else {
        return Ok(None);
    };
    let through = match (row.epoch, row.counter, row.event_id) {
        (Some(epoch), Some(counter), Some(event_id)) => Some(Position {
            epoch: u64::try_from(epoch)?,
            counter: u64::try_from(counter)?,
            event_id,
        }),
        (None, None, None) => None,
        partial => return Err(DerivationRowError::PartialPosition(partial)),
    };
    Ok(Some(RoomCursor {
        through,
        state: RowsState::from_code(row.state)
            .ok_or(DerivationRowError::UnknownState(row.state))?,
    }))
}

pub async fn set_room_cursor<C: ConnectionTrait>(
    conn: &C,
    room: RoomId,
    cursor: RoomCursor,
) -> Result<(), DerivationRowError> {
    let (epoch, counter, event_id) = match cursor.through {
        Some(at) => (
            Some(i64::try_from(at.epoch)?),
            Some(i64::try_from(at.counter)?),
            Some(at.event_id),
        ),
        None => (None, None, None),
    };
    work_projection_cursor::Entity::insert(work_projection_cursor::ActiveModel {
        room_id: Set(room.as_uuid()),
        epoch: Set(epoch),
        counter: Set(counter),
        event_id: Set(event_id),
        state: Set(cursor.state.code()),
    })
    .on_conflict(
        OnConflict::column(work_projection_cursor::Column::RoomId)
            .update_columns([
                work_projection_cursor::Column::Epoch,
                work_projection_cursor::Column::Counter,
                work_projection_cursor::Column::EventId,
                work_projection_cursor::Column::State,
            ])
            .to_owned(),
    )
    .exec(conn)
    .await?;
    Ok(())
}

/// What one work event does to its room's rows.
enum Step {
    /// Folded, or signed by someone else and refused as the transcript fold refuses it: either
    /// way the rows now hold the log through it.
    Held,
    /// The fold cannot follow it.
    Refused(Refusal),
}

async fn step(
    txn: &DatabaseTransaction,
    room: RoomId,
    event: &Envelope,
) -> Result<Step, DerivationRowError> {
    let body = Body::from_payload(&event.payload).ok();
    let source = WorkSource {
        event_id: event.event_id,
        peer_id: event.from.0,
        headers: &event.headers,
        body: body.as_ref(),
    };
    let work = match decode_work_source(source) {
        Ok(work) => work,
        Err(
            WorkReplayError::RejectedSubmission { .. } | WorkReplayError::RejectedReview { .. },
        ) => return Ok(Step::Held),
        Err(error) => return Ok(Step::Refused(Refusal::Decode(error))),
    };
    match fold(&mut BoardRows::new(txn, room), &work).await {
        Ok(()) => Ok(Step::Held),
        Err(FoldError::Records(error)) => Err(error.into()),
        Err(FoldError::Projection(error)) => Ok(Step::Refused(Refusal::Fold(error))),
    }
}

/// The daemon's derivation of the work board's rows. It wakes the rebuild driver
/// ([`crate::rebuild_rooms`]) whenever it leaves a room rebuilding.
pub struct WorkRows {
    wake: std::sync::Arc<tokio::sync::Notify>,
}

impl WorkRows {
    pub fn new(wake: std::sync::Arc<tokio::sync::Notify>) -> Self {
        Self { wake }
    }

    async fn room(
        &self,
        txn: &DatabaseTransaction,
        room: RoomId,
        events: &[&Envelope],
    ) -> Result<(), DerivationRowError> {
        let Some(mut cursor) = room_cursor(txn, room).await? else {
            // Never derived: the room's earlier work is in its log, not here.
            set_room_cursor(txn, room, RoomCursor::RESTART).await?;
            self.wake.notify_one();
            return Ok(());
        };
        for event in events {
            let position = Position::of(event);
            let late = cursor.through.is_some_and(|through| position <= through);
            cursor = match (cursor.state, late) {
                (_, true) => RoomCursor::RESTART,
                (RowsState::Rebuilding, false) => cursor,
                (RowsState::Live, false) => match step(txn, room, event).await? {
                    Step::Held => RoomCursor {
                        through: Some(position),
                        state: RowsState::Live,
                    },
                    Step::Refused(_) => RoomCursor::RESTART,
                },
            };
        }
        set_room_cursor(txn, room, cursor).await?;
        if cursor.state == RowsState::Rebuilding {
            // Read by the driver under the write gate, so after this append commits.
            self.wake.notify_one();
        }
        Ok(())
    }

    /// One chunk of `room`'s rebuild, at most `chunk` events, in one gated transaction: returns the
    /// room's state after it (Live once the chunk reached the tip). A refused event stops the
    /// rebuild where it stands, loudly, for the fold or the event to be fixed.
    pub async fn rebuild_chunk(
        sink: &SqliteDurableSink,
        room: RoomId,
        chunk: u64,
    ) -> Result<RowsState, airc_bus::BusError> {
        sink.gated(async |gated: &Gated<'_>| {
            Self::rebuild_in(gated, room, chunk)
                .await
                .map_err(|error| Box::new(error) as DerivationError)
        })
        .await
    }

    async fn rebuild_in(
        gated: &Gated<'_>,
        room: RoomId,
        chunk: u64,
    ) -> Result<RowsState, DerivationRowError> {
        let txn = gated.txn();
        let mut cursor = match room_cursor(txn, room).await? {
            Some(cursor) => cursor,
            // Never derived: its rows hold nothing yet, so the rebuild starts at the room's start.
            None => RoomCursor::RESTART,
        };
        if cursor.state == RowsState::Live {
            return Ok(RowsState::Live);
        }
        if cursor.through.is_none() {
            BoardRows::new(txn, room).clear().await?;
        }
        let selector = work_event_subscription().headers_filter;
        let log = gated
            .log_after(room, cursor.through.map(Position::cursor), &selector, chunk)
            .await?;
        let reached_tip = (log.len() as u64) < chunk;
        for event in &log {
            match step(txn, room, event).await? {
                Step::Held => cursor.through = Some(Position::of(event)),
                Step::Refused(refusal) => {
                    set_room_cursor(txn, room, cursor).await?;
                    return Err(DerivationRowError::Refused {
                        room,
                        event_id: event.event_id,
                        refusal,
                    });
                }
            }
        }
        if reached_tip {
            cursor.state = RowsState::Live;
        }
        set_room_cursor(txn, room, cursor).await?;
        Ok(cursor.state)
    }
}

#[async_trait]
impl AppendDerivation for WorkRows {
    async fn derive(
        &self,
        txn: &DatabaseTransaction,
        inserted: &[&Envelope],
    ) -> Result<(), DerivationError> {
        // Each room's work events, in the order the store passed them (owner order).
        let mut rooms: HashMap<RoomId, Vec<&Envelope>> = HashMap::new();
        for event in inserted
            .iter()
            .copied()
            .filter(|e| is_work_event(&e.headers))
        {
            rooms.entry(event.channel).or_default().push(event);
        }
        for (room, events) in rooms {
            self.room(txn, room, &events).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
