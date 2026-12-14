//! A room's cards listed from its rows: one bounded seek of `idx_work_cards_listing` per state,
//! merged by the index's own key (priority, newest activity, card id), and a `count(*)` per state
//! on the same index; never `state IN (...)`, which sorts every matching card in a temp B-tree.
//! Run inside one snapshot ([`airc_store::SqliteDurableSink::snapshot`]) so the page and its counts
//! agree. The cards' stored bytes go out undecoded; the client decodes only the page.

use airc_core::RoomId;
use airc_store::entities::work_card;
use airc_work::CardState;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, Select,
};

use crate::{room_cursor, state_code, DerivationRowError, RowsState};

/// One page of a room's cards and how many cards each listed state holds.
#[derive(Debug, PartialEq, Eq)]
pub enum CardListing {
    Live {
        /// At most `limit` cards' stored records, in listing order.
        cards: Vec<Vec<u8>>,
        /// Per requested state, in request order: every card in it, not just the page's.
        counts: Vec<(CardState, u64)>,
    },
    /// The rows are being rebuilt: the log is the listing's only source.
    Rebuilding,
}

/// The bounded seek of one state: an ordered walk of the listing index.
pub fn state_seek(room: RoomId, state: CardState, limit: u64) -> Select<work_card::Entity> {
    work_card::Entity::find()
        .filter(work_card::Column::RoomId.eq(room.as_uuid()))
        .filter(work_card::Column::State.eq(state_code(state)))
        .order_by_asc(work_card::Column::Priority)
        .order_by_desc(work_card::Column::ActivityAtMs)
        .order_by_asc(work_card::Column::CardId)
        .limit(limit)
}

pub async fn list_cards<C: ConnectionTrait>(
    conn: &C,
    room: RoomId,
    states: &[CardState],
    limit: u64,
) -> Result<CardListing, DerivationRowError> {
    match room_cursor(conn, room).await? {
        Some(cursor) if cursor.state == RowsState::Live => {}
        Some(_) | None => return Ok(CardListing::Rebuilding),
    }
    let mut rows = Vec::new();
    let mut counts = Vec::with_capacity(states.len());
    for &state in states {
        rows.extend(state_seek(room, state, limit).all(conn).await?);
        let count = work_card::Entity::find()
            .filter(work_card::Column::RoomId.eq(room.as_uuid()))
            .filter(work_card::Column::State.eq(state_code(state)))
            .count(conn)
            .await?;
        counts.push((state, count));
    }
    rows.sort_by(|a, b| {
        (a.priority, std::cmp::Reverse(a.activity_at_ms), a.card_id).cmp(&(
            b.priority,
            std::cmp::Reverse(b.activity_at_ms),
            b.card_id,
        ))
    });
    Ok(CardListing::Live {
        // The merged page: the first `limit` of the per-state pages.
        cards: rows
            .into_iter()
            .zip(0..limit)
            .map(|(row, _)| row.record)
            .collect(),
        counts,
    })
}
