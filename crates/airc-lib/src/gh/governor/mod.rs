//! The single GitHub-request governor.
//!
//! Per `docs/architecture/ACCOUNT-MESH-JOIN-CONTRACT.md` ("Gist
//! Boundary"), nothing may call GitHub except through a coordinator that
//! owns "TTL, singleflight, and backoff." This module is that state and
//! policy as ONE crate-agnostic source of truth: `airc-lib` (the registry,
//! the metered clients) and `airc-cli` route through the same file-locked
//! state, so the machine has a single, inspectable GitHub footprint.
//!
//! ## What it does
//!
//! - **Pace, from GitHub's own count** ([`Pace::at`]): the account may send
//!   what GitHub says remains above [`QUOTA_FLOOR`], spread over the time until
//!   GitHub resets it. With no current count, the governor asks GitHub
//!   (`GET /rate_limit`, which GitHub does not count) before deciding; no
//!   constant stands in for the measurement.
//! - **Shares** ([`pace::admits`]): every class is guaranteed a fifth of the
//!   pace that no other class can take, and borrows what is not held for the
//!   others; however busy one class is, every other class is admitted within
//!   one window.
//! - **Pacing waits, GitHub's limit is returned** ([`GhBudget::admit`]): a
//!   paced request waits for its slot, so pacing delays a request and never
//!   fails it; only GitHub's own limit ([`Reservation::Limited`]) reaches a
//!   caller.
//! - **Backoff:** a shared `backoff-until` epoch, armed only by GitHub's own
//!   voice ([`GhBudget::note_rate_limit`]).
//! - **Cross-process:** an `fs2` exclusive file lock serializes the
//!   read-modify-write, so every process on the machine shares one budget
//!   under `~/.airc/gh/`; tests point it at an isolated dir.

mod pace;
#[cfg(test)]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;

use pace::{Counts, WINDOW_SECS};
pub use pace::{Pace, QUOTA_FLOOR};

/// GitHub's own wait when it refused for a secondary limit and named no time: "wait for at least
/// one minute before retrying" (docs.github.com, "Rate limits for the REST API"). GitHub publishes
/// no API for it; a primary limit is read from `GET /rate_limit` instead.
const SECONDARY_LIMIT_WAIT_SECS: f64 = 60.0;

/// Traffic class for a reservation. Every class is guaranteed a fifth of the
/// measured pace that no other class can take ([`pace::admits`]), so the
/// mesh's convergence, recovery, beacons and a person's one-shots each make
/// progress however busy the others are. GitHub's OWN limits (the shared
/// backoff armed by [`GhBudget::note_rate_limit`]) remain absolute for every
/// class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhClass {
    /// Explicit out-of-band SOS operations.
    Recovery,
    /// Account-registry refresh/publish — the mesh's convergence data.
    /// Starving this makes same-owner peers undialable grid-wide.
    Registry,
    /// Periodic beacon/channel polling.
    Beacon,
    /// Human- or agent-invoked one-shots (PR ops, doctor probes).
    Interactive,
}

impl GhClass {
    pub const ALL: [GhClass; 4] = [
        GhClass::Recovery,
        GhClass::Registry,
        GhClass::Beacon,
        GhClass::Interactive,
    ];

    fn index(self) -> usize {
        match self {
            GhClass::Recovery => 0,
            GhClass::Registry => 1,
            GhClass::Beacon => 2,
            GhClass::Interactive => 3,
        }
    }

    /// The class's name in the window file.
    fn name(self) -> &'static str {
        match self {
            GhClass::Recovery => "recovery",
            GhClass::Registry => "registry",
            GhClass::Beacon => "beacon",
            GhClass::Interactive => "interactive",
        }
    }

    fn named(name: &str) -> Option<GhClass> {
        GhClass::ALL.into_iter().find(|class| class.name() == name)
    }
}

/// Outcome of asking the governor for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// Send it now. A quota-relevant request was recorded in the window.
    Allowed,
    /// The measured pace holds this class's slot for `ready_in_secs` (at least
    /// 1, at most the window): pacing, not GitHub's refusal. [`GhBudget::admit`]
    /// waits it out and sends.
    Paced { ready_in_secs: i64, reason: String },
    /// GitHub limits the account (its `retry-after`, or its count at
    /// [`QUOTA_FLOOR`]) for `retry_after_secs`. No wait inside one call absorbs
    /// it: the caller hears it, with the wait.
    Limited {
        retry_after_secs: i64,
        reason: String,
    },
}

