//! A process as one incarnation: its pid AND when it started, so a reused pid is never taken for
//! the process that held something before it (card ff5d9be8, MACHINE-WORKSPACE.md §4). The logic
//! is here; each OS file holds only the call that reads a process's start time.

use serde::{Deserialize, Serialize};

/// One running (or once running) process: its pid and its start time as the OS reports it. The
/// start time's unit is the OS's own; incarnations are only ever compared for equality, never
/// subtracted, so no unit is assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Incarnation {
    pub pid: u32,
    pub started: u64,
}

impl Incarnation {
    /// This process.
    pub fn current() -> Option<Self> {
        Self::of(std::process::id())
    }

    /// The process `pid` is now, or `None` when no process this user can see has that pid.
    pub fn of(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        os::started(pid).map(|started| Self { pid, started })
    }

    /// Whether this incarnation is still running: a process has its pid AND started when it did,
    /// so a pid the OS reused for another process is not this one.
    pub fn is_running(&self) -> bool {
        Self::of(self.pid) == Some(*self)
    }
}

#[cfg(target_os = "macos")]
#[path = "process_incarnation/macos.rs"]
mod os;
#[cfg(target_os = "linux")]
#[path = "process_incarnation/linux.rs"]
mod os;
#[cfg(windows)]
#[path = "process_incarnation/windows.rs"]
mod os;

#[cfg(test)]
#[path = "process_incarnation/tests.rs"]
mod tests;
