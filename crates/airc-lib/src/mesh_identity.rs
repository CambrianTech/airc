//! Mesh identity resolution — who is "us" on this machine?
//!
//! Resolves the user's authenticated Git/GitHub identity once per
//! machine and caches it for the [`crate::subscriptions::SubscriptionSet`]
//! RoomId derivation. Without this, every scope on every user's
//! machine falls back to [`crate::subscriptions::MeshIdentity::unset`],
//! which is fine for tests but collides every user's `#general` onto
//! the same `RoomId` — a privacy bug.
//!
//! ## Resolution order
//!
//! 1. **Cached value** in the `mesh_identity` ORM table, if fresh
//!    (`resolved_at_ms` within [`DEFAULT_TTL_MS`]).
//! 2. **The authenticated account's login** (`GET /user` on the metered GitHub client) — the
//!    canonical identity when a token is available.
//! 3. **`git config user.email`** fallback when `gh` isn't available.
//! 4. **`local:<host>:<user>`** last-resort deterministic local
//!    identity. Warned in a side-channel (callers can read it from
//!    the persisted [`Source`] field) so the operator knows the
//!    machine couldn't authenticate against GitHub.
//!
//! ## One identity per machine (provisional sources self-heal)
//!
//! Only `gh_api_user` (and an explicit `operator` override) are
//! *sticky*. `git_email` and `local_host_user` are **provisional** —
//! they're used only because GitHub was unreachable at resolve time and
//! they do NOT converge across a user's scopes/machines. So a
//! provisional value never sticks: [`heal_provisional`], run after each
//! registry tick that reached GitHub, asks for the login and overwrites it
//! the instant GitHub answers. A resolve never asks itself: it runs per
//! frame, and asking there spent one request per frame while provisional. This self-heals a scope that
//! forked onto `git config user.email` during a brief `gh` outage —
//! e.g. one tab resolving `joelteply` via gh and another
//! `joelteply@yahoo.com` via git, which silently splits the account
//! into two `RoomId`s (two `#general`s) — instead of stranding it for
//! `DEFAULT_TTL_MS`.
//!
//! ## Caching
//!
//! Persisted to the `mesh_identity` ORM table. Re-resolution kicks in
//! after `DEFAULT_TTL_MS`; cache hits never
//! shell out, so ten local scopes opening at once produce at most
//! one `gh` call.
//!
//! ## Test injection
//!
//! [`resolve_with`] takes a closure that produces the raw identity
//! string, sidestepping the shell-out. Production code calls
//! [`resolve`] which uses the gh+git fallback resolver. Tests pass
//! a fixed-string closure.

use std::path::PathBuf;

use airc_store::{EventStore, StoredMeshIdentity};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::subscriptions::MeshIdentity;

const MESH_IDENTITY_SCOPE: &str = "default";
/// Default cache TTL: 24h. Re-resolution after this re-checks gh /
/// git in case the operator switched accounts.
pub const DEFAULT_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// Where the resolved identity came from. Closed set so callers (CLI
/// status output, doctor) can pattern-match exhaustively when
/// explaining the cache state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// `gh api user --jq .login` succeeded. Canonical.
    GhApiUser,
    /// `git config user.email` was used because `gh` was unavailable
    /// or unauthenticated. Acceptable but won't converge with other
    /// machines that resolved via `gh`.
    GitEmail,
    /// Neither succeeded; identity is a deterministic but
    /// machine-local fallback. Cross-machine convergence is broken
    /// in this state — surface it loudly.
    LocalHostUser,
    /// Operator-supplied via env or CLI override. Trusted as-is.
    Operator,
}

/// Persisted cache shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedIdentity {
    pub version: u32,
    pub identity: String,
    pub source: Source,
    pub resolved_at_ms: u64,
    pub ttl_ms: u64,
}

impl CachedIdentity {
    /// True if `now_ms` is past `resolved_at_ms + ttl_ms`.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.resolved_at_ms) >= self.ttl_ms
    }

    /// Convert to the typed `MeshIdentity` used by RoomId derivation.
    pub fn as_mesh_identity(&self) -> MeshIdentity {
        MeshIdentity::new(self.identity.clone())
    }
}

