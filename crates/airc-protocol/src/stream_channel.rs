//! The stream channel's frame and keys: bulk and live bytes between two peers, as bytes.
//!
//! Design: `docs/stream-plane-crypto.md`, "The stream channel". A channel carries lanes; a lane
//! carries blocks. This module is the part every carrier shares: the fixed binary header, the
//! keys a channel derives from the session a peer pair already holds, and sealing a block in
//! place. No serde, no per-frame signature: the proof a frame is the peer's is the key.
//!
//! One frame on a carrier is `HEADER_BYTES` of header, `length` bytes of ciphertext, then a
//! `TAG_BYTES` tag. The header is the AEAD's associated data, and the nonce is the header's
//! `(lane, sequence)`, so a frame cannot be moved to another lane or position and still open.
//! That pair must never repeat under one key, on any carrier. The rule: a lane's one sender
//! numbers its blocks 0, 1, 2 .. however many carriers stripe them; a block sent again goes as
//! the SAME sealed bytes (same sequence) or as a new sequence, never new bytes under an old
//! one; and a channel id is minted fresh for every open, each direction with its own key, so a
//! reopened lane or a restarted sender starts on keys that have sealed nothing.
//! There is no replay window. A lane decides what a repeat means: an `Ordered` lane already
//! holds the bytes at that offset, a `Latest` lane has moved past that sequence.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use hkdf::Hkdf;
use sha2::Sha256;
use uuid::Uuid;

use crate::session::{expand_key, SessionError, SessionRole, StreamSession};

/// The frame format this build writes and reads. A frame of another format is refused.
pub const FORMAT: u8 = 1;
pub const HEADER_BYTES: usize = 26;
pub const TAG_BYTES: usize = 16;
/// The longest block one frame carries. A carrier reads a header, checks it here
/// ([`BlockHeader::decode`] refuses a longer one) and only then takes room for the block, so a
/// peer cannot make it reserve what it will never send. The control plane's frame cap
/// (`lan_tcp::MAX_FRAME_BYTES`), kept as the one bound on any single frame.
pub const MAX_BLOCK_BYTES: u32 = 16 * 1024 * 1024;

/// What a lane guarantees, said in every header so a receiver needs no side table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneClass {
    /// Every byte, in order; `position` is the block's byte offset in the lane.
    Ordered,
    /// Newest wins; `position` is the block's deadline in microseconds on the sender's clock.
    Latest,
}

/// The fixed header of one block. Little-endian on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockHeader {
    pub class: LaneClass,
    /// The lane's last block.
    pub end: bool,
    /// The receiver's word back to the lane's sender ([`crate::stream_lane::Credit`]), on the
    /// channel's other direction and numbered by the receiver.
    pub credit: bool,
    pub lane: u32,
    /// This block's number in its lane and direction, from 0, never repeated.
    pub sequence: u64,
    pub position: u64,
    /// Bytes of block that follow the header (the tag follows those).
    pub length: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelError {
    /// Shorter than a header and a tag, or not the length its header says.
    Truncated {
        bytes: usize,
    },
    OtherFormat {
        format: u8,
    },
    /// Flag bits this format does not define.
    UnknownFlags {
        flags: u8,
    },
    /// The block is longer than a header can say.
    TooLong {
        bytes: usize,
    },
    /// Not sealed by this channel's peer, or altered since.
    NotAuthentic,
}

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { bytes } => write!(f, "a {bytes} B frame is not a whole block"),
            Self::OtherFormat { format } => {
                write!(f, "frame format {format}, this build speaks {FORMAT}")
            }
            Self::UnknownFlags { flags } => write!(f, "frame flags {flags:#04x} are not defined"),
            Self::TooLong { bytes } => write!(f, "a {bytes} B block exceeds one frame"),
            Self::NotAuthentic => write!(f, "frame did not authenticate"),
        }
    }
}

impl std::error::Error for ChannelError {}

const FLAG_LATEST: u8 = 1;
const FLAG_END: u8 = 2;
const FLAG_CREDIT: u8 = 4;

