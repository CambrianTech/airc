//! The gist-backed [`AccountRegistryStore`]: one gist per machine on the account, read and
//! written through the gist contract ([`GistClient`]). In production that is the metered
//! GitHub client, so every request is reserved in the account budget and GitHub's own
//! rate-limit headers come back to it; tests hand it `MemoryGists`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSink, StderrJsonDiagnosticSink,
};
use airc_store::{SqliteEventStore, StoredAccountRegistryGistSentinel};

use super::{
    account_registry_block, classify_registry_gc, has_only_stale_beacons, parse_registry_filename,
    writer_filename, GcAction, GcReport, GcVerdict, RegistryFilename, REGISTRY_DESCRIPTION,
};
use crate::account_registry::{
    merge_registry_documents, prune_stale_peers, AccountRegistryDocument, AccountRegistryError,
    AccountRegistryStore, DEFAULT_PEER_FRESHNESS_TTL_MS,
};
use crate::subscriptions::MeshIdentity;
use crate::time;
use airc_transport::{DescribedGist, GistClient, GistRead};

/// The account registry on the account's gists.
#[derive(Clone)]
pub struct GhAccountRegistryStore {
    store: Arc<SqliteEventStore>,
    /// The publishing scope's AIRC_HOME — the hermetic gate's input.
    /// Required at construction so no gist-backed store can exist
    /// without a gate (no silent ungated path).
    scope_home: PathBuf,
    /// The account's gists.
    gists: Arc<dyn GistClient>,
    /// Each peer gist's document as last read, keyed by gist id, with the `updated_at` it
    /// was read at. One registry tick lists every gist (one call, which already carries
    /// `updated_at`) and then fetched EVERY gist again (one call each) whether or not it
    /// had changed. With four identities on one machine each ticking over eight gists, the
    /// ticks alone filled the shared Registry budget, so every refresh and publish was
    /// refused and the node never learned a peer (the M5, 2026-10-18: 15,423 refusals,
    /// 0 route candidates). An unchanged gist is now read from here.
    read_cache: Arc<std::sync::Mutex<ReadCache>>,
    /// What this store last published that peers act on (channels, each peer's identity and
    /// endpoints; never timestamps), when, and the gist id + filename it went to. A publish
    /// that would change none of it is skipped until a third of the freshness TTL has passed
    /// (three refresh chances per TTL), so the gist's `updated_at` stops moving every tick
    /// and every peer's read cache hits. The proven id + filename also spare the probe.
    last_published: Arc<std::sync::Mutex<Option<PublishedState>>>,
}

/// Peer gist documents as last read: gist id -> (`updated_at` read at, document).
type ReadCache = std::collections::HashMap<String, (String, Option<AccountRegistryDocument>)>;

#[derive(Debug, Clone)]
struct PublishedState {
    substance: String,
    at_ms: u64,
    gist_id: String,
    filename: String,
}

