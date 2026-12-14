//! The daemon's live attach stream: replay a room from a start, then follow it live, a page at a
//! time, until the client hangs up or lags past recovery. Moved whole from `server.rs`.

use super::*;

pub(super) async fn stream_attach<R, W>(
    reader: R,
    mut writer: W,
    state: Arc<DaemonState>,
    attach: AttachRequest,
) -> Result<(), DaemonError>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    // Card c0cb6cdc: the request destructures into typed parts — the
    // start position is already an `AttachStart`, decoded once in
    // `AttachRequest::start`. No flag precedence to re-derive here.
    let parts = attach.into_parts();

    // A channel SET rides one stream (`stream_attach_set`); the single
    // channel keeps the path below unchanged, so an older client's
    // request is served exactly as before.
    if parts.channels.is_some() {
        return stream_attach_set(reader, writer, state, parts).await;
    }

    // The owner-core router subscribes per channel (no global table to
    // scan). A client attaches once per room it cares about.
    let channel = match parts.channel {
        Some(channel) => channel,
        None => {
            return write_response(
                &mut writer,
                &Response::Error {
                    message: "attach requires a channel in the owner-core model".to_string(),
                },
            )
            .await;
        }
    };
    // NOW, THEN BACKWARD (Joel, 2026-10-06: "it should be impossible" to
    // replay history down a stream; "it's backwards entirely"). Every
    // attach registers at the live edge. A start in the past (a bookmark,
    // or the transcript start) earns ONE page: the newest <= ATTACH_PAGE
    // events, read backward from the tip after registration, then a
    // summary counting what it left out. Older history is paged on demand
    // (`Inbox { before }`), never streamed. `coalesce_backlog` and
    // `backlog_tail` are no longer read: every past start is a page.
    let past_start = past_start_of(parts.start);

    // Compile the consumer's kind/delivery/header filters into the router
    // filter, applied ROUTER-SIDE — the daemon never fans out an event a
    // consumer would discard (Hermes → Command/CommandResult; Continuum →
    // scoped `forge.*` headers; a media tap → StreamChunk only).
    let mut filter = Filter::channel(channel);
    if let Some(kinds) = parts.kinds {
        match crate::kind_map::bus_kinds(kinds) {
            Ok(kinds) => filter = filter.with_kinds(kinds),
            Err(refusal) => {
                let refusal = Response::Error {
                    message: format!("attach: {refusal}"),
                };
                return write_response(&mut writer, &refusal).await;
            }
        }
    }
    if let Some(delivery) = parts.delivery {
        filter = filter.with_delivery(
            delivery
                .into_iter()
                .map(crate::kind_map::bus_delivery)
                .collect(),
        );
    }
    filter = filter.with_headers(parts.headers);

    // Subscribe BEFORE acking. Once the client sees `Ok`, the
    // subscription is already registered at the live edge, so a publish
    // can't race in between the ack and the subscription (the gap that
    // would drop early events under concurrent senders). `subscribe_with_lag`
    // also keeps a slow IPC client from stalling fan-out to other
    // subscribers (§3.5); on lag we re-subscribe from `from`.
    // The lag-resume point before anything is delivered is the head read
    // BEFORE registering (the set path's rule): a lag then re-reads only what
    // the slow client dropped, never the ring or the durable transcript.
    let mut from = match state.router.head_cursor(channel) {
        Some(c) => Some(c),
        None => state.router.sink_head_cursor(channel).await,
    };
    let (stream, lag) = state.router.subscribe_live_with_lag(filter.clone());
    let mut pending = Some((stream.boxed(), lag));
    write_response(&mut writer, &Response::Ok).await?;

    // Pin one shutdown waiter across re-subscribes so a `notify_waiters`
    // can't be lost between iterations (same discipline as `run`).
    let shutdown = state.shutdown.notified();
    tokio::pin!(shutdown);

    // The client's half of the socket is the ONLY signal that it hung up.
    // Before this arm existed the reader sat unread for the stream's
    // whole life, so a subscriber that closed — a core that died, a
    // citizen re-opening on a membership epoch — left its daemon-side
    // socket open until the channel's NEXT event tripped EPIPE on the
    // write; on a quiet room, never. Measured 2026-09-12 (card e28889cc):
    // 4,190 sockets on one daemon, ~3,500 with no peer, climbing with
    // every core restart. Pinned once like `shutdown` so no hang-up is
    // lost across re-subscribes.
    let hangup = client_hung_up(reader);
    tokio::pin!(hangup);

    // ONE PAGE, then live. Written before the first live event so the
    // consumer sees the page, then the summary, then the stream. Live events
    // the page already carried (durable ones at or before its tip) are not
    // written twice.
    let mut seen_through: Option<Cursor> = None;
    if let Some(bookmark) = past_start {
        let page = attach_page(&state, channel, &filter, bookmark)
            .await
            .map_err(|error| DaemonError::Io(std::io::Error::other(error)))?;
        for env in &page.events {
            write_event_response(&mut writer, env, &state.shared_frames).await?;
        }
        if let Some(summary) = page.summary(parts.cursor_heartbeat, None) {
            write_response(&mut writer, &summary).await?;
        }
        if page.through.is_some() {
            from = page.through;
            seen_through = page.through;
        }
    }

    // CURSOR HEARTBEAT (continuum #261, PR #2057 review): the seam summary
    // above was the ONLY `AttachCursorAdvanced` a consumer ever saw — during
    // live streaming the watermark never advanced, so a consumer persisting
    // cursors re-received the WHOLE session's events on its next attach
    // (2026-07-30: five reboots × full-session redelivery = persona echo
    // storm). After each forwarded event, emit an advance frame carrying that
    // event's cursor — throttled to one per second so a StreamChunk burst
    // (attaches subscribe kinds: None) never becomes a frame/persist storm.
    // The un-advanced tail at shutdown is now ≤1s of events instead of the
    // whole session. Initialized in the past so the FIRST event always
    // advances (a quiet room reconnecting tightens immediately).
    // Opt-in per attach (`cursor_heartbeat`): a stream that never persists a
    // cursor never receives bookkeeping it would only have to ignore.
    const ADVANCE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
    let mut last_advance = std::time::Instant::now()
        .checked_sub(ADVANCE_EVERY)
        .unwrap_or_else(std::time::Instant::now);

    loop {
        let (stream, lag) = pending.take().unwrap_or_else(|| {
            let (stream, lag) = state.router.subscribe_with_lag(filter.clone(), from);
            (stream.boxed(), lag)
        });
        tokio::pin!(stream);
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => return Ok(()),
                // Client gone: drop the subscription with the stream.
                _ = &mut hangup => return Ok(()),
                next = stream.next() => match next {
                    Some(env) => {
                        if env.delivery.is_durable()
                            && seen_through.is_some_and(|through| !env.cursor().is_after(&through))
                        {
                            continue; // the page already carried it
                        }
                        from = Some(env.cursor());
                        {
                            tokio::select! {
                                _ = &mut shutdown => return Ok(()),
                                _ = &mut hangup => return Ok(()),
                                result = write_event_response(&mut writer, &env, &state.shared_frames) => result?,
                            }
                            // Cursor heartbeat: tell the consumer this event
                            // is now safely delivered on this stream so its
                            // persisted watermark can advance past it.
                            // Only a consumer that asked (it persists its cursor)
                            // gets the frame; every other stream would only have
                            // to ignore it (airc #1416).
                            if parts.cursor_heartbeat && last_advance.elapsed() >= ADVANCE_EVERY {
                                last_advance = std::time::Instant::now();
                                let c = env.cursor();
                                write_response(
                                    &mut writer,
                                    &Response::AttachCursorAdvanced {
                                        skipped: 0,
                                        advanced_to: airc_ipc::request::IpcCursor {
                                            epoch: c.seq.epoch,
                                            counter: c.seq.counter,
                                            event_id: c.event_id,
                                        },
                                        channel: None,
                                        skipped_at_least: false,
                                    },
                                )
                                .await?;
                            }
                        }
                        if lag.is_lagged() {
                            // Dropped a live push — break to re-resume
                            // from the last cursor we sent (no gap).
                            break;
                        }
                    }
                    None => return Ok(()),
                },
            }
        }
    }
}

