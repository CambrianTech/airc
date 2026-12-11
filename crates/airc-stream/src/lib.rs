//! Carriers for the stream channel: one `Ordered` lane over any byte stream.
//!
//! Design: `docs/stream-plane-crypto.md`, "The stream channel". The lane's two ends
//! (`airc_protocol::stream_lane`) hold all the state and do no I/O; this crate is the pump that
//! moves their frames over something that reads and writes bytes: a TCP connection of the
//! channel's own, a relay stream, an in-memory pipe in a test. Blocks go one way and the
//! receiver's credit comes back the other way on the same stream.
//!
//! Nothing here waits on a timer or polls. The sender sleeps only on the receiver's credit, a
//! state it watches (latest wins); a carrier that ends is an error its owner hears at once and
//! answers by giving the lane another carrier.

use std::io;
use std::ops::Range;

use airc_protocol::stream_channel::{BlockHeader, ChannelError, ChannelKeys, HEADER_BYTES};
use airc_protocol::stream_lane::{Credit, OrderedReceiver, OrderedSender};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

#[derive(Debug, thiserror::Error)]
pub enum CarrierError {
    /// The byte stream under the lane failed or ended before the lane did.
    #[error("the carrier ended: {0}")]
    Carrier(#[source] io::Error),
    #[error("a frame was refused: {0}")]
    Frame(#[from] ChannelError),
    /// A frame that opened but does not belong on this lane in this direction.
    #[error("lane {lane} frame (credit: {credit}) on the wrong lane or direction")]
    Misplaced { lane: u32, credit: bool },
    #[error("the lane's source failed: {0}")]
    Source(#[source] io::Error),
    #[error("the lane's consumer failed: {0}")]
    Consumer(#[source] io::Error),
}

fn ended() -> CarrierError {
    CarrierError::Carrier(io::ErrorKind::UnexpectedEof.into())
}

/// Read one whole frame into `frame` (replacing what it held). `false` is a stream that ended
/// cleanly between frames. A header is checked, and its length bounded, before room is taken.
async fn read_frame(
    wire: &mut (impl AsyncRead + Unpin),
    frame: &mut Vec<u8>,
) -> Result<bool, CarrierError> {
    let mut header = [0u8; HEADER_BYTES];
    let first = wire
        .read(&mut header)
        .await
        .map_err(CarrierError::Carrier)?;
    if first == 0 {
        return Ok(false);
    }
    wire.read_exact(&mut header[first..])
        .await
        .map_err(CarrierError::Carrier)?;
    let whole = BlockHeader::decode(&header)?.frame_bytes();
    frame.clear();
    frame.extend_from_slice(&header);
    frame.resize(whole, 0);
    wire.read_exact(&mut frame[HEADER_BYTES..])
        .await
        .map_err(CarrierError::Carrier)?;
    Ok(true)
}

/// Send `source` to its end down `lane` over one carrier: blocks out on `wire`, the
/// receiver's credit back on `credits`. Returns when the receiver has confirmed every byte.
/// On an error the lane keeps what is unconfirmed: call `on_carrier_lost` and run it again
/// on another carrier.
pub async fn send_ordered(
    keys: &ChannelKeys,
    lane: &mut OrderedSender,
    mut source: impl AsyncRead + Unpin,
    mut wire: impl AsyncWrite + Unpin,
    mut credits: impl AsyncRead + Unpin,
) -> Result<(), CarrierError> {
    let (said, mut heard) = watch::channel(None::<(BlockHeader, Credit)>);
    let id = lane.lane();
    let listen = async move {
        let mut frame = Vec::new();
        while read_frame(&mut credits, &mut frame).await? {
            let (header, bytes) = keys.open(&mut frame)?;
            let credit = Credit::decode(bytes).filter(|_| header.credit && header.lane == id);
            let credit = credit.ok_or(CarrierError::Misplaced {
                lane: header.lane,
                credit: header.credit,
            })?;
            // the pump below holds the receiver for as long as it runs
            let _ = said.send(Some((header, credit)));
        }
        // The stream ended. The pump decides what that means: a last credit may still be
        // unread, and with it the lane is done. Closing the watch tells it nothing more comes.
        drop(said);
        std::future::pending::<Result<(), CarrierError>>().await
    };
    let pump = async {
        let mut out = Vec::new();
        let mut chunk = Vec::new();
        let mut source_open = true;
        loop {
            if let Some((header, credit)) = *heard.borrow_and_update() {
                lane.on_credit(&header, credit);
            }
            let mut moved = false;
            if source_open && lane.room() > 0 {
                chunk.resize(lane.room(), 0);
                let read = source
                    .read(&mut chunk)
                    .await
                    .map_err(CarrierError::Source)?;
                if read == 0 {
                    source_open = false;
                    lane.finish();
                } else {
                    lane.write(&chunk[..read]);
                }
                moved = true;
            }
            out.clear();
            while lane.next_frame(keys, &mut out)? {}
            if !out.is_empty() {
                wire.write_all(&out).await.map_err(CarrierError::Carrier)?;
                wire.flush().await.map_err(CarrierError::Carrier)?;
                moved = true;
            }
            if lane.done() {
                return Ok(());
            }
            if !moved {
                heard.changed().await.map_err(|_| ended())?;
            }
        }
    };
    tokio::select! {
        biased;
        done = pump => done,
        lost = listen => lost,
    }
}

/// Receive `lane` to its end over one carrier: blocks in on `wire`, credit back on `credits`.
/// `deliver` gets every byte once, in order. Returns the lane's length. On an error the lane
/// keeps its watermark: run it again on another carrier.
pub async fn receive_ordered(
    keys: &ChannelKeys,
    lane: &mut OrderedReceiver,
    mut wire: impl AsyncRead + Unpin,
    mut credits: impl AsyncWrite + Unpin,
    mut deliver: impl AsyncFnMut(&mut Vec<u8>, Range<usize>) -> io::Result<()>,
) -> Result<u64, CarrierError> {
    // A block is read from the carrier into `frame`, opened in place, and handed to the consumer
    // as a range of that same buffer: no copy between the socket and the consumer. The consumer
    // is awaited and may take the buffer (a file write on another thread) so long as it leaves
    // one behind; the credit for these bytes is said only after it returns. `held` is only for
    // blocks that waited out of order behind this one (several carriers), which were copied
    // when they were held.
    let mut frame = Vec::new();
    let mut held = Vec::new();
    let mut credit = Vec::new();
    let mut said = None;
    loop {
        // the first credit opens the sender's window; after that, one whenever it moved
        if said != Some(lane.watermark()) {
            credit.clear();
            lane.credit_frame(keys, &mut credit)?;
            credits
                .write_all(&credit)
                .await
                .map_err(CarrierError::Carrier)?;
            credits.flush().await.map_err(CarrierError::Carrier)?;
            said = Some(lane.watermark());
        }
        if lane.complete() {
            return Ok(lane.watermark());
        }
        if !read_frame(&mut wire, &mut frame).await? {
            return Err(ended());
        }
        let base = frame.as_ptr() as usize;
        let (header, bytes) = keys.open(&mut frame)?;
        if header.credit || header.lane != lane.lane() {
            return Err(CarrierError::Misplaced {
                lane: header.lane,
                credit: header.credit,
            });
        }
        held.clear();
        let within = bytes.as_ptr_range();
        let mut direct = None::<Range<usize>>;
        let taken: Result<_, std::convert::Infallible> = lane.take(&header, bytes, |next| {
            let at = next.as_ptr();
            if direct.is_none() && held.is_empty() && within.start <= at && at <= within.end {
                let start = at as usize - base;
                direct = Some(start..start + next.len());
            } else {
                held.extend_from_slice(next);
            }
            Ok(())
        });
        let Ok(_) = taken;
        if let Some(range) = direct.filter(|range| !range.is_empty()) {
            deliver(&mut frame, range)
                .await
                .map_err(CarrierError::Consumer)?;
        }
        if !held.is_empty() {
            let all = 0..held.len();
            deliver(&mut held, all)
                .await
                .map_err(CarrierError::Consumer)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_protocol::stream_channel::{Block, ChannelCipher, LaneClass};
    use airc_protocol::{SessionRole, StreamSession};
    use std::time::Instant;
    use tokio::net::{TcpListener, TcpStream};

    fn keys(channel: u128) -> (ChannelKeys, ChannelKeys) {
        keys_with(channel, ChannelCipher::Aes256Gcm)
    }

    fn keys_with(channel: u128, cipher: ChannelCipher) -> (ChannelKeys, ChannelKeys) {
        let (shared, transcript) = ([3u8; 32], b"carrier tests");
        let a = StreamSession::derive(&shared, transcript, SessionRole::Initiator).unwrap();
        let b = StreamSession::derive(&shared, transcript, SessionRole::Responder).unwrap();
        (
            ChannelKeys::derive(&a, uuid::Uuid::from_u128(channel), cipher).unwrap(),
            ChannelKeys::derive(&b, uuid::Uuid::from_u128(channel), cipher).unwrap(),
        )
    }

    fn source(n: usize) -> Vec<u8> {
        (0..n as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect()
    }

    // what this catches: the pump deadlocking when the ring is far smaller than the stream
    // (the sender must sleep on credit and wake on it), a carrier that dies mid-lane losing or
    // repeating bytes when the lane moves to another, and a frame for another lane accepted.
    #[tokio::test]
    async fn a_lane_crosses_a_small_ring_and_survives_its_carrier_dying() {
        let (alice, bob) = keys(1);
        let bytes = source(300_000);
        let mut sender = OrderedSender::new(2, 0, 8_192, 1_500);
        let mut receiver = OrderedReceiver::new(2, 0, 4_096);
        let mut arrived = Vec::new();
        let mut reading = &bytes[..];

        // the first carrier passes 100,000 bytes of frames and then ends
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, far_write) = tokio::io::split(far);
        let (sent, got) = tokio::join!(
            send_ordered(&alice, &mut sender, &mut reading, near_write, near_read),
            receive_ordered(
                &bob,
                &mut receiver,
                far_read.take(100_000),
                far_write,
                async |buffer: &mut Vec<u8>, range: Range<usize>| {
                    arrived.extend_from_slice(&buffer[range]);
                    Ok(())
                }
            ),
        );
        assert!(matches!(got, Err(CarrierError::Carrier(_))), "{got:?}");
        assert!(matches!(sent, Err(CarrierError::Carrier(_))), "{sent:?}");
        let held = receiver.watermark();
        assert!(held > 80_000 && held < 100_000, "{held}");
        assert_eq!(arrived, bytes[..held as usize]);

        // the lane, not the caller, knows what goes again: same lane objects, a new carrier
        sender.on_carrier_lost();
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, far_write) = tokio::io::split(far);
        let (sent, got) = tokio::join!(
            send_ordered(&alice, &mut sender, &mut reading, near_write, near_read),
            receive_ordered(
                &bob,
                &mut receiver,
                far_read,
                far_write,
                async |buffer: &mut Vec<u8>, range: Range<usize>| {
                    arrived.extend_from_slice(&buffer[range]);
                    Ok(())
                },
            ),
        );
        sent.unwrap();
        assert_eq!(got.unwrap(), bytes.len() as u64);
        assert_eq!(arrived, bytes);

        let mut other = OrderedReceiver::new(9, 0, 4_096);
        let mut one = OrderedSender::new(2, 0, 8_192, 1_500);
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, far_write) = tokio::io::split(far);
        let (sent, _) = tokio::join!(
            send_ordered(&alice, &mut one, &bytes[..10], near_write, near_read),
            receive_ordered(
                &bob,
                &mut other,
                far_read,
                far_write,
                async |_: &mut Vec<u8>, _: Range<usize>| Ok(())
            ),
        );
        assert!(
            matches!(
                sent,
                Err(CarrierError::Misplaced {
                    lane: 9,
                    credit: true
                })
            ),
            "{sent:?}"
        );
    }

    async fn loopback() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(near, listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    /// MiB per second for `total` bytes through the lane at `block` bytes a block.
    async fn lane_rate(total: u64, block: usize) -> f64 {
        let (alice, bob) = keys(block as u128);
        let (near, far) = loopback().await;
        let began = Instant::now();
        let send = tokio::spawn(async move {
            let mut sender = OrderedSender::new(0, 0, 4 * block, block);
            let (read, write) = near.into_split();
            let source = tokio::io::repeat(0x5a).take(total);
            send_ordered(&alice, &mut sender, source, write, read).await
        });
        let mut receiver = OrderedReceiver::new(0, 0, 4 * block as u64);
        let (read, write) = far.into_split();
        let mut arrived = 0u64;
        let got = receive_ordered(
            &bob,
            &mut receiver,
            read,
            write,
            async |_: &mut Vec<u8>, range: Range<usize>| {
                arrived += range.len() as u64;
                Ok(())
            },
        )
        .await;
        assert_eq!(got.unwrap(), total);
        send.await.unwrap().unwrap();
        assert_eq!(arrived, total);
        total as f64 / (1024.0 * 1024.0) / began.elapsed().as_secs_f64()
    }

    /// The bound: the same bytes copied over the same kind of connection with nothing done.
    async fn raw_rate(total: u64) -> f64 {
        let (mut near, mut far) = loopback().await;
        let began = Instant::now();
        let send = tokio::spawn(async move {
            tokio::io::copy(&mut tokio::io::repeat(0x5a).take(total), &mut near).await
        });
        let copied = tokio::io::copy(&mut far, &mut tokio::io::sink())
            .await
            .unwrap();
        send.await.unwrap().unwrap();
        assert_eq!(copied, total);
        total as f64 / (1024.0 * 1024.0) / began.elapsed().as_secs_f64()
    }

    // what this catches: the lane costing more than encryption does (a copy loop, a wait per
    // block, a frame that grows its bytes). The validator of slice C1: sealed, flow-controlled
    // bytes over loopback against a raw copy of the same bytes. Prints the rate at each block
    // size, which is the measurement a carrier's block size is chosen from. The 2x gate holds
    // in a release build; a debug build's cipher is unoptimized and only prints.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_lane_moves_bytes_within_twice_a_raw_copy() {
        let total: u64 = if cfg!(debug_assertions) {
            32 << 20
        } else {
            512 << 20
        };
        let raw = raw_rate(total).await;
        // each cipher alone, one core, no I/O: the ceiling either end of a lane has
        for cipher in [ChannelCipher::Aes256Gcm, ChannelCipher::ChaCha20Poly1305] {
            let (alice, bob) = keys_with(7, cipher);
            let block = vec![0x5au8; 1 << 20];
            let mut frame = Vec::with_capacity((1 << 20) + 64);
            let said = Block {
                class: LaneClass::Ordered,
                end: false,
                credit: false,
                lane: 0,
                sequence: 0,
                position: 0,
            };
            let began = Instant::now();
            for sequence in 0..(total >> 20) {
                frame.clear();
                alice
                    .seal_into(Block { sequence, ..said }, &block, &mut frame)
                    .unwrap();
            }
            let seal = (total >> 20) as f64 / began.elapsed().as_secs_f64();
            let began = Instant::now();
            let mut opened = frame.clone();
            for _ in 0..(total >> 20) {
                opened.copy_from_slice(&frame);
                bob.open(&mut opened).unwrap();
            }
            let open = (total >> 20) as f64 / began.elapsed().as_secs_f64();
            println!("stream lane: {cipher:?} alone, seal {seal:.0} MiB/s, open {open:.0} MiB/s (one core)");
        }
        let mut best = 0f64;
        for block in [64 << 10, 256 << 10, 1 << 20, 4 << 20] {
            let rate = lane_rate(total, block).await;
            best = best.max(rate);
            println!(
                "stream lane: {} KiB blocks, {rate:.0} MiB/s ({:.2}x of raw)",
                block >> 10,
                raw / rate
            );
        }
        println!(
            "stream lane: raw copy {raw:.0} MiB/s, best lane {best:.0} MiB/s, {} MiB, loopback, {} build",
            total >> 20,
            if cfg!(debug_assertions) { "debug" } else { "release" }
        );
        if !cfg!(debug_assertions) {
            assert!(
                best * 2.0 >= raw,
                "lane {best:.0} MiB/s is under half of raw {raw:.0} MiB/s"
            );
        }
    }
}
