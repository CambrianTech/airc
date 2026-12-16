//! The gist contract: every operation airc performs on the account's gists. One production
//! implementation exists, the metered GitHub client in airc-lib (each request reserved in the
//! account's gh budget, GitHub's rate-limit headers read back from every response); tests use
//! [`super::MemoryGists`]. Nothing spawns the gh CLI for a gist.

use std::collections::BTreeMap;

use async_trait::async_trait;

use super::error::GistError;

/// One gist on the account whose description matched, with its first file and the time GitHub
/// last changed it (a reader re-reads only a gist whose `updated_at` moved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedGist {
    pub id: String,
    pub filename: String,
    pub updated_at: String,
}

/// A gist read by id: its files by name, or gone (deleted, or never existed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GistRead {
    Found {
        files: BTreeMap<String, String>,
    },
    /// GitHub serves these files cut at 1 MB (`truncated`), so their content is never read short.
    /// A registry document never reaches 1 MB: such a gist is not one, and a reader skips it.
    Oversized {
        filenames: Vec<String>,
    },
    Gone,
}

impl GistRead {
    /// The file a single-file gist carries (its first by name), when it exists and is served whole.
    pub fn first_file(&self) -> Option<(&str, &str)> {
        match self {
            Self::Found { files } => files
                .iter()
                .next()
                .map(|(name, content)| (name.as_str(), content.as_str())),
            Self::Oversized { .. } | Self::Gone => None,
        }
    }
}

#[async_trait]
pub trait GistClient: Send + Sync {
    /// The account's most recent gists whose description is `description`.
    async fn described(&self, description: &str) -> Result<Vec<DescribedGist>, GistError>;

    async fn read(&self, id: &str) -> Result<GistRead, GistError>;

    /// Set `filename`'s content in gist `id`; a gist that does not exist is `GistError::Gone`.
    async fn write_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GistError>;

    /// Create a secret gist holding one file; its id.
    async fn create(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GistError>;

    /// Delete gist `id`; already gone is the same outcome.
    async fn delete(&self, id: &str) -> Result<(), GistError>;
}
