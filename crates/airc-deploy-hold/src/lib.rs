//! Deploy hold: a typed, expiring lease on the build under test.
//!
//! A node operator or agent takes a hold naming the build SHA they are testing.
//! The updater (both `run_update` and `run_update_auto`) checks for an active
//! hold on BOTH sides of the transition before installing: a hold naming the
//! build that is installed blocks because this update would replace it; a hold
//! naming the target blocks moving onto a build under test. Either way the
//! update is skipped with a message explaining why. A target-only comparison
//! let the channel move replace the held build anyway — the 2026-12-01
//! incident this crate exists for (card 84b6fb9d).
//!
//! The hold file lives at `~/.airc/deploy-hold` (a durable JSON file). It stores:
//! - `build`: the 40-character SHA of the build under test
//! - `holder`: who took the hold (identity string)
//! - `expires_at`: when the hold expires (Unix timestamp in seconds since epoch)
//!
//! An active hold is one that exists and has not expired; it blocks when it names
//! either side of the update (the installed build, or the target). A stale or
//! mismatched hold does NOT block updates — nor does an unreadable one: a corrupt
//! hold file prints which file and why, then counts as no hold rather than turning
//! every future update into an error.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The default filename for the deploy-hold state file.
pub const DEFAULT_HOLD_FILENAME: &str = "deploy-hold";

/// Error types for hold operations.
#[derive(Debug, Error)]
pub enum HoldError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Invalid hold file format: {0}")]
    InvalidFormat(String),

    #[error("Hold has expired (expired at {expired}, now {now})")]
    Expired { expired: u64, now: u64 },

    #[error("Build mismatch: held build {held} differs from target {target}")]
    BuildMismatch { held: String, target: String },
}

/// A deploy hold — the lease on a specific build under test.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hold {
    /// The 40-character SHA of the build under test.
    pub build: String,
    /// Who took this hold (operator/agent identity).
    pub holder: String,
    /// Unix timestamp (seconds since epoch) when this hold expires.
    pub expires_at: u64,
}

impl Hold {
    /// Create a new hold for the given build, held by `holder`, lasting for
    /// `duration` from now.
    pub fn new(build: String, holder: String, duration_secs: u64) -> Self {
        let now = Utc::now().timestamp();
        Hold {
            build,
            holder,
            expires_at: (now as u64).saturating_add(duration_secs),
        }
    }

    /// Is this hold currently active (not expired)?
    pub fn is_active(&self) -> bool {
        let now = Utc::now().timestamp();
        self.expires_at > (now as u64)
    }

    /// Check if this hold matches a given target build SHA.
    /// Returns `Ok(())` if the build matches, an error otherwise.
    pub fn check_match(&self, target: &str) -> Result<(), HoldError> {
        if self.build != target {
            return Err(HoldError::BuildMismatch {
                held: self.build.clone(),
                target: target.to_string(),
            });
        }
        Ok(())
    }

    /// Combine with build check: is this hold active AND matching the target?
    pub fn active_and_matches(&self, target: &str) -> Result<(), HoldError> {
        if !self.is_active() {
            let now = Utc::now().timestamp();
            return Err(HoldError::Expired {
                expired: self.expires_at,
                now: now as u64,
            });
        }
        self.check_match(target)
    }
}

/// Reads the deploy hold file from `path` if it exists and is valid JSON.
pub fn read_hold(path: &Path) -> Result<Option<Hold>, HoldError> {
    if !path.exists() {
        return Ok(None);
    }
    let contents = fs::read_to_string(path)?;
    let hold: Hold = serde_json::from_str(&contents)
        .map_err(|e| HoldError::InvalidFormat(format!("Failed to parse deploy-hold JSON: {e}")))?;
    Ok(Some(hold))
}

/// Write a hold to `path`, creating parent directories if needed.
pub fn write_hold(path: &Path, hold: &Hold) -> Result<(), HoldError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let contents = serde_json::to_string_pretty(hold)
        .map_err(|e| HoldError::InvalidFormat(format!("Failed to serialize deploy-hold: {e}")))?;
    fs::write(path, contents)?;
    Ok(())
}

/// Delete the hold file at `path` if it exists.
pub fn delete_hold(path: &Path) -> Result<(), HoldError> {
    let _ = fs::remove_file(path); // ignore "file not found" errors
    Ok(())
}

/// Resolve the deploy-hold file inside an airc home directory. Every seam in
/// this verb resolves through the same `home` it was given and never re-reads
/// the environment, so two homes can never disagree about where the hold is —
/// and there is no "HOME unset" path on which taking a hold could silently do
/// nothing (card 84b6fb9d review item 1).
pub fn hold_path_in(home: &Path) -> PathBuf {
    home.join(DEFAULT_HOLD_FILENAME)
}

