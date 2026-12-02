//! Deploy hold: a typed, expiring lease on the build under test.
//!
//! A node operator or agent takes a hold naming the build SHA they are testing.
//! The updater (both `run_update` and `run_update_auto`) checks for an active
//! hold before replacing the installed binary — if one exists and matches the
//! target, the update is skipped with a message explaining why.
//!
//! The hold file lives at `~/.airc/deploy-hold` (a durable JSON file). It stores:
//! - `build`: the 40-character SHA of the build under test
//! - `holder`: who took the hold (identity string)
//! - `expires_at`: when the hold expires (Unix timestamp in seconds since epoch)
//!
//! An active hold is one that exists, has not expired, and matches the build the
//! updater would install. A stale or mismatched hold does NOT block updates.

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

/// Resolve the default deploy-hold file path from the airc home directory.
/// Returns `None` if HOME is not set or ~/.airc cannot be determined.
pub fn default_hold_path() -> Option<PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    Some(
        PathBuf::from(home)
            .join(".airc")
            .join(DEFAULT_HOLD_FILENAME),
    )
}

/// Check if there is an active hold blocking the given target build.
/// Returns `Ok(true)` if a hold exists and blocks, `Ok(false)` if no hold or it's expired/mismatched.
/// Returns `Err` only on IO errors reading the file.
pub fn check_hold_blocking(path: &Path, target_build: &str) -> Result<bool, HoldError> {
    match read_hold(path)? {
        Some(hold) => Ok(hold.is_active() && hold.build == target_build),
        None => Ok(false),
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

        let blocking = check_hold_blocking(&p, "abcdef1234567890abcdef1234567890abcdef12").unwrap();
        assert!(!blocking, "expired hold should not block updates");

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

        let blocking = check_hold_blocking(&p, "abcdef1234567890abcdef1234567890abcdef12").unwrap();
        assert!(!blocking, "mismatched build should not block updates");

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

        let blocking = check_hold_blocking(&p, "abcdef1234567890abcdef1234567890abcdef12").unwrap();
        assert!(blocking, "active matching hold should block updates");

        fs::remove_file(&p).ok();
    }

    #[test]
    fn test_no_hold_file() {
        let p = unique_temp_path().join("nonexistent.json");
        let blocking = check_hold_blocking(&p, "anything").unwrap();
        assert!(!blocking, "missing hold file means no block");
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
}
