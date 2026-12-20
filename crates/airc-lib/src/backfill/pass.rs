//! One peer's catch-up pass: every subscribed channel's [`Coverage`] map is
//! read from the store, advanced one page per turn, and written back after each
//! page this node durably ingested.
//!
//! A turn asks the responder's newest end once (the head page), then the map's
//! open holes, alternating the newest and the oldest. Channels take turns round
//! robin, so one busy room cannot hold the others back, and one page is in
//! flight per peer, which is the bound on load. The pass ends when no channel
//! has an open hole, or when the session does: a page that fails writes
//! nothing, so the same page is asked again by the next pass, after a
//! reconnect or a restart alike.
//!
//! The maps and the history generation live in the store that holds this
//! owner's transcript ([`InboundFrameSink::history_store`]) and nowhere else:
//! a replaced transcript takes its claims of coverage with it, and answers
//! other nodes under a new generation.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use airc_core::{PeerId, RoomId};
use airc_store::{EventStore, StoredScopedState};

use super::coverage::{Coverage, HeadOutcome, Walked};
use super::{BackfillRequest, BACKFILL_LOOKBACK_MS, BACKFILL_PAGE};
use crate::error::AircError;
use crate::router_bridge::{InboundDeliveryVerdict, InboundFrameSink};
use crate::Airc;

/// The stored form's version. A row of another version is not read: the map
/// then starts as a first contact, which claims less and fetches again.
const COVERAGE_FORMAT: u32 = 2;

/// Scope of this owner's own backfill facts in the transcript's store.
const OWN_SCOPE: &str = "backfill";
const HISTORY_GENERATION_KEY: &str = "history-generation";

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredCoverage {
    format: u32,
    map: Coverage,
}

fn scope_of(responder: PeerId) -> String {
    format!("backfill:{responder}")
}

fn now_ms() -> Result<u64, AircError> {
    crate::time::now_ms().map_err(|error| AircError::Transport(format!("clock: {error}")))
}

fn history_store(sink: &dyn InboundFrameSink) -> Result<Arc<dyn EventStore>, AircError> {
    sink.history_store().ok_or_else(|| {
        AircError::Transport("backfill owner history store is unavailable".to_string())
    })
}

/// The generation of this owner's history: minted once in the store that holds
/// the transcript. Two first readers race through one monotonic register, so
/// both read back the same value.
pub(super) async fn history_generation(
    sink: &dyn InboundFrameSink,
) -> Result<uuid::Uuid, AircError> {
    let store = history_store(sink)?;
    for mint in [false, true] {
        if mint {
            store
                .advance_scoped_state(StoredScopedState {
                    scope_key: OWN_SCOPE.to_string(),
                    key: HISTORY_GENERATION_KEY.to_string(),
                    value_json: format!("\"{}\"", uuid::Uuid::new_v4()),
                    version: 1,
                    updated_at_ms: now_ms()? as i64,
                    updated_by: None,
                })
                .await
                .map_err(AircError::from)?;
        }
        let row = store
            .get_scoped_state(OWN_SCOPE, HISTORY_GENERATION_KEY)
            .await
            .map_err(AircError::from)?;
        if let Some(row) = row {
            return serde_json::from_str::<uuid::Uuid>(&row.value_json).map_err(|error| {
                AircError::Crypto(format!("history generation is unreadable: {error}"))
            });
        }
    }
    Err(AircError::Transport(
        "history generation was not stored".to_string(),
    ))
}

/// Where a reopen request stands against the stored record.
pub(crate) enum ReopenStanding {
    /// Answered from the record as it is.
    Settled(super::BackfillReopen),
    /// The record, bound to `history`, does not ask that far yet.
    Unapplied { history: Option<uuid::Uuid> },
    /// An earlier repair was voided when the peer's history was replaced by
    /// `history`. `unapplied`: this request would still lower the new record.
    RepairVoid {
        history: Option<uuid::Uuid>,
        unapplied: bool,
        holes: usize,
    },
}

/// How a pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassEnd {
    /// Every room was asked until it had nothing open, or failed on its own.
    Walked,
    /// No session carries requests to the peer: every room still pending waits
    /// together for the next one (a transport coming up, or an addressed
    /// session being installed), which starts the next pass.
    Suspended,
    /// The peer held a route and a session and did not answer a page in time.
    /// The flags that said it was ready are still set, so they are not
    /// evidence: the pass waits until this peer is heard from again, past the
    /// evidence count read immediately before the unanswered page was sent.
    Silent { heard_before: u64 },
}

