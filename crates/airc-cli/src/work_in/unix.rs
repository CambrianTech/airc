//! Unix: an open file passes to a child once its close-on-exec flag is cleared, and this process
//! becomes the tool, so the tool's exit status and signals are its own.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub(super) fn inheritable(file: &File) -> io::Result<()> {
    // SAFETY: `fcntl(F_SETFD)` on a descriptor this process owns and keeps open; it changes
    // only that descriptor's close-on-exec flag.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Become the tool. Returns only when it could not be started.
pub(super) fn run(mut tool: Command) -> io::Result<i32> {
    Err(tool.exec())
}
