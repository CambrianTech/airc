//! A whole board read from its rows: the daemon selects a live room's rows and hands their stored
//! bytes on undecoded ([`read_board_rows`]); the client decodes them once into the board
//! ([`board_from_rows`]). This crate owns both ends of that form; IPC only carries it.

use std::collections::BTreeMap;

use airc_core::RoomId;
use airc_store::entities::{work_card, work_history, work_record};
use airc_work::{RecordSet, WorkBoardProjection, WorkCard};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::{Deserialize, Serialize};

use crate::board_rows::{decoded, encoded, History, Keyed};
use crate::{room_cursor, BoardRowsError, DerivationRowError, RowsState};

/// What a room's rows can answer.
#[derive(Debug, PartialEq, Eq)]
pub enum BoardRead {
    /// The rows hold the room's log through its cursor: the board, as stored bytes.
    Live(Vec<u8>),
    /// The rows are being rebuilt (or were never derived): the log is the board's only source.
    Rebuilding,
}

#[derive(Serialize, Deserialize)]
struct Rows {
    cards: Vec<serde_bytes::ByteBuf>,
    keyed: Vec<KeyedRow>,
    history: Vec<HistoryRow>,
}

#[derive(Serialize, Deserialize)]
struct KeyedRow {
    kind: i16,
    key: serde_bytes::ByteBuf,
    record: serde_bytes::ByteBuf,
}

#[derive(Serialize, Deserialize)]
struct HistoryRow {
    kind: i16,
    record: serde_bytes::ByteBuf,
}

/// Every row of `room`'s board when it is live. Read inside one snapshot transaction, so the
/// state and the rows agree.
pub async fn read_board_rows<C: ConnectionTrait>(
    conn: &C,
    room: RoomId,
) -> Result<BoardRead, DerivationRowError> {
    match room_cursor(conn, room).await? {
        Some(cursor) if cursor.state == RowsState::Live => {}
        Some(_) | None => return Ok(BoardRead::Rebuilding),
    }
    let room = room.as_uuid();
    // bounded: one room's live board, the set every consumer folds whole today; it replaces a replay of the
    // room's whole log (the M5's largest: 1,167 cards, 2.3 MB, against 118,609 events). Listings replace it per
    // consumer and this read is deleted (card e04edb92).
    let cards = work_card::Entity::find()
        .filter(work_card::Column::RoomId.eq(room))
        .all(conn)
        .await?
        .into_iter()
        .map(|row| serde_bytes::ByteBuf::from(row.record))
        .collect();
    // bounded: the same room's keyed records, read whole for the same consumers (card e04edb92)
    let keyed = work_record::Entity::find()
        .filter(work_record::Column::RoomId.eq(room))
        .all(conn)
        .await?
        .into_iter()
        .map(|row| KeyedRow {
            kind: row.kind,
            key: row.record_key.into(),
            record: row.record.into(),
        })
        .collect();
    // bounded: the same room's histories, read whole for the same consumers (card e04edb92)
    let history = work_history::Entity::find()
        .filter(work_history::Column::RoomId.eq(room))
        .order_by_asc(work_history::Column::Kind)
        .order_by_asc(work_history::Column::Seq)
        .all(conn)
        .await?
        .into_iter()
        .map(|row| HistoryRow {
            kind: row.kind,
            record: row.record.into(),
        })
        .collect();
    Ok(BoardRead::Live(encoded(&Rows {
        cards,
        keyed,
        history,
    })?))
}

/// `room`'s board from the sink's rows, in one read snapshot on its reader pool.
pub async fn read_board(
    sink: &airc_store::SqliteDurableSink,
    room: RoomId,
) -> Result<BoardRead, airc_bus::BusError> {
    sink.snapshot(async |txn: &sea_orm::DatabaseTransaction| {
        read_board_rows(txn, room)
            .await
            .map_err(|error| Box::new(error) as airc_store::DerivationError)
    })
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum BoardFromRowsError {
    #[error("work board rows: {0}")]
    Rows(#[from] BoardRowsError),
    #[error("work board rows: unknown keyed record kind {0}")]
    UnknownKeyed(i16),
    #[error("work board rows: unknown history kind {0}")]
    UnknownHistory(i16),
}

fn put<K, V>(map: &mut BTreeMap<K, V>, row: &KeyedRow) -> Result<(), BoardRowsError>
where
    K: serde::de::DeserializeOwned + Ord,
    V: serde::de::DeserializeOwned,
{
    map.insert(decoded(&row.key)?, decoded(&row.record)?);
    Ok(())
}

/// The board the daemon's rows hold, decoded once.
pub fn board_from_rows(bytes: &[u8]) -> Result<WorkBoardProjection, BoardFromRowsError> {
    let rows: Rows = decoded(bytes)?;
    let mut set = RecordSet::default();
    for card in &rows.cards {
        let card: WorkCard = decoded(card)?;
        set.cards.insert(card.card_id, card);
    }
    for row in &rows.keyed {
        match Keyed::from_code(row.kind).ok_or(BoardFromRowsError::UnknownKeyed(row.kind))? {
            Keyed::Lane => put(&mut set.lanes, row)?,
            Keyed::Workspace => put(&mut set.workspaces, row)?,
            Keyed::WorkspacePressure => put(&mut set.workspace_pressure, row)?,
            Keyed::PendingDrain => put(&mut set.pending_drains, row)?,
            Keyed::RepoTracking => put(&mut set.repo_tracking, row)?,
            Keyed::PullRequest => put(&mut set.pull_requests, row)?,
            Keyed::ManagerHat => put(&mut set.manager_hats, row)?,
            Keyed::AgentAvailability => put(&mut set.agent_availability, row)?,
            Keyed::SubmissionReview => put(&mut set.submission_reviews, row)?,
            Keyed::ReviewRejection => put(&mut set.review_rejections, row)?,
            Keyed::ReviewRequest => put(&mut set.review_requests, row)?,
            Keyed::ReviewRequestRejection => put(&mut set.review_request_rejections, row)?,
        }
    }
    for row in &rows.history {
        match History::from_code(row.kind).ok_or(BoardFromRowsError::UnknownHistory(row.kind))? {
            History::DrainCompleted => set.drains_completed.push(decoded(&row.record)?),
            History::HygieneReport => set.hygiene_reports.push(decoded(&row.record)?),
        }
    }
    Ok(WorkBoardProjection::from_records(set))
}
