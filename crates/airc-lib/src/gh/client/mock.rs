use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{
    BranchCheckRollupArgs, GhCheck, GhClient, GhError, IssueCreateArgs, IssueCreated, IssueView,
    IssueViewArgs, MergeReceipt, PrCommentArgs, PrCommented, PrCreateArgs, PrCreated, PrDiffArgs,
    PrEditBaseArgs, PrForBranchArgs, PrMergeArgs, PrRefs, PrRefsArgs, PrSummary, PrView,
    PrViewArgs, RepoArgs,
};

/// One verb's queued responses and the arguments it was called with, in order. All state is
/// `Mutex`-protected for `&self` interior mutability (the trait methods take `&self`).
struct Canned<A, R> {
    queue: Mutex<VecDeque<Result<R, GhError>>>,
    calls: Mutex<Vec<A>>,
}

impl<A, R> Default for Canned<A, R> {
    fn default() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl<A: Clone, R> Canned<A, R> {
    fn queue(&self, result: Result<R, GhError>) {
        self.queue.lock().unwrap().push_back(result);
    }

    /// Record `args` and answer with the next queued response, or a loud error naming `method`.
    fn answer(&self, method: &str, args: A) -> Result<R, GhError> {
        self.calls.lock().unwrap().push(args);
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(unqueued(method)))
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn received(&self) -> Vec<A> {
        self.calls.lock().unwrap().clone()
    }
}

/// Per-verb response queue + per-verb call record.
#[derive(Default)]
pub struct MockGhClient {
    pr_view: Canned<PrViewArgs, PrView>,
    pr_create: Canned<PrCreateArgs, PrCreated>,
    pr_merge: Canned<PrMergeArgs, MergeReceipt>,
    pr_edit_base: Canned<PrEditBaseArgs, ()>,
    branch_check_rollup: Canned<BranchCheckRollupArgs, Vec<GhCheck>>,
    issue_view: Canned<IssueViewArgs, IssueView>,
    pr_diff: Canned<PrDiffArgs, String>,
    pr_comment: Canned<PrCommentArgs, PrCommented>,
    issue_create: Canned<IssueCreateArgs, IssueCreated>,
    pr_for_branch: Canned<PrForBranchArgs, Option<PrSummary>>,
    pr_refs: Canned<PrRefsArgs, PrRefs>,
    repo_default_branch: Canned<RepoArgs, String>,
}

impl MockGhClient {
    pub fn new() -> Self {
        Self::default()
    }

    // --- queue responses (FIFO per verb) ---

    /// Queue the next [`GhClient::pr_view`] outcome. FIFO.
    pub fn queue_pr_view(&self, result: Result<PrView, GhError>) {
        self.pr_view.queue(result);
    }
    pub fn queue_pr_create(&self, result: Result<PrCreated, GhError>) {
        self.pr_create.queue(result);
    }
    pub fn queue_pr_merge(&self, result: Result<MergeReceipt, GhError>) {
        self.pr_merge.queue(result);
    }
    pub fn queue_pr_edit_base(&self, result: Result<(), GhError>) {
        self.pr_edit_base.queue(result);
    }
    pub fn queue_branch_check_rollup(&self, result: Result<Vec<GhCheck>, GhError>) {
        self.branch_check_rollup.queue(result);
    }
    /// Queue the next [`GhClient::issue_view`] outcome. FIFO. Card #356.
    pub fn queue_issue_view(&self, result: Result<IssueView, GhError>) {
        self.issue_view.queue(result);
    }
    pub fn queue_pr_diff(&self, result: Result<String, GhError>) {
        self.pr_diff.queue(result);
    }
    pub fn queue_pr_comment(&self, result: Result<PrCommented, GhError>) {
        self.pr_comment.queue(result);
    }
    pub fn queue_issue_create(&self, result: Result<IssueCreated, GhError>) {
        self.issue_create.queue(result);
    }
    pub fn queue_pr_for_branch(&self, result: Result<Option<PrSummary>, GhError>) {
        self.pr_for_branch.queue(result);
    }
    pub fn queue_pr_refs(&self, result: Result<PrRefs, GhError>) {
        self.pr_refs.queue(result);
    }
    pub fn queue_repo_default_branch(&self, result: Result<String, GhError>) {
        self.repo_default_branch.queue(result);
    }

    // --- call records ---

