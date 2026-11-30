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
    /// Read by trying the session's lock: one we can take is one nothing holds, neither a wake process nor an attached
    /// `airc join` (Joel, 2026-11-30: "Airc is supposed to just run as a plugin via Airc join"). Never left held.
    pub(super) fn of(
        home: &Path,
        client: Option<&str>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let file = open_lock(home, session_key(client))?;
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

/// The session a wake serves: its client identity, never a hook verb. One session has one watcher, whether it is a wake
/// process or an attached `airc join`, and every hook of that session reads the same lock.
fn session_key(client: Option<&str>) -> &str {
    match client {
        Some(client) => client,
        None => "default",
    }
}

/// Hold `client`'s wake for as long as the returned lock lives: what an attached `airc join` does, since it delivers
/// everything addressed to the session as it arrives. `None` when a wake process already holds it: that one watches.
pub(crate) fn hold(home: &Path, client: &str) -> Result<Option<File>, Box<dyn std::error::Error>> {
    let file = open_lock(home, client)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(None),
        Err(error) => Err(error.into()),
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
    // The order closes every gap (Codex on 4768de58): subscribed first, so nothing published from
    // here on is missed; armed (the lock) only once subscribed, so a stop hook that sees the wake
    // armed can trust it hears; then the backlog, so a message that arrived before the
    // subscription, after a stop hook looked, still wakes the session.
    let airc = crate::commands::attached_airc(home).await?;
    let mut addressed = airc.addressed_feed(client.as_deref()).await?;
    let lock = open_lock(home, session_key(client.as_deref()))?;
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
                let woke = addressed.next().await;
                presence.stop().await;
                WakeEnd::Woke(woke)
            }
        },
    };
    let mut output = std::io::stdout().lock();
    writeln!(output, "{}", end.line())?;
    output.flush()?;
    Ok(())
}

/// `airc <runtime>-hook stop`: the agent is about to go idle. Hand over what is addressed and
/// undelivered, so it is answered now rather than at the next prompt; with nothing addressed and no
/// wake armed, ask once for one. A second stop in the same idle (`stop_hook_active`) is never held.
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
    let reason = if addressed {
        let (context, live_end) =
            compose(runtime, &airc, &mut turn, client.as_deref(), options, None).await?;
        let held = context
            .map(|text| format!("Before you stop: messages addressed to you arrived.\n\n{text}"));
        if let Some(reason) = &held {
            io::print_stop_block(reason)?;
        }
        turn.acknowledge(live_end, held.is_some()).await?;
        return Ok(());
    } else if input.stop_hook_active {
        None
    } else {
        Wake::of(home, client.as_deref())?.line(runtime, client.as_deref())
    };
    turn.acknowledge(0, false).await?;
    if let Some(reason) = reason {
        io::print_stop_block(&reason)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a session reported as watched when nothing holds its wake (the agent would idle deaf), or as
    // unwatched while a wake process or an attached `airc join` holds it (it would be told to arm a second, as every Claude
    // turn was on 2026-11-30 with join attached: card c81d1019). Each session has its own wake.
    #[test]
    fn a_session_is_watched_exactly_while_a_wake_or_its_join_holds_it() {
        let home = tempfile::tempdir().unwrap();
        let (one, two) = ("claude:session-1", "claude:session-2");
        assert_eq!(Wake::of(home.path(), Some(one)).unwrap(), Wake::NotArmed);
        let join = hold(home.path(), one).unwrap().expect("nothing held it");
        assert_eq!(
            Wake::of(home.path(), Some(one)).unwrap(),
            Wake::Armed,
            "an attached join watches its session"
        );
        assert!(
            hold(home.path(), one).unwrap().is_none(),
            "a second watcher of one session holds nothing"
        );
        assert_eq!(
            Wake::of(home.path(), Some(two)).unwrap(),
            Wake::NotArmed,
            "each session has its own wake"
        );
        drop(join);
        assert_eq!(
            Wake::of(home.path(), Some(one)).unwrap(),
            Wake::NotArmed,
            "a detached join watches nothing"
        );
    }
}
