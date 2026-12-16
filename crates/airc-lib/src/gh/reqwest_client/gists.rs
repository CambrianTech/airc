//! The gist verbs, on the one metered client: what the account registry reads and writes.
//!
//! The registry spawned the gh CLI for these (`gh api /gists`, `gh gist edit`, `gh gist create`),
//! without `--include`, so GitHub's rate-limit headers never reached the budget and the governor
//! learned of a limit only from gh's prose after it was hit (the M5, 2026-12-16). Here every
//! request goes through [`ReqwestGhClient::send_authed`]: reserved in the account budget before it
//! leaves, both limiters read back from its headers, and a rotated token refreshed once on a 401.

use std::collections::BTreeMap;

use airc_transport::{DescribedGist, GistClient, GistError, GistRead};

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
                let filename = item.files.into_keys().next()?;
                Some(DescribedGist {
                    id: item.id,
                    filename,
                    updated_at: item.updated_at,
                })
            })
            .collect())
    }

    /// Gist `id`'s files. A gist with a file GitHub truncated (over 1 MB) is `Oversized`: its
    /// content is never read short, and one such gist never fails a reader of the others.
    async fn gist(&self, id: &str) -> Result<GistRead, GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let response = self
            .send_authed(reqwest::Method::GET, &url, NO_BODY)
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(GistRead::Gone);
        }
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let body: GistBody = response.json().await.map_err(map_reqwest_error)?;
        let truncated: Vec<String> = body
            .files
            .iter()
            .filter(|(_, file)| file.truncated)
            .map(|(filename, _)| filename.clone())
            .collect();
        if !truncated.is_empty() {
            return Ok(GistRead::Oversized {
                filenames: truncated,
            });
        }
        Ok(GistRead::Found {
            files: body
                .files
                .into_iter()
                .map(|(filename, file)| (filename, file.content))
                .collect(),
        })
    }

    /// Set `filename`'s content in gist `id`.
    async fn edit_gist_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let body = serde_json::json!({ "files": { filename: { "content": content } } });
        let response = self
            .send_authed(reqwest::Method::PATCH, &url, Some(&body))
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        Ok(())
    }

    async fn create_gist(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GhError> {
        let url = format!("{}/gists", self.api_base);
        let body = serde_json::json!({
            "description": description,
            "public": false,
            "files": { filename: { "content": content } },
        });
        let response = self
            .send_authed(reqwest::Method::POST, &url, Some(&body))
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        let created: GistCreated = response.json().await.map_err(map_reqwest_error)?;
        Ok(created.id)
    }

    async fn delete_gist(&self, id: &str) -> Result<(), GhError> {
        let url = format!("{}/gists/{id}", self.api_base);
        let response = self
            .send_authed(reqwest::Method::DELETE, &url, NO_BODY)
            .await?;
        let status = response.status();
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(self.http_error_status(status, response).await)
    }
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
}