impl GhAccountRegistryStore {
    /// Test seam: the unchanged-publish window has passed (it is wall-clock based).
    #[cfg(all(test, unix))]
    fn age_out_last_publish(&self) {
        if let Some(last) = self
            .last_published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            last.at_ms = 0;
        }
    }

    /// Construct a new store. The `store` handle is where this
    /// adapter persists the per-mesh-identity gist-id sentinel that
    /// lets subsequent publishes update the same gist rather than
    /// creating duplicates. Typically the same SqliteEventStore the
    /// machine-account home (`~/.airc/events.sqlite`) uses, but any
    /// store with the account_registry tables works. `scope_home` is
    /// the publishing scope's AIRC_HOME, fed to the hermetic gate
    /// ([`account_registry_block`]) on every publish/refresh.
    pub fn new(
        store: Arc<SqliteEventStore>,
        scope_home: impl Into<PathBuf>,
        gists: Arc<dyn GistClient>,
    ) -> Self {
        Self {
            store,
            scope_home: scope_home.into(),
            gists,
            read_cache: Arc::default(),
            last_published: Arc::default(),
        }
    }

    async fn load_gist_id(
        &self,
        mesh_identity: &MeshIdentity,
    ) -> Result<Option<String>, AccountRegistryError> {
        let row = self
            .store
            .load_account_registry_gist_sentinel(mesh_identity.as_str())
            .await
            .map_err(|error| {
                AccountRegistryError::Adapter(format!("load gist sentinel: {error}"))
            })?;
        Ok(row.and_then(|s| {
            let trimmed = s.gist_id.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }))
    }

    async fn save_gist_id(
        &self,
        mesh_identity: &MeshIdentity,
        id: &str,
    ) -> Result<(), AccountRegistryError> {
        let now_ms = time::now_ms().map_err(|error| {
            AccountRegistryError::Adapter(format!("clock for gist sentinel save: {error}"))
        })?;
        self.store
            .save_account_registry_gist_sentinel(StoredAccountRegistryGistSentinel {
                mesh_identity: mesh_identity.as_str().to_string(),
                gist_id: id.to_string(),
                updated_at_ms: now_ms,
            })
            .await
            .map_err(|error| AccountRegistryError::Adapter(format!("save gist sentinel: {error}")))
    }

    async fn clear_gist_id(
        &self,
        mesh_identity: &MeshIdentity,
    ) -> Result<(), AccountRegistryError> {
        self.store
            .clear_account_registry_gist_sentinel(mesh_identity.as_str())
            .await
            .map_err(|error| AccountRegistryError::Adapter(format!("clear gist sentinel: {error}")))
    }

    /// The account's registry gists (one per writer/machine), each with its `updated_at`.
    /// Shared by refresh (merge them all) and by the publish find-or-update path (re-find OUR
    /// gist by writer filename when the local sentinel is gone). Only the most recent page of
    /// gists is read: beacons are republished on a cadence, so they stay at the top.
    async fn list_registry_gists(&self) -> Result<Vec<DescribedGist>, AccountRegistryError> {
        self.gists
            .described(REGISTRY_DESCRIPTION)
            .await
            .map_err(AccountRegistryError::from)
    }

    /// Fetch one registry gist's document. Individual fetch/parse
    /// failures return `None` (foreign or corrupt gists are skipped,
    /// not fatal — the reader merges what it can read).
    async fn fetch_gist_document(
        &self,
        entry: &DescribedGist,
    ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
        // Unchanged since the last read (the list call already told us): no gh call.
        if !entry.updated_at.is_empty() {
            if let Some((at, document)) = self
                .read_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&entry.id)
            {
                if *at == entry.updated_at {
                    return Ok(document.clone());
                }
            }
        }
        let document = self.fetch_gist_document_uncached(entry).await?;
        if !entry.updated_at.is_empty() {
            self.read_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    entry.id.clone(),
                    (entry.updated_at.clone(), document.clone()),
                );
        }
        Ok(document)
    }

    /// One gist's document. A gist that is gone, oversized, or whose content is not a registry
    /// document (foreign or corrupt), is `None`: the reader merges what it can read. A refused or failed
    /// request is an error, so a rate limit is never mistaken for an empty registry.
    async fn fetch_gist_document_uncached(
        &self,
        entry: &DescribedGist,
    ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
        let read = self
            .gists
            .read(&entry.id)
            .await
            .map_err(AccountRegistryError::from)?;
        Ok(read
            .first_file()
            .and_then(|(_, content)| serde_json::from_str(content).ok()))
    }

    /// Garbage-collect this account's registry gists: delete the
    /// provably-junk ones ([`classify_registry_gc`]) so a converging
    /// reader fetches one gist per real machine instead of a swamp of
    /// identity-less / legacy duplicates (each extra gist is a per-tick
    /// gh fetch). Dry-run when `apply == false`: classify + report, no
    /// deletes. Honors the hermetic gate — a hermetic scope must not
    /// mutate the production rendezvous.
    pub async fn gc(&self, apply: bool) -> Result<GcReport, AccountRegistryError> {
        if let Some(block) = account_registry_block(&self.scope_home) {
            return Err(AccountRegistryError::Adapter(format!(
                "HERMETIC GATE: refusing account-registry gc — {block}"
            )));
        }
        let entries = self.list_registry_gists().await?;
        let pairs: Vec<(String, String)> = entries
            .iter()
            .map(|e| (e.id.clone(), e.filename.clone()))
            .collect();
        // Self-guard: never delete THIS machine's own current gist,
        // whatever its key shape. The classifier deletes
        // `*-unknown-user` gists, and a real machine with every identity
        // env (USER/LOGNAME/USERNAME) unset would publish exactly such a
        // key — so force-Keep our own writer filename before any delete.
        let self_filename = writer_filename();
        let mut verdicts: Vec<GcVerdict> = classify_registry_gc(&pairs)
            .into_iter()
            .map(|mut verdict| {
                if verdict.action == GcAction::Delete && verdict.filename == self_filename {
                    verdict.action = GcAction::Keep;
                    verdict.reason =
                        "this machine's own current gist (never self-delete)".to_string();
                }
                verdict
            })
            .collect();

        // #5 part 2 — reap superseded/dead machine gists. A real machine-keyed
        // gist whose beacons are ALL stale (nothing fresh within the freshness
        // TTL) is a dead machine or an orphaned old `<host>-<user>` gist a box
        // left behind when it adopted the stable machine-id key (part 1). The
        // owner republishes a fresh gist on return via the sentinel, so reaping
        // it is safe. We only downgrade Keep->Delete: junk stays junk, our own
        // gist stays Kept, and an unreadable body leaves the gist Kept (never
        // delete on a blind fetch). Filename classification stays pure; the
        // freshness dimension lives here in the I/O method.
        let now_ms = time::now_ms().map_err(|error| {
            AccountRegistryError::Adapter(format!("system clock before unix epoch: {error}"))
        })?;
        for verdict in verdicts.iter_mut() {
            if verdict.action != GcAction::Keep
                || verdict.filename == self_filename
                || !matches!(
                    parse_registry_filename(&verdict.filename),
                    RegistryFilename::Keyed(_)
                )
            {
                continue;
            }
            let Some(entry) = entries.iter().find(|e| e.id == verdict.id) else {
                continue;
            };
            if let Ok(Some(document)) = self.fetch_gist_document(entry).await {
                if has_only_stale_beacons(&document, now_ms, DEFAULT_PEER_FRESHNESS_TTL_MS) {
                    verdict.action = GcAction::Delete;
                    verdict.reason = "all beacons stale — superseded/dead machine gist".to_string();
                }
            }
        }

        let kept = verdicts
            .iter()
            .filter(|v| v.action == GcAction::Keep)
            .count();
        let to_delete = verdicts.len() - kept;
        let mut deleted = 0usize;
        if apply {
            for verdict in verdicts.iter().filter(|v| v.action == GcAction::Delete) {
                if self.delete_gist(&verdict.id).await.is_ok() {
                    deleted += 1;
                }
            }
        }
        Ok(GcReport {
            verdicts,
            kept,
            to_delete,
            deleted,
            applied: apply,
        })
    }

    async fn delete_gist(&self, id: &str) -> Result<(), AccountRegistryError> {
        self.gists
            .delete(id)
            .await
            .map_err(AccountRegistryError::from)
    }

    /// Probe the sentinel-recorded gist: `Found(filename)` when it still exists (the file to
    /// edit in place; legacy gists keep their legacy filename), `Gone` when GitHub says 404
    /// (deleted out of band). Any other failure is an error: clearing the sentinel on a
    /// transient failure would recreate a duplicate gist.
    async fn probe_gist(&self, id: &str) -> Result<GistProbe, AccountRegistryError> {
        let read = self
            .gists
            .read(id)
            .await
            .map_err(AccountRegistryError::from)?;
        Ok(match read {
            GistRead::Found { files } => match files.into_keys().next() {
                Some(filename) => GistProbe::Found(filename),
                None => GistProbe::Gone,
            },
            // Still ours to edit in place: a write replaces the oversized content.
            GistRead::Partial { filenames } => match filenames.into_iter().next() {
                Some(filename) => GistProbe::Found(filename),
                None => GistProbe::Gone,
            },
            GistRead::Gone => GistProbe::Gone,
        })
    }

    async fn edit_gist(
        &self,
        id: &str,
        filename: &str,
        body: &str,
    ) -> Result<(), AccountRegistryError> {
        self.gists
            .write_file(id, filename, body)
            .await
            .map_err(AccountRegistryError::from)
    }

    async fn create_gist(&self, body: &str) -> Result<String, AccountRegistryError> {
        self.gists
            .create(REGISTRY_DESCRIPTION, &writer_filename(), body)
            .await
            .map_err(AccountRegistryError::from)
    }
}

