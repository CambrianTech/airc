//! The single GitHub-request governor.
//!
//! Per `docs/architecture/ACCOUNT-MESH-JOIN-CONTRACT.md` ("Gist
//! Boundary"), nothing may call GitHub except through a coordinator that
//! owns "TTL, singleflight, and backoff." The budget/backoff state was
//! historically file-locked under `~/.airc/gh/` but only enforced by the
//! `airc gh` CLI subcommand — the periodic account-registry loop (the
//! biggest gh consumer, in this crate) spawned raw `gh` around it, so the
//! counter saw only a fraction of the traffic. This module is that state
//! and policy as ONE crate-agnostic source of truth, so both `airc-lib`
//! (registry store) and `airc-cli` route through the same file-locked
//! counter — a single, inspectable gh footprint with no bypass.
//!
//! ## What it does
//!
//! - **Counter / budget:** a sliding 60s window of request timestamps
//!   (`budget.jsonl`). Once the window holds the class allowance within
//!   `max_requests_per_min` (default 30), a reservation is
//!   [`Reservation::Paced`]: this account's own pacing, which frees within
//!   the window. [`GhBudget::admit`] waits for that slot, so pacing delays a
//!   request and never fails it; only GitHub's own limit
//!   ([`Reservation::Limited`]) reaches a caller.
//! - **Backoff:** a shared `backoff-until` epoch (`note_rate_limit`
//!   parses GitHub's own headers — `retry-after`,
//!   `x-ratelimit-remaining`/`reset` — so the governor honors GitHub's
//!   real quota instead of guessing).
//! - **Cross-process:** an `fs2` exclusive file lock serializes the
//!   read-modify-write so every tab/daemon/process on the machine shares
//!   ONE budget. The state dir defaults to `~/.airc/gh/`; tests point it
//!   at an isolated dir.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;

/// Default per-minute request budget. Conservative on purpose: the
/// account-registry loop only needs a handful of calls per cadence, so a
/// healthy mesh never approaches this. Overridable via
/// `AIRC_GH_MAX_REQUESTS_PER_MIN` for operators with larger fleets.
pub const DEFAULT_MAX_REQUESTS_PER_MIN: usize = 30;

/// How many of the per-minute slots are RESERVED for [`GhClass::Registry`]
/// traffic — beacons may never consume into this floor. Sized so a full
/// registry cycle (refresh + publish) always fits even under beacon storm
/// (2026-08-01 starvation: beacons held all 30 slots continuously for days;
/// the registry logged 33k failures, converged never, and undialable peers
/// took the mesh down).
pub const REGISTRY_FLOOR: usize = 6;

/// How long one request counts against the budget, in seconds.
const WINDOW_SECS: f64 = 60.0;

/// Recovery must remain reachable when background registry traffic is saturated.
pub const RECOVERY_FLOOR: usize = 6;

/// Nested allowances within one absolute budget. Small budgets reserve no floors.
pub fn request_limit_for(class: GhClass, limit: usize) -> usize {
    let recovery = if limit > REGISTRY_FLOOR + RECOVERY_FLOOR {
        RECOVERY_FLOOR
    } else {
        0
    };
    match class {
        GhClass::Recovery => limit,
        GhClass::Registry => limit.saturating_sub(recovery),
        GhClass::Beacon | GhClass::Interactive => {
            limit.saturating_sub(recovery + registry_floor_for(limit))
        }
    }
}

/// The part of `limit` held back from every non-registry class. Zero when the
/// window is too small to hold a floor at all (a test budget of 3).
pub fn registry_floor_for(limit: usize) -> usize {
    if limit > REGISTRY_FLOOR * 2 {
        REGISTRY_FLOOR
    } else {
        0
    }
}