impl Reservation {
    pub fn allowed(&self) -> bool {
        matches!(self, Reservation::Allowed)
    }
}

/// What admitting one request ends in ([`GhBudget::admit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Reserved: send it now.
    Admitted,
    /// GitHub limits the account for `retry_after_secs`: not sent.
    Limited {
        retry_after_secs: i64,
        reason: String,
    },
}

/// The window's use against the measured pace, for `airc gh` and tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Use {
    pub sent: usize,
    pub pace: Pace,
}

/// One request still counting against the pace: when it was sent, and as which class.
#[derive(Debug, Clone, Copy)]
struct Sent {
    at: f64,
    class: GhClass,
}

/// The machine-wide budget rooted at a state directory. Construct with
/// [`GhBudget::account_default`] for the shared production budget (so all
/// processes coordinate) or [`GhBudget::at`] for an isolated test dir.
#[derive(Debug, Clone)]
pub struct GhBudget {
    dir: PathBuf,
}

impl GhBudget {
    /// Production budget under `~/.airc/gh/` — the SAME files every airc
    /// process uses, so cli and lib share one count.
    pub fn account_default() -> Self {
        Self { dir: default_dir() }
    }

    /// Budget rooted at an explicit dir (tests).
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// This budget with GitHub's count already read as `remaining` until `reset`, so a test's
    /// reservations never ask the real GitHub.
    #[cfg(any(test, feature = "mock"))]
    pub fn with_count(self, remaining: u64, reset: f64) -> Self {
        fs::create_dir_all(&self.dir).expect("test: budget dir");
        self.write_quota(remaining, reset);
        self
    }

    /// Reserve one request described by `args` (the `gh` argv, or `api <verb>`
    /// for REST) as `class`, against the pace GitHub's own count allows.
    /// Local commands (`gh --version`) are allowed without spending anything.
    /// Cross-process safe: the whole check-and-record happens under the shared
    /// file lock; a missing or expired count is read from GitHub under it.
    pub fn reserve_class(
        &self,
        args: &[String],
        now: f64,
        class: GhClass,
    ) -> std::io::Result<Reservation> {
        let _lock = self.lock()?;
        let until = self.read_backoff();
        if now < until {
            return Ok(Reservation::Limited {
                retry_after_secs: (until - now).ceil() as i64,
                reason: format!("GitHub limits this account for {}s", (until - now) as i64),
            });
        }
        if !is_quota_relevant(args) {
            return Ok(Reservation::Allowed);
        }
        let pace = match Pace::at(self.current_count(now)?, now) {
            Pace::Exhausted { until } => {
                return Ok(Reservation::Limited {
                    retry_after_secs: (until - now).ceil() as i64,
                    reason: format!(
                        "GitHub's count for this account is at the {QUOTA_FLOOR} kept back until it resets"
                    ),
                })
            }
            Pace::Spendable(per_window) => per_window,
        };
        let window = self.window(now)?;
        let counts = Counts::of(window.iter().map(|sent| sent.class));
        if !pace::admits(class, &counts, pace) {
            // An empty window admits every class, so a paced one holds an oldest entry: the
            // instant it stops counting, the decision can change.
            let oldest = window
                .iter()
                .map(|sent| sent.at)
                .fold(f64::INFINITY, f64::min);
            return Ok(Reservation::Paced {
                ready_in_secs: (oldest + WINDOW_SECS - now).ceil() as i64,
                reason: format!(
                    "{class:?} paced ({} of {pace} in {WINDOW_SECS}s)",
                    counts.total()
                ),
            });
        }
        self.record(Sent { at: now, class })?;
        Ok(Reservation::Allowed)
    }

    /// Reserve one request, waiting out the pace: a paced reservation sleeps
    /// until the slot the governor names frees, then asks again (another process
    /// may have taken it; its class's share guarantees a slot within one
    /// window). Pacing therefore delays a request, never fails it; only GitHub's
    /// own limit comes back. Blocking: call it on a blocking thread
    /// ([`super::meter::GhMeter`] does).
    pub fn admit(&self, args: &[String], class: GhClass) -> std::io::Result<Admission> {
        self.admit_on(args, class, now_seconds, std::thread::sleep)
    }

