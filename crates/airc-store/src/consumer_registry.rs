//! Consumer registry for store migration safety.
//!
//! Tracks which processes (consumers) use a shared store and their minimum
//! supported migration version. Before `airc` applies new migrations, it checks
//! whether all registered consumers support them — preventing the "AheadOfBinary"
//! scenario where an embedder like continuum opens a database migrated by a newer
//! airc binary that doesn't know those migrations.
//!
//! ## Registry format
//!
//! A JSON file at `<home>/.airc/consumers.json`:
//! ```json
//! [
//!   { "name": "continuum", "min_migration_version": 23 },
//!   { "name": "airc-cli", "min_migration_version": 24 }
//! ]
//! ```
//!
//! `min_migration_version` is the highest migration number this consumer supports.
//! A value of `0` means "all known migrations" (the consumer keeps up).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{AheadOfBinary, StoreError};

/// The registry file name in the home directory.
pub const CONSUMER_REGISTRY_FILE: &str = "consumers.json";

/// A registered consumer of this store.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConsumerRegistration {
    /// Unique identifier for this consumer (e.g., "continuum", "airc-cli").
    pub name: String,
    /// The highest migration number this consumer supports.
    /// 0 means "all known migrations" — the consumer keeps up with new ones.
    pub min_migration_version: u32,
}

impl ConsumerRegistration {
    /// Create a new registration. Use `min_migration_version = 0` for consumers
    /// that track canary and support all current and future migrations.
    pub fn new(name: impl Into<String>, min_migration_version: u32) -> Self {
        Self {
            name: name.into(),
            min_migration_version,
        }
    }
}

/// Read the consumer registry from the home directory. Returns an empty vec if
/// no registry file exists or it's unreadable — this is safe; a missing registry
/// means "no consumers to coordinate with."
pub fn read_consumer_registry(home: &Path) -> Result<Vec<ConsumerRegistration>, StoreError> {
    let path = home.join(CONSUMER_REGISTRY_FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }

    let contents = fs::read_to_string(&path).map_err(|e| {
        StoreError::Io(std::io::Error::new(
            e.kind(),
            format!("read consumer registry {}: {}", path.display(), e),
        ))
    })?;

    // Parse JSON array of registrations. Be tolerant: if parsing fails, return
    // an empty list rather than blocking the entire store open.
    let registrations: Vec<ConsumerRegistration> = serde_json::from_str(&contents).unwrap_or_default();

    Ok(registrations)
}

/// Write a consumer registration to the registry file in the home directory.
/// This is called by consumers (like continuum's airc-lib) when they open a store,
/// declaring their minimum supported migration version so that `airc` can check
/// compatibility before applying new migrations.
pub fn register_consumer(
    home: &Path,
    registration: ConsumerRegistration,
) -> Result<(), StoreError> {
    // Read existing registrations
    let mut consumers = read_consumer_registry(home)?;

    // Update or insert the registration (by name uniqueness)
    if let Some(existing) = consumers.iter_mut().find(|c| c.name == registration.name) {
        *existing = registration;
    } else {
        consumers.push(registration);
    }

    // Write back
    let path = home.join(CONSUMER_REGISTRY_FILE);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| StoreError::Io(e))?;
    }
    let contents = serde_json::to_string_pretty(&consumers).map_err(|e| {
        StoreError::Codec(e)
    })?;
    fs::write(&path, contents).map_err(StoreError::Io)?;

    Ok(())
}

