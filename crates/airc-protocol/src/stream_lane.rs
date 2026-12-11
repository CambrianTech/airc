//! An `Ordered` lane: every byte, in order, from a sender's ring to a receiver's watermark.
//!
//! Design: `docs/stream-plane-crypto.md`, "The stream channel". Both ends are state machines
//! with no I/O, no clock and no task: a carrier feeds them frames and events and writes what
//! they hand it, so the same lane runs over one TCP connection, several striped, or a relay.
//!
//! The sender owns one fixed ring of bytes. A producer writes into it and goes on; a full ring
//! is its backpressure. Bytes stay in the ring until the receiver's credit says they are
//! delivered, so anything unconfirmed can be sent again (as new blocks with new sequences) when
//! a carrier says it died. The receiver delivers to its consumer only at its watermark, the
//! count of contiguous bytes delivered: a block past a gap is held, never written, so what the
//! consumer has stored is always a true prefix and its length is the place to resume from.

use std::collections::BTreeMap;

use crate::stream_channel::{Block, BlockHeader, ChannelError, ChannelKeys, LaneClass};

/// The receiver's word to the sender: latest wins. Travels as a `credit` block of
/// [`Credit::BYTES`] on the channel's other direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Credit {
    /// Contiguous bytes delivered to the consumer.
    pub watermark: u64,
    /// The offset the receiver has room up to: the sender sends nothing at or past it.
    pub limit: u64,
}

impl Credit {
    pub const BYTES: usize = 16;

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let mut out = [0u8; Self::BYTES];
        out[..8].copy_from_slice(&self.watermark.to_le_bytes());
        out[8..].copy_from_slice(&self.limit.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (watermark, limit) = bytes.split_first_chunk::<8>()?;
        let limit: [u8; 8] = limit.try_into().ok()?;
        Some(Self {
            watermark: u64::from_le_bytes(*watermark),
            limit: u64::from_le_bytes(limit),
        })
    }
}

/// The sending end of one `Ordered` lane.
pub struct OrderedSender {
    lane: u32,
    ring: Box<[u8]>,
    block_bytes: usize,
    /// Offsets in the lane's byte stream: `confirmed <= sent <= written`, and
    /// `written - confirmed` never exceeds the ring.
    confirmed: u64,
    sent: u64,
    written: u64,
    limit: u64,
    sequence: u64,
    newest_credit: Option<u64>,
    finished: bool,
    end_sent: bool,
}

impl OrderedSender {
    /// A lane whose first byte is at `start` (the receiver's resume point; 0 for a new stream),
    /// holding at most `ring_bytes` unconfirmed and cutting blocks of at most `block_bytes`.
    /// The receiver's first credit opens the window: nothing is sent before it.
    pub fn new(lane: u32, start: u64, ring_bytes: usize, block_bytes: usize) -> Self {
        Self {
            lane,
            ring: vec![0u8; ring_bytes].into_boxed_slice(),
            block_bytes,
            confirmed: start,
            sent: start,
            written: start,
            limit: start,
            sequence: 0,
            newest_credit: None,
            finished: false,
            end_sent: false,
        }
    }

    pub fn lane(&self) -> u32 {
        self.lane
    }

    /// Room the producer may write now.
    pub fn room(&self) -> usize {
        self.ring.len() - (self.written - self.confirmed) as usize
    }

    /// Copy as much of `bytes` as the ring has room for and say how much that was.
    pub fn write(&mut self, bytes: &[u8]) -> usize {
        let take = bytes.len().min(self.room());
        let at = (self.written % self.ring.len() as u64) as usize;
        let first = take.min(self.ring.len() - at);
        self.ring[at..at + first].copy_from_slice(&bytes[..first]);
        self.ring[..take - first].copy_from_slice(&bytes[first..take]);
        self.written += take as u64;
        take
    }

