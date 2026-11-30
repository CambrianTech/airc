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
