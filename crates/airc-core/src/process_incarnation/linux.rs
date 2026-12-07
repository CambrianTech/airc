//! Linux: a process's start time from `/proc/<pid>/stat` (field 22, clock ticks since boot). A
//! missing file is no such process; any other failed read says nothing.

pub(super) fn started(pid: u32) -> Result<Option<u64>, String> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("/proc/{pid}/stat: {error}")),
    };
    // The command name (field 2) is parenthesized and may hold spaces or parentheses, so fields are
    // counted after its LAST ')': the next is field 3, so field 22 is the 20th after it.
    let after_name = stat
        .rfind(')')
        .map(|close| &stat[close + 1..])
        .ok_or_else(|| format!("/proc/{pid}/stat has no command name"))?;
    after_name
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
        .map(Some)
        .ok_or_else(|| format!("/proc/{pid}/stat has no start time"))
}

pub(super) use super::unix::parent_pid;

/// A descriptor for one process (`pidfd_open`, Linux 5.3+), readable once it exits. It names the
/// process itself, never a pid number, so it cannot follow a reused pid.
pub(super) struct ExitWatch {
    fd: libc::c_int,
}

impl ExitWatch {
    /// Opens a descriptor for `pid`. `None` when no process has the pid (ESRCH).
    pub(super) fn open(pid: u32) -> Result<Option<Self>, String> {
        let raw = libc::pid_t::try_from(pid).map_err(|_| format!("pid {pid} is out of range"))?;
        // SAFETY: pidfd_open(pid, flags) takes a pid and zero flags and returns a descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(None),
                _ => Err(format!("pidfd_open for pid {pid}: {error}")),
            };
        }
        let fd = libc::c_int::try_from(fd).map_err(|_| format!("pidfd_open returned {fd}"))?;
        Ok(Some(Self { fd }))
    }

    /// Blocks until the process exits (its descriptor becomes readable).
    pub(super) fn wait(self) -> Result<(), String> {
        let mut poll = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd; -1 waits until it is ready.
            let ready = unsafe { libc::poll(&mut poll, 1, -1) };
            if ready > 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if ready < 0 && error.kind() != std::io::ErrorKind::Interrupted {
                return Err(format!("poll on pidfd: {error}"));
            }
        }
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        // SAFETY: `fd` is this watch's own descriptor, closed exactly once.
        unsafe { libc::close(self.fd) };
    }
}
