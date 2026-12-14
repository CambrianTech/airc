//! Reading a room's work board: the complete board of a room, and the cached projection's resume
//! over its transcript. Moved whole from `work.rs`.

use super::*;

/// Where a work board read came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkBoardSource {
    /// The daemon's rows, selected.
    Rows,
    /// The room's log, replayed: the rows were rebuilding, or no daemon is attached.
    Log,
}

impl Airc {
    /// The current room's complete work board — the interactive board
    /// view. Continuum #154: this used to be a recent-window projection
    /// (`limit × WORK_BOARD_FETCH_MULTIPLIER` transcript events, work-
    /// event-filtered); in any chat-heavy room every work event ages out
    /// of that window and the board projects EMPTY while cards durably
    /// exist — the instrument lies. Cards are event-sourced state, not
    /// recent traffic, so the board verb reads the same complete cached
    /// projection the scheduling/mutation paths use (cheap since card
    /// 1291173d: snapshot + incremental resume).
    pub async fn work_board(&self) -> Result<WorkBoardProjection, AircError> {
        self.work_board_in(&self.current_room().await?).await
    }

    /// The complete work board of a room the caller RESOLVED for itself.
    ///
    /// [`Self::work_board`] answers "the board of whatever room I happen to
    /// point at"; this answers "the board of THIS room". Continuum #345: a
    /// caller that means a specific room must be able to say so, because the
    /// silent default produces a plausible board for the wrong room and nothing
    /// in the result says which one it read.
    ///
    /// Same page size as `work_board` — the default lives in exactly one place,
    /// so the two can never disagree about how much history a "complete" board
    /// folds in.
    pub async fn work_board_in(&self, room: &Room) -> Result<WorkBoardProjection, AircError> {
        self.project_room_work_board(room, WORK_BOARD_PROJECTION_PAGE_SIZE)
            .await
    }

    /// The complete work board of every room this scope subscribes to. For a
    /// caller that owns per-card state independent of where the agent stands —
    /// a claim worktree belongs to its card, wherever the card lives, so
    /// classifying worktrees against one room's board leaves every other
    /// room's worktrees looking orphaned and never reclaimed.
    pub async fn work_boards_in_subscribed_rooms(
        &self,
    ) -> Result<Vec<WorkBoardProjection>, AircError> {
        let mut boards = Vec::new();
        for subscription in self.subscriptions().await? {
            boards.push(self.work_board_in(&subscription.as_room()).await?);
        }
        Ok(boards)
    }

    /// Rebuild the current room's complete work board. Scheduling and
    /// mutation paths use this so old active cards do not disappear just
    /// because chat/status traffic pushed their creation event outside a
    /// recent transcript window.
    pub async fn work_board_complete(
        &self,
        page_size: usize,
    ) -> Result<WorkBoardProjection, AircError> {
        let room = self.current_room().await?;
        self.project_room_work_board(&room, page_size).await
    }

    /// Project `room`'s work board, reading work events from the daemon
    /// when attached (the one same-machine path) or the local store
    /// otherwise. Centralises the read so the whole work subsystem is
    /// daemon-aware — work is event-sourced, so its reads must follow the
    /// same path as its writes (`send_frame` → daemon when attached).
    ///
    /// Card 1291173d: the complete projection no longer replays the
    /// room from event zero on every read. A snapshot of the
    /// projection, keyed by the cursor of the last transcript event
    /// folded into it, is persisted under this scope's home; the next
    /// read resumes strictly after that cursor and applies only the
    /// new events. Any cache anomaly (corrupt file, version bump,
    /// source mismatch, a cursor the log no longer agrees with) is
    /// logged loudly and recovered by a full from-scratch replay —
    /// the cache is an accelerator, never an authority.
    ///
    /// **Public because a caller that is already room-scoped must be able to say
    /// WHICH room it means.** [`Self::work_board_complete`] resolves
    /// `current_room()` — "whatever my default subscription happens to be" — which
    /// is right for the CLI (the operator's current room IS the intent) and wrong
    /// for any consumer that carries its own room. Continuum's persona gate binds
    /// a room id and then checks it against a board this read never consulted; the
    /// two agree only because both were seeded from the same `current_room()` at
    /// bootstrap. Nothing prevented a gate that passed for room A while the read
    /// returned room B, and no probe would have fired. Diagnosed 2026-08-07 while
    /// tracing why a citizen's board and the operator's disagreed (they were two
    /// different rooms, and neither surface named the one it read).
    pub async fn project_room_work_board(
        &self,
        room: &crate::Room,
        page_size: usize,
    ) -> Result<WorkBoardProjection, AircError> {
        Ok(self.read_room_work_board(room, page_size).await?.0)
    }

