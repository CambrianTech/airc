//! Card 00e3aa39 Sub-2 — `ReqwestGhClient`: direct GitHub REST via reqwest.
//!
//! The library's HTTP client (card 73e67eb6 moved it here from airc-cli, so a library user, such
//! as continuum's code/github, gets the same client the merger uses). Every request it sends,
//! each page and each 401 retry included, is reserved in the account's budget by its
//! [`GhMeter`] just before it leaves, and every response's rate-limit headers go back to that
//! budget, so the budget follows GitHub's own count. The gh-CLI subprocess client stays the airc
//! CLI's backend choice.

use async_trait::async_trait;

use super::client::{
    map_spawn_error, parse_issue_view, BranchCheckRollupArgs, GhCheck, GhClient, GhError,
    IssueCreateArgs, IssueCreated, IssueView, IssueViewArgs, MergeReceipt, PrCommentArgs,
    PrCommented, PrCreateArgs, PrCreated, PrDiffArgs, PrEditBaseArgs, PrForBranchArgs, PrMergeArgs,
    PrSummary, PrView, PrViewArgs,
};
use super::governor::GhClass;
use super::meter::GhMeter;
use tokio::process::Command;

/// The rate-limit headers of one GitHub response as `name: value` lines, the text
/// [`GhBudget::note_rate_limit`] reads.
fn rate_limit_headers(response: &reqwest::Response) -> String {
    ["x-ratelimit-remaining", "x-ratelimit-reset", "retry-after"]
        .iter()
        .filter_map(|name| {
            response
                .headers()
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(|value| format!("{name}: {value}\n"))
        })
        .collect()
}

// ============================================================================
// Card 00e3aa39 Sub-2 — ReqwestGhClient: direct GitHub REST via reqwest.
//
// Replaces the ShellGhClient's gh-subprocess cost (525ms/call measured on M2
// release; see Sub-1's bench at #1082) with HTTP/2 keep-alive against the
// GitHub REST API. Acceptance criterion: < 131ms/call on the same bench.
//
// Implementation surface mirrors ShellGhClient — same GhClient trait, same
// typed errors, so swap is a one-line change at the call site. Auth comes
// from GH_TOKEN/GITHUB_TOKEN env first, fallback to a one-time `gh auth
// token` spawn (cached for the process lifetime; on an HTTP 401 the chain
// re-runs ONCE and the request retries with the fresh token — card
// 09cd0afb Sub-3, because gh tokens rotate mid-session and a long-lived
// merger daemon must survive that without a restart).
// ============================================================================

/// Test seam for the 401-refresh tests: replaces the env/gh-spawn token
/// resolution chain so "stale cached token → fresh resolved token" is
/// observable without racy env mutation. Never compiled into production.
#[cfg(any(test, feature = "mock"))]
type TokenResolver = std::sync::Arc<dyn Fn(TokenSource) -> Result<String, GhError> + Send + Sync>;

/// Where a token is read from. A daemon is spawned with the token it was handed in `GH_TOKEN`, so
/// once that token is rotated the environment only ever returns the stale copy: a 401 must read
/// the credential store instead, or the registry stays dead until restart (Cormac on #1743).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    /// First resolution: `GH_TOKEN`, then `GITHUB_TOKEN`, then `gh auth token`.
    EnvironmentFirst,
    /// After a 401: `gh auth token` with both variables removed from its environment, so gh reads
    /// its own credential store rather than echoing the rejected token back.
    CredentialStore,
}

/// Direct-HTTP [`GhClient`] backed by `reqwest`. One shared `reqwest::Client`
/// across calls so the TCP+TLS handshake amortises — that's where the
/// gh-spawn win over `ShellGhClient` comes from.
#[derive(Clone)]
pub struct ReqwestGhClient {
    http: reqwest::Client,
    /// Resolved bearer token. `RwLock<Option<…>>` (not `OnceLock`) so a
    /// 401 can evict and replace it — gh API tokens rotate mid-process
    /// (documented operational fact), and `OnceLock` made that fatal
    /// until restart. Happy path cost is one uncontended read-lock +
    /// one `String` clone per request, same as the old `get().clone()`.
    token: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// API origin. `https://api.github.com` in production; tests point
    /// it at a local listener so the wire shape (auth header, accept,
    /// api-version) is pinned without touching live GitHub.
    api_base: String,
    /// Reserves each request in the account budget and hears each response's rate-limit headers.
    meter: GhMeter,
    /// The file names each gist held when this client last read or wrote it, so rewriting a
    /// document deletes its stale parts without another read (`reqwest_client/gists.rs`).
    gist_files: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>>,
    #[cfg(any(test, feature = "mock"))]
    test_resolver: Option<TokenResolver>,
}

