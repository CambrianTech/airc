//! Unix: the tool is started with the guard's file open, and this process becomes the tool, so
//! the tool's exit status and signals are its own and the hold lasts as long as any process the
//! tool starts.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use airc_lib::work_worktree::InUse;

/// Become the tool, holding `held`. Returns only when the tool could not be started.
pub(super) fn run(mut tool: Command, held: InUse) -> io::Result<i32> {
    // SAFETY: `fcntl(F_SETFD)` on a descriptor this process owns and keeps open; it changes
    // only that descriptor's close-on-exec flag, so the file stays open in the tool.
    if unsafe { libc::fcntl(held.file().as_raw_fd(), libc::F_SETFD, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Err(tool.exec())
}