/// A room of a channel-set attach that lags again within this window of its
/// last lag re-subscription is a slow client, not a transient: its resume
/// replay (up to a sink page of 1024 events) overflowed the same 1024-slot
/// buffer again. Re-subscribing in a tight loop is a deep replay per lag.
pub(super) const LAG_RESUBSCRIBE_QUIET: Duration = Duration::from_secs(2);
/// Pacing for such a room: starts here, doubles per quick re-lag, caps below.
pub(super) const LAG_RESUBSCRIBE_BACKOFF_START: Duration = Duration::from_millis(250);
pub(super) const LAG_RESUBSCRIBE_BACKOFF_MAX: Duration = Duration::from_secs(8);

/// PURE: how long a lagged room waits before its next re-subscription. Zero
/// unless it lagged again within [`LAG_RESUBSCRIBE_QUIET`] of its last one;
/// then a backoff that doubles with each quick re-lag, capped.
pub(super) fn lag_resubscribe_delay(lagged: u32, since_last: Option<Duration>) -> Duration {
    match since_last {
        Some(since) if since < LAG_RESUBSCRIBE_QUIET => {
            let step = LAG_RESUBSCRIBE_BACKOFF_START * 2u32.saturating_pow(lagged.min(6));
            step.min(LAG_RESUBSCRIBE_BACKOFF_MAX)
        }
        _ => Duration::ZERO,
    }
}

