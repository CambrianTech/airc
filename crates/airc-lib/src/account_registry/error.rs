//! Why an account-registry operation did not complete.

use airc_transport::GistError;

#[derive(Debug)]
pub enum AccountRegistryError {
    SchemaVersionMismatch {
        found: u16,
        expected: u16,
    },
    PeerMismatch {
        presence_peer_id: airc_core::PeerId,
        spec_peer_id: airc_core::PeerId,
    },
    Adapter(String),
    /// GitHub refused the account's credential (after one refresh of a rotated token). The
    /// registry's own request is the signal; nothing probes for it.
    AuthRequired {
        detail: String,
    },
    /// The gh request governor refused this call: the 60s window is full
    /// (or GitHub's own backoff is active). Carries the governor's own
    /// answer to "when may I try again?" as DATA rather than prose, so
    /// the refresh loop can actually WAIT it out.
    ///
    /// Before this existed the denial was formatted into `Adapter`'s
    /// string, logged, and the loop came back on its normal cadence —
    /// re-attempting inside a window it had just been told was closed.
    /// Measured on the M5 2026-08-04: 4,951 denials in a single daemon
    /// log while the account registry (how peers FIND each other) stayed
    /// starved. Advisory backoff is not backoff.
    RateLimited {
        retry_after_secs: u64,
        /// The governor's own reason — WHICH gate refused (shared backoff vs the
        /// 60s window) with its numbers (count/limit). Before 2026-09-14 this was
        /// logged at debug and dropped from the error, so a node whose registry
        /// publish failed on every call for hours ("budget exhausted") could not be
        /// checked against `airc gh doctor` (which read 8/30 at the same moment).
        reason: String,
    },
}

impl std::fmt::Display for AccountRegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaVersionMismatch { found, expected } => {
                write!(
                    f,
                    "account registry schema version {found}, expected {expected}"
                )
            }
            Self::PeerMismatch {
                presence_peer_id,
                spec_peer_id,
            } => write!(
                f,
                "account registry peer mismatch: presence {presence_peer_id} vs spec {spec_peer_id}"
            ),
            Self::Adapter(error) => write!(f, "account registry adapter: {error}"),
            Self::AuthRequired { detail } => write!(
                f,
                "the account registry's GitHub credential was refused: {detail}"
            ),
            Self::RateLimited {
                retry_after_secs,
                reason,
            } => write!(
                f,
                "gh governor refused this Registry call ({reason}); it asks for \
                 {retry_after_secs}s before the next one"
            ),
        }
    }
}

impl std::error::Error for AccountRegistryError {}

/// The gist contract's refusal in the registry's terms: a throttled request keeps its wait as
/// data (the refresh loop sleeps it out), an auth refusal stays typed.
impl From<GistError> for AccountRegistryError {
    fn from(error: GistError) -> Self {
        match error {
            GistError::Throttled {
                retry_after_secs,
                reason,
            } => Self::RateLimited {
                retry_after_secs,
                reason,
            },
            GistError::AuthRequired { detail } => Self::AuthRequired { detail },
            other => Self::Adapter(other.to_string()),
        }
    }
}