/// One channel's place in the pass.
struct ChannelPass {
    channel: RoomId,
    room: Option<crate::Room>,
    map: Coverage,
    /// The stored row's write counter; each write is one past the last.
    version: i64,
    head_asked: bool,
    delivered: usize,
}

/// What a turn asks for.
enum Ask {
    Head,
    Hole(usize),
}

async fn read_coverage(
    store: &dyn EventStore,
    responder: PeerId,
    channel: RoomId,
) -> Result<(Coverage, i64), AircError> {
    let row = store
        .get_scoped_state(&scope_of(responder), &channel.to_string())
        .await
        .map_err(AircError::from)?;
    let Some(row) = row else {
        return Ok((Coverage::default(), 0));
    };
    match serde_json::from_str::<StoredCoverage>(&row.value_json) {
        Ok(stored) if stored.format == COVERAGE_FORMAT => Ok((stored.map, row.version)),
        Ok(_) | Err(_) => {
            tracing::warn!(
                target: "airc::backfill",
                %responder,
                %channel,
                "stored coverage is not this build's form; starting as a first contact"
            );
            Ok((Coverage::default(), row.version))
        }
    }
}

impl Airc {
    /// The stored map of what this owner has walked of `responder`'s history of
    /// `channel`.
    pub async fn backfill_coverage(
        &self,
        responder: PeerId,
        channel: RoomId,
    ) -> Result<Coverage, AircError> {
        let sink = self.inbound_frame_sink().ok_or_else(|| {
            AircError::Transport("backfill owner history is unavailable".to_string())
        })?;
        let store = history_store(sink.as_ref())?;
        Ok(read_coverage(store.as_ref(), responder, channel).await?.0)
    }

    async fn store_backfill_coverage(
        &self,
        store: &dyn EventStore,
        responder: PeerId,
        progress: &mut ChannelPass,
    ) -> Result<(), AircError> {
        let value_json = serde_json::to_string(&StoredCoverage {
            format: COVERAGE_FORMAT,
            map: progress.map.clone(), // cold: one small map per ingested page
        })
        .map_err(|error| AircError::Crypto(format!("backfill coverage encode: {error}")))?;
        let version = progress.version + 1;
        store
            .set_scoped_state(StoredScopedState {
                scope_key: scope_of(responder),
                key: progress.channel.to_string(),
                value_json,
                version,
                updated_at_ms: now_ms()? as i64,
                updated_by: Some(self.peer_id().to_string()),
            })
            .await
            .map_err(AircError::from)?;
        // Counted only once written: a failed write leaves the row's counter.
        progress.version = version;
        Ok(())
    }

