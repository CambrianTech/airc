//! Windows: a process's creation time from `GetProcessTimes` (a FILETIME, 100 ns since 1601). A
//! process that has exited can still be opened while a handle to it exists, so its exit code must
//! say it is still active.

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub(super) fn started(pid: u32) -> Option<u64> {
    // SAFETY: OpenProcess returns a handle or null; every handle opened here is closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let mut exit_code = 0u32;
    // SAFETY: `handle` is a live process handle with query rights; the out-pointers are valid.
    let read = unsafe {
        GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0
            && GetExitCodeProcess(handle, &mut exit_code) != 0
    };
    // SAFETY: `handle` came from OpenProcess above and is closed exactly once.
    unsafe { CloseHandle(handle) };
    (read && exit_code == STILL_ACTIVE as u32)
        .then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}
