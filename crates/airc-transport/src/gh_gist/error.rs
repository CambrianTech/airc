use std::fmt;

/// Why a gist operation did not complete, typed so each caller acts on it: a throttled request
/// waits exactly `retry_after_secs`, an unauthenticated account is reported as such, and a gist
/// that is gone is distinct from a failure.
#[derive(Debug)]
pub enum GistError {
    /// The account's gh governor held the request, or GitHub refused it for its rate limit.
    Throttled {
        retry_after_secs: u64,
        reason: String,
    },
    /// GitHub rejected the credential (after one refresh of a rotated token).
    AuthRequired { detail: String },
    /// The gist does not exist.
    Gone { id: String },
    /// Any other refusal or transport failure; `status` is GitHub's when it answered.
    Failed { status: Option<u16>, detail: String },
    /// A document read from or written to a gist did not (de)serialize.
    Malformed(serde_json::Error),
}

impl fmt::Display for GistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Throttled {
                retry_after_secs,
                reason,
            } => write!(
                f,
                "gist request throttled ({reason}); retry in {retry_after_secs}s"
            ),
            Self::AuthRequired { detail } => write!(f, "GitHub authentication required: {detail}"),
            Self::Gone { id } => write!(f, "gist {id} does not exist"),
            Self::Failed {
                status: Some(status),
                detail,
            } => write!(f, "gist request failed with HTTP {status}: {detail}"),
            Self::Failed {
                status: None,
                detail,
            } => write!(f, "gist request failed: {detail}"),
            Self::Malformed(error) => write!(f, "gist document malformed: {error}"),
        }
    }
}

impl std::error::Error for GistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for GistError {
    fn from(error: serde_json::Error) -> Self {
        Self::Malformed(error)
    }
}
