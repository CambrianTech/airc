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

/// Arms this consumer's wake: the lock held for as long as the returned file lives, or `None` when
/// another wake already holds it (this session is armed; a second would only duplicate it).
fn arm(home: &Path, consumer: &str) -> Result<Option<File>, Box<dyn std::error::Error>> {
    let file = open_lock(home, consumer)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == fs2::lock_contended_error().kind() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The wake's exit when something reached the session: code 2, which Claude Code's `asyncRewake`
/// turns into a wake carrying the stderr line already printed.
#[derive(Debug)]
pub struct WokeSession;

impl std::fmt::Display for WokeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the session was woken")
    }
}

impl std::error::Error for WokeSession {}

/// `main`'s exit code for a wake that woke its session.
pub fn command_exit_code(error: &(dyn std::error::Error + 'static)) -> Option<u8> {
    error.is::<WokeSession>().then_some(2)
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

/// Why a wake woke its session: the line the session reads.
fn woke_line(woke: &AddressedWake) -> String {
    match woke {
        AddressedWake::Addressed { from, .. } => {
            format!("airc wake: a message addressed to you arrived from {from}; read your digest")
        }
        AddressedWake::Lagged => {
            "airc wake: the live feed lagged; read your digest for what was missed".into()
        }
        AddressedWake::FeedClosed => "airc wake: the daemon's feed closed".into(), // never a wake: run_wake re-attaches
    }
}

/// `airc <runtime>-hook wake`, the Stop hook's background wake: wait for the first event addressed
/// to this session, print why on stderr and exit 2 (`WokeSession`), which wakes it. The session is
/// the one the hook's stdin names, as for every other hook.
pub async fn run_wake(
    runtime: &HookRuntime,
    home: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let input = io::drain_stdin(runtime)?;
    let client = input.session.or(current_client_id()?);
    let consumer = consumer_id(runtime, client.as_deref());
    // The order closes every gap (Codex on 4768de58): subscribed first, so nothing published from
    // here on is missed; armed (the lock) only once subscribed, so a stop gate that delivered
    // before can trust the wake hears what follows; then the backlog, so a message that arrived
    // before the subscription still wakes the session.
    let mut airc = crate::commands::attached_airc(home).await?;
    let mut addressed = airc.addressed_feed(client.as_deref()).await?;
    let Some(_armed) = arm(home, &consumer)? else {
        return Ok(());
    };
    let woke = loop {
        if let Some(already) = airc
            .addressed_undelivered(&consumer, client.as_deref())
            .await?
        {
            break already;
        }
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
        let next = addressed.next().await;
        presence.stop().await;
        match next {
            // The feed closes when its daemon goes or is replaced: a new repository's first hook
            // starts one while this wake attaches (2026-12-14, a new repo's first wake told its
            // session "run `airc join`" 14 s after the scope was made). Nothing was addressed, so
            // the session is not woken: attach again (which starts a daemon when none answers),
            // subscribe before looking at the backlog, and keep waiting.
            AddressedWake::FeedClosed => {
                airc = crate::commands::attached_airc(home).await?;
                addressed = airc.addressed_feed(client.as_deref()).await?;
            }
            woke => break woke,
        }
    };
    let mut output = std::io::stderr().lock();
    writeln!(output, "{}", woke_line(&woke))?;
    output.flush()?;
    Err(WokeSession.into())
}

/// `airc <runtime>-hook stop`: the agent is about to go idle. Hand over what is addressed and
/// undelivered, so it is answered now rather than at the next prompt. The wake this idle needs is
/// the Stop's own background hook (`run_wake`), never the agent's to arm.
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
    if addressed {
        let (context, live_end) =
            compose(runtime, &airc, &mut turn, client.as_deref(), options, None).await?;
        let held = context
            .map(|text| format!("Before you stop: messages addressed to you arrived.\n\n{text}"));
        if let Some(reason) = &held {
            io::print_stop_block(reason)?;
        }
        turn.acknowledge(live_end, held.is_some()).await?;
    } else {
        turn.acknowledge(0, false).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a second wake armed for a session that has one (every Stop starts a
    // wake, so it must exit at once), or one session's wake silencing another's.
    #[test]
    fn one_wake_is_armed_per_session_while_it_lives() {
        let home = tempfile::tempdir().unwrap();
        let consumer = "claude-hook:claude:session-1";
        let first = arm(home.path(), consumer).unwrap();
        assert!(first.is_some());
        assert!(
            arm(home.path(), consumer).unwrap().is_none(),
            "already armed"
        );
        assert!(
            arm(home.path(), "claude-hook:claude:session-2")
                .unwrap()
                .is_some(),
            "each session has its own wake"
        );
        drop(first);
        assert!(
            arm(home.path(), consumer).unwrap().is_some(),
            "re-armed after it exits"
        );
    }
}
