//! macOS: a process's start time from `proc_pidinfo(PROC_PIDTBSDINFO)`, in microseconds since the
//! epoch. ESRCH is no such process; any other failure (EPERM for another user's process) says
//! nothing.

pub(super) fn started(pid: u32) -> Result<Option<u64>, String> {
    let pid = libc::c_int::try_from(pid).map_err(|_| format!("pid {pid} is out of range"))?;
    // SAFETY: proc_bsdinfo is a plain C struct of integers and byte arrays, for which all-zero
    // bytes are a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
        .map_err(|_| "proc_bsdinfo's size does not fit a c_int".to_string())?;
    // SAFETY: `info` is a properly sized, writable proc_bsdinfo; proc_pidinfo writes at most `size`
    // bytes into it and returns how many it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if written == size {
        return Ok(Some(
            info.pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        ));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(None),
        _ => Err(format!(
            "proc_pidinfo wrote {written} of {size} bytes: {error}"
        )),
    }
}

pub(super) use super::unix::parent_pid;

/// A registration for one pid's exit on a kqueue (`EVFILT_PROC` / `NOTE_EXIT`).
pub(super) struct ExitWatch {
    queue: libc::c_int,
}

impl ExitWatch {
    /// Registers for `pid`'s exit. `None` when no process has the pid (ESRCH).
    pub(super) fn open(pid: u32) -> Result<Option<Self>, String> {
        // SAFETY: kqueue takes no arguments and returns a descriptor or -1.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(format!("kqueue: {}", std::io::Error::last_os_error()));
        }
        let watch = Self { queue };
        let ident = usize::try_from(pid).map_err(|_| format!("pid {pid} is out of range"))?;
        let change = libc::kevent {
            ident,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `change` is one valid kevent; no event list is passed, so a failed registration
        // is reported as -1 with errno.
        let registered = unsafe {
            libc::kevent(
                watch.queue,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if registered < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(None),
                _ => Err(format!("kevent registration for pid {pid}: {error}")),
            };
        }
        Ok(Some(watch))
    }

    /// Blocks until the registered process exits.
    pub(super) fn wait(self) -> Result<(), String> {
        loop {
            // SAFETY: kevent is plain data, valid all-zero; the call writes at most one event.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: an empty change list, one writable event, and no timeout (wait for it).
            let got = unsafe {
                libc::kevent(
                    self.queue,
                    std::ptr::null(),
                    0,
                    &mut event,
                    1,
                    std::ptr::null(),
                )
            };
            if got > 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if got < 0 && error.kind() != std::io::ErrorKind::Interrupted {
                return Err(format!("kevent wait: {error}"));
            }
        }
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        // SAFETY: `queue` is this watch's own descriptor, closed exactly once.
        unsafe { libc::close(self.queue) };
    }
}