    fn admit_on(
        &self,
        args: &[String],
        class: GhClass,
        mut now: impl FnMut() -> f64,
        mut wait: impl FnMut(Duration),
    ) -> std::io::Result<Admission> {
        loop {
            match self.reserve_class(args, now(), class)? {
                Reservation::Allowed => return Ok(Admission::Admitted),
                Reservation::Paced { ready_in_secs, .. } => {
                    wait(Duration::from_secs(ready_in_secs.unsigned_abs()))
                }
                Reservation::Limited {
                    retry_after_secs,
                    reason,
                } => {
                    return Ok(Admission::Limited {
                        retry_after_secs,
                        reason,
                    })
                }
            }
        }
    }

    /// What the window holds against the pace GitHub's last count allows.
    pub fn snapshot(&self, now: f64) -> std::io::Result<Use> {
        let _lock = self.lock()?;
        Ok(Use {
            sent: self.window(now)?.len(),
            pace: Pace::at(self.current_count(now)?, now),
        })
    }

    /// Feed GitHub's OWN signal back into the governor. Call this on EVERY
    /// response (success included), so the count stays current across the
    /// machine's processes:
    ///
    /// - **Primary** (`x-ratelimit-remaining` / `x-ratelimit-reset`): the
    ///   machine's count, which sets the pace; at [`QUOTA_FLOOR`] the shared
    ///   backoff is armed until reset.
    /// - **Secondary** (`retry-after`): armed for that many seconds.
    /// - **A limit message with no headers** (gh without `--include`): GitHub's
    ///   count is read from `GET /rate_limit`; when it is spent the backoff runs
    ///   to its reset, otherwise the refusal was a secondary limit with no time
    ///   named, and GitHub's own minimum wait applies.
    pub fn note_rate_limit(&self, response_text: &str) {
        let body = response_text.to_ascii_lowercase();
        if body.is_empty() {
            return;
        }
        let now = now_seconds();
        if let Some(retry) =
            header_value(&body, "retry-after").and_then(|v| v.trim().parse::<f64>().ok())
        {
            let _ = self.write_backoff(now + retry.max(1.0));
            return;
        }
        let remaining =
            header_value(&body, "x-ratelimit-remaining").and_then(|v| v.trim().parse::<u64>().ok());
        let reset =
            header_value(&body, "x-ratelimit-reset").and_then(|v| v.trim().parse::<f64>().ok());
        if let (Some(remaining), Some(reset)) = (remaining, reset) {
            self.write_quota(remaining, reset);
            if remaining <= QUOTA_FLOOR && reset > now {
                let _ = self.write_backoff(reset);
            }
            return;
        }
        if body.contains("secondary rate limit")
            || body.contains("rate limit exceeded")
            || body.contains("abuse detection")
        {
            let primary_spent = self
                .read_count()
                .is_ok_and(|(remaining, reset)| remaining <= QUOTA_FLOOR && reset > now);
            if !primary_spent {
                let _ = self.write_backoff(now + SECONDARY_LIMIT_WAIT_SECS);
            }
        }
    }

    /// The most recent count read off GitHub: `(remaining, reset_epoch_secs)`.
    /// `None` until the first count is read.
    pub fn quota_snapshot(&self) -> Option<(u64, f64)> {
        let raw = fs::read_to_string(self.dir.join("quota")).ok()?;
        let mut parts = raw.split_whitespace();
        let remaining = parts.next()?.parse::<u64>().ok()?;
        let reset = parts.next()?.parse::<f64>().ok()?;
        Some((remaining, reset))
    }

    /// Seconds until the shared backoff clears (0 if none).
    pub fn backoff_wait_secs(&self, now: f64) -> i64 {
        (self.read_backoff() - now).max(0.0).ceil() as i64
    }

    /// The epoch second GitHub said to wait until (0 when it has not said to wait).
    pub fn backoff_until(&self) -> f64 {
        self.read_backoff()
    }

    /// Clear the shared backoff and the local request window (`airc gh audit --reset`); the
    /// files actually removed.
    pub fn reset(&self) -> Vec<PathBuf> {
        [
            self.dir.join("backoff-until"),
            self.dir.join("budget.jsonl"),
        ]
        .into_iter()
        .filter(|path| fs::remove_file(path).is_ok())
        .collect()
    }

    // --- internals (file-locked state under `dir`) ---

    /// GitHub's count for the current hour: the last one read, or, when none was read or its
    /// reset has passed, a fresh read of `GET /rate_limit`.
    fn current_count(&self, now: f64) -> std::io::Result<(u64, f64)> {
        match self.quota_snapshot() {
            Some((remaining, reset)) if reset > now => Ok((remaining, reset)),
            _ => self.read_count(),
        }
    }

