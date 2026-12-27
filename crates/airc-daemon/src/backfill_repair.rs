//! The seam between the daemon's IPC surface and the recovery owner that
//! lives above it. The daemon crate does not know the routed forwarder; the
//! process that installs one hands the daemon this adapter.

use airc_ipc::{ReopenBackfillRequest, ReopenBackfillResponse};

/// Something that can hand a reopen request to a peer's recovery owner.
#[async_trait::async_trait]
pub trait BackfillRepair: Send + Sync {
    /// Where the request stands. `Err` is a failure to read the record, in the
    /// owner's own words; the IPC surface relays it as an error response.
    async fn reopen(
        &self,
        request: ReopenBackfillRequest,
    ) -> Result<ReopenBackfillResponse, String>;
}
