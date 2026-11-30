//! Which GitHub client the CLI's production paths (the merger tick, `work merge`) run on, always
//! governed (card 73e67eb6). The REST client lives in airc-lib
//! ([`airc_lib::gh::reqwest_client`]); the gh-CLI subprocess client is
//! [`crate::gh_client::ShellGhClient`]. Whichever is chosen, every call reserves its slot in the
//! account's shared budget first: the merger once polled GitHub through an ungoverned client and
//! spent the account's limit for every peer.

use airc_lib::gh::client::{GhClient, GhError};
use airc_lib::gh::governed::Governed;
use airc_lib::gh::governor::{GhBudget, GhClass};
use airc_lib::gh::reqwest_client::governed_production_client;

/// Which `GhClient` implementation the production paths use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhBackend {
    /// Direct REST via reqwest (the default: no per-call gh spawn).
    Reqwest,
    /// gh-CLI subprocess path (explicit operator choice).
    Shell,
}

/// Why no production client was built.
#[derive(Debug, thiserror::Error)]
pub enum ProductionClientError {
    #[error("unknown AIRC_GH_BACKEND value {0:?} (expected \"reqwest\" or \"shell\")")]
    UnknownBackend(String),
    #[error("the reqwest GitHub client could not be built: {0}")]
    Client(#[from] GhError),
}

/// Parse the `AIRC_GH_BACKEND` value. Pure so it's testable without env mutation. Absent or empty
/// is the default (Reqwest); an unknown value is refused, never guessed.
pub fn parse_backend(value: Option<&str>) -> Result<GhBackend, ProductionClientError> {
    match value.map(str::trim) {
        None | Some("") | Some("reqwest") => Ok(GhBackend::Reqwest),
        Some("shell") => Ok(GhBackend::Shell),
        Some(other) => Err(ProductionClientError::UnknownBackend(other.to_string())),
    }
}

/// The governed `GhClient` the production paths use, its calls reserved as `class`. A client that
/// cannot be built is an error the caller reports; it never falls back to the other backend.
pub fn production_gh_client(class: GhClass) -> Result<Box<dyn GhClient>, ProductionClientError> {
    match parse_backend(std::env::var("AIRC_GH_BACKEND").ok().as_deref())? {
        GhBackend::Shell => Ok(Box::new(Governed::new(
            crate::gh_client::ShellGhClient::new(),
            GhBudget::account_default(),
            class,
        ))),
        GhBackend::Reqwest => Ok(Box::new(governed_production_client(class)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_lib::gh::reqwest_client::ReqwestGhClient;
    use airc_lib::gh::scripted_github::{join_server, scripted_server};

    // What this catches (045083e8): the production REST path must carry
    // the live base into the same gate used by manual and recurring merges.
    // PR checks use head.sha; inherited failures use base.sha in that repo,
    // never the linked card's stale branch or AIRC's integration branch.
    #[tokio::test]
    async fn merge_gate_queries_live_pr_base_sha_in_the_pr_repository() {
        let (base, server) = scripted_server(vec![
            (200, r#"{"state":"open","mergeable":true,"head":{"sha":"cccccccccccccccccccccccccccccccccccccccc"},"base":{"ref":"release/topic","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#),
            (200, r#"{"total_count":1,"check_runs":[{"id":1,"name":"cargo test","status":"completed","conclusion":"failure"}]}"#),
            (200, r#"{"total_count":1,"check_runs":[{"id":2,"name":"cargo test","status":"completed","conclusion":"failure"}]}"#),
        ]).await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        let pr = airc_work::model::PullRequestRef {
            repo: airc_work::ids::RepoId::new("other/project").unwrap(),
            number: 42,
            head: airc_work::model::BranchName::new("topic").unwrap(),
            base: airc_work::model::BranchName::new("outdated").unwrap(),
        };
        let result = crate::merger::check_pr_gate(
            &client,
            &pr,
            &mut crate::merger::BaselineCache::default(),
            crate::merger::GatePolicy {
                pending_timeout_ms: 0,
                now_ms: 0,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(result, crate::merger::GateResult::Green),
            "{result:?}"
        );
        let requests = join_server(server).await;
        assert_eq!(requests.len(), 3);
        for (request, path) in requests.iter().zip([
            "/repos/other/project/pulls/42",
            "/repos/other/project/commits/cccccccccccccccccccccccccccccccccccccccc/check-runs?per_page=100&page=1",
            "/repos/other/project/commits/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/check-runs?per_page=100&page=1",
        ]) {
            assert!(request.starts_with(&format!("GET {path} HTTP/1.1")), "{request}");
        }
    }

    const GATE_PR_RESPONSE: &str = r#"{"state":"open","mergeable":true,"head":{"sha":"cccccccccccccccccccccccccccccccccccccccc"},"base":{"ref":"canary","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#;

    fn check_page(total: usize, ids: std::ops::RangeInclusive<u64>, failed: Option<u64>) -> String {
        serde_json::json!({
            "total_count": total,
            "check_runs": ids.map(|id| serde_json::json!({
                "id": id, "name": format!("check-{id}"), "status": "completed",
                "conclusion": if Some(id) == failed { "failure" } else { "success" }
            })).collect::<Vec<_>>()
        })
        .to_string()
    }

    async fn gate_from_http(
        responses: Vec<(u16, String)>,
    ) -> (Result<crate::merger::GateResult, GhError>, Vec<String>) {
        let (base, server) = scripted_server(responses).await;
        let client = ReqwestGhClient::for_test(base, "fixture-token".into()).unwrap();
        let pr = airc_work::model::PullRequestRef {
            repo: airc_work::ids::RepoId::new("other/project").unwrap(),
            number: 42,
            head: airc_work::model::BranchName::new("topic").unwrap(),
            base: airc_work::model::BranchName::new("stale-target").unwrap(),
        };
        let result = crate::merger::check_pr_gate(
            &client,
            &pr,
            &mut crate::merger::BaselineCache::default(),
            crate::merger::GatePolicy {
                pending_timeout_ms: 0,
                now_ms: 0,
            },
        )
        .await;
        (result, join_server(server).await)
    }

    // What this catches (045083e8): the head endpoint's 403/404 used to
    // deserialize error JSON into an empty successful list and merge the PR.
    #[tokio::test]
    async fn merge_gate_rejects_head_check_http_errors() {
        for status in [403, 404] {
            let (result, requests) = gate_from_http(vec![
                (200, GATE_PR_RESPONSE.into()),
                (status, r#"{"message":"denied"}"#.into()),
            ])
            .await;
            let error = result.expect_err("failed head lookup cannot become green");
            if status == 403 {
                assert!(matches!(error, GhError::AuthRequired { .. }), "{error:?}");
            } else {
                assert!(
                    matches!(error, GhError::NotInGithubRepo { .. }),
                    "{error:?}"
                );
            }
            assert_eq!(
                requests.len(),
                2,
                "no baseline query can excuse unread head checks"
            );
        }
    }

    // What this catches (045083e8): head check 101 must block when new,
    // while a matching failure on BASE page two remains genuinely inherited.
    #[tokio::test]
    async fn merge_gate_reads_failed_checks_beyond_first_head_and_base_page() {
        for inherited in [false, true] {
            let mut responses = vec![
                (200, GATE_PR_RESPONSE.into()),
                (200, check_page(101, 1..=100, None)),
                (200, check_page(101, 101..=101, Some(101))),
            ];
            if inherited {
                responses.extend([
                    (200, check_page(101, 1..=100, None)),
                    (200, check_page(101, 101..=101, Some(101))),
                ]);
            } else {
                responses.push((200, r#"{"total_count":0,"check_runs":[]}"#.into()));
            }
            let (result, requests) = gate_from_http(responses).await;
            let decision = result.unwrap();
            assert_eq!(
                matches!(decision, crate::merger::GateResult::Green),
                inherited,
                "{decision:?}"
            );
            assert_eq!(requests.len(), if inherited { 5 } else { 4 });
            assert!(requests[2].starts_with("GET /repos/other/project/commits/cccccccccccccccccccccccccccccccccccccccc/check-runs?per_page=100&page=2 "));
            if inherited {
                assert!(requests[4].starts_with("GET /repos/other/project/commits/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/check-runs?per_page=100&page=2 "));
            }
        }
    }

    // What this catches (045083e8): a missing last page is not complete
    // head proof, and even an already-seen base failure grants no allowance
    // if the remainder of that base rollup could not be verified.
    #[tokio::test]
    async fn merge_gate_rejects_incomplete_head_and_base_rollups() {
        let short = r#"{"total_count":101,"check_runs":[]}"#;
        let (head_result, head_requests) = gate_from_http(vec![
            (200, GATE_PR_RESPONSE.into()),
            (200, check_page(101, 1..=100, None)),
            (200, short.into()),
        ])
        .await;
        assert!(matches!(head_result, Err(GhError::OutputParse(_))));
        assert_eq!(head_requests.len(), 3);

        let (base_result, base_requests) = gate_from_http(vec![
            (200, GATE_PR_RESPONSE.into()),
            (200, check_page(1, 1..=1, Some(1))),
            (200, check_page(101, 1..=100, Some(1))),
            (200, short.into()),
        ])
        .await;
        assert!(matches!(
            base_result.unwrap(),
            crate::merger::GateResult::NotReady(_)
        ));
        assert_eq!(base_requests.len(), 4);
    }
    /// AIRC_GH_BACKEND parsing: default is reqwest, shell is an explicit choice, a typo is refused
    /// (never a silent guess).
    #[test]
    fn backend_parse_default_shell_and_unknown() {
        assert_eq!(parse_backend(None).unwrap(), GhBackend::Reqwest);
        assert_eq!(parse_backend(Some("")).unwrap(), GhBackend::Reqwest);
        assert_eq!(parse_backend(Some("reqwest")).unwrap(), GhBackend::Reqwest);
        assert_eq!(parse_backend(Some(" shell ")).unwrap(), GhBackend::Shell);
        assert!(
            matches!(parse_backend(Some("shel")), Err(ProductionClientError::UnknownBackend(value)) if value == "shel")
        );
    }
}
