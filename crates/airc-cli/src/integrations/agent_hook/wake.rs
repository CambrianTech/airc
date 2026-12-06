//! An idle agent hears what is addressed to it (docs/AGENT-DELIVERY.md).
//!
//! Two parts, one owner each:
//! - **The wake** is one process per idle period. It holds this consumer's wake lock, carries the
//!   session's presence at the join's own cadence (presence has one owner: a hook call costs no
//!   message), and exits on the first event addressed to the consumer. A runtime whose background
//!   task wakes the session when it exits (Claude Code) is woken exactly when someone addresses it;
//!   nothing expires.
//! - **The stop gate** runs when the agent is about to go idle. It hands over what is addressed
//!   and undelivered, and asks once for a wake when none is armed.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use airc_core::process_incarnation::{Incarnation, Observed, Unobservable};
use airc_lib::AddressedWake;
use fs2::FileExt;

use super::{compose, consumer_id, io, prepare, HookOptions, HookRuntime};
use crate::client_id::current_client_id;

/// Whether a wake holds this consumer's lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wake {
    Armed,
    NotArmed,
}

impl Wake {
    /// Read by trying the lock: one we can take is one no wake holds. Never left held.
    pub(super) fn of(home: &Path, consumer: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let file = open_lock(home, consumer)?;
        match file.try_lock_exclusive() {
            Ok(()) => {
                file.unlock()?;
                Ok(Self::NotArmed)
            }
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(Self::Armed),
            Err(error) => Err(error.into()),
        }
    }

    /// The line a turn shows when the consumer has no wake, naming the one command that arms it.
    /// `client` is the session's identity as the hook knows it: the wake must read the same
    /// consumer the hooks and the stop gate deliver to, so the command binds it explicitly.
    pub(super) fn line(self, runtime: &HookRuntime, client: Option<&str>) -> Option<String> {
        let bind = client.map_or_else(String::new, |client| {
            format!(" --client {}", serde_json::json!(client))
        });
        match self {
            Self::Armed => None,
            Self::NotArmed => Some(format!(
                "AIRC wake is not armed for this session, so a message addressed to you waits until \
                 your next turn. Arm it: run `airc {} wake{bind}` as a background command. It exits \
                 on the next message addressed to you, which wakes you; arm it again after.",
                runtime.verb
            )),
        }
    }
}

fn lock_path(home: &Path, consumer: &str) -> PathBuf {
    let name: String = consumer
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    home.join("wake").join(format!("{name}.lock"))
}

fn open_lock(home: &Path, consumer: &str) -> Result<File, Box<dyn std::error::Error>> {
    let path = lock_path(home, consumer);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?)
}

/// Why a wake ended. Every ending is a wake: the session reads its digest next.
#[derive(Debug, PartialEq, Eq)]
enum WakeEnd {
    Woke(AddressedWake),
    AlreadyArmed,
    /// The process that started the wake (the session's shell) exited: nobody is left to wake.
    SessionEnded,
}

impl WakeEnd {
    fn line(&self) -> String {
        match self {
            Self::Woke(AddressedWake::Addressed { from, .. }) => {
                format!(
                    "airc wake: a message addressed to you arrived from {from}; read your digest"
                )
            }
            Self::Woke(AddressedWake::Lagged) => {
                "airc wake: the live feed lagged; read your digest for what was missed".into()
            }
            Self::Woke(AddressedWake::FeedClosed) => {
                "airc wake: the daemon's feed closed; run `airc join`".into()
            }
            Self::AlreadyArmed => "airc wake: already armed for this session".into(),
            Self::SessionEnded => "airc wake: the session that armed it ended".into(),
        }
    }
}