/// One room of the set: where a re-subscription resumes, the router's
/// lag flag for its current stream, and the pacing state for lag
/// re-subscriptions.
pub(super) struct RoomSub {
    pub(super) resume: Option<Cursor>,
    pub(super) lag: airc_bus::LagFlag,
    /// How many times this stream re-subscribed the room for lag.
    pub(super) lagged: u32,
    /// When the room was last re-subscribed for lag.
    pub(super) last_resubscribe: Option<Instant>,
    /// Not before this instant: a room that lags again right after a
    /// re-subscription (its resume replay overflowed the same slow
    /// client) waits, with capped backoff, instead of replaying in a
    /// tight loop. Siblings and the client's own reads are unaffected.
    pub(super) not_before: Option<Instant>,
    /// The tip of this room's attach page: a live durable at or before it was
    /// already written in the page and is not written again.
    pub(super) seen_through: Option<Cursor>,
}
/// Re-subscribe every room that dropped a live push, from its own resume
/// point, pacing a room that lags again right after its last resume.
pub(super) fn resubscribe_lagged(
    state: &DaemonState,
    filter_for: &dyn Fn(airc_core::RoomId) -> Filter,
    subs: &mut std::collections::HashMap<airc_core::RoomId, RoomSub>,
    merged: &mut tokio_stream::StreamMap<
        airc_core::RoomId,
        futures::stream::BoxStream<'static, Arc<Envelope>>,
    >,
) {
    // Only a room that dropped a live push is re-subscribed,
    // from its own resume point; its siblings keep their
    // streams and everything queued on them. A room that lags
    // again within LAG_RESUBSCRIBE_QUIET of its last
    // re-subscription is paced: the resume replay would just
    // overflow the same slow client again, and an unpaced loop
    // is a deep replay from the sink per lag.
    let now = Instant::now();
    for (room, sub) in subs.iter_mut() {
        if !sub.lag.is_lagged() {
            continue;
        }
        if sub.not_before.is_some_and(|t| now < t) {
            continue;
        }
        let delay = lag_resubscribe_delay(
            sub.lagged,
            sub.last_resubscribe.map(|t| now.duration_since(t)),
        );
        if !delay.is_zero() && sub.not_before.is_none() {
            // First sight of a quick re-lag: arm the pause and say so;
            // the re-subscription happens when the pause has passed.
            // The stale stream is REMOVED now, not left polled: the
            // router flags a lagged subscriber but does not fence it, so
            // a push after the dropped one can still land, and a resume
            // point advanced past the gap would omit the dropped event
            // forever (Astra's review of #1524). Dropping the stream
            // unsubscribes it; the room is silent until the paced
            // re-subscription replays from the frozen resume point.
            merged.remove(room);
            sub.not_before = Some(now + delay);
            StderrJsonDiagnosticSink.emit(
                DiagnosticEvent::warn(
                    DiagnosticComponent::Daemon,
                    DiagnosticCode::AttachSetRoomLagged,
                    "channel-set room lagged again right after its resume; pacing the next re-subscription",
                )
                .with_field("room", room.to_string())
                .with_field("lagged", sub.lagged)
                .with_field("delay_ms", delay.as_millis() as u64),
            );
            continue;
        }
        let (stream, lag) = state
            .router
            .subscribe_with_lag(filter_for(*room), sub.resume);
        merged.insert(*room, stream.boxed());
        sub.lag = lag;
        sub.lagged = sub.lagged.saturating_add(1);
        sub.last_resubscribe = Some(now);
        sub.not_before = None;
        StderrJsonDiagnosticSink.emit(
            DiagnosticEvent::warn(
                DiagnosticComponent::Daemon,
                DiagnosticCode::AttachSetRoomLagged,
                "channel-set room dropped a live push; re-subscribed from its resume point",
            )
            .with_field("room", room.to_string())
            .with_field("lagged", sub.lagged),
        );
    }
}