/// Outcome of probing the sentinel-recorded gist.
enum GistProbe {
    /// Gist exists; payload is the filename to edit in place.
    Found(String),
    /// GitHub reports the gist gone (404) — recreate is safe.
    Gone,
}

#[async_trait]
impl AccountRegistryStore for GhAccountRegistryStore {
    async fn publish(
        &self,
        document: &AccountRegistryDocument,
    ) -> Result<(), AccountRegistryError> {
        // HERMETIC GATE (card d793c242), innermost layer: even if a
        // caller skips the daemon-startup and per-tick gates, the gh
        // transport itself refuses. A refusal is an ERROR, not a
        // silent no-op — the caller's diagnostics say exactly why
        // nothing was published.
        if let Some(block) = account_registry_block(&self.scope_home) {
            return Err(AccountRegistryError::Adapter(format!(
                "HERMETIC GATE: refusing account-registry publish — {block}"
            )));
        }
        document.validate()?;
        // #4 registry hygiene: prune stale peers before persisting. The
        // reader-merge (below) and the FS store both drop beacons past
        // DEFAULT_PEER_FRESHNESS_TTL_MS, but the GH WRITE path never did — so
        // a machine's own gist accumulated dead beacons forever (past
        // sessions, dead containers). They vanish from the live merge yet
        // linger in the persisted gist, which is why `airc network` kept
        // counting ~46 stale. Reuse the ONE canonical pruner at the missing
        // write site; clone because the trait hands us `&document`.
        let mut owned = document.clone();
        let now_ms = time::now_ms().map_err(|error| {
            AccountRegistryError::Adapter(format!("system clock before unix epoch: {error}"))
        })?;
        let pruned = prune_stale_peers(&mut owned.peers, now_ms, DEFAULT_PEER_FRESHNESS_TTL_MS);
        if pruned > 0 {
            StderrJsonDiagnosticSink.emit(DiagnosticEvent::warn(
                DiagnosticComponent::Daemon,
                DiagnosticCode::AccountRegistryStaleBeaconsPruned,
                "account-registry publish pruned stale peer beacon(s) from the persisted gist \
                 before write — dead routes never re-persisted",
            ));
        }
        let document = &owned;
        let substance = serde_json::json!({
            "channels": document.channels,
            "peers": document.peers.iter().map(|p| serde_json::json!({
                "spec": p.peer_spec, "endpoints": p.endpoints,
            })).collect::<Vec<_>>(),
        })
        .to_string();
        let proven = self
            .last_published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(last) = &proven {
            if last.substance == substance
                && now_ms.saturating_sub(last.at_ms) < DEFAULT_PEER_FRESHNESS_TTL_MS / 3
            {
                return Ok(());
            }
        }
        let body = serde_json::to_string_pretty(document).map_err(|error| {
            AccountRegistryError::Adapter(format!("serialize registry: {error}"))
        })?;
        let remember = |gist_id: &str, filename: &str| {
            *self
                .last_published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PublishedState {
                substance: substance.clone(),
                at_ms: now_ms,
                gist_id: gist_id.to_owned(),
                filename: filename.to_owned(),
            });
        };