    /// The producer has written its last byte.
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// Seal the next block the window allows onto `frame`, or say there is none to send now.
    pub fn next_frame(
        &mut self,
        keys: &ChannelKeys,
        frame: &mut Vec<u8>,
    ) -> Result<bool, ChannelError> {
        let until = self.written.min(self.limit);
        let at = (self.sent % self.ring.len() as u64) as usize;
        let take = (until.saturating_sub(self.sent))
            .min(self.block_bytes as u64)
            .min((self.ring.len() - at) as u64) as usize;
        let end = self.finished && self.sent + take as u64 == self.written;
        let end_owed = end && !self.end_sent;
        if take == 0 && !end_owed {
            return Ok(false);
        }
        let block = Block {
            class: LaneClass::Ordered,
            end,
            credit: false,
            lane: self.lane,
            sequence: self.sequence,
            position: self.sent,
        };
        keys.seal_into(block, &self.ring[at..at + take], frame)?;
        self.sequence += 1;
        self.sent += take as u64;
        self.end_sent |= end;
        Ok(true)
    }

    /// The receiver's credit block `header` carrying `credit`. An older one than the newest
    /// seen changes nothing.
    pub fn on_credit(&mut self, header: &BlockHeader, credit: Credit) {
        if self
            .newest_credit
            .is_some_and(|newest| header.sequence <= newest)
        {
            return;
        }
        self.newest_credit = Some(header.sequence);
        // a peer cannot confirm what was never sent, nor take back what it confirmed
        self.confirmed = credit.watermark.clamp(self.confirmed, self.sent);
        self.limit = self.limit.max(credit.limit);
    }

    /// A carrier died with blocks on it: everything unconfirmed goes again, on whatever
    /// carries the lane now.
    pub fn on_carrier_lost(&mut self) {
        self.sent = self.confirmed;
        self.end_sent = false;
    }

    /// Every byte written is confirmed delivered and the end was said.
    pub fn done(&self) -> bool {
        self.finished && self.end_sent && self.confirmed == self.written
    }

    pub fn confirmed(&self) -> u64 {
        self.confirmed
    }
}

/// What the receiver did with one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// Delivered `bytes` to the consumer (this block's new part and any held blocks it joined).
    Delivered { bytes: u64 },
    /// Past a gap: held until the gap fills.
    Held,
    /// Nothing new in it.
    AlreadyHeld,
    /// At or past the window the sender was given: dropped.
    PastWindow,
}

/// The receiving end of one `Ordered` lane.
pub struct OrderedReceiver {
    lane: u32,
    watermark: u64,
    window: u64,
    held: BTreeMap<u64, Vec<u8>>,
    end_at: Option<u64>,
    sequence: u64,
}

impl OrderedReceiver {
    /// A lane whose consumer already stores `watermark` contiguous bytes (0 for a new stream),
    /// holding at most `window` bytes past it.
    pub fn new(lane: u32, watermark: u64, window: u64) -> Self {
        Self {
            lane,
            watermark,
            window,
            held: BTreeMap::new(),
            end_at: None,
            sequence: 0,
        }
    }