/// Serve an `Attach` that names a CHANNEL SET on one stream
/// (`AttachRequest::channel_set`). Why: the router subscribes per
/// channel, so a subscriber of N rooms used to hold N sockets, N daemon
/// tasks and N reader tasks — measured 2026-10-04 on a 15-subscriber
/// continuum core: ~960 attach sockets to one daemon, growing with every
/// room and citizen. Here the N router subscriptions (in-process mpsc
/// receivers, cheap) are merged and written down ONE socket; the client
/// routes each frame by the envelope's own `channel`.
///
/// Per room, independently: the start (`Live`, or resume after its own
/// cursor), the resume point, and the router's lag flag. A lagged room
/// is re-subscribed from ITS resume point and nothing else is touched:
/// the merge is a keyed `StreamMap`, so replacing one room's stream
/// leaves every sibling's queued events in place (Astra's review of
/// #1523: a rebuild of the whole set dropped a sibling's queued line and
/// re-opened a cursorless sibling at a newer edge). A room's resume
/// point before it has delivered anything is the ring head read BEFORE
/// its live registration, so a lag that drops its first events replays
/// exactly those; a room empty at attach resumes from the ring start,
/// which is everything since. Order within a room is the router's;
/// across rooms none was ever promised (they were separate sockets).
///
/// Not served on a set, refused before the ack: `coalesce_backlog` and
/// `cursor_heartbeat` (their `AttachCursorAdvanced` frame names no
/// channel yet), and an empty set. Loud, so a client never waits on a
/// stream the daemon silently narrowed.
pub(super) async fn stream_attach_set<R, W>(
    reader: R,
    mut writer: W,
    state: Arc<DaemonState>,
    parts: airc_ipc::AttachParts,
) -> Result<(), DaemonError>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let refuse = |message: &str| Response::Error {
        message: message.to_string(),
    };
    let Some(entries) = parts.channels else {
        return write_response(&mut writer, &refuse("attach: no channel set")).await;
    };
    if entries.is_empty() {
        return write_response(
            &mut writer,
            &refuse("attach: an empty channel set subscribes to nothing"),
        )
        .await;
    }
    if parts.cursor_heartbeat {
        return write_response(
            &mut writer,
            &refuse("attach: cursor_heartbeat is single-channel only"),
        )
        .await;
    }
    let kinds: Option<Vec<Kind>> = match parts.kinds.map(crate::kind_map::bus_kinds).transpose() {
        Ok(kinds) => kinds,
        Err(refusal) => {
            return write_response(&mut writer, &refuse(&format!("attach: {refusal}"))).await;
        }
    };
    let delivery: Option<Vec<DeliveryClass>> = parts
        .delivery
        .map(|d| d.into_iter().map(crate::kind_map::bus_delivery).collect());
    let headers = parts.headers;
    let filter_for = |room: airc_core::RoomId| {
        let mut filter = Filter::channel(room);
        if let Some(kinds) = kinds.clone() {
            filter = filter.with_kinds(kinds);
        }
        if let Some(delivery) = delivery.clone() {
            filter = filter.with_delivery(delivery);
        }
        filter.with_headers(headers.clone())
    };

    // Register every room BEFORE the ack — the same subscribe-before-ack
    // contract as the single channel: once the client sees `Ok`, no
    // room has a gap between ack and registration. A room named twice
    // gets one subscription, the first entry's start.
    let mut subs: std::collections::HashMap<airc_core::RoomId, RoomSub> = Default::default();
    // Rooms whose start is in the past: each gets its page after the ack.
    let mut pages: Vec<(airc_core::RoomId, Option<Cursor>)> = Vec::new();
    let mut merged: tokio_stream::StreamMap<
        airc_core::RoomId,
        futures::stream::BoxStream<'static, Arc<Envelope>>,
    > = tokio_stream::StreamMap::new();
    for entry in entries {
        if subs.contains_key(&entry.channel) {
            continue;
        }
        let room = entry.channel;
        // Every room registers at the live edge, whatever its start: a start
        // in the past earns one page after the ack, never a replay (the
        // single-channel rule). The resume point is the head read BEFORE
        // registering, so a lag before the first delivery replays exactly
        // what was dropped. The ring is RAM: after a daemon restart it is
        // empty while the durable transcript is not, and a `None` baseline
        // would replay that whole history on the first lag (Astra's
        // re-review of #1523); the router's durable fallback answers it.
        if let Some(bookmark) = past_start_of(entry.start()) {
            pages.push((room, bookmark));
        }
        let edge = match state.router.head_cursor(room) {
            Some(c) => Some(c),
            None => state.router.sink_head_cursor(room).await,
        };
        let (stream, lag) = state.router.subscribe_live_with_lag(filter_for(room));
        let (stream, lag, resume) = (stream.boxed(), lag, edge);
        merged.insert(room, stream);
        subs.insert(
            room,
            RoomSub {
                resume,
                lag,
                lagged: 0,
                last_resubscribe: None,
                not_before: None,
                seen_through: None,
            },
        );
    }
    write_response(&mut writer, &Response::Ok).await?;

    // One page per past-start room, each followed by a summary that names
    // its room. The room's resume point moves to its page's tip, so a later
    // lag re-reads from there, never from the old bookmark.
    for (room, bookmark) in pages {
        let page = attach_page(&state, room, &filter_for(room), bookmark)
            .await
            .map_err(|error| DaemonError::Io(std::io::Error::other(error)))?;
        for env in &page.events {
            write_event_response(&mut writer, env, &state.shared_frames).await?;
        }
        if let Some(summary) = page.summary(false, Some(room)) {
            write_response(&mut writer, &summary).await?;
        }
        if let (Some(through), Some(sub)) = (page.through, subs.get_mut(&room)) {
            sub.resume = Some(through);
            sub.seen_through = Some(through);
        }
    }

    let shutdown = state.shutdown.notified();
    tokio::pin!(shutdown);
    let hangup = client_hung_up(reader);
    tokio::pin!(hangup);

    loop {
        // A paced room's pause ends on a timer, not only on the next event:
        // a quiet set must not wait for unrelated traffic to catch a room up.
        let pause_ends = subs.values().filter_map(|s| s.not_before).min();
        let pause = async {
            match pause_ends {
                Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            _ = &mut hangup => return Ok(()),
            _ = pause => {
                resubscribe_lagged(&state, &filter_for, &mut subs, &mut merged);
            }
            // An EMPTY map (every room paused) yields `None` at once; that is
            // "nothing to poll until the pause ends", not the router ending.
            next = async {
                if merged.is_empty() {
                    std::future::pending::<()>().await;
                }
                merged.next().await
            } => match next {
                Some((room, env)) => {
                    let already_paged = subs.get(&room).and_then(|sub| sub.seen_through).is_some_and(
                        |through| env.delivery.is_durable() && !env.cursor().is_after(&through),
                    );
                    if already_paged {
                        continue; // the room's page already carried it
                    }
                    if let Some(sub) = subs.get_mut(&room) {
                        sub.resume = Some(env.cursor());
                    }
                    tokio::select! {
                        _ = &mut shutdown => return Ok(()),
                        _ = &mut hangup => return Ok(()),
                        result = write_event_response(&mut writer, &env, &state.shared_frames) => result?,
                    }
                    resubscribe_lagged(&state, &filter_for, &mut subs, &mut merged);
                }
                // Every router stream ended: the router is shutting down.
                None => return Ok(()),
            },
        }
    }
}