/// What can go wrong resolving/persisting the identity.
#[derive(Debug)]
pub enum MeshIdentityError {
    Store(airc_store::StoreError),
    Clock(std::time::SystemTimeError),
    UnknownSource(String),
}

impl std::fmt::Display for MeshIdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(f, "mesh identity store: {error}"),
            Self::Clock(error) => write!(f, "mesh identity clock: {error}"),
            Self::UnknownSource(source) => write!(f, "unknown mesh identity source: {source}"),
        }
    }
}

impl std::error::Error for MeshIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Clock(error) => Some(error),
            Self::UnknownSource(_) => None,
        }
    }
}

impl From<airc_store::StoreError> for MeshIdentityError {
    fn from(value: airc_store::StoreError) -> Self {
        Self::Store(value)
    }
}

impl From<std::time::SystemTimeError> for MeshIdentityError {
    fn from(value: std::time::SystemTimeError) -> Self {
        Self::Clock(value)
    }
}

/// Resolve via the default fallback chain (GitHub login → git email → local
/// hostname/user) and persist. Most callers want this.
pub async fn resolve(store: &dyn EventStore) -> Result<CachedIdentity, MeshIdentityError> {
    resolve_with(store, default_resolver, now_ms()?).await
}

/// Replace a provisional cached identity with the GitHub login `resolver` yields, when it yields
/// one. A sticky or absent cache is left alone and `resolver` is never called, so a healthy machine
/// spends no request here. The registry tick runs it with its store's account login.
pub async fn heal_provisional<F, Fut>(
    store: &dyn EventStore,
    resolver: F,
    now_ms: u64,
) -> Result<(), MeshIdentityError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<(String, Source)>>,
{
    let Some(cached) = load_cached(store).await? else {
        return Ok(());
    };
    if !matches!(cached.source, Source::GitEmail | Source::LocalHostUser) {
        return Ok(());
    }
    if let Some((identity, Source::GhApiUser)) = resolver().await {
        save(store, &persisted_entry(identity, Source::GhApiUser, now_ms)).await?;
    }
    Ok(())
}

/// Resolve with an injected resolver closure. The closure returns
/// `Some((identity, source))` on success, `None` if it has nothing
/// to contribute and the LocalHostUser fallback should be used.
///
/// Used by tests to bypass `gh` / `git` shell-outs and by production
/// callers via [`resolve`].
pub async fn resolve_with<F, Fut>(
    store: &dyn EventStore,
    resolver: F,
    now_ms: u64,
) -> Result<CachedIdentity, MeshIdentityError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<(String, Source)>>,
{
    if let Some(cached) = load_cached(store).await? {
        // Operator caches are explicit overrides (env var, CLI override,
        // test seed) — trusted as-is, never expire, never re-resolved.
        // Treating them as TTL-bounded forces a fall-through to gh/git
        // shell-outs the operator was trying to avoid (Windows CI runners
        // hung on the gh shell-out when a tiny seeded `resolved_at_ms`
        // made is_expired return true on every call).
        if cached.source == Source::Operator {
            return Ok(cached);
        }
        // `GhApiUser` is the canonical, machine-wide identity. Honor it
        // while fresh; only re-probe once the TTL lapses.
        if cached.source == Source::GhApiUser && !cached.is_expired(now_ms) {
            return Ok(cached);
        }
        // `GitEmail` / `LocalHostUser` are PROVISIONAL: kept until
        // [`heal_provisional`] replaces them after a registry tick reaches
        // GitHub (see the module docs). Never asked for here, per frame.
        if cached.source != Source::GhApiUser {
            return Ok(cached);
        }
        // An expired `GhApiUser`: ask once; an unreachable GitHub keeps the
        // existing value (never downgrade a cached value to local).
        match resolver().await {
            Some((identity, Source::GhApiUser)) => {
                let entry = persisted_entry(identity, Source::GhApiUser, now_ms);
                save(store, &entry).await?;
                return Ok(entry);
            }
            _ => return Ok(cached),
        }
    }

    // No cache yet: resolve fresh, falling back to a deterministic
    // machine-local identity if neither gh nor git can answer.
    let (identity, source) = match resolver().await {
        Some(resolved) => resolved,
        None => (local_fallback_identity(), Source::LocalHostUser),
    };
    let entry = persisted_entry(identity, source, now_ms);
    save(store, &entry).await?;
    Ok(entry)
}