// Card c1090a24: manual Debug — the derived impl would print the
// resolved bearer token through any `{:?}` of the client (merger logs,
// error contexts). The token is NEVER logged; only whether one has
// been resolved yet.
impl std::fmt::Debug for ReqwestGhClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let resolved = match self.token.read() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        };
        f.debug_struct("ReqwestGhClient")
            .field("api_base", &self.api_base)
            .field("token", &resolved.then_some("<redacted>"))
            .finish_non_exhaustive()
    }
}

impl ReqwestGhClient {
    /// Build a client with the standard user-agent and timeouts. Token
    /// resolution is deferred to the first call (`ensure_token`) so
    /// construction is cheap and infallible — operators who never call
    /// methods don't pay an auth-spawn cost.
    pub fn new(class: GhClass) -> Result<Self, GhError> {
        Self::metered(GhMeter::account(class))
    }

    fn metered(meter: GhMeter) -> Result<Self, GhError> {
        let http = reqwest::Client::builder()
            .user_agent("airc-merger/1.0 (+https://github.com/CambrianTech/airc)")
            // Connection + per-call timeouts catch a hung GitHub endpoint
            // before it stalls the merger tick. 15s matches the worst-case
            // ShellGhClient round-trip we observed.
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            // Card 73e67eb6: every redirect is a physical request, so send_once follows the ones it
            // follows through the meter; the client itself follows none.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| GhError::Process(std::io::Error::other(e.to_string())))?;
        Ok(Self {
            http,
            token: std::sync::Arc::new(std::sync::RwLock::new(None)),
            api_base: "https://api.github.com".to_string(),
            meter,
            gist_files: std::sync::Arc::default(),
            #[cfg(any(test, feature = "mock"))]
            test_resolver: None,
        })
    }

