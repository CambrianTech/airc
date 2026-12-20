//! Reopen requests for one peer's recorded coverage, handed to the one pass
//! owner of that peer. The owner is the only writer of a coverage row, so a
//! reopen is applied between its pages and can neither be overwritten by a
//! page in flight nor lose that page's continuation.

use std::collections::HashMap;

use airc_core::{PeerId, RoomId};

/// How far down a room's recorded coverage is asked again. `None`: no floor.
pub(crate) type Floor = Option<u64>;

/// What a request to reopen one room's recorded coverage of one peer came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillReopen {
    /// The stored map already asks down to the requested floor. `holes` is how
    /// many stretches of it are still to be walked.
    Reopened { holes: usize },
    /// Handed to the peer's pass owner, which applies it between its pages.
    /// NOT durable: it is held in this process until the owner stores it, and
    /// a restart before then forgets it; ask again until the answer is
    /// `Reopened`. `link` says whether a route to the peer exists now; without
    /// one the owner applies it when a link next reaches that peer.
    Queued { link: bool },
    /// Nothing is recorded for this peer and room: there was never an
    /// authenticated walk of it to reopen.
    NoCoverage,
    /// This owner is not bound to the room.
    UnknownRoom,
    /// No link with an owner history to read the record from.
    NoHistory,
}

#[derive(Default)]
pub(crate) struct Reopens {
    asked: std::sync::Mutex<HashMap<PeerId, HashMap<RoomId, Floor>>>,
}

impl Reopens {
    fn asked(&self) -> std::sync::MutexGuard<'_, HashMap<PeerId, HashMap<RoomId, Floor>>> {
        self.asked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ask the owner of `peer` to reopen `channel` down to `since_ms`. Asking
    /// twice keeps one entry per room, at the lower floor.
    pub(crate) fn ask(&self, peer: PeerId, channel: RoomId, since_ms: Floor) {
        let mut asked = self.asked();
        let rooms = asked.entry(peer).or_default();
        let floor = match rooms.get(&channel) {
            Some(Some(held)) => since_ms.map(|since| since.min(*held)),
            Some(None) => None,
            None => since_ms,
        };
        rooms.insert(channel, floor);
    }

    /// Everything asked of `peer`'s owner, removed: the owner applies it.
    pub(crate) fn take(&self, peer: PeerId) -> Vec<(RoomId, Floor)> {
        self.asked()
            .remove(&peer)
            .map(|rooms| rooms.into_iter().collect())
            .unwrap_or_default() // nothing asked = nothing to apply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a repeated repair request growing the queue, or a
    // later, shallower request hiding an earlier, deeper one.
    #[test]
    fn repeated_requests_keep_one_entry_per_room_at_the_lowest_floor() {
        let (peer, room) = (PeerId::from_u128(1), RoomId::from_u128(2));
        let reopens = Reopens::default();
        reopens.ask(peer, room, Some(500));
        reopens.ask(peer, room, Some(900));
        reopens.ask(peer, room, Some(200));
        assert_eq!(reopens.take(peer), vec![(room, Some(200))]);
        assert!(reopens.take(peer).is_empty(), "taken once");

        reopens.ask(peer, room, Some(200));
        reopens.ask(peer, room, None);
        reopens.ask(peer, room, Some(100));
        assert_eq!(reopens.take(peer), vec![(room, None)], "no floor is lowest");
    }
}
