//! Work artifacts reach the nodes that read them (card 8b2c0118; Joel 2026-12-21: airc owns work artifacts, since it
//! coordinates the work).
//!
//! A submission event carries only its artifact's [`MediaRef`]; the bytes live in the publisher's store. A node that
//! holds the event but not the bytes fetches them itself: [`BlobFetcher`] is one owned worker per scope that hears
//! (a) the scope's own work events, (b) addressed piece requests from peers, (c) sessions being installed, and says
//! piece requests, piece answers and stored blobs. Nothing a resident does waits on it: a consumer reads the store,
//! and a missing artifact is "not here yet", never a blocking fetch.
//!
//! The carrier is the addressed command bus (`command_bus.rs`): one request per piece, one terminal result, sealed to
//! its two ends and never persisted. A piece is [`PIECE_BYTES`], small enough that the sealed frame fits the smallest
//! route's frame (UDP's 60 KiB datagram) with its envelope, signature and AEAD overhead. Disk work runs on blocking
//! workers. No timer, poll or sleep: a want with no route waits for the next session install, a lagged event stream
//! rescans the boards, and a restart rescans them at start.

mod serve;
mod wire;

pub use wire::{PieceAnswer, PieceRefused, PieceRequest, BLOB_PIECE_COMMAND};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use airc_blobs::{
    Accepted, Assembly, ContentAddressedStore, ContentHash, FsStore, MediaRef, Piece,
};
use airc_core::{MentionTarget, PeerId, RoomId};
use airc_work::{SubmissionId, WorkCardId, WorkEvent};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

use crate::error::AircError;
use crate::Airc;

/// One piece's bytes. The sealed frame adds the envelope, its signature, the addressed wrapper and the AEAD tag; 32 KiB
/// leaves over 27 KiB of the 60 KiB UDP datagram for them (wire.rs measures the piece's own CBOR overhead).
pub const PIECE_BYTES: u32 = 32 * 1024;
/// Pieces of one blob asked for at once.
const PIECES_IN_FLIGHT: usize = 4;
/// Requests answered at once; past this the worker stops reading its addressed inbox, which is its backpressure.
const SERVING: usize = 4;
/// Wants a caller may queue ahead of the worker.
const INBOX: usize = 64;
/// How long one piece request may take, handshake included. A piece is one frame each way.
const PIECE_DEADLINE: Duration = Duration::from_secs(30);

/// One artifact this node should hold: a submission on one of its boards whose bytes its store lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub room: RoomId,
    pub card: WorkCardId,
    pub submission: SubmissionId,
    pub artifact: MediaRef,
    pub publisher: PeerId,
}

/// What the worker has done, for the measured receipts (completion, bytes, retries, refusals).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchStats {
    pub wanted: u64,
    pub stored: u64,
    pub bytes_received: u64,
    pub pieces_served: u64,
    pub bytes_served: u64,
    pub retries: u64,
    pub refused: u64,
    pub served_refused: u64,
    /// Wants waiting for a route or for their holder.
    pub pending: u64,
}

/// Why a caller's want did not reach the worker.
#[derive(Debug, thiserror::Error)]
pub enum WantRefused {
    #[error("the blob fetcher has stopped")]
    Stopped,
}

/// The running fetcher. Dropping it does not stop the worker; [`BlobFetcherHandle::shutdown`] stops and joins it.
pub struct BlobFetcherHandle {
    wants: mpsc::Sender<Wanted>,
    stop: Arc<Notify>,
    stats: watch::Receiver<FetchStats>,
    task: JoinHandle<()>,
}

impl BlobFetcherHandle {
    /// Ask for one artifact. Waits only for room in the worker's bounded inbox, never for the fetch.
    pub async fn want(&self, wanted: Wanted) -> Result<(), WantRefused> {
        self.wants
            .send(wanted)
            .await
            .map_err(|_| WantRefused::Stopped)
    }

    pub fn stats(&self) -> watch::Receiver<FetchStats> {
        self.stats.clone()
    }

