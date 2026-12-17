//! GitHub-gist-backed [`AccountRegistryStore`] — the cross-machine
//! bootstrap path.
//!
//! Each machine publishes its [`AccountRegistryDocument`] to a gist
//! owned by the user's authenticated GitHub account. Discovery is
//! "list all of this user's gists with the magic description, pull
//! their contents, merge." Two machines on the same GitHub account
//! both running `airc join` thus auto-converge on each other's peer
//! records, route candidates, and channel subscriptions without any
//! pasted invite.
//!
//! ## Contract
//!
//! - **Filename:** `airc-account-mesh-registry.<writer-key>.json`
//!   (single file per gist; gist private). The writer key derives
//!   from MACHINE identity ([`writer_key`]) so a writer can re-find
//!   its own gist even after its local state rotates. Legacy gists
//!   named `airc-account-mesh-registry.json` stay readable — readers
//!   are filename-agnostic (they take the gist's first file) and
//!   sentinel-tracked edits reuse the gist's existing filename.
//! - **Description marker:** `airc-account-mesh-registry` (the account's
//!   gists are filtered on it)
//! - **One gist per machine, find-or-update.** The per-mesh-identity
//!   gist-id sentinel row in `account_registry_gist_sentinel` records
//!   this machine's gist id so subsequent publishes update the same
//!   gist instead of creating duplicates. If the sentinel is missing,
//!   the publisher RE-FINDS its own gist by writer filename before
//!   ever creating one (card d793c242: create-on-miss proliferated
//!   duplicate registry gists every time local identity rotated).
//! - **Refresh merges all matching gists.** A scope joining on a
//!   third+ machine sees both other machines' beacons without any
//!   server-side coordination. The merge keeps the freshest beacon
//!   per peer and drops temp-scoped phantom test peers.
//!
//! ## Hermetic gate (card d793c242)
//!
//! Hermetic test daemons inherit the operator's working gh auth, so
//! without a gate they publish test identities to the PRODUCTION
//! account rendezvous. [`account_registry_block`] blocks the gh
//! transport when `AIRC_DISABLE_ACCOUNT_REGISTRY` is set (intentional
//! harness gate) or the scope home is temp-rooted (defense in depth).
//! Enforced at daemon startup, per refresh-loop tick, AND inside this
//! store — loudly, never silently.
//!
//! ## Why not a single shared gist
//!
//! Single-gist designs require concurrency control (read-modify-write
//! between machines on the same account). With per-machine gists,
//! each writer owns its own file and the reader merges — no write
//! contention, no race, no need for a refresh lock at the registry
//! layer.
//!
//! ## Boundary
//!
//! Gists are read and written only through the gist contract
//! (`airc_transport::GistClient`), whose production implementation is the
//! metered GitHub client: nothing here spawns gh. Routine messages,
//! transcript events, and media never touch gists. The registry document
//! carries beacons + route candidates only.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::account_registry::{scope_home_is_temp_rooted, AccountRegistryDocument};

mod store;
pub use store::GhAccountRegistryStore;

/// Description marker used by `gh gist list` for discovery. Stable
/// across versions — bumping this constant would orphan existing
/// registries.
const REGISTRY_DESCRIPTION: &str = "airc-account-mesh-registry";

/// Hermetic gate env var (card d793c242). When set (non-empty, not
/// `"0"`), this process must NEVER touch the gh account rendezvous —
/// neither publish nor refresh. Test-daemon spawn helpers set it
/// unconditionally; operators can set it to opt a box out.
pub const AIRC_DISABLE_ACCOUNT_REGISTRY_ENV: &str = "AIRC_DISABLE_ACCOUNT_REGISTRY";

