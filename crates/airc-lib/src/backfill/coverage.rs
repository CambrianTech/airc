//! What this node has walked of ONE responder's history of ONE channel.
//!
//! The 2026-12-16 incident: a node was unreachable for eleven hours, and after the
//! link returned every pass asked for the responder's newest pages again and never
//! reached the hours it had missed, so a work claim published in them was still
//! absent four days later. A pass that restarts at the newest end can only ever
//! cover what fits in one pass.
//!
//! So coverage is a durable map in the RESPONDER's own order (its cursors are the
//! only positions that mean anything in its history, and they survive its
//! restarts): `head` is the newest position this node has ingested up to, and
//! `holes` are the stretches below it that are not walked yet. A stretch is
//! covered only by walking its pages edge to edge; a duplicate certifies nothing,
//! because the responder ingests late arrivals at ITS newest end.
//!
//! A hole with a `floor_ms` is walked down to that occurrence time and no further:
//! the responder stops at the first envelope older than the floor and names the
//! position to continue from ([`PageFloor::Crossed`]). The hole then stays in the
//! map, dormant, at that position, saying exactly what is known: everything above
//! it is held, and what lies below is unknown. A repair lowers the floor and the
//! walk continues from there; nothing above it is asked again. A first contact
//! with a room therefore costs the pages above its floor and one more, whatever
//! the room's depth.

use airc_bus::Cursor;
use serde::{Deserialize, Serialize};

/// A stretch of the responder's order this node has not (fully) walked: strictly
/// after `after`, strictly before `top`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hole {
    /// Lower edge; `None` reaches the start of the responder's history.
    pub after: Option<Cursor>,
    /// Where the walk continues: the next page is asked before this position.
    /// Everything of the stretch at or above it is held.
    pub before: Cursor,
    /// The walk stops at the first envelope older than this occurrence time.
    /// `None`: it walks to the lower edge.
    pub floor_ms: Option<u64>,
    /// The walk met its floor at `before`: what lies below is unknown.
    pub dormant: bool,
}

/// Whether a page asked with a floor met it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageFloor {
    /// Every envelope the page examined is at or above the floor (or none was asked).
    Above,
    /// The page met an envelope older than the floor and consumed nothing from
    /// it down. `resume_before` is the exclusive position a later, deeper ask
    /// continues from: the oldest envelope it did consume, so the next page
    /// starts at the first one it withheld. `None`: it consumed none, and the
    /// ask's own upper bound stands.
    Crossed { resume_before: Option<Cursor> },
}

/// What one answered page said, read once every frame of it was durably ingested.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walked {
    /// Position of the newest raw envelope the responder examined.
    pub newest: Option<Cursor>,
    /// The responder's continuation; `None` when its history ends in this page.
    pub next_before: Option<Cursor>,
    /// Whether the page met the floor it was asked with.
    pub floor: PageFloor,
}

/// What the head page meant for this map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadOutcome {
    /// Nothing newer than what this node already holds.
    Current,
    /// The head moved forward; any stretch the page did not reach is now a hole.
    Advanced,
    /// The responder's newest position is behind this node's record of it: its
    /// history is not the one this map described, so the map was dropped and the
    /// page was read as a first contact.
    Reset,
}

/// The durable map for one `(responder, channel)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// The generation of the responder's history these positions belong to.
    history: Option<uuid::Uuid>,
    head: Option<Cursor>,
    /// Newest first; never overlapping, because each is cut from below the head
    /// at the moment the head moves past it.
    holes: Vec<Hole>,
    /// Which end the next hole page is asked from. Kept with the map, because a
    /// link that drops after one hole page per connection would otherwise ask
    /// the newest hole every time and never reach the oldest.
    oldest_next: bool,
    /// A repair lowered a floor of this map: a grant that belongs to `history`.
    repaired: bool,
    /// See [`Coverage::repair_void`].
    repair_void: bool,
}

/// The exclusive position directly above every envelope stamped with
/// `position`'s sequence number: the same number with the greatest event id,
/// which no envelope carries. Nothing is added to the counter, so there is no
/// value it can overflow at (Codex's review of #1759 at a53434d0), and
/// envelopes that tie on the number are all below it.
fn just_after(position: Cursor) -> Cursor {
    Cursor::new(position.seq, airc_core::EventId::from_u128(u128::MAX))
}

