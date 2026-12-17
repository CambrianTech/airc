//! The one page an attach that starts in the past earns before its live stream (Joel, 2026-10-06:
//! replaying more down a stream "should be impossible"). Older history is paged backward on demand
//! with `Inbox { before }`.
//!
//! The store picks the page: the newest [`ATTACH_PAGE`] events after the bookmark that the
//! consumer's filter admits, and a count of the rest. The previous walk read whole rows 256 at a
//! time and filtered them here, so a consumer whose bookmark was already current still paid for 256
//! payloads. On the M5 on 2026-12-17 at 15:04Z one core restart re-attached its rooms that way: 113
//! such reads, 316 s of query time in one minute, with the pool's other readers queued behind them
//! for up to 10 s each.

use std::sync::Arc;

use airc_bus::envelope::{Cursor, DeliveryClass, Envelope};
use airc_bus::{Filter, HistoryRange};
use airc_core::{HistoryMatch, RoomId, Settlement};
use airc_ipc::response::Response;

use crate::state::DaemonState;

/// How many events the page carries, whatever the request asks.
const ATTACH_PAGE: usize = 10;

/// The newest events the consumer's filter admits after its bookmark, oldest first; how many more
/// it left out; and the tip the page was read at, so the live stream never writes an event twice.
pub(crate) struct AttachPage {
    pub(crate) events: Vec<Arc<Envelope>>,
    skipped: u64,
    /// `skipped` is a lower bound: the store stopped counting at its cap, or is still indexing.
    skipped_at_least: bool,
    pub(crate) through: Option<Cursor>,
}

impl AttachPage {
    /// Read `channel`'s page at its current tip.
    pub(crate) async fn read(
        state: &DaemonState,
        channel: RoomId,
        filter: &Filter,
        bookmark: Option<Cursor>,
    ) -> airc_bus::Result<Self> {
        let through = state.router.durable_tip(channel).await?;
        let nothing = Self {
            events: Vec::new(),
            skipped: 0,
            skipped_at_least: false,
            through,
        };
        let Some(tip) = through else {
            return Ok(nothing); // the room has no history
        };
        let wants_history = filter
            .delivery
            .as_ref()
            .is_none_or(|classes| classes.contains(&DeliveryClass::Durable));
        if !wants_history || bookmark.is_some_and(|read| !tip.is_after(&read)) {
            return Ok(nothing);
        }
        let range = match bookmark {
            Some(read) => HistoryRange::new(channel, read, tip),
            None => HistoryRange::from_start(channel, tip),
        }
        .of_kinds(filter.kinds.as_deref());
        let page = state
            .router
            .matching_history(
                range,
                HistoryMatch::headers(&filter.headers),
                ATTACH_PAGE,
                true,
            )
            .await?;
        let settled = page.settlement == Settlement::Settled;
        if settled && page.rows.len() < ATTACH_PAGE {
            return Ok(Self {
                events: page.rows, // the page holds them all: nothing to count
                ..nothing
            });
        }
        let count = state
            .router
            .count_matching(range, &filter.headers, None)
            .await?;
        Ok(Self {
            skipped: count.count.saturating_sub(page.rows.len() as u64),
            skipped_at_least: count.more || count.settlement != Settlement::Settled,
            events: page.rows,
            through,
        })
    }

    /// The summary frame: written whenever the page left something out (the
    /// consumer must know there is more to page back), or when the consumer
    /// persists cursors and the page delivered anything. `channel` names the
    /// room on a set attach, where one stream carries several.
    pub(crate) fn summary(&self, heartbeat: bool, channel: Option<RoomId>) -> Option<Response> {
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