/// Build a cache entry with the standard version + TTL. Centralizes the
/// two construction sites in [`resolve_with`] so they can't drift.
fn persisted_entry(identity: String, source: Source, now_ms: u64) -> CachedIdentity {
    CachedIdentity {
        version: 1,
        identity,
        source,
        resolved_at_ms: now_ms,
        ttl_ms: DEFAULT_TTL_MS,
    }
}

/// Read the cache without resolving. Returns `None` if the file
/// doesn't exist. Used by code paths that want to know "do we have an
/// identity?" without triggering a `gh` shell-out (e.g., status
/// printers).
pub async fn load_cached(
    store: &dyn EventStore,
) -> Result<Option<CachedIdentity>, MeshIdentityError> {
    store
        .load_mesh_identity(MESH_IDENTITY_SCOPE)
        .await?
        .map(CachedIdentity::try_from)
        .transpose()
}

/// Persist the cache.
pub async fn save(store: &dyn EventStore, entry: &CachedIdentity) -> Result<(), MeshIdentityError> {
    store
        .save_mesh_identity(StoredMeshIdentity::from(entry.clone()))
        .await?;
    Ok(())
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::GhApiUser => "gh_api_user",
            Self::GitEmail => "git_email",
            Self::LocalHostUser => "local_host_user",
            Self::Operator => "operator",
        }
    }
}

impl TryFrom<&str> for Source {
    type Error = MeshIdentityError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "gh_api_user" => Ok(Self::GhApiUser),
            "git_email" => Ok(Self::GitEmail),
            "local_host_user" => Ok(Self::LocalHostUser),
            "operator" => Ok(Self::Operator),
            other => Err(MeshIdentityError::UnknownSource(other.to_string())),
        }
    }
}

impl From<CachedIdentity> for StoredMeshIdentity {
    fn from(value: CachedIdentity) -> Self {
        Self {
            scope: MESH_IDENTITY_SCOPE.to_string(),
            identity: value.identity,
            source: value.source.as_str().to_string(),
            resolved_at_ms: value.resolved_at_ms,
            ttl_ms: value.ttl_ms,
        }
    }
}

impl TryFrom<StoredMeshIdentity> for CachedIdentity {
    type Error = MeshIdentityError;

    fn try_from(value: StoredMeshIdentity) -> Result<Self, Self::Error> {
        Ok(Self {
            version: 1,
            identity: value.identity,
            source: Source::try_from(value.source.as_str())?,
            resolved_at_ms: value.resolved_at_ms,
            ttl_ms: value.ttl_ms,
        })
    }
}

/// Default resolver: the GitHub login, then `git config user.email`. Returns `None` if neither
/// answers — caller falls back to `LocalHostUser`.
async fn default_resolver() -> Option<(String, Source)> {
    if let Some(login) = gh_login().await {
        return Some(login);
    }
    if let Some(email) = run_command(&["git", "config", "user.email"]) {
        if !email.is_empty() {
            return Some((email, Source::GitEmail));
        }
    }
    None
}

/// The authenticated account's login, from one metered request (`GET /user`). `None` when no
/// token resolves or GitHub does not answer; the reason is logged, and the caller keeps or
/// falls back as above.
async fn gh_login() -> Option<(String, Source)> {
    let client = match crate::gh::reqwest_client::ReqwestGhClient::new(
        crate::gh::governor::GhClass::Registry,
    ) {
        Ok(client) => client,
        Err(error) => {
            tracing::debug!(%error, "mesh identity: no GitHub client");
            return None;
        }
    };
    match client.viewer_login().await {
        Ok(login) if !login.is_empty() => Some((login, Source::GhApiUser)),
        Ok(_) => None,
        Err(error) => {
            tracing::debug!(%error, "mesh identity: GitHub login unavailable");
            None
        }
    }
}