/// Traffic class for a gh reservation — the prioritization that keeps
/// load-bearing convergence traffic alive under polling pressure. One
/// budget, one window, but the classes drain it asymmetrically:
///
/// - `Beacon` and `Interactive` leave registry and recovery capacity untouched.
/// - `Registry` can use its floor but leaves recovery capacity untouched.
/// - `Recovery` can use the remaining capacity, within the absolute limit.
///
/// GitHub's OWN limits (the shared backoff armed by [`GhBudget::note_rate_limit`])
/// remain absolute for every class — prioritization never overrides the
/// upstream throttle, only arbitrates OUR local one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhClass {
    /// Explicit out-of-band SOS operations; still bound by GitHub backoff.
    Recovery,
    /// Account-registry refresh/publish — the mesh's convergence data.
    /// Starving this makes same-owner peers undialable grid-wide.
    Registry,
    /// Periodic beacon/channel polling — frequent and deferrable; a
    /// skipped poll costs seconds, a starved registry costs the mesh.
    Beacon,
    /// Human- or agent-invoked one-shots (PR ops, doctor probes).
    Interactive,
}

/// Outcome of asking the governor for permission to make a gh request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// Caller may spawn gh now. The request was recorded against the
    /// budget if it is a quota-relevant command.
    Allowed,
    /// This account's own pacing window is full for the class: a slot frees in
    /// `ready_in_secs` (at least 1, at most the 60 s window). Our pacing, not
    /// GitHub's refusal: [`GhBudget::admit`] waits it out and sends.
    Paced { ready_in_secs: i64, reason: String },
    /// GitHub limits the account (its `retry-after`, or its count reached the
    /// floor kept for interactive use) for `retry_after_secs`. No wait inside one
    /// call absorbs it: the caller hears it, with the wait.
    Limited {
        retry_after_secs: i64,
        reason: String,
    },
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

impl Reservation {
    pub fn allowed(&self) -> bool {
        matches!(self, Reservation::Allowed)
    }
}

/// The machine-wide gh budget rooted at a state directory. Construct with
/// [`GhBudget::account_default`] for the shared production budget (so all
/// processes coordinate) or [`GhBudget::at`] for an isolated test dir.
#[derive(Debug, Clone)]
pub struct GhBudget {
    dir: PathBuf,
}

impl GhBudget {
    /// Production budget under `~/.airc/gh/` — the SAME files the
    /// `airc-cli` governor uses, so cli and lib share one counter.
    pub fn account_default() -> Self {
        Self { dir: default_dir() }
    }

    /// Budget rooted at an explicit dir. Used by tests for isolation and
    /// by callers that pin a non-default account home.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Reserve a slot for a gh invocation described by `args` (the `gh`
    /// argv, e.g. `["api", "/gists/..."]`). Quota-relevant commands are
    /// recorded against the sliding window; non-quota commands (e.g. a
    /// local `gh --version`) are allowed without consuming budget.
    /// Cross-process safe: the whole check-and-record happens under the
    /// shared file lock.
    pub fn reserve(&self, args: &[String], now: f64) -> std::io::Result<Reservation> {
        self.reserve_class(args, now, GhClass::Interactive)
    }