/// Resolves when the attach client's side of the socket closes: EOF
/// (`Ok(0)`) or a transport error (a Windows named pipe reports the
/// disconnect as an error). Bytes a client writes on an attach stream
/// carry no protocol meaning and are drained — the arm must stay armed
/// for the stream's whole life, not trip on chatter.
pub(super) async fn client_hung_up<R: AsyncReadExt + Unpin>(mut reader: R) {
    let mut scratch = [0u8; 64];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

/// The most history one attach streams: its newest page. Every start in the
/// past, a bookmark or the transcript start, gets at most this many events,
/// whatever the request asks (Joel, 2026-10-06: replaying more down a stream
/// "should be impossible"). Older history is paged backward on demand with
/// `Inbox { before }`.
pub(crate) const ATTACH_PAGE: usize = 10;

/// How many unread events beyond its page an attach counts before it reports
/// "at least this many". Counting is a bounded store read, never a stream.
pub(super) const UNREAD_COUNT_CAP: u64 = 10_000;

/// How many durable rows one attach's backward walk reads, matched or not.
/// The match cap alone let a rarely-matching filter scan the whole store
/// (Fable on #1543); past this the count is reported as "at least".
pub(super) const PAGE_SCAN_ROWS_CAP: u64 = 50_000;

/// Durable rows read per backward step of the page-and-count walk.
pub(super) const PAGE_SCAN_STEP: usize = 256;

/// `None` = the live edge only; `Some(None)` = the transcript start;
/// `Some(Some(c))` = a bookmark. The last two are both "a start in the past"
/// and are served the same way: one page, then live.
pub(super) fn past_start_of(start: AttachStart) -> Option<Option<Cursor>> {
    match start {
        AttachStart::Live => None,
        AttachStart::FromTranscriptStart => Some(None),
        AttachStart::After(c) => Some(Some(Cursor::new(Seq::new(c.epoch, c.counter), c.event_id))),
    }
}

/// One attach's page: the newest events the consumer's filter admits, after
/// its bookmark, oldest first; how many more it left out; and the tip the
/// page was read at, so the live stream never writes an event twice.
pub(super) struct AttachPage {
    events: Vec<Arc<Envelope>>,
    skipped: u64,
    /// The walk stopped at a cap before reaching the bookmark or the start:
    /// `skipped` is a lower bound, not a count.
    skipped_at_least: bool,
    through: Option<Cursor>,
}

impl AttachPage {
    /// The summary frame: written whenever the page left something out (the
    /// consumer must know there is more to page back), or when the consumer
    /// persists cursors and the page delivered anything. `channel` names the
    /// room on a set attach, where one stream carries several.
    fn summary(&self, heartbeat: bool, channel: Option<airc_core::RoomId>) -> Option<Response> {
        let through = self.through?;
        (self.skipped > 0 || (heartbeat && !self.events.is_empty())).then_some(
            Response::AttachCursorAdvanced {
                skipped: self.skipped,
                advanced_to: airc_ipc::request::IpcCursor {
                    epoch: through.seq.epoch,
                    counter: through.seq.counter,
                    event_id: through.event_id,
                },
                channel,
                skipped_at_least: self.skipped_at_least,
            },
        )
    }
}

/// Read one attach's page BACKWARD from the tip: the newest `ATTACH_PAGE`
/// durable events after `bookmark` that `filter` admits, and a count of the
/// older ones it left out (capped at `UNREAD_COUNT_CAP`). Work is bounded by
/// the count cap, never by how deep the room is or how old the bookmark.
pub(super) async fn attach_page(
    state: &DaemonState,
    channel: airc_core::RoomId,
    filter: &Filter,
    bookmark: Option<Cursor>,
) -> Result<AttachPage, String> {
    let mut newest_first: Vec<Arc<Envelope>> = Vec::new();
    let mut skipped: u64 = 0;
    let mut skipped_at_least = false;
    let mut scanned: u64 = 0;
    let mut through: Option<Cursor> = None;
    let mut before: Option<Cursor> = None;
    'walk: loop {
        let rows = state
            .router
            .durable_tail_before(channel, before, PAGE_SCAN_STEP)
            .await
            .map_err(|error| format!("attach page: {error}"))?;
        let exhausted = rows.len() < PAGE_SCAN_STEP;
        for env in rows.iter().rev() {
            let cursor = env.cursor();
            through.get_or_insert(cursor);
            if bookmark.is_some_and(|b| !cursor.is_after(&b)) {
                break 'walk; // reached what the consumer had already read
            }
            scanned += 1;
            if scanned > PAGE_SCAN_ROWS_CAP {
                skipped_at_least = true;
                break 'walk;
            }
            if !filter.matches(env) {
                continue;
            }
            if newest_first.len() < ATTACH_PAGE {
                newest_first.push(env.clone());
            } else {
                skipped += 1;
                if skipped >= UNREAD_COUNT_CAP {
                    skipped_at_least = true;
                    break 'walk;
                }
            }
        }
        match rows.first() {
            Some(oldest) if !exhausted => before = Some(oldest.cursor()),
            _ => break,
        }
    }
    newest_first.reverse();
    Ok(AttachPage {
        events: newest_first,
        skipped,
        skipped_at_least,
        through,
    })
}

pub(super) async fn write_response<W>(
    writer: &mut W,
    response: &Response,
) -> Result<(), DaemonError>
where
    W: AsyncWriteExt + Unpin,
{
    write_frame(writer, response).await.map_err(DaemonError::Io)
}

/// Share the canonical event frame for this envelope allocation across attach
/// writers. The receiving API and its owned Response::Event remain unchanged.
pub(super) async fn write_event_response<W>(
    writer: &mut W,
    envelope: &Arc<airc_bus::Envelope>,
    frames: &crate::shared_frames::SharedFrames,
) -> Result<(), DaemonError>
where
    W: AsyncWriteExt + Unpin,
{
    let frame = frames.get(envelope).await?;
    write_encoded_frame(writer, &frame.payload)
        .await
        .map_err(DaemonError::Io)
}