    /// Apply the reopen requests waiting for this peer's owner: to the maps
    /// this pass holds, or to the stored row of a room the pass already
    /// finished, which then rejoins the pass. Each batch is checked against the
    /// rooms this owner is bound to NOW: a room unbound since it was asked is
    /// neither fetched nor rewritten. A request that could not be applied is
    /// deferred to the owner's next pass and its room leaves this pass, so a
    /// store that keeps failing cannot hand the pass its own request again and
    /// no room proceeds from a state the request should have changed.
    async fn apply_reopens(
        &self,
        sink: &dyn InboundFrameSink,
        store: &dyn EventStore,
        peer: PeerId,
        pending: &mut VecDeque<ChannelPass>,
        reopens: &super::Reopens,
    ) {
        let asked = reopens.take(peer);
        if asked.is_empty() {
            return;
        }
        let bound = match sink.backfill_channels().await {
            Ok(bound) => bound,
            Err(error) => {
                tracing::warn!(target: "airc::backfill", %peer, %error, "reopens deferred: owner room bindings unavailable");
                for (channel, request) in asked {
                    pending.retain(|progress| progress.channel != channel);
                    reopens.defer(peer, channel, request);
                }
                return;
            }
        };
        // Rooms asked against a history their map is no longer bound to. Marked
        // after every current request of this batch is applied, so a current
        // request neither hides the stale one nor is hidden by it.
        let mut stale = Vec::new();
        for (channel, request) in asked {
            let since_ms = request.since_ms;
            let held = pending
                .iter()
                .position(|progress| progress.channel == channel)
                .and_then(|index| pending.remove(index));
            if !bound.contains(&channel) {
                tracing::info!(target: "airc::backfill", %peer, %channel, "reopen dropped: this owner is no longer bound to the room");
                continue;
            }
            let mut progress = match held {
                Some(progress) => progress,
                None => match read_coverage(store, peer, channel).await {
                    Ok((map, version)) if version > 0 => ChannelPass {
                        channel,
                        room: None,
                        map,
                        version,
                        head_asked: false,
                        delivered: 0,
                    },
                    Ok(_) => continue, // never walked: nothing recorded to reopen
                    Err(error) => {
                        tracing::warn!(target: "airc::backfill", %peer, %channel, %error, "reopen deferred: coverage unreadable");
                        reopens.defer(peer, channel, request);
                        continue;
                    }
                },
            };
            // The grant belongs to the history it was asked against. A map now
            // bound to another one is not repaired by it: it records that, so
            // the caller is told to ask again, and walks on as it stands.
            if progress.map.history() != request.history {
                tracing::warn!(target: "airc::backfill", %peer, %channel, "reopen not applied: the peer answers from another history generation than the one it was asked against");
                stale.push(channel);
                pending.push_back(progress);
                continue;
            }
            if progress.map.reopen(since_ms) > 0 {
                if let Err(error) = self
                    .store_backfill_coverage(store, peer, &mut progress)
                    .await
                {
                    tracing::warn!(target: "airc::backfill", %peer, %channel, %error, "reopen deferred: not stored; the room leaves this pass");
                    reopens.defer(peer, channel, request);
                    continue;
                }
            }
            pending.push_back(progress);
        }
        for channel in stale {
            let Some(index) = pending
                .iter()
                .position(|progress| progress.channel == channel)
            else {
                continue;
            };
            if pending[index].map.repair_void() {
                continue;
            }
            pending[index].map.void_repair();
            let mut progress = pending.remove(index);
            if let Some(progress) = progress.as_mut() {
                if let Err(error) = self.store_backfill_coverage(store, peer, progress).await {
                    // The room leaves this pass; the voided request is not
                    // asked again, and the stored map still lacks the mark.
                    tracing::warn!(target: "airc::backfill", %peer, %channel, %error, "a voided repair could not be recorded; the room leaves this pass");
                    continue;
                }
            }
            if let Some(progress) = progress {
                pending.push_back(progress);
            }
        }
    }

    /// Where a reopen of `channel` down to `since_ms` stands against the stored
    /// record, without changing it: the pass owner is the one writer.
    pub(crate) async fn backfill_reopen_standing(
        &self,
        responder: PeerId,
        channel: RoomId,
        since_ms: super::reopen::Floor,
    ) -> Result<ReopenStanding, AircError> {
        use super::BackfillReopen;
        let settled = |standing| Ok(ReopenStanding::Settled(standing));
        let Some(sink) = self.inbound_frame_sink() else {
            return settled(BackfillReopen::NoHistory);
        };
        let Ok(store) = history_store(sink.as_ref()) else {
            return settled(BackfillReopen::NoHistory);
        };
        let bound = sink.backfill_channels().await.map_err(|error| {
            AircError::Transport(format!("owner room bindings unavailable: {error}"))
        })?;
        if !bound.contains(&channel) {
            return settled(BackfillReopen::UnknownRoom);
        }
        let (mut map, version) = read_coverage(store.as_ref(), responder, channel).await?;
        if version == 0 {
            return settled(BackfillReopen::NoCoverage);
        }
        let (history, repair_void) = (map.history(), map.repair_void());
        let unapplied = map.reopen(since_ms) > 0;
        let holes = map.holes().iter().filter(|hole| !hole.dormant).count();
        Ok(match (repair_void, unapplied) {
            (true, _) => ReopenStanding::RepairVoid {
                history,
                unapplied,
                holes,
            },
            (false, true) => ReopenStanding::Unapplied { history },
            (false, false) => ReopenStanding::Settled(BackfillReopen::Reopened { holes }),
        })
    }

    /// Whether requests can reach `peer` right now: a transport route and an
    /// installed addressed session. A pass walks only while both hold; without
    /// them every room's page would wait out its own deadline in turn (the
    /// 5090, 2026-12-20: 90 such waits in 15 minutes for three peers).
    async fn backfill_session_ready(&self, peer: PeerId) -> bool {
        self.has_addressed_session(peer) && self.peer_route(peer).await.is_some()
    }