impl Coverage {
    /// The history generation this map describes.
    pub fn history(&self) -> Option<uuid::Uuid> {
        self.history
    }

    /// A repair was granted against a history that has since been replaced:
    /// the positions it asked about are gone and nothing of it was applied to
    /// the new history. It stands until a repair is asked again.
    pub fn repair_void(&self) -> bool {
        self.repair_void
    }

    /// A repair asked against another history generation reached this map: it
    /// is not applied, and the map says so.
    pub fn void_repair(&mut self) {
        self.repair_void = true;
    }

    /// Bind the map to the history generation a page was answered from. A map
    /// bound to another generation describes a transcript that no longer
    /// exists: it is dropped, and `true` says the page must not be recorded
    /// against it.
    pub fn bind(&mut self, history: uuid::Uuid) -> bool {
        let replaced = self.history.is_some_and(|bound| bound != history);
        if replaced {
            // The grant to revisit recorded coverage belonged to that history.
            let repair_void = self.repaired || self.repair_void;
            *self = Self::default();
            self.repair_void = repair_void;
        }
        self.history = Some(history);
        replaced
    }

    /// The newest responder position this node has ingested up to.
    pub fn head(&self) -> Option<Cursor> {
        self.head
    }

    /// Every stretch not fully covered, newest first.
    pub fn holes(&self) -> &[Hole] {
        &self.holes
    }

    /// Record the page asked at the responder's newest end.
    ///
    /// `first_contact_floor_ms` applies only when this node holds no position for
    /// the responder: the stretch below that first page is then walked by that
    /// floor. Later stretches are gaps between two known positions and are
    /// walked whole.
    pub fn head_walked(&mut self, page: &Walked, first_contact_floor_ms: u64) -> HeadOutcome {
        let outcome = HeadOutcome::Advanced;
        match (self.head, page.newest) {
            (None, None) => return HeadOutcome::Current,
            (Some(head), Some(newest)) if newest == head => return HeadOutcome::Current,
            (Some(_), None) => {
                self.forget_positions();
                return HeadOutcome::Reset;
            }
            (Some(head), Some(newest)) if newest.is_before(&head) => {
                // The page was asked above a position this history no longer
                // has: nothing of it is recorded, and the next ask is a first
                // contact, under the floor.
                self.forget_positions();
                return HeadOutcome::Reset;
            }
            (None, Some(_)) | (Some(_), Some(_)) => {}
        }
        let Some(newest) = page.newest else {
            return HeadOutcome::Current;
        };
        let below = self.head;
        self.head = Some(newest);
        if let PageFloor::Crossed { resume_before } = page.floor {
            // Only a first contact is asked with a floor. Held down to here,
            // unknown below: a stretch of its own, dormant at this position.
            self.holes.insert(
                0,
                Hole {
                    after: None,
                    // Nothing consumed: the stretch is everything up to and
                    // including that newest envelope, pinned there so events
                    // arriving later are never part of it.
                    before: match resume_before {
                        Some(resume_before) => resume_before,
                        None => just_after(newest),
                    },
                    floor_ms: Some(first_contact_floor_ms),
                    dormant: true,
                },
            );
        } else if let Some(next_before) = page.next_before {
            // The page ended above the old head: what lies between is unwalked.
            if below.is_none_or(|below| below.is_before(&next_before)) {
                self.holes.insert(
                    0,
                    Hole {
                        after: below,
                        before: next_before,
                        floor_ms: below.is_none().then_some(first_contact_floor_ms),
                        dormant: false,
                    },
                );
            }
        }
        outcome
    }

    fn forget_positions(&mut self) {
        self.head = None;
        self.holes.clear();
        self.oldest_next = false;
    }

    /// Record a page asked inside `self.holes()[index]`. Returns whether the hole
    /// still has pages to walk.
    pub fn hole_walked(&mut self, index: usize, page: &Walked) -> bool {
        let Some(hole) = self.holes.get_mut(index) else {
            return false;
        };
        self.oldest_next = !self.oldest_next;
        if let PageFloor::Crossed { resume_before } = page.floor {
            // Held down to here, unknown below: say so, durably, at this position.
            if let Some(resume_before) = resume_before {
                hole.before = resume_before;
            }
            hole.dormant = true;
            return false;
        }
        let reached_edge = match page.next_before {
            None => true,
            Some(next_before) => hole
                .after
                .is_some_and(|after| !after.is_before(&next_before)),
        };
        if !reached_edge {
            if let Some(next_before) = page.next_before {
                hole.before = next_before;
            }
            return true;
        }
        // Walked to its lower edge without meeting a floor: every envelope of it is held.
        self.holes.remove(index);
        false
    }

