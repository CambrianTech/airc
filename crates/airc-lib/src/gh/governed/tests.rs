use super::*;
use crate::gh::client::mock::MockGhClient;

fn view_args() -> PrViewArgs {
    PrViewArgs {
        repo: "CambrianTech/airc".into(),
        number: 1704,
        cwd: None,
    }
}

fn open_view() -> PrView {
    PrView {
        state: "OPEN".into(),
        mergeable: "MERGEABLE".into(),
        status_check_rollup: Some(Vec::new()),
        merged_at: None,
        base_ref_name: None,
        base_ref_oid: None,
        head_ref_oid: None,
        base_default_branch: None,
    }
}

// what this catches (card 73e67eb6): a call reaching GitHub while the account's budget says wait
// (the merger's PR polling did, through an ungoverned client). Held, typed, and the inner client is
// never called.
#[tokio::test]
async fn a_call_while_github_says_wait_is_held_and_never_sent() {
    let dir = tempfile::tempdir().unwrap();
    let until = now_seconds() + 3600.0;
    std::fs::write(dir.path().join("backoff-until"), format!("{until}")).unwrap();
    let governed = Governed::new(
        MockGhClient::new(),
        GhBudget::at(dir.path()),
        GhClass::Interactive,
    );
    match governed.pr_view(view_args()).await {
        Err(GhError::Held {
            retry_after_secs, ..
        }) => assert!(
            retry_after_secs > 3500,
            "held until GitHub's reset: {retry_after_secs}"
        ),
        other => panic!("test: expected Held, got {other:?}"),
    }
    assert_eq!(
        governed.inner.pr_view_call_count(),
        0,
        "a held call is never sent"
    );
}

// what this catches: a governed call with budget to spare refused, or answered without the inner
// client; and the call not counted against the shared budget.
#[tokio::test]
async fn a_call_with_budget_to_spare_reaches_the_client_and_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let budget = GhBudget::at(dir.path());
    let inner = MockGhClient::new();
    inner.queue_pr_view(Ok(open_view()));
    let governed = Governed::new(inner, budget.clone(), GhClass::Interactive);
    assert_eq!(governed.pr_view(view_args()).await.unwrap().state, "OPEN");
    assert_eq!(governed.inner.pr_view_call_count(), 1);
    assert_eq!(
        budget.snapshot(now_seconds()).unwrap().0,
        1,
        "the call spent one slot of the shared budget"
    );
}