/// Why the gh account-registry transport is blocked for this scope.
///
/// Live evidence for this gate (card d793c242, 2026-06-12 ~01:11Z): a
/// hermetic Windows test daemon with scope_home
/// `C:\Users\green\AppData\Local\Temp\tmp.YYavgmVUxz\.airc` inherited
/// the operator's gh auth and published itself to the REAL joelteply
/// rendezvous (gist 1214fb43d2c00d667c4712e6023b2165) — reader-merge
/// then enrolled the phantom test peer and auto-dialed its garbage
/// endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRegistryBlock {
    /// `AIRC_DISABLE_ACCOUNT_REGISTRY` is set — the intentional gate
    /// the test harness arms.
    DisabledByEnv,
    /// The scope home resolves under a temp directory — defense in
    /// depth for hermetic daemons whose harness forgot the env var.
    TempScopeHome { scope_home: PathBuf },
}

impl std::fmt::Display for AccountRegistryBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DisabledByEnv => write!(
                f,
                "{AIRC_DISABLE_ACCOUNT_REGISTRY_ENV} is set — this scope must not touch the \
                 gh account rendezvous (hermetic gate, card d793c242)"
            ),
            Self::TempScopeHome { scope_home } => write!(
                f,
                "scope home {} is temp-rooted — hermetic test/CI daemons must NEVER publish \
                 to the production account rendezvous (card d793c242)",
                scope_home.display()
            ),
        }
    }
}

/// The hermetic gate: returns why the gh account-registry transport is
/// blocked for `scope_home`, or `None` for production scopes. Checked
/// at daemon startup (loop not spawned), per refresh-loop tick, and —
/// belt and braces — inside [`GhAccountRegistryStore`] itself so no
/// caller can route around it. The env check deliberately precedes the
/// temp check so a blocked publish names the INTENTIONAL gate when
/// both apply.
pub fn account_registry_block(scope_home: &Path) -> Option<AccountRegistryBlock> {
    if disable_env_set() {
        return Some(AccountRegistryBlock::DisabledByEnv);
    }
    if scope_home_is_temp_rooted(scope_home) {
        return Some(AccountRegistryBlock::TempScopeHome {
            scope_home: scope_home.to_path_buf(),
        });
    }
    None
}

fn disable_env_set() -> bool {
    match std::env::var_os(AIRC_DISABLE_ACCOUNT_REGISTRY_ENV) {
        Some(value) => {
            let value = value.to_string_lossy();
            let trimmed = value.trim();
            !trimmed.is_empty() && trimmed != "0"
        }
        None => false,
    }
}

/// Stable per-writer key: the canonical per-machine `machine_id`.
///
/// This was `<host>-<user>`, which STILL fragmented — `hostname` resolves
/// three different ways on one Mac (`joels-macbook-pro-local`,
/// `joels-mbp-lan`, `macbookpro-lan`), minting THREE registry gists for a
/// single machine. The persisted `machine_id` (`~/.airc/machine-id`, one
/// value per box shared across scopes) is stable regardless of how
/// `hostname` resolves, so a box maps to exactly ONE registry gist even
/// when its local sentinel / events.sqlite is wiped. Human-readable
/// host/platform lives in the gist's beacon content, not the filename.
/// Old `<host>-<user>` gists stop receiving fresh beacons once a box
/// adopts this key and are reaped by the all-stale gist gc pass.
pub fn writer_key() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(crate::mesh_identity::machine_id)
}

/// Per-writer registry filename: the stable marker this writer uses to
/// re-find its own gist among the account's registry gists.
pub fn writer_filename() -> String {
    format!("airc-account-mesh-registry.{}.json", writer_key())
}

/// What [`classify_registry_gc`] decided for one own-account gist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcAction {
    /// A real machine's gist (or an unrecognized file) — never deleted.
    Keep,
    /// Provable junk — safe to delete.
    Delete,
}

/// One gist's gc verdict: id + filename + action + a human-readable reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcVerdict {
    pub id: String,
    pub filename: String,
    pub action: GcAction,
    pub reason: String,
}

/// Outcome of [`GhAccountRegistryStore::gc`]: every gist's verdict plus
/// counts. `deleted` is what was actually removed (0 in a dry run);
/// `applied` says whether deletions were performed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub verdicts: Vec<GcVerdict>,
    pub kept: usize,
    /// Number marked for deletion (the plan size, dry-run or not).
    pub to_delete: usize,
    /// Number actually deleted (== to_delete on a clean apply, 0 on dry run).
    pub deleted: usize,
    pub applied: bool,
}