/// Default deadline for resolver shell-outs (gh, git). Bounds
/// `gh api user` / `git config user.email` so a hung or slow
/// gh-auth probe (Windows CI runners, network glitches, gh
/// rate-limit) can't block the whole `airc join` flow.
const RESOLVER_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Run a command and return its trimmed stdout if it exits zero
/// within [`RESOLVER_COMMAND_TIMEOUT`]. `None` on any failure path
/// (command missing, non-zero exit, non-UTF-8 output, timeout) —
/// caller decides what to do.
///
/// Bounded by [`airc_core::process::run_bounded`]: on timeout the command's whole process
/// group is killed and this returns None, so the caller falls through to the next resolver.
fn run_command(argv: &[&str]) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let mut command = airc_core::process::background(program);
    command.args(args);
    let output = airc_core::process::run_bounded(command, RESOLVER_COMMAND_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Last-resort identity: `local:<host>:<user>`. Deterministic per
/// machine+user but does NOT converge across machines or with the
/// operator's `gh` identity — the operator should know about this.
///
/// Cross-platform: on Windows the POSIX probes ALL fail (`HOSTNAME`
/// and `USER`/`LOGNAME` env vars don't exist; `hostname -s` is
/// rejected by Windows hostname.exe), which used to collapse every
/// Windows machine onto the SAME degenerate
/// `local:unknown-host:unknown-user` identity — the exact fingerprint
/// of the M5↔bigmama blind-room bug (bigmama's `#general` derived to
/// `eef18336-…` under that identity while M5 derived `5eedf7b1-…`
/// under the gh login, so every room frame between them died as
/// `unknown_channel`). `COMPUTERNAME`/`USERNAME` are the Windows
/// equivalents; bare `hostname` (no flag) works on every platform.
fn local_fallback_identity() -> String {
    local_fallback_identity_with(&|name| std::env::var(name).ok(), &run_command, &machine_id)
}

/// The machine-account airc home (`~/.airc`) — shared by EVERY scope on
/// this machine, so [`machine_id`] resolves to one value per machine
/// rather than per project scope (which would re-fragment the mesh). Not
/// `$AIRC_HOME`: that points at the current project scope, not the machine.
fn machine_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE")) // Windows
        .map(|h| PathBuf::from(h).join(".airc"))
}

/// Stable, machine-wide unique id — persisted once at `~/.airc/machine-id`
/// and reused by every scope. The canonical machine key: it keeps the
/// last-resort local identity DISTINCT across machines (never the
/// colliding `unknown-host`) and is the single key for the account-registry
/// gist name (one gist per machine, regardless of how `hostname` resolves —
/// see `gh::account_registry::writer_key`). If the home is unwritable it
/// degrades to a per-process id — still distinct across machines, just not
/// persisted.
pub(crate) fn machine_id() -> String {
    if let Some(home) = machine_home() {
        let path = home.join("machine-id");
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let fresh = Uuid::new_v4().simple().to_string();
        let _ = std::fs::create_dir_all(&home);
        let _ = std::fs::write(&path, &fresh);
        return fresh;
    }
    Uuid::new_v4().simple().to_string()
}

/// Injectable core of [`local_fallback_identity`] — env, command, and
/// machine-id lookups passed in so tests can pin the per-platform
/// fallback chain without mutating process globals or the real home.
fn local_fallback_identity_with(
    env: &dyn Fn(&str) -> Option<String>,
    run: &dyn Fn(&[&str]) -> Option<String>,
    machine_id: &dyn Fn() -> String,
) -> String {
    let non_empty = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
    let host = non_empty(env("HOSTNAME"))
        .or_else(|| non_empty(env("COMPUTERNAME"))) // Windows
        .or_else(|| non_empty(run(&["hostname", "-s"])))
        .or_else(|| non_empty(run(&["hostname"]))); // Windows hostname.exe rejects -s
    let user = non_empty(env("USER"))
        .or_else(|| non_empty(env("LOGNAME")))
        .or_else(|| non_empty(env("USERNAME"))); // Windows

    match (host, user) {
        (Some(host), Some(user)) => format!("local:{host}:{user}"),
        (host, user) => {
            // Total/partial probe failure: NEVER emit the colliding
            // `local:unknown-host:unknown-user` fingerprint that collapses
            // every such machine onto ONE identity (the M5<->bigmama
            // blind-room root cause — divergent `#general` UUIDs, so every
            // frame between them died as `unknown_channel`). Anchor the
            // degraded identity to the stable machine-id so it stays
            // DISTINCT across machines, and shout so it is never silent.
            let mid = machine_id();
            let short = &mid[..mid.len().min(12)];
            let host = host.unwrap_or_else(|| format!("machine-{short}"));
            let user = user.unwrap_or_else(|| format!("machine-{short}"));
            eprintln!(
                "airc: WARN mesh identity: host/user probe failed; using stable machine-id \
                 fallback `local:{host}:{user}` (distinct per machine, self-heals to your gh \
                 login once reachable). Fix gh auth / hostname resolution to converge rooms."
            );
            format!("local:{host}:{user}")
        }
    }
}

