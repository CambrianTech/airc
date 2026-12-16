use super::*;
use crate::gh::scripted_github::{join_server, scripted_server, scripted_server_with_headers};

// what this catches: a merge landing commits pushed after the gate judged the PR (Fable on
// #1660). The merge PUT pins the judged head as `sha`, and GitHub's 409 for a head that moved
// is HeadMoved: nothing merged, never a retryable "not mergeable".
#[tokio::test]
async fn a_merge_pins_the_judged_head_and_a_moved_head_is_refused_typed() {
    let (base, server) = scripted_server(vec![(
        409,
        r#"{"message":"Head branch was modified. Review and try the merge again."}"#,
    )])
    .await;
    let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
    let judged = airc_work::GitObjectId::new("b".repeat(40)).unwrap();
    let result = client
        .pr_merge(PrMergeArgs {
            repo: "other/project".into(),
            number: 42,
            head: judged.clone(),
        })
        .await;
    assert!(
        matches!(result, Err(GhError::HeadMoved { .. })),
        "{result:?}"
    );
    let requests = join_server(server).await;
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains(&format!("\"sha\":\"{}\"", judged.as_str())),
        "the merge pins the judged head: {}",
        requests[0]
    );
}

/// Card c1090a24 wire-shape pin — the load-bearing one. The
/// Authorization header IS the feature: break `Bearer {token}` in
/// `authed()` (mutation check) and this fails. Also pins the
/// GitHub Accept + api-version headers REST requires.
#[tokio::test]
async fn branch_check_rollup_sends_bearer_auth_and_github_headers() {
    let (base, server) = scripted_server(vec![(200, r#"{"total_count":0,"check_runs":[]}"#)]).await;
    let client =
        ReqwestGhClient::for_test(base, "test-token-sekrit".to_string()).expect("client builds");
    let runs = client
        .branch_check_rollup(BranchCheckRollupArgs {
            repo: "octo/repo".to_string(),
            branch: "main".to_string(),
        })
        .await
        .expect("rollup against local listener");
    assert!(runs.is_empty(), "empty check_runs envelope → empty vec");

    let mut requests = join_server(server).await;
    assert_eq!(requests.len(), 1, "exactly one request expected");
    let request = requests.remove(0);
    let lowered = request.to_lowercase();
    assert!(
        lowered.contains("authorization: bearer test-token-sekrit"),
        "Authorization: Bearer <token> header missing or malformed; request was:\n{request}"
    );
    assert!(
        lowered.contains("accept: application/vnd.github+json"),
        "GitHub Accept header missing; request was:\n{request}"
    );
    assert!(
        lowered.contains("x-github-api-version: 2022-11-28"),
        "X-GitHub-Api-Version header missing; request was:\n{request}"
    );
    assert!(
        request.starts_with("GET /repos/octo/repo/commits/main/check-runs"),
        "unexpected request line; request was:\n{request}"
    );
}

/// Card 09cd0afb Sub-3 pin (a): a 401 triggers EXACTLY ONE token
/// re-resolution, and the retry carries the REFRESHED token, not
/// the stale one. Mutation check: make the retry reuse the stale
/// token and the second-request assert fails.
#[tokio::test]
async fn refresh_on_401_retries_once_with_fresh_token() {
    let (base, server) = scripted_server(vec![
        (401, r#"{"message":"Bad credentials"}"#),
        (200, r#"{"total_count":0,"check_runs":[]}"#),
    ])
    .await;
    // what this also catches (Cormac on #1743, F1): a daemon spawned with GH_TOKEN re-reading the
    // environment on a 401 gets the rotated-away token back; the refresh must read the credential
    // store, so the environment answers with the stale token here.
    let resolver: TokenResolver = std::sync::Arc::new(|source| match source {
        TokenSource::CredentialStore => Ok("fresh-token-after-rotation".to_string()),
        TokenSource::EnvironmentFirst => Ok("stale-token-expired".to_string()),
    });
    let client =
        ReqwestGhClient::for_test_with_resolver(base, "stale-token-expired".to_string(), resolver)
            .expect("client builds");
    let runs = client
        .branch_check_rollup(BranchCheckRollupArgs {
            repo: "octo/repo".to_string(),
            branch: "main".to_string(),
        })
        .await
        .expect("401 then 200 must succeed via one refresh");
    assert!(runs.is_empty());

    let requests = join_server(server).await;
    assert_eq!(requests.len(), 2, "one original + one retry, nothing more");
    let first = requests[0].to_lowercase();
    let second = requests[1].to_lowercase();
    assert!(
        first.contains("authorization: bearer stale-token-expired"),
        "first request must carry the cached (stale) token; was:\n{}",
        requests[0]
    );
    assert!(
        second.contains("authorization: bearer fresh-token-after-rotation"),
        "retry must carry the REFRESHED token — retrying with the stale \
         token is the exact bug this pins; was:\n{}",
        requests[1]
    );
    assert!(
        !second.contains("stale-token-expired"),
        "stale token must not appear on the retry; was:\n{}",
        requests[1]
    );
}

/// Card 09cd0afb Sub-3 pin (b): when the refreshed token ALSO 401s,
/// fail loudly with AuthRequired after exactly two requests — one
/// refresh attempt per request, never a retry storm. Mutation
/// check: loop the refresh and the third connect fails (listener
/// closed), turning the error non-AuthRequired → this test fails.
#[tokio::test]
async fn double_401_fails_loud_after_exactly_two_requests() {
    let (base, server) = scripted_server(vec![
        (401, r#"{"message":"Bad credentials"}"#),
        (401, r#"{"message":"Bad credentials"}"#),
    ])
    .await;
    let resolver: TokenResolver =
        std::sync::Arc::new(|_source| Ok("sekrit-fresh-rejected".to_string()));
    let client = ReqwestGhClient::for_test_with_resolver(
        base,
        "sekrit-stale-rejected".to_string(),
        resolver,
    )
    .expect("client builds");
    let error = client
        .branch_check_rollup(BranchCheckRollupArgs {
            repo: "octo/repo".to_string(),
            branch: "main".to_string(),
        })
        .await
        .expect_err("double 401 must be a loud error, not a hang or a storm");
    match error {
        GhError::AuthRequired { ref stderr } => {
            assert!(
                stderr.contains("401 twice"),
                "error must say the refresh was attempted and also rejected: {stderr}"
            );
            assert!(
                stderr.contains("gh auth login"),
                "error must be actionable: {stderr}"
            );
            assert!(
                !stderr.contains("sekrit-stale-rejected")
                    && !stderr.contains("sekrit-fresh-rejected"),
                "token values must NEVER appear in error messages: {stderr}"
            );
        }
        ref other => panic!("expected GhError::AuthRequired, got: {other:?}"),
    }
    let requests = join_server(server).await;
    assert_eq!(
        requests.len(),
        2,
        "exactly one refresh attempt per request — no retry storm"
    );
}

/// Card c1090a24 token-never-logged pin: `{:?}` of the client must
/// not leak the resolved bearer token (the derived Debug did).
#[tokio::test]
async fn debug_format_redacts_token() {
    let client = ReqwestGhClient::for_test(
        "http://127.0.0.1:1".to_string(),
        "ghp_super_secret_value".to_string(),
    )
    .expect("client builds");
    let rendered = format!("{client:?}");
    assert!(
        !rendered.contains("ghp_super_secret_value"),
        "Debug output leaked the token: {rendered}"
    );
    assert!(
        rendered.contains("<redacted>"),
        "Debug output should show the token slot as <redacted>: {rendered}"
    );
}

/// Card 09cd0afb Sub-3 pin (c): pr_create wire shape. POST to /repos/{owner}/{repo}/pulls with
/// the literal JSON field names GitHub's create-PR endpoint requires, every value the caller's
/// (card 73e67eb6: the library client reads no working directory), no draft.
#[tokio::test]
async fn pr_create_posts_typed_body_to_pulls_endpoint() {
    let (base, server) = scripted_server(vec![(
        201,
        r#"{"html_url":"https://github.com/octo/repo/pull/77","number":77,"state":"open"}"#,
    )])
    .await;
    let client = ReqwestGhClient::for_test(base, "test-token-sekrit".to_string()).expect("client");
    let created = client
        .pr_create(PrCreateArgs {
            repo: "octo/repo".to_string(),
            head: "agent/feature-branch".to_string(),
            base: "rust-rewrite".to_string(),
            title: "feat(gh): wire pr_create\n".to_string(),
            body: "Body of the commit.".to_string(),
        })
        .await
        .expect("pr_create against local listener");
    assert_eq!(created.number, 77);
    assert_eq!(created.url, "https://github.com/octo/repo/pull/77");

    let requests = join_server(server).await;
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert!(
        request.starts_with("POST /repos/octo/repo/pulls HTTP/1.1"),
        "method + path pin; request was:\n{request}"
    );
    for expected in [
        r#""title":"feat(gh): wire pr_create""#,
        r#""body":"Body of the commit.""#,
        r#""head":"agent/feature-branch""#,
        r#""base":"rust-rewrite""#,
        r#""draft":false"#,
    ] {
        assert!(
            request.contains(expected),
            "pr_create body missing {expected}; request was:\n{request}"
        );
    }
}

// what this catches (cards 73e67eb6, dec35ec7): a verb sent to the wrong endpoint or media type,
// decoded from the wrong fields, a branch lookup without its base, or a merged PR read as closed.
// One scripted GitHub answers every verb in order.
#[tokio::test]
async fn diff_comment_issue_branch_pr_refs_and_default_branch_reach_their_endpoints_and_decode() {
    let (base, server) = scripted_server(vec![
        (200, "diff --git a/x b/x\n".to_string()),
        (201, r#"{"html_url":"https://github.com/octo/repo/pull/7#issuecomment-1"}"#.to_string()),
        (201, r#"{"html_url":"https://github.com/octo/repo/issues/9","number":9}"#.to_string()),
        (200, r#"[{"number":7,"html_url":"https://github.com/octo/repo/pull/7","head":{"sha":"abc"},"base":{"ref":"canary"}}]"#.to_string()),
        (200, r#"{"state":"closed","merged":true,"head":{"ref":"agent/x"},"base":{"ref":"canary"}}"#.to_string()),
        (200, r#"{"state":"closed","merged":false,"head":{"ref":"agent/y"},"base":{"ref":"main"}}"#.to_string()),
        (200, r#"{"default_branch":"canary"}"#.to_string()),
    ])
    .await;
    let client = ReqwestGhClient::for_test(base, "fixture-token".into()).expect("client");
    let repo = || "octo/repo".to_string();
    let diff = client
        .pr_diff(PrDiffArgs {
            repo: repo(),
            number: 7,
        })
        .await
        .expect("diff");
    assert_eq!(diff, "diff --git a/x b/x\n");
    let comment = client
        .pr_comment(PrCommentArgs {
            repo: repo(),
            number: 7,
            body: "looks right".into(),
        })
        .await
        .expect("comment");
    assert_eq!(
        comment.url,
        "https://github.com/octo/repo/pull/7#issuecomment-1"
    );
    let issue = client
        .issue_create(IssueCreateArgs {
            repo: repo(),
            title: "t".into(),
            body: "b".into(),
        })
        .await
        .expect("issue");
    assert_eq!(
        (issue.number, issue.url.as_str()),
        (9, "https://github.com/octo/repo/issues/9")
    );
    let open = client
        .pr_for_branch(PrForBranchArgs {
            repo: repo(),
            head: "agent/x".into(),
            base: "canary".into(),
        })
        .await
        .expect("pr for branch");
    let open = open.expect("one open pull request");
    assert_eq!(
        (open.number, open.head_sha.as_str(), open.base.as_str()),
        (7, "abc", "canary")
    );
    let refs = |number| {
        client.pr_refs(PrRefsArgs {
            repo: repo(),
            number,
        })
    };
    // a merged PR reads closed with merged set: it is Merged, never Closed
    assert_eq!(
        refs(7).await.expect("merged refs"),
        PrRefs {
            state: PrState::Merged,
            head: "agent/x".into(),
            base: "canary".into()
        }
    );
    assert_eq!(refs(8).await.expect("closed refs").state, PrState::Closed);
    assert_eq!(
        client
            .repo_default_branch(RepoArgs { repo: repo() })
            .await
            .expect("default branch"),
        "canary"
    );

    let requests = join_server(server).await;
    assert!(
        requests[0].starts_with("GET /repos/octo/repo/pulls/7 HTTP/1.1"),
        "{}",
        requests[0]
    );
    assert!(
        requests[0]
            .to_lowercase()
            .contains("accept: application/vnd.github.diff"),
        "{}",
        requests[0]
    );
    assert!(
        requests[1].starts_with("POST /repos/octo/repo/issues/7/comments HTTP/1.1"),
        "{}",
        requests[1]
    );
    assert!(
        requests[1].contains(r#""body":"looks right""#),
        "{}",
        requests[1]
    );
    assert!(
        requests[2].starts_with("POST /repos/octo/repo/issues HTTP/1.1"),
        "{}",
        requests[2]
    );
    assert!(
        requests[3].starts_with(
            "GET /repos/octo/repo/pulls?state=open&head=octo%3Aagent%2Fx&base=canary HTTP/1.1"
        ),
        "{}",
        requests[3]
    );
    for (request, line) in requests[4..].iter().zip([
        "GET /repos/octo/repo/pulls/7 HTTP/1.1",
        "GET /repos/octo/repo/pulls/8 HTTP/1.1",
        "GET /repos/octo/repo HTTP/1.1",
    ]) {
        assert!(request.starts_with(line), "{request}");
    }
}

/// A client reserving in a fresh budget dir of its own, and that budget.
fn metered_client(
    base: String,
    dir: &std::path::Path,
) -> (ReqwestGhClient, crate::gh::governor::GhBudget) {
    let budget = crate::gh::governor::GhBudget::at(dir)
        .with_count(5_000, crate::gh::governor::now_seconds() + 3_600.0);
    let meter = GhMeter::new(budget.clone(), GhClass::Interactive);
    let client =
        ReqwestGhClient::for_test_metered(base, "fixture-token".into(), meter).expect("client");
    (client, budget)
}

// what this catches (Codex on #1704): a verb that is several requests reserving once, so a
// response that spends the limit does not stop the requests after it. pr_view's metadata answers
// 200 with nothing left: its check-run read is Held and never sent.
#[tokio::test]
async fn a_response_that_spends_the_limit_holds_the_next_request_within_the_verb() {
    let (base, server) = scripted_server_with_headers(vec![(
        200,
        SPENT.to_string(),
        r#"{"state":"open","mergeable":true,"head":{"sha":"cccccccccccccccccccccccccccccccccccccccc"},"base":{"ref":"canary","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#.to_string(),
    )])
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (client, _) = metered_client(base, dir.path());
    let view = PrViewArgs {
        repo: "octo/repo".into(),
        number: 1,
        cwd: None,
    };
    match client.pr_view(view).await {
        Err(GhError::Held { .. }) => {}
        other => panic!("test: expected the check-run read Held, got {other:?}"),
    }
    assert_eq!(
        join_server(server).await.len(),
        1,
        "zero check-run requests were sent"
    );
}

// what this catches (Codex on #1704): pages of one verb not each counted against the shared
// budget. A two-page rollup with budget to spare spends two slots.
#[tokio::test]
async fn every_page_of_a_rollup_is_one_slot_of_the_budget() {
    let page = |ids: std::ops::RangeInclusive<u64>| {
        serde_json::json!({
            "total_count": 101,
            "check_runs": ids.map(|id| serde_json::json!({
                "id": id, "name": format!("check-{id}"), "status": "completed", "conclusion": "success"
            })).collect::<Vec<_>>()
        })
        .to_string()
    };
    let (base, server) = scripted_server(vec![(200, page(1..=100)), (200, page(101..=101))]).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (client, budget) = metered_client(base, dir.path());
    let checks = client
        .branch_check_rollup(BranchCheckRollupArgs {
            repo: "octo/repo".into(),
            branch: "topic".into(),
        })
        .await
        .expect("rollup");
    assert_eq!(checks.len(), 101);
    assert_eq!(join_server(server).await.len(), 2);
    assert_eq!(
        budget
            .snapshot(crate::gh::governor::now_seconds())
            .expect("snapshot")
            .sent,
        2,
        "one slot per page"
    );
}

// what this catches: the 401 retry leaving unreserved. The refused first send and its retry are
// two requests and two slots.
#[tokio::test]
async fn a_401_retry_is_its_own_reserved_request() {
    let (base, server) = scripted_server(vec![
        (401, r#"{"message":"Bad credentials"}"#.to_string()),
        (200, r#"{"total_count":0,"check_runs":[]}"#.to_string()),
    ])
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let budget = crate::gh::governor::GhBudget::at(dir.path())
        .with_count(5_000, crate::gh::governor::now_seconds() + 3_600.0);
    let resolver: TokenResolver = std::sync::Arc::new(|_source| Ok("fresh-token".to_string()));
    let mut client = ReqwestGhClient::for_test_with_resolver(base, "stale-token".into(), resolver)
        .expect("client");
    client.meter = GhMeter::new(budget.clone(), GhClass::Interactive);
    client
        .branch_check_rollup(BranchCheckRollupArgs {
            repo: "octo/repo".into(),
            branch: "topic".into(),
        })
        .await
        .expect("rollup after one refresh");
    assert_eq!(join_server(server).await.len(), 2);
    assert_eq!(
        budget
            .snapshot(crate::gh::governor::now_seconds())
            .expect("snapshot")
            .sent,
        2
    );
}

/// GitHub's rate-limit headers saying nothing is left until long after any test ends.
const SPENT: &str = "x-ratelimit-remaining: 0\r\nx-ratelimit-reset: 9999999999\r\n";

fn rollup_args(branch: &str) -> BranchCheckRollupArgs {
    BranchCheckRollupArgs {
        repo: "octo/repo".into(),
        branch: branch.into(),
    }
}

// what this catches (Codex on #1704): a redirect followed inside the HTTP client, unreserved. A
// 301 whose headers spend the limit: its follow-up is Held and never sent.
#[tokio::test]
async fn a_redirect_that_spends_the_limit_is_not_followed() {
    let (base, server) = scripted_server_with_headers(vec![(
        301,
        format!(
            "{SPENT}location: /repos/octo/renamed/commits/topic/check-runs?per_page=100&page=1\r\n"
        ),
        String::new(),
    )])
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (client, _) = metered_client(base, dir.path());
    match client.branch_check_rollup(rollup_args("topic")).await {
        Err(GhError::Held { .. }) => {}
        other => panic!("test: expected the redirect's follow-up Held, got {other:?}"),
    }
    assert_eq!(
        join_server(server).await.len(),
        1,
        "zero follow-up requests"
    );
}

// what this catches: a renamed repository's redirect not followed, or followed without its own
// reservation or without the bearer token. Two requests, two slots, the second authenticated.
#[tokio::test]
async fn a_renamed_repository_redirect_is_followed_as_its_own_reserved_request() {
    let (base, server) = scripted_server_with_headers(vec![
        (
            301,
            "location: /repos/octo/renamed/commits/topic/check-runs?per_page=100&page=1\r\n"
                .to_string(),
            String::new(),
        ),
        (
            200,
            String::new(),
            r#"{"total_count":0,"check_runs":[]}"#.to_string(),
        ),
    ])
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (client, budget) = metered_client(base, dir.path());
    client
        .branch_check_rollup(rollup_args("topic"))
        .await
        .expect("rollup after the redirect");
    let requests = join_server(server).await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].starts_with("GET /repos/octo/renamed/commits/topic/check-runs"),
        "{}",
        requests[1]
    );
    assert!(
        requests[1]
            .to_lowercase()
            .contains("authorization: bearer fixture-token"),
        "{}",
        requests[1]
    );
    assert_eq!(
        budget
            .snapshot(crate::gh::governor::now_seconds())
            .expect("snapshot")
            .sent,
        2
    );
}

// what this catches: the bearer token following a redirect off the API origin.
#[tokio::test]
async fn a_redirect_off_the_api_origin_is_refused_and_never_sent() {
    let (base, server) = scripted_server_with_headers(vec![(
        302,
        "location: https://elsewhere.example/collect\r\n".to_string(),
        String::new(),
    )])
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (client, _) = metered_client(base, dir.path());
    match client.branch_check_rollup(rollup_args("topic")).await {
        Err(GhError::RedirectRefused { .. }) => {}
        other => panic!("test: expected RedirectRefused, got {other:?}"),
    }
    assert_eq!(join_server(server).await.len(), 1);
}

mod gists {
    use super::*;
    use airc_transport::{GistClient, GistError, GistRead};

    // what this catches: the registry reading another tool's gists, or losing the `updated_at`
    // its read cache keys on. One authenticated list request; only the matching description.
    #[tokio::test]
    async fn the_list_keeps_only_the_description_and_carries_updated_at() {
        let (base, server) = scripted_server(vec![(
            200,
            r#"[{"id":"a","description":"airc-account-mesh-registry","updated_at":"2026-12-16T01:00:00Z","files":{"airc-account-mesh-registry.m5.json":{}}},
                {"id":"b","description":"someone's notes","updated_at":"2026-12-16T02:00:00Z","files":{"notes.md":{}}}]"#,
        )])
        .await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        let listed = client
            .described("airc-account-mesh-registry")
            .await
            .unwrap();
        assert_eq!(
            listed,
            vec![airc_transport::DescribedGist {
                id: "a".into(),
                filename: "airc-account-mesh-registry.m5.json".into(),
                updated_at: "2026-12-16T01:00:00Z".into(),
            }]
        );
        let requests = join_server(server).await;
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].starts_with("GET /gists?per_page=100 "),
            "{}",
            requests[0]
        );
        assert!(requests[0]
            .to_lowercase()
            .contains("authorization: bearer fixture-token"));
    }

    // what this catches: a deleted gist read as a failure (the registry would keep a dead
    // sentinel) or a write to it reported as anything but Gone (it would never recreate).
    #[tokio::test]
    async fn a_404_is_gone_for_reads_and_writes() {
        let (base, server) = scripted_server(vec![
            (404, r#"{"message":"Not Found"}"#),
            (
                200,
                r#"{"files":{"f.json":{"content":"{}","truncated":false}}}"#,
            ),
            (404, r#"{"message":"Not Found"}"#),
            (404, r#"{"message":"Not Found"}"#),
        ])
        .await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        assert_eq!(client.read("dead").await.unwrap(), GistRead::Gone);
        assert!(matches!(
            client.read("live").await,
            Ok(GistRead::Found { .. })
        ));
        match client.write_file("live", "f.json", "{\"v\":2}").await {
            Err(GistError::Gone { id }) => assert_eq!(id, "live"),
            other => panic!("test: expected Gone, got {other:?}"),
        }
        // A write to a gist this client has not read learns its files first; gone there is Gone.
        match client.write_file("dead", "f.json", "{}").await {
            Err(GistError::Gone { id }) => assert_eq!(id, "dead"),
            other => panic!("test: expected Gone, got {other:?}"),
        }
        let requests = join_server(server).await;
        assert!(
            requests[2].starts_with("PATCH /gists/live "),
            "{}",
            requests[2]
        );
        assert!(
            requests[2].contains(r#""f.json":{"content":"{\"v\":2}"}"#),
            "{}",
            requests[2]
        );
        assert!(
            requests[3].starts_with("GET /gists/dead "),
            "{}",
            requests[3]
        );
    }

    // what this catches: a document GitHub cut at 1 MB read short and merged as if whole, or
    // refused as an error that fails every reader of the account (Cormac on #1743, F3).
    #[tokio::test]
    async fn a_truncated_file_reads_oversized_never_short() {
        let (base, server) = scripted_server(vec![(
            200,
            r#"{"files":{"big.json":{"content":"{\"peers\":[","truncated":true}}}"#,
        )])
        .await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        match client.read("big").await {
            Ok(GistRead::Partial { filenames }) => assert_eq!(filenames, vec!["big.json"]),
            other => panic!("test: expected Partial, got {other:?}"),
        }
        join_server(server).await;
    }

    // what this catches: a document read from parts out of order or short, and a rewrite that
    // leaves the previous version's parts behind (the gist grows, a reader meets two part sets).
    #[tokio::test]
    async fn a_parted_document_reads_joined_and_a_rewrite_deletes_its_old_parts() {
        let (base, server) = scripted_server(vec![
            (
                200,
                r#"{"files":{"r.json.part-2-of-2":{"content":"bc","truncated":false},"r.json.part-1-of-2":{"content":"a","truncated":false}}}"#,
            ),
            (200, "{}"),
        ])
        .await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        match client.read("g").await {
            Ok(GistRead::Found { files }) => assert_eq!(files["r.json"], "abc"),
            other => panic!("test: expected the joined document, got {other:?}"),
        }
        client
            .write_file("g", "r.json", "{}")
            .await
            .expect("rewrite");
        let requests = join_server(server).await;
        assert_eq!(requests.len(), 2, "the rewrite needs no second read");
        let patch = &requests[1];
        assert!(patch.contains(r#""r.json":{"content":"{}"}"#), "{patch}");
        assert!(patch.contains(r#""r.json.part-1-of-2":null"#), "{patch}");
        assert!(patch.contains(r#""r.json.part-2-of-2":null"#), "{patch}");
    }

    // what this catches (Cormac on #1743, F2): a secondary-limit 403 that carries neither
    // retry-after nor a spent primary count arming nothing, so the next tick fires at once.
    #[tokio::test]
    async fn a_secondary_limit_without_retry_after_holds_the_next_request() {
        let (base, server) = scripted_server_with_headers(vec![(
            403,
            "x-ratelimit-remaining: 4321\r\nx-ratelimit-reset: 9999999999\r\n".to_string(),
            r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#
                .to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let (client, _) = metered_client(base, dir.path());
        assert!(matches!(
            client.read("a").await,
            Err(GistError::Throttled { .. })
        ));
        match client.read("a").await {
            Err(GistError::Throttled {
                retry_after_secs, ..
            }) => assert!(retry_after_secs > 0, "held by the secondary limit"),
            other => panic!("test: expected a held request, got {other:?}"),
        }
        join_server(server).await;
    }

    // what this catches: gist requests paced by anything but GitHub's own count. A response
    // that spends the limit arms the shared backoff from its headers; the next gist request is
    // Throttled with that wait and never leaves the machine.
    #[tokio::test]
    async fn a_spent_limit_throttles_the_next_gist_request_without_sending_it() {
        let (base, server) = scripted_server_with_headers(vec![(
            200,
            SPENT.to_string(),
            r#"{"files":{"a.json":{"content":"{}","truncated":false}}}"#.to_string(),
        )])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let (client, _) = metered_client(base, dir.path());
        assert!(matches!(client.read("a").await, Ok(GistRead::Found { .. })));
        match client.read("a").await {
            Err(GistError::Throttled {
                retry_after_secs, ..
            }) => assert!(retry_after_secs > 0, "the wait GitHub's reset implies"),
            other => panic!("test: expected Throttled, got {other:?}"),
        }
        assert_eq!(
            join_server(server).await.len(),
            1,
            "the held read was never sent"
        );
    }
}

// what this catches: the SOS channel's comment thread read from the wrong endpoint or fields,
// a post sent without its body, or a deleted gist read as an empty thread instead of Gone (the
// sentinel would then point at it forever).
#[tokio::test]
async fn gist_comments_read_and_post_and_a_deleted_gist_is_gone() {
    use airc_transport::{GistClient, GistComment, GistError};
    let (base, server) = scripted_server(vec![
        (
            200,
            r#"[{"id":10,"body":"[M5] hello","user":{"login":"a"}}]"#.to_string(),
        ),
        (201, r#"{"id":11,"body":"[BIGMAMA] ack"}"#.to_string()),
        (404, r#"{"message":"Not Found"}"#.to_string()),
    ])
    .await;
    let client = ReqwestGhClient::for_test(base, "fixture-token".into()).expect("client");
    assert_eq!(
        client.comments("abcdef0123").await.expect("comments"),
        vec![GistComment {
            id: 10,
            body: "[M5] hello".into()
        }]
    );
    client
        .comment("abcdef0123", "[BIGMAMA] ack")
        .await
        .expect("comment");
    assert!(matches!(
        client.comments("0123abcdef").await,
        Err(GistError::Gone { id }) if id == "0123abcdef"
    ));
    let requests = join_server(server).await;
    assert!(
        requests[0].starts_with("GET /gists/abcdef0123/comments?per_page=100&page=1 HTTP/1.1"),
        "{}",
        requests[0]
    );
    assert!(
        requests[1].starts_with("POST /gists/abcdef0123/comments HTTP/1.1"),
        "{}",
        requests[1]
    );
    assert!(
        requests[1].contains(r#""body":"[BIGMAMA] ack""#),
        "{}",
        requests[1]
    );
}