    /// Stop the worker (it answers the stop before anything else in its inbox) and wait for it. Partial assemblies
    /// are dropped; nothing partial was ever stored.
    pub async fn shutdown(self) {
        self.stop.notify_one();
        if let Err(joined) = self.task.await {
            eprintln!("airc blob fetcher: worker ended abnormally: {joined}");
        }
    }
}

impl Airc {
    /// This scope's one artifact store, `<home>/blobs`.
    pub fn blob_store(&self) -> Result<FsStore, AircError> {
        FsStore::at_home(self.home())
            .map_err(|error| AircError::Transport(format!("blob store: {error}")))
    }

    /// Start this scope's fetcher. The daemon host starts one per scope at startup and joins it at shutdown.
    pub async fn start_blob_fetcher(&self) -> Result<BlobFetcherHandle, AircError> {
        let store = Arc::new(self.blob_store()?);
        // the node's one trust store, the one the daemon's addressed admission reads and the account registry's
        // import writes OwnAccount into (account_registry.rs): a persona scope's own home holds no tiers
        let trust = Arc::new(
            airc_trust::TrustStore::open(self.wire_root())
                .await
                .map_err(|error| AircError::Transport(format!("blob fetcher trust: {error}")))?,
        );
        let inbox = self
            .addressed_inbox(tokio::time::Instant::now() + PIECE_DEADLINE)
            .await
            .map_err(|error| AircError::Transport(error.to_string()))?;
        let events = self.subscribe().await?;
        let route = self.sessions_installed();
        let (wants_tx, wants_rx) = mpsc::channel(INBOX);
        let stop = Arc::new(Notify::new());
        let (stats_tx, stats_rx) = watch::channel(FetchStats::default());
        let worker = Worker {
            airc: self.clone(),
            store,
            trust,
            pending: HashMap::new(),
            work: FuturesUnordered::new(),
            requests: 0,
            serving: 0,
            stats: stats_tx,
        };
        let task = tokio::spawn(worker.run(wants_rx, inbox, events, route, Arc::clone(&stop)));
        Ok(BlobFetcherHandle {
            wants: wants_tx,
            stop,
            stats: stats_rx,
            task,
        })
    }
}

/// One artifact this node wants, through its three states.
struct Pending {
    wanted: Wanted,
    state: State,
}

enum State {
    /// The store is being asked whether it already holds the artifact.
    Checking,
    /// Pieces are being fetched.
    Assembling {
        assembly: Assembly,
        in_flight: usize,
        /// No route to the publisher, or its last request lapsed: asked again at the next session install. The route
        /// watch keeps every install it has not been asked about, so an install that lands while a request is failing
        /// still wakes this want (no lost wake).
        waiting: bool,
    },
    /// The verified whole is being written; a duplicate want of the same hash coalesces here.
    Storing,
}

/// What a finished future tells the worker.
enum Done {
    Checked {
        hash: ContentHash,
        held: Result<bool, String>,
    },
    Answer {
        hash: ContentHash,
        piece: Piece,
        result: Result<PieceAnswer, AircError>,
    },
    Stored {
        hash: ContentHash,
        result: Result<ContentHash, String>,
    },
    Scanned(Result<Vec<Wanted>, AircError>),
    Served {
        bytes: Option<u64>,
    },
}

struct Worker {
    airc: Airc,
    store: Arc<FsStore>,
    trust: Arc<airc_trust::TrustStore>,
    pending: HashMap<ContentHash, Pending>,
    work: FuturesUnordered<BoxFuture<'static, Done>>,
    requests: usize,
    serving: usize,
    stats: watch::Sender<FetchStats>,
}

