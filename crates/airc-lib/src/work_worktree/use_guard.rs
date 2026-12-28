//! Whether a card's checkout is in use (docs/managed-worktree-retirement.md, "Use guard").
//!
//! The lifecycle lock orders claims, state changes and retirement; it says nothing about a tool
//! still running in the directory. This guard does. Whoever works in a checkout holds it shared
//! ([`InUse`]), so users never exclude each other; retirement takes it alone and without waiting
//! ([`Unused`]), and keeps the checkout when it cannot.
//!
//! The guard is a kernel file lock on one file per card beside the lifecycle lock, so it belongs
//! to the open file, not to a process: a tool started with the file open keeps the checkout held
//! for its own lifetime, and so does everything it starts, with no record to go stale and nothing
//! to release on a crash. Absence of use is never read from the operating system (a working
//! directory, open handles); only this guard is evidence.
//!
//! Order: the lifecycle lock first, then this. A user takes its share under the lifecycle lock,
//! so a retirement (which holds the lifecycle lock while it holds the checkout alone) can never
//! be met there; retirement never waits on the guard, so a user who later takes the lifecycle
//! lock (a state change from inside the checkout) cannot deadlock with it.

use std::fs::File;

use airc_work::WorkCardId;
use fs2::FileExt;

use super::{locks_dir, WorktreeLifecycleLock};

/// A share of the card's checkout: held for as long as this value, or any process that inherited
/// its file, lives.
#[derive(Debug)]
pub struct InUse {
    file: File,
}

impl InUse {
    /// The guard's open file. A tool keeps the checkout held by being started with this file
    /// open (the command line's adapter makes it inheritable): the share lasts until the last
    /// process holding the file has gone.
    pub fn file(&self) -> &File {
        &self.file
    }
}

/// Nobody is working in the card's checkout, and nobody can start until this is dropped.
#[derive(Debug)]
pub struct Unused {
    _file: File,
}

fn guard_file(card_id: WorkCardId) -> Result<File, String> {
    let path = locks_dir()?.join(format!("{card_id}.use"));
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))
}

fn contended(error: &std::io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Take a share of the card's checkout. The caller holds the card's lifecycle lock (the
/// argument is that proof), so no retirement is in flight and the checkout it found stays.
///
/// Waited for, never asked for at once: under the lifecycle lock the only thing that can hold
/// the guard alone is a copy of a finished retirement's file in a child that process forked a
/// moment ago, gone when that child has started. Blocking: async callers run it on the blocking
/// pool.
pub fn hold_use(card_id: WorkCardId, _ordered: &WorktreeLifecycleLock) -> Result<InUse, String> {
    let file = guard_file(card_id)?;
    // By the trait's name: std's own `File::lock_shared` is another method.
    FileExt::lock_shared(&file).map_err(|e| format!("hold the use guard of {card_id}: {e}"))?;
    Ok(InUse { file })
}

/// Take the card's checkout alone, if nobody is working in it: `None` means someone is, and a
/// retirement keeps the checkout rather than wait. The caller holds the lifecycle lock.
pub fn take_unused(
    card_id: WorkCardId,
    _ordered: &WorktreeLifecycleLock,
) -> Result<Option<Unused>, String> {
    let file = guard_file(card_id)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(Unused { _file: file })),
        Err(error) if contended(&error) => Ok(None),
        Err(error) => Err(format!("lock the use guard of {card_id}: {error}")),
    }
}