    /// `room`'s complete work board and where it came from. #1731: an attached scope reads the
    /// daemon's rows, selected, never replayed; while they are rebuilding (and for a scope with no
    /// daemon) the room's log is the board's only source, so it is replayed.
    pub async fn read_room_work_board(
        &self,
        room: &crate::Room,
        page_size: usize,
    ) -> Result<(WorkBoardProjection, WorkBoardSource), AircError> {
        if let Some(daemon) = self.daemon_client() {
            let request = airc_ipc::request::WorkBoardRequest {
                channel: room.channel,
            };
            match daemon.work_board(request).await?.board {
                airc_ipc::response::WorkBoardRows::Live(rows) => {
                    return Ok((
                        airc_work_store::board_from_rows(&rows)?,
                        WorkBoardSource::Rows,
                    ));
                }
                airc_ipc::response::WorkBoardRows::Rebuilding => {}
            }
        }
        let board = self
            .project_room_with_cache(
                room,
                page_size,
                |transcripts| {
                    airc_work_store::project_transcripts(transcripts).map_err(AircError::from)
                },
                |projection, transcripts| {
                    airc_work_store::apply_transcripts(projection, transcripts)
                        .map(|_newest| ())
                        .map_err(AircError::from)
                },
            )
            .await?;
        Ok((board, WorkBoardSource::Log))
    }

    /// ONE resume rule for every cached projection of a room's transcript
    /// (the work board, the wall): load the snapshot for this read path,
    /// resume strictly after its cursor with `apply`, and on any anomaly —
    /// no snapshot, a cursor the log no longer agrees with — rebuild from
    /// event zero with `build`. The snapshot is saved after either path.
    /// The cache is an accelerator, never an authority.
    pub(crate) async fn project_room_with_cache<P, B, A>(
        &self,
        room: &crate::Room,
        page_size: usize,
        build: B,
        apply: A,
    ) -> Result<P, AircError>
    where
        P: CachedProjection,
        B: FnOnce(Vec<airc_core::TranscriptEvent>) -> Result<P, AircError>,
        A: FnOnce(&mut P, Vec<airc_core::TranscriptEvent>) -> Result<(), AircError>,
    {
        let source = if self.is_daemon_attached() {
            WorkBoardCacheSource::Daemon
        } else {
            WorkBoardCacheSource::Store
        };
        if let Some(cache) = ProjectionCache::<P>::load(self.home(), room.channel, source) {
            if let Some(projection) = self
                .resume_projection(room, cache, source, page_size, apply)
                .await?
            {
                return Ok(projection);
            }
        }

        // Cold start or discarded cache: full replay from event zero.
        let transcripts = self
            .room_transcripts_since(room, &zero_transcript_cursor(), page_size)
            .await?;
        let cursor = transcripts.last().map(airc_core::TranscriptEvent::cursor);
        let projection = build(transcripts)?;
        if let Some(cursor) = cursor {
            ProjectionCache {
                version: P::VERSION,
                channel: room.channel,
                source,
                cursor,
                projection: projection.clone(),
            }
            .save(self.home());
        }
        Ok(projection)
    }

