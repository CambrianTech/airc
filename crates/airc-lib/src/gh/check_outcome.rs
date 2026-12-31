//! What one check concluded, read from GitHub's `status` and `conclusion` strings in exactly one place.
//!
//! Three readers each matched those strings with a catch-all arm and disagreed: the merge gate skipped a
//! completed check with an unknown conclusion, the card's check tally called it failed, and both kept their
//! own spelling of "failure-shaped". Readers now match this enum exhaustively, so a conclusion nobody decided
//! about cannot fall through: adding a variant fails the build at every reader.

use super::client::GhCheck;

/// Where a check stands. `match` it without a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Concluded SUCCESS or NEUTRAL.
    Passed,
    /// Concluded SKIPPED: it was never meant to run for this change.
    Skipped,
    /// Concluded FAILURE: the check ran and judged the change red.
    Failed,
    /// Stopped before a verdict by a person, a newer push or the runner (CANCELLED).
    Cancelled,
    /// Stopped before a verdict by GitHub's job time limit (TIMED_OUT).
    TimedOut,
    /// Completed with no conclusion or one this build does not know (ACTION_REQUIRED,
    /// STARTUP_FAILURE, STALE, anything new): no verdict was reached.
    NoVerdict,
    /// Not completed: queued, in progress, waiting or pending.
    Running,
}

impl GhCheck {
    /// This check's outcome. The REST and GraphQL shapes differ in case, so both are accepted.
    pub fn outcome(&self) -> CheckOutcome {
        let is = |value: &Option<String>, word: &str| {
            value
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(word))
        };
        let concluded = |word: &str| is(&self.conclusion, word);
        if concluded("SUCCESS") || concluded("NEUTRAL") {
            CheckOutcome::Passed
        } else if concluded("SKIPPED") {
            CheckOutcome::Skipped
        } else if concluded("FAILURE") {
            CheckOutcome::Failed
        } else if concluded("CANCELLED") {
            CheckOutcome::Cancelled
        } else if concluded("TIMED_OUT") {
            CheckOutcome::TimedOut
        } else if is(&self.status, "COMPLETED") || self.conclusion.is_some() {
            CheckOutcome::NoVerdict
        } else {
            CheckOutcome::Running
        }
    }
}

/// The runs that speak for a revision: a check re-run on the same head
/// supersedes its earlier runs of the same name, the rule GitHub's own
/// required checks apply. Without it, a force-push's cancelled runs stayed
/// "failing" beside their green successors forever (airc #1539: 13 cancelled,
/// all 15 latest green, merge refused). Fail-closed: a run is dropped only
/// for a same-named run that provably started later; a missing name or
/// timestamp, or a tie, keeps both.
pub fn current_runs(runs: &[GhCheck]) -> impl Iterator<Item = &GhCheck> {
    let started = |c: &GhCheck| {
        c.started_at
            .as_deref()
            .and_then(super::client::parse_iso_timestamp_ms)
    };
    runs.iter().filter(move |earlier| {
        !runs.iter().any(|later| {
            match (
                later.name.as_deref(),
                earlier.name.as_deref(),
                started(later),
                started(earlier),
            ) {
                (Some(a), Some(b), Some(l), Some(e)) => a == b && l > e,
                _ => false,
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(status: Option<&str>, conclusion: Option<&str>) -> GhCheck {
        GhCheck {
            conclusion: conclusion.map(str::to_string),
            status: status.map(str::to_string),
            name: Some("cargo test".to_string()),
            started_at: None,
        }
    }

    #[test]
    fn every_known_spelling_maps_to_one_outcome_and_the_unknown_is_no_verdict() {
        // what this catches: a reader deciding for itself what an unfamiliar or lowercase conclusion
        // means; an unknown conclusion on a completed check must never read as passed or running.
        for (status, conclusion, expected) in [
            (Some("COMPLETED"), Some("SUCCESS"), CheckOutcome::Passed),
            (Some("completed"), Some("neutral"), CheckOutcome::Passed),
            (Some("COMPLETED"), Some("SKIPPED"), CheckOutcome::Skipped),
            (Some("completed"), Some("failure"), CheckOutcome::Failed),
            (
                Some("COMPLETED"),
                Some("CANCELLED"),
                CheckOutcome::Cancelled,
            ),
            (Some("COMPLETED"), Some("TIMED_OUT"), CheckOutcome::TimedOut),
            (
                Some("COMPLETED"),
                Some("ACTION_REQUIRED"),
                CheckOutcome::NoVerdict,
            ),
            (
                Some("COMPLETED"),
                Some("STARTUP_FAILURE"),
                CheckOutcome::NoVerdict,
            ),
            (Some("COMPLETED"), None, CheckOutcome::NoVerdict),
            (None, Some("SOMETHING_NEW"), CheckOutcome::NoVerdict),
            (Some("IN_PROGRESS"), None, CheckOutcome::Running),
            (Some("QUEUED"), None, CheckOutcome::Running),
            (None, None, CheckOutcome::Running),
        ] {
            let outcome = check(status, conclusion).outcome();
            assert_eq!(outcome, expected, "{status:?} {conclusion:?}");
        }
    }
}