impl Worker {
    async fn run(
        mut self,
        mut wants: mpsc::Receiver<Wanted>,
        mut inbox: crate::AddressedInbox,
        mut events: crate::stream::EventStream,
        mut route: watch::Receiver<u64>,
        stop: Arc<Notify>,
    ) {
        self.scan(); // restart: every board's submissions this store lacks
        loop {
            tokio::select! {
                biased;
                () = stop.notified() => break,
                Some(done) = self.work.next() => self.done(done),
                Some(wanted) = wants.recv() => self.want(wanted),
                changed = route.changed() => match changed {
                    Ok(()) => self.retry_waiting(),
                    Err(_) => break, // the identity's addressed state is gone: nothing can be fetched or served
                },
                received = inbox.next(), if self.serving < SERVING => match received {
                    Ok(request) => self.serve(request),
                    Err(crate::addressed::InboxError::Lagged { lost }) => self.stats.send_modify(|stats| stats.served_refused += lost),
                    Err(crate::addressed::InboxError::Expired { .. }) => self.stats.send_modify(|stats| stats.served_refused += 1),
                    Err(crate::addressed::InboxError::Closed) => break,
                },
                event = events.next() => match event {
                    Some(Ok(event)) => self.heard(&event),
                    Some(Err(_lagged)) => self.scan(), // events were lost: the boards say what is wanted
                    None => break,
                },
            }
        }
    }

    fn want(&mut self, wanted: Wanted) {
        if wanted.publisher == self.airc.peer_id()
            || self.pending.contains_key(&wanted.artifact.hash)
        {
            return; // our own artifact, or already wanted (coalesced by hash; every want here is from our own boards)
        }
        let hash = wanted.artifact.hash.clone();
        // the store may already hold it (a restart's scan, or a peer's copy arrived another way): checked on a blocking worker
        let store = Arc::clone(&self.store);
        let check = wanted.artifact.clone();
        self.pending.insert(
            hash.clone(),
            Pending {
                wanted,
                state: State::Checking,
            },
        );
        self.stats.send_modify(|stats| {
            stats.wanted += 1;
            stats.pending += 1;
        });
        self.work.push(Box::pin(async move {
            let held = match tokio::task::spawn_blocking(move || {
                store.get_verified(&check, check.size_bytes)
            })
            .await
            {
                Ok(Ok(_)) => Ok(true),
                Ok(Err(airc_blobs::BlobError::NotFound { .. })) => Ok(false),
                // a corrupt or wrong-sized copy is not held: refetching replaces it with a verified one
                Ok(Err(
                    airc_blobs::BlobError::HashMismatch { .. }
                    | airc_blobs::BlobError::SizeMismatch { .. },
                )) => Ok(false),
                Ok(Err(error)) => Err(error.to_string()),
                Err(joined) => Err(joined.to_string()),
            };
            Done::Checked { hash, held }
        }));
    }

    /// Ask for missing pieces of `hash` up to the in-flight bound.
    fn ask(&mut self, hash: &ContentHash) {
        let Some(pending) = self.pending.get_mut(hash) else {
            return;
        };
        let State::Assembling {
            assembly,
            in_flight,
            waiting,
        } = &mut pending.state
        else {
            return;
        };
        *waiting = false;
        let asking: Vec<Piece> = assembly
            .missing()
            .skip(*in_flight)
            .take(PIECES_IN_FLIGHT.saturating_sub(*in_flight))
            .collect();
        for piece in asking {
            *in_flight += 1;
            self.requests += 1;
            let request = PieceRequest {
                room: pending.wanted.room,
                card: pending.wanted.card,
                submission: pending.wanted.submission,
                hash: hash.clone(),
                size_bytes: pending.wanted.artifact.size_bytes,
                piece,
            };
            let (airc, publisher, hash) =
                (self.airc.clone(), pending.wanted.publisher, hash.clone());
            self.work.push(Box::pin(async move {
                let result = async {
                    let body = wire::encode(&request)
                        .map_err(|error| AircError::Transport(error.to_string()))?;
                    let pending = airc
                        .request(
                            MentionTarget::Peer(publisher),
                            wire::piece_request_headers(),
                            body,
                            PIECE_DEADLINE,
                        )
                        .await?;
                    let reply = airc.await_reply(pending).await?;
                    wire::decode::<PieceAnswer>(reply.body())
                        .map_err(|error| AircError::Transport(error.to_string()))
                }
                .await;
                Done::Answer {
                    hash,
                    piece,
                    result,
                }
            }));
        }
    }

