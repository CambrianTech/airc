//! A card's CI, as anyone reading the card sees it: which of its pull request's checks failed or
//! still run at the PR's head. One owner for every reader, an agent at `airc work show` or a resident
//! at continuum's `work/get` (Joel, 2026-12-01: everyone has the same abilities; continuum wraps airc,
//! it never re-engineers it). Read through the governed GitHub client, so a card read spends the
//! account's shared budget like every other call.
//!
//! Why it exists (M5, 2026-12-01): Benchy's airc #1709 sat red on every gate for five hours while
//! she reported "awaiting review verdicts"; Atlas learned her #6342 failed only from a reviewer. The
//! effect of a submit belongs in front of whoever submitted, on the read they already make.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use airc_work::{CardState, SubmissionHead, WorkCard};
use serde::{Deserialize, Serialize};

use crate::gh::check_outcome::{current_runs, CheckOutcome};
use crate::gh::client::{GhCheck, GhClient as _, PrViewArgs};
use crate::gh::governor::GhClass;
use crate::gh::reqwest_client::ReqwestGhClient;

/// A card's pull request checks at its head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "read", rename_all = "snake_case")]
pub enum CardChecks {
    /// Read at the PR's head.
    AtHead {
        number: u64,
        head: String,
        failed: Vec<String>,
        running: Vec<String>,
        passed: u64,
    },
    /// GitHub did not answer; the card itself is still read.
    Unread { why: String },
}

impl CardChecks {
    /// The line a reader is shown before her next step, when something failed or still runs.
    pub fn said(&self) -> Option<String> {
        match self {
            Self::AtHead { number, head, failed, .. } if !failed.is_empty() => Some(format!(
                "CI failed on pull request #{number} at {}: {}. Its logs: code/github/pr-checks {{\"number\": {number}}}, or `gh pr checks {number}`.",
                short(head),
                failed.join(", ")
            )),
            Self::AtHead { number, head, running, .. } if !running.is_empty() => Some(format!(
                "CI is still running on pull request #{number} at {}: {}.",
                short(head),
                running.join(", ")
            )),
            Self::AtHead { .. } | Self::Unread { .. } => None,
        }
    }
}

fn short(head: &str) -> &str {
    head.get(..10).map_or(head, |prefix| prefix)
}

type Finished = HashMap<(String, u64), (String, CardChecks)>;

/// Finished check rollups, one per pull request, by the head they ran on. A finished result at a
/// commit never changes, so it is read from GitHub once: a card read whose latest submission is at
/// that head costs nothing (measured on the M5, 2026-12-01: a GitHub read made continuum's work/get
/// 1.2-1.6 s against 0.07-0.10 s without one; with this, 1.08 s once, then 0.12 s and 0.08 s).
/// Running or not-yet-started rollups are never kept. A newer head replaces the older, so it holds
/// at most one entry per pull request. A long-lived reader owns one; a one-shot reader a fresh one.
#[derive(Default)]
pub struct ChecksAtHead {
    finished: Mutex<Finished>,
}

impl ChecksAtHead {
    /// `card`'s pull request checks at its latest submission's head (what review judges; a finished
    /// rollup there never changes, so it is kept), or at the PR's head for a submission that recorded
    /// none. `None` for a card with no linked pull request, or one that has ended.
    pub async fn read(&self, card: &WorkCard) -> Option<CardChecks> {
        if matches!(card.state, CardState::Merged | CardState::Closed) {
            return None;
        }
        let pull_request = card.pull_request.as_ref()?;
        let repo = card.repo.as_str();
        let submitted = card.latest_submission().and_then(|s| match &s.head {
            SubmissionHead::At(head) => Some(head.to_string()),
            SubmissionHead::Unrecorded => None,
        });
        let Some(head) = submitted else {
            return Some(read_pr_head(repo, pull_request.number).await);
        };
        let key = (repo.to_string(), pull_request.number);
        if let Some((kept_at, kept)) = self.lock().get(&key) {
            if *kept_at == head {
                return Some(kept.clone());
            }
        }
        let read = read_at(repo, pull_request.number, head.clone()).await;
        if let CardChecks::AtHead {
            failed,
            running,
            passed,
            ..
        } = &read
        {
            if running.is_empty() && (!failed.is_empty() || *passed > 0) {
                self.lock().insert(key, (head, read.clone()));
            }
        }
        Some(read)
    }