    /// Class-aware [`reserve`](Self::reserve) — the starvation fix. Two
    /// deliberate changes from the classless behavior:
    ///
    /// 1. **The registry floor.** `Beacon` reservations are denied once the
    ///    window reaches the Beacon allowance, so registry convergence
    ///    always finds budget no matter how hot the polling is.
    /// 2. **Local exceed no longer arms the SHARED backoff.** The old path
    ///    let one noisy beacon blowing the local window lock out EVERY
    ///    caller (registry included) for 60s, over and over — the second
    ///    half of the 33k-error starvation. The sliding window is already
    ///    self-limiting; a local denial now returns its own retry hint and
    ///    nothing more. The shared backoff remains exclusively GitHub's
    ///    voice ([`note_rate_limit`](Self::note_rate_limit)) — upstream
    ///    limits stay absolute for all classes.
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
        let window = self.window(now)?;
        let count = window.len();
        let limit = max_requests_per_min();
        // The floor is reserved for the REGISTRY against EVERY other class, not
        // only beacons: on 2026-09-07 a daemon's boot burst of ~20 interactive
        // calls filled the window, every registry refresh was refused for an
        // hour ("budget exhausted; 60s"), a peer whose beacon had changed was
        // never re-learned, and a whole node fell off the grid while GitHub
        // itself sat at 5000/5000. A refresh is how the mesh learns where its
        // peers ARE; nothing discretionary may starve it — and prioritisation
        // never mints budget. Recovery also needs capacity background registry
        // traffic cannot consume; both CLI and library use this single policy.
        let class_limit = request_limit_for(class, limit);
        if count >= class_limit {
            return Ok(Reservation::Paced {
                // `count >= class_limit >= 1`, so the window has an oldest entry: the slot frees
                // the instant it leaves the window.
                ready_in_secs: (window.iter().copied().fold(f64::INFINITY, f64::min) + WINDOW_SECS
                    - now)
                    .ceil() as i64,
                reason: format!("{class:?} paced ({count}/{class_limit} of {limit} in 60s)"),
            });
        }
        self.record(now)?;
        Ok(Reservation::Allowed)
    }

    /// Reserve one request, waiting out this account's own pacing: a paced
    /// reservation sleeps until the slot the governor names frees, then asks
    /// again (another process may have taken it). Pacing therefore delays a
    /// request, never fails it; only GitHub's own limit comes back. Blocking:
    /// call it on a blocking thread ([`super::meter::GhMeter`] does).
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

    /// `(used_in_last_60s, limit)`. For `airc gh budget` / tests /
    /// the churn harness's footprint assertion.
    pub fn snapshot(&self, now: f64) -> std::io::Result<(usize, usize)> {
        let _lock = self.lock()?;
        Ok((self.window(now)?.len(), max_requests_per_min()))
    }

    /// Feed GitHub's OWN signal back into the governor — GitHub returns
    /// BOTH limiters on (almost) every response, so a `gh api --include`
    /// reply is the live source of truth, not our local guess:
    ///
    /// - **Primary** (`x-ratelimit-remaining` / `x-ratelimit-reset`,
    ///   ~5000/hr): persisted as the per-machine quota snapshot and, when
    ///   remaining drops to the safety floor, the shared backoff is armed
    ///   until reset — so we stop *before* hitting zero rather than after.
    /// - **Secondary** (`retry-after` on abuse/secondary limits): armed
    ///   immediately for that many seconds.
    ///
    /// Call this on EVERY response (success included), so the snapshot
    /// stays current across the machine's tabs/daemons.
    pub fn note_rate_limit(&self, response_text: &str) {
        let body = response_text.to_ascii_lowercase();
        if body.is_empty() {
            return;
        }
        let now = now_seconds();

        // Secondary limiter: honor retry-after verbatim.
        if let Some(retry) =
            header_value(&body, "retry-after").and_then(|v| v.trim().parse::<f64>().ok())
        {
            let _ = self.write_backoff(now + retry.max(1.0));
            return;
        }

        // Primary limiter: persist the live remaining/reset and throttle
        // at the floor (keep headroom) instead of waiting for 0.
        let remaining =
            header_value(&body, "x-ratelimit-remaining").and_then(|v| v.trim().parse::<u64>().ok());
        let reset =
            header_value(&body, "x-ratelimit-reset").and_then(|v| v.trim().parse::<f64>().ok());
        if let (Some(remaining), Some(reset)) = (remaining, reset) {
            self.write_quota(remaining, reset);
            if remaining <= quota_floor() && reset > now {
                let _ = self.write_backoff(reset);
            }
            return;
        }

        // No headers (gh ran without --include) — fall back to the
        // prose signals gh prints when a limit is actually hit.
        if body.contains("secondary rate limit")
            || body.contains("rate limit exceeded")
            || body.contains("abuse detection")
        {
            let _ = self.write_backoff(now + 60.0);
        }
    }

    /// The most recent primary-quota snapshot read off GitHub's headers:
    /// `(remaining, reset_epoch_secs)`. `None` until the first
    /// header-bearing response. For `airc gh` / the churn harness.
    pub fn quota_snapshot(&self) -> Option<(u64, f64)> {
        let raw = fs::read_to_string(self.dir.join("quota")).ok()?;
        let mut parts = raw.split_whitespace();
        let remaining = parts.next()?.parse::<u64>().ok()?;
        let reset = parts.next()?.parse::<f64>().ok()?;
        Some((remaining, reset))
    }

    fn write_quota(&self, remaining: u64, reset: f64) {
        let path = self.dir.join("quota");
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, format!("{remaining} {}", reset as i64)).is_ok() {
            let _ = fs::rename(tmp, path);
        }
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

    /// The request timestamps still in the window at `now`, rewriting the file
    /// pruned to them (keeps `budget.jsonl` bounded). Half-open: a request
    /// counts for exactly [`WINDOW_SECS`] after it was sent, so the instant it
    /// stops counting is the instant its slot frees.
    fn window(&self, now: f64) -> std::io::Result<Vec<f64>> {
        let path = self.dir.join("budget.jsonl");
        let cutoff = now - WINDOW_SECS;
        let kept: Vec<f64> = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse::<f64>().ok())
            .filter(|ts| *ts > cutoff)
            .collect();
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::create(&tmp)?;
        for ts in &kept {
            writeln!(file, "{ts:.3}")?;
        }
        fs::rename(tmp, path)?;
        Ok(kept)
    }

    fn record(&self, now: f64) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("budget.jsonl"))?;
        writeln!(file, "{now:.3}")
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

