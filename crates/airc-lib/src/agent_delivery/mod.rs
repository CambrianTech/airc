//! Live delivery with output-owned acknowledgment, and pre-attachment history
//! summarized instead of replayed.
//!
//! A consumer's first turn (and a native feed's every attachment) finds history it
//! was never attached for: everything between its last settled position and the
//! present. That history used to be paged out as "retained catch-up" a few items per
//! turn, oldest first, so a scope with months of backlog emitted months-old chat on
//! every hook call and never drained (card ba22c72c, the M5 on 2026-10-26). Now a
//! turn opens it the way a chat client opens a channel: the store's count of the
//! range with its original times, once, and no event of it replayed
//! ([`AgentDeliveryTurn::history_summary`]; card b8132290). Requests addressed to this identity
//! page on later turns until every one is shown, and only then does the range
//! settle. The history itself stays durable for `airc inbox`.
//!
//! Live delivery is oldest first, but only within what one turn can read. A
//! consumer further behind than one turn re-attaches at the present
//! (`prepare_delivery_owned`, the one owner of that decision): what it missed is
//! deliberately presented as bounded history (the count with its times and every
//! addressed request until emitted) instead of
//! being replayed in ambient live order. The re-attach never moves `live`, the
//! delivery proof: nothing it reclassified was shown.
use crate::{Airc, AircError, EventFilter, EventScan};
use airc_core::{EventId, RoomId, TranscriptCursor, TranscriptEvent};
use airc_store::StoredScopedState;
use std::{
    fs::{File, OpenOptions},
    path::Path,
};
mod addressed;
mod history;
mod state;
#[cfg(test)]
mod tests;

pub use addressed::AddressedWindow;
use history::HistoryProgress;
pub use history::HistorySummary;
use state::State;

const SCOPE: &str = "runtime:agent-delivery";
fn fail(message: impl std::fmt::Display) -> AircError {
    AircError::Route(format!("agent delivery: {message}"))
}
fn key(c: &TranscriptCursor) -> (u64, u128) {
    (c.lamport, c.event_id.0.as_u128())
}
fn zero() -> TranscriptCursor {
    TranscriptCursor {
        lamport: 0,
        event_id: EventId::from_u128(0),
    }
}
struct DeliveryLock(File);
impl Drop for DeliveryLock {
    fn drop(&mut self) {
        // Closing one descriptor alone does not release a Unix flock while a
        // duplicated descriptor (including one inherited across fork) survives.
        // Release ownership explicitly when this delivery turn ends.
        if let Err(error) = fs2::FileExt::unlock(&self.0) {
            eprintln!("airc: delivery lock release failed: {error}");
        }
    }
}
/// The consumer's delivery lock file. Resolves the actual database file, including directory/file
/// symlinks and relative aliases, so a scope sharing this file shares this lock.
fn lock_file(home: &Path, consumer: &str) -> Result<std::fs::File, AircError> {
    let db = home.join("events.sqlite").canonicalize().map_err(fail)?;
    let name = db
        .file_name()
        .ok_or_else(|| fail("database has no filename"))?
        .to_string_lossy();
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, consumer.as_bytes());
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(db.with_file_name(format!("{name}.agent-delivery-{id}.lock")))
        .map_err(fail)
}
/// One delivery turn at a time per consumer. Every holder's turn is short (a hook's digest, the
/// wake's backlog look, the join's catch-up), so a second waits for the first's release (an OS lock,
/// freed at the holder's exit at the latest) rather than failing "consumer busy": the M5, 2026-11-27,
/// a wake armed while a prompt hook delivered exited at once and the session went deaf. Blocking:
/// called off the async workers.
fn lock(home: &Path, consumer: &str) -> Result<DeliveryLock, AircError> {
    let file = lock_file(home, consumer)?;
    fs2::FileExt::lock_exclusive(&file)
        .map_err(|e| fail(format!("delivery lock unavailable: {e}")))?;
    Ok(DeliveryLock(file)) // never unlink: process-held OS ownership, no TTL takeover
}
async fn rooms(airc: &Airc) -> Result<Vec<RoomId>, AircError> {
    let mut rooms: Vec<_> = airc
        .subscription_set()
        .await?
        .all()
        .map(|s| s.as_room().channel)
        .collect();
    rooms.sort_by_key(|r| r.0);
    rooms.dedup();
    Ok(rooms)
}
/// The agent's read marker: the furthest live position any of its sessions delivered.
/// One per agent home (its identity), so a new session continues where the agent left off.
const READ_MARKER: &str = "read-marker";

