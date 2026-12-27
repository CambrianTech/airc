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
    /// An earlier repair targeted a replaced history. This call made no
    /// change. Check the current coverage before requesting another repair.
    /// Said once per replacement.
    HistoryReplaced,
}

/// A repair request: how far down, and the history generation whose record it
/// was asked against. The grant belongs to that generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asked {
    pub since_ms: Floor,
    pub history: Option<uuid::Uuid>,
}

/// One entry per room AND history generation. Requests against different
/// generations of one room are never merged and never replace each other:
/// which of them is current is the pass owner's to say, from the map it holds
/// (the order they were asked in says nothing: a deferred one returns after a
/// fresh one, and a standing read of the old record can finish after a newer).
type Rooms = HashMap<(RoomId, Option<uuid::Uuid>), Floor>;

/// Keep one entry per room and generation, at the lower floor.
fn lower(rooms: &mut Rooms, channel: RoomId, asked: Asked) {
    let key = (channel, asked.history);
    let since_ms = match rooms.get(&key) {
        Some(Some(held)) => asked.since_ms.map(|since| since.min(*held)),
        Some(None) => None,
        None => asked.since_ms,
    };
    rooms.insert(key, since_ms);
}

fn requests(rooms: Rooms) -> Vec<(RoomId, Asked)> {
    rooms
        .into_iter()
        .map(|((channel, history), since_ms)| (channel, Asked { since_ms, history }))
        .collect()
}

/// Apply every request of one room to its map: those asked against the
/// generation the map is bound to lower its floors; any asked against another
/// generation is not applied and marks the repair void. The current ones go
/// first, because a repair applied to the map clears an older void mark and
/// must not clear this one. Returns whether the map changed and must be stored.
/// Applying the same group to the same stored map again gives the same map, so
/// a group deferred after a failed write is simply applied again.
pub(crate) fn apply_group(map: &mut super::Coverage, group: &[Asked]) -> bool {
    let mut changed = false;
    let mut stale = false;
    for asked in group {
        if asked.history == map.history() {
            changed |= map.reopen(asked.since_ms) > 0;
        } else {
            stale = true;
        }
    }
    if stale && !map.repair_void() {
        map.void_repair();
        changed = true;
    }
    changed
}

#[derive(Default)]
struct Queues {
    /// Asked and not yet taken by the owner.
    asked: HashMap<PeerId, Rooms>,
    /// Taken by the owner and not applied (unreadable, unwritable): out of the
    /// running pass's reach, so a failing store cannot feed the pass its own
    /// request again. They return at the owner's next pass.
    deferred: HashMap<PeerId, Rooms>,
    /// The replaced history a caller was last told about, per room: one entry
    /// per room, so `HistoryReplaced` is said once per replacement.
    told: HashMap<(PeerId, RoomId), Option<uuid::Uuid>>,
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
    pub(crate) fn ask(&self, peer: PeerId, channel: RoomId, asked: Asked) {
        lower(self.queues().asked.entry(peer).or_default(), channel, asked);
    }

    /// Whether a caller is being told for the first time that the repair of
    /// `channel` was voided by the replacement that produced `history`.
    pub(crate) fn tell_replaced(
        &self,
        peer: PeerId,
        channel: RoomId,
        history: Option<uuid::Uuid>,
    ) -> bool {
        self.queues().told.insert((peer, channel), history) != Some(history)
    }

    /// Everything asked of `peer`'s owner, removed: the owner applies it.
    pub(crate) fn take(&self, peer: PeerId) -> Vec<(RoomId, Asked)> {
        self.queues()
            .asked
            .remove(&peer)
            .map(requests)
            .unwrap_or_default() // nothing asked = nothing to apply
    }

