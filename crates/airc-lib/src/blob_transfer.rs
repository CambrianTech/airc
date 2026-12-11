//! A file between two peers, by peer id and content hash (card 92e6ba37).
//!
//! ## Why (2026-12-10)
//!
//! A peer needed two model files from another (833 MB and 19 MB). airc had no way to move
//! them, so the copy went by `scp` to a remembered LAN address; the address had changed, the
//! copy stalled at 13.7 MB, and an agent read `ipconfig` and posted the new address by hand.
//! airc already knows every peer, its keys and its live route. A typed address is what it
//! exists to replace.
//!
//! ## Asked for on the control plane, moved on the stream plane
//!
//! A file is offered to one peer ([`BlobShare::offer`]: it enters the content-addressed store
//! and a marker names who may fetch it). That peer asks the holder to describe the hash, then
//! offers it a stream channel ([`crate::stream_open`]) and asks for the file from the byte its
//! own part ends at ([`Airc::fetch_blob`]). The asks are sealed addressed frames. The bytes are
//! not: they ride one `Ordered` lane of the channel (`airc_stream`), sealed block by block
//! under keys derived from the two peers' session, on a TCP connection of the channel's own,
//! the same carrier a token stream or a mind's KV takes. The receiver's part is the lane's
//! resume point, so a fetch that fails mid-file continues at the byte it held when it is run
//! again (`airc_blobs::transfer`).
//!
//! The first version asked for one block per addressed request and measured 0.4 MiB/s with a
//! 13.6x wire expansion (CBOR and JSON byte arrays); it is deleted, not kept beside this.
//!
//! The hash is not a capability. A holder answers only the peer a blob was offered to;
//! everyone else, enrolled or not, gets [`BlobRefusal::NotOffered`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use airc_blobs::{Arrival, BlobError, ContentHash, FsStore, MediaRef};
use airc_core::{Body, Headers, MentionTarget, PeerId};
use airc_protocol::stream_channel::ChannelCipher;
use airc_protocol::stream_lane::{OrderedReceiver, OrderedSender};
use airc_stream::{receive_ordered, send_ordered, CarrierError};
use serde::{Deserialize, Serialize};

use crate::stream_open::{ChannelOffer, ChannelRefusal, TakenChannel};
use crate::{Airc, AircError};

/// Marks an addressed frame of this exchange; the value is one of the kinds below.
pub const HEADER_AIRC_BLOB: &str = "airc.blob";
pub const BLOB_ASK: &str = "ask";
const BLOB_DESCRIBED: &str = "described";
const BLOB_STREAMING: &str = "streaming";
const BLOB_THANKED: &str = "thanked";
const BLOB_REFUSED: &str = "refused";

/// A file's lane in its channel. One file a channel, so one lane.
const LANE: u32 = 0;
/// One sealed block of the lane. Measured on the M5 (2026-12-10, loopback, release): 256 KiB to
/// 1 MiB blocks move at 1.1-1.3x of a raw copy; 64 KiB loses a quarter and 4 MiB a fifth
/// (`docs/stream-plane-crypto.md`, "Measured").
const BLOCK_BYTES: usize = 1024 * 1024;
/// The sender's ring and the receiver's window: how far the holder may read ahead of what the
/// receiver has written to its part. Eight blocks; not yet measured against other depths (C2).
const RING_BYTES: usize = 8 * BLOCK_BYTES;
/// The cipher a file's blocks are sealed with. AES-256-GCM is the measured faster one on hosts
/// with AES instructions (M5: 6,549 MiB/s a core against 1,935 for ChaCha20-Poly1305); choosing
/// by what each host measures is the channel's next step, so it is named here, once.
const CIPHER: ChannelCipher = ChannelCipher::Aes256Gcm;

/// What a receiver asks a holder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BlobAsk {
    /// Size and type of the blob offered to me under this hash.
    Describe { hash: ContentHash },
    /// Stream it to me from `offset` on the channel I am offering.
    Stream {
        reference: MediaRef,
        offset: u64,
        channel: ChannelOffer,
    },
    /// I hold every byte of it, verified against its hash.
    Received { hash: ContentHash },
}

/// What a holder just did for a peer, said to whoever on this identity is listening
/// ([`Airc::blob_served`]): the sender of a file ends on `received`, never on a timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobServed {
    pub to: PeerId,
    pub hash: ContentHash,
    /// The byte of the blob `to` has confirmed it holds, said when a stream to it ends.
    pub through: u64,
    pub size_bytes: u64,
    /// `to` said it holds the whole blob.
    pub received: bool,
}