    fn done(&mut self, done: Done) {
        match done {
            Done::Checked { hash, held } => self.checked(hash, held),
            Done::Answer {
                hash,
                piece,
                result,
            } => self.answered(hash, piece, result),
            Done::Stored { hash, result } => self.settled(&hash, result.map(|_| ())),
            Done::Scanned(Ok(wanted)) => wanted.into_iter().for_each(|wanted| self.want(wanted)),
            Done::Scanned(Err(error)) => eprintln!("airc blob fetcher: board scan failed: {error}"),
            Done::Served { bytes } => {
                self.serving -= 1;
                self.stats.send_modify(|stats| match bytes {
                    Some(bytes) => {
                        stats.pieces_served += 1;
                        stats.bytes_served += bytes;
                    }
                    None => stats.served_refused += 1,
                });
            }
        }
    }

    /// The store answered whether it holds the artifact.
    fn checked(&mut self, hash: ContentHash, held: Result<bool, String>) {
        match held {
            Ok(true) => self.settled(&hash, Ok(())),
            Ok(false) => {
                let Some(pending) = self.pending.get_mut(&hash) else {
                    return;
                };
                match Assembly::new(
                    pending.wanted.artifact.clone(),
                    PIECE_BYTES,
                    pending.wanted.artifact.size_bytes,
                ) {
                    Ok(assembly) => {
                        pending.state = State::Assembling {
                            assembly,
                            in_flight: 0,
                            waiting: false,
                        };
                        self.ask(&hash);
                    }
                    Err(refused) => self.settled(&hash, Err(refused.to_string())),
                }
            }
            Err(error) => self.settled(&hash, Err(error)),
        }
    }

    fn answered(
        &mut self,
        hash: ContentHash,
        piece: Piece,
        result: Result<PieceAnswer, AircError>,
    ) {
        self.requests -= 1;
        let Some(pending) = self.pending.get_mut(&hash) else {
            return;
        };
        let publisher = pending.wanted.publisher;
        let State::Assembling {
            assembly,
            in_flight,
            waiting,
        } = &mut pending.state
        else {
            return;
        };
        *in_flight -= 1;
        match result {
            Ok(PieceAnswer::Piece(bytes)) => match assembly.accept(piece, &bytes) {
                Ok(Accepted::Held) => self
                    .stats
                    .send_modify(|stats| stats.bytes_received += bytes.len() as u64),
                Ok(Accepted::Duplicate) => {}
                Err(refused) => {
                    // a piece that does not fit is the holder's fault: this want ends, typed and counted
                    return self.settled(
                        &hash,
                        Err(format!(
                            "piece {} from {publisher:?}: {refused}",
                            piece.index
                        )),
                    );
                }
            },
            // the holder will not send it: this want ends here, and a later board event or scan may want it again
            Ok(PieceAnswer::Refused(refused)) => {
                return self.settled(&hash, Err(format!("refused by {publisher:?}: {refused}")))
            }
            Err(error) => {
                // no route, a failed handshake or a lapsed deadline: the piece stays missing until the next session install
                eprintln!(
                    "airc blob fetcher: {} piece {} not delivered: {error}",
                    hash.to_hex(),
                    piece.index
                );
                *waiting = true;
                self.stats.send_modify(|stats| stats.retries += 1);
                return;
            }
        }
        if !assembly.is_complete() {
            if !*waiting {
                self.ask(&hash);
            }
            return;
        }
        if *in_flight > 0 {
            return; // the last duplicates settle first
        }
        let State::Assembling { assembly, .. } =
            std::mem::replace(&mut pending.state, State::Storing)
        else {
            return;
        };
        let store = Arc::clone(&self.store);
        self.work.push(Box::pin(async move {
            let result = match tokio::task::spawn_blocking(move || assembly.finish(&store)).await {
                Ok(Ok(stored)) => Ok(stored),
                Ok(Err(refused)) => Err(refused.to_string()),
                Err(joined) => Err(joined.to_string()),
            };
            Done::Stored { hash, result }
        }));
    }