/// `airc <runtime>-hook wake`: wait for the first event addressed to this consumer, then exit.
/// `client` is the session the hook named (`--client`), else this process's own identity.
pub async fn run_wake(
    runtime: &HookRuntime,
    home: &Path,
    named: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let client = match named {
        Some(client) => Some(client),
        None => current_client_id()?,
    };
    let consumer = consumer_id(runtime, client.as_deref());
    // The wake lives as long as the session that armed it: its parent is that session's shell, and
    // a wake whose session is gone holds a lock and presence for nobody (the M5: one ran orphaned
    // from 2026-11-29 06:31 to 12-01). An already-orphaned wake ends before it subscribes.
    let Some(mut session) = session_ended()? else {
        return print_end(&WakeEnd::SessionEnded);
    };
    // The order closes every gap (Codex on 4768de58): subscribed first, so nothing published from
    // here on is missed; armed (the lock) only once subscribed, so a stop hook that sees the wake
    // armed can trust it hears; then the backlog, so a message that arrived before the
    // subscription, after a stop hook looked, still wakes the session.
    let airc = crate::commands::attached_airc(home).await?;
    let mut addressed = airc.addressed_feed(client.as_deref()).await?;
    let lock = open_lock(home, &consumer)?;
    let end = match lock.try_lock_exclusive() {
        Err(error) if error.kind() == fs2::lock_contended_error().kind() => WakeEnd::AlreadyArmed,
        Err(error) => return Err(error.into()),
        Ok(()) => match airc
            .addressed_undelivered(&consumer, client.as_deref())
            .await?
        {
            Some(already) => WakeEnd::Woke(already),
            None => {
                // While armed the session is present, as a joined session is (the join's own beat).
                let presence = airc
                    .start_agent_heartbeat_with_metadata(
                        runtime.presence,
                        client.clone(),
                        std::env::current_dir()
                            .ok()
                            .map(|dir| dir.display().to_string()),
                        None,
                        airc_lib::agent_heartbeat::DEFAULT_HEARTBEAT_INTERVAL,
                    )
                    .await?;
                let end = tokio::select! {
                    woke = addressed.next() => WakeEnd::Woke(woke),
                    ended = &mut session => {
                        ended??;
                        WakeEnd::SessionEnded
                    }
                };
                presence.stop().await;
                end
            }
        },
    };
    print_end(&end)
}

fn print_end(end: &WakeEnd) -> Result<(), Box<dyn std::error::Error>> {
    let mut output = std::io::stdout().lock();
    writeln!(output, "{}", end.line())?;
    output.flush()?;
    Ok(())
}

/// Resolves when the process that started this one exits; `None` when it already has (this
/// process was adopted, or its parent's pid is gone). The OS wakes the wait on its own thread, which
/// never holds the process open: a wake that ends for another reason simply exits.
fn session_ended(
) -> Result<Option<tokio::sync::oneshot::Receiver<Result<(), Unobservable>>>, Unobservable> {
    let parent = match Incarnation::parent() {
        Observed::Running(parent) if !parent.adopted() => parent,
        Observed::Running(_) | Observed::Gone => return Ok(None),
        Observed::Unobservable(unobservable) => return Err(unobservable),
    };
    let (ended, waited) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // The receiver is gone only when the wake already ended, so there is nobody to tell.
        let _ = ended.send(parent.wait_ended());
    });
    Ok(Some(waited))
}

