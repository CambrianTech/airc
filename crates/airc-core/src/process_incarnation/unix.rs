//! Every unix: what reads the same on macOS and Linux.

/// This process's parent pid.
pub(super) fn parent_pid() -> Result<u32, String> {
    // SAFETY: getppid takes no arguments and cannot fail.
    let parent = unsafe { libc::getppid() };
    u32::try_from(parent).map_err(|_| format!("getppid returned {parent}"))
}
