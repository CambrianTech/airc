//! The ONE owner of a cursor range over the transcript tables: "strictly after", "strictly before"
//! and "at or before" a cursor, as SQL row-value comparisons over the table's order key.
//!
//! A cursor is a position in a total order over a composite key (`bus_events`: epoch, counter,
//! event id; `events`: lamport, event id). Written as `(epoch, counter, event_id) > (?, ?, ?)`
//! SQLite seeks the composite index `(room_id, epoch, counter, event_id)` straight to the cursor.
//! Written as the equivalent OR expansion (`epoch > ? OR (epoch = ? AND counter > ?) OR …`) it
//! can seek only `room_id` and walks every row of the room; `NOT (after(through))` likewise
//! gives it no upper bound. Measured on the M5 daemon 2026-12-13 23:00-23:40Z: 264 resume pages
//! that returned 0 rows took 1-17 s each (2,459 s) walking a 228,808-row room, and the reader
//! pool behind them waited 6,164 s; the row-value range plans as `SEARCH ... (room_id=? AND
//! (epoch,counter,event_id)>(?,?,?))` and answers in 0.05 ms. Five hand-copied OR expansions
//! (bus_sink's page/in_range/before legs, event_query, the event store's page) became these.
//!
//! The signed columns hold u64 positions by cast; the row value compares them exactly as the OR
//! expansion did, so the order is unchanged.

use airc_bus::Cursor;
use airc_core::TranscriptCursor;
use sea_orm::sea_query::{Expr, SimpleExpr};

use crate::entities::{bus_event, event};

/// `bus_events`' order key as one row value.
fn bus_key() -> Expr {
    Expr::tuple([
        Expr::col(bus_event::Column::Epoch).into(),
        Expr::col(bus_event::Column::Counter).into(),
        Expr::col(bus_event::Column::EventId).into(),
    ])
}

/// `c` as a row value of `bus_events`' order key.
fn bus_at(c: Cursor) -> Expr {
    Expr::tuple([
        Expr::val(c.seq.epoch as i64).into(),
        Expr::val(c.seq.counter as i64).into(),
        Expr::val(c.event_id.as_uuid()).into(),
    ])
}

/// `bus_events` rows strictly after `c`.
pub(crate) fn bus_after(c: Cursor) -> SimpleExpr {
    bus_key().gt(bus_at(c))
}

/// `bus_events` rows strictly before `c`.
pub(crate) fn bus_before(c: Cursor) -> SimpleExpr {
    bus_key().lt(bus_at(c))
}

/// `bus_events` rows at or before `c`: the inclusive upper bound of a range.
pub(crate) fn bus_through(c: Cursor) -> SimpleExpr {
    bus_key().lte(bus_at(c))
}

/// `events`' order key as one row value.
fn event_key() -> Expr {
    Expr::tuple([
        Expr::col(event::Column::Lamport).into(),
        Expr::col(event::Column::EventId).into(),
    ])
}

/// `c` as a row value of `events`' order key.
fn event_at(c: &TranscriptCursor) -> Expr {
    Expr::tuple([
        Expr::val(c.lamport as i64).into(),
        Expr::val(c.event_id.as_uuid()).into(),
    ])
}

/// `events` rows strictly after `c`.
pub(crate) fn event_after(c: &TranscriptCursor) -> SimpleExpr {
    event_key().gt(event_at(c))
}

/// `events` rows at or before `c`: the inclusive upper bound of a range.
pub(crate) fn event_through(c: &TranscriptCursor) -> SimpleExpr {
    event_key().lte(event_at(c))
}