/// `airc <runtime>-hook stop`: the agent is about to go idle. Hand over what is addressed and
/// undelivered, so it is answered now rather than at the next prompt, and ask for a wake whenever
/// none is armed. A second stop in the same idle (`stop_hook_active`) is held only for new
/// addressed messages, never for the wake alone, so a stop can always end.
///
/// The wake is checked on every stop, not only a quiet one: a wake exits on the message addressed
/// to the session, so the turn it starts is exactly the turn that carries that message, and the
/// one turn after which no wake is ever armed (the M5, 2026-12-01: the wake fired at 00:00:24Z, its
/// turn's stop took the addressed path and never looked, and five messages waited 50 minutes).
pub async fn run_stop(
    runtime: &HookRuntime,
    home: &Path,
    options: &HookOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let input = io::drain_stdin(runtime)?;
    let airc = crate::commands::attached_airc(home).await?;
    let client = input.session.or(current_client_id()?);
    let consumer = consumer_id(runtime, client.as_deref());
    let mut turn = prepare(&airc, &consumer, options).await?;
    let me = airc.addressee().await?;
    let addressed = turn
        .live_events()
        .iter()
        .any(|event| me.is_addressed(event));
    let wake = Wake::of(home, &consumer)?.line(runtime, client.as_deref());
    let (held, live_end) = if addressed {
        let (context, live_end) =
            compose(runtime, &airc, &mut turn, client.as_deref(), options, None).await?;
        (
            context.map(|text| {
                format!("Before you stop: messages addressed to you arrived.\n\n{text}")
            }),
            live_end,
        )
    } else {
        (None, 0)
    };
    let reason = stop_reason(held.as_deref(), wake, input.stop_hook_active);
    turn.acknowledge(live_end, held.is_some()).await?;
    if let Some(reason) = reason {
        io::print_stop_block(&reason)?;
    }
    Ok(())
}

/// What holds a stop: the addressed messages, with the wake's line after them when none is armed;
/// or the wake's line alone, on the first stop of an idle only.
fn stop_reason(held: Option<&str>, wake: Option<String>, stop_hook_active: bool) -> Option<String> {
    match (held, wake) {
        (Some(held), Some(wake)) => Some(format!("{held}\n\n{wake}")),
        (Some(held), None) => Some(held.to_string()),
        (None, wake) if !stop_hook_active => wake,
        (None, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a consumer reported as armed when nothing holds its wake (the agent
    // would idle deaf), or as unarmed while a wake waits (it would be told to arm a second).
    #[test]
    fn a_wake_is_armed_exactly_while_its_lock_is_held() {
        let home = tempfile::tempdir().unwrap();
        let consumer = "claude-hook:claude:session-1";
        assert_eq!(Wake::of(home.path(), consumer).unwrap(), Wake::NotArmed);
        let held = open_lock(home.path(), consumer).unwrap();
        held.try_lock_exclusive().unwrap();
        assert_eq!(Wake::of(home.path(), consumer).unwrap(), Wake::Armed);
        assert_eq!(
            Wake::of(home.path(), "claude-hook:claude:session-2").unwrap(),
            Wake::NotArmed,
            "each consumer has its own wake"
        );
        held.unlock().unwrap();
        assert_eq!(Wake::of(home.path(), consumer).unwrap(), Wake::NotArmed);
    }

    // what this catches: the stop after a wake fires (it carries the addressed message the wake
    // exited on) handing over the message but never asking for the wake again, so the session
    // idles deaf (the M5, 2026-12-01, 50 minutes); and a stop that could never end because the
    // wake alone held it twice.
    #[test]
    fn every_stop_asks_for_a_missing_wake_and_a_second_stop_is_held_only_for_messages() {
        let wake = || Some("arm the wake".to_string());
        assert_eq!(
            stop_reason(Some("messages"), wake(), false).as_deref(),
            Some("messages\n\narm the wake"),
            "the turn a wake starts carries its message; the stop asks for the wake too"
        );
        assert_eq!(
            stop_reason(Some("messages"), wake(), true).as_deref(),
            Some("messages\n\narm the wake"),
            "new messages hold even a second stop, with the wake's line"
        );
        assert_eq!(
            stop_reason(None, wake(), false).as_deref(),
            Some("arm the wake")
        );
        assert_eq!(
            stop_reason(None, wake(), true),
            None,
            "the wake alone never holds twice"
        );
        assert_eq!(
            stop_reason(Some("messages"), None, false).as_deref(),
            Some("messages")
        );
        assert_eq!(stop_reason(None, None, false), None);
    }
}
