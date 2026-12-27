//! `airc lease`: one exclusive resource on this machine, one holder (MACHINE-WORKSPACE.md §4, card
//! ff5d9be8).

use clap::{Args, Subcommand};
use uuid::Uuid;

#[derive(Debug, Args)]
pub struct LeaseArgs {
    #[command(subcommand)]
    pub action: LeaseAction,
}

#[derive(Debug, Subcommand)]
pub enum LeaseAction {
    /// Take `resource` for the process `--holder-pid`, or report who holds it. A lease ends when
    /// its holder's process ends (pid and start time), never on a timer. Exits 75 while held.
    Acquire {
        /// The resource's name (`deploy:<repo>`, `port:31004`, `gpu:0`).
        resource: String,
        /// The process that holds the lease: it ends when this process ends. The CLI itself exits
        /// at once, so the caller names the process that does the work (its shell, its agent).
        #[arg(long)]
        holder_pid: u32,
        /// The request's id: the same id sent twice is the same request and the same grant.
        /// Absent, a new one is minted and printed for renew and release.
        #[arg(long)]
        request_id: Option<Uuid>,
    },
    /// Say the holder of `request_id` is still at work on `resource`. Exits 1 when that request no
    /// longer holds it (it was taken over after its holder ended).
    Renew {
        resource: String,
        #[arg(long)]
        request_id: Uuid,
    },
    /// Release `resource` if `request_id` holds it. Exits 1 when it does not.
    Release {
        resource: String,
        #[arg(long)]
        request_id: Uuid,
    },
    /// The machine's leases and whether each holder is still running.
    List {
        #[arg(long, default_value_t = 100)]
        limit: u64,
    },
}