/// Why a holder did not answer with bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum BlobRefusal {
    #[error("no blob under that hash is offered to this peer")]
    NotOffered,
    #[error("the blob ends at byte {expected_offset}")]
    PastEnd { expected_offset: u64 },
    #[error("the holder could not read the blob: {reason}")]
    Unreadable { reason: String },
    #[error("the ask did not decode")]
    Malformed,
    #[error("the stream channel did not open: {0}")]
    Channel(ChannelRefusal),
}

/// Why a fetch stopped. `held` bytes stay in the receiver's part; the next fetch continues there.
#[derive(Debug, thiserror::Error)]
pub enum BlobFetchError {
    #[error("the holder refused: {0}")]
    Refused(#[from] BlobRefusal),
    #[error("the local store: {0}")]
    Store(#[from] BlobError),
    #[error("no answer from the holder with {held} bytes held: {source}")]
    Route { held: u64, source: AircError },
    #[error("the holder's answer did not decode: {0}")]
    Answer(String),
    #[error("the stream channel did not open: {0}")]
    Channel(#[from] ChannelRefusal),
    #[error("the stream ended with {held} bytes held: {source}")]
    Stream { held: u64, source: CarrierError },
}

/// How far a fetch has come, said each time bytes reach its part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fetched {
    pub held: u64,
    pub size_bytes: u64,
}

/// This machine's blob store with the record of which peer each blob was offered to.
pub struct BlobShare {
    store: FsStore,
    offers: PathBuf,
}

impl BlobShare {
    /// The share of the machine account that owns `home`.
    pub fn open(home: &Path) -> Result<Self, BlobError> {
        let root = crate::machine_account_home(home).join("blobs");
        let offers = root.join("offers");
        std::fs::create_dir_all(&offers)
            .map_err(|error| BlobError::Io(format!("create_dir_all {offers:?}: {error}")))?;
        Ok(Self {
            store: FsStore::new(&root)?,
            offers,
        })
    }

    pub fn store(&self) -> &FsStore {
        &self.store
    }

    /// Store the file at `source` and let `to` fetch it.
    pub fn offer(&self, source: &Path, to: PeerId) -> Result<MediaRef, BlobError> {
        let reference = self.store.put_file(source)?;
        let marker = self.marker(&reference.hash, to);
        std::fs::write(&marker, reference.size_bytes.to_le_bytes())
            .map_err(|error| BlobError::Io(format!("write {marker:?}: {error}")))?;
        Ok(reference)
    }

    /// The blob under `hash` if it was offered to `to`.
    fn offered(&self, hash: &ContentHash, to: PeerId) -> Result<Option<MediaRef>, BlobError> {
        let marker = self.marker(hash, to);
        let bytes = match std::fs::read(&marker) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(BlobError::Io(format!("read {marker:?}: {error}"))),
        };
        let size_bytes = <[u8; 8]>::try_from(bytes.as_slice())
            .map(u64::from_le_bytes)
            .map_err(|_| BlobError::Io(format!("offer marker {marker:?} is not a size")))?;
        Ok(Some(MediaRef {
            hash: hash.clone(),
            size_bytes,
            mime: None,
        }))
    }

    fn marker(&self, hash: &ContentHash, to: PeerId) -> PathBuf {
        self.offers.join(format!("{}.{to}", hash.to_hex()))
    }

    /// The holder's answer to one ask from `from`.
    fn answer(&self, from: PeerId, ask: BlobAsk) -> Result<Answer, BlobRefusal> {
        let unreadable = |error: BlobError| BlobRefusal::Unreadable {
            reason: error.to_string(),
        };
        match ask {
            BlobAsk::Describe { hash } => self
                .offered(&hash, from)
                .map_err(unreadable)?
                .map(Answer::Described)
                .ok_or(BlobRefusal::NotOffered),
            BlobAsk::Stream {
                reference,
                offset,
                channel,
            } => {
                let offered = self
                    .offered(&reference.hash, from)
                    .map_err(unreadable)?
                    .ok_or(BlobRefusal::NotOffered)?;
                match self.store.open_from(&offered, offset) {
                    Ok(file) => Ok(Answer::Stream {
                        offered,
                        offset,
                        file,
                        channel,
                    }),
                    Err(BlobError::OutOfOrder {
                        expected_offset, ..
                    }) => Err(BlobRefusal::PastEnd { expected_offset }),
                    Err(error) => Err(unreadable(error)),
                }
            }
            BlobAsk::Received { hash } => self
                .offered(&hash, from)
                .map_err(unreadable)?
                .map(Answer::Thanked)
                .ok_or(BlobRefusal::NotOffered),
        }
    }
}

enum Answer {
    Described(MediaRef),
    Stream {
        offered: MediaRef,
        offset: u64,
        file: std::fs::File,
        channel: ChannelOffer,
    },
    Thanked(MediaRef),
}

fn blob_headers(kind: &str) -> Headers {
    let mut headers = Headers::new();
    // like a backfill page, the asks of a transfer are not history
    headers.insert(
        airc_protocol::headers_keys::HEADER_AIRC_DELIVERY_CLASS.to_string(),
        crate::publish::delivery_class_header_value(airc_bus::DeliveryClass::RequestResponse)
            .to_string(),
    );
    headers.insert(HEADER_AIRC_BLOB.into(), kind.into());
    headers
}

fn json<T: Serialize>(value: &T) -> Result<Body, AircError> {
    Ok(Body::Json(serde_json::to_value(value)?))
}

impl Airc {
    /// Answer a blob ask from the peer it was verified to come from. A refusal is a typed
    /// reply, never silence: the receiver stops on it instead of waiting out a deadline.
    pub async fn serve_blob(&self, request: &crate::VerifiedAddressed) -> Result<(), AircError> {
        let from = request.from();
        let home = self.home().to_path_buf();
        let ask = match request.body() {
            Body::Json(value) => serde_json::from_value::<BlobAsk>(value.clone()).ok(),
            Body::Binary(_) => None,
        };
        let answer = match ask {
            None => Err(BlobRefusal::Malformed),
            Some(ask) => tokio::task::spawn_blocking(move || {
                BlobShare::open(&home)
                    .map_err(|error| BlobRefusal::Unreadable {
                        reason: error.to_string(),
                    })?
                    .answer(from, ask)
            })
            .await
            .map_err(|error| AircError::Transport(format!("blob answer task: {error}")))?,
        };
        let mut stream = None;
        let (kind, body, thanked) = match answer {
            Ok(Answer::Described(reference)) => (BLOB_DESCRIBED, json(&reference)?, None),
            Ok(Answer::Stream {
                offered,
                offset,
                file,
                channel,
            }) => match self.take_channel(from, &channel).await {
                Ok(taken) => {
                    let at = taken.at;
                    stream = Some((offered, offset, file, taken));
                    (BLOB_STREAMING, json(&at)?, None)
                }
                Err(refusal) => (BLOB_REFUSED, json(&BlobRefusal::Channel(refusal))?, None),
            },
            Ok(Answer::Thanked(offered)) => (BLOB_THANKED, json(&offered)?, Some(offered)),
            Err(refusal) => (BLOB_REFUSED, json(&refusal)?, None),
        };
        self.reply(request, blob_headers(kind), body).await?;
        if let Some(offered) = thanked {
            self.say_served(from, &offered, offered.size_bytes, true);
        }
        if let Some((offered, offset, file, taken)) = stream {
            let airc = self.clone();
            // the stream outlives this answer; its end is said on `blob_served`
            tokio::spawn(async move {
                let TakenChannel { keys, carrier, .. } = taken;
                let (credits, wire) = carrier.into_split();
                let mut lane = OrderedSender::new(LANE, offset, RING_BYTES, BLOCK_BYTES);
                let source = tokio::fs::File::from_std(file);
                if let Err(error) = send_ordered(&keys, &mut lane, source, wire, credits).await {
                    tracing::warn!(target: "airc::blob", to = %from, hash = %offered.hash.to_hex(),
                        confirmed = lane.confirmed(), %error, "a blob stream ended early");
                }
                airc.say_served(from, &offered, lane.confirmed(), false);
            });
        }
        Ok(())
    }

