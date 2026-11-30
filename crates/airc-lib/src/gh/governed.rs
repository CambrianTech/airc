//! Every GitHub call through the machine's governor (card 73e67eb6). [`Governed`] implements
//! [`GhClient`] around any client: each verb reserves its slot in the account's shared budget
//! ([`GhBudget`]) before the inner client runs, and a call the budget refuses is
//! [`GhError::Held`], never sent. A client built for production is always wrapped
//! ([`super::production_gh_client`]), so no production call can skip the budget: before this, the
//! merger's PR polling went straight to GitHub and spent the account's limit unbudgeted.

use async_trait::async_trait;

use super::client::{
    BranchCheckRollupArgs, GhCheck, GhClient, GhError, IssueCreateArgs, IssueCreated, IssueView,
    IssueViewArgs, MergeReceipt, PrCommentArgs, PrCommented, PrCreateArgs, PrCreated, PrDiffArgs,
    PrEditBaseArgs, PrForBranchArgs, PrMergeArgs, PrSummary, PrView, PrViewArgs,
};
use super::governor::{now_seconds, GhBudget, GhClass, Reservation};

/// `inner`, with every call reserved in `budget` as `class` first.
pub struct Governed<C> {
    inner: C,
    budget: GhBudget,
    class: GhClass,
}

impl<C: GhClient> Governed<C> {
    pub fn new(inner: C, budget: GhBudget, class: GhClass) -> Self {
        Self {
            inner,
            budget,
            class,
        }
    }

    /// Reserve one GitHub call named `verb`. The reservation is file I/O under the budget's shared
    /// lock, so it runs on the blocking pool, never on an async worker.
    async fn reserve(&self, verb: &'static str) -> Result<(), GhError> {
        let (budget, class) = (self.budget.clone(), self.class);
        let reservation = tokio::task::spawn_blocking(move || {
            budget.reserve_class(&["api".to_string(), verb.to_string()], now_seconds(), class)
        })
        .await
        .map_err(|joined| GhError::Process(std::io::Error::other(joined)))??;
        match reservation {
            Reservation::Allowed => Ok(()),
            Reservation::Denied {
                retry_after_secs,
                reason,
            } => Err(GhError::Held {
                retry_after_secs,
                reason,
            }),
        }
    }
}

#[async_trait]
impl<C: GhClient> GhClient for Governed<C> {
    async fn pr_view(&self, args: PrViewArgs) -> Result<PrView, GhError> {
        self.reserve("pr:view").await?;
        self.inner.pr_view(args).await
    }

    async fn pr_create(&self, args: PrCreateArgs) -> Result<PrCreated, GhError> {
        self.reserve("pr:create").await?;
        self.inner.pr_create(args).await
    }

    async fn pr_merge(&self, args: PrMergeArgs) -> Result<MergeReceipt, GhError> {
        self.reserve("pr:merge").await?;
        self.inner.pr_merge(args).await
    }

    async fn pr_edit_base(&self, args: PrEditBaseArgs) -> Result<(), GhError> {
        self.reserve("pr:edit-base").await?;
        self.inner.pr_edit_base(args).await
    }

    async fn branch_check_rollup(
        &self,
        args: BranchCheckRollupArgs,
    ) -> Result<Vec<GhCheck>, GhError> {
        self.reserve("checks:branch").await?;
        self.inner.branch_check_rollup(args).await
    }

    async fn issue_view(&self, args: IssueViewArgs) -> Result<IssueView, GhError> {
        self.reserve("issue:view").await?;
        self.inner.issue_view(args).await
    }

    async fn pr_diff(&self, args: PrDiffArgs) -> Result<String, GhError> {
        self.reserve("pr:diff").await?;
        self.inner.pr_diff(args).await
    }

    async fn pr_comment(&self, args: PrCommentArgs) -> Result<PrCommented, GhError> {
        self.reserve("pr:comment").await?;
        self.inner.pr_comment(args).await
    }

    async fn issue_create(&self, args: IssueCreateArgs) -> Result<IssueCreated, GhError> {
        self.reserve("issue:create").await?;
        self.inner.issue_create(args).await
    }

    async fn pr_for_branch(&self, args: PrForBranchArgs) -> Result<Option<PrSummary>, GhError> {
        self.reserve("pr:for-branch").await?;
        self.inner.pr_for_branch(args).await
    }
}

#[cfg(test)]
#[path = "governed/tests.rs"]
mod tests;
