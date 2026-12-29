//! `airc work in <card> -- <command>`: run a tool in a card's checkout, holding it in use.
//!
//! The tool is started holding the checkout's use guard (airc_lib::work_worktree `hold_use`),
//! and a retirement in that time keeps the checkout. Nothing is recorded and nothing is released
//! by hand.
//!
//! What differs by OS, and only that, is in `os`: who holds the guard and for how long. On Unix
//! the tool is started with the guard's file open, so the hold lasts as long as the tool or
//! anything it starts. On Windows this process holds it and waits for the tool, so the hold
//! lasts as long as the tool itself; a process the tool leaves behind is not covered there.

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
        let lifecycle = lifecycle_lock(card_id)?;
        // The share first, the directory second: once the share is given no retirement can
        // remove the directory, whichever card it acts for.
        let held = hold_use(card_id, &lifecycle).map_err(|refused| refused.to_string())?;
        let path = worktree_path_for(card_id).ok_or_else(|| {
            "HOME/USERPROFILE not set; cannot resolve ~/.airc/worktrees/".to_string()
        })?;
        if !path.is_dir() {
            return Err(format!(
                "card {card_id} has no checkout at {}; claim it first (airc work claim)",
                path.display()
            ));
        }
        Ok((held, path))
    })
    .await??;
    let (held, path) = held;
    let mut tool = Command::new(program);
    tool.args(arguments).current_dir(&path);
    let code = os::run(tool, held).map_err(|e| format!("airc work in: {program}: {e}"))?;
    // Reached only where this process waited for the tool (see `os`).
    std::process::exit(code)
}
