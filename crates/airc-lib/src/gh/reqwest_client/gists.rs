//! The gist verbs, on the one metered client: what the account registry reads and writes.
//!
//! The registry spawned the gh CLI for these (`gh api /gists`, `gh gist edit`, `gh gist create`),
//! without `--include`, so GitHub's rate-limit headers never reached the budget and the governor
//! learned of a limit only from gh's prose after it was hit (the M5, 2026-12-16). Here every
//! request goes through [`ReqwestGhClient::send_authed`]: reserved in the account budget before it
//! leaves, both limiters read back from its headers, and a rotated token refreshed once on a 401.

use std::collections::BTreeMap;

use airc_transport::gh_gist::parts;
use airc_transport::{DescribedGist, GistClient, GistComment, GistError, GistRead};

use super::*;

#[derive(serde::Deserialize)]
struct GistListItem {
    id: String,
    description: Option<String>,
    updated_at: String,
    files: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(serde::Deserialize)]
struct GistFileBody {
    content: String,
    truncated: bool,
}

#[derive(serde::Deserialize)]
struct GistBody {
    files: BTreeMap<String, GistFileBody>,
}

#[derive(serde::Deserialize)]
struct GistCreated {
    id: String,
}

/// The largest page GitHub serves for `GET /gists`.
const GIST_PAGE: u32 = 100;

/// The account's gists in production: the metered GitHub client, reserving as the Registry
/// class (the mesh's convergence data). The one place a process builds its gist client.
pub fn account_gists() -> Result<std::sync::Arc<dyn GistClient>, GhError> {
    Ok(std::sync::Arc::new(ReqwestGhClient::new(
        GhClass::Registry,
    )?))
}

impl ReqwestGhClient {
    fn gist_files(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Vec<String>>> {
        self.gist_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn remember_files(&self, id: &str, names: Vec<String>) {
        self.gist_files().insert(id.to_string(), names);
    }

    fn remembered_files(&self, id: &str) -> Option<Vec<String>> {
        self.gist_files().get(id).cloned()
    }

    /// How long the account's shared backoff holds every request, in whole seconds.
    pub fn held_for_secs(&self) -> u64 {
        self.meter.held_for_secs()
    }

    /// GitHub's answer in the gist contract's terms. A held request, or one GitHub refused for
    /// its limit (the meter already armed the backoff from its headers), is `Throttled` with
    /// the wait the governor holds.
    fn gist_error(&self, error: GhError) -> GistError {
        match error {
            GhError::Held {
                retry_after_secs,
                reason,
            } => GistError::Throttled {
                retry_after_secs: retry_after_secs.max(0).unsigned_abs(),
                reason,
            },
            GhError::RateLimited { stderr } => GistError::Throttled {
                retry_after_secs: self.held_for_secs(),
                reason: format!("GitHub refused for its rate limit: {stderr}"),
            },
            GhError::AuthRequired { stderr } => GistError::AuthRequired { detail: stderr },
            GhError::GhExited {
                code: Some(status),
                stderr,
            } => GistError::Failed {
                status: u16::try_from(status).ok(),
                detail: stderr,
            },
            other => GistError::Failed {
                status: None,
                detail: other.to_string(),
            },
        }
    }

    async fn gists_described(&self, description: &str) -> Result<Vec<DescribedGist>, GhError> {
        let url = format!("{}/gists?per_page={GIST_PAGE}", self.api_base);
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let items: Vec<GistListItem> = response.json().await.map_err(map_reqwest_error)?;
        Ok(items
            .into_iter()
            .filter(|item| item.description.as_deref() == Some(description))
            .filter_map(|item| {
                let filename = parts::logical_name(&item.files.into_keys().next()?);
                Some(DescribedGist {
                    id: item.id,
                    filename,
                    updated_at: item.updated_at,
                })
            })
            .collect())
    }

    /// Gist `id`'s documents, each joined from its parts. A gist with a file GitHub truncated, or
    /// a document missing a part, is `Partial`: never read short, and one such gist never fails a
    /// reader of the others. The stored file names are remembered for the next write.
    async fn gist(&self, id: &str) -> Result<GistRead, GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            self.gist_files().remove(id);
            return Ok(GistRead::Gone);
        }
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let body: GistBody = response.json().await.map_err(map_reqwest_error)?;
        self.remember_files(id, body.files.keys().cloned().collect());
        let truncated: Vec<String> = body
            .files
            .iter()
            .filter(|(_, file)| file.truncated)
            .map(|(filename, _)| parts::logical_name(filename))
            .collect();
        if !truncated.is_empty() {
            return Ok(GistRead::Partial {
                filenames: truncated,
            });
        }
        let assembled = parts::assemble(
            body.files
                .into_iter()
                .map(|(filename, file)| (filename, file.content))
                .collect(),
        );
        if !assembled.incomplete.is_empty() {
            return Ok(GistRead::Partial {
                filenames: assembled.incomplete,
            });
        }
        Ok(GistRead::Found {
            files: assembled.documents,
        })
    }

