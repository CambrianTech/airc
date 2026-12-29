//! Whether a card's checkout is in use (docs/managed-worktree-retirement.md, "Use guard").
//!
//! The lifecycle lock orders claims, state changes and retirement; it says nothing about a tool
//! still running in the directory. This guard does. Whoever works in a checkout holds it shared
//! ([`InUse`]), so users never exclude each other; retirement takes it alone and without waiting
//! ([`Unused`]), and keeps the checkout when it cannot.
//!
//! The guard is a kernel file lock on one file per checkout DIRECTORY, beside the lifecycle locks.
//! The lifecycle lock is keyed by the full card id; a checkout's directory is the short id, which
//! two cards can share, and what a tool stands in is the directory. So the guard is keyed by the
//! directory's name: a retirement on behalf of either card meets the other's tool.
//!
//! On Unix the lock belongs to the open file, not to a process: a tool started with the file open
//! keeps the checkout held for its own lifetime, and so does everything it starts, with no record
//! to go stale and nothing to release on a crash. On Windows a lock belongs to the process that
//! took it and an inherited handle does not carry it (Codex, two probes on Windows, 2026-12-28:
//! the lock was free the moment the owner exited while its child still ran), so there the hold
//! lasts only as long as the process that took it; see `airc work in`'s Windows adapter. Absence
//! of use is never read from the operating system (a working directory, open handles); only this
//! guard is evidence.
//!
//! Order: a lifecycle lock first, then this. Neither side waits on the guard: a user that finds
//! it held alone is refused ([`UseRefused::BeingRetired`]) and a retirement that finds a share
//! keeps the checkout, so unexpected contention surfaces and never stalls a lifecycle step. A
//! user takes its share BEFORE it looks for the directory: two cards on one directory are not
//! ordered by their lifecycle locks, and a share, once given, is what keeps the directory there.

use std::fs::File;

use airc_work::WorkCardId;
use fs2::FileExt;

use super::{locks_dir, short_id, WorktreeLifecycleLock};

/// A share of the card's checkout: held for as long as this value lives, and on Unix for as long
/// as any process that inherited its file does.
#[derive(Debug)]
pub struct InUse {
    file: File,
}

impl InUse {
    /// The guard's open file. On Unix a tool keeps the checkout held by being started with this
    /// file open (the command line's adapter makes it inheritable): the share lasts until the
    /// last process holding the file has gone.
    pub fn file(&self) -> &File {
        &self.file
    }
}

/// Nobody is working in the card's checkout, and nobody can start until this is dropped.
#[derive(Debug)]
pub struct Unused {
    _file: File,
}

/// Why a share of a checkout was not given.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UseRefused {
    /// The checkout is held alone: a retirement is removing it, on behalf of this card or of
    /// another card whose short id is the same directory.
    #[error("the checkout of {0} is being retired")]
    BeingRetired(WorkCardId),
    #[error("the use guard of {card_id} could not be opened or locked: {reason}")]
    Unavailable { card_id: WorkCardId, reason: String },
}

fn guard_file(card_id: WorkCardId) -> Result<File, String> {
    let path = locks_dir()?.join(format!("{}.use", short_id(card_id)));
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

/// Take a share of the card's checkout, if it is not being retired. The caller holds the card's
/// lifecycle lock (the argument is that proof), and looks for the directory only after this
/// returns: the share is what keeps it there.
pub fn hold_use(
    card_id: WorkCardId,
    _ordered: &WorktreeLifecycleLock,
) -> Result<InUse, UseRefused> {
    let unavailable = |reason: String| UseRefused::Unavailable { card_id, reason };
    let file = guard_file(card_id).map_err(unavailable)?;
    // By the trait's name: std's own `File::try_lock_shared` has another error type.
    match FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(InUse { file }),
        Err(error) if contended(&error) => Err(UseRefused::BeingRetired(card_id)),
        Err(error) => Err(unavailable(error.to_string())),
    }
}

/// Take the card's checkout alone, if nobody is working in it: `None` means someone is (in this
/// card's name or another's on the same directory), and a retirement keeps the checkout rather
/// than wait. The caller holds the card's lifecycle lock.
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
