//! `airc file`: a file to a peer by peer id, never by address (card 92e6ba37).
//!
//! `send` offers the file to one peer and serves it from this process until that peer says it
//! holds every byte; `fetch` asks for it and receives it on a stream channel between the two
//! peers and, run again after a break, continues from the byte it held
//! (`airc_lib::blob_transfer`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use airc_blobs::ContentHash;
use airc_core::PeerId;
use airc_lib::blob_transfer::{BlobShare, Fetched};
use clap::{Args, Subcommand};
use uuid::Uuid;

use crate::commands::{attached_airc, sync_daemon_peers_for_current_rooms};

#[derive(Debug, Args)]
pub struct FileArgs {
    #[command(subcommand)]
    pub action: FileAction,
}

#[derive(Debug, Subcommand)]
pub enum FileAction {
    /// Offer `path` to one peer, tell it how to fetch, and serve until it holds the file.
    Send {
        /// The peer who may fetch it (a full peer id, as `airc peers` prints).
        #[arg(long)]
        to: Uuid,
        path: PathBuf,
    },
    /// Fetch the file a peer offered this one. Run again after a break: it resumes.
    Fetch {
        /// The peer who offered it.
        #[arg(long)]
        from: Uuid,
        /// The file's sha256, as the offer printed it.
        hash: String,
        /// Also write the verified file here.
        #[arg(long)]
        out: Option<PathBuf>,
        /// The longest one ask to the holder may wait for its answer (a description, the
        /// stream's opening, the thanks); never a bound on the file, whose bytes are not asks.
        #[arg(long, default_value_t = 60)]
        ask_seconds: u64,
    },
}

type CliResult = Result<(), Box<dyn std::error::Error>>;

pub async fn run(home: &Path, args: FileArgs) -> CliResult {
    match args.action {
        FileAction::Send { to, path } => send(home, PeerId::from_uuid(to), path).await,
        FileAction::Fetch {
            from,
            hash,
            out,
            ask_seconds,
        } => {
            let hash = ContentHash::from_hex(&hash)
                .ok_or("the hash is 64 hex characters (a sha256), as the offer printed it")?;
            let each = Duration::from_secs(ask_seconds);
            fetch(home, PeerId::from_uuid(from), hash, out, each).await
        }
    }
}

async fn send(home: &Path, to: PeerId, path: PathBuf) -> CliResult {
    let name = path
        .file_name()
        .ok_or("the path names no file")?
        .to_string_lossy()
        .into_owned();
    let airc = attached_airc(home).await?;
    let share_home = home.to_path_buf();
    let source = path.clone();
    let reference =
        tokio::task::spawn_blocking(move || BlobShare::open(&share_home)?.offer(&source, to))
            .await??;
    let hash = reference.hash.to_hex();
    println!(
        "offered: {name}  {} B  sha256 {hash}  to {to}",
        reference.size_bytes
    );

    // listening and attached before the peer hears of it, so its first ask is served
    let mut served = airc.blob_served();
    let year = Duration::from_secs(365 * 24 * 60 * 60);
    let _attached = airc
        .addressed_inbox(tokio::time::Instant::now() + year)
        .await?;
    let socket = crate::cli::default_socket_path_in(home);
    sync_daemon_peers_for_current_rooms(home, socket.clone()).await?;
    let notice = format!(
        "file offered: {name} ({} B, sha256 {hash}). Fetch it with: airc file fetch --from {} {hash} --out {name}",
        reference.size_bytes,
        airc.peer_id()
    );
    crate::send_commands::run_msg(home, socket, None, &notice, Some(to)).await?;

    let mut said = 0u64;
    loop {
        use tokio::sync::broadcast::error::RecvError;
        let event = match served.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return Err("this identity stopped serving".into()),
        };
        if event.to != to || event.hash != reference.hash {
            continue;
        }
        if event.received {
            println!(
                "received: {to} holds {name}, verified ({} B)",
                event.size_bytes
            );
            return Ok(());
        }
        if let Some(percent) = stride(event.through, event.size_bytes, &mut said) {
            println!(
                "sent: {percent}%  {} of {} B",
                event.through, event.size_bytes
            );
        }
    }
}

async fn fetch(
    home: &Path,
    from: PeerId,
    hash: ContentHash,
    out: Option<PathBuf>,
    each: Duration,
) -> CliResult {
    let airc = attached_airc(home).await?;
    let socket = crate::cli::default_socket_path_in(home);
    sync_daemon_peers_for_current_rooms(home, socket).await?;
    let mut said = 0u64;
    let mut resumed = None;
    let reference = airc
        .fetch_blob(from, hash, each, |at: Fetched| {
            if resumed.is_none() {
                resumed = Some(at.held);
                println!(
                    "fetching: {} B, starting at byte {}",
                    at.size_bytes, at.held
                );
            } else if let Some(percent) = stride(at.held, at.size_bytes, &mut said) {
                println!("fetched: {percent}%  {} of {} B", at.held, at.size_bytes);
            }
        })
        .await?;
    let hash = reference.hash.to_hex();
    match out {
        Some(out) => {
            let share_home = home.to_path_buf();
            let (to, verified) = (out.clone(), reference.clone());
            tokio::task::spawn_blocking(move || {
                BlobShare::open(&share_home)?.store().export(&verified, &to)
            })
            .await??;
            println!(
                "held: {} B  sha256 {hash}  written to {}",
                reference.size_bytes,
                out.display()
            );
        }
        None => println!(
            "held: {} B  sha256 {hash}  in this machine's blob store",
            reference.size_bytes
        ),
    }
    Ok(())
}

/// The percent to say when progress crossed another twentieth since the last one said.
fn stride(done: u64, of: u64, said: &mut u64) -> Option<u64> {
    // an empty file is whole at once
    let percent = done.saturating_mul(100).checked_div(of).unwrap_or(100);
    (percent >= *said + 5 || (percent == 100 && *said < 100)).then(|| {
        *said = percent;
        percent
    })
}