    /// The file names gist `id` holds: remembered from this client's last read or write of it,
    /// else read once. A gist that is gone is `NotInGithubRepo`, which a write reports as `Gone`.
    async fn stored_files(&self, id: &str) -> Result<Vec<String>, GhError> {
        if let Some(names) = self.remembered_files(id) {
            return Ok(names);
        }
        match self.gist(id).await? {
            GistRead::Gone => Err(GhError::NotInGithubRepo {
                stderr: format!("gist {id} is gone"),
            }),
            GistRead::Found { .. } | GistRead::Partial { .. } => {
                Ok(self.remembered_files(id).unwrap_or_default())
            }
        }
    }

    /// Set document `filename` in gist `id`: its parts written and the stale parts of its previous
    /// version deleted, in one request.
    async fn edit_gist_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let written = parts::split(filename, content);
        let existing = self.stored_files(id).await?;
        let stale = parts::stale(existing.iter().map(String::as_str), filename, &written);
        let mut files = serde_json::Map::new();
        for (name, chunk) in &written {
            files.insert(name.clone(), serde_json::json!({ "content": chunk }));
        }
        for name in &stale {
            files.insert(name.clone(), serde_json::Value::Null);
        }
        let body = serde_json::json!({ "files": files });
        let response = self
            .send_authed(reqwest::Method::PATCH, &url, Some(&body))
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let mut kept: Vec<String> = existing
            .into_iter()
            .filter(|name| !stale.contains(name))
            .collect();
        kept.extend(written.into_iter().map(|(name, _)| name));
        kept.sort();
        kept.dedup();
        self.remember_files(id, kept);
        Ok(())
    }

    async fn create_gist(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GhError> {
        let url = format!("{}/gists", self.api_base);
        let written = parts::split(filename, content);
        let mut files = serde_json::Map::new();
        for (name, chunk) in &written {
            files.insert(name.clone(), serde_json::json!({ "content": chunk }));
        }
        let body = serde_json::json!({
            "description": description,
            "public": false,
            "files": files,
        });
        let response = self
            .send_authed(reqwest::Method::POST, &url, Some(&body))
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let created: GistCreated = response.json().await.map_err(map_reqwest_error)?;
        self.remember_files(
            &created.id,
            written.into_iter().map(|(name, _)| name).collect(),
        );
        Ok(created.id)
    }

    async fn delete_gist(&self, id: &str) -> Result<(), GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let response = self
            .send_authed(reqwest::Method::DELETE, &url, NO_BODY)
            .await?;
        let status = response.status();
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            self.gist_files().remove(id);
            return Ok(());
        }
        Err(self.http_error_status(status, response).await)
    }
}

impl ReqwestGhClient {
    /// Gist `id`'s comments, page by page until a short page; a missing gist is `Gone`.
    async fn gist_comments(&self, id: &str) -> Result<Vec<GistComment>, GistError> {
        let mut comments = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{}/gists/{id}/comments?per_page={GIST_PAGE}&page={page}",
                self.api_base
            );
            let response = self
                .send_authed(reqwest::Method::GET, &url, NO_BODY)
                .await
                .map_err(|error| self.gist_error(error))?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(GistError::Gone { id: id.to_string() });
            }
            if !status.is_success() {
                return Err(self.gist_error(self.http_error_status(status, response).await));
            }
            let listed: Vec<CommentBody> = response
                .json()
                .await
                .map_err(|error| self.gist_error(map_reqwest_error(error)))?;
            let full = listed.len() == GIST_PAGE as usize;
            comments.extend(listed.into_iter().map(|comment| GistComment {
                id: comment.id,
                body: comment.body,
            }));
            if !full {
                return Ok(comments);
            }
            page += 1;
        }
    }

    async fn gist_comment(&self, id: &str, body: &str) -> Result<(), GistError> {
        let url = format!("{}/gists/{id}/comments", self.api_base);
        let payload = serde_json::json!({ "body": body });
        let response = self
            .send_authed(reqwest::Method::POST, &url, Some(&payload))
            .await
            .map_err(|error| self.gist_error(error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(GistError::Gone { id: id.to_string() });
        }
        if !status.is_success() {
            return Err(self.gist_error(self.http_error_status(status, response).await));
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
struct CommentBody {
    id: u64,
    body: String,
}

#[async_trait]
impl GistClient for ReqwestGhClient {
    async fn described(&self, description: &str) -> Result<Vec<DescribedGist>, GistError> {
        self.gists_described(description)
            .await
            .map_err(|error| self.gist_error(error))
    }

    async fn read(&self, id: &str) -> Result<GistRead, GistError> {
        self.gist(id).await.map_err(|error| self.gist_error(error))
    }

    async fn write_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GistError> {
        self.edit_gist_file(id, filename, content)
            .await
            .map_err(|error| match error {
                GhError::NotInGithubRepo { .. } => GistError::Gone { id: id.to_string() },
                other => self.gist_error(other),
            })
    }

    async fn create(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GistError> {
        self.create_gist(description, filename, content)
            .await
            .map_err(|error| self.gist_error(error))
    }

    async fn delete(&self, id: &str) -> Result<(), GistError> {
        self.delete_gist(id)
            .await
            .map_err(|error| self.gist_error(error))
    }

    async fn account_login(&self) -> Result<String, GistError> {
        self.viewer_login()
            .await
            .map_err(|error| self.gist_error(error))
    }

    async fn comments(&self, id: &str) -> Result<Vec<GistComment>, GistError> {
        self.gist_comments(id).await
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), GistError> {
        self.gist_comment(id, body).await
    }
}
