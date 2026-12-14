//! Cross-platform IPC listener + accept loop.
//!
//! Each accepted connection is handled in its own task: read one
//! length-framed request, dispatch, write one length-framed response,
//! close. Attach streams keep writing response frames on the same
//! connection.
//!
//! Transport varies by platform via `IpcListener`:
//!   - Unix: Unix-domain socket at `<home>/daemon.sock`
//!   - Windows: named pipe at `\\.\pipe\airc-core-<home>`
//!
//! Shutdown: the state's `shutdown` notifier wakes the accept loop;
//! the loop runs the transport's `cleanup` (unlinks the socket file
//! on Unix; no-op on Windows) and returns.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fs2::FileExt;
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use airc_bus::envelope::{Cursor, DeliveryClass, Envelope, Kind};
use airc_bus::{Filter, Seq};
use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSink, StderrJsonDiagnosticSink,
};
use airc_ipc::codec::{read_frame, write_encoded_frame, write_frame};
use airc_ipc::request::{AttachRequest, AttachStart, Request};
use airc_ipc::response::Response;
use airc_ipc::transport::{IpcAcceptError, IpcListener, IpcStream};

use crate::handlers::dispatch;
use crate::state::DaemonState;

/// What can go wrong running the daemon.
#[derive(Debug)]
pub enum DaemonError {
    /// Another daemon already owns this IPC endpoint.
    AlreadyRunning(PathBuf),
    /// Socket bind or connection I/O failure.
    Io(std::io::Error),
    /// Listener failure, retaining the accept operation and OS error.
    Accept(IpcAcceptError),
    /// Could not remove a stale socket file from a prior daemon
    /// instance.
    StaleSocket(std::io::Error),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonError::AlreadyRunning(path) => {
                write!(f, "daemon already running on {}", path.display())
            }
            DaemonError::Io(error) => write!(f, "daemon I/O: {error}"),
            DaemonError::Accept(error) => write!(f, "daemon accept: {error}"),
            DaemonError::StaleSocket(error) => {
                write!(f, "stale socket cleanup: {error}")
            }
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DaemonError::AlreadyRunning(_) => None,
            DaemonError::Io(error) | DaemonError::StaleSocket(error) => Some(error),
            DaemonError::Accept(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for DaemonError {
    fn from(error: std::io::Error) -> Self {
        DaemonError::Io(error)
    }
}

/// Run the daemon: bind the IPC listener, serve connections until
/// shutdown. Returns when the shutdown notifier fires (typically from
/// a Stop request handler), the temp-home idle watchdog trips (card
/// f122b5b5), or the listener errors.
pub async fn run(state: Arc<DaemonState>, socket_path: PathBuf) -> Result<(), DaemonError> {
    run_with_startup_check(state, socket_path, || Ok(())).await
}

/// Complete caller-owned startup admission at the actual bind boundary. On any
/// bind failure the check is dropped; a rejected check cleans the new endpoint
/// before any request can be served. Embedded runtimes can use `run` directly.
pub async fn run_with_startup_check(
    state: Arc<DaemonState>,
    socket_path: PathBuf,
    bound: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), DaemonError> {
    // #355: a contended lock is not automatically "already running" — the
    // holder must PROVE it serves (request-response ping). A wedged holder
    // is reclaimed via the pidfile kill-handle and the acquire retried
    // once; a responsive holder keeps the lock and we bow out as before.
    let _guard = match DaemonBindGuard::acquire(&socket_path) {
        Ok(guard) => guard,
        Err(DaemonError::AlreadyRunning(path)) => {
            match crate::reclaim::reclaim_wedged_holder(&state.home, &socket_path).await {
                Some(()) => DaemonBindGuard::acquire(&socket_path)
                    .map_err(|_| DaemonError::AlreadyRunning(path))?,
                None => return Err(DaemonError::AlreadyRunning(path)),
            }
        }
        Err(error) => return Err(error),
    };
    cleanup_stale_socket(&socket_path).map_err(DaemonError::StaleSocket)?;
    let listener = IpcListener::bind(&socket_path).await?;
    if let Err(error) = bound() {
        listener.cleanup();
        return Err(error.into());
    }

    // Card f122b5b5: write `<home>/daemon.pid` once the bind guard is
    // held (only the WINNING daemon for this socket writes), so test
    // harnesses and operators have a portable kill handle for daemons
    // they spawned. Removed on graceful exit by the guard below.
    let _pid_file = PidFileGuard::write(&state.home);

    // Card f122b5b5 belt-and-braces: a daemon whose home is temp-rooted
    // (#1150 detection) is a hermetic test daemon — if its test runner
    // dies without tearing it down (SIGKILL escapes every Drop guard),
    // it must exit BY ITSELF once no client has been connected for the
    // idle window. Production homes never start this watchdog.
    let idle_tracker = IdleTracker::new(state.clone());
    let watchdog = spawn_temp_home_idle_watchdog(&state, &idle_tracker);
    // The work board's rebuild driver runs only in the daemon that holds the bind guard: a
    // daemon that lost it exits and must not write.
    let _work_rows = AbortOnDrop(tokio::spawn({
        let (sink, wake) = (state.work_rows.sink.clone(), state.work_rows.wake.clone());
        async move {
            let error = airc_work_store::rebuild_rooms(sink, wake).await;
            eprintln!("airc work rows: the rebuild driver stopped: {error}");
        }
    }));

    // Keep ONE `Notified` future alive across loop iterations. `select!`
    // otherwise creates and drops a fresh `notified()` each turn, leaving
    // a window between iterations where no waiter is registered. `Stop`
    // signals shutdown with `notify_waiters()`, which wakes only the
    // waiters registered at that instant and stores no permit — so a
    // notify landing in that window is LOST and the daemon never exits
    // (`accept()` then blocks forever waiting for a connection that never
    // comes). A persistently-registered pinned waiter cannot miss it.
    let shutdown = state.shutdown.notified();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                break;
            }
            accept = listener.accept() => {
                let stream = match accept {
                    Ok(stream) => stream,
                    Err(error) => {
                        let recoverable = error.is_client_disconnect();
                        let event = if recoverable {
                            DiagnosticEvent::warn(
                                DiagnosticComponent::Daemon,
                                DiagnosticCode::IpcAcceptFailed,
                                "IPC client disconnected before accept; next pipe remains available",
                            )
                        } else {
                            DiagnosticEvent::error(
                                DiagnosticComponent::Daemon,
                                DiagnosticCode::IpcAcceptFailed,
                                "IPC listener failed; daemon is exiting",
                            )
                        };
                        let mut event = event
                            .with_field("stage", error.stage())
                            .with_field("recoverable", recoverable)
                            .with_field("error", &error);
                        if let Some(code) = error.raw_os_error() {
                            event = event.with_field("os_error", code);
                        }
                        StderrJsonDiagnosticSink.emit(event);
                        if recoverable {
                            // A new pipe awaits a new client. No retry of the
                            // failed handle, polling timer, or generic error loop.
                            continue;
                        }
                        return Err(DaemonError::Accept(error));
                    }
                };
                let state = state.clone();
                let connection = idle_tracker.connection_opened();
                tokio::spawn(async move {
                    // Held for the connection's whole life; dropping it
                    // stamps the idle clock for the watchdog.
                    let _connection = connection;
                    if let Err(error) = handle_connection(stream, state).await {
                        StderrJsonDiagnosticSink.emit(
                            DiagnosticEvent::error(
                                DiagnosticComponent::Daemon,
                                DiagnosticCode::ConnectionError,
                                "daemon connection error",
                            )
                            .with_field("error", error),
                        );
                    }
                });
            }
        }
    }

    // Best-effort transport cleanup. On Unix this unlinks the
    // socket file; on Windows named pipes are GCd when handles
    // close, so the call is a no-op.
    listener.cleanup();
    if let Some(watchdog) = watchdog {
        watchdog.abort();
    }
    Ok(())
}