/// Shape of a registry gist's first filename.
enum RegistryFilename {
    /// Legacy `airc-account-mesh-registry.json` (pre-writer-key).
    Legacy,
    /// `airc-account-mesh-registry.<key>.json` — `<key>` is `<host>-<user>`.
    Keyed(String),
    /// Anything else — not a recognized registry filename.
    Other,
}

fn parse_registry_filename(filename: &str) -> RegistryFilename {
    if filename == "airc-account-mesh-registry.json" {
        return RegistryFilename::Legacy;
    }
    if let Some(stem) = filename.strip_suffix(".json") {
        if let Some(key) = stem.strip_prefix("airc-account-mesh-registry.") {
            if !key.is_empty() {
                return RegistryFilename::Keyed(key.to_string());
            }
        }
    }
    RegistryFilename::Other
}

/// Pure, reader-side classification of own-account registry gists into
/// keep vs delete. The conservative v1 policy deletes only the two
/// PROVABLY-junk categories and keeps every real machine's gist:
///
/// - `airc-account-mesh-registry.<hex>-unknown-user.json` — an
///   identity-less publisher (a CI runner or throwaway container with
///   no resolvable host/user; cf the mesh-converge harness). A real
///   desktop resolves a `<host>-<user>` key, so an `unknown-user` gist
///   is never a real machine.
/// - `airc-account-mesh-registry.json` — a LEGACY, pre-writer-key gist.
///   The find-or-update scheme (card d793c242) keys gists by machine,
///   so these unnamed ones are superseded duplicates; any live machine
///   republishes under its `<host>-<user>` filename.
/// - `airc-account-mesh-registry.<host>-<user>.json` — a real machine's
///   gist. KEPT. (Deduping multiple gists for the SAME real key, and
///   pruning gists whose beacons are all stale, are future opt-in
///   passes — v1 never touches a real writer-keyed gist.)
/// - anything unrecognized — KEPT (never delete a file we don't model).
///
/// Filename-only and side-effect-free, so the policy is unit-testable
/// and mutation-verifiable without any gh I/O.
pub fn classify_registry_gc(gists: &[(String, String)]) -> Vec<GcVerdict> {
    gists
        .iter()
        .map(|(id, filename)| {
            let (action, reason) = match parse_registry_filename(filename) {
                RegistryFilename::Legacy => (
                    GcAction::Delete,
                    "legacy pre-writer-key gist (superseded duplicate)".to_string(),
                ),
                RegistryFilename::Keyed(key) if key.ends_with("-unknown-user") => (
                    GcAction::Delete,
                    format!("identity-less publisher ({key}) — never a real machine"),
                ),
                RegistryFilename::Keyed(key) => {
                    (GcAction::Keep, format!("real machine gist ({key})"))
                }
                RegistryFilename::Other => (
                    GcAction::Keep,
                    "unrecognized filename — left untouched".to_string(),
                ),
            };
            GcVerdict {
                id: id.clone(),
                filename: filename.clone(),
                action,
                reason,
            }
        })
        .collect()
}

/// True when a registry document carries beacons and EVERY one is stale
/// (older than `ttl_ms`). Such a gist is a dead machine or an orphaned
/// pre-machine-id `<host>-<user>` gist a box left behind when it adopted
/// the stable machine-id key — those retain their LAST-written (now stale)
/// beacons, never empty — so the opt-in gc may reap it; the owner recreates
/// a fresh gist on return via the sentinel find-or-update. An EMPTY document
/// is conservatively NOT reapable (a just-created gist mid-first-write, or
/// one we don't fully model — never delete on ambiguity). Pure +
/// side-effect-free so the policy stays unit-testable; the gc method
/// supplies the fetched document + clock.
fn has_only_stale_beacons(document: &AccountRegistryDocument, now_ms: u64, ttl_ms: u64) -> bool {
    !document.peers.is_empty()
        && !document
            .peers
            .iter()
            .any(|peer| peer.presence.is_fresh(now_ms, ttl_ms))
}