/// The marker's stored form orders as the cursor does (lamport, then event id), as zero-padded
/// hex, so the store's atomic `advance_scoped_state` keeps it monotonic across sessions and
/// processes (Codex on #1640: a get-then-set let a delayed lower write land over a higher).
fn encode_marker(cursor: &TranscriptCursor) -> String {
    format!(
        "\"{:016x}:{:032x}\"",
        cursor.lamport,
        cursor.event_id.0.as_u128()
    )
}

fn decode_marker(stored: &str) -> Result<TranscriptCursor, AircError> {
    let inner = stored
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| fail("read marker is not a quoted cursor"))?;
    let (lamport, event) = inner
        .split_once(':')
        .ok_or_else(|| fail("read marker has no separator"))?;
    Ok(TranscriptCursor {
        lamport: u64::from_str_radix(lamport, 16).map_err(fail)?,
        event_id: EventId::from_u128(u128::from_str_radix(event, 16).map_err(fail)?),
    })
}

async fn read_marker(airc: &Airc) -> Result<Option<TranscriptCursor>, AircError> {
    match airc
        .inner
        .store
        .get_scoped_state(SCOPE, READ_MARKER)
        .await?
    {
        Some(row) => Ok(Some(decode_marker(&row.value_json)?)),
        None => Ok(None),
    }
}

/// The one-shot migration of a read marker written before #1640 (the cursor's own JSON,
/// `{"lamport":..,"event_id":".."}`), run when delivery opens, before any read or advance: replaced
/// only while the row still holds exactly those bytes, so a concurrent migrator or a later advance is
/// never rewound (Codex on airc#1690). The forward-only advance could never move past it (`{` sorts
/// after `"`): every `airc join` exited 1 on it (airc#1689). Any other form is left for read_marker
/// to refuse. Delete once no pre-#1640 scope remains.
async fn migrate_read_marker(airc: &Airc) -> Result<(), AircError> {
    let Some(row) = airc
        .inner
        .store
        .get_scoped_state(SCOPE, READ_MARKER)
        .await?
    else {
        return Ok(());
    };
    if decode_marker(&row.value_json).is_ok() {
        return Ok(());
    }
    let Ok(cursor) = serde_json::from_str::<TranscriptCursor>(&row.value_json) else {
        return Ok(());
    };
    airc.inner
        .store
        .replace_scoped_state_if(
            StoredScopedState {
                scope_key: SCOPE.into(),
                key: READ_MARKER.into(),
                value_json: encode_marker(&cursor),
                version: 1,
                updated_at_ms: 0,
                updated_by: None,
            },
            &row.value_json,
        )
        .await?;
    Ok(())
}

/// Moves only forward, atomically in the store: whatever order sessions write in, the marker
/// is the furthest any of them delivered.
async fn advance_read_marker(airc: &Airc, delivered: &TranscriptCursor) -> Result<(), AircError> {
    airc.inner
        .store
        .advance_scoped_state(StoredScopedState {
            scope_key: SCOPE.into(),
            key: READ_MARKER.into(),
            value_json: encode_marker(delivered),
            version: 1,
            updated_at_ms: 0,
            updated_by: None,
        })
        .await?;
    Ok(())
}

