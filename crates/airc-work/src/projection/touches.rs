//! The records one work event reads or writes, by key, computed from the event alone.
//!
//! Every handler in [`super::apply`] reaches the board only through keyed records (a card by id, a
//! lane by id, a pull request by `(repo, number)`), and every key it reaches is named by the event.
//! So a store can load exactly these rows inside its transaction, run the one fold on them, and write
//! exactly these rows back, without ever holding the whole board (`rust-sqlite-substrate.md`, "The
//! work board is rows").

use std::collections::BTreeSet;

use crate::event::{AgentAvailabilityReported, WorkEvent};
use crate::ids::{LaneId, RepoId, WorkCardId, WorkReviewId, WorkspaceId};

/// The keyed records an event's fold may read or write. Append-only history
/// (drains completed, hygiene reports) is not keyed: the fold's new entries are appended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Touches {
    pub cards: BTreeSet<WorkCardId>,
    pub lanes: BTreeSet<LaneId>,
    pub workspaces: BTreeSet<WorkspaceId>,
    pub workspace_pressure: BTreeSet<WorkspaceId>,
    pub pending_drains: BTreeSet<(WorkspaceId, String)>,
    pub repo_tracking: BTreeSet<RepoId>,
    pub pull_requests: BTreeSet<String>,
    pub manager_hats: BTreeSet<RepoId>,
    pub agent_availability: BTreeSet<String>,
    pub submission_reviews: BTreeSet<WorkReviewId>,
    pub review_rejections: BTreeSet<WorkCardId>,
    /// A review card's request and its latest refusal share this key.
    pub review_requests: BTreeSet<WorkCardId>,
}

/// The one key of an agent's availability in a repo.
pub(crate) fn agent_availability_key(e: &AgentAvailabilityReported) -> String {
    format!("{}:{}", e.repo, e.peer)
}

impl Touches {
    /// Adds every record `other` names: what a sequence of events touched, together.
    pub fn extend(&mut self, other: Touches) {
        self.cards.extend(other.cards);
        self.lanes.extend(other.lanes);
        self.workspaces.extend(other.workspaces);
        self.workspace_pressure.extend(other.workspace_pressure);
        self.pending_drains.extend(other.pending_drains);
        self.repo_tracking.extend(other.repo_tracking);
        self.pull_requests.extend(other.pull_requests);
        self.manager_hats.extend(other.manager_hats);
        self.agent_availability.extend(other.agent_availability);
        self.submission_reviews.extend(other.submission_reviews);
        self.review_rejections.extend(other.review_rejections);
        self.review_requests.extend(other.review_requests);
    }

    fn card(card_id: WorkCardId) -> Self {
        Self {
            cards: BTreeSet::from([card_id]),
            ..Self::default()
        }
    }
}

impl WorkEvent {
    /// Every keyed record this event's fold may read or write.
    pub fn touches(&self) -> Touches {
        let mut t = Touches::default();
        match self {
            WorkEvent::CardCreated(e) => {
                t.cards.insert(e.card_id);
                t.lanes.extend(e.lane_id);
            }
            WorkEvent::CardUpdated(e) => return Touches::card(e.card_id),
            WorkEvent::CardClaimed(e) => return Touches::card(e.card_id),
            WorkEvent::ClaimHeartbeat(e) => return Touches::card(e.card_id),
            WorkEvent::ClaimReleased(e) => return Touches::card(e.card_id),
            WorkEvent::CardStateChanged(e) => return Touches::card(e.card_id),
            WorkEvent::WorkSubmitted(e) => return Touches::card(e.card_id),
            WorkEvent::SubmissionRejected(e) => return Touches::card(e.card_id),
            WorkEvent::PullRequestLinked(e) => return Touches::card(e.card_id),
            WorkEvent::PullRequestRelinked(e) => return Touches::card(e.card_id),
            WorkEvent::PullRequestMerged(e) => return Touches::card(e.card_id),
            WorkEvent::SubmissionReviewRequested(e) => {
                // The review card itself, the parent it reviews (validation reads its
                // submissions), its lane, and the request/refusal under the review card's id.
                t.cards.insert(e.card.card_id);
                t.cards.extend(e.card.reviews);
                t.lanes.extend(e.card.lane_id);
                t.review_requests.insert(e.card.card_id);
            }
            WorkEvent::WorkSubmissionReviewed(e) => {
                // The reviewed card, the review card whose claim signs it, and that card's
                // request (validation reads all three), the review itself and the refusal slot.
                t.cards.insert(e.card_id);
                t.cards.insert(e.review_card_id);
                t.review_requests.insert(e.review_card_id);
                t.submission_reviews.insert(e.review_id);
                t.review_rejections.insert(e.card_id);
            }
            WorkEvent::ReviewRejected(e) => {
                t.review_rejections.insert(e.card_id);
            }
            WorkEvent::LaneCreated(e) => {
                t.lanes.insert(e.lane_id);
            }
            WorkEvent::LaneStateChanged(e) => {
                t.lanes.insert(e.lane_id);
            }
            WorkEvent::WorkspaceRequested(e) => {
                t.cards.insert(e.card_id);
                t.workspaces.insert(e.workspace_id);
            }
            WorkEvent::WorkspaceAllocated(e) => {
                t.workspaces.insert(e.workspace_id);
            }
            WorkEvent::WorkspaceHeartbeat(e) => {
                t.workspaces.insert(e.workspace_id);
            }
            WorkEvent::WorkspaceReleased(e) => {
                t.workspaces.insert(e.workspace_id);
            }
            WorkEvent::WorkspacePressureReported(e) => {
                t.workspace_pressure.insert(e.workspace_id);
            }
            WorkEvent::WorkspaceDrainRequested(e) => {
                t.pending_drains
                    .insert((e.workspace_id, e.policy_rule_id.clone()));
            }
            WorkEvent::WorkspaceDrainCompleted(e) => {
                t.pending_drains
                    .insert((e.workspace_id, e.policy_rule_id.clone()));
            }
            WorkEvent::GitCommitObserved(e) => {
                t.repo_tracking.insert(e.repo.clone());
            }
            WorkEvent::GitBranchMoved(e) => {
                t.repo_tracking.insert(e.repo.clone());
            }
            WorkEvent::GitDirtyStateChanged(e) => {
                t.repo_tracking.insert(e.repo.clone());
            }
            WorkEvent::PullRequestCheckSuiteChanged(e) => {
                t.pull_requests.insert(super::pull_request_key(
                    &e.pull_request.repo,
                    e.pull_request.number,
                ));
            }
            WorkEvent::PullRequestReviewSubmitted(e) => {
                t.pull_requests.insert(super::pull_request_key(
                    &e.pull_request.repo,
                    e.pull_request.number,
                ));
            }
            WorkEvent::PullRequestMergeStateChanged(e) => {
                t.pull_requests.insert(super::pull_request_key(
                    &e.pull_request.repo,
                    e.pull_request.number,
                ));
            }
            WorkEvent::HygieneReportRecorded(_) => {}
            WorkEvent::ManagerHatClaimed(e) => {
                t.manager_hats.insert(e.repo.clone());
            }
            WorkEvent::ManagerHatReleased(e) => {
                t.manager_hats.insert(e.repo.clone());
            }
            WorkEvent::AgentAvailabilityReported(e) => {
                t.agent_availability.insert(agent_availability_key(e));
            }
            WorkEvent::GoalCreated(_)
            | WorkEvent::GoalAchieved(_)
            | WorkEvent::GoalAbandoned(_)
            | WorkEvent::GoalDryTickRecorded(_) => {}
        }
        t
    }
}
