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

type Rooms = HashMap<RoomId, Floor>;

/// Keep one entry per room, at the lower floor.
fn lower(rooms: &mut Rooms, channel: RoomId, since_ms: Floor) {
    let floor = match rooms.get(&channel) {
        Some(Some(held)) => since_ms.map(|since| since.min(*held)),
        Some(None) => None,
        None => since_ms,
    };
    rooms.insert(channel, floor);
}

#[derive(Default)]
struct Queues {
    /// Asked and not yet taken by the owner.
    asked: HashMap<PeerId, Rooms>,
    /// Taken by the owner and not applied (unreadable, unwritable): out of the
    /// running pass's reach, so a failing store cannot feed the pass its own
    /// request again. They return at the owner's next pass.
    deferred: HashMap<PeerId, Rooms>,
}

#[derive(Default)]
pub(crate) struct Reopens {
    queues: std::sync::Mutex<Queues>,
}

impl Reopens {
    fn queues(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ask the owner of `peer` to reopen `channel` down to `since_ms`. Asking
    /// twice keeps one entry per room, at the lower floor.
    pub(crate) fn ask(&self, peer: PeerId, channel: RoomId, since_ms: Floor) {
        lower(
            self.queues().asked.entry(peer).or_default(),
            channel,
            since_ms,
        );
    }

    /// Everything asked of `peer`'s owner, removed: the owner applies it.
    pub(crate) fn take(&self, peer: PeerId) -> Vec<(RoomId, Floor)> {
        self.queues()
            .asked
            .remove(&peer)
            .map(|rooms| rooms.into_iter().collect())
            .unwrap_or_default() // nothing asked = nothing to apply
    }

    /// The owner could not apply this one now. It is held where `take` does
    /// not see it until the owner's next pass begins.
    pub(crate) fn defer(&self, peer: PeerId, channel: RoomId, since_ms: Floor) {
        lower(
            self.queues().deferred.entry(peer).or_default(),
            channel,
            since_ms,
        );
    }

    /// A new pass of `peer`'s owner begins: what earlier passes deferred is
    /// asked again, once.
    pub(crate) fn pass_begins(&self, peer: PeerId) {
        let mut queues = self.queues();
        let Some(deferred) = queues.deferred.remove(&peer) else {
            return;
        };
        let asked = queues.asked.entry(peer).or_default();
        for (channel, since_ms) in deferred {
            lower(asked, channel, since_ms);
        }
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

    // what this catches: a request the owner could not store being handed back
    // to the same pass, which under a store that keeps failing would reload
    // the room and repeat without end (Codex's review of #1759 at 893fb1d4).
    // A deferred request is invisible until the owner's next pass begins.
    #[test]
    fn a_deferred_request_is_out_of_the_running_pass_and_returns_with_the_next() {
        let (peer, room) = (PeerId::from_u128(1), RoomId::from_u128(2));
        let reopens = Reopens::default();
        reopens.ask(peer, room, Some(300));
        assert_eq!(reopens.take(peer).len(), 1);
        reopens.defer(peer, room, Some(300));
        for _ in 0..3 {
            assert!(
                reopens.take(peer).is_empty(),
                "the pass that deferred it is not offered it again"
            );
        }
        reopens.ask(peer, room, Some(100));
        reopens.pass_begins(peer);
        assert_eq!(
            reopens.take(peer),
            vec![(room, Some(100))],
            "one entry at the lower floor, once"
        );
        reopens.pass_begins(peer);
        assert!(reopens.take(peer).is_empty());
    }
}