    fn say_served(&self, to: PeerId, offered: &MediaRef, through: u64, received: bool) {
        // nobody listening is not an error: a daemon serves with no sender waiting
        let _ = self.inner.blob_served.send(BlobServed {
            to,
            hash: offered.hash.clone(),
            through,
            size_bytes: offered.size_bytes,
            received,
        });
    }

    /// Every stream this identity ends and every peer's word that it holds a blob, from now.
    pub fn blob_served(&self) -> tokio::sync::broadcast::Receiver<BlobServed> {
        self.inner.blob_served.subscribe()
    }

    /// One ask and its answer; `held` is only what a route failure reports.
    async fn ask_blob(
        &self,
        holder: PeerId,
        ask: &BlobAsk,
        each: Duration,
        held: u64,
    ) -> Result<std::sync::Arc<crate::VerifiedAddressed>, BlobFetchError> {
        let route = |source| BlobFetchError::Route { held, source };
        let body = json(ask).map_err(route)?;
        let pending = self
            .request(
                MentionTarget::Peer(holder),
                blob_headers(BLOB_ASK),
                body,
                each,
            )
            .await
            .map_err(route)?;
        let reply = self.await_reply(pending).await.map_err(route)?;
        if reply.headers().get(HEADER_AIRC_BLOB).map(String::as_str) == Some(BLOB_REFUSED) {
            let Body::Json(value) = reply.body() else {
                return Err(BlobFetchError::Answer(
                    "a refusal without its reason".into(),
                ));
            };
            return Err(serde_json::from_value::<BlobRefusal>(value.clone())
                .map_err(|error| BlobFetchError::Answer(error.to_string()))?
                .into());
        }
        Ok(reply)
    }