/// A task that lives exactly as long as the serve loop, however it returns.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Default idle window for the temp-home self-exit policy: five
/// minutes without a single connected client. Long enough that a
/// healthy test (bounded waits, card d2ba719c) never trips it;
/// short enough that an orphaned daemon frees its RAM + event loop
/// promptly instead of accumulating by the hundreds (card f122b5b5:
/// 800+ leaked temp-home daemons killed by hand in one session).
const TEMP_HOME_IDLE_EXIT_DEFAULT: Duration = Duration::from_secs(300);

/// Env override for the idle window, in milliseconds
/// (`AIRC_TEMP_HOME_IDLE_EXIT_MS`). Exists so the self-exit tests can
/// run the policy in seconds, not minutes; a malformed value falls
/// back to the default LOUDLY rather than disabling the policy.
const TEMP_HOME_IDLE_EXIT_ENV: &str = "AIRC_TEMP_HOME_IDLE_EXIT_MS";

fn temp_home_idle_exit_window() -> Duration {
    let Some(raw) = std::env::var_os(TEMP_HOME_IDLE_EXIT_ENV) else {
        return TEMP_HOME_IDLE_EXIT_DEFAULT;
    };
    match raw.to_str().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(ms) if ms > 0 => Duration::from_millis(ms),
        _ => {
            eprintln!(
                "airc daemon: ignoring malformed {TEMP_HOME_IDLE_EXIT_ENV}={raw:?} — \
                 using default {TEMP_HOME_IDLE_EXIT_DEFAULT:?}"
            );
            TEMP_HOME_IDLE_EXIT_DEFAULT
        }
    }
}

