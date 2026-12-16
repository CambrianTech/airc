//! How much the account may send, and which class may send next: pure decisions over GitHub's own
//! count and the requests still in the window, so every rule is checked without files or a clock.

use super::GhClass;

/// How long one request counts against the pace, in seconds. Half-open: a request sent at `t`
/// counts while `now < t + WINDOW_SECS`, so the instant it stops counting is the instant its slot
/// frees.
pub(super) const WINDOW_SECS: f64 = 60.0;

/// Requests kept back from GitHub's remaining count, so a person's own `gh` use on this account
/// still works when every process here has spent the rest.
pub const QUOTA_FLOOR: u64 = 50;

/// What the account may send per window, read from GitHub's own count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pace {
    /// This many requests per [`WINDOW_SECS`] (at least one).
    Spendable(usize),
    /// GitHub's count is at [`QUOTA_FLOOR`] until it resets at `until` (epoch seconds).
    Exhausted { until: f64 },
}

impl Pace {
    /// The pace at `now` from GitHub's count `(remaining, reset)`: what remains above the floor,
    /// spread evenly over the time until GitHub resets it (a count resetting within one window is
    /// spendable in that window). A fixed local cap stood here (30 a minute): it refused the
    /// mesh's own registry at 24 of 24 while GitHub reported 4,764 of 5,000 left (2026-12-16).
    pub fn at((remaining, reset): (u64, f64), now: f64) -> Pace {
        match remaining.saturating_sub(QUOTA_FLOOR) {
            0 => Pace::Exhausted { until: reset },
            spendable => Pace::Spendable(
                (spendable as f64 * WINDOW_SECS / (reset - now).max(WINDOW_SECS)).ceil() as usize,
            ),
        }
    }
}

/// How many requests of each class the window holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Counts([usize; GhClass::ALL.len()]);

impl Counts {
    pub(super) fn of(classes: impl IntoIterator<Item = GhClass>) -> Self {
        let mut counts = Counts::default();
        for class in classes {
            counts.0[class.index()] += 1;
        }
        counts
    }

    pub(super) fn total(&self) -> usize {
        self.0.iter().sum()
    }

    fn class(&self, class: GhClass) -> usize {
        self.0[class.index()]
    }
}

/// Each class's guaranteed share of the pace: a fifth, the six of thirty the registry and recovery
/// floors held before the pace was measured, and at least one request. Four shares leave a fifth
/// of any pace of five or more to borrow.
fn share(pace: usize) -> usize {
    (pace / 5).max(1)
}

/// Whether `class` may send one more request: always within its own share, and beyond it only
/// what is left once every other class's unused share is held back for that class. So no class,
/// however busy, takes another's share, and every class is admitted within one window: its own
/// entries leave the window, and its share is then free.
pub(super) fn admits(class: GhClass, counts: &Counts, pace: usize) -> bool {
    let share = share(pace);
    let total = counts.total();
    if total >= pace {
        return false;
    }
    if counts.class(class) < share {
        return true;
    }
    let held_for_others: usize = GhClass::ALL
        .into_iter()
        .filter(|other| *other != class)
        .map(|other| share.saturating_sub(counts.class(other)))
        .sum();
    total + held_for_others < pace
}