    /// Resume a cached projection from a persisted snapshot: fetch only
    /// the transcript events strictly after the snapshot's cursor and
    /// fold them in with `apply` — the same fold the full replay uses.
    /// Returns `Ok(None)` when the snapshot must be discarded (the log
    /// disagrees with its cursor) — the caller rebuilds from scratch.
    /// Transport/store errors propagate; they are not a cache problem.
    async fn resume_projection<P, A>(
        &self,
        room: &crate::Room,
        cache: ProjectionCache<P>,
        source: WorkBoardCacheSource,
        page_size: usize,
        apply: A,
    ) -> Result<Option<P>, AircError>
    where
        P: CachedProjection,
        A: FnOnce(&mut P, Vec<airc_core::TranscriptEvent>) -> Result<(), AircError>,
    {
        let new_transcripts = self
            .room_transcripts_since(room, &cache.cursor, page_size)
            .await?;

        let Some(first) = new_transcripts.first() else {
            // Nothing strictly after the cached cursor. That is only
            // consistent with the log if the cursor IS the room tip;
            // anything else (rewound / wiped store, foreign cursor)
            // means the snapshot describes a log that no longer
            // exists — rebuild, never serve it.
            let tip = self.room_latest_cursor(room).await?;
            if tip.as_ref() == Some(&cache.cursor) {
                return Ok(Some(cache.projection));
            }
            eprintln!(
                "{}: snapshot cursor (lamport {}) is not the tip of channel {} — \
                 log rewound or replaced; rebuilding projection from scratch",
                P::LABEL,
                cache.cursor.lamport,
                room.channel
            );
            return Ok(None);
        };

        // Resume is strictly-after: the first new event must sort after
        // the cached cursor or the log's ordering contradicts the
        // snapshot.
        let first_cursor = first.cursor();
        if !cursor_strictly_before(&cache.cursor, &first_cursor) {
            eprintln!(
                "{}: channel {} returned event at lamport {} not strictly after \
                 snapshot cursor (lamport {}) — rebuilding projection from scratch",
                P::LABEL,
                room.channel,
                first_cursor.lamport,
                cache.cursor.lamport
            );
            return Ok(None);
        }

        let mut projection = cache.projection;
        // Non-empty page ⇒ a newest cursor always exists; track it from
        // the same fetch that produced the events so the snapshot can
        // never run ahead of what was actually folded in.
        let newest = new_transcripts
            .last()
            .map(airc_core::TranscriptEvent::cursor)
            .unwrap_or(first_cursor);
        apply(&mut projection, new_transcripts)?;
        ProjectionCache {
            version: P::VERSION,
            channel: room.channel,
            source,
            cursor: newest,
            projection: projection.clone(),
        }
        .save(self.home());
        Ok(Some(projection))
    }

    /// Every transcript event on `room`'s channel strictly after
    /// `cursor`, in transcript order — via the daemon when attached,
    /// the local store otherwise. Pass the zero cursor for the
    /// complete history.
    pub(crate) async fn room_transcripts_since(
        &self,
        room: &crate::Room,
        cursor: &airc_core::TranscriptCursor,
        page_size: usize,
    ) -> Result<Vec<airc_core::TranscriptEvent>, AircError> {
        if self.is_daemon_attached() {
            return self
                .daemon_room_transcripts_since(room.channel, cursor, page_size)
                .await;
        }
        let store = self.event_store();
        let page_size = page_size.max(1);
        let mut cursor = cursor.clone();
        let mut all = Vec::new();
        loop {
            let page = store
                .resume_from(&cursor, Some(room.channel), page_size)
                .await
                .map_err(AircError::from)?;
            let count = page.len();
            let Some(newest) = page.last().map(airc_core::TranscriptEvent::cursor) else {
                break;
            };
            all.extend(page);
            if count < page_size {
                break;
            }
            cursor = newest;
        }
        Ok(all)
    }

    /// Cursor of the newest transcript event on `room`'s channel, or
    /// `None` for an empty room — via the daemon when attached, the
    /// local store otherwise (the shared card-8428ae8c tip read).
    async fn room_latest_cursor(
        &self,
        room: &crate::Room,
    ) -> Result<Option<airc_core::TranscriptCursor>, AircError> {
        self.channel_latest_cursor(room.channel).await
    }
}