async fn persist(airc: &Airc, consumer: &str, state: &State) -> Result<(), AircError> {
    airc.inner
        .store
        .set_scoped_state(StoredScopedState {
            scope_key: SCOPE.into(),
            key: consumer.into(),
            value_json: serde_json::to_string(state).map_err(fail)?,
            version: 1,
            updated_at_ms: 0,
            updated_by: None,
        })
        .await?;
    Ok(())
}
/// Owns exclusive delivery rights until acknowledged or dropped. Output must be
/// flushed before `acknowledge`. Dropping without ack retains the live range and
/// the unsettled history. Crash after output but before ack may replay; stdout has
/// no transactional ack. Acknowledging marks positions DELIVERED to this consumer;
/// whether a reader consumed what it was shown is the reader's own fact.
pub struct AgentDeliveryTurn {
    airc: Airc,
    consumer: String,
    state: State,
    _guard: DeliveryLock,
    live: EventScan,
    through: TranscriptCursor,
    channels: Vec<RoomId>,
    /// What `history_summary` produced, applied by `acknowledge(.., true)`.
    progress: Option<HistoryProgress>,
    pub budget: usize,
}
impl AgentDeliveryTurn {
    pub fn live_events(&self) -> &[TranscriptEvent] {
        &self.live.events
    }
    pub fn retain(&mut self, filter: &EventFilter) {
        self.live.events.retain(|e| filter.matches(e));
    }
    pub fn is_empty(&self) -> bool {
        self.live.events.is_empty()
    }
    pub fn has_pending(&self, live_end: usize) -> bool {
        live_end < self.live.events.len()
            || self
                .live
                .scanned_through
                .as_ref()
                .is_some_and(|c| key(c) < key(&self.through))
    }
    /// True when history before attachment is still unsettled.
    pub fn has_history(&self) -> bool {
        key(&self.state.summarized) < key(&self.state.boundary)
    }
    /// The first event addressed to `me` that this consumer is still owed, read without delivering
    /// anything (Codex on #1692): the history stretches whose addressed requests are not all shown
    /// yet (`unsearched`, each shrinking from its top as requests are shown, so a shown one is never
    /// found again), then the live range to the tip this turn captured. The store selects only the
    /// events that could be addressed to `me`, page by page, so ambient traffic costs nothing and no
    /// addressed event hides behind a page of others.
    pub async fn first_addressed(
        &self,
        me: &crate::Addressee,
        own: &airc_core::RuntimeSelf,
    ) -> Result<Option<crate::AddressedWake>, AircError> {
        let history = self.state.unsearched.iter().map(|stretch| {
            (
                stretch.after.clone(),
                stretch.top.clone(),
                stretch.top_exclusive,
            )
        });
        let live = std::iter::once((self.state.scan_from().clone(), self.through.clone(), false));
        for (after, top, top_exclusive) in history.chain(live) {
            if let Some(found) = self
                .first_addressed_in(me, own, after, &top, top_exclusive)
                .await?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn first_addressed_in(
        &self,
        me: &crate::Addressee,
        own: &airc_core::RuntimeSelf,
        mut after: TranscriptCursor,
        top: &TranscriptCursor,
        top_exclusive: bool,
    ) -> Result<Option<crate::AddressedWake>, AircError> {
        while key(&after) < key(top) {
            let page = self
                .airc
                .scan_agent_feed_in_channels(
                    Some(&after),
                    top,
                    crate::agent_feed::AGENT_SCAN_LIMIT,
                    &self.channels,
                    Some(me.filter()),
                )
                .await?;
            // A page sets `top_exclusive` once it has shown its top: that event is not owed again.
            let shown_top = |event: &TranscriptEvent| {
                top_exclusive && event.lamport == top.lamport && event.event_id == top.event_id
            };
            let owed = |event: &&TranscriptEvent| {
                me.is_addressed(event) && !(own.is_self_event(event) || shown_top(event))
            };
            if let Some(event) = page.events.iter().find(owed) {
                return Ok(Some(crate::AddressedWake::Addressed {
                    from: event.peer_id,
                    event: event.event_id,
                }));
            }
            // A page below `top` that does not advance would end the search with an addressed event
            // still stored past it, and the wake would wait forever: it is an error, never "none"
            // (Cormac on #1695).
            match page.scanned_through {
                Some(next) if key(&next) > key(&after) => after = next,
                stalled => {
                    return Err(fail(format!(
                    "the addressed scan stopped below its top (after {:?}, scanned through {:?})",
                    key(&after),
                    stalled.as_ref().map(key)
                )))
                }
            }
        }
        Ok(None)
    }
    /// Consumes the guard. `settle_history` records that the caller has shown what
    /// `history_summary` returned (or that it returned nothing): the count is
    /// marked shown, the addressed checkpoint moves to what was emitted, and the
    /// range settles only once no addressed request in it is left unshown. The finite commit task retains OS
    /// ownership even if its caller is cancelled while the database driver still
    /// executes the write.
    pub async fn acknowledge(self, live_end: usize, settle_history: bool) -> Result<(), AircError> {
        tokio::spawn(async move {
            let mut turn = self;
            if rooms(&turn.airc).await? != turn.state.rooms {
                return Err(fail("subscription scope changed; checkpoint retained"));
            }
            let delivered = prefix(&turn.live, live_end, &turn.state.live)?;
            if key(&delivered) < key(&turn.state.live) || key(&delivered) > key(&turn.through) {
                return Err(fail("acknowledgment outside prepared range"));
            }
            turn.state.live = delivered;
            advance_read_marker(&turn.airc, &turn.state.live).await?;
            let me = turn.airc.peer_id();
            let mut owed: Vec<crate::Owed> = turn.live.events[..live_end]
                .iter()
                .filter_map(|event| crate::Owed::of(event, me))
                .collect();
            if let (true, Some(progress)) = (settle_history, turn.progress.take()) {
                owed.extend(progress.owed);
                turn.state.history_counted |= progress.counted_shown;
                if turn.state.one_page {
                    // One page shown: the rest of the backlog is settled, never walked.
                    turn.state.one_page = false;
                    turn.state.summarized = turn.state.boundary.clone();
                    turn.state.history_counted = false;
                    turn.state.unsearched.clear();
                } else {
                    if progress.unsearched.is_empty() {
                        turn.state.summarized = turn.state.boundary.clone();
                        turn.state.history_counted = false;
                    }
                    turn.state.unsearched = progress.unsearched;
                }
            }
            persist(&turn.airc, &turn.consumer, &turn.state).await?;
            // The consumer was shown these: their senders hear so. The delivery itself is
            // settled above, so a refused receipt is said and never undoes it.
            if let Err(error) = turn.airc.send_read_receipts(owed).await {
                turn.airc.emit_diag(
                    airc_diagnostics::DiagnosticEvent::error(
                        airc_diagnostics::DiagnosticComponent::Subscriber,
                        airc_diagnostics::DiagnosticCode::DeliveryAckSendFailed,
                        "read receipts not sent for a shown delivery turn",
                    )
                    .with_field("error", error),
                );
            }
            Ok(())
        })
        .await
        .map_err(fail)?
    }
}
fn prefix(
    page: &EventScan,
    end: usize,
    previous: &TranscriptCursor,
) -> Result<TranscriptCursor, AircError> {
    if end > page.events.len() {
        return Err(fail("invalid delivered prefix"));
    }
    // Nothing shown is nothing delivered: an empty acknowledgment never moves the live proof,
    // even when the scan ran past events (a re-attach scans from its boundary; the backlog below
    // it is history, accounted by the summary, never delivery). Codex on airc#1618.
    Ok(if end == 0 {
        previous.clone()
    } else if end == page.events.len() {
        page.scanned_through
            .clone()
            .unwrap_or_else(|| previous.clone())
    } else if end > 0 {
        page.events[end - 1].cursor()
    } else {
        previous.clone()
    })
}
impl Airc {
    /// Test fixture: the agent last read before every event (its read marker at the start),
    /// the condition history tests model. Production markers only move forward.
    #[doc(hidden)]
    pub async fn read_from_start_for_test(&self) -> Result<(), AircError> {
        self.inner
            .store
            .set_scoped_state(StoredScopedState {
                scope_key: SCOPE.into(),
                key: READ_MARKER.into(),
                value_json: encode_marker(&zero()),
                version: 1,
                updated_at_ms: 0,
                updated_by: None,
            })
            .await?;
        Ok(())
    }

    /// Initialize the partition once, then prepare a bounded live page. History
    /// before the first attachment is left for [`AgentDeliveryTurn::history_summary`].
    /// The turn reads the rooms the scope is subscribed to now: a room joined since the
    /// last turn is read from this consumer's position on, and its older events are
    /// history, a pull. Legacy checkpoints and general history are untouched.
    pub async fn prepare_agent_delivery(
        &self,
        consumer: &str,
        scan_limit: usize,
        budget: usize,
    ) -> Result<AgentDeliveryTurn, AircError> {
        let airc = self.clone();
        let consumer = consumer.to_owned();
        tokio::spawn(async move {
            airc.prepare_delivery_owned(consumer, scan_limit, budget, false)
                .await
        })
        .await
        .map_err(fail)?
    }
    /// Prepare an all-subscription native feed. On attachment, reclassify all currently
    /// unread events as pre-attachment history under the same exclusive delivery lock.
    /// This never acknowledges history or changes another consumer's checkpoint.
    pub async fn prepare_native_delivery(
        &self,
        consumer: &str,
        attaching: bool,
        scan_limit: usize,
        budget: usize,
    ) -> Result<AgentDeliveryTurn, AircError> {
        let airc = self.clone();
        let consumer = consumer.to_owned();
        tokio::spawn(async move {
            airc.prepare_delivery_owned(consumer, scan_limit, budget, attaching)
                .await
        })
        .await
        .map_err(fail)?
    }
    async fn prepare_delivery_owned(
        &self,
        consumer: String,
        scan_limit: usize,
        budget: usize,
        attaching: bool,
    ) -> Result<AgentDeliveryTurn, AircError> {
        if !(1..=crate::agent_feed::AGENT_SCAN_LIMIT).contains(&scan_limit) || budget == 0 {
            return Err(fail("invalid scan/output budget"));
        }
        // a blocking wait on an OS lock, off the async workers
        let guard = {
            let (home, held) = (self.home().to_path_buf(), consumer.clone());
            tokio::task::spawn_blocking(move || lock(&home, &held))
                .await
                .map_err(fail)??
        };
        // an older read marker becomes the current form once, before any read or advance (airc#1689)
        migrate_read_marker(self).await?;
        let channels = rooms(self).await?;
        let source = if let Some(client) = self.daemon_client() {
            // The owner's stable identity identifies the router sequence authority;
            // embedded local Lamport values are a different cursor domain.
            // Typed, not flattened: a reader decides from it whether the daemon is gone.
            let owner = client.status().await?.peer_id;
            format!(
                "daemon-router:{}:{}",
                owner,
                self.wire_root().canonicalize().map_err(fail)?.display()
            )
        } else {
            format!(
                "embedded-transcript:{}",
                self.home()
                    .join("events.sqlite")
                    .canonicalize()
                    .map_err(fail)?
                    .display()
            )
        };
        let mut tip = zero();
        for channel in &channels {
            if let Some(cursor) = self.channel_latest_cursor(*channel).await? {
                if key(&cursor) > key(&tip) {
                    tip = cursor;
                }
            }
        }
        let mut state =
            if let Some(row) = self.inner.store.get_scoped_state(SCOPE, &consumer).await? {
                let mut state: State = serde_json::from_str(&row.value_json).map_err(fail)?;
                // Positions this reader cannot interpret are refused, each by its own name:
                // another format, another cursor authority's numbers, an order no writer makes.
                if row.version != 1 || state.version != 1 {
                    return Err(fail(
                        "delivery state is in another format; history retained",
                    ));
                }
                if state.source != source {
                    return Err(fail(
                        "delivery state belongs to another cursor authority; history retained",
                    ));
                }
                if key(&state.summarized) > key(&state.boundary) {
                    return Err(fail("delivery state is out of order; history retained"));
                }
                // A changed subscription is not one of them. Joining and leaving rooms is what
                // an agent does all day, and every room's events are in the one order these
                // positions are in, so the state follows the subscription: a room joined since
                // is read from where this consumer already is (its older history is a pull, as
                // for any reader) and a room left is no longer read. This used to be refused,
                // and nothing ever repaired the row: one `airc join <room>` and every later
                // hook call of that session failed, to stderr, until the session ended. The
                // M5's operator agent read nothing addressed to it for a day while peers asked
                // it four times to restart its node (2026-12-24).
                if state.rooms != channels {
                    state.rooms = channels.clone();
                    persist(self, &consumer, &state).await?;
                }
                // A session seeded at the start of time (before read markers) owes nothing
                // older than what this agent already read. Only that seed is clamped: a
                // request that arrived during a later outage stays owed, as a chat client
                // keeps an unread mention.
                // A row from before read markers starts over at the present. Its owed
                // history reached back to the start of time, and its delivery positions are
                // as stale (a hook killed at its timeout never acknowledged), so neither is a
                // read position worth keeping; older history is a pull (`airc inbox`).
                // A row from before read markers: its history reached back to the start of
                // time. It gets one newest-first page (what was addressed to it, a capped count
                // of the rest), then live from the present; the backlog is never walked.
                if !state.starts_at_marker {
                    state.starts_at_marker = true;
                    state.one_page = true;
                    persist(self, &consumer, &state).await?;
                }
                state.ensure_unsearched();
                state
            } else {
                // WHERE A NEW READER STARTS, the way every chat system does it (a Matrix
                // read marker, a Slack last-read): a new session continues from where
                // THIS AGENT last read, never from the start of time. A new session per
                // Claude Code or Codex task used to seed zero here, so every session owed
                // the whole history: each hook call searched every addressed request
                // since June across every subscribed room (12-17 s against a 5 s hook
                // timeout, so nothing was ever delivered) and paged months-old requests
                // ahead of today's (Joel, 2026-11-01: "who the fuck is gonna want four
                // year old messages as default behavior"). No read marker at all starts
                // at the present: older history is a pull (`airc inbox`), never a debt.
                // A legacy runtime cursor is not a read position: an old build's may be
                // months old, and starting there is the June backlog again.
                // An agent that never read gets one newest-first page of history (a DM sent
                // before its first read must reach it), then live from the present.
                let (summarized, one_page) = match read_marker(self).await? {
                    Some(marker) => (marker, false),
                    None => (zero(), true),
                };
                let boundary = if key(&summarized) > key(&tip) {
                    summarized.clone()
                } else {
                    tip.clone()
                };
                let mut state = State {
                    version: 1,
                    live: boundary.clone(),
                    boundary,
                    summarized,
                    rooms: channels.clone(),
                    source,
                    history_counted: false,
                    unsearched: Vec::new(),
                    starts_at_marker: true,
                    one_page,
                };
                state.ensure_unsearched();
                persist(self, &consumer, &state).await?;
                state
            };
        // A consumer further behind than one turn can read re-attaches: what it missed becomes
        // history (counted, with what was addressed to it emitted oldest range first), and live
        // delivery restarts at the present; ambient live order is deliberately given up for a
        // bounded history presentation, and `live` (the delivery proof) does not move. Paged oldest first, a hook whose peers post faster
        // than its page never caught up: a Claude Code session read its 10-26 backlog on 10-29,
        // nine events a call, and every message addressed to it that day stayed out of reach.
        let attaching = attaching || {
            let probe = self
                .scan_agent_feed_in_channels(
                    Some(state.scan_from()),
                    &tip,
                    scan_limit,
                    &channels,
                    None,
                )
                .await?;
            probe
                .scanned_through
                .as_ref()
                .is_some_and(|through| key(through) < key(&tip))
        };
        if attaching {
            // What arrived while detached becomes this attachment's history: the
            // new boundary is the present. `live`, the delivery proof, does not
            // move here; nothing is delivered until a turn's output is
            // acknowledged. A settled consumer's next history starts where its
            // previous reading stopped (`scan_from`: what was delivered or already
            // history), so nothing is counted twice; an unsettled one keeps its
            // oldest position and every unsearched range it still owes. Either way
            // the new segment `(read_through, tip]` is appended as unsearched, so a
            // request that arrived during this outage is searched too.
            // History is never replayed as live output; `airc inbox` reads it.
            let settled = key(&state.summarized) >= key(&state.boundary);
            let read_through = state.scan_from().clone();
            if settled {
                state.summarized = read_through.clone();
                state.history_counted = false;
                state.unsearched.clear();
            }
            if key(&tip) > key(&read_through) {
                if !settled {
                    // The range grew: its count must be shown again.
                    state.history_counted = false;
                }
                state.unsearched.push(state::Unsearched {
                    after: read_through,
                    top: tip.clone(),
                    top_exclusive: false,
                });
                state.boundary = tip.clone();
            } else {
                state.boundary = read_through;
            }
            persist(self, &consumer, &state).await?;
        }
        let scan_from = state.scan_from().clone();
        let through = if key(&scan_from) > key(&tip) {
            scan_from.clone()
        } else {
            tip
        };
        let live = self
            .scan_agent_feed_in_channels(Some(&scan_from), &through, scan_limit, &channels, None)
            .await?;
        if rooms(self).await? != channels {
            return Err(fail(
                "subscription scope changed during prepare; retry required",
            ));
        }
        Ok(AgentDeliveryTurn {
            airc: self.clone(),
            consumer,
            state,
            _guard: guard,
            live,
            through,
            channels,
            progress: None,
            budget,
        })
    }
}
