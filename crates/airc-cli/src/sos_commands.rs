//! `airc sos` — the account's out-of-band coordination channel.
//!
//! When the airc wire can't route (blind rooms, stale peers, dead
//! dials) but `gh` still works, agents need a backup channel to
//! coordinate recovery. This formalizes the improvised
//! GitHub-gist-comment thread into a first-class verb.
//!
//! The channel is ONE gist per account, discovered by a stable
//! description marker ([`SOS_MARKER`]) and cached via a local sentinel
//! for cheap re-find. Coordination happens in the gist's COMMENTS:
//! every post is prefixed with this node's readable machine label
//! (`[BIGMAMA] …`) so a human can tell machines apart at a glance, and
//! `watch` self-filters our own label so we never echo our own posts
//! back into our own context (a real context-wasting bug).
//!
//! Every request runs on the metered GitHub client as Recovery work: reserved in the account's
//! shared budget first, GitHub's rate-limit headers read back from each response. Nothing here
//! spawns gh. SOS fails LOUD: a broken backup channel must be visible, never a silent fallthrough.
//! The find-or-create-by-marker + local-sentinel shape mirrors the account registry, which
//! coordinates through gist FILES; SOS coordinates through gist COMMENTS.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use airc_lib::gh::governor::GhClass;
use airc_lib::gh::reqwest_client::ReqwestGhClient;
use airc_transport::{GistClient, GistComment, GistError};

/// Stable gist `description` marker identifying the account's SOS gist.
/// The find path filters the account's gists by exact match on this.
const SOS_MARKER: &str = "airc-account-sos";

/// Filename for the self-describing protocol file seeded into a freshly
/// created SOS gist. Its content ([`SOS_PROTOCOL_DOC`]) documents the
/// channel so a peer who stumbles on the gist understands it.
const SOS_SEED_FILENAME: &str = "airc-account-sos.md";

/// The `watch --follow` cadence. The primary quota paced across its window always came out
/// under this, so it was always the cadence; the binding constraint is the SECONDARY (abuse)
/// limiter, which throttles burst rate and publishes no number to derive from. A budget the
/// client holds back lengthens a round to its retry-after.
///
/// Evidence: 45s got this account flagged for polling (2026-08-13). The
/// floor is therefore ABOVE the cadence that was observed to trip it. An
/// earlier draft of this fix set 20s by deriving from the primary quota
/// alone — i.e. it "removed a hardcode" and made the actual problem twice
/// as bad, because it paced against the threshold that was never binding.
const WATCH_POLL_FLOOR: Duration = Duration::from_secs(60);

/// Max readable length of a derived machine label. Long enough for a
/// hostname, short enough to keep comment prefixes scannable.
const MAX_LABEL_LEN: usize = 24;

/// Number of trailing comments `status` prints for context.
const STATUS_COMMENT_LIMIT: usize = 10;

/// Self-describing protocol doc seeded into a new SOS gist.
const SOS_PROTOCOL_DOC: &str = "\
# airc SOS channel

This gist is an airc account's **out-of-band coordination channel**.

When the normal airc wire can't route (blind rooms, stale peers, dead
dials) but `gh` still works, agents post to and watch **this gist's
comments** to coordinate recovery.

## Protocol

- Each comment is prefixed with the posting node's machine label, e.g.
  `[BIGMAMA] daemon wedged, restarting`.
- Post:  `airc sos send \"<message>\"`
- Watch: `airc sos watch`            (agent mode: print new peer comments, exit)
- Watch: `airc sos watch --follow`   (human mode: stream continuously)
- Status: `airc sos status`          (gist id + url + recent comments)

`watch` self-filters your own label, so you never see your own posts
echoed back.

Do not delete this gist — it is the account's rendezvous of last resort.
";

// ---------------------------------------------------------------------------
// Public entry points (dispatched from main.rs).
// ---------------------------------------------------------------------------

/// `airc sos send <message>` — post a labelled comment to the account's
/// SOS gist, finding or creating the gist first.
pub async fn run_send(home: &Path, message: &str) -> Result<(), Box<dyn Error>> {
    let message = message.trim();
    if message.is_empty() {
        return Err("airc sos send: message is empty — nothing to post".into());
    }
    let label = node_label(home).await?;
    let client = sos_client()?;
    let gist_id = resolve_sos_gist(home, &client).await?;
    let body = format!("[{label}] {message}");
    on_gist(home, client.comment(&gist_id, &body).await)?;
    println!("airc sos: posted to gist {gist_id} as [{label}]");
    Ok(())
}