impl BlockHeader {
    pub fn encode(&self) -> [u8; HEADER_BYTES] {
        let mut out = [0u8; HEADER_BYTES];
        out[0] = FORMAT;
        out[1] = match self.class {
            LaneClass::Ordered => 0,
            LaneClass::Latest => FLAG_LATEST,
        } | if self.end { FLAG_END } else { 0 }
            | if self.credit { FLAG_CREDIT } else { 0 };
        out[2..6].copy_from_slice(&self.lane.to_le_bytes());
        out[6..14].copy_from_slice(&self.sequence.to_le_bytes());
        out[14..22].copy_from_slice(&self.position.to_le_bytes());
        out[22..26].copy_from_slice(&self.length.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8; HEADER_BYTES]) -> Result<Self, ChannelError> {
        let [format, flags, lane @ .., l0, l1, l2, l3] = *bytes;
        if format != FORMAT {
            return Err(ChannelError::OtherFormat { format });
        }
        if flags & !(FLAG_LATEST | FLAG_END | FLAG_CREDIT) != 0 {
            return Err(ChannelError::UnknownFlags { flags });
        }
        let length = u32::from_le_bytes([l0, l1, l2, l3]);
        if length > MAX_BLOCK_BYTES {
            return Err(ChannelError::TooLong {
                bytes: length as usize,
            });
        }
        let [a0, a1, a2, a3, s0, s1, s2, s3, s4, s5, s6, s7, p0, p1, p2, p3, p4, p5, p6, p7] = lane;
        Ok(Self {
            class: if flags & FLAG_LATEST == 0 {
                LaneClass::Ordered
            } else {
                LaneClass::Latest
            },
            end: flags & FLAG_END != 0,
            credit: flags & FLAG_CREDIT != 0,
            lane: u32::from_le_bytes([a0, a1, a2, a3]),
            sequence: u64::from_le_bytes([s0, s1, s2, s3, s4, s5, s6, s7]),
            position: u64::from_le_bytes([p0, p1, p2, p3, p4, p5, p6, p7]),
            length,
        })
    }

    /// Bytes of the whole frame this header begins: what a carrier reads next is this less the
    /// header.
    pub fn frame_bytes(&self) -> usize {
        HEADER_BYTES + self.length as usize + TAG_BYTES
    }

    fn nonce(&self) -> Nonce {
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.lane.to_le_bytes());
        nonce[4..].copy_from_slice(&self.sequence.to_le_bytes());
        nonce.into()
    }
}

/// What the caller says of a block it seals; the frame's length is the block's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub class: LaneClass,
    pub end: bool,
    pub credit: bool,
    pub lane: u32,
    pub sequence: u64,
    pub position: u64,
}

/// One channel's two directional keys. Shared by every carrier of the channel: sealing and
/// opening take `&self`, since the nonce comes from the header and never from a counter here.
pub struct ChannelKeys {
    seal: ChaCha20Poly1305,
    open: ChaCha20Poly1305,
}

impl ChannelKeys {
    /// The keys of channel `channel` under `session`. Both peers derive the same pair, mirrored
    /// by their session roles.
    pub fn derive(session: &StreamSession, channel: Uuid) -> Result<Self, SessionError> {
        let (exporter, role) = session.exporter();
        let hk = Hkdf::<Sha256>::new(Some(channel.as_bytes()), exporter);
        let i2r = expand_key(&hk, b"airc channel v1 i2r")?;
        let r2i = expand_key(&hk, b"airc channel v1 r2i")?;
        let (seal, open) = match role {
            SessionRole::Initiator => (i2r, r2i),
            SessionRole::Responder => (r2i, i2r),
        };
        Ok(Self {
            seal: ChaCha20Poly1305::new(Key::from_slice(&seal)),
            open: ChaCha20Poly1305::new(Key::from_slice(&open)),
        })
    }