    /// One page of one channel. `Ok(true)` when the channel has nothing left to
    /// ask in this pass.
    async fn backfill_turn(
        &self,
        peer: PeerId,
        progress: &mut ChannelPass,
        sink: &dyn InboundFrameSink,
        store: &dyn EventStore,
        first_contact_floor_ms: u64,
        reply_within: Duration,
    ) -> Result<bool, AircError> {
        let ask = if !progress.head_asked {
            Ask::Head
        } else {
            match progress.map.next_hole() {
                Some(index) => Ask::Hole(index),
                None => return Ok(true),
            }
        };
        // The newest end is asked above what is held; with nothing held it is a
        // first contact and stops at the floor. A stretch is asked between its
        // own edges, under its own floor (only a first-contact stretch has one).
        let (before, after, since_ms) = match ask {
            Ask::Head => {
                let head = progress.map.head();
                (None, head, head.is_none().then_some(first_contact_floor_ms))
            }
            Ask::Hole(index) => {
                let hole = &progress.map.holes()[index];
                (Some(hole.before), hole.after, hole.floor_ms)
            }
        };
        if progress.room.is_none() {
            progress.room = Some(self.backfill_dispatch_room(progress.channel).await?);
        }
        let room = progress.room.as_ref().ok_or_else(|| {
            AircError::Transport("backfill dispatch room is unavailable".to_string())
        })?;
        // `request_backfill_page` refuses a reply whose positions disagree with
        // each other, before any frame of it is ingested.
        let response = self
            .request_backfill_page(
                peer,
                room,
                BackfillRequest {
                    channel: progress.channel,
                    since: None,
                    limit: BACKFILL_PAGE,
                    since_ms,
                    until_ms: None,
                    cursor_paging: true,
                    before,
                    after,
                    coverage: true,
                },
                reply_within,
            )
            .await?;
        let history = response.history.ok_or_else(|| {
            AircError::Transport("backfill reply names no history generation".to_string())
        })?;
        for frame in &response.frames {
            match sink.deliver(frame).await {
                InboundDeliveryVerdict::Delivered
                | InboundDeliveryVerdict::DeliveredRemapped(_) => progress.delivered += 1,
                InboundDeliveryVerdict::UnknownChannel => {
                    return Err(AircError::Transport(format!(
                        "backfill page not ingested after {} frames: local channel is unbound",
                        progress.delivered
                    )));
                }
                InboundDeliveryVerdict::Failed(error) => {
                    return Err(AircError::Transport(format!(
                        "backfill page not ingested after {} frames: {error}",
                        progress.delivered
                    )));
                }
            }
        }
        // Every frame of the page is in this node's durable transcript: only now
        // may the map say so.
        if progress.map.bind(history) {
            tracing::warn!(
                target: "airc::backfill",
                %peer,
                channel = %progress.channel,
                "the responder answers from another history generation; coverage restarted"
            );
            // The positions this page was asked with belong to the old history:
            // record nothing from it and ask the new history's newest end.
            progress.head_asked = false;
            self.store_backfill_coverage(store, peer, progress).await?;
            return Ok(false);
        }
        let walked = Walked {
            newest: response.newest,
            next_before: if response.truncated {
                response.next_before
            } else {
                None
            },
            floor: response.floor,
        };
        match ask {
            Ask::Head => {
                progress.head_asked = true;
                match progress.map.head_walked(&walked, first_contact_floor_ms) {
                    HeadOutcome::Current => {}
                    HeadOutcome::Advanced => {
                        self.store_backfill_coverage(store, peer, progress).await?
                    }
                    HeadOutcome::Reset => {
                        tracing::warn!(
                            target: "airc::backfill",
                            %peer,
                            channel = %progress.channel,
                            "the responder's newest position is behind the recorded one; coverage restarted"
                        );
                        self.store_backfill_coverage(store, peer, progress).await?;
                    }
                }
            }
            Ask::Hole(index) => {
                progress.map.hole_walked(index, &walked);
                self.store_backfill_coverage(store, peer, progress).await?;
            }
        }
        Ok(progress.map.next_hole().is_none())
    }

