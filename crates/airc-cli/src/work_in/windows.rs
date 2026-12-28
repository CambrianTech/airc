//! Windows: a handle passes to a child once marked inheritable, and there is no exec, so this
//! process waits for the tool and exits with its code; both hold the guard meanwhile.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Command;

use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};

pub(super) fn inheritable(file: &File) -> io::Result<()> {
    // SAFETY: the handle is this process's own open file and stays open across the call; only
    // its inherit flag changes.
    match unsafe {
        SetHandleInformation(
            file.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Start the tool and wait for it. A tool ended without a code (terminated) reports 1.
pub(super) fn run(mut tool: Command) -> io::Result<i32> {
    let status = tool.status()?;
    Ok(match status.code() {
        Some(code) => code,
        None => 1,
    })
}