    fn lock(&self) -> MutexGuard<'_, Finished> {
        // A poisoned map only lost a kept read; every entry is re-readable from GitHub.
        self.finished.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Failed names, running names and the passed count of a rollup.
/// Only the runs that speak for the head count: a re-run supersedes its earlier runs, the same selection
/// the merge gate makes, so the tally and the gate cannot disagree about a re-run check.
fn tally(checks: &[GhCheck]) -> (Vec<String>, Vec<String>, u64) {
    let (mut failed, mut running, mut passed) = (Vec::new(), Vec::new(), 0u64);
    for check in current_runs(checks) {
        let name = match check.name.clone() {
            Some(name) => name,
            None => "(unnamed check)".to_string(),
        };
        match check.outcome() {
            CheckOutcome::Failed
            | CheckOutcome::Cancelled
            | CheckOutcome::TimedOut
            | CheckOutcome::NoVerdict => failed.push(name),
            CheckOutcome::Running => running.push(name),
            CheckOutcome::Passed => passed += 1,
            CheckOutcome::Skipped => {}
        }
    }
    (failed, running, passed)
}

/// The check runs at commit `head` of pull request `number`, read now through the governed client.
async fn read_at(repo: &str, number: u64, head: String) -> CardChecks {
    let checks = match ReqwestGhClient::new(GhClass::Interactive) {
        Ok(client) => client.checks_at(repo, &head).await,
        Err(unbuilt) => Err(unbuilt),
    };
    match checks {
        Ok(checks) => {
            let (failed, running, passed) = tally(&checks);
            CardChecks::AtHead {
                number,
                head,
                failed,
                running,
                passed,
            }
        }
        Err(unread) => CardChecks::Unread {
            why: unread.to_string(),
        },
    }
}

/// Pull request `number`'s checks at its current head, read now through the governed client.
async fn read_pr_head(repo: &str, number: u64) -> CardChecks {
    let viewed = match ReqwestGhClient::new(GhClass::Interactive) {
        Ok(client) => {
            client
                .pr_view(PrViewArgs {
                    repo: repo.to_string(),
                    number,
                    cwd: None,
                })
                .await
        }
        Err(unbuilt) => Err(unbuilt),
    };
    let view = match viewed {
        Ok(view) => view,
        Err(unread) => {
            return CardChecks::Unread {
                why: unread.to_string(),
            }
        }
    };
    let (failed, running, passed) = tally(
        view.status_check_rollup
            .as_deref()
            .map_or(&[], |checks| checks),
    );
    match view.head_ref_oid {
        Some(head) => CardChecks::AtHead {
            number,
            head,
            failed,
            running,
            passed,
        },
        None => CardChecks::Unread {
            why: "GitHub answered the pull request without its head commit".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(failed: &[&str], running: &[&str]) -> CardChecks {
        CardChecks::AtHead {
            number: 1709,
            head: "8dd34d049a0eef8e14ceafb7f4b5821024c70227".into(),
            failed: failed.iter().map(|s| s.to_string()).collect(),
            running: running.iter().map(|s| s.to_string()).collect(),
            passed: 3,
        }
    }

    // what this catches: a red PR read as nothing to say (Benchy, airc #1709, five hours
    // "awaiting review" on a PR that never compiled), and a green or unread one said as a failure.
    #[test]
    fn a_failure_is_said_first_with_where_its_logs_are_and_green_says_nothing() {
        let red = at(
            &["cargo clippy (deny warnings)", "cargo test (macos-latest)"],
            &["cargo test (windows-latest)"],
        )
        .said()
        .expect("a failure is said");
        assert!(red.starts_with(
            "CI failed on pull request #1709 at 8dd34d049a: cargo clippy (deny warnings), cargo test (macos-latest)."
        ));
        assert!(red.contains("code/github/pr-checks {\"number\": 1709}"));
        assert!(at(&[], &["cargo fmt --check"])
            .said()
            .is_some_and(|s| s.starts_with("CI is still running")));
        assert_eq!(at(&[], &[]).said(), None);
        assert_eq!(
            CardChecks::Unread {
                why: "rate limited".into()
            }
            .said(),
            None
        );
    }

    // what this catches: a cancelled, timed-out or verdict-less check counted as passed or running
    // in the card's tally, so a reviewer reads "checks passed" for a head with no verdict.
    #[test]
    fn a_check_without_a_passing_verdict_is_tallied_as_failed() {
        let check = |status: &str, conclusion: Option<&str>| GhCheck {
            conclusion: conclusion.map(str::to_string),
            status: Some(status.to_string()),
            name: Some(conclusion.map_or("none", |c| c).to_string()),
            started_at: None,
        };
        let (failed, running, passed) = tally(&[
            check("completed", Some("success")),
            check("COMPLETED", Some("CANCELLED")),
            check("COMPLETED", Some("TIMED_OUT")),
            check("COMPLETED", Some("ACTION_REQUIRED")),
            check("COMPLETED", Some("SKIPPED")),
            check("in_progress", None),
        ]);
        assert_eq!(failed, ["CANCELLED", "TIMED_OUT", "ACTION_REQUIRED"]);
        assert_eq!(running, ["none"]);
        assert_eq!(passed, 1);
    }

    // what this catches: a check that failed and was re-run green still listed as failed in the
    // card's tally while the merge gate, which reads only the current run, says green.
    #[test]
    fn a_rerun_supersedes_the_earlier_run_in_the_tally() {
        let run = |conclusion: &str, started_at: &str| GhCheck {
            conclusion: Some(conclusion.to_string()),
            status: Some("COMPLETED".to_string()),
            name: Some("cargo test".to_string()),
            started_at: Some(started_at.to_string()),
        };
        let (failed, running, passed) = tally(&[
            run("FAILURE", "2026-05-29T03:00:00Z"),
            run("SUCCESS", "2026-05-29T04:00:00Z"),
        ]);
        assert!(
            failed.is_empty() && running.is_empty(),
            "{failed:?} {running:?}"
        );
        assert_eq!(passed, 1);
    }
}