    /// Take one opened data block. `deliver` receives bytes strictly in order, each exactly
    /// once; when it fails the watermark has not moved past what it accepted.
    pub fn take<E>(
        &mut self,
        header: &BlockHeader,
        bytes: &[u8],
        mut deliver: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<Taken, E> {
        let end = header.position + bytes.len() as u64;
        if header.end {
            self.end_at = Some(end);
        }
        if end <= self.watermark && !bytes.is_empty() {
            return Ok(Taken::AlreadyHeld);
        }
        if header.position > self.watermark {
            if end > self.watermark + self.window {
                return Ok(Taken::PastWindow);
            }
            return Ok(match self.held.entry(header.position) {
                std::collections::btree_map::Entry::Occupied(held)
                    if held.get().len() >= bytes.len() =>
                {
                    Taken::AlreadyHeld
                }
                std::collections::btree_map::Entry::Occupied(mut held) => {
                    held.insert(bytes.to_vec());
                    Taken::Held
                }
                std::collections::btree_map::Entry::Vacant(room) => {
                    room.insert(bytes.to_vec());
                    Taken::Held
                }
            });
        }
        let before = self.watermark;
        self.deliver_from(header.position, bytes, &mut deliver)?;
        while let Some(first) = self.held.first_entry() {
            if *first.key() > self.watermark {
                break;
            }
            let (position, block) = first.remove_entry();
            self.deliver_from(position, &block, &mut deliver)?;
        }
        Ok(Taken::Delivered {
            bytes: self.watermark - before,
        })
    }

    fn deliver_from<E>(
        &mut self,
        position: u64,
        bytes: &[u8],
        deliver: &mut impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        // a block sent again may be cut elsewhere and overlap what is delivered
        let skip = (self.watermark - position).min(bytes.len() as u64) as usize;
        let fresh = &bytes[skip..];
        if !fresh.is_empty() {
            deliver(fresh)?;
            self.watermark += fresh.len() as u64;
        }
        Ok(())
    }

    /// Seal this lane's current credit onto `frame`, for the channel's other direction.
    pub fn credit_frame(
        &mut self,
        keys: &ChannelKeys,
        frame: &mut Vec<u8>,
    ) -> Result<Credit, ChannelError> {
        let credit = Credit {
            watermark: self.watermark,
            limit: self.watermark + self.window,
        };
        let block = Block {
            class: LaneClass::Ordered,
            end: false,
            credit: true,
            lane: self.lane,
            sequence: self.sequence,
            position: self.watermark,
        };
        keys.seal_into(block, &credit.encode(), frame)?;
        self.sequence += 1;
        Ok(credit)
    }

    pub fn lane(&self) -> u32 {
        self.lane
    }

    pub fn watermark(&self) -> u64 {
        self.watermark
    }

    /// The sender said where the stream ends and every byte up to there is delivered.
    pub fn complete(&self) -> bool {
        self.end_at == Some(self.watermark)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionRole, StreamSession};
    use crate::stream_channel::{ChannelCipher, HEADER_BYTES};
    use uuid::Uuid;

    fn keys(channel: u128) -> (ChannelKeys, ChannelKeys) {
        let (shared, transcript) = ([9u8; 32], b"lane tests");
        let a = StreamSession::derive(&shared, transcript, SessionRole::Initiator).unwrap();
        let b = StreamSession::derive(&shared, transcript, SessionRole::Responder).unwrap();
        (
            ChannelKeys::derive(&a, Uuid::from_u128(channel), ChannelCipher::Aes256Gcm).unwrap(),
            ChannelKeys::derive(&b, Uuid::from_u128(channel), ChannelCipher::Aes256Gcm).unwrap(),
        )
    }

    fn source(n: usize) -> Vec<u8> {
        (0..n as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect()
    }

    /// Send the receiver's credit to the sender.
    fn credit(
        receiver: &mut OrderedReceiver,
        sender: &mut OrderedSender,
        send: &ChannelKeys,
        recv: &ChannelKeys,
    ) {
        let mut frame = Vec::new();
        receiver.credit_frame(recv, &mut frame).unwrap();
        let (header, bytes) = send.open(&mut frame).unwrap();
        assert!(header.credit);
        sender.on_credit(&header, Credit::decode(bytes).unwrap());
    }

    /// Every frame the sender will cut now, each its own buffer.
    fn frames(sender: &mut OrderedSender, keys: &ChannelKeys) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let mut frame = Vec::new();
            if !sender.next_frame(keys, &mut frame).unwrap() {
                return out;
            }
            out.push(frame);
        }
    }

    fn take(
        receiver: &mut OrderedReceiver,
        keys: &ChannelKeys,
        frame: &mut [u8],
        into: &mut Vec<u8>,
    ) -> Taken {
        let (header, bytes) = keys.open(frame).unwrap();
        receiver
            .take(&header, bytes, |fresh| -> Result<(), ()> {
                into.extend_from_slice(fresh);
                Ok(())
            })
            .unwrap()
    }

