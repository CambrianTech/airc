//! Every physical GitHub request through the machine's governor (card 73e67eb6). A [`GhMeter`] is
//! held by each GitHub client and reserves one slot in the account's shared budget ([`GhBudget`])
//! immediately before each request leaves: one verb may be several requests (a PR's metadata and
//! then each page of its checks, a 401 retry), and a response that spends the limit holds the very
//! next request. The account's own pacing delays a request until its slot frees
//! ([`GhBudget::admit`]); only GitHub's own limit is [`GhError::Held`], never sent. Before this, the merger's PR
//! polling went straight to GitHub and spent the account's limit unbudgeted.

use super::client::GhError;
use super::governor::{now_seconds, Admission, GhBudget, GhClass};

/// The account budget, and the class a client's requests are reserved as.
#[derive(Debug, Clone)]
pub struct GhMeter {
    budget: GhBudget,
    class: GhClass,
}

impl GhMeter {
    pub fn new(budget: GhBudget, class: GhClass) -> Self {
        Self { budget, class }
    }

    /// The machine account's shared budget: every process on this account counts against it.
    pub fn account(class: GhClass) -> Self {
        Self::new(GhBudget::account_default(), class)
    }

    /// Reserve one physical request, named by `request` (the gh argv, or `api <verb>` for REST),
    /// waiting out the account's own pacing. The reservation is file I/O under the budget's shared
    /// lock and the wait a sleep, so it runs on the blocking pool, never on an async worker.
    pub async fn reserve(&self, request: Vec<String>) -> Result<(), GhError> {
        let (budget, class) = (self.budget.clone(), self.class);
        let admission = tokio::task::spawn_blocking(move || budget.admit(&request, class))
            .await
            .map_err(|joined| GhError::Process(std::io::Error::other(joined)))??;
        match admission {
            Admission::Admitted => Ok(()),
            Admission::Limited {
                retry_after_secs,
                reason,
            } => Err(GhError::Held {
                retry_after_secs,
                reason,
            }),
        }
    }

    /// How long the account's shared backoff holds every request, in whole seconds (zero when
    /// none is armed): the wait a caller sleeps out after GitHub refused for its limit.
    pub fn held_for_secs(&self) -> u64 {
        self.budget
            .backoff_wait_secs(now_seconds())
            .max(0)
            .unsigned_abs()
    }

    /// Give GitHub's answer (its rate-limit headers, or gh's failure text) to the budget, so the
    /// next reservation follows GitHub's own count.
    pub fn note(&self, response_text: &str) {
        self.budget.note_rate_limit(response_text);
    }
}
