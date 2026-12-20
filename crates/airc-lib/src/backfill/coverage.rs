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
//! A hole with a `floor_ms` is walked by time filter: its frames older than the
//! floor are not sent. When such a hole reaches its lower edge it stays in the
//! map, dormant, saying exactly what is known: this range is covered at or above
//! the floor and unknown below it. A repair reopens it with an older floor.

use airc_bus::Cursor;
use serde::{Deserialize, Serialize};

/// A stretch of the responder's order this node has not (fully) walked: strictly
/// after `after`, strictly before `top`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hole {
    /// Lower edge; `None` reaches the start of the responder's history.
    pub after: Option<Cursor>,
    /// Upper edge the stretch started with. Kept so a repair can walk it again.
    pub top: Cursor,
    /// Where the walk continues: the next page is asked before this position.
    pub before: Cursor,
    /// Only frames at or after this occurrence time are fetched. `None`: all of them.
    pub floor_ms: Option<u64>,
    /// Only frames before this occurrence time are fetched: what an earlier walk
    /// of this same stretch already brought.
    pub ceiling_ms: Option<u64>,
    /// Walked to its lower edge under `floor_ms`: unknown below the floor.
    pub dormant: bool,
}

/// What one answered page said, read once every frame of it was durably ingested.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walked {
    /// Position of the newest raw envelope the responder examined.
    pub newest: Option<Cursor>,
    /// The responder's continuation; `None` when its history ends in this page.
    pub next_before: Option<Cursor>,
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
}

impl Coverage {
    /// Bind the map to the history generation a page was answered from. A map
    /// bound to another generation describes a transcript that no longer
    /// exists: it is dropped, and `true` says the page must not be recorded
    /// against it.
    pub fn bind(&mut self, history: uuid::Uuid) -> bool {
        let replaced = self.history.is_some_and(|bound| bound != history);
        if replaced {
            *self = Self::default();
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
        let mut outcome = HeadOutcome::Advanced;
        match (self.head, page.newest) {
            (None, None) => return HeadOutcome::Current,
            (Some(head), Some(newest)) if newest == head => return HeadOutcome::Current,
            (Some(_), None) => {
                self.forget_positions();
                return HeadOutcome::Reset;
            }
            (Some(head), Some(newest)) if newest.is_before(&head) => {
                self.forget_positions();
                outcome = HeadOutcome::Reset;
            }
            (None, Some(_)) | (Some(_), Some(_)) => {}
        }
        let below = self.head;
        self.head = page.newest;
        if let Some(next_before) = page.next_before {
            // The page ended above the old head: what lies between is unwalked.
            if below.is_none_or(|below| below.is_before(&next_before)) {
                self.holes.insert(
                    0,
                    Hole {
                        after: below,
                        top: next_before,
                        before: next_before,
                        floor_ms: below.is_none().then_some(first_contact_floor_ms),
                        ceiling_ms: None,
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
        if hole.floor_ms.is_some() {
            // Covered at or above the floor, unknown below it: say so, durably.
            hole.before = hole.top;
            hole.ceiling_ms = None;
            hole.dormant = true;
        } else {
            self.holes.remove(index);
        }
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

    /// Reopen every stretch that is unknown below a floor newer than `since_ms`,
    /// to be walked again down to `since_ms` (`None`: with no floor). What the
    /// earlier walk brought is excluded by its floor becoming the ceiling.
    /// Returns how many stretches were reopened.
    pub fn reopen(&mut self, since_ms: Option<u64>) -> usize {
        let mut reopened = 0;
        for hole in &mut self.holes {
            let Some(floor) = hole.floor_ms else { continue };
            if since_ms.is_some_and(|since| since >= floor) {
                continue;
            }
            if hole.dormant {
                hole.ceiling_ms = Some(floor);
                hole.before = hole.top;
                hole.dormant = false;
            }
            // A stretch still being walked keeps its position: the pages already
            // walked under the newer floor are walked again by a later reopen.
            hole.floor_ms = since_ms;
            reopened += 1;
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
                next_before: Some(at(500))
            }
        ));
        assert_eq!(map.holes()[0].before, at(500));
        // the next page crosses the old head: covered edge to edge
        assert!(!map.hole_walked(
            0,
            &Walked {
                newest: Some(at(499)),
                next_before: Some(at(90))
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
        assert_eq!((holes[0].after, holes[0].top), (Some(at(500)), at(800)));
        assert_eq!((holes[1].after, holes[1].top), (Some(at(100)), at(400)));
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
        };
        assert!(map.hole_walked(0, &repeated));
        let once = map.holes().to_vec();
        assert!(map.hole_walked(0, &repeated));
        assert_eq!(map.holes(), once);
    }

    // what this catches: a first contact claiming a whole history it only
    // filtered. The stretch below the first page is walked under the floor and
    // then kept, dormant, as "unknown below the floor"; a repair reopens it
    // with the earlier floor as its ceiling, and a repair with no floor ends it.
    #[test]
    fn first_contact_keeps_what_is_unknown_below_its_floor_and_a_repair_reopens_it() {
        let mut map = Coverage::default();
        map.head_walked(&page(900, Some(700)), FLOOR);
        assert_eq!(map.holes()[0].floor_ms, Some(FLOOR));
        assert!(!map.hole_walked(
            0,
            &Walked {
                newest: Some(at(699)),
                next_before: None
            }
        ));
        let hole = &map.holes()[0];
        assert!(hole.dormant);
        assert_eq!(
            (hole.after, hole.top, hole.before),
            (None, at(700), at(700))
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
            (hole.floor_ms, hole.ceiling_ms, hole.dormant),
            (Some(400), Some(FLOOR), false)
        );
        assert!(!map.hole_walked(
            0,
            &Walked {
                newest: Some(at(699)),
                next_before: None
            }
        ));
        assert!(map.holes()[0].dormant);

        assert_eq!(map.reopen(None), 1);
        assert!(!map.hole_walked(
            0,
            &Walked {
                newest: Some(at(699)),
                next_before: None
            }
        ));
        assert!(
            map.holes().is_empty(),
            "walked with no floor: fully covered"
        );
    }

    // what this catches: a coverage claim surviving a responder whose history was
    // replaced. Its newest position is behind this node's head (or it has none):
    // the map is dropped and the page read as a first contact.
    #[test]
    fn a_responder_whose_history_went_back_resets_the_map() {
        let mut map = Coverage::default();
        map.head_walked(&page(900, Some(700)), FLOOR);
        assert_eq!(
            map.head_walked(&page(50, Some(20)), FLOOR),
            HeadOutcome::Reset
        );
        assert_eq!(map.head(), Some(at(50)));
        assert_eq!(map.holes().len(), 1);
        assert_eq!(map.holes()[0].after, None);
        assert_eq!(map.holes()[0].floor_ms, Some(FLOOR));

        let gone = Walked {
            newest: None,
            next_before: None,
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
            },
        );
        let stored = serde_json::to_string(&map).unwrap();
        assert_eq!(serde_json::from_str::<Coverage>(&stored).unwrap(), map);
    }
}