    /// Append one whole frame for `bytes` to `frame`: header, ciphertext, tag. `frame` is the
    /// carrier's own buffer, reused block after block; the block is copied into it once and
    /// sealed there.
    pub fn seal_into(
        &self,
        block: Block,
        bytes: &[u8],
        frame: &mut Vec<u8>,
    ) -> Result<(), ChannelError> {
        let length = u32::try_from(bytes.len())
            .ok()
            .filter(|length| *length <= MAX_BLOCK_BYTES)
            .ok_or(ChannelError::TooLong { bytes: bytes.len() })?;
        let header = BlockHeader {
            class: block.class,
            end: block.end,
            credit: block.credit,
            lane: block.lane,
            sequence: block.sequence,
            position: block.position,
            length,
        };
        let encoded = header.encode();
        let start = frame.len() + HEADER_BYTES;
        frame.extend_from_slice(&encoded);
        frame.extend_from_slice(bytes);
        let tag = self
            .seal
            .encrypt_in_place_detached(&header.nonce(), &encoded, &mut frame[start..])
            .map_err(|_| ChannelError::NotAuthentic)?;
        frame.extend_from_slice(&tag);
        Ok(())
    }

    /// Open one whole frame where it lies and return its header and the block's bytes. A frame
    /// that fails leaves nothing readable: the caller drops it.
    pub fn open<'frame>(
        &self,
        frame: &'frame mut [u8],
    ) -> Result<(BlockHeader, &'frame [u8]), ChannelError> {
        let bytes = frame.len();
        let (encoded, rest) = frame
            .split_first_chunk_mut::<HEADER_BYTES>()
            .ok_or(ChannelError::Truncated { bytes })?;
        let header = BlockHeader::decode(encoded)?;
        let (block, tag) = rest
            .split_last_chunk_mut::<TAG_BYTES>()
            .ok_or(ChannelError::Truncated { bytes })?;
        if block.len() != header.length as usize {
            return Err(ChannelError::Truncated { bytes });
        }
        self.open
            .decrypt_in_place_detached(&header.nonce(), &*encoded, block, Tag::from_slice(tag))
            .map_err(|_| ChannelError::NotAuthentic)?;
        Ok((header, block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(channel: Uuid) -> (ChannelKeys, ChannelKeys) {
        let (shared, transcript) = ([7u8; 32], b"two peers, one handshake");
        let a = StreamSession::derive(&shared, transcript, SessionRole::Initiator).unwrap();
        let b = StreamSession::derive(&shared, transcript, SessionRole::Responder).unwrap();
        (
            ChannelKeys::derive(&a, channel).unwrap(),
            ChannelKeys::derive(&b, channel).unwrap(),
        )
    }

    fn block(lane: u32, sequence: u64) -> Block {
        Block {
            class: LaneClass::Ordered,
            end: false,
            credit: false,
            lane,
            sequence,
            position: sequence * 4,
        }
    }

    // what this catches: a frame that costs more than its bytes (the 12.6x of card 6daa53cb), a
    // header that does not survive the wire, and the two directions sharing a key.
    #[test]
    fn a_block_costs_its_bytes_plus_42_and_opens_only_at_the_other_end() {
        let (alice, bob) = pair(Uuid::from_u128(1));
        let bytes: Vec<u8> = (0..1_048_576u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut frame = Vec::new();
        let said = Block {
            class: LaneClass::Latest,
            end: true,
            credit: false,
            lane: 3,
            sequence: 9,
            position: 1_700_000,
        };
        alice.seal_into(said, &bytes, &mut frame).unwrap();
        assert_eq!(frame.len(), bytes.len() + HEADER_BYTES + TAG_BYTES);
        assert_ne!(&frame[HEADER_BYTES..HEADER_BYTES + 64], &bytes[..64]);

        let mut own = frame.clone();
        assert_eq!(alice.open(&mut own), Err(ChannelError::NotAuthentic));

        let (header, opened) = bob.open(&mut frame).unwrap();
        assert_eq!(opened, &bytes[..]);
        assert_eq!(
            (
                header.class,
                header.end,
                header.lane,
                header.sequence,
                header.position
            ),
            (LaneClass::Latest, true, 3, 9, 1_700_000)
        );
        assert_eq!(header.length as usize, bytes.len());
    }

    // what this catches: a frame replayed onto another lane, position or channel, a flipped
    // byte, and a frame cut short, each of which must fail closed with its own reason.
    #[test]
    fn a_frame_moved_altered_or_cut_does_not_open() {
        let (alice, bob) = pair(Uuid::from_u128(1));
        let mut frame = Vec::new();
        alice
            .seal_into(block(1, 5), b"sixteen byte blk", &mut frame)
            .unwrap();

        for at in [2usize, 6, 14, HEADER_BYTES + 3, frame.len() - 1] {
            let mut altered = frame.clone();
            altered[at] ^= 1;
            assert_eq!(
                bob.open(&mut altered),
                Err(ChannelError::NotAuthentic),
                "byte {at}"
            );
        }
        let (_, elsewhere) = pair(Uuid::from_u128(2));
        assert_eq!(
            elsewhere.open(&mut frame.clone()),
            Err(ChannelError::NotAuthentic)
        );

        let mut other_format = frame.clone();
        other_format[0] = FORMAT + 1;
        assert_eq!(
            bob.open(&mut other_format),
            Err(ChannelError::OtherFormat { format: FORMAT + 1 })
        );
        let mut flagged = frame.clone();
        flagged[1] |= 0x80;
        assert_eq!(
            bob.open(&mut flagged),
            Err(ChannelError::UnknownFlags { flags: 0x80 })
        );
        let cut = frame.len() - 4;
        assert_eq!(
            bob.open(&mut frame[..cut]),
            Err(ChannelError::Truncated { bytes: cut })
        );
        assert_eq!(
            bob.open(&mut frame[..20]),
            Err(ChannelError::Truncated { bytes: 20 })
        );
        assert!(bob.open(&mut frame).is_ok());
    }

    // what this catches: two lanes both at sequence 0 sharing a nonce (they must not: the lane
    // is in it), and a header promising more than one frame may hold making a carrier reserve it.
    #[test]
    fn two_lanes_at_sequence_zero_are_distinct_and_an_oversized_header_is_refused() {
        let (alice, bob) = pair(Uuid::from_u128(1));
        let (mut first, mut second) = (Vec::new(), Vec::new());
        alice
            .seal_into(block(0, 0), b"same sixteen byt", &mut first)
            .unwrap();
        alice
            .seal_into(block(1, 0), b"same sixteen byt", &mut second)
            .unwrap();
        assert_ne!(first[HEADER_BYTES..], second[HEADER_BYTES..]);
        assert_eq!(bob.open(&mut first).unwrap().0.lane, 0);
        assert_eq!(bob.open(&mut second).unwrap().0.lane, 1);

        let mut header = BlockHeader {
            class: LaneClass::Ordered,
            end: false,
            credit: false,
            lane: 0,
            sequence: 0,
            position: 0,
            length: MAX_BLOCK_BYTES,
        };
        assert_eq!(
            header.frame_bytes(),
            HEADER_BYTES + MAX_BLOCK_BYTES as usize + TAG_BYTES
        );
        assert!(BlockHeader::decode(&header.encode()).is_ok());
        header.length += 1;
        assert_eq!(
            BlockHeader::decode(&header.encode()),
            Err(ChannelError::TooLong {
                bytes: MAX_BLOCK_BYTES as usize + 1
            })
        );
    }

    // what this catches: frames sealed from several carriers at once landing in any order; the
    // keys hold no counter, so order is the lane's business and never the crypto's.
    #[test]
    fn frames_open_in_any_order_from_one_reused_buffer() {
        let (alice, bob) = pair(Uuid::from_u128(1));
        let mut buffer = Vec::new();
        let mut ends = Vec::new();
        for sequence in 0..200u64 {
            let bytes = sequence.to_le_bytes();
            alice
                .seal_into(block(0, sequence), &bytes, &mut buffer)
                .unwrap();
            ends.push(buffer.len());
        }
        for sequence in (0..200usize).rev() {
            let start = if sequence == 0 { 0 } else { ends[sequence - 1] };
            let (header, bytes) = bob.open(&mut buffer[start..ends[sequence]]).unwrap();
            assert_eq!(header.sequence, sequence as u64);
            assert_eq!(bytes, (sequence as u64).to_le_bytes());
        }
    }
}
