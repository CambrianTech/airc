//! History before attachment: the store's count, and the turn that composes it
//! with the addressed pages.

use airc_core::TranscriptEvent;

use super::addressed::AddressedWindow;
use super::state::Unsearched;
use super::AgentDeliveryTurn;
use crate::AircError;

/// What a turn found between a consumer's settled position and its attachment.
/// Room history is counted by the store, never replayed; a request addressed to
/// this identity is never reduced to the count (card ba22c72c, and the
/// DeliverySelection contract that an authorized direct request is never
/// filtered out).
#[derive(Clone, Debug, PartialEq)]
pub struct HistorySummary {
    /// Matching events in the range, with their oldest and newest times; shown
    /// once per range (`None` on later turns that only page addressed requests).
    pub counted: Option<airc_core::HistoryCount>,
    /// One reader page of the events addressed to this identity, newest first.
    pub addressed: Vec<TranscriptEvent>,
    /// Addressed events already found beyond that page; later turns emit them.
    pub more_addressed: usize,
    /// Whether this page finishes the range: no addressed request is left
    /// unshown. While false, the history stays unsettled and later turns page on.
    pub addressed_complete: bool,
}

/// How far one summary turn got: whether it showed the count, and the
/// unsearched ranges left once its addressed page is emitted.
#[derive(Clone)]
pub(super) struct HistoryProgress {
    pub(super) counted_shown: bool,
    /// The unsearched ranges once this turn's page is emitted; empty: settle.
    pub(super) unsearched: Vec<Unsearched>,
    /// The receipts the events this summary hands out are owed (card bc947b16), sent once the
    /// caller says it showed them.
    pub(super) owed: Vec<crate::Owed>,
}
impl AgentDeliveryTurn {
    /// One turn of the unsettled pre-attachment history. The ambient count is
    /// the store's (headers only, no event read) and is shown once per range;
    /// no other event of the range is replayed (card b8132290: an attach that
    /// opened on the newest page replayed peers' DMs and identity cards);
    /// addressed requests are paged newest first by [`Self::addressed_history`]
    /// until every one is emitted, and only then does the range settle.
    /// `own_sends` is the ONE self-echo rule, applied to the count (translated by
    /// the store) and to the page. `None` when this turn has nothing to show;
    /// `acknowledge(.., true)` records the turn's progress either way.
    pub async fn history_summary(
        &mut self,
        count_filter: airc_core::HeaderFilter,
        own_sends: Option<&airc_core::RuntimeSelf>,
        keep: impl Fn(&TranscriptEvent) -> bool,
        me: &crate::Addressee,
        window: AddressedWindow,
    ) -> Result<Option<HistorySummary>, AircError> {
        self.progress = None;
        if !self.has_history() {
            return Ok(None);
        }
        let counted = if self.state.history_counted {
            None
        } else {
            let count = self
                .airc
                .count_agent_feed_in_channels(
                    &self.state.summarized,
                    &self.state.boundary,
                    &self.channels,
                    count_filter,
                    own_sends,
                )
                .await?;
            (count.count > 0).then_some(count)
        };
        let shown = |e: &TranscriptEvent| keep(e) && !own_sends.is_some_and(|r| r.is_self_event(e));
        let page = self.addressed_history(shown, me, window).await?;
        let addressed_complete = page.unsearched.is_empty();
        self.progress = Some(HistoryProgress {
            counted_shown: !self.state.history_counted,
            unsearched: page.unsearched,
            owed: recent
                .iter()
                .chain(&page.shown)
                .filter_map(|event| crate::Owed::of(event, me.peer()))
                .collect(),
        });
        if counted.is_none() && page.shown.is_empty() {
            return Ok(None);
        }
        Ok(Some(HistorySummary {
            counted,
            addressed: page.shown,
            more_addressed: page.more,
            addressed_complete,
        }))
    }
}
