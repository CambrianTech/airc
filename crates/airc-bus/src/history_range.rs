//! Which of a room's durable envelopes a bounded history read selects: the cursor range and the
//! kinds. One value for every leg that answers such a read (the router's ring, the in-memory
//! matcher, a store's SQL), so they cannot disagree about what is in it.

use airc_core::{EventId, RoomId};

use crate::envelope::{Cursor, Envelope, Kind, Seq};

/// The durable envelopes of `channel` strictly after `after` and at or before `through`.
#[derive(Debug, Clone, Copy)]
pub struct HistoryRange<'a> {
    pub channel: RoomId,
    pub after: Cursor,
    pub through: Cursor,
    /// `None` selects every kind.
    pub kinds: Option<&'a [Kind]>,
}

impl HistoryRange<'static> {
    /// Every kind in `(after, through]`.
    pub fn new(channel: RoomId, after: Cursor, through: Cursor) -> Self {
        Self {
            channel,
            after,
            through,
            kinds: None,
        }
    }

    /// Every kind from the room's first envelope up to `through`.
    pub fn from_start(channel: RoomId, through: Cursor) -> Self {
        Self::new(channel, Self::start(), through)
    }

    /// The position before every envelope a room can hold: no event has the nil id.
    fn start() -> Cursor {
        Cursor::new(Seq::new(0, 0), EventId::from_u128(0))
    }
}

impl HistoryRange<'_> {
    /// The same range, selecting only `kinds` when given.
    pub fn of_kinds(self, kinds: Option<&[Kind]>) -> HistoryRange<'_> {
        HistoryRange {
            channel: self.channel,
            after: self.after,
            through: self.through,
            kinds,
        }
    }

    /// Whether `envelope` is durable history this range selects.
    pub fn admits(&self, envelope: &Envelope) -> bool {
        let at = envelope.cursor();
        envelope.channel == self.channel
            && envelope.delivery.is_durable()
            && at.is_after(&self.after)
            && !at.is_after(&self.through)
            && self
                .kinds
                .is_none_or(|kinds| kinds.contains(&envelope.kind))
    }
}