    pub fn pr_view_call_count(&self) -> usize {
        self.pr_view.count()
    }
    pub fn pr_create_call_count(&self) -> usize {
        self.pr_create.count()
    }
    pub fn pr_merge_call_count(&self) -> usize {
        self.pr_merge.count()
    }
    pub fn pr_edit_base_call_count(&self) -> usize {
        self.pr_edit_base.count()
    }
    pub fn branch_check_rollup_call_count(&self) -> usize {
        self.branch_check_rollup.count()
    }

    /// Snapshot of every [`GhClient::pr_view`] call's args, in
    /// invocation order. Useful for asserting "the merger
    /// queried PR 42 first, then PR 43" patterns.
    pub fn received_pr_view_calls(&self) -> Vec<PrViewArgs> {
        self.pr_view.received()
    }
    pub fn received_pr_create_calls(&self) -> Vec<PrCreateArgs> {
        self.pr_create.received()
    }
    pub fn received_pr_merge_calls(&self) -> Vec<PrMergeArgs> {
        self.pr_merge.received()
    }
    pub fn received_pr_edit_base_calls(&self) -> Vec<PrEditBaseArgs> {
        self.pr_edit_base.received()
    }
    pub fn received_branch_check_rollup_calls(&self) -> Vec<BranchCheckRollupArgs> {
        self.branch_check_rollup.received()
    }
    pub fn received_issue_view_calls(&self) -> Vec<IssueViewArgs> {
        self.issue_view.received()
    }
    pub fn received_pr_diff_calls(&self) -> Vec<PrDiffArgs> {
        self.pr_diff.received()
    }
    pub fn received_pr_comment_calls(&self) -> Vec<PrCommentArgs> {
        self.pr_comment.received()
    }
    pub fn received_issue_create_calls(&self) -> Vec<IssueCreateArgs> {
        self.issue_create.received()
    }
    pub fn received_pr_for_branch_calls(&self) -> Vec<PrForBranchArgs> {
        self.pr_for_branch.received()
    }
    pub fn received_pr_refs_calls(&self) -> Vec<PrRefsArgs> {
        self.pr_refs.received()
    }
}

/// Build the "no response queued" error so test failures name
/// the method that wasn't set up. Centralized so the message
/// shape is consistent.
fn unqueued(method: &str) -> GhError {
    GhError::Process(std::io::Error::other(format!(
        "MockGhClient::{method} called but no response was queued — \
             set one via queue_{method}() before invoking",
    )))
}

#[async_trait]
impl GhClient for MockGhClient {
    async fn pr_view(&self, args: PrViewArgs) -> Result<PrView, GhError> {
        self.pr_view.answer("pr_view", args)
    }
    async fn pr_create(&self, args: PrCreateArgs) -> Result<PrCreated, GhError> {
        self.pr_create.answer("pr_create", args)
    }
    async fn pr_merge(&self, args: PrMergeArgs) -> Result<MergeReceipt, GhError> {
        self.pr_merge.answer("pr_merge", args)
    }
    async fn pr_edit_base(&self, args: PrEditBaseArgs) -> Result<(), GhError> {
        self.pr_edit_base.answer("pr_edit_base", args)
    }
    async fn branch_check_rollup(
        &self,
        args: BranchCheckRollupArgs,
    ) -> Result<Vec<GhCheck>, GhError> {
        self.branch_check_rollup.answer("branch_check_rollup", args)
    }
    async fn issue_view(&self, args: IssueViewArgs) -> Result<IssueView, GhError> {
        self.issue_view.answer("issue_view", args)
    }
    async fn pr_diff(&self, args: PrDiffArgs) -> Result<String, GhError> {
        self.pr_diff.answer("pr_diff", args)
    }
    async fn pr_comment(&self, args: PrCommentArgs) -> Result<PrCommented, GhError> {
        self.pr_comment.answer("pr_comment", args)
    }
    async fn issue_create(&self, args: IssueCreateArgs) -> Result<IssueCreated, GhError> {
        self.issue_create.answer("issue_create", args)
    }
    async fn pr_for_branch(&self, args: PrForBranchArgs) -> Result<Option<PrSummary>, GhError> {
        self.pr_for_branch.answer("pr_for_branch", args)
    }
    async fn pr_refs(&self, args: PrRefsArgs) -> Result<PrRefs, GhError> {
        self.pr_refs.answer("pr_refs", args)
    }
    async fn repo_default_branch(&self, args: RepoArgs) -> Result<String, GhError> {
        self.repo_default_branch.answer("repo_default_branch", args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_for_pr(number: u64) -> PrViewArgs {
        PrViewArgs {
            repo: "CambrianTech/airc".to_string(),
            number,
            cwd: None,
        }
    }

    fn ok_view(state: &str) -> PrView {
        PrView {
            state: state.to_string(),
            mergeable: "MERGEABLE".to_string(),
            status_check_rollup: Some(Vec::new()),
            merged_at: None,
            base_ref_name: None,
            base_ref_oid: None,
            head_ref_oid: None,
            base_default_branch: None,
        }
    }

    #[tokio::test]
    async fn queued_pr_view_responses_fire_in_order() {
        let mock = MockGhClient::new();
        mock.queue_pr_view(Ok(ok_view("OPEN")));
        mock.queue_pr_view(Ok(ok_view("MERGED")));

        let first = mock.pr_view(args_for_pr(42)).await.unwrap();
        let second = mock.pr_view(args_for_pr(43)).await.unwrap();

        assert_eq!(first.state, "OPEN");
        assert_eq!(second.state, "MERGED");
    }

    #[tokio::test]
    async fn unqueued_response_returns_loud_error_with_method_name() {
        let mock = MockGhClient::new();
        let err = mock.pr_view(args_for_pr(1)).await.unwrap_err();
        let GhError::Process(io) = err else {
            panic!("expected GhError::Process for empty queue, got something else");
        };
        assert!(
            io.to_string().contains("MockGhClient::pr_view"),
            "error must name the unset method: {io}"
        );
        assert!(
            io.to_string().contains("queue_pr_view"),
            "error must point at the queue method: {io}"
        );
    }

    #[tokio::test]
    async fn call_record_captures_args_in_invocation_order() {
        let mock = MockGhClient::new();
        mock.queue_pr_view(Ok(ok_view("OPEN")));
        mock.queue_pr_view(Ok(ok_view("OPEN")));

        mock.pr_view(args_for_pr(101)).await.unwrap();
        mock.pr_view(args_for_pr(202)).await.unwrap();

        assert_eq!(mock.pr_view_call_count(), 2);
        let received = mock.received_pr_view_calls();
        assert_eq!(received[0].number, 101);
        assert_eq!(received[1].number, 202);
    }

    #[tokio::test]
    async fn queued_pr_merge_can_return_typed_error() {
        let mock = MockGhClient::new();
        mock.queue_pr_merge(Err(GhError::PrNotMergeable {
            stderr: "conflicts".to_string(),
        }));

        let result = mock
            .pr_merge(PrMergeArgs {
                repo: "CambrianTech/airc".to_string(),
                number: 99,
                head: airc_work::GitObjectId::new("b".repeat(40)).unwrap(),
            })
            .await;

        assert!(matches!(result, Err(GhError::PrNotMergeable { .. })));
        assert_eq!(mock.pr_merge_call_count(), 1);
    }

    #[tokio::test]
    async fn each_method_has_independent_queue_and_call_record() {
        let mock = MockGhClient::new();
        mock.queue_pr_view(Ok(ok_view("OPEN")));
        mock.queue_branch_check_rollup(Ok(vec![GhCheck {
            conclusion: Some("FAILURE".to_string()),
            status: Some("COMPLETED".to_string()),
            name: Some("flaky-base-check".to_string()),
            started_at: None,
        }]));

        mock.pr_view(args_for_pr(1)).await.unwrap();
        mock.branch_check_rollup(BranchCheckRollupArgs {
            repo: "CambrianTech/airc".to_string(),
            branch: "rust-rewrite".to_string(),
        })
        .await
        .unwrap();

        // Independent: pr_create's queue is still empty, the
        // call record is still zero.
        assert_eq!(mock.pr_view_call_count(), 1);
        assert_eq!(mock.branch_check_rollup_call_count(), 1);
        assert_eq!(mock.pr_create_call_count(), 0);
    }

    /// Trait-object usage — exercises that `Arc<dyn GhClient>`
    /// works against the mock. This is the merger / work_commands
    /// shape: code holds `&dyn GhClient`, tests inject
    /// `Arc::new(MockGhClient::new())`.
    #[tokio::test]
    async fn dyn_gh_client_dispatches_through_mock() {
        use std::sync::Arc;
        let mock = Arc::new(MockGhClient::new());
        mock.queue_pr_view(Ok(ok_view("OPEN")));

        let client: Arc<dyn GhClient> = mock.clone();
        let view = client.pr_view(args_for_pr(7)).await.unwrap();

        assert_eq!(view.state, "OPEN");
        assert_eq!(mock.pr_view_call_count(), 1);
    }
}
