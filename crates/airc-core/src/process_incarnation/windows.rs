//! Windows: a process's creation time from `GetProcessTimes` (a FILETIME, 100 ns since 1601). An
//! OpenProcess refused with ERROR_INVALID_PARAMETER is no such pid; a process that has exited can
//! still be opened while a handle to it exists, so a signalled process handle is an exit too. Any
//! other failure (ERROR_ACCESS_DENIED, a failed query) says nothing.

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};

pub(super) fn started(pid: u32) -> Result<Option<u64>, String> {
    // SAFETY: OpenProcess returns a handle or null; every handle opened here is closed below.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        // SAFETY: GetLastError reads this thread's last error, set by the OpenProcess above.
        let error = unsafe { GetLastError() };
        return match error {
            ERROR_INVALID_PARAMETER => Ok(None),
            other => Err(format!("OpenProcess failed with error {other}")),
        };
    }
    // SAFETY: `handle` is a live process handle opened with SYNCHRONIZE; a zero timeout only polls.
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `handle` is a live process handle with query rights; the out-pointers are valid.
    let read =
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    // SAFETY: `handle` came from OpenProcess above and is closed exactly once.
    unsafe { CloseHandle(handle) };
    match waited {
        WAIT_OBJECT_0 => Ok(None),
        WAIT_TIMEOUT if read != 0 => Ok(Some(
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        )),
        WAIT_TIMEOUT => Err("GetProcessTimes failed".to_string()),
        other => Err(format!("WaitForSingleObject returned {other}")),
    }
}