    /// On an authenticated connection, bring this node's record of `peer`'s
    /// history forward on every subscribed channel: the newest end first, then
    /// every stretch still open from earlier passes.
    /// Never fails the caller: a peer that cannot answer is logged, and what it
    /// did not answer stays open in the map.
    pub(crate) async fn backfill_all_from_peer(
        &self,
        peer: PeerId,
        reply_within: Duration,
        heard: &tokio::sync::watch::Receiver<u64>,
        reopens: &super::Reopens,
    ) -> PassEnd {
        let Some(sink) = self.inbound_frame_sink() else {
            tracing::warn!(target: "airc::backfill", %peer, "backfill skipped: no owner history boundary");
            return PassEnd::Walked;
        };
        let store = match history_store(sink.as_ref()) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(target: "airc::backfill", %peer, %error, "backfill skipped");
                return PassEnd::Walked;
            }
        };
        let channels = match sink.backfill_channels().await {
            Ok(channels) => channels,
            Err(error) => {
                tracing::warn!(target: "airc::backfill", %peer, %error, "backfill skipped: owner room bindings unavailable");
                return PassEnd::Walked;
            }
        };
        let first_contact_floor_ms = match now_ms() {
            Ok(now_ms) => now_ms.saturating_sub(BACKFILL_LOOKBACK_MS),
            Err(error) => {
                tracing::warn!(target: "airc::backfill", %peer, %error, "backfill skipped");
                return PassEnd::Walked;
            }
        };
        let mut pending = VecDeque::with_capacity(channels.len());
        for channel in channels {
            match read_coverage(store.as_ref(), peer, channel).await {
                Ok((map, version)) => pending.push_back(ChannelPass {
                    channel,
                    room: None,
                    map,
                    version,
                    head_asked: false,
                    delivered: 0,
                }),
                Err(error) => tracing::warn!(
                    target: "airc::backfill",
                    %peer,
                    %channel,
                    %error,
                    "backfill skipped for a channel: its coverage could not be read"
                ),
            }
        }
        // Reopens are stored before anything is asked of the peer, so one asked
        // while the peer is away is durable from here on. What an earlier pass
        // could not apply is asked again here, once per pass.
        reopens.pass_begins(peer);
        self.apply_reopens(sink.as_ref(), store.as_ref(), peer, &mut pending, reopens)
            .await;
        // One handshake for the whole pass, owned by the addressed sender; the
        // rooms do not each open their own.
        let handshake_by = tokio::time::Instant::now() + reply_within;
        if let Err(error) = self.addressed_session(peer, handshake_by).await {
            tracing::info!(
                target: "airc::backfill",
                %peer,
                %error,
                rooms = pending.len(),
                "no addressed session with the peer; its rooms wait for one"
            );
            return PassEnd::Suspended;
        }
        loop {
            // Between pages: this owner is the only writer of these rows, so a
            // reopen lands on the map the next page continues from.
            self.apply_reopens(sink.as_ref(), store.as_ref(), peer, &mut pending, reopens)
                .await;
            let Some(mut progress) = pending.pop_front() else {
                break;
            };
            // Read before the page is sent: anything heard from the peer after
            // this, a late answer included, is newer than the silence.
            let heard_before = *heard.borrow();
            if !self.backfill_session_ready(peer).await {
                tracing::info!(
                    target: "airc::backfill",
                    %peer,
                    rooms = pending.len() + 1,
                    "the session ended; every room of this peer waits for the next one"
                );
                return PassEnd::Suspended;
            }
            let channel = progress.channel;
            match self
                .backfill_turn(
                    peer,
                    &mut progress,
                    sink.as_ref(),
                    store.as_ref(),
                    first_contact_floor_ms,
                    reply_within,
                )
                .await
            {
                Ok(false) => pending.push_back(progress),
                Ok(true) => tracing::info!(
                    target: "airc::backfill",
                    %peer,
                    %channel,
                    delivered = progress.delivered,
                    unknown_below_floor = progress.map.holes().len(),
                    "backfill reached every open stretch of this channel"
                ),
                // No reply at all is the peer's failure, not this room's: the
                // rooms still pending would each wait out the same silence.
                Err(AircError::CommandDeadline { .. }) => {
                    tracing::warn!(
                        target: "airc::backfill",
                        %peer,
                        %channel,
                        rooms = pending.len() + 1,
                        "the peer did not answer a page; its rooms wait for a new session"
                    );
                    return PassEnd::Silent { heard_before };
                }
                Err(error) => tracing::warn!(
                    target: "airc::backfill",
                    %peer,
                    %channel,
                    %error,
                    open = progress.map.holes().len(),
                    "backfill did not complete; the unwalked stretches stay recorded"
                ),
            }
        }
        PassEnd::Walked
    }
}