        // Find-or-update (card d793c242 item 2): same writer -> same
        // gist, update in place. Resolution order:
        //   1. local sentinel (fast path) — probe it still exists and
        //      edit using its CURRENT filename (legacy gists keep
        //      their legacy filename; no second file is ever added);
        //   2. sentinel missing/stale -> re-find OUR gist on the
        //      account by this writer's stable filename marker;
        //   3. genuinely absent -> create ONE gist with the writer
        //      filename and persist the sentinel.
        if let Some(id) = self.load_gist_id(&document.mesh_identity).await? {
            // This process already proved this gist and its filename: edit without a probe.
            if let Some(last) = proven.as_ref().filter(|last| last.gist_id == id) {
                if self.edit_gist(&id, &last.filename, &body).await.is_ok() {
                    remember(&id, &last.filename);
                    return Ok(());
                }
            }
            match self.probe_gist(&id).await? {
                GistProbe::Found(filename) => {
                    // A transient edit failure does not invalidate a proven
                    // existing gist. Preserve both the sentinel and typed
                    // governor backoff; the next probe detects real deletion.
                    self.edit_gist(&id, &filename, &body).await?;
                    remember(&id, &filename);
                    return Ok(());
                }
                GistProbe::Gone => {
                    // Deleted out-of-band; fall through to find-or-create.
                    self.clear_gist_id(&document.mesh_identity).await?;
                }
            }
        }