/// Card f122b5b5: when the daemon's home is temp-rooted (#1150's
/// detection — hermetic test/CI daemon, never production), spawn a
/// watchdog that fires the shutdown notifier once no client has been
/// connected for the idle window. Returns `None` for production homes
/// — the policy cannot touch them by construction.
fn spawn_temp_home_idle_watchdog(
    state: &Arc<DaemonState>,
    tracker: &Arc<IdleTracker>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !airc_core::scope_home_is_temp_rooted(&state.home) {
        return None;
    }
    let window = temp_home_idle_exit_window();
    eprintln!(
        "airc daemon: temp-home idle self-exit policy ACTIVE (card f122b5b5) — home {} is \
         temp-rooted; exiting after {window:?} with no connected client \
         (override: {TEMP_HOME_IDLE_EXIT_ENV})",
        state.home.display()
    );
    let state = state.clone();
    let tracker = tracker.clone();
    // Poll often enough that a test-configured sub-second window trips
    // promptly, but never busier than 20Hz and never lazier than 5s.
    let poll = (window / 10).clamp(Duration::from_millis(50), Duration::from_secs(5));
    Some(tokio::spawn(async move {
        loop {
            tokio::time::sleep(poll).await;
            let Some(idle) = tracker.idle_for() else {
                continue; // a client is connected — never exit under it
            };
            if idle >= window {
                eprintln!(
                    "airc daemon: temp-home idle self-exit (card f122b5b5) — no client \
                     connected for {idle:?} (window {window:?}) and home {} is temp-rooted; \
                     shutting down",
                    state.home.display()
                );
                state.shutdown.notify_waiters();
                return;
            }
        }
    }))
}

/// Tracks live connections + the instant the daemon last went idle,
/// for the temp-home self-exit watchdog. Time is stored as millis
/// elapsed since `start` so the hot paths stay lock-free atomics.
struct IdleTracker {
    start: Instant,
    /// The live-connection count lives on `DaemonState::connections`
    /// (one fact, one place — `Status` reports the same number).
    state: Arc<DaemonState>,
    last_activity_ms: AtomicU64,
}

impl IdleTracker {
    fn new(state: Arc<DaemonState>) -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            state,
            last_activity_ms: AtomicU64::new(0),
        })
    }

    /// Register a newly accepted connection. The returned guard MUST
    /// live as long as the connection task — its Drop is what marks
    /// the connection closed and stamps the idle clock.
    fn connection_opened(self: &Arc<Self>) -> ConnectionGuard {
        self.state.connections.fetch_add(1, Ordering::SeqCst);
        ConnectionGuard(self.clone())
    }

    /// `Some(duration since the daemon last had a client)` when no
    /// client is connected; `None` while any connection is live.
    fn idle_for(&self) -> Option<Duration> {
        if self.state.connections.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let last = Duration::from_millis(self.last_activity_ms.load(Ordering::SeqCst));
        Some(self.start.elapsed().saturating_sub(last))
    }

    fn stamp_activity(&self) {
        let elapsed_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_activity_ms.store(elapsed_ms, Ordering::SeqCst);
    }
}

