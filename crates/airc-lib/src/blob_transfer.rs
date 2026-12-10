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
//! ## Pull, in blocks, over the addressed session
//!
//! The same shape as [`crate::backfill`]: the receiver asks, the holder answers, and nothing
//! new is queued on the sender. A file is offered to one peer ([`BlobShare::offer`]: it enters
//! the content-addressed store and a marker names who may fetch it); that peer asks the
//! holder to describe the hash, then for one block at a time from the byte its own part ends
//! at ([`Airc::fetch_blob`]). Each ask and block is a sealed addressed frame, so the bytes
//! are encrypted to the peer and ride whichever route airc selects at that moment: a route
//! change between blocks is invisible, and a fetch that fails mid-file resumes at the byte
//! it held when it is run again (`airc_blobs::transfer`).
//!
//! The hash is not a capability. A holder answers only the peer a blob was offered to;
//! everyone else, enrolled or not, gets [`BlobRefusal::NotOffered`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use airc_blobs::{Arrival, BlobError, ContentHash, FsStore, MediaRef};
use airc_core::{Body, Headers, MentionTarget, PeerId};
use serde::{Deserialize, Serialize};

use crate::{Airc, AircError};

/// Marks an addressed frame of this exchange; the value is one of the kinds below.
pub const HEADER_AIRC_BLOB: &str = "airc.blob";
pub const BLOB_ASK: &str = "ask";
const BLOB_DESCRIBED: &str = "described";
const BLOB_BLOCK: &str = "block";
const BLOB_THANKED: &str = "thanked";
const BLOB_REFUSED: &str = "refused";

/// The most bytes one block carries: the largest power of two whose frame fits the transport.
/// Today a byte of a block costs about 13.6 on the wire: the addressed payload is CBOR, which
/// writes a byte vector as an integer array (2 bytes each for values over 23); its ciphertext
/// is CBOR'd the same way again (x1.9); and the LAN adapter sends the frame as JSON, a decimal
/// array (x3.6). The frame cap is 16 MiB (`lan_tcp::MAX_FRAME_BYTES`), so 1 MiB is the most
/// that fits; `a_worst_case_block_fits_one_frame` measures it through the same codecs. Bytes
/// carried as bytes would lift this 13x and is a wire format change of its own (card 6daa53cb).
pub const BLOCK_BYTES: u32 = 1024 * 1024;

/// What a receiver asks a holder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BlobAsk {
    /// Size and type of the blob offered to me under this hash.
    Describe { hash: ContentHash },
    /// At most `limit` bytes of it from `offset`.
    Block {
        reference: MediaRef,
        offset: u64,
        limit: u32,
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
    /// Bytes of the blob sent to `to` so far in this exchange.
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
}

/// How far a fetch has come, said after every block.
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
            BlobAsk::Block {
                reference,
                offset,
                limit,
            } => {
                let offered = self
                    .offered(&reference.hash, from)
                    .map_err(unreadable)?
                    .ok_or(BlobRefusal::NotOffered)?;
                let limit = limit.min(BLOCK_BYTES) as usize;
                match self.store.read_block(&offered, offset, limit) {
                    Ok(block) => Ok(Answer::Block {
                        through: offset + block.len() as u64,
                        offered,
                        block,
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
    Block {
        offered: MediaRef,
        through: u64,
        block: Vec<u8>,
    },
    Thanked(MediaRef),
}

fn blob_headers(kind: &str) -> Headers {
    let mut headers = Headers::new();
    // like a backfill page, an exchange of blocks is not history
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
        let (kind, body, served) = match answer {
            Ok(Answer::Described(reference)) => (BLOB_DESCRIBED, json(&reference)?, None),
            Ok(Answer::Block {
                offered,
                through,
                block,
            }) => (
                BLOB_BLOCK,
                Body::Binary(block),
                Some((offered, through, false)),
            ),
            Ok(Answer::Thanked(offered)) => {
                let size = offered.size_bytes;
                (BLOB_THANKED, json(&offered)?, Some((offered, size, true)))
            }
            Err(refusal) => (BLOB_REFUSED, json(&refusal)?, None),
        };
        self.reply(request, blob_headers(kind), body).await?;
        if let Some((offered, through, received)) = served {
            // nobody listening is not an error: a daemon serves with no sender waiting
            let _ = self.inner.blob_served.send(BlobServed {
                to: from,
                hash: offered.hash,
                through,
                size_bytes: offered.size_bytes,
                received,
            });
        }
        Ok(())
    }

    /// Every block this identity serves and every peer's word that it holds a blob, from now.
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
    /// `progress` hears the position after every block.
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
        let mut receiving = match arrival {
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
        while !receiving.complete() {
            let offset = receiving.held();
            let ask = BlobAsk::Block {
                reference: reference.clone(),
                offset,
                limit: BLOCK_BYTES,
            };
            let reply = self.ask_blob(holder, &ask, each, offset).await?;
            let Body::Binary(block) = reply.body() else {
                return Err(BlobFetchError::Answer("a block that is not bytes".into()));
            };
            if block.is_empty() {
                return Err(BlobFetchError::Answer(
                    "an empty block before the end".into(),
                ));
            }
            let reply = reply.clone();
            receiving = blocking(move || {
                let Body::Binary(block) = reply.body() else {
                    return Err(BlobError::Io("the block changed kind".into()));
                };
                receiving.append(offset, block)?;
                Ok(receiving)
            })
            .await?;
            progress(Fetched {
                held: receiving.held(),
                size_bytes: reference.size_bytes,
            });
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a block size chosen without the codecs it rides (4 MiB was: the reply
    // was refused FrameTooLarge at the holder and the asker waited out its deadline). The block
    // goes through the encodings a reply takes: sealed payload, ciphertext, JSON frame body.
    #[test]
    fn a_worst_case_block_fits_one_frame() {
        use airc_protocol::addressed::{AddressedKind, AddressedWire, SealedInner};
        const FRAME_CAP: usize = 16 * 1024 * 1024; // lan_tcp::MAX_FRAME_BYTES
        let inner = SealedInner {
            kind: AddressedKind::CommandResult,
            correlation: uuid::Uuid::nil(),
            headers: blob_headers(BLOB_BLOCK),
            body: Body::Binary(vec![0xFF; BLOCK_BYTES as usize]),
        };
        let plaintext = inner.to_plaintext().expect("payload").len();
        // ciphertext is the plaintext's length plus a 16-byte tag, and looks random
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let ciphertext: Vec<u8> = (0..plaintext + 16)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 56) as u8
            })
            .collect();
        let sealed = AddressedWire::Sealed(airc_protocol::session::SealedFrame {
            counter: u64::MAX,
            ciphertext,
        });
        let body = sealed.to_body().expect("sealed body");
        let Body::Binary(wire) = &body else {
            panic!("test: an addressed body is binary")
        };
        let frame = serde_json::to_vec(&body).expect("frame body").len();
        eprintln!(
            "blob block: {BLOCK_BYTES} B -> payload {plaintext} -> sealed {} -> frame body {frame} ({:.1}x)",
            wire.len(),
            frame as f64 / BLOCK_BYTES as f64
        );
        assert!(
            frame + 64 * 1024 < FRAME_CAP,
            "{frame} B does not fit a {FRAME_CAP} B frame"
        );
    }
}