    /// The hole to ask next: the newest and the oldest open one take turns, so
    /// neither a long outage nor a run of short ones starves the other.
    pub fn next_hole(&self) -> Option<usize> {
        let mut open = self
            .holes
            .iter()
            .enumerate()
            .filter(|(_, hole)| !hole.dormant)
            .map(|(index, _)| index);
        if self.oldest_next {
            open.next_back()
        } else {
            open.next()
        }
    }

    /// Lower the floor of every stretch whose floor is newer than `since_ms` to
    /// `since_ms` (`None`: no floor), so its walk continues from where it stands:
    /// a dormant one resumes at the position it met its floor, and nothing above
    /// that position is asked again. Returns how many stretches were lowered.
    pub fn reopen(&mut self, since_ms: Option<u64>) -> usize {
        let mut reopened = 0;
        for hole in &mut self.holes {
            let Some(floor) = hole.floor_ms else { continue };
            if since_ms.is_some_and(|since| since >= floor) {
                continue;
            }
            // Its position stands either way: every envelope above it was at or
            // above the newer floor and is held.
            hole.dormant = false;
            hole.floor_ms = since_ms;
            reopened += 1;
        }
        if reopened > 0 {
            self.repaired = true;
            self.repair_void = false;
        }
        reopened
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_bus::Seq;
    use airc_core::EventId;

    fn at(counter: u64) -> Cursor {
        Cursor::new(Seq::new(1, counter), EventId::from_u128(counter as u128))
    }

    fn page(newest: u64, next_before: Option<u64>) -> Walked {
        Walked {
            newest: Some(at(newest)),
            next_before: next_before.map(at),
            floor: PageFloor::Above,
        }
    }

    const FLOOR: u64 = 1_000;

    // what this catches: the 2026-12-16 incident. A node returns after a long
    // outage; the head page is full of newer events. The stretch between the old
    // head and that page must become a hole that later turns walk to the old
    // head, with no floor (it is a gap between two known positions).
    #[test]
    fn an_outage_becomes_a_hole_walked_down_to_the_old_head() {
        let mut map = Coverage::default();
        assert_eq!(
            map.head_walked(&page(100, None), FLOOR),
            HeadOutcome::Advanced
        );
        assert!(
            map.holes().is_empty(),
            "the whole history fit the first page"
        );

        assert_eq!(
            map.head_walked(&page(900, Some(700)), FLOOR),
            HeadOutcome::Advanced
        );
        assert_eq!(map.head(), Some(at(900)));
        assert_eq!(map.holes().len(), 1);
        assert_eq!(map.holes()[0].after, Some(at(100)));
        assert_eq!(map.holes()[0].floor_ms, None);

        assert!(map.hole_walked(
            0,
            &Walked {
                newest: Some(at(699)),
                next_before: Some(at(500)),
                floor: PageFloor::Above,
            }
        ));
        assert_eq!(map.holes()[0].before, at(500));
        // the next page crosses the old head: covered edge to edge
        assert!(!map.hole_walked(
            0,
            &Walked {
                newest: Some(at(499)),
                next_before: Some(at(90)),
                floor: PageFloor::Above,
            }
        ));
        assert!(map.holes().is_empty());
    }

    // what this catches: repeated disconnects stacking overlapping holes, and a
    // busy head starving the oldest stretch. Each new hole is cut from below the
    // head, and turns alternate the newest and the oldest open hole.
    #[test]
    fn repeated_outages_keep_disjoint_holes_and_both_ends_get_turns() {
        let mut map = Coverage::default();
        map.head_walked(&page(100, None), FLOOR);
        map.head_walked(&page(500, Some(400)), FLOOR);
        map.head_walked(&page(900, Some(800)), FLOOR);
        let holes = map.holes();
        assert_eq!(holes.len(), 2);
        assert_eq!((holes[0].after, holes[0].before), (Some(at(500)), at(800)));
        assert_eq!((holes[1].after, holes[1].before), (Some(at(100)), at(400)));
        assert_eq!(map.next_hole(), Some(0));
        // a head page that reaches the old head opens nothing
        assert_eq!(
            map.head_walked(&page(950, Some(880)), FLOOR),
            HeadOutcome::Advanced
        );
        assert_eq!(map.holes().len(), 2);
        assert_eq!(
            map.head_walked(&page(950, Some(880)), FLOOR),
            HeadOutcome::Current
        );
    }

    // what this catches: a flapping link starving the oldest stretch (Codex's
    // review of #1759). Each connection manages one hole page and opens a fresh
    // gap; the end to ask next is part of the stored map, so the oldest hole
    // gets every second page whatever the connections do.
    #[test]
    fn short_reconnects_still_reach_the_oldest_hole() {
        let mut map = Coverage::default();
        map.head_walked(&page(100, None), FLOOR);
        map.head_walked(&page(500, Some(400)), FLOOR);
        let mut asked_oldest = 0;
        for round in 0..6u64 {
            // a new connection: the head moved, a fresh gap opened above the rest
            let newest = 1_000 + round * 100;
            map.head_walked(&page(newest, Some(newest - 50)), FLOOR);
            let stored = serde_json::to_string(&map).unwrap();
            map = serde_json::from_str(&stored).unwrap();
            let index = map.next_hole().unwrap();
            let oldest = map.holes().len() - 1;
            if index == oldest {
                asked_oldest += 1;
            }
            let hole = &map.holes()[index];
            let step = Cursor::new(
                Seq::new(1, hole.before.seq.counter - 10),
                EventId::from_u128(0),
            );
            // one page, then the link drops
            map.hole_walked(
                index,
                &Walked {
                    newest: Some(step),
                    next_before: Some(step),
                    floor: PageFloor::Above,
                },
            );
        }
        assert_eq!(asked_oldest, 3, "the oldest hole took every second page");
    }

    // what this catches: a duplicate page certifying coverage. Walking the same
    // position twice (a retried page) must not close or shrink a hole early.
    #[test]
    fn a_repeated_page_closes_nothing() {
        let mut map = Coverage::default();
        map.head_walked(&page(100, None), FLOOR);
        map.head_walked(&page(900, Some(700)), FLOOR);
        let repeated = Walked {
            newest: Some(at(699)),
            next_before: Some(at(500)),
            floor: PageFloor::Above,
        };
        assert!(map.hole_walked(0, &repeated));
        let once = map.holes().to_vec();
        assert!(map.hole_walked(0, &repeated));
        assert_eq!(map.holes(), once);
    }

    fn crossed(newest: u64, resume_before: Option<u64>) -> Walked {
        Walked {
            newest: Some(at(newest)),
            next_before: None,
            floor: PageFloor::Crossed {
                resume_before: resume_before.map(at),
            },
        }
    }

    // what this catches: a first contact that pages a room's whole history to
    // learn it is older than the floor, or that claims what it only filtered, or
    // a repair that walks the held stretch again. The stretch below the first
    // page stops where the responder met the floor and stays dormant AT that
    // position; a repair lowers the floor and continues from it; a page that
    // consumed nothing keeps the position; walking to the edge ends it.
    #[test]
    fn a_floored_stretch_stops_where_it_met_the_floor_and_a_repair_continues_from_there() {
        let mut map = Coverage::default();
        map.head_walked(&page(900, Some(700)), FLOOR);
        assert_eq!(map.holes()[0].floor_ms, Some(FLOOR));
        // one page above the floor, then the page that meets it at 430
        assert!(map.hole_walked(0, &page(699, Some(500))));
        assert!(!map.hole_walked(0, &crossed(499, Some(430))));
        let hole = &map.holes()[0];
        assert_eq!(
            (hole.after, hole.before, hole.floor_ms, hole.dormant),
            (None, at(430), Some(FLOOR), true)
        );
        assert_eq!(map.next_hole(), None, "a dormant stretch takes no turns");

        assert_eq!(
            map.reopen(Some(FLOOR)),
            0,
            "nothing is unknown at or above the floor"
        );
        assert_eq!(map.reopen(Some(400)), 1);
        let hole = &map.holes()[0];
        assert_eq!(
            (hole.before, hole.floor_ms, hole.dormant),
            (at(430), Some(400), false),
            "the walk continues from where it stopped, under the lower floor"
        );
        // the first page under the lower floor consumes nothing: position kept
        assert!(!map.hole_walked(0, &crossed(429, None)));
        let hole = &map.holes()[0];
        assert_eq!((hole.before, hole.dormant), (at(430), true));
        assert_eq!(
            map.reopen(Some(400)),
            0,
            "the same floor asks nothing again"
        );

        // a wider repair, then the walk reaches the start of the history
        assert_eq!(map.reopen(None), 1);
        assert_eq!(map.reopen(None), 0);
        assert!(map.hole_walked(0, &page(429, Some(200))));
        assert!(!map.hole_walked(0, &page(199, None)));
        assert!(map.holes().is_empty(), "walked to the edge: fully held");
    }

    // what this catches: a repair of the first-contact stretch lowering or
    // waking a gap between two known positions, which has no floor and is
    // always fetched whole.
    #[test]
    fn a_repair_leaves_stretches_without_a_floor_alone() {
        let mut map = Coverage::default();
        // first contact met its floor inside the newest-end page
        map.head_walked(&crossed(300, Some(240)), FLOOR);
        map.head_walked(&page(900, Some(700)), FLOOR);
        let before = map.holes().to_vec();
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].floor_ms, None);
        assert_eq!(map.reopen(Some(10)), 1);
        assert_eq!(map.holes()[0], before[0], "the gap above is untouched");
        assert_eq!(
            (
                map.holes()[1].before,
                map.holes()[1].floor_ms,
                map.holes()[1].dormant
            ),
            (at(240), Some(10), false)
        );
    }

    // what this catches: a first contact fetching a whole short room because
    // its newest-end page was asked with no floor (Codex's review of #1759 at
    // ce451da8: 30 recent + 100 old sent all 130 and recorded no stretch). The
    // newest-end page of a first contact meets the floor itself: held down to
    // the named position, a dormant stretch below it; a room that is all old is
    // dormant just above its newest event with nothing held; and a later newest-end
    // page, asked above the head, opens only a gap that carries no floor.
    #[test]
    fn a_first_contact_meets_its_floor_in_the_newest_end_page() {
        let mut mixed = Coverage::default();
        assert_eq!(
            mixed.head_walked(&crossed(130, Some(101)), FLOOR),
            HeadOutcome::Advanced
        );
        assert_eq!(mixed.head(), Some(at(130)));
        assert_eq!(
            mixed.holes(),
            &[Hole {
                after: None,
                before: at(101),
                floor_ms: Some(FLOOR),
                dormant: true
            }]
        );
        assert_eq!(mixed.next_hole(), None);

        let mut all_old = Coverage::default();
        all_old.head_walked(&crossed(50, None), FLOOR);
        assert_eq!(all_old.head(), Some(at(50)));
        assert_eq!(
            all_old.holes(),
            &[Hole {
                after: None,
                before: just_after(at(50)),
                floor_ms: Some(FLOOR),
                dormant: true
            }]
        );
        // the pinned top is above every envelope with that number, ties on the
        // number included, below the next number, and exists at the last counter
        let top = just_after(at(50));
        let tied = Cursor::new(Seq::new(1, 50), EventId::from_u128(u128::MAX - 1));
        assert!(at(50).is_before(&top) && tied.is_before(&top) && !at(51).is_before(&top));
        let last = Cursor::new(Seq::new(1, u64::MAX), EventId::from_u128(9));
        assert!(last.is_before(&just_after(last)));
        // the same newest position again changes nothing
        let stored = all_old.clone();
        assert_eq!(
            all_old.head_walked(&page(50, None), FLOOR),
            HeadOutcome::Current
        );
        assert_eq!(all_old, stored);
        // newer events arrive: asked above the head, held whole, no new floor
        assert_eq!(
            all_old.head_walked(&page(60, None), FLOOR),
            HeadOutcome::Advanced
        );
        assert_eq!(all_old.holes(), stored.holes());
        all_old.head_walked(&page(400, Some(300)), FLOOR);
        assert_eq!(
            all_old.holes()[0],
            Hole {
                after: Some(at(60)),
                before: at(300),
                floor_ms: None,
                dormant: false
            },
            "a gap between two known positions is fetched whole"
        );
        // the repair asks the old stretch from its own pinned top, never from
        // the newest end: what arrived since is not asked again
        assert_eq!(all_old.reopen(None), 1);
        assert_eq!(all_old.holes()[1].before, just_after(at(50)));
        assert!(all_old.hole_walked(1, &page(50, Some(20))));
        assert_eq!(all_old.holes()[1].before, at(20));
    }

    // what this catches: a coverage claim surviving a responder whose history was
    // replaced. Its newest position is behind this node's head (or it has none):
    // the map is dropped and NOTHING of that page is recorded, because it was
    // asked above a position the history no longer has; the next ask is a first
    // contact, under the floor.
    #[test]
    fn a_responder_whose_history_went_back_resets_the_map() {
        let mut map = Coverage::default();
        map.head_walked(&page(900, Some(700)), FLOOR);
        assert_eq!(
            map.head_walked(&page(50, Some(20)), FLOOR),
            HeadOutcome::Reset
        );
        assert_eq!((map.head(), map.holes().len()), (None, 0));

        map.head_walked(&page(900, Some(700)), FLOOR);
        let gone = Walked {
            newest: None,
            next_before: None,
            floor: PageFloor::Above,
        };
        assert_eq!(map.head_walked(&gone, FLOOR), HeadOutcome::Reset);
        assert_eq!((map.head(), map.holes().len()), (None, 0));
    }

    // what this catches: positions surviving a replaced transcript. A page from
    // another history generation drops the map, mid-hole included, and says the
    // page may not be recorded; the first binding and a matching one keep it.
    #[test]
    fn a_page_from_another_history_generation_drops_the_map() {
        let (first, second) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let mut map = Coverage::default();
        assert!(!map.bind(first));
        map.head_walked(&page(900, Some(700)), FLOOR);
        assert!(!map.bind(first));
        assert_eq!(map.holes().len(), 1);
        assert!(map.bind(second));
        assert_eq!(map.head(), None);
        assert!(map.holes().is_empty());
        assert!(!map.bind(second));
    }

    // what this catches: a repair granted against one history silently lost, or
    // silently carried, when the responder replaces its history (Codex's ruling
    // on #1759: the grant belongs to that generation). The new map starts with
    // no positions and no lowered floor, says the repair is void until one is
    // asked again, and a map that was never repaired says nothing.
    #[test]
    fn a_repair_is_void_on_the_history_that_replaces_the_one_it_was_granted_on() {
        let (first, second, third) = (
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            uuid::Uuid::from_u128(3),
        );
        let mut map = Coverage::default();
        map.bind(first);
        map.head_walked(&crossed(300, Some(240)), FLOOR);
        assert_eq!(map.reopen(None), 1);
        assert!(!map.repair_void());

        assert!(map.bind(second));
        assert!(
            map.repair_void(),
            "the repair did not move to the new history"
        );
        assert_eq!((map.head(), map.holes().len()), (None, 0));
        // the new history is walked as a first contact, under the default floor
        map.head_walked(&crossed(90, Some(70)), FLOOR);
        assert_eq!(map.holes()[0].floor_ms, Some(FLOOR));
        assert!(map.repair_void(), "walking does not clear it");
        // it survives the stored form, and a further replacement
        let stored = serde_json::to_string(&map).unwrap();
        map = serde_json::from_str(&stored).unwrap();
        assert!(map.bind(third));
        assert!(map.repair_void());
        // asking again is the new grant
        map.head_walked(&crossed(90, Some(70)), FLOOR);
        assert_eq!(map.reopen(None), 1);
        assert!(!map.repair_void());

        let mut never_repaired = Coverage::default();
        never_repaired.bind(first);
        never_repaired.head_walked(&crossed(300, Some(240)), FLOOR);
        assert!(never_repaired.bind(second));
        assert!(!never_repaired.repair_void());
    }

    // what this catches: the map not surviving a daemon restart. It is written
    // after each ingested page and read back at the next pass.
    #[test]
    fn the_map_survives_its_stored_form() {
        let mut map = Coverage::default();
        map.head_walked(&page(900, Some(700)), FLOOR);
        map.hole_walked(
            0,
            &Walked {
                newest: Some(at(699)),
                next_before: Some(at(500)),
                floor: PageFloor::Above,
            },
        );
        let stored = serde_json::to_string(&map).unwrap();
        assert_eq!(serde_json::from_str::<Coverage>(&stored).unwrap(), map);
    }
}