/// Drop = connection closed: decrement the live count and stamp the
/// idle clock so the watchdog's window starts from the LAST disconnect,
/// not daemon start.
struct ConnectionGuard(Arc<IdleTracker>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.stamp_activity();
        self.0.state.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Card f122b5b5: `<home>/daemon.pid` — written while the daemon runs,
/// removed on graceful exit. Best-effort and informational: readers
/// (test teardown guards, operators) must verify liveness before
/// trusting it. Failure to write is loud but non-fatal — a daemon that
/// can't record its pid still serves.
struct PidFileGuard {
    path: PathBuf,
}

impl PidFileGuard {
    fn write(home: &Path) -> Option<Self> {
        let path = home.join("daemon.pid");
        match std::fs::write(&path, format!("{}\n", std::process::id())) {
            Ok(()) => Some(Self { path }),
            Err(error) => {
                eprintln!(
                    "airc daemon: could not write pid file {} ({error}) — teardown \
                     guards will not find this daemon by pid",
                    path.display()
                );
                None
            }
        }
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct DaemonBindGuard {
    file: std::fs::File,
}

impl DaemonBindGuard {
    fn acquire(socket_path: &Path) -> Result<Self, DaemonError> {
        // The lock sits beside the socket in the machine-account home
        // (`~/.airc/daemon-v<N>.sock.lock`) — no temp dir, no hashing.
        // Same owner ⇒ same socket path ⇒ same lock ⇒ one daemon.
        let lock_path = lock_path_for(socket_path);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        if let Err(error) = file.try_lock_exclusive() {
            if is_lock_contended(&error) {
                return Err(DaemonError::AlreadyRunning(socket_path.to_path_buf()));
            }
            return Err(DaemonError::Io(error));
        }
        Ok(Self { file })
    }
}

fn is_lock_contended(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::PermissionDenied
    ) || error.raw_os_error() == Some(33)
}

impl Drop for DaemonBindGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// `<socket>.lock` beside the socket. The socket path is already unique
/// per machine account, so the lock inherits that uniqueness — no temp
/// dir, no hashing.
fn lock_path_for(socket_path: &Path) -> PathBuf {
    let mut raw = socket_path.as_os_str().to_os_string();
    raw.push(".lock");
    PathBuf::from(raw)
}

/// If the previous daemon left a stale socket file behind, unlink
/// it. If a process is actively holding it (live daemon), bail with
/// AddrInUse rather than silently steal the listener.
///
/// Unix only — named pipes on Windows don't leave a filesystem
/// entry, so there's nothing to clean and the OS itself rejects
/// duplicate binders.
#[cfg(unix)]
fn cleanup_stale_socket(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            format!("daemon already running on {}", path.display()),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn cleanup_stale_socket(_path: &Path) -> std::io::Result<()> {
    // Windows named pipes self-clean; duplicate-binder protection
    // comes from `ServerOptions::first_pipe_instance(true)` set in
    // the transport layer.
    Ok(())
}

/// Handle one connection: read one length-framed request, dispatch,
/// write one length-framed response, drop. No half-close on the read
/// side — Unix sockets can `shutdown` to signal EOF, but Windows named
/// pipes have no half-close.
async fn handle_connection(stream: IpcStream, state: Arc<DaemonState>) -> Result<(), DaemonError> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = reader;

    let request: Request = match read_frame(&mut reader).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(error) => {
            let response = Response::Error {
                message: format!("could not parse request: {error}"),
            };
            write_response(&mut writer, &response).await?;
            return Ok(());
        }
    };

    if let Request::Attach(attach) = request {
        return stream_attach(reader, writer, state, attach).await;
    }

    if let Request::AttachAddressed(attach) = request {
        return crate::addressed_connection::serve(reader, writer, state, attach.peer).await;
    }
    let response = dispatch(state, request).await;
    write_response(&mut writer, &response).await?;
    // Drop reader+writer (and thus the underlying stream) so the
    // client's read sees EOF promptly.
    Ok(())
}

mod attach;
use attach::*;

#[cfg(test)]
mod tests;