fn max_requests_per_min() -> usize {
    std::env::var("AIRC_GH_MAX_REQUESTS_PER_MIN")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_REQUESTS_PER_MIN)
}

/// Keep this many primary-limit requests in reserve. When GitHub's
/// `x-ratelimit-remaining` falls to this floor the governor backs off
/// until reset, so a misbehaving consumer can't burn the account's last
/// requests out from under interactive `gh` use. Overridable via
/// `AIRC_GH_QUOTA_FLOOR`.
pub const DEFAULT_QUOTA_FLOOR: u64 = 50;

fn quota_floor() -> u64 {
    std::env::var("AIRC_GH_QUOTA_FLOOR")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(DEFAULT_QUOTA_FLOOR)
}

/// `~/.airc/gh/` — the shared production state dir (same as the cli
/// governor). Falls back to a temp `.airc` when no home env exists so the
/// governor still functions headlessly rather than panicking.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn budget(dir: &Path) -> GhBudget {
        GhBudget::at(dir)
    }

    /// Serializes every test whose assertions depend on
    /// `max_requests_per_min()`: one legacy test MUTATES the
    /// `AIRC_GH_MAX_REQUESTS_PER_MIN` env var, and process env is global —
    /// unserialized, the limit changes under a sibling test's loop
    /// mid-flight (observed: denials at "beacon 1"/"interactive 7").
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gist_args() -> Vec<String> {
        vec!["api".into(), "/gists/x".into()]
    }

    /// what this catches: the governor's own pacing failing a request (a caller
    /// told "held, retry" when its slot frees within the window loops or gives
    /// up), and GitHub's own limit being waited out inside one call (a hang).
    #[test]
    fn admit_waits_out_pacing_and_returns_githubs_limit() {
        let _env = env_guard();
        let dir = tempfile::tempdir().expect("tmp");
        let b = budget(dir.path());
        let start = 1_000_000.0;
        let cap = request_limit_for(GhClass::Interactive, max_requests_per_min());
        for _ in 0..cap {
            assert!(b
                .reserve_class(&gist_args(), start, GhClass::Interactive)
                .unwrap()
                .allowed());
        }
        let clock = std::cell::Cell::new(start);
        let mut waited = Duration::ZERO;
        let admitted = b
            .admit_on(
                &gist_args(),
                GhClass::Interactive,
                || clock.get(),
                |d| {
                    waited += d;
                    clock.set(clock.get() + d.as_secs_f64());
                },
            )
            .unwrap();
        assert_eq!(admitted, Admission::Admitted);
        assert_eq!(
            waited,
            Duration::from_secs(60),
            "waits exactly until the window frees"
        );

        fs::write(
            dir.path().join("backoff-until"),
            (clock.get() + 3600.0).to_string(),
        )
        .unwrap();
        let limited = b
            .admit_on(
                &gist_args(),
                GhClass::Interactive,
                || clock.get(),
                |_| panic!("GitHub's limit is never slept out inside a call"),
            )
            .unwrap();
        assert!(
            matches!(
                limited,
                Admission::Limited {
                    retry_after_secs: 3600,
                    ..
                }
            ),
            "{limited:?}"
        );
    }

    #[test]
    fn recovery_survives_registry_saturation_without_bypassing_upstream_backoff() {
        let _env = env_guard();
        let dir = tempfile::tempdir().expect("tmp");
        let background = budget(dir.path());
        let recovery = budget(dir.path());
        let now = 1_000_000.0;
        let limit = max_requests_per_min();
        let registry_cap = request_limit_for(GhClass::Registry, limit);
        for _ in 0..registry_cap {
            assert!(background
                .reserve_class(&gist_args(), now, GhClass::Registry)
                .unwrap()
                .allowed());
        }
        assert!(!background
            .reserve_class(&gist_args(), now, GhClass::Registry)
            .unwrap()
            .allowed());
        for _ in registry_cap..limit {
            assert!(recovery
                .reserve_class(&gist_args(), now, GhClass::Recovery)
                .unwrap()
                .allowed());
        }
        assert!(!recovery
            .reserve_class(&gist_args(), now, GhClass::Recovery)
            .unwrap()
            .allowed());
        assert_eq!(recovery.snapshot(now).unwrap().0, limit);
        assert!(recovery
            .reserve_class(&gist_args(), now + 61.0, GhClass::Recovery)
            .unwrap()
            .allowed());
        fs::write(dir.path().join("backoff-until"), (now + 90.0).to_string()).unwrap();
        assert!(!recovery
            .reserve_class(&gist_args(), now + 62.0, GhClass::Recovery)
            .unwrap()
            .allowed());
    }

    /// what this catches (#288 starvation fix): the registry floor —
    /// once beacons fill their allowance, further
    /// Beacon reservations are DENIED while Registry
    /// still reserve into the floor. This is the invariant whose absence
    /// let polling hold all 30 slots for days while registry convergence
    /// logged 33k failures and never completed.
    #[test]
    fn registry_rides_the_floor_beacons_cannot_drain() {
        let _env = env_guard();
        let dir = tempfile::tempdir().expect("tmp");
        let b = budget(dir.path());
        let now = 1_000_000.0;
        let limit = max_requests_per_min();
        // Env-agnostic: another test in this process may shrink the limit
        // via AIRC_GH_MAX_REQUESTS_PER_MIN; the invariants below hold for
        // ANY limit (cap saturates to 0 → the first beacon is denied and
        // registry gets the whole window).
        let beacon_cap = request_limit_for(GhClass::Beacon, limit);
        for i in 0..beacon_cap {
            assert!(
                b.reserve_class(&gist_args(), now, GhClass::Beacon)
                    .expect("io")
                    .allowed(),
                "beacon {i} within cap must be allowed"
            );
        }
        assert!(
            !b.reserve_class(&gist_args(), now, GhClass::Beacon)
                .expect("io")
                .allowed(),
            "beacon at cap must be denied — the floor is reserved"
        );
        let floor_available = request_limit_for(GhClass::Registry, limit) - beacon_cap;
        for i in 0..floor_available {
            assert!(
                b.reserve_class(&gist_args(), now, GhClass::Registry)
                    .expect("io")
                    .allowed(),
                "registry {i} must reserve into the floor beacons cannot touch"
            );
        }
        assert!(
            !b.reserve_class(&gist_args(), now, GhClass::Registry)
                .expect("io")
                .allowed(),
            "the absolute limit still binds registry — prioritization never mints budget"
        );
    }

    /// what this catches (#288, the second starvation mechanism): a LOCAL
    /// exceed must NOT arm the shared backoff. Under the old behavior a
    /// beacon blowing the window locked out EVERY class for 60s; now a
    /// denied beacon leaves higher classes immediately reservable, and
    /// the shared backoff remains exclusively GitHub's own signal.

    // what this catches: the floor must hold against INTERACTIVE calls too — the
    // class the daemon's own boot burst and the CLI use. With only beacons fenced,
    // twenty interactive calls at start-up starved every registry refresh for an
    // hour and a peer whose beacon moved was pruned and never re-learned
    // (2026-09-07, the 5090 off the grid).
    #[test]
    fn interactive_calls_cannot_drain_the_registry_floor_either() {
        let _g = env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let b = budget(dir.path());
        let now = 1_700_000_000.0;
        let limit = max_requests_per_min();
        for _ in 0..request_limit_for(GhClass::Interactive, limit) {
            assert!(b
                .reserve_class(&gist_args(), now, GhClass::Interactive)
                .expect("reserve")
                .allowed());
        }
        assert!(
            !b.reserve_class(&gist_args(), now, GhClass::Interactive)
                .expect("reserve")
                .allowed(),
            "interactive stops short of the floor"
        );
        for _ in 0..registry_floor_for(limit) {
            assert!(
                b.reserve_class(&gist_args(), now, GhClass::Registry)
                    .expect("reserve")
                    .allowed(),
                "the registry rides the floor interactive cannot touch"
            );
        }
    }
    #[test]
    fn local_exceed_never_arms_the_shared_backoff() {
        let _env = env_guard();
        let dir = tempfile::tempdir().expect("tmp");
        let b = budget(dir.path());
        let now = 2_000_000.0;
        let limit = max_requests_per_min();
        for _ in 0..request_limit_for(GhClass::Beacon, limit) {
            assert!(b
                .reserve_class(&gist_args(), now, GhClass::Beacon)
                .expect("io")
                .allowed());
        }
        // Beacon exceeds — denied, but with NO side effect on others.
        assert!(!b
            .reserve_class(&gist_args(), now, GhClass::Beacon)
            .expect("io")
            .allowed());
        let after = b
            .reserve_class(&gist_args(), now, GhClass::Registry)
            .expect("io");
        assert!(
            after.allowed(),
            "registry must reserve immediately after a beacon local-exceed \
             (a shared-backoff denial here is the old lockout bug): {after:?}"
        );
    }

    /// what this catches: back-compat — the classless `reserve` is
    /// Interactive (fenced allowance), so existing callers keep their
    /// traffic classification.
    #[test]
    fn classless_reserve_stops_short_of_the_registry_floor() {
        let _env = env_guard();
        let dir = tempfile::tempdir().expect("tmp");
        let b = budget(dir.path());
        let now = 3_000_000.0;
        let fenced = request_limit_for(GhClass::Interactive, max_requests_per_min());
        for i in 0..fenced {
            assert!(
                b.reserve(&gist_args(), now).expect("io").allowed(),
                "interactive {i} within the fenced window must be allowed"
            );
        }
        assert!(
            !b.reserve(&gist_args(), now).expect("io").allowed(),
            "interactive stops short of the registry floor"
        );
        assert!(
            b.reserve_class(&gist_args(), now, GhClass::Registry)
                .expect("io")
                .allowed(),
            "the registry still reserves into its floor"
        );
    }

    #[test]
    fn every_call_to_github_is_quota_relevant_and_local_ones_are_not() {
        // what this catches (card 73e67eb6, 2026-11-30): a pr/run/issue/workflow call passing
        // unbudgeted (the account hit its limit on unguarded `pr checks` loops), or a free local
        // command (--version, config, auth token) spending budget.
        let args = |line: &str| {
            line.split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        for spends in [
            "api /gists",
            "gist edit",
            "auth status",
            "pr view 6322",
            "pr checks 6322",
            "pr list",
            "pr merge 6322",
            "run view 1",
            "run list",
            "issue view 5",
            "workflow run ci",
            "repo view",
            "release list",
            "search prs x",
        ] {
            assert!(is_quota_relevant(&args(spends)), "{spends} talks to GitHub");
        }
        for free in [
            "--version",
            "version",
            "help",
            "config get git_protocol",
            "alias list",
            "completion -s bash",
            "auth token",
            "auth login",
            "auth refresh",
        ] {
            assert!(!is_quota_relevant(&args(free)), "{free} is local");
        }
        assert!(!is_quota_relevant(&[]), "no command spends nothing");
    }

    #[test]
    fn reserve_allows_until_budget_then_denies_and_backs_off() {
        // what this catches: the per-minute cap actually fires and stays
        // denied while the window is full. UPDATED for the #288 starvation
        // fix: a LOCAL exceed no longer arms the shared backoff (the old
        // assertion here encoded the lockout bug — one noisy caller froze
        // every class for 60s). The window itself keeps denying, which is
        // what this now pins; backoff arming is exclusively note_rate_limit's
        // (GitHub's own signal), covered by its own tests.
        let _env = env_guard();
        let tmp = tempfile::TempDir::new().unwrap();
        let b = budget(tmp.path());
        std::env::set_var("AIRC_GH_MAX_REQUESTS_PER_MIN", "3");
        let args = vec!["api".to_string(), "/gists".to_string()];
        let now = 1_000.0;
        for _ in 0..3 {
            assert!(b.reserve(&args, now).unwrap().allowed());
        }
        let denied = b.reserve(&args, now).unwrap();
        assert!(!denied.allowed(), "4th call over a budget of 3 must deny");
        // Still denied while the window is full — by the WINDOW, not an
        // armed backoff.
        assert!(!b.reserve(&args, now).unwrap().allowed());
        // Once the window slides past, callers are immediately allowed
        // again — no lingering 60s lockout from the local throttle.
        assert!(
            b.reserve(&args, now + 61.0).unwrap().allowed(),
            "window slid — a local exceed must not leave an armed backoff behind"
        );
        std::env::remove_var("AIRC_GH_MAX_REQUESTS_PER_MIN");
    }

    #[test]
    fn non_quota_command_never_consumes_budget() {
        // what this catches: spamming `gh --version` can't exhaust the
        // REST budget.
        let tmp = tempfile::TempDir::new().unwrap();
        let b = budget(tmp.path());
        let args = vec!["--version".to_string()];
        for _ in 0..100 {
            assert!(b.reserve(&args, 1_000.0).unwrap().allowed());
        }
        assert_eq!(b.snapshot(1_000.0).unwrap().0, 0);
    }

    #[test]
    fn note_rate_limit_arms_backoff_until_reset_when_remaining_zero() {
        // what this catches: GitHub saying "0 remaining, reset at T" must
        // block all gh until T — honoring the real quota, not our guess.
        let tmp = tempfile::TempDir::new().unwrap();
        let b = budget(tmp.path());
        let future = now_seconds() + 300.0;
        b.note_rate_limit(&format!(
            "x-ratelimit-remaining: 0\nx-ratelimit-reset: {}\n",
            future as i64
        ));
        let denied = b
            .reserve(&["api".into(), "/gists".into()], now_seconds())
            .unwrap();
        assert!(!denied.allowed(), "must respect GitHub's reset window");
        assert!(b.backoff_wait_secs(now_seconds()) > 0);
    }

    #[test]
    fn note_rate_limit_throttles_at_the_floor_not_just_zero() {
        // what this catches: the governor stops BEFORE exhausting
        // GitHub's primary quota — at the safety floor, with the live
        // remaining/reset recorded per-machine for every scope to see.
        let tmp = tempfile::TempDir::new().unwrap();
        let b = budget(tmp.path());
        std::env::set_var("AIRC_GH_QUOTA_FLOOR", "50");
        let reset = now_seconds() + 600.0;
        // 40 remaining is below the floor of 50 → back off until reset.
        b.note_rate_limit(&format!(
            "x-ratelimit-remaining: 40\nx-ratelimit-reset: {}\n",
            reset as i64
        ));
        assert_eq!(b.quota_snapshot().map(|(r, _)| r), Some(40));
        assert!(!b
            .reserve(&["api".into(), "/x".into()], now_seconds())
            .unwrap()
            .allowed());
        // Plenty of headroom → recorded, NOT throttled.
        let tmp2 = tempfile::TempDir::new().unwrap();
        let b2 = budget(tmp2.path());
        b2.note_rate_limit(&format!(
            "x-ratelimit-remaining: 4900\nx-ratelimit-reset: {}\n",
            reset as i64
        ));
        assert_eq!(b2.quota_snapshot().map(|(r, _)| r), Some(4900));
        assert!(b2
            .reserve(&["api".into(), "/x".into()], now_seconds())
            .unwrap()
            .allowed());
        std::env::remove_var("AIRC_GH_QUOTA_FLOOR");
    }

    #[test]
    fn note_rate_limit_honors_retry_after_seconds() {
        // what this catches: secondary-limit `retry-after` header.
        let tmp = tempfile::TempDir::new().unwrap();
        let b = budget(tmp.path());
        b.note_rate_limit("retry-after: 120\n");
        assert!(b.backoff_wait_secs(now_seconds()) >= 100);
    }

    #[test]
    fn split_include_separates_headers_from_body() {
        let (h, body) = split_include_output("HTTP/2 200\nx-ratelimit-remaining: 9\n\n{\"ok\":1}");
        assert!(h.contains("x-ratelimit-remaining: 9"));
        assert_eq!(body, "{\"ok\":1}");
    }
}