    // what this catches: a producer that outruns a slow consumer. The ring and the window are
    // the only memory the lane takes; the producer is held at the ring, the sender at the limit.
    #[test]
    fn a_slow_consumer_holds_the_producer_at_the_ring_and_every_byte_arrives_in_order() {
        let (alice, bob) = keys(1);
        let bytes = source(100_000);
        let mut sender = OrderedSender::new(0, 0, 8_192, 1_000);
        let mut receiver = OrderedReceiver::new(0, 0, 4_096);
        let mut arrived = Vec::new();

        assert_eq!(sender.write(&bytes), 8_192);
        assert_eq!(sender.room(), 0);
        assert!(
            frames(&mut sender, &alice).is_empty(),
            "nothing is sent before the first credit"
        );

        let mut written = 8_192;
        let mut most_in_flight = 0;
        while !receiver.complete() {
            credit(&mut receiver, &mut sender, &alice, &bob);
            written += sender.write(&bytes[written..]);
            if written == bytes.len() {
                sender.finish();
            }
            let cut = frames(&mut sender, &alice);
            most_in_flight = most_in_flight.max(cut.iter().map(|f| f.len()).sum::<usize>());
            for mut frame in cut {
                assert!(matches!(
                    take(&mut receiver, &bob, &mut frame, &mut arrived),
                    Taken::Delivered { .. }
                ));
            }
            assert!(sender.room() <= 8_192);
        }
        credit(&mut receiver, &mut sender, &alice, &bob);
        assert_eq!(arrived, bytes);
        assert!(sender.done());
        assert!(
            most_in_flight <= 4_096 + 5 * (HEADER_BYTES + 16),
            "window exceeded: {most_in_flight}"
        );
    }

    // what this catches: blocks striped over several carriers landing in any order (here fully
    // reversed, far past any replay window) and twice; the consumer still sees a true prefix.
    #[test]
    fn striped_blocks_arriving_reversed_and_twice_deliver_once_in_order() {
        let (alice, bob) = keys(1);
        let bytes = source(64_000);
        let mut sender = OrderedSender::new(4, 0, 65_536, 500);
        let mut receiver = OrderedReceiver::new(4, 0, 65_536);
        let mut arrived = Vec::new();
        credit(&mut receiver, &mut sender, &alice, &bob);
        assert_eq!(sender.write(&bytes), bytes.len());
        sender.finish();
        let mut cut = frames(&mut sender, &alice);
        assert_eq!(cut.len(), 128);

        for frame in cut.iter_mut().rev() {
            let mut again = frame.clone();
            let first = take(&mut receiver, &bob, frame, &mut arrived);
            if receiver.watermark() == 0 {
                assert_eq!(first, Taken::Held);
                assert!(arrived.is_empty(), "nothing is delivered past a gap");
            }
            assert_eq!(
                take(&mut receiver, &bob, &mut again, &mut arrived),
                Taken::AlreadyHeld
            );
        }
        assert_eq!(arrived, bytes);
        assert!(receiver.complete());
    }

    // what this catches (Astra's review, 2026-12-10): the first block is lost, later ones
    // arrive, the receiver crashes. If a block past the gap had been written, the stored length
    // would name a resume point past bytes that never arrived. The watermark is what resumes.
    #[test]
    fn a_lost_first_block_then_a_crash_resumes_at_the_watermark_not_past_the_gap() {
        let (alice, bob) = keys(1);
        let bytes = source(10_000);
        let mut sender = OrderedSender::new(0, 0, 16_384, 1_000);
        let mut receiver = OrderedReceiver::new(0, 0, 16_384);
        let mut stored = Vec::new();
        credit(&mut receiver, &mut sender, &alice, &bob);
        sender.write(&bytes);
        sender.finish();
        let mut cut = frames(&mut sender, &alice);
        for frame in cut.iter_mut().skip(1) {
            assert_eq!(take(&mut receiver, &bob, frame, &mut stored), Taken::Held);
        }
        assert!(stored.is_empty());
        assert_eq!(receiver.watermark(), 0);

        // the carrier that lost it tells the sender: the unconfirmed bytes go again
        sender.on_carrier_lost();
        let mut again = frames(&mut sender, &alice);
        assert_eq!(
            take(&mut receiver, &bob, &mut again[0], &mut stored),
            Taken::Delivered { bytes: 10_000 }
        );
        assert_eq!(stored, bytes);

        // crash instead, with 3,000 bytes stored: a new channel resumes at exactly that byte
        let (alice, bob) = keys(2);
        let mut stored = bytes[..3_000].to_vec();
        let mut receiver = OrderedReceiver::new(0, stored.len() as u64, 16_384);
        let mut sender = OrderedSender::new(0, receiver.watermark(), 16_384, 1_000);
        credit(&mut receiver, &mut sender, &alice, &bob);
        sender.write(&bytes[3_000..]);
        sender.finish();
        for mut frame in frames(&mut sender, &alice) {
            take(&mut receiver, &bob, &mut frame, &mut stored);
        }
        assert_eq!(stored, bytes);
        assert!(receiver.complete());
    }

