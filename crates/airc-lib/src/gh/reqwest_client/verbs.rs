use super::*;

#[async_trait]
impl GhClient for ReqwestGhClient {
    async fn pr_view(&self, args: PrViewArgs) -> Result<PrView, GhError> {
        // Read PR metadata once, then the complete rollup for that head SHA.
        // A rollup may need multiple pages; none may fail or disappear silently.
        let pr_url = format!(
            "{}/repos/{}/pulls/{}",
            self.api_base, args.repo, args.number
        );
        let pr_resp = self
            .send_authed(reqwest::Method::GET, &pr_url, NO_BODY)
            .await?;
        let pr_json: serde_json::Value = self.decode(pr_resp).await?;

        let head_sha = pr_json
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| {
                GhError::OutputParse(format!(
                    "PR {} response missing head.sha — gh schema drift?",
                    args.number
                ))
            })?;

        let check_runs = self.read_check_rollup(&args.repo, head_sha).await?;

        // Card fc483e57: the REST→canonical translation lives beside its
        // GraphQL twin in airc-lib, not here. This client's job is the two
        // HTTP reads; the dialect boundary owns the vocabulary.
        Ok(PrView::from_rest(&pr_json, check_runs))
    }

    async fn pr_create(&self, args: PrCreateArgs) -> Result<PrCreated, GhError> {
        // POST /repos/{owner}/{repo}/pulls, from the caller's repo, head, title and body: a library
        // client never reads a working directory's git (card 73e67eb6). No draft flag → draft: false.
        let url = format!("{}/repos/{}/pulls", self.api_base, args.repo);
        let request = PrCreateRequest {
            title: args.title.trim(),
            body: args.body.trim(),
            head: &args.head,
            base: &args.base,
            draft: false,
        };
        let resp = self
            .send_authed(reqwest::Method::POST, &url, Some(&request))
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, resp).await);
        }
        let created: PrCreateResponse = resp.json().await.map_err(map_reqwest_error)?;
        Ok(PrCreated {
            url: created.html_url,
            number: created.number,
        })
    }

    async fn pr_merge(&self, args: PrMergeArgs) -> Result<MergeReceipt, GhError> {
        let url = format!(
            "{}/repos/{}/pulls/{}/merge",
            self.api_base, args.repo, args.number
        );
        let body = serde_json::json!({ "merge_method": "squash", "sha": args.head.as_str() });
        let resp = self
            .send_authed(reqwest::Method::PUT, &url, Some(&body))
            .await?;
        // Successful merge returns 200 with `merged: true`. 405 (method not allowed) is not
        // mergeable; 409 is the pinned `sha` no longer being the head (card 950b3093).
        let status = resp.status();
        if status.is_success() {
            return Ok(MergeReceipt {
                repo: args.repo,
                number: args.number,
            });
        }
        if status == reqwest::StatusCode::CONFLICT {
            return Err(GhError::HeadMoved {
                stderr: resp.text().await.unwrap_or_default(),
            });
        }
        if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(GhError::PrNotMergeable {
                stderr: resp.text().await.unwrap_or_default(),
            });
        }
        Err(self.http_error_status(status, resp).await)
    }

    async fn pr_edit_base(&self, args: PrEditBaseArgs) -> Result<(), GhError> {
        let url = format!(
            "{}/repos/{}/pulls/{}",
            self.api_base, args.repo, args.number
        );
        let body = serde_json::json!({ "base": args.base });
        let resp = self
            .send_authed(reqwest::Method::PATCH, &url, Some(&body))
            .await?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(self.http_error_status(resp.status(), resp).await)
        }
    }

    /// Card #356. `GET /repos/{owner}/{repo}/issues/{number}` — the
    /// REST issue object already carries every field [`IssueView`]
    /// needs, so unlike `pr_view` this is a SINGLE call with no
    /// second rollup fetch.
    ///
    /// Deserialized through the shared [`parse_issue_view`] rather
    /// than hand-built from a `Value`, so the null-body and
    /// state-casing normalization live in ONE place and both
    /// implementations are genuinely interchangeable — which is the
    /// property the trait exists to provide.
    async fn issue_view(&self, args: IssueViewArgs) -> Result<IssueView, GhError> {
        let url = format!(
            "{}/repos/{}/issues/{}",
            self.api_base, args.repo, args.number
        );
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let json: serde_json::Value = self.decode(response).await?;
        parse_issue_view(&serde_json::to_vec(&json)?)
    }

    async fn branch_check_rollup(
        &self,
        args: BranchCheckRollupArgs,
    ) -> Result<Vec<GhCheck>, GhError> {
        self.read_check_rollup(&args.repo, &args.branch).await
    }

    /// `GET /repos/{owner}/{repo}/pulls/{number}` asking for the diff media type: GitHub answers
    /// with the unified diff as text, the same bytes `gh pr diff` prints.
    async fn pr_diff(&self, args: PrDiffArgs) -> Result<String, GhError> {
        let url = format!(
            "{}/repos/{}/pulls/{}",
            self.api_base, args.repo, args.number
        );
        let response = self
            .send_authed_accepting(reqwest::Method::GET, &url, DIFF_MEDIA_TYPE)
            .await?;
        if !response.status().is_success() {
            return Err(self.http_error_status(response.status(), response).await);
        }
        response.text().await.map_err(map_reqwest_error)
    }

    /// `POST /repos/{owner}/{repo}/issues/{number}/comments`: a pull request's conversation is its
    /// issue's, so a PR comment is an issue comment.
    async fn pr_comment(&self, args: PrCommentArgs) -> Result<PrCommented, GhError> {
        let url = format!(
            "{}/repos/{}/issues/{}/comments",
            self.api_base, args.repo, args.number
        );
        let body = serde_json::json!({ "body": args.body });
        let response = self
            .send_authed(reqwest::Method::POST, &url, Some(&body))
            .await?;
        let created: HtmlUrl = self.decode(response).await?;
        Ok(PrCommented {
            url: created.html_url,
        })
    }

    async fn issue_create(&self, args: IssueCreateArgs) -> Result<IssueCreated, GhError> {
        let url = format!("{}/repos/{}/issues", self.api_base, args.repo);
        let body = serde_json::json!({ "title": args.title, "body": args.body });
        let response = self
            .send_authed(reqwest::Method::POST, &url, Some(&body))
            .await?;
        let created: PrCreateResponse = self.decode(response).await?;
        Ok(IssueCreated {
            number: created.number,
            url: created.html_url,
        })
    }

    /// `GET /repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=open`. GitHub requires the head
    /// qualified by the repository's owner; at most one open pull request has a given head.
    async fn pr_for_branch(&self, args: PrForBranchArgs) -> Result<Option<PrSummary>, GhError> {
        let owner = args
            .repo
            .split_once('/')
            .map(|(owner, _)| owner)
            .ok_or_else(|| {
                GhError::OutputParse(format!("repository `{}` is not owner/name", args.repo))
            })?;
        let mut url = reqwest::Url::parse(&format!("{}/repos/{}/pulls", self.api_base, args.repo))
            .map_err(|refused| GhError::OutputParse(format!("pull request list URL: {refused}")))?;
        url.query_pairs_mut()
            .append_pair("state", "open")
            .append_pair("head", &format!("{owner}:{}", args.head))
            .append_pair("base", &args.base);
        let response = self
            .send_authed(reqwest::Method::GET, url.as_str(), NO_BODY)
            .await?;
        let open: Vec<OpenPull> = self.decode(response).await?;
        Ok(open.into_iter().next().map(|pull| PrSummary {
            number: pull.number,
            url: pull.html_url,
            head_sha: pull.head.sha,
            base: pull.base.r#ref,
        }))
    }

    async fn pr_refs(&self, args: PrRefsArgs) -> Result<PrRefs, GhError> {
        let url = format!(
            "{}/repos/{}/pulls/{}",
            self.api_base, args.repo, args.number
        );
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let pull: PullRefs = self.decode(response).await?;
        let state = match (pull.state.as_str(), pull.merged) {
            (_, true) => PrState::Merged,
            ("open", false) => PrState::Open,
            ("closed", false) => PrState::Closed,
            (other, false) => {
                return Err(GhError::OutputParse(format!(
                    "pull request #{} state `{other}` is neither open nor closed",
                    args.number
                )))
            }
        };
        Ok(PrRefs {
            state,
            head: pull.head.r#ref,
            base: pull.base.r#ref,
        })
    }

    async fn repo_default_branch(&self, args: RepoArgs) -> Result<String, GhError> {
        let url = format!("{}/repos/{}", self.api_base, args.repo);
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let repo: RepoBody = self.decode(response).await?;
        Ok(repo.default_branch)
    }
}

#[derive(serde::Deserialize)]
struct PullRefs {
    state: String,
    merged: bool,
    head: BranchRef,
    base: BranchRef,
}

#[derive(serde::Deserialize)]
struct BranchRef {
    r#ref: String,
}

#[derive(serde::Deserialize)]
struct RepoBody {
    default_branch: String,
}
