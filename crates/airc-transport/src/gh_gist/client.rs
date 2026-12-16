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

/// A gist read by id: its documents by logical name (a document stored in parts is joined, see
/// [`super::parts`]), partial, or gone (deleted, or never existed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GistRead {
    Found {
        files: BTreeMap<String, String>,
    },
    /// These documents cannot be read whole: GitHub served a file truncated, or a document's
    /// parts are not all present. Never read short; a reader skips the gist.
    Partial {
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
            Self::Partial { .. } | Self::Gone => None,
        }
    }
}

/// One comment on a gist. Ids rise with time, so a reader keeps the highest it has seen as its
/// cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GistComment {
    pub id: u64,
    pub body: String,
}

#[async_trait]
pub trait GistClient: Send + Sync {
    /// The account's most recent gists whose description is `description`.
    async fn described(&self, description: &str) -> Result<Vec<DescribedGist>, GistError>;

    async fn read(&self, id: &str) -> Result<GistRead, GistError>;

    /// Set document `filename` in gist `id`, in parts when it is larger than GitHub serves whole;
    /// the parts of its previous version that this write does not replace are deleted. A gist that
    /// does not exist is `GistError::Gone`.
    async fn write_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GistError>;

    /// Create a secret gist holding one document (in parts when large); its id.
    async fn create(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GistError>;

    /// Delete gist `id`; already gone is the same outcome.
    async fn delete(&self, id: &str) -> Result<(), GistError>;

    /// The login of the account these gists belong to.
    async fn account_login(&self) -> Result<String, GistError>;

    /// Every comment on gist `id`, oldest first. A gist that does not exist is
    /// `GistError::Gone`.
    async fn comments(&self, id: &str) -> Result<Vec<GistComment>, GistError>;

    /// Add a comment to gist `id`. A gist that does not exist is `GistError::Gone`.
    async fn comment(&self, id: &str, body: &str) -> Result<(), GistError>;
}