        let own_filename = writer_filename();
        if let Some(entry) = self
            .list_registry_gists()
            .await?
            .into_iter()
            .find(|entry| entry.filename == own_filename)
        {
            // This writer already has a gist on the account (sentinel
            // was lost — e.g. wiped events.sqlite). Adopt it instead
            // of creating a duplicate.
            self.edit_gist(&entry.id, &entry.filename, &body).await?;
            self.save_gist_id(&document.mesh_identity, &entry.id)
                .await?;
            return Ok(());
        }

        let id = self.create_gist(&body).await?;
        self.save_gist_id(&document.mesh_identity, &id).await?;
        Ok(())
    }

    async fn refresh(
        &self,
        mesh_identity: &MeshIdentity,
    ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
        // HERMETIC GATE (card d793c242): a hermetic scope must not
        // READ the production rendezvous either — importing real
        // peers into a test daemon (or vice versa) is the same class
        // of cross-contamination as publishing.
        if let Some(block) = account_registry_block(&self.scope_home) {
            return Err(AccountRegistryError::Adapter(format!(
                "HERMETIC GATE: refusing account-registry refresh — {block}"
            )));
        }
        // One registry gist per writer/machine on the account: fetch
        // every readable document and MERGE (freshest beacon per
        // peer_id; temp-scoped beacons ignored with a counted, loud
        // line — see merge_registry_documents). Identity mismatches
        // (e.g. a stale gist from a previous account) are skipped by
        // the merge, not surfaced as errors.
        let entries = self.list_registry_gists().await?;
        // The list is the whole set: a gist no longer on it (deleted, gc'd) leaves the cache.
        self.read_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id, _| entries.iter().any(|e| &e.id == id));
        let mut documents = Vec::with_capacity(entries.len());
        for entry in &entries {
            if let Some(document) = self.fetch_gist_document(entry).await? {
                documents.push(document);
            }
        }
        let outcome = merge_registry_documents(documents, mesh_identity);
        if outcome.ignored_temp_beacons > 0 {
            StderrJsonDiagnosticSink.emit(
                DiagnosticEvent::warn(
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::AccountRegistryTempBeaconsIgnored,
                    "account-registry reader-merge ignored temp-scoped beacon(s): phantom \
                     hermetic-test peers are never enrolled or dialed (card d793c242)",
                )
                .with_field("ignored_count", outcome.ignored_temp_beacons),
            );
        }
        // Freshness pass: even the freshest beacon per peer can be
        // ancient (its publisher died; the gist was never cleaned).
        // Prune those before enrol so we never dial a route we already
        // know is dead — the stale-route orphan path.
        let Some(mut document) = outcome.document else {
            return Ok(None);
        };
        let now_ms = time::now_ms().map_err(|error| {
            AccountRegistryError::Adapter(format!("system clock before unix epoch: {error}"))
        })?;
        let pruned = prune_stale_peers(&mut document.peers, now_ms, DEFAULT_PEER_FRESHNESS_TTL_MS);
        if pruned > 0 {
            StderrJsonDiagnosticSink.emit(
                DiagnosticEvent::warn(
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::AccountRegistryStaleBeaconsPruned,
                    "account-registry reader-merge pruned stale peer beacon(s): the freshest \
                     beacon for each was older than the freshness TTL — dead routes, never enrolled",
                )
                .with_field("pruned_count", pruned)
                .with_field("ttl_ms", DEFAULT_PEER_FRESHNESS_TTL_MS),
            );
        }
        Ok(Some(document))
    }

    async fn account_login(&self) -> Result<Option<String>, AccountRegistryError> {
        self.gists
            .account_login()
            .await
            .map(Some)
            .map_err(AccountRegistryError::from)
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