    /// Test seam: a client aimed at a local listener with a pre-resolved
    /// token. Lets the wire-shape tests pin the Authorization header
    /// without env mutation (racy under parallel tests) or live GitHub.
    #[cfg(any(test, feature = "mock"))]
    pub fn for_test(api_base: String, token: String) -> Result<Self, GhError> {
        // its own budget dir, so a test never writes the account's shared one
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("airc-gh-test-{}-{n}", std::process::id()));
        Self::for_test_metered(
            api_base,
            token,
            GhMeter::new(super::governor::GhBudget::at(dir), GhClass::Interactive),
        )
    }

    /// Test seam: [`Self::for_test`] reserving in `meter`, so a test can arm its backoff or read
    /// its count.
    #[cfg(any(test, feature = "mock"))]
    pub fn for_test_metered(
        api_base: String,
        token: String,
        meter: GhMeter,
    ) -> Result<Self, GhError> {
        let client = Self::metered(meter)?;
        client.store_token(token);
        Ok(Self { api_base, ..client })
    }

    /// Test seam for the 401-refresh path: like [`Self::for_test`] but
    /// the resolution chain is replaced by `resolver`, so a refresh
    /// observably swaps `initial_token` for whatever `resolver` yields.
    #[cfg(any(test, feature = "mock"))]
    pub fn for_test_with_resolver(
        api_base: String,
        initial_token: String,
        resolver: TokenResolver,
    ) -> Result<Self, GhError> {
        let mut client = Self::for_test(api_base, initial_token)?;
        client.test_resolver = Some(resolver);
        Ok(client)
    }

    /// Read the cached token, surviving lock poisoning (a panicked
    /// holder can't corrupt an `Option<String>` — the value is either
    /// the old token or the new one, both valid states).
    fn cached_token(&self) -> Option<String> {
        match self.token.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Replace the cached token.
    fn store_token(&self, token: String) {
        let mut guard = match self.token.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(token);
    }

    /// Run the token resolution chain, IGNORING the cache. Tries
    /// `GH_TOKEN` then `GITHUB_TOKEN` env first (cheap, what CI
    /// typically provides; same precedence as the gh CLI itself);
    /// falls back to a `gh auth token` spawn (~50ms). Used for both
    /// first resolution and the 401-triggered refresh — the keychain
    /// copy `gh auth token` reads usually outlives a rotated env copy,
    /// so the re-spawn is the part that actually rescues a long-lived
    /// daemon.
    async fn resolve_token_uncached(&self, source: TokenSource) -> Result<String, GhError> {
        #[cfg(any(test, feature = "mock"))]
        if let Some(resolver) = &self.test_resolver {
            return resolver(source);
        }
        if source == TokenSource::EnvironmentFirst {
            for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
                if let Ok(env) = std::env::var(var) {
                    if !env.is_empty() {
                        return Ok(env);
                    }
                }
            }
        }
        // gh-auth-token spawn: the only gh process this client starts. gh itself prints GH_TOKEN
        // when it is set, so both variables are removed and gh answers from its credential store.
        let output = Command::from(airc_core::process::background(
            airc_core::gh_executable::resolve(),
        ))
        .args(["auth", "token"])
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .await
        .map_err(map_spawn_error)?;
        if !output.status.success() {
            return Err(GhError::AuthRequired {
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if token.is_empty() {
            return Err(GhError::AuthRequired {
                stderr: "`gh auth token` returned empty".to_string(),
            });
        }
        Ok(token)
    }

    /// Cached-token fast path: no resolution cost per request once a
    /// token is held; first call resolves and caches.
    async fn ensure_token(&self) -> Result<String, GhError> {
        if let Some(token) = self.cached_token() {
            return Ok(token);
        }
        let token = self
            .resolve_token_uncached(TokenSource::EnvironmentFirst)
            .await?;
        self.store_token(token.clone());
        Ok(token)
    }

    /// 401 path (card 09cd0afb Sub-3): bypass the cache, re-run the
    /// resolution chain once, replace the cached token, return it. A
    /// resolution failure here propagates loudly — there is no silent
    /// fallback to the shell backend.
    async fn refresh_token(&self) -> Result<String, GhError> {
        let token = self
            .resolve_token_uncached(TokenSource::CredentialStore)
            .await?;
        self.store_token(token.clone());
        Ok(token)
    }

    /// Build one authenticated request: GitHub Accept + api-version
    /// headers, bearer auth, optional JSON body.
    fn build_request<B>(
        &self,
        method: reqwest::Method,
        url: &str,
        token: &str,
        body: Option<&B>,
        accept: &str,
    ) -> reqwest::RequestBuilder
    where
        B: serde::Serialize + ?Sized,
    {
        let mut request = self
            .http
            .request(method, url)
            .header(reqwest::header::ACCEPT, accept)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(body) = body {
            request = request.json(body);
        }
        request
    }

    /// Send an authenticated request with EXACTLY ONE 401-triggered
    /// token refresh + retry (card 09cd0afb Sub-3). On the first 401,
    /// the resolution chain re-runs (cache bypassed, `gh auth token`
    /// re-spawned) and the request retries with the fresh token. If the
    /// retry also 401s, fail loudly with an actionable error — never a
    /// retry storm, never a silent fallback. Non-401 responses (success
    /// or otherwise) are returned to the caller for status handling.
    async fn send_authed<B>(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&B>,
    ) -> Result<reqwest::Response, GhError>
    where
        B: serde::Serialize + ?Sized + Sync,
    {
        self.send_authed_as(method, url, body, JSON_MEDIA_TYPE)
            .await
    }

    /// A body-less request answered in `accept` (the diff media type) rather than JSON.
    async fn send_authed_accepting(
        &self,
        method: reqwest::Method,
        url: &str,
        accept: &str,
    ) -> Result<reqwest::Response, GhError> {
        self.send_authed_as(method, url, NO_BODY, accept).await
    }

    /// One request and the redirects GitHub answers it with, each a physical request: reserved in
    /// the account budget immediately before it leaves (a response that spent the limit holds the
    /// next request, even within one verb), and its rate-limit headers given back to the budget.
    /// The HTTP client follows no redirect itself (see [`Self::metered`]); GitHub redirects a
    /// renamed or moved repository (301 for reads, 307 otherwise), so those are followed here,
    /// method and body kept, through the same meter.
    async fn send_once<B>(
        &self,
        method: reqwest::Method,
        url: &str,
        token: &str,
        body: Option<&B>,
        accept: &str,
    ) -> Result<reqwest::Response, GhError>
    where
        B: serde::Serialize + ?Sized + Sync,
    {
        let mut visited: Vec<reqwest::Url> = Vec::new();
        let mut target = url.to_string();
        loop {
            self.meter
                .reserve(vec!["api".to_string(), format!("{method} {target}")])
                .await?;
            let response = self
                .build_request(method.clone(), &target, token, body, accept)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            self.meter.note(&rate_limit_headers(&response));
            if !matches!(response.status().as_u16(), 301 | 302 | 307 | 308) {
                return Ok(response);
            }
            visited.push(response.url().clone());
            target = self.followable_location(&response, &visited)?.to_string();
        }
    }

    /// Where a redirect leads, when this client follows it: within its API origin (the bearer
    /// token never leaves it) and never back to a URL this request already visited.
    fn followable_location(
        &self,
        response: &reqwest::Response,
        visited: &[reqwest::Url],
    ) -> Result<reqwest::Url, GhError> {
        let refused = |reason: String| GhError::RedirectRefused {
            url: response.url().to_string(),
            reason,
        };
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| refused("no Location header".to_string()))?;
        let next = response
            .url()
            .join(location)
            .map_err(|error| refused(format!("Location {location:?}: {error}")))?;
        let origin = reqwest::Url::parse(&self.api_base)
            .map_err(|error| refused(format!("API origin {:?}: {error}", self.api_base)))?
            .origin();
        if next.origin() != origin {
            return Err(refused(format!("{next} is outside {}", self.api_base)));
        }
        if visited.contains(&next) {
            return Err(refused(format!("{next} was already visited")));
        }
        Ok(next)
    }

    /// Map a non-2xx response to its typed error. A rate-limit refusal also reaches the budget:
    /// a secondary-limit 403 carries neither `retry-after` nor a spent primary count, so its
    /// headers alone arm nothing, and the next request would go out at once (Cormac on #1743,
    /// F2). Its body names the limit, which the budget turns into GitHub's documented wait.
    async fn http_error_status(
        &self,
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> GhError {
        let error = map_http_error_status(status, response).await;
        if let GhError::RateLimited { stderr } = &error {
            self.meter.note(stderr);
        }
        error
    }

    /// Decode a 2xx JSON response as `T`; any other status is the typed HTTP error.
    async fn decode<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, GhError> {
        let status = response.status();
        if !status.is_success() {
            return Err(self.http_error_status(status, response).await);
        }
        response.json::<T>().await.map_err(map_reqwest_error)
    }

    async fn send_authed_as<B>(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<&B>,
        accept: &str,
    ) -> Result<reqwest::Response, GhError>
    where
        B: serde::Serialize + ?Sized + Sync,
    {
        let token = self.ensure_token().await?;
        let first = self
            .send_once(method.clone(), url, &token, body, accept)
            .await?;
        if first.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(first);
        }
        // Token expired/rotated mid-process. One refresh, one retry.
        drop(first);
        let fresh = self.refresh_token().await?;
        let second = self.send_once(method, url, &fresh, body, accept).await?;
        if second.status() == reqwest::StatusCode::UNAUTHORIZED {
            // The error names the resolution chain and the fix, never
            // the token values themselves.
            let github_said = second.text().await.unwrap_or_default();
            return Err(GhError::AuthRequired {
                stderr: format!(
                    "GitHub returned 401 twice for {url} — the cached token AND a freshly \
                     re-resolved one (GH_TOKEN → GITHUB_TOKEN → `gh auth token`) were both \
                     rejected. Re-authenticate (`gh auth login`) or rotate the GH_TOKEN / \
                     GITHUB_TOKEN env var. GitHub said: {github_said}"
                ),
            });
        }
        Ok(second)
    }

    /// Every check run at `revision` in `repo` (`owner/name`): the rollup at one commit, which
    /// never changes once its checks finish (a card's submitted head, `card_checks`).
    pub async fn checks_at(&self, repo: &str, revision: &str) -> Result<Vec<GhCheck>, GhError> {
        self.read_check_rollup(repo, revision).await
    }

    /// One checked paging boundary for both head checks and base allowances.
    /// The accumulator requires progress and caps the total, so this cannot
    /// chase an indefinitely growing rollup or return a partial green list.
    async fn read_check_rollup(&self, repo: &str, revision: &str) -> Result<Vec<GhCheck>, GhError> {
        use super::client::{CheckRunRollup, CheckRunsPage, CHECK_RUN_PAGE_SIZE};

        let mut rollup = CheckRunRollup::default();
        let mut page = 1;
        loop {
            let url = format!(
                "{}/repos/{repo}/commits/{revision}/check-runs?per_page={CHECK_RUN_PAGE_SIZE}&page={page}",
                self.api_base
            );
            let response = self
                .send_authed(reqwest::Method::GET, &url, NO_BODY)
                .await?;
            if !response.status().is_success() {
                return Err(self.http_error_status(response.status(), response).await);
            }
            let bytes = response.bytes().await.map_err(map_reqwest_error)?;
            let decoded: CheckRunsPage = serde_json::from_slice(&bytes)?;
            if rollup.push_page(decoded)? {
                return rollup.into_checks();
            }
            page += 1;
        }
    }
}

/// `None` body for GET-shaped calls through [`ReqwestGhClient::send_authed`]
/// (a typed `None` so the generic parameter is inferable).
const NO_BODY: Option<&serde_json::Value> = None;

// Card 00e3aa39 Sub-2: deliberately no `Default` impl. `new()` returns
// `Result<Self, GhError>` because the reqwest builder can in principle
// fail (TLS init, etc.); callers should handle that result rather than
// hiding it behind a panicking `Default`. clippy::expect_used (denied
// workspace-wide) caught the original `.expect("…")` shortcut.

/// `POST /repos/{owner}/{repo}/pulls` request body — the single source
/// of truth for the wire field names (pinned by the pr_create
/// wire-shape test). Holds no token; field set mirrors what the gh CLI
/// sends for `gh pr create --base <base>` (no draft flag → false).
#[derive(Debug, serde::Serialize)]
struct PrCreateRequest<'a> {
    title: &'a str,
    body: &'a str,
    head: &'a str,
    base: &'a str,
    draft: bool,
}