    /// Ask GitHub for the account's count: `gh api rate_limit --include`, which GitHub does not
    /// count against the limit. Its headers carry the core limit's remaining and reset.
    fn read_count(&self) -> std::io::Result<(u64, f64)> {
        // gh-rate-limit spawn: the governor reads the count it paces by from GitHub itself.
        let output = airc_core::process::background(airc_core::gh_executable::resolve())
            .args(["api", "rate_limit", "--include"])
            .output()?;
        let reply = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "GitHub's rate_limit could not be read: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let (headers, _) = split_include_output(&reply);
        self.note_rate_limit(&headers);
        self.quota_snapshot().ok_or_else(|| {
            std::io::Error::other("GitHub's rate_limit reply carried no x-ratelimit count")
        })
    }

    fn write_quota(&self, remaining: u64, reset: f64) {
        let path = self.dir.join("quota");
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, format!("{remaining} {}", reset as i64)).is_ok() {
            let _ = fs::rename(tmp, path);
        }
    }

    fn lock(&self) -> std::io::Result<GuardLock> {
        fs::create_dir_all(&self.dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(self.dir.join("guard.lock"))?;
        file.lock_exclusive()?;
        Ok(GuardLock(file))
    }

    fn read_backoff(&self) -> f64 {
        fs::read_to_string(self.dir.join("backoff-until"))
            .ok()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    fn write_backoff(&self, until: f64) -> std::io::Result<()> {
        if until <= now_seconds() {
            return Ok(());
        }
        let until = until.max(self.read_backoff());
        let path = self.dir.join("backoff-until");
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, format!("{}", until as i64))?;
        fs::rename(tmp, path)
    }

    /// The requests still in the window at `now`, rewriting the file pruned to
    /// them (keeps `budget.jsonl` bounded). A line is `<epoch secs> <class>`; a
    /// line in the earlier timestamp-only format names no class and is dropped,
    /// which costs at most one window of undercount after the format bump.
    fn window(&self, now: f64) -> std::io::Result<Vec<Sent>> {
        let path = self.dir.join("budget.jsonl");
        let cutoff = now - WINDOW_SECS;
        let kept: Vec<Sent> = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (at, class) = line.trim().split_once(' ')?;
                Some(Sent {
                    at: at.parse().ok()?,
                    class: GhClass::named(class)?,
                })
            })
            .filter(|sent| sent.at > cutoff)
            .collect();
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::create(&tmp)?;
        for sent in &kept {
            writeln!(file, "{:.3} {}", sent.at, sent.class.name())?;
        }
        fs::rename(tmp, path)?;
        Ok(kept)
    }

    fn record(&self, sent: Sent) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("budget.jsonl"))?;
        writeln!(file, "{:.3} {}", sent.at, sent.class.name())
    }
}

struct GuardLock(File);
impl Drop for GuardLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Whether a gh invocation can spend the account's rate limit: every one that talks to GitHub,
/// which is every one but gh's local commands (its version and help, shell completion, its own
/// config and aliases, and the auth verbs that read or change local credentials). Matching only
/// `api`, `gist` and `auth status` let every `pr`, `run`, `issue` and `workflow` call pass
/// unbudgeted, and they emptied the account's limit (card 73e67eb6, 2026-11-30).
pub fn is_quota_relevant(args: &[String]) -> bool {
    let first = args.first().map(String::as_str);
    let second = args.get(1).map(String::as_str);
    !matches!(
        (first, second),
        (None, _)
            | (
                Some(
                    "--version" | "version" | "help" | "--help" | "completion" | "config" | "alias"
                ),
                _
            )
            | (
                Some("auth"),
                Some("token" | "login" | "refresh" | "setup-git" | "switch")
            )
    )
}

fn header_value(body: &str, name: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == name).then(|| value.trim().to_string())
    })
}

/// `~/.airc/gh/` — the shared production state dir. Falls back to a temp
/// `.airc` when no home env exists so the governor still functions headlessly
/// rather than panicking.
fn default_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".airc"))
        .unwrap_or_else(|| std::env::temp_dir().join(".airc"))
        .join("gh")
}

pub fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Split a gh `--include` response into `(headers, body)`. Exposed so the
/// store can hand headers to [`GhBudget::note_rate_limit`] and the body to
/// its JSON parse.
pub fn split_include_output(raw: &str) -> (String, String) {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.starts_with("HTTP/") {
        if let Some(index) = normalized.find("\n\n") {
            let (headers, body) = normalized.split_at(index);
            return (headers.to_string(), body.trim_start().to_string());
        }
    }
    (String::new(), raw.to_string())
}