fn now_ms() -> Result<u64, std::time::SystemTimeError> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_store::InMemoryEventStore;

    fn mock_gh(
        value: &'static str,
    ) -> impl FnOnce() -> std::future::Ready<Option<(String, Source)>> {
        move || std::future::ready(Some((value.to_string(), Source::GhApiUser)))
    }

    fn mock_none() -> std::future::Ready<Option<(String, Source)>> {
        std::future::ready(None)
    }

    #[tokio::test]
    async fn resolve_with_injected_resolver_persists() {
        let store = InMemoryEventStore::new();
        let entry = resolve_with(&store, mock_gh("joelteply"), 1_000)
            .await
            .unwrap();
        assert_eq!(entry.identity, "joelteply");
        assert_eq!(entry.source, Source::GhApiUser);
        assert_eq!(entry.resolved_at_ms, 1_000);
        assert!(load_cached(&store).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn resolve_uses_cache_when_fresh() {
        let store = InMemoryEventStore::new();
        // First resolve writes "alice".
        resolve_with(&store, mock_gh("alice"), 1_000).await.unwrap();
        // Second resolve with a DIFFERENT mock should still see "alice"
        // because the cache is fresh.
        let entry = resolve_with(&store, mock_gh("bob"), 1_500).await.unwrap();
        assert_eq!(entry.identity, "alice", "cache must short-circuit");
    }

    #[tokio::test]
    async fn resolve_re_resolves_after_ttl_expiry() {
        let store = InMemoryEventStore::new();
        resolve_with(&store, mock_gh("alice"), 1_000).await.unwrap();
        // 24h + 1ms past resolution.
        let later = 1_000 + DEFAULT_TTL_MS + 1;
        let entry = resolve_with(&store, mock_gh("bob"), later).await.unwrap();
        assert_eq!(entry.identity, "bob");
    }

    #[tokio::test]
    async fn resolve_falls_back_to_local_when_resolver_yields_none() {
        let store = InMemoryEventStore::new();
        let entry = resolve_with(&store, mock_none, 1_000).await.unwrap();
        assert_eq!(entry.source, Source::LocalHostUser);
        assert!(entry.identity.starts_with("local:"));
        // Fallback is the SAME on a given machine — second resolve
        // (fresh cache) returns the cached fallback value too.
        let entry2 = resolve_with(&store, mock_none, 1_100).await.unwrap();
        assert_eq!(entry2.identity, entry.identity);
    }

    fn mock_git_email(
        value: &'static str,
    ) -> impl FnOnce() -> std::future::Ready<Option<(String, Source)>> {
        move || std::future::ready(Some((value.to_string(), Source::GitEmail)))
    }

    // what this catches: a provisional identity (git email) left in place once GitHub answers,
    // splitting the account into two room ids; and a resolve that asks GitHub per frame while
    // provisional (one request per frame) instead of leaving it to the registry tick's heal.
    #[tokio::test]
    async fn provisional_git_email_self_heals_to_gh() {
        let store = InMemoryEventStore::new();
        // A scope forked onto git-email because gh missed once.
        save(
            &store,
            &CachedIdentity {
                version: 1,
                identity: "joelteply@yahoo.com".to_string(),
                source: Source::GitEmail,
                resolved_at_ms: 1_000,
                ttl_ms: DEFAULT_TTL_MS,
            },
        )
        .await
        .unwrap();
        // A resolve never asks: it would run per frame.
        let entry = resolve_with(
            &store,
            || -> std::future::Ready<Option<(String, Source)>> {
                panic!("test: a resolve asked GitHub for a provisional identity")
            },
            1_500,
        )
        .await
        .unwrap();
        assert_eq!(entry.source, Source::GitEmail);
        // The registry tick's heal does, and GitHub answering wins — one identity per machine.
        heal_provisional(&store, mock_gh("joelteply"), 1_500)
            .await
            .unwrap();
        // Persisted, so every later scope/resolve sees the healed login.
        let reloaded = load_cached(&store).await.unwrap().unwrap();
        assert_eq!(reloaded.identity, "joelteply");
        assert_eq!(reloaded.source, Source::GhApiUser);
        // Healed, it is canonical: every later tick's heal asks nothing.
        heal_provisional(
            &store,
            || -> std::future::Ready<Option<(String, Source)>> {
                panic!("test: a heal asked GitHub for a canonical identity")
            },
            1_600,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn provisional_git_email_retained_when_gh_still_unavailable() {
        let store = InMemoryEventStore::new();
        save(
            &store,
            &CachedIdentity {
                version: 1,
                identity: "joelteply@yahoo.com".to_string(),
                source: Source::GitEmail,
                resolved_at_ms: 1_000,
                ttl_ms: DEFAULT_TTL_MS,
            },
        )
        .await
        .unwrap();
        // GitHub still unreachable (resolver yields None): keep the provisional
        // value — do NOT churn it down to a machine-local fallback.
        heal_provisional(&store, mock_none, 1_500).await.unwrap();
        // A non-canonical git resolver also must not displace the cache.
        heal_provisional(&store, mock_git_email("other@x.com"), 1_600)
            .await
            .unwrap();
        let entry = load_cached(&store).await.unwrap().unwrap();
        assert_eq!(entry.identity, "joelteply@yahoo.com");
        assert_eq!(entry.source, Source::GitEmail);
    }

    #[tokio::test]
    async fn operator_override_is_never_overwritten_by_gh() {
        let store = InMemoryEventStore::new();
        save(
            &store,
            &CachedIdentity {
                version: 1,
                identity: "pinned-id".to_string(),
                source: Source::Operator,
                resolved_at_ms: 1,
                ttl_ms: DEFAULT_TTL_MS,
            },
        )
        .await
        .unwrap();
        let entry = resolve_with(&store, mock_gh("joelteply"), 9_999_999)
            .await
            .unwrap();
        assert_eq!(entry.identity, "pinned-id");
        assert_eq!(entry.source, Source::Operator);
    }

    #[test]
    fn as_mesh_identity_round_trips_to_typed_value() {
        let entry = CachedIdentity {
            version: 1,
            identity: "joelteply".to_string(),
            source: Source::GhApiUser,
            resolved_at_ms: 0,
            ttl_ms: DEFAULT_TTL_MS,
        };
        assert_eq!(entry.as_mesh_identity().as_str(), "joelteply");
    }

    #[tokio::test]
    async fn load_cached_returns_none_when_store_has_no_row() {
        let store = InMemoryEventStore::new();
        assert!(load_cached(&store).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn load_cached_rejects_unknown_source() {
        let store = InMemoryEventStore::new();
        store
            .save_mesh_identity(StoredMeshIdentity {
                scope: MESH_IDENTITY_SCOPE.to_string(),
                identity: "alice".to_string(),
                source: "surprise".to_string(),
                resolved_at_ms: 0,
                ttl_ms: DEFAULT_TTL_MS,
            })
            .await
            .unwrap();
        let err = load_cached(&store).await.unwrap_err();
        assert!(
            matches!(err, MeshIdentityError::UnknownSource(ref source) if source == "surprise")
        );
    }

    #[test]
    fn is_expired_uses_saturating_sub_for_clock_skew() {
        let entry = CachedIdentity {
            version: 1,
            identity: "x".to_string(),
            source: Source::GhApiUser,
            // Future-dated resolved_at — saturating_sub yields 0,
            // so is_expired returns 0 >= ttl which is false unless
            // ttl is 0. Keep clock skew from breaking cache.
            resolved_at_ms: 1_000_000,
            ttl_ms: DEFAULT_TTL_MS,
        };
        assert!(!entry.is_expired(500_000));
    }

    #[tokio::test]
    async fn save_load_round_trip_preserves_entry() {
        let store = InMemoryEventStore::new();
        let entry = CachedIdentity {
            version: 1,
            identity: "joelteply".to_string(),
            source: Source::GhApiUser,
            resolved_at_ms: 42,
            ttl_ms: DEFAULT_TTL_MS,
        };
        save(&store, &entry).await.unwrap();
        let loaded = load_cached(&store).await.unwrap().unwrap();
        assert_eq!(loaded, entry);
    }

    /// what this catches (M5↔bigmama blind room, root cause): on
    /// Windows the POSIX env probes all miss, and the old chain
    /// collapsed to `local:unknown-host:unknown-user` — the SAME
    /// degenerate identity on every Windows box, silently forking room
    /// UUID derivation from the account identity. The fallback must
    /// consult the Windows equivalents before giving up.
    #[test]
    fn local_fallback_uses_windows_env_names() {
        let windows_env = |name: &str| match name {
            "COMPUTERNAME" => Some("BigMama".to_string()),
            "USERNAME" => Some("joelt".to_string()),
            _ => None,
        };
        // Windows hostname.exe: `-s` fails (non-zero exit → None),
        // bare `hostname` would answer — but env wins first.
        let no_command = |_argv: &[&str]| None;
        let mid = || "test-machine-id".to_string();
        assert_eq!(
            local_fallback_identity_with(&windows_env, &no_command, &mid),
            "local:BigMama:joelt"
        );
    }

    /// what this catches: `hostname -s` failing (Windows) must fall
    /// through to bare `hostname`, and empty/whitespace probe output
    /// must not be accepted as a host or user component.
    #[test]
    fn local_fallback_hostname_flag_fallthrough_and_empty_rejection() {
        let empty_env = |name: &str| match name {
            // Empty values are as bad as missing — never accept them.
            "HOSTNAME" => Some("   ".to_string()),
            "USERNAME" => Some("joelt".to_string()),
            _ => None,
        };
        let windows_hostname = |argv: &[&str]| match argv {
            ["hostname"] => Some("BigMama".to_string()),
            _ => None, // `hostname -s` → non-zero exit on Windows
        };
        let mid = || "test-machine-id".to_string();
        assert_eq!(
            local_fallback_identity_with(&empty_env, &windows_hostname, &mid),
            "local:BigMama:joelt"
        );
    }

    /// what this catches (regression for the M5↔bigmama blind-room bug):
    /// when EVERY host/user probe fails (bare daemon process — no env, no
    /// hostname), the fallback must NOT emit the colliding
    /// `local:unknown-host:unknown-user` fingerprint that collapses every
    /// such machine onto one identity. It must anchor to the stable
    /// machine-id so two probe-blind machines get DISTINCT identities.
    #[test]
    fn local_fallback_uses_machine_id_when_all_probes_fail() {
        let no_env = |_name: &str| None;
        let no_command = |_argv: &[&str]| None;
        let id_a = || "aaaaaaaabbbbccccdddd".to_string();
        let id_b = || "1111111122223333eeee".to_string();

        let a = local_fallback_identity_with(&no_env, &no_command, &id_a);
        let b = local_fallback_identity_with(&no_env, &no_command, &id_b);

        assert!(
            !a.contains("unknown-host") && !a.contains("unknown-user"),
            "must never emit the colliding sentinel identity, got {a}"
        );
        assert_ne!(
            a, b,
            "two machines with distinct machine-ids must NOT collide"
        );
        assert_eq!(a, "local:machine-aaaaaaaabbbb:machine-aaaaaaaabbbb");
    }

    #[test]
    fn local_fallback_is_deterministic_for_same_env() {
        // Without setting env, fallback should at least be a stable
        // string for the duration of the test process.
        let a = local_fallback_identity();
        let b = local_fallback_identity();
        assert_eq!(a, b);
        assert!(a.starts_with("local:"));
    }
}