    /// A want ends: stored (or already held), or refused with its reason.
    fn settled(&mut self, hash: &ContentHash, outcome: Result<(), String>) {
        let Some(pending) = self.pending.remove(hash) else {
            return;
        };
        match outcome {
            Ok(()) => self.stats.send_modify(|stats| {
                stats.stored += 1;
                stats.pending = stats.pending.saturating_sub(1);
            }),
            Err(why) => {
                eprintln!(
                    "airc blob fetcher: submission {:?} artifact {} not fetched: {why}",
                    pending.wanted.submission,
                    hash.to_hex()
                );
                self.stats.send_modify(|stats| {
                    stats.refused += 1;
                    stats.pending = stats.pending.saturating_sub(1);
                });
            }
        }
    }

    fn retry_waiting(&mut self) {
        let waiting: Vec<ContentHash> = self
            .pending
            .iter()
            .filter(|(_, pending)| matches!(pending.state, State::Assembling { waiting: true, .. }))
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in waiting {
            self.ask(&hash);
        }
    }

    fn serve(&mut self, request: Arc<crate::VerifiedAddressed>) {
        if request.kind() != crate::AddressedKind::Command
            || !wire::is_piece_request(request.headers())
        {
            return; // another consumer's command
        }
        let asked: PieceRequest = match wire::decode(request.body()) {
            Ok(asked) => asked,
            Err(error) => {
                eprintln!(
                    "airc blob fetcher: undecodable piece request from {:?}: {error}",
                    request.from()
                );
                self.stats.send_modify(|stats| stats.served_refused += 1);
                return;
            }
        };
        self.serving += 1;
        let (airc, store, trust) = (
            self.airc.clone(),
            Arc::clone(&self.store),
            Arc::clone(&self.trust),
        );
        self.work.push(Box::pin(async move {
            let answer = serve::answer(&airc, &store, &trust, request.from(), asked).await;
            let bytes = match &answer {
                PieceAnswer::Piece(bytes) => Some(bytes.len() as u64),
                PieceAnswer::Refused(_) => None,
            };
            let sent = match wire::encode(&answer) {
                Ok(body) => airc
                    .reply(&request, airc_core::Headers::new(), body)
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            match sent {
                Ok(()) => Done::Served { bytes },
                Err(error) => {
                    eprintln!(
                        "airc blob fetcher: answer to {:?} not sent: {error}",
                        request.from()
                    );
                    Done::Served { bytes: None }
                }
            }
        }));
    }

    /// A submission heard on one of this scope's rooms whose artifact this store may lack.
    fn heard(&mut self, event: &airc_core::TranscriptEvent) {
        if !airc_work::transcript_is_work_event(event) {
            return;
        }
        let Ok(decoded) = airc_work::decode_transcript_work_event(event) else {
            return;
        };
        if let WorkEvent::WorkSubmitted(submission) = decoded.event {
            self.want(Wanted {
                room: event.room_id,
                card: submission.card_id,
                submission: submission.submission_id,
                artifact: submission.artifact,
                publisher: submission.publisher,
            });
        }
    }

    /// Every board's submissions whose artifact this store lacks, read off the worker's loop.
    fn scan(&mut self) {
        let (airc, store) = (self.airc.clone(), Arc::clone(&self.store));
        self.work.push(Box::pin(async move {
            let scanned = async {
                let mut wanted = Vec::new();
                for subscription in airc.subscriptions().await? {
                    let board = airc.work_board_in(&subscription.as_room()).await?;
                    for card in board.card_ids().filter_map(|id| board.card(id)) {
                        for submission in &card.submissions {
                            wanted.push(Wanted {
                                room: subscription.room_id,
                                card: submission.card_id,
                                submission: submission.submission_id,
                                artifact: submission.artifact.clone(),
                                publisher: submission.publisher,
                            });
                        }
                    }
                }
                let held = tokio::task::spawn_blocking(move || {
                    wanted
                        .retain(|wanted| !matches!(store.exists(&wanted.artifact.hash), Ok(true)));
                    wanted
                })
                .await
                .map_err(|joined| AircError::Transport(joined.to_string()))?;
                Ok(held)
            }
            .await;
            Done::Scanned(scanned)
        }));
    }
}
