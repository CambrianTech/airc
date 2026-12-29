//! Windows: this process holds the guard and waits for the tool, then exits with its code.
//!
//! A file lock here belongs to the process that took it. An inherited handle does not carry it:
//! Codex measured on Windows (two standalone probes, 2026-12-28) that the lock was free the
//! moment its owner exited while a child holding the inherited handle still ran. So nothing is
//! passed to the tool, and a process the tool leaves running after it exits holds nothing. Until
//! a hold over the tool's whole process tree exists here (a job object this process waits on),
//! no retirement that depends on the guard alone may run unattended on Windows
//! (docs/managed-worktree-retirement.md, "Use guard").

use std::io;
use std::process::Command;

use airc_lib::work_worktree::InUse;

/// Start the tool and wait for it, holding `held` until it has ended. A tool ended without a
/// code (terminated) reports 1.
pub(super) fn run(mut tool: Command, held: InUse) -> io::Result<i32> {
    let status = tool.status()?;
    drop(held);
    Ok(match status.code() {
        Some(code) => code,
        None => 1,
    })
}