    /// Fetch the blob `holder` offered this peer under `hash` into this machine's store,
    /// continuing a part an earlier fetch left. `each` bounds one ask, never the file;
    /// `progress` hears the position each time bytes reach the part.
    pub async fn fetch_blob(
        &self,
        holder: PeerId,
        hash: ContentHash,
        each: Duration,
        mut progress: impl FnMut(Fetched),
    ) -> Result<MediaRef, BlobFetchError> {
        let described = self
            .ask_blob(holder, &BlobAsk::Describe { hash: hash.clone() }, each, 0)
            .await?;
        let reference = match described.body() {
            Body::Json(value) => serde_json::from_value::<MediaRef>(value.clone())
                .map_err(|error| BlobFetchError::Answer(error.to_string()))?,
            Body::Binary(_) => return Err(BlobFetchError::Answer("a description as bytes".into())),
        };
        if reference.hash != hash {
            return Err(BlobFetchError::Answer(
                "a description of another hash".into(),
            ));
        }
        let home = self.home().to_path_buf();
        let wanted = reference.clone();
        let arrival = blocking(move || BlobShare::open(&home)?.store.receive(wanted)).await?;
        let received = BlobAsk::Received { hash: hash.clone() };
        let receiving = match arrival {
            Arrival::Held => {
                self.ask_blob(holder, &received, each, reference.size_bytes)
                    .await?;
                return Ok(reference);
            }
            Arrival::Receiving(receiving) => receiving,
        };
        progress(Fetched {
            held: receiving.held(),
            size_bytes: reference.size_bytes,
        });
        let offset = receiving.held();
        let offered = self.offer_channel(holder, CIPHER).await?;
        let ask = BlobAsk::Stream {
            reference: reference.clone(),
            offset,
            channel: offered.offer.clone(),
        };
        let reply = self.ask_blob(holder, &ask, each, offset).await?;
        let at = match reply.body() {
            Body::Json(value) => serde_json::from_value::<std::net::SocketAddr>(value.clone())
                .map_err(|error| BlobFetchError::Answer(error.to_string()))?,
            Body::Binary(_) => return Err(BlobFetchError::Answer("a carrier as bytes".into())),
        };
        let (keys, carrier) = offered.accept(at).await?;
        let (wire, credits) = carrier.into_split();
        let mut lane = OrderedReceiver::new(LANE, offset, RING_BYTES as u64);
        let size_bytes = reference.size_bytes;
        let mut part = Some(receiving);
        let streamed = receive_ordered(&keys, &mut lane, wire, credits, async |fresh, range| {
            let lost = || std::io::Error::other("the part was lost to a failed write");
            let mut receiving = part.take().ok_or_else(lost)?;
            let bytes = std::mem::take(fresh);
            // the block is written from the buffer the carrier read it into, off the reactor,
            // and the buffer comes back for the next block
            let (receiving, bytes) = tokio::task::spawn_blocking(move || {
                let at = receiving.held();
                receiving
                    .append(at, &bytes[range])
                    .map(|_| (receiving, bytes))
            })
            .await
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)?;
            progress(Fetched {
                held: receiving.held(),
                size_bytes,
            });
            part = Some(receiving);
            *fresh = bytes;
            Ok(())
        })
        .await;
        if let Err(source) = streamed {
            let held = part.as_ref().map_or(lane.watermark(), |part| part.held());
            return Err(BlobFetchError::Stream { held, source });
        }
        let receiving = part.ok_or(BlobFetchError::Answer(
            "the stream ended without its part".into(),
        ))?;
        let reference = blocking(move || receiving.finish()).await?;
        self.ask_blob(holder, &received, each, reference.size_bytes)
            .await?;
        Ok(reference)
    }
}

/// File work off the reactor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, BlobError> + Send + 'static,
) -> Result<T, BlobError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| BlobError::Io(format!("blob file task: {error}")))?
}