    // what this catches (Astra's review, 2026-12-10): the reconnect boundary. Every block arrived,
    // the last one included, but the carrier died before the credit that says so. On the next
    // carrier the sender repeats what it holds unconfirmed, the last block and its end among it:
    // the receiver must deliver none of it twice, stay complete, and its credit must finish the
    // sender. The lane's resume state is its own and outlives both carrier sessions.
    #[test]
    fn a_duplicate_last_block_after_a_reconnect_is_delivered_once_and_the_lane_finishes() {
        let (alice, bob) = keys(1);
        let bytes = source(5_000);
        let mut sender = OrderedSender::new(0, 0, 8_192, 1_000);
        let mut receiver = OrderedReceiver::new(0, 0, 8_192);
        let mut stored = Vec::new();
        credit(&mut receiver, &mut sender, &alice, &bob);
        sender.write(&bytes);
        sender.finish();
        for mut frame in frames(&mut sender, &alice) {
            take(&mut receiver, &bob, &mut frame, &mut stored);
        }
        assert!(receiver.complete());
        assert!(
            !sender.done(),
            "no credit reached the sender: it holds every byte unconfirmed"
        );

        sender.on_carrier_lost();
        let again = frames(&mut sender, &alice);
        assert_eq!(again.len(), 5);
        for mut frame in again {
            assert_eq!(
                take(&mut receiver, &bob, &mut frame, &mut stored),
                Taken::AlreadyHeld
            );
        }
        assert_eq!(stored, bytes, "nothing delivered twice");
        assert!(receiver.complete());
        credit(&mut receiver, &mut sender, &alice, &bob);
        assert!(sender.done());
    }

    // what this catches: a consumer that fails mid-delivery (a full disk) moving the watermark
    // past bytes it never stored, a stale credit rewinding the sender, and an empty stream
    // that never says it ended.
    #[test]
    fn a_failed_delivery_holds_the_watermark_a_stale_credit_is_ignored_and_an_empty_lane_ends() {
        let (alice, bob) = keys(1);
        let mut sender = OrderedSender::new(0, 0, 4_096, 1_000);
        let mut receiver = OrderedReceiver::new(0, 0, 4_096);
        credit(&mut receiver, &mut sender, &alice, &bob);
        sender.write(&source(2_000));
        let mut cut = frames(&mut sender, &alice);
        let (header, bytes) = bob.open(&mut cut[0]).unwrap();
        assert_eq!(
            receiver.take(&header, bytes, |_| Err("disk full")),
            Err("disk full")
        );
        assert_eq!(receiver.watermark(), 0);
        assert_eq!(
            receiver.take(&header, bytes, |_| Ok::<(), ()>(())),
            Ok(Taken::Delivered { bytes: 1_000 })
        );

        let stale = BlockHeader {
            sequence: 0,
            ..header
        };
        sender.on_credit(
            &BlockHeader {
                sequence: 5,
                ..header
            },
            Credit {
                watermark: 1_000,
                limit: 9_000,
            },
        );
        sender.on_credit(
            &stale,
            Credit {
                watermark: 0,
                limit: 0,
            },
        );
        sender.on_credit(
            &BlockHeader {
                sequence: 6,
                ..header
            },
            Credit {
                watermark: 50_000,
                limit: 9_000,
            },
        );
        assert_eq!(
            sender.confirmed(),
            2_000,
            "a credit confirms no more than was sent"
        );

        let mut empty = OrderedSender::new(1, 0, 64, 64);
        let mut other = OrderedReceiver::new(1, 0, 64);
        empty.finish();
        let mut cut = frames(&mut empty, &alice);
        assert_eq!(cut.len(), 1);
        let mut none = Vec::new();
        assert_eq!(
            take(&mut other, &bob, &mut cut[0], &mut none),
            Taken::Delivered { bytes: 0 }
        );
        assert!(other.complete() && none.is_empty());
    }
}
