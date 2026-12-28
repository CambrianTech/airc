//! `airc work in <card> -- <command>`: run a tool in a card's checkout, holding it in use.
//!
//! The tool is started with the card's use guard open (airc_lib::work_worktree `hold_use`), so
//! the checkout is held for as long as the tool, or anything the tool starts, is alive, and a
//! retirement in that time keeps the checkout. Nothing is recorded and nothing is released by
//! hand: the hold ends when the last process holding the guard's file has gone.
//!
//! What differs by OS, and only that, is in `os`: how an open file is made to pass to a child,
//! and whether this process becomes the tool or waits for it.

use std::path::Path;
use std::process::Command;
use std::str::FromStr;

use airc_core::shown_id::Shown;
use airc_lib::work_worktree::{hold_use, lifecycle_lock, worktree_path_for};
use airc_lib::WorkCardId;

use crate::work_commands::{card_in_room, room_or_current};

#[cfg_attr(unix, path = "unix.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod os;

/// The card `raw` names. A full id needs no board and no daemon, so a tool wrapped by this verb
/// costs one lock and one exec; only the short form the board shows is looked up.
async fn card(
    home: &Path,
    room: Option<String>,
    raw: &str,
) -> Result<WorkCardId, Box<dyn std::error::Error>> {
    if let Some(full) = Shown::<WorkCardId>::from_str(raw)?.full() {
        return Ok(full);
    }
    let airc = crate::commands::attached_airc(home).await?;
    let room = room_or_current(&airc, room.as_deref(), "work in").await?;
    card_in_room(&airc, &room, raw).await
}

pub(crate) async fn run_in(
    home: &Path,
    room: Option<String>,
    card_id: String,
    command: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((program, arguments)) = command.split_first() else {
        return Err("airc work in: no command given after `--`".into());
    };
    let card_id = card(home, room, &card_id).await?;
    let held = tokio::task::spawn_blocking(move || {
        // The lifecycle lock orders this with retirement: the checkout found here stays until
        // the share is taken, and the share outlives the lock.
        let lifecycle = lifecycle_lock(card_id)?;
        let path = worktree_path_for(card_id).ok_or_else(|| {
            "HOME/USERPROFILE not set; cannot resolve ~/.airc/worktrees/".to_string()
        })?;
        if !path.is_dir() {
            return Err(format!(
                "card {card_id} has no checkout at {}; claim it first (airc work claim)",
                path.display()
            ));
        }
        let held = hold_use(card_id, &lifecycle)?;
        Ok((held, path))
    })
    .await??;
    let (held, path) = held;
    os::inheritable(held.file())
        .map_err(|e| format!("the use guard of {card_id} could not be passed to the tool: {e}"))?;
    let mut tool = Command::new(program);
    tool.args(arguments).current_dir(&path);
    let code = os::run(tool).map_err(|e| format!("airc work in: {program}: {e}"))?;
    // Reached only where this process waited for the tool (see `os`): its share ends with it.
    drop(held);
    std::process::exit(code)
}