/// The slice of GitHub's create-PR response we consume; unknown fields
/// are ignored (GitHub adds fields freely).
#[derive(Debug, serde::Deserialize)]
struct PrCreateResponse {
    html_url: String,
    number: u64,
}

/// GitHub's JSON media type, and the one that answers a pull request as its unified diff.
const JSON_MEDIA_TYPE: &str = "application/vnd.github+json";
const DIFF_MEDIA_TYPE: &str = "application/vnd.github.diff";

/// A created comment: only its page is consumed.
#[derive(Debug, serde::Deserialize)]
struct HtmlUrl {
    html_url: String,
}

/// The slice of one open pull request `pulls?head=` lists.
#[derive(Debug, serde::Deserialize)]
struct OpenPull {
    number: u64,
    html_url: String,
    head: PullHead,
    base: PullBase,
}

#[derive(Debug, serde::Deserialize)]
struct PullHead {
    sha: String,
}

#[derive(Debug, serde::Deserialize)]
struct PullBase {
    r#ref: String,
}

/// Map a reqwest error into the typed GhError surface. Errors here
/// look like the gh-subprocess errors so callers don't have to
/// pattern-match on backend identity.
fn map_reqwest_error(error: reqwest::Error) -> GhError {
    if error.is_timeout() {
        GhError::Process(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            error.to_string(),
        ))
    } else if error.is_connect() {
        GhError::Process(std::io::Error::other(error.to_string()))
    } else if error.is_decode() {
        GhError::OutputParse(error.to_string())
    } else {
        GhError::GhExited {
            code: error.status().map(|s| s.as_u16() as i32),
            stderr: error.to_string(),
        }
    }
}

/// Map a non-2xx HTTP response to the typed GhError. Mirrors
/// ShellGhClient's classify_gh_failure shape so the merger's
/// existing error-handling paths work unchanged.
async fn map_http_error_status(status: reqwest::StatusCode, resp: reqwest::Response) -> GhError {
    let stderr = resp.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        if stderr.to_lowercase().contains("rate") {
            return GhError::RateLimited { stderr };
        }
        return GhError::AuthRequired { stderr };
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return GhError::NotInGithubRepo { stderr };
    }
    GhError::GhExited {
        code: Some(status.as_u16() as i32),
        stderr,
    }
}

#[path = "reqwest_client/verbs.rs"]
mod verbs;

#[path = "reqwest_client/gists.rs"]
mod gists;
pub use gists::account_gists;

#[cfg(test)]
#[path = "reqwest_client/tests.rs"]
mod tests;