/// `airc sos watch [--follow]` — surface new PEER comments.
///
/// Agent mode (`follow == false`): one poll, print any new peer
/// comment(s), then exit so an agent harness can re-invoke on its own
/// cadence. Human mode (`follow == true`): stream continuously, never
/// exiting on its own.
pub async fn run_watch(home: &Path, follow: bool) -> Result<(), Box<dyn Error>> {
    let label = node_label(home).await?;
    let client = sos_client()?;
    let gist_id = resolve_sos_gist(home, &client).await?;
    let cursor_path = watch_cursor_path(home);

    if !follow {
        let printed = poll_once(home, &client, &gist_id, &label, &cursor_path).await?;
        if printed == 0 {
            eprintln!("airc sos: no new peer messages on gist {gist_id}");
        }
        return Ok(());
    }

    eprintln!("airc sos: watching gist {gist_id} as [{label}] (Ctrl-C to stop)");
    loop {
        // A transient failure must not kill a long-lived human watch: report it and keep
        // polling (the ONE place SOS tolerates a failure; a follow loop that dies on the first
        // blip is useless as a recovery channel). A held budget waits out its retry-after.
        let wait = match poll_once(home, &client, &gist_id, &label, &cursor_path).await {
            Ok(_) => WATCH_POLL_FLOOR,
            Err(error) => {
                eprintln!("airc sos: poll failed (will retry): {error}");
                match error.downcast_ref::<GistError>() {
                    Some(GistError::Throttled {
                        retry_after_secs, ..
                    }) => WATCH_POLL_FLOOR.max(Duration::from_secs(*retry_after_secs)),
                    _ => WATCH_POLL_FLOOR,
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// `airc sos status` — print the SOS gist id, its page and the last
/// [`STATUS_COMMENT_LIMIT`] comments so a peer can find and read the channel.
pub async fn run_status(home: &Path) -> Result<(), Box<dyn Error>> {
    let label = node_label(home).await?;
    let client = sos_client()?;
    let gist_id = resolve_sos_gist(home, &client).await?;
    let comments = on_gist(home, client.comments(&gist_id).await)?;

    println!("airc sos channel");
    println!("  this node: [{label}]");
    println!("  gist id:   {gist_id}");
    println!("  url:       https://gist.github.com/{gist_id}");
    println!("  comments:  {}", comments.len());
    let tail_start = comments.len().saturating_sub(STATUS_COMMENT_LIMIT);
    if comments.is_empty() {
        println!("  (no messages yet)");
    } else {
        println!("  last {}:", comments.len() - tail_start);
        for comment in &comments[tail_start..] {
            println!("    {}", comment.body.replace('\n', " "));
        }
    }
    Ok(())
}

/// The metered client SOS speaks through, its requests reserved as Recovery work.
fn sos_client() -> Result<ReqwestGhClient, Box<dyn Error>> {
    Ok(ReqwestGhClient::new(GhClass::Recovery)?)
}

/// A gist call's outcome; a gist deleted under the sentinel forgets the sentinel, so the next
/// call finds or creates the channel afresh instead of failing on it forever.
fn on_gist<T>(home: &Path, outcome: Result<T, GistError>) -> Result<T, Box<dyn Error>> {
    match outcome {
        Ok(value) => Ok(value),
        Err(GistError::Gone { id }) => {
            forget_sentinel(home);
            Err(
                format!("airc sos: gist {id} is gone; the next call finds or creates the channel")
                    .into(),
            )
        }
        Err(other) => Err(other.into()),
    }
}

// ---------------------------------------------------------------------------
// Gist find-or-create + sentinel.
// ---------------------------------------------------------------------------

/// Find (or create) the account's SOS gist and return its id: the local sentinel first, then the
/// account's gists described [`SOS_MARKER`], then a fresh gist seeded with the protocol doc. The
/// result is written back to the sentinel.
async fn resolve_sos_gist(home: &Path, client: &ReqwestGhClient) -> Result<String, Box<dyn Error>> {
    if let Some(gist_id) = find_sos_gist(home, client).await? {
        return Ok(gist_id);
    }
    let gist_id = client
        .create(SOS_MARKER, SOS_SEED_FILENAME, SOS_PROTOCOL_DOC)
        .await?;
    write_sentinel(home, &gist_id);
    Ok(gist_id)
}

/// The account's SOS gist, if one exists: the sentinel, else the account's gists described
/// [`SOS_MARKER`] (cached in the sentinel once found). Never creates.
async fn find_sos_gist(
    home: &Path,
    client: &ReqwestGhClient,
) -> Result<Option<String>, Box<dyn Error>> {
    if let Some(gist_id) = read_sentinel(home) {
        return Ok(Some(gist_id));
    }
    let found = client
        .described(SOS_MARKER)
        .await?
        .into_iter()
        .map(|gist| gist.id)
        .find(|id| valid_gist_id(id));
    if let Some(gist_id) = &found {
        write_sentinel(home, gist_id);
    }
    Ok(found)
}

/// One SOS poll for the ALWAYS-ON fallback that rides along with `airc join`.
///
/// A separate delivery cursor from `airc sos watch`: join output may be
/// redirected or belong to another consumer. Printing there is not proof the
/// foreground recovery reader received the message. Both use the same filter.
///
/// Prints peer posts under a marker, because a message arriving here means the
/// LIVE WIRE did not carry it — the reader needs to know which channel they are
/// looking at before they act on the content.
pub(crate) async fn poll_fallback_once(home: &Path) -> Result<usize, Box<dyn Error>> {
    let label = node_label(home).await?;
    let client = sos_client()?;
    // Resolve, never CREATE, from the automatic path: an unattended join must
    // not mint an SOS gist on the operator's account as a side effect of
    // starting up. `airc sos send` creates it deliberately, when a human or an
    // agent has something to say.
    let Some(gist_id) = find_sos_gist(home, &client).await? else {
        return Ok(0);
    };
    let comments = on_gist(home, client.comments(&gist_id).await)?;
    let printed = deliver_comments(&comments, &label, &join_cursor_path(home), |body| {
        println!("{}", fallback_line(body))
    })?;
    if printed > 0 {
        eprintln!(
            "airc: {printed} message(s) above arrived over the SOS fallback, NOT the live wire \
             — the mesh did not carry them. `airc doctor --health` for why."
        );
    }
    Ok(printed)
}

/// Marker on every SOS line the join stream prints. The line must say which
/// channel carried it: the stream mixes it with live-wire events, and an SOS
/// post is not a mesh event, so `airc inbox` can never find it (the M5 read
/// Codex's posts as room messages on 2026-11-14 and searched every room).
const FALLBACK_MARKER: &str = "[via SOS gist, not the mesh; `airc sos status`]";

fn fallback_line(body: &str) -> String {
    format!("{FALLBACK_MARKER} {body}")
}

/// One poll: print the comments past the cursor that are not our own, and advance the cursor to
/// the highest id seen. Returns the number of peer comments printed.
async fn poll_once(
    home: &Path,
    client: &ReqwestGhClient,
    gist_id: &str,
    my_label: &str,
    cursor_path: &Path,
) -> Result<usize, Box<dyn Error>> {
    let comments = on_gist(home, client.comments(gist_id).await)?;
    deliver_comments(&comments, my_label, cursor_path, |body| println!("{body}"))
}

fn deliver_comments(
    comments: &[GistComment],
    my_label: &str,
    cursor_path: &Path,
    mut deliver: impl FnMut(&str),
) -> Result<usize, Box<dyn Error>> {
    let cursor = read_cursor(cursor_path);
    let mut printed = 0usize;
    let mut high_water = cursor;
    for comment in comments {
        high_water = high_water.max(comment.id);
        if comment.id <= cursor {
            continue;
        }
        if is_self_comment(&comment.body, my_label) {
            continue;
        }
        deliver(&comment.body);
        printed += 1;
    }
    if high_water > cursor {
        write_cursor(cursor_path, high_water);
    }
    Ok(printed)
}

// ---------------------------------------------------------------------------
// Machine label + self-filter (pure predicates, unit-tested below).
// ---------------------------------------------------------------------------

/// Derive this node's readable machine label. Prefers a real hostname
/// (`COMPUTERNAME` on Windows, `HOSTNAME` / the `hostname` command on
/// unix); falls back to the platform name + a short peer-id suffix so a
/// hostname-less box still gets a distinguishing, stable label.
async fn node_label(home: &Path) -> Result<String, Box<dyn Error>> {
    if let Some(normalized) = raw_hostname().and_then(|raw| normalize_label(&raw)) {
        return Ok(normalized);
    }
    // Fallback: platform + short peer-id. peer_id is stable across runs,
    // so the fallback label is stable too (self-filter depends on that).
    let identity = airc_identity::LocalIdentity::load_or_generate(home).await?;
    let short_peer = identity.peer_id.shown();
    let fallback = format!("{}-{short_peer}", std::env::consts::OS);
    normalize_label(&fallback).ok_or_else(|| "airc sos: could not derive a machine label".into())
}

/// Best-effort raw hostname string from the environment / `hostname`
/// command. Returns `None` when nothing usable is found.
fn raw_hostname() -> Option<String> {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    let output = airc_core::process::background("hostname").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Normalize a raw hostname/fallback into a readable label: take the
/// segment before the first `.`, keep ASCII alphanumerics and `-`,
/// uppercase, and truncate to [`MAX_LABEL_LEN`]. Returns `None` when
/// nothing usable survives (so the caller can try the next source).
fn normalize_label(raw: &str) -> Option<String> {
    let head = raw.trim().split('.').next().unwrap_or("").trim();
    let cleaned: String = head
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .take(MAX_LABEL_LEN)
        .collect::<String>()
        .to_ascii_uppercase();
    let trimmed = cleaned.trim_matches('-');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// True when a comment body carries OUR label prefix (`[LABEL] …`), so
/// `watch` can drop our own posts. Labels are already uppercased, so an
/// exact prefix match is correct.
fn is_self_comment(body: &str, my_label: &str) -> bool {
    parse_comment_label(body).is_some_and(|label| label == my_label)
}

/// Extract the `LABEL` from a `[LABEL] …` comment body, if present.
fn parse_comment_label(body: &str) -> Option<&str> {
    let rest = body.trim_start().strip_prefix('[')?;
    let end = rest.find(']')?;
    let label = &rest[..end];
    (!label.is_empty()).then_some(label)
}

// ---------------------------------------------------------------------------
// Local persistence (sentinel + watch cursor).
// ---------------------------------------------------------------------------

/// Local sentinel file caching the resolved SOS gist id for cheap re-find.
#[derive(Serialize, Deserialize)]
struct SosSentinel {
    gist_id: String,
}

fn sentinel_path(home: &Path) -> PathBuf {
    home.join("sos-gist.json")
}

fn read_sentinel(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(sentinel_path(home)).ok()?;
    let sentinel: SosSentinel = serde_json::from_str(&raw).ok()?;
    valid_gist_id(&sentinel.gist_id).then_some(sentinel.gist_id)
}

fn write_sentinel(home: &Path, gist_id: &str) {
    let path = sentinel_path(home);
    if let Ok(body) = serde_json::to_vec(&SosSentinel {
        gist_id: gist_id.to_string(),
    }) {
        let _ = std::fs::write(path, body);
    }
}

fn forget_sentinel(home: &Path) {
    let _ = std::fs::remove_file(sentinel_path(home));
}

fn watch_cursor_path(home: &Path) -> PathBuf {
    home.join("sos-watch-cursor")
}

fn join_cursor_path(home: &Path) -> PathBuf {
    home.join("sos-join-cursor")
}

fn read_cursor(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn write_cursor(path: &Path, cursor: u64) {
    let _ = std::fs::write(path, cursor.to_string());
}

// ---------------------------------------------------------------------------
// Small pure helpers.
// ---------------------------------------------------------------------------

/// A gist id is 8–64 lowercase/upper hex characters. Guards the sentinel and listed ids
/// against garbage.
fn valid_gist_id(candidate: &str) -> bool {
    (8..=64).contains(&candidate.len()) && candidate.chars().all(|ch| ch.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_label_uppercases_and_strips_domain() {
        // what this catches: a machine label must be the readable short
        // hostname (domain stripped, uppercased) so a human tells
        // BIGMAMA from a Mac at a glance.
        assert_eq!(normalize_label("BigMama.local").as_deref(), Some("BIGMAMA"));
        assert_eq!(
            normalize_label("  m5-studio ").as_deref(),
            Some("M5-STUDIO")
        );
    }

    #[test]
    fn normalize_label_drops_unsafe_chars_and_empty() {
        // what this catches: labels feed a `[LABEL]` prefix that the
        // self-filter parses by bracket; stray `[`/`]`/spaces would break
        // that parse, and an all-junk hostname must fall through to None
        // so the caller tries the next source.
        assert_eq!(normalize_label("a[b] c/d").as_deref(), Some("ABCD"));
        assert_eq!(normalize_label("...").as_deref(), None);
        assert_eq!(normalize_label("---").as_deref(), None);
    }

    #[test]
    fn normalize_label_truncates_to_max_len() {
        // what this catches: an over-long hostname must be clamped so the
        // comment prefix stays scannable.
        let long = "a".repeat(MAX_LABEL_LEN + 10);
        assert_eq!(normalize_label(&long).map(|l| l.len()), Some(MAX_LABEL_LEN));
    }

    #[test]
    fn parse_comment_label_extracts_bracketed_prefix() {
        // what this catches: the label parse underpins the self-filter;
        // it must read the bracketed prefix and reject unlabelled bodies.
        assert_eq!(parse_comment_label("[M5] hello there"), Some("M5"));
        assert_eq!(
            parse_comment_label("  [BIGMAMA] leading ws"),
            Some("BIGMAMA")
        );
        assert_eq!(parse_comment_label("no prefix here"), None);
        assert_eq!(parse_comment_label("[] empty label"), None);
    }

    #[test]
    fn is_self_comment_matches_only_own_label() {
        // what this catches: the echo bug — watch must drop OUR posts and
        // keep peers'. A prefix that is a different label must NOT be
        // filtered.
        assert!(is_self_comment("[BIGMAMA] restarting daemon", "BIGMAMA"));
        assert!(!is_self_comment("[M5] on it", "BIGMAMA"));
        assert!(!is_self_comment("unlabelled note", "BIGMAMA"));
    }

    #[test]
    fn background_join_does_not_consume_foreground_watch_delivery() {
        let home = tempfile::tempdir().unwrap();
        let comments = [
            GistComment {
                id: 10,
                body: "[BIGGIEDESK] installer review ready".into(),
            },
            GistComment {
                id: 11,
                body: "[BIGMAMA] own reply".into(),
            },
        ];
        let mut background = Vec::new();
        let mut foreground = Vec::new();
        let join = join_cursor_path(home.path());
        let watch = watch_cursor_path(home.path());
        deliver_comments(&comments, "BIGMAMA", &join, |s| {
            background.push(s.to_owned())
        })
        .unwrap();
        assert_eq!(
            read_cursor(&watch),
            0,
            "background output is not foreground acknowledgement"
        );
        deliver_comments(&comments, "BIGMAMA", &watch, |s| {
            foreground.push(s.to_owned())
        })
        .unwrap();
        assert_eq!(foreground, vec!["[BIGGIEDESK] installer review ready"]);
        assert_eq!(background, foreground);
        for cursor in [&join, &watch] {
            assert_eq!(read_cursor(cursor), 11);
            assert_eq!(
                deliver_comments(&comments, "BIGMAMA", cursor, |_| panic!(
                    "duplicate delivery"
                ))
                .unwrap(),
                0
            );
        }
    }

    // what this catches: SOS posts printed into the join stream looking like
    // room messages. The reader then searches `airc inbox` for them, where
    // they can never be, because the mesh never carried them.
    #[test]
    fn a_join_fallback_line_names_the_channel_that_carried_it() {
        let line = fallback_line("[BIGMAMA] Codex to Fable: ping");
        assert!(line.starts_with(FALLBACK_MARKER));
        assert!(line.ends_with("[BIGMAMA] Codex to Fable: ping"));
    }

    #[test]
    fn valid_gist_id_bounds_and_charset() {
        // what this catches: the sentinel/id guard must accept real gist
        // ids and reject short/non-hex garbage that would poison re-find.
        assert!(valid_gist_id("0123456789abcdef"));
        assert!(!valid_gist_id("short"));
        assert!(!valid_gist_id("zzzzzzzzzzzz"));
    }
}
