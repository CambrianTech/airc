//! Parity of the work rows against the client's replay, on a copy of a real store (#1731).
//!
//! `cargo run --release -p airc-work-store --example rows_parity -- <copy.sqlite> <room-uuid>...`
//!
//! Never point it at a live store: opening migrates the file and the rebuild writes rows. For
//! each room it restarts the rows, rebuilds them a chunk at a time (timing each chunk, the
//! measurement `REBUILD_CHUNK` is set from), then compares the board the rows hold with the
//! client's replay of the same log: every work event decoded and applied with `apply_windowed`,
//! rejected submissions and reviews skipped, exactly as `airc_work_store::project_transcripts`.

use std::time::{Duration, Instant};

use airc_core::{Body, RoomId};
use airc_store::{DerivationError, Gated, SqliteDurableSink};
use airc_work::{
    decode_work_source, work_event_subscription, WorkBoardProjection, WorkReplayError, WorkSource,
};
use airc_work_store::{
    board_from_rows, read_board, set_room_cursor, BoardRead, RoomCursor, RowsState, WorkRows,
};

const PAGE: u64 = 4096;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: rows_parity <copy.sqlite> <room-uuid>... [--chunk N]")?;
    let mut rooms = Vec::new();
    let mut chunk = airc_work_store::REBUILD_CHUNK;
    while let Some(arg) = args.next() {
        if arg == "--chunk" {
            chunk = args.next().ok_or("--chunk needs a value")?.parse()?;
        } else {
            rooms.push(RoomId::from_uuid(uuid::Uuid::parse_str(&arg)?));
        }
    }
    let opened = Instant::now();
    let sink = SqliteDurableSink::open_path(std::path::Path::new(&path)).await?;
    println!("opened (migrations included) in {:.1?}", opened.elapsed());
    let mut mismatched = 0;
    for room in rooms {
        sink.gated(async |gated: &Gated<'_>| {
            set_room_cursor(gated.txn(), room, RoomCursor::RESTART)
                .await
                .map_err(|error| Box::new(error) as DerivationError)
        })
        .await?;
        let started = Instant::now();
        let mut chunks: Vec<Duration> = Vec::new();
        loop {
            let at = Instant::now();
            let state = WorkRows::rebuild_chunk(&sink, room, chunk).await?;
            chunks.push(at.elapsed());
            if state == RowsState::Live {
                break;
            }
        }
        let rebuild = started.elapsed();
        chunks.sort();
        let p50 = chunks[chunks.len() / 2];
        let max = chunks[chunks.len() - 1];
        let read_at = Instant::now();
        let BoardRead::Live(bytes) = read_board(&sink, room).await? else {
            return Err(format!("room {room} rebuilt but reads Rebuilding").into());
        };
        let rows = board_from_rows(&bytes)?;
        let read = read_at.elapsed();
        let replay_at = Instant::now();
        let (replayed, events) = replay(&sink, room).await?;
        let replay_time = replay_at.elapsed();
        let same =
            serde_json::to_value(rows.snapshot())? == serde_json::to_value(replayed.snapshot())?;
        if !same {
            mismatched += 1;
        }
        println!(
            "room {room}: {events} work events; rebuild {rebuild:.1?} in {} chunks of {chunk} (chunk p50 {p50:.1?}, max {max:.1?}); rows read {read:.1?} ({} bytes, {} cards); replay {replay_time:.1?}; {}",
            chunks.len(),
            bytes.len(),
            rows.snapshot().cards.len(),
            if same { "EQUAL" } else { "DIFFERENT" },
        );
    }
    if mismatched > 0 {
        return Err(format!("{mismatched} rooms differ").into());
    }
    Ok(())
}

/// The client's replay of `room`'s work events, read a page at a time from the same log.
async fn replay(
    sink: &SqliteDurableSink,
    room: RoomId,
) -> Result<(WorkBoardProjection, usize), Box<dyn std::error::Error>> {
    let selector = work_event_subscription().headers_filter;
    let mut board = WorkBoardProjection::new();
    let mut after = None;
    let mut events = 0;
    loop {
        let page = sink
            .gated(async |gated: &Gated<'_>| {
                gated
                    .log_after(room, after, &selector, PAGE)
                    .await
                    .map_err(|error| Box::new(error) as DerivationError)
            })
            .await?;
        for envelope in &page {
            events += 1;
            let body = Body::from_payload(&envelope.payload).ok();
            let work = match decode_work_source(WorkSource {
                event_id: envelope.event_id,
                peer_id: envelope.from.0,
                headers: &envelope.headers,
                body: body.as_ref(),
            }) {
                Ok(work) => work,
                Err(
                    WorkReplayError::RejectedSubmission { .. }
                    | WorkReplayError::RejectedReview { .. },
                ) => continue,
                Err(error) => return Err(error.into()),
            };
            board.apply_windowed(&work)?;
        }
        match page.last() {
            Some(last) if page.len() as u64 == PAGE => after = Some(last.cursor()),
            _ => return Ok((board, events)),
        }
    }
}
