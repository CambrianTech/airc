//! Machine leases: one exclusive resource on this machine and the process that holds it
//! (MACHINE-WORKSPACE.md §4, card ff5d9be8). The store records and swaps holders atomically; who is
//! alive, and so who may be taken over, is decided above it from the holder's incarnation.

use uuid::Uuid;

/// One held resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLease {
    /// The resource's name, chosen by the caller (`deploy:<repo>`, `port:31004`, `gpu:0`).
    pub resource: String,
    /// The holder's pid and start time: its incarnation, so a reused pid is never this holder.
    pub holder_pid: u32,
    pub holder_started: u64,
    /// The request this lease answers: a request delivered twice is the same request.
    pub request_id: Uuid,
    pub granted_at_ms: u64,
    pub renewed_at_ms: u64,
}

/// What an acquire found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAcquire {
    /// The resource was free, or already this request's (a duplicate delivery).
    Granted,
    /// Another request holds it.
    Held(StoredLease),
}