    /// The owner could not apply this one now. It is held where `take` does
    /// not see it until the owner's next pass begins.
    pub(crate) fn defer(&self, peer: PeerId, channel: RoomId, asked: Asked) {
        lower(
            self.queues().deferred.entry(peer).or_default(),
            channel,
            asked,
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
        for (channel, request) in requests(deferred) {
            lower(asked, channel, request);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HISTORY: uuid::Uuid = uuid::Uuid::from_u128(7);

    fn at(since_ms: Floor) -> Asked {
        Asked {
            since_ms,
            history: Some(HISTORY),
        }
    }

    // what this catches: a deep request granted against one history widening a
    // later request against the history that replaced it (an unlimited fetch of
    // a transcript nobody asked that of), and the replacement being announced
    // on every call instead of once.
    #[test]
    fn requests_against_two_histories_are_kept_apart_and_a_replacement_is_told_once() {
        let (peer, room) = (PeerId::from_u128(1), RoomId::from_u128(2));
        let newer = Asked {
            since_ms: Some(400),
            history: Some(uuid::Uuid::from_u128(8)),
        };
        // regression for Codex's review of #1759 at cb95b50b: a deferred
        // unlimited request against the old history returned by pass_begins
        // AFTER a fresh bounded one, and replaced it; the stale one was then
        // voided and the fresh one silently lost. In either order both are
        // handed to the owner, the fresh one with its own floor.
        for stale_first in [true, false] {
            let reopens = Reopens::default();
            if stale_first {
                reopens.ask(peer, room, at(None));
                reopens.ask(peer, room, newer);
            } else {
                reopens.ask(peer, room, at(None));
                assert_eq!(reopens.take(peer).len(), 1);
                reopens.defer(peer, room, at(None));
                reopens.ask(peer, room, newer);
                reopens.pass_begins(peer);
            }
            let mut taken = reopens.take(peer);
            taken.sort_by_key(|(_, asked)| asked.history);
            assert_eq!(taken, vec![(room, at(None)), (room, newer)]);
        }
        let reopens = Reopens::default();

        assert!(reopens.tell_replaced(peer, room, newer.history));
        assert!(!reopens.tell_replaced(peer, room, newer.history));
        assert!(reopens.tell_replaced(peer, room, Some(uuid::Uuid::from_u128(9))));
    }

    // what this catches: a stale and a current request for one room being
    // written separately, so that a failed write of one loses the other
    // (Codex's review of #1759 at 4f708621). Both land on the map in one
    // change, in either order: the current one's floor is applied, the stale
    // one marks the repair void and is not applied; and the group applied
    // again to the map as it was stored (the retry after a failed write)
    // gives the same map, while applied to its own result it changes nothing.
    #[test]
    fn a_stale_and_a_current_request_land_on_the_map_together_and_again_on_retry() {
        use super::super::coverage::{PageFloor, Walked};
        let (old, current) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let position = |counter: u64| {
            airc_bus::Cursor::new(
                airc_bus::Seq::new(1, counter),
                airc_core::EventId::from_u128(counter as u128),
            )
        };
        let mut stored = super::super::Coverage::default();
        stored.bind(current);
        stored.head_walked(
            &Walked {
                newest: Some(position(300)),
                next_before: None,
                floor: PageFloor::Crossed {
                    resume_before: Some(position(240)),
                },
            },
            1_000,
        );
        let stale = Asked {
            since_ms: None,
            history: Some(old),
        };
        let fresh = Asked {
            since_ms: Some(400),
            history: Some(current),
        };
        let mut results = Vec::new();
        for group in [[stale, fresh], [fresh, stale]] {
            let mut map = stored.clone();
            assert!(apply_group(&mut map, &group));
            assert!(map.repair_void(), "the stale request is recorded as void");
            assert_eq!(
                (map.holes()[0].floor_ms, map.holes()[0].dormant),
                (Some(400), false),
                "the current request's own floor, not the stale unlimited one"
            );
            assert!(
                !apply_group(&mut map.clone(), &group),
                "nothing more to store"
            );
            results.push(map);
        }
        assert_eq!(
            results[0], results[1],
            "order within the group does not matter"
        );
        // the retry: the write failed, the group was deferred, the stored map is unchanged
        let mut retried = stored.clone();
        assert!(apply_group(&mut retried, &[stale, fresh]));
        assert_eq!(retried, results[0]);
        // a stale request alone changes only the mark
        let mut only_stale = stored.clone();
        assert!(apply_group(&mut only_stale, &[stale]));
        assert!(only_stale.repair_void());
        assert_eq!(only_stale.holes(), stored.holes());
    }

    // what this catches: a repeated repair request growing the queue, or a
    // later, shallower request hiding an earlier, deeper one.
    #[test]
    fn repeated_requests_keep_one_entry_per_room_at_the_lowest_floor() {
        let (peer, room) = (PeerId::from_u128(1), RoomId::from_u128(2));
        let reopens = Reopens::default();
        reopens.ask(peer, room, at(Some(500)));
        reopens.ask(peer, room, at(Some(900)));
        reopens.ask(peer, room, at(Some(200)));
        assert_eq!(reopens.take(peer), vec![(room, at(Some(200)))]);
        assert!(reopens.take(peer).is_empty(), "taken once");

        reopens.ask(peer, room, at(Some(200)));
        reopens.ask(peer, room, at(None));
        reopens.ask(peer, room, at(Some(100)));
        assert_eq!(
            reopens.take(peer),
            vec![(room, at(None))],
            "no floor is lowest"
        );
    }

    // what this catches: a request the owner could not store being handed back
    // to the same pass, which under a store that keeps failing would reload
    // the room and repeat without end (Codex's review of #1759 at 893fb1d4).
    // A deferred request is invisible until the owner's next pass begins.
    #[test]
    fn a_deferred_request_is_out_of_the_running_pass_and_returns_with_the_next() {
        let (peer, room) = (PeerId::from_u128(1), RoomId::from_u128(2));
        let reopens = Reopens::default();
        reopens.ask(peer, room, at(Some(300)));
        assert_eq!(reopens.take(peer).len(), 1);
        reopens.defer(peer, room, at(Some(300)));
        for _ in 0..3 {
            assert!(
                reopens.take(peer).is_empty(),
                "the pass that deferred it is not offered it again"
            );
        }
        reopens.ask(peer, room, at(Some(100)));
        reopens.pass_begins(peer);
        assert_eq!(
            reopens.take(peer),
            vec![(room, at(Some(100)))],
            "one entry at the lower floor, once"
        );
        reopens.pass_begins(peer);
        assert!(reopens.take(peer).is_empty());
    }
}
