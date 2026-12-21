//! What one event did to the board when it was folded: the projection's own answer, so a consumer (a mind's
//! perception, a wake) can tell news from a copy without comparing boards, counting history or reading actors.

/// The outcome of folding one [`crate::WorkEvent`] into a [`super::WorkBoardProjection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// The board changed: this event is news.
    Changed,
    /// The board already held what this event says (a replay, or the same fact recorded again by another peer).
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
    /// A relink of a card already merged or closed.
    Settled,
    /// A manager-hat release by a peer who does not hold the hat.
    NotTheHolder,
    /// An event whose anchor (its card, lane or workspace) predates the replayed window.
    OutsideWindow,
    /// An event kind the board does not project yet.
    NotProjected,
}

#[cfg(test)]
mod tests;