/// Check whether all registered consumers support the given pending migration versions.
/// Returns an error listing which consumers would be left behind if these migrations were applied.
///
/// `pending_versions` is a list of migration version strings (e.g., ["m20261201_000024_create_foo"]).
/// The function extracts the numeric suffix to determine the migration number.
pub fn check_consumer_compatibility(
    home: &Path,
    pending_versions: &[String],
) -> Result<(), StoreError> {
    let consumers = read_consumer_registry(home)?;
    if consumers.is_empty() {
        return Ok(()); // No registered consumers — safe to apply.
    }

    // Determine the highest migration version number in the pending set.
    // Migration names follow the pattern: mYYYYMMDD_NNNNNN_name
    // We extract the NNNNNN part as the version number.
    let max_pending = pending_versions
        .iter()
        .filter_map(|v| {
            v.strip_prefix("m")?
                .split('_')
                .nth(1)?
                .parse::<u32>()
                .ok()
        })
        .max();

    let Some(max_pending) = max_pending else {
        return Ok(()); // No parseable pending versions — safe to apply.
    };

    // Check each consumer that has a non-zero min_migration_version (i.e., is behind canary).
    let lagging: Vec<_> = consumers
        .iter()
        .filter(|c| c.min_migration_version > 0)
        .filter(|c| c.min_migration_version < max_pending)
        .collect();

    if !lagging.is_empty() {
        // Build actionable advice naming the lagging consumers.
        let names_str = lagging
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(StoreError::AheadOfBinary(AheadOfBinary {
            versions: pending_versions.to_vec(),
            advice: format!(
                "Refusing to apply migrations because registered consumers have not adopted them: {}. \
                 Ask their maintainers to update to a version that includes these migrations.",
                names_str
            ),
        }));
    }

    Ok(())
}

/// Get the default consumer registration for this process. The name is derived from
/// the current binary's file name (e.g., "airc" from "/usr/local/bin/airc").
pub fn self_registration() -> ConsumerRegistration {
    let name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "unknown".to_string());

    ConsumerRegistration::new(name, 0) // 0 = supports all migrations (canary consumer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_nonexistent_registry_returns_empty() {
        let temp = tempfile::tempdir().unwrap();
        let registrations = read_consumer_registry(temp.path()).unwrap();
        assert!(registrations.is_empty());
    }

    #[test]
    fn check_no_consumers_allows_pending_migrations() {
        let temp = tempfile::tempdir().unwrap();
        let pending = vec!["m20261201_000024_create_foo".to_string()];
        assert!(check_consumer_compatibility(temp.path(), &pending).is_ok());
    }

    #[test]
    fn check_lagging_consumer_refuses_migrations() {
        let temp = tempfile::tempdir().unwrap();
        // Register continuum with version support of 23 (behind the pending 24)
        let reg = ConsumerRegistration::new("continuum", 23);

        // Write registry manually since register_consumer would need to parse migrations first
        let path = temp.path().join(CONSUMER_REGISTRY_FILE);
        fs::write(
            &path,
            serde_json::to_string_pretty(&vec![reg]).unwrap(),
        )
        .unwrap();

        let pending = vec!["m20261201_000024_create_foo".to_string()];
        let result = check_consumer_compatibility(temp.path(), &pending);
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            StoreError::AheadOfBinary(inner) => {
                assert!(inner.advice.contains("continuum"));
            }
            other => panic!("expected AheadOfBinary, got {:?}", other),
        }
    }

    #[test]
    fn check_consumer_supporting_all_migrations_allows_pending() {
        let temp = tempfile::tempdir().unwrap();
        // Register continuum with version 0 (supports all migrations)
        let reg = ConsumerRegistration::new("continuum", 0);

        let path = temp.path().join(CONSUMER_REGISTRY_FILE);
        fs::write(
            &path,
            serde_json::to_string_pretty(&vec![reg]).unwrap(),
        )
        .unwrap();

        let pending = vec!["m20261201_000024_create_foo".to_string()];
        assert!(check_consumer_compatibility(temp.path(), &pending).is_ok());
    }

    #[test]
    fn self_registration_returns_binary_name() {
        let reg = self_registration();
        assert!(!reg.name.is_empty());
        // Default is 0 (supports all migrations) for the CLI itself.
        assert_eq!(reg.min_migration_version, 0);
    }
}
