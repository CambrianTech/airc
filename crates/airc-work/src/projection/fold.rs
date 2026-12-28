//! What one event did to the board when it was folded: the projection's own answer, so a consumer (a mind's
//! perception, a wake) can tell news from a copy without comparing boards, counting history or reading actors.

/// The outcome of folding one [`crate::WorkEvent`] into a [`super::WorkBoardProjection`]: whether the event is NEWS.
/// It is never a storage dirty bit: an `Unchanged` fold may still move a timestamp, and an `Unapplied` one may record
/// its refusal on the board. Every fold mutates the board exactly as it would without this answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// The event says something the board did not hold: news.
    Changed,
    /// The board already held what this event says (a replay, or the same fact recorded again by another peer);
    /// bookkeeping such as `updated_at_ms` still follows the event.
    Unchanged,
    /// A rule of the board left this event without its intended effect; why is typed.
    Unapplied(Unapplied),
}

/// Why a folded event did not take its intended effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unapplied {
    /// A claim while another live lease holds the card.
    LeaseLive,
    /// A stranger's bare claim on a card its holder still owns.
    HeldByAnother,
    /// A heartbeat or release naming a claim the card does not hold now.
    NotTheActiveClaim,
    /// A submission the card refused; the refusal is recorded on the card.
    SubmissionRefused,
    /// A review request the board refused; the refusal is recorded on the board.
    ReviewRequestRefused,
    /// A review the board refused; the refusal is recorded on the board.
    ReviewRefused,
    /// A relink of a card already merged or closed, an approved merge of a closed card, or a merge seen from outside
    /// of a card already merged or closed.
    Settled,
    /// An approved merge, or a merge seen from outside, of a link, submission or commit the card has moved past.
    Superseded,
    /// An approved merge citing a review the board does not hold yet.
    MissingEvidence,
    /// An approved merge citing a review that is not the board's approval of that work now (revoked, superseded by a
    /// later review, a self-review, or not a pass).
    Unapproved,
    /// A manager-hat release by a peer who does not hold the hat.
    NotTheHolder,
    /// An event whose anchor (its card, lane or workspace) predates the replayed window.
    OutsideWindow,
    /// An event kind the board does not project yet.
    NotProjected,
}

#[cfg(test)]
mod tests;
