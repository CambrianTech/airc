//! A process as one incarnation: its pid AND when it started, so a reused pid is never taken for
//! the process that held something before it (card ff5d9be8, MACHINE-WORKSPACE.md §4). The logic
//! is here; each OS file holds only the call that reads a process's start time, and says which of
//! three things it learned: the process is there, it is not, or the read could not tell (Codex on
//! #1705: an access-denied read is not an exit).

use serde::{Deserialize, Serialize};

/// One running (or once running) process: its pid and its start time as the OS reports it. The
/// start time's unit is the OS's own; incarnations are compared for equality, and a parent's start
/// is ordered against its child's on the same clock ([`Incarnation::parent_of`]), never subtracted, so no
/// unit is assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Incarnation {
    pub pid: u32,
    pub started: u64,
}

/// A read of a pid that could not tell whether a process has it (access denied, a failed query).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unobservable {
    pub pid: u32,
    pub reason: String,
}

impl std::fmt::Display for Unobservable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} could not be observed: {}", self.pid, self.reason)
    }
}

impl std::error::Error for Unobservable {}

/// What one read of a pid learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    /// A process has the pid, started then.
    Running(Incarnation),
    /// The OS says no process has the pid.
    Gone,
    /// The read could not tell.
    Unobservable(Unobservable),
}

/// Whether one incarnation is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Running,
    /// Its pid is gone, or a process that started at another time has it.
    Ended,
    /// Its pid could not be observed: nothing is concluded from that.
    Unknown(Unobservable),
}

impl Incarnation {
    /// This process.
    pub fn current() -> Result<Self, Unobservable> {
        let pid = std::process::id();
        match Self::observe(pid) {
            Observed::Running(me) => Ok(me),
            Observed::Gone => Err(Unobservable {
                pid,
                reason: "this process read as gone".into(),
            }),
            Observed::Unobservable(unobservable) => Err(unobservable),
        }
    }

    /// What the OS says about `pid` now.
    pub fn observe(pid: u32) -> Observed {
        if pid == 0 {
            return Observed::Gone;
        }
        match os::started(pid) {
            Ok(Some(started)) => Observed::Running(Self { pid, started }),
            Ok(None) => Observed::Gone,
            Err(reason) => Observed::Unobservable(Unobservable { pid, reason }),
        }
    }

    /// Whether this incarnation still runs: a process has its pid AND started when it did, so a
    /// pid the OS reused for another process is not this one.
    pub fn liveness(&self) -> Liveness {
        self.liveness_from(Self::observe(self.pid))
    }

    /// This incarnation's liveness, given what a read of its pid learned.
    pub fn liveness_from(&self, observed: Observed) -> Liveness {
        match observed {
            Observed::Running(now) if now == *self => Liveness::Running,
            Observed::Running(_) | Observed::Gone => Liveness::Ended,
            Observed::Unobservable(unobservable) => Liveness::Unknown(unobservable),
        }
    }

    /// The process that started this one, as it is now. A process whose parent already exited reads
    /// its adopter (pid 1 on unix), which [`Self::adopted`] names, or `Gone` where the OS never
    /// reparents (Windows keeps the dead parent's pid, [`Self::parent_of`]).
    pub fn parent() -> Observed {
        let me = match Self::current() {
            Ok(me) => me,
            Err(unobservable) => return Observed::Unobservable(unobservable),
        };
        match os::parent_pid() {
            Ok(pid) => Self::parent_of(&me, Self::observe(pid)),
            Err(reason) => Observed::Unobservable(Unobservable {
                pid: me.pid,
                reason,
            }),
        }
    }

    /// What a read of `me`'s recorded parent pid says about her parent. A process that started after
    /// `me` cannot have started her: her parent exited and the OS gave its pid to a stranger (Windows
    /// never reparents an orphan, so its recorded parent pid outlives the parent; Cormac on #1723), so
    /// her parent reads as gone. Start times are compared only within one OS's own clock.
    pub fn parent_of(me: &Self, recorded: Observed) -> Observed {
        match recorded {
            Observed::Running(candidate) if candidate.started > me.started => Observed::Gone,
            other @ (Observed::Running(_) | Observed::Gone | Observed::Unobservable(_)) => other,
        }
    }

    /// Whether this is the system's adopter of orphans rather than a process that started anyone:
    /// a child whose parent reads as this was orphaned before it looked.
    pub fn adopted(&self) -> bool {
        self.pid <= 1
    }

    /// Blocks until this incarnation has ended, woken by the OS when it exits; never a poll. The
    /// exit watch is opened first and the incarnation checked after, so a pid that was reused
    /// before the watch opened is seen as ended rather than watched as someone else.
    pub fn wait_ended(&self) -> Result<(), Unobservable> {
        let unobservable = |reason| Unobservable {
            pid: self.pid,
            reason,
        };
        let Some(watch) = os::ExitWatch::open(self.pid).map_err(unobservable)? else {
            return Ok(());
        };
        match self.liveness() {
            Liveness::Ended => Ok(()),
            Liveness::Unknown(unobservable) => Err(unobservable),
            Liveness::Running => watch.wait().map_err(unobservable),
        }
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
#[cfg(unix)]
#[path = "process_incarnation/unix.rs"]
mod unix;

#[cfg(test)]
#[path = "process_incarnation/tests.rs"]
mod tests;
