//! [`MemoryGists`]: the gist contract held in memory, for tests of everything built on it.
//! Test and `test-fixtures` builds only; production never links it.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;

use super::client::{DescribedGist, GistClient, GistComment, GistRead};
use super::error::GistError;

/// How [`MemoryGists`] answers writes while a refusal is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRefusal {
    /// GitHub's 502: a transient failure.
    ServerError,
    /// The account's budget held the request for this long.
    Throttled { retry_after_secs: u64 },
}

#[derive(Default)]
pub struct MemoryGists {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    gists: BTreeMap<String, Gist>,
    /// The account signed in, if any: [`MemoryGists::sign_in`].
    login: Option<String>,
    created: u64,
    clock: u64,
    operations: Vec<String>,
    refusing_writes: Option<WriteRefusal>,
}

struct Gist {
    description: String,
    files: BTreeMap<String, String>,
    updated_at: String,
    /// GitHub would serve it truncated, or its parts are not all present.
    partial: bool,
    comments: Vec<GistComment>,
}

impl State {
    fn tick(&mut self) -> String {
        self.clock += 1;
        format!("2026-12-16T00:00:{:02}Z", self.clock)
    }
}

impl MemoryGists {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The account these gists belong to answers `login`; until then it is `AuthRequired`.
    pub fn sign_in(&self, login: &str) {
        self.state().login = Some(login.to_string());
    }

    /// A gist already on the account, as another machine published it.
    pub fn seed(&self, id: &str, description: &str, filename: &str, content: &str) {
        let mut state = self.state();
        let updated_at = state.tick();
        state.gists.insert(
            id.to_string(),
            Gist {
                description: description.to_string(),
                files: [(filename.to_string(), content.to_string())].into(),
                updated_at,
                partial: false,
                comments: Vec::new(),
            },
        );
    }

    /// A gist on the account whose document cannot be read whole (truncated, or a part missing).
    pub fn seed_partial(&self, id: &str, description: &str, filename: &str) {
        let mut state = self.state();
        let updated_at = state.tick();
        state.gists.insert(
            id.to_string(),
            Gist {
                description: description.to_string(),
                files: [(filename.to_string(), String::new())].into(),
                updated_at,
                partial: true,
                comments: Vec::new(),
            },
        );
    }

    /// Every operation performed so far: `described`, `read <id>`, `write <id> <file>`,
    /// `create <file>`, `delete <id>`.
    pub fn operations(&self) -> Vec<String> {
        self.state().operations.clone()
    }

    /// While `Some`, every write is refused this way.
    pub fn refuse_writes(&self, refusal: Option<WriteRefusal>) {
        self.state().refusing_writes = refusal;
    }

    pub fn content(&self, id: &str, filename: &str) -> Option<String> {
        self.state().gists.get(id)?.files.get(filename).cloned()
    }

    pub fn ids(&self) -> Vec<String> {
        self.state().gists.keys().cloned().collect()
    }
}

#[async_trait]
impl GistClient for MemoryGists {
    async fn described(&self, description: &str) -> Result<Vec<DescribedGist>, GistError> {
        let mut state = self.state();
        state.operations.push("described".to_string());
        let mut listed: Vec<DescribedGist> = state
            .gists
            .iter()
            .filter(|(_, gist)| gist.description == description)
            .filter_map(|(id, gist)| {
                let filename = gist.files.keys().next()?.clone();
                Some(DescribedGist {
                    id: id.clone(),
                    filename,
                    updated_at: gist.updated_at.clone(),
                })
            })
            .collect();
        listed.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(listed)
    }

    async fn read(&self, id: &str) -> Result<GistRead, GistError> {
        let mut state = self.state();
        state.operations.push(format!("read {id}"));
        Ok(match state.gists.get(id) {
            Some(gist) if gist.partial => GistRead::Partial {
                filenames: gist.files.keys().cloned().collect(),
            },
            Some(gist) => GistRead::Found {
                files: gist.files.clone(),
            },
            None => GistRead::Gone,
        })
    }

    async fn write_file(&self, id: &str, filename: &str, content: &str) -> Result<(), GistError> {
        let mut state = self.state();
        state.operations.push(format!("write {id} {filename}"));
        match state.refusing_writes {
            Some(WriteRefusal::ServerError) => {
                return Err(GistError::Failed {
                    status: Some(502),
                    detail: "Server Error".to_string(),
                })
            }
            Some(WriteRefusal::Throttled { retry_after_secs }) => {
                return Err(GistError::Throttled {
                    retry_after_secs,
                    reason: "the account's gh budget is spent".to_string(),
                })
            }
            None => {}
        }
        let updated_at = state.tick();
        let gist = state
            .gists
            .get_mut(id)
            .ok_or_else(|| GistError::Gone { id: id.to_string() })?;
        gist.files.insert(filename.to_string(), content.to_string());
        gist.partial = false;
        gist.updated_at = updated_at;
        Ok(())
    }

    async fn create(
        &self,
        description: &str,
        filename: &str,
        content: &str,
    ) -> Result<String, GistError> {
        let mut state = self.state();
        state.operations.push(format!("create {filename}"));
        state.created += 1;
        let id = format!("gist{}", state.created);
        let updated_at = state.tick();
        state.gists.insert(
            id.clone(),
            Gist {
                description: description.to_string(),
                files: [(filename.to_string(), content.to_string())].into(),
                updated_at,
                partial: false,
                comments: Vec::new(),
            },
        );
        Ok(id)
    }

    async fn delete(&self, id: &str) -> Result<(), GistError> {
        let mut state = self.state();
        state.operations.push(format!("delete {id}"));
        state.gists.remove(id);
        Ok(())
    }

    async fn account_login(&self) -> Result<String, GistError> {
        match &self.state().login {
            Some(login) => Ok(login.clone()),
            None => Err(GistError::AuthRequired {
                detail: "no account signed in".to_string(),
            }),
        }
    }

    async fn comments(&self, id: &str) -> Result<Vec<GistComment>, GistError> {
        let mut state = self.state();
        state.operations.push(format!("comments {id}"));
        match state.gists.get(id) {
            Some(gist) => Ok(gist.comments.clone()),
            None => Err(GistError::Gone { id: id.to_string() }),
        }
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), GistError> {
        let mut state = self.state();
        state.operations.push(format!("comment {id}"));
        let Some(gist) = state.gists.get_mut(id) else {
            return Err(GistError::Gone { id: id.to_string() });
        };
        let next = gist.comments.last().map_or(1, |last| last.id + 1);
        gist.comments.push(GistComment {
            id: next,
            body: body.to_string(),
        });
        Ok(())
    }
}
