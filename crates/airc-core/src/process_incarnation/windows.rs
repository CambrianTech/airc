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

/// This process's parent pid, from a snapshot of the process table (Windows keeps no getppid).
pub(super) fn parent_pid() -> Result<u32, String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let me = std::process::id();
    // SAFETY: CreateToolhelp32Snapshot returns a handle or INVALID_HANDLE_VALUE; it is closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!(
            "CreateToolhelp32Snapshot failed with error {}",
            // SAFETY: GetLastError reads this thread's last error, set by the call above.
            unsafe { GetLastError() }
        ));
    }
    // SAFETY: PROCESSENTRY32W is plain data, valid all-zero; dwSize is set before use.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>())
        .map_err(|_| "PROCESSENTRY32W's size does not fit a u32".to_string())?;
    let mut found = None;
    // SAFETY: `snapshot` is live and `entry` is a sized, writable PROCESSENTRY32W.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
    while more != 0 {
        if entry.th32ProcessID == me {
            found = Some(entry.th32ParentProcessID);
            break;
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot above and is closed exactly once.
    unsafe { CloseHandle(snapshot) };
    found.ok_or_else(|| format!("pid {me} is not in the process snapshot"))
}

/// A handle to one process, signalled once it exits. It names the process itself, never a pid
/// number, so it cannot follow a reused pid.
pub(super) struct ExitWatch {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl ExitWatch {
    /// Opens `pid` for waiting. `None` when no process has the pid (ERROR_INVALID_PARAMETER).
    pub(super) fn open(pid: u32) -> Result<Option<Self>, String> {
        // SAFETY: OpenProcess returns a handle or null; the handle is closed on drop.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // SAFETY: GetLastError reads this thread's last error, set by the OpenProcess above.
            let error = unsafe { GetLastError() };
            return match error {
                ERROR_INVALID_PARAMETER => Ok(None),
                other => Err(format!("OpenProcess failed with error {other}")),
            };
        }
        Ok(Some(Self { handle }))
    }

    /// Blocks until the process exits.
    pub(super) fn wait(self) -> Result<(), String> {
        use windows_sys::Win32::System::Threading::INFINITE;
        // SAFETY: `handle` is a live process handle opened with SYNCHRONIZE.
        match unsafe { WaitForSingleObject(self.handle, INFINITE) } {
            WAIT_OBJECT_0 => Ok(()),
            other => Err(format!("WaitForSingleObject returned {other}")),
        }
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        // SAFETY: `handle` came from OpenProcess and is closed exactly once.
        unsafe { CloseHandle(self.handle) };
    }
}