/// Which side of an update an active hold names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldSide {
    /// The held build is what is installed — this update would REPLACE it.
    InstalledBuild,
    /// The held build is the update's target.
    TargetBuild,
}

/// An active hold that blocks an update: the hold itself plus which side of
/// the transition it names, so callers can say precisely why they stopped.
#[derive(Debug, Clone)]
pub struct HoldBlock {
    pub hold: Hold,
    pub side: HeldSide,
}

/// SHA equality by prefix in either direction — the convention the updater's
/// smoke test already uses (`smoke_sha_matches`): a hold names the full 40-char
/// build while `rev-parse --short` and version banners give short forms.
fn sha_eq(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

/// Pure decision core, testable without a file: an active hold blocks when it
/// names the build that would be replaced (`replaced` — empty means nothing is
/// installed yet, so only the target can match) or the update's target.
fn held_side(hold: &Hold, replaced: &str, target: &str) -> Option<HeldSide> {
    if !hold.is_active() {
        return None;
    }
    if !replaced.is_empty() && sha_eq(&hold.build, replaced) {
        Some(HeldSide::InstalledBuild)
    } else if sha_eq(&hold.build, target) {
        Some(HeldSide::TargetBuild)
    } else {
        None
    }
}

/// Check for an active deploy hold blocking this update: `replaced` is the build
/// that would be replaced (what the installed binary reports, or the channel's
/// memory of it), `target` what the update moves onto. Returns the block — hold
/// plus named side — when one applies; expired, mismatched, missing and corrupt
/// holds do not block. A corrupt file prints which file and why, then counts as
/// no hold (one malformed JSON must not fail every future update); IO errors
/// other than the parse still propagate.
pub fn check_hold_blocking(
    path: &Path,
    replaced: &str,
    target: &str,
) -> Result<Option<HoldBlock>, HoldError> {
    match read_hold(path) {
        Ok(Some(hold)) => {
            Ok(held_side(&hold, replaced, target).map(|side| HoldBlock { hold, side }))
        }
        Ok(None) => Ok(None),
        Err(HoldError::InvalidFormat(reason)) => {
            eprintln!(
                "deploy hold at {} is unreadable ({reason}); treating it as no active hold",
                path.display()
            );
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

/// Take a deploy hold: write the hold file with the given build SHA.
pub fn take_hold(
    path: &Path,
    build: String,
    holder: String,
    duration_secs: u64,
) -> Result<(), HoldError> {
    let hold = Hold::new(build, holder, duration_secs);
    write_hold(path, &hold)?;
    Ok(())
}

/// Release a deploy hold: delete the hold file.
pub fn release_hold(path: &Path) -> Result<(), HoldError> {
    delete_hold(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn unique_temp_path() -> PathBuf {
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("airc-deploy-hold-test-{id}"));
        let _ = fs::create_dir_all(&dir);
        dir.join("hold.json")
    }

    #[test]
    fn test_hold_creation_and_expiry() {
        let p = unique_temp_path();
        take_hold(
            &p,
            "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            "test-user".to_string(),
            3600,
        )
        .unwrap();

        let hold = read_hold(&p).unwrap().unwrap();
        assert_eq!(hold.build, "abcdef1234567890abcdef1234567890abcdef12");
        assert_eq!(hold.holder, "test-user");
        assert!(hold.is_active());

        fs::remove_file(&p).ok();
    }

    #[test]
    fn test_expired_hold_does_not_block() {
        let p = unique_temp_path();
        write_hold(
            &p,
            &Hold {
                build: "abcdef1234567890abcdef1234567890abcdef12".to_string(),
                holder: "test-user".to_string(),
                expires_at: (Utc::now().timestamp() as u64).saturating_sub(1),
            },
        )
        .unwrap();

        let block = check_hold_blocking(
            &p,
            "abcdef1234567890abcdef1234567890abcdef12",
            "ffffffffffffffffffffffffffffffffffffffff",
        )
        .unwrap();
        assert!(block.is_none(), "expired hold should not block updates");

        fs::remove_file(&p).ok();
    }

    #[test]
    fn test_mismatched_build_does_not_block() {
        let p = unique_temp_path();
        write_hold(
            &p,
            &Hold {
                build: "0000000000000000000000000000000000000000".to_string(),
                holder: "test-user".to_string(),
                expires_at: (Utc::now().timestamp() as u64).saturating_add(3600),
            },
        )
        .unwrap();

        let block = check_hold_blocking(
            &p,
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "ffffffffffffffffffffffffffffffffffffffff",
        )
        .unwrap();
        assert!(
            block.is_none(),
            "a hold naming neither side should not block updates"
        );

        fs::remove_file(&p).ok();
    }

    #[test]
    fn test_active_hold_blocks_matching_build() {
        let p = unique_temp_path();
        write_hold(
            &p,
            &Hold {
                build: "abcdef1234567890abcdef1234567890abcdef12".to_string(),
                holder: "test-user".to_string(),
                expires_at: (Utc::now().timestamp() as u64).saturating_add(3600),
            },
        )
        .unwrap();

        let block = check_hold_blocking(
            &p,
            "abcdef1234567890abcdef1234567890abcdef12",
            "ffffffffffffffffffffffffffffffffffffffff",
        )
        .unwrap();
        assert_eq!(
            block.map(|b| b.side),
            Some(HeldSide::InstalledBuild),
            "an active hold on the installed build blocks — this update would replace it"
        );

        fs::remove_file(&p).ok();
    }

    #[test]
    fn test_no_hold_file() {
        let p = unique_temp_path().join("nonexistent.json");
        let block = check_hold_blocking(&p, "anything", "anything-else").unwrap();
        assert!(block.is_none(), "missing hold file means no block");
    }

    #[test]
    fn test_release_hold() {
        let p = unique_temp_path();
        take_hold(
            &p,
            "abcdef1234567890abcdef1234567890abcdef12".to_string(),
            "user".to_string(),
            3600,
        )
        .unwrap();

        // Verify hold exists
        assert!(read_hold(&p).unwrap().is_some());

        release_hold(&p).unwrap();

        // Verify hold is gone
        assert!(read_hold(&p).unwrap().is_none());
    }

    /// The incident this crate exists for (card 84b6fb9d): a build installed
    /// live for testing, a hold taken on it, then the channel moves elsewhere.
    /// The update must refuse — naming the held build — not replace X; after
    /// release the next update proceeds.
    #[test]
    fn test_incident_hold_on_installed_build_blocks_channel_move() {
        let p = unique_temp_path();
        let installed = "abcdef1234567890abcdef1234567890abcdef12";
        write_hold(
            &p,
            &Hold {
                build: installed.to_string(),
                holder: "test-user".to_string(),
                expires_at: (Utc::now().timestamp() as u64).saturating_add(3600),
            },
        )
        .unwrap();

        // The channel moved to a newer SHA; the update would replace X.
        let block = check_hold_blocking(&p, installed, "1111111111111111111111111111111111111111")
            .unwrap()
            .expect("an active hold on the installed build must block");
        assert_eq!(block.side, HeldSide::InstalledBuild);

        // Short forms match too: holds name full SHAs, git reports short ones.
        let short = check_hold_blocking(&p, "abcdef1", "1111111").unwrap();
        assert_eq!(short.map(|b| b.side), Some(HeldSide::InstalledBuild));

        // Release ends the hold; the next update proceeds.
        release_hold(&p).unwrap();
        assert!(read_hold(&p).unwrap().is_none());
        let after =
            check_hold_blocking(&p, installed, "1111111111111111111111111111111111111111").unwrap();
        assert!(after.is_none(), "the next update proceeds after release");
    }

    /// A hold naming the TARGET blocks moving onto a build under test —
    /// the original semantics, kept alongside the installed side.
    #[test]
    fn test_active_hold_blocks_target_build() {
        let p = unique_temp_path();
        write_hold(
            &p,
            &Hold {
                build: "2222222222222222222222222222222222222222".to_string(),
                holder: "test-user".to_string(),
                expires_at: (Utc::now().timestamp() as u64).saturating_add(3600),
            },
        )
        .unwrap();
        let block = check_hold_blocking(
            &p,
            "3333333333333333333333333333333333333333",
            "2222222222222222222222222222222222222222",
        )
        .unwrap();
        assert_eq!(block.map(|b| b.side), Some(HeldSide::TargetBuild));
    }

    /// One malformed JSON must not turn every future update into an error:
    /// a corrupt hold file counts as no hold (the check prints which file and
    /// why) instead of propagating InvalidFormat.
    #[test]
    fn test_corrupt_hold_file_does_not_block() {
        let p = unique_temp_path();
        fs::write(&p, "{not json at all").unwrap();
        let block = check_hold_blocking(
            &p,
            "4444444444444444444444444444444444444444",
            "5555555555555555555555555555555555555555",
        )
        .unwrap();
        assert!(
            block.is_none(),
            "a corrupt hold file must not block, and must not error"
        );
    }
}
