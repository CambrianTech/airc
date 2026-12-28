use crate::event::{
    AgentAvailabilityReported, CardCreated, CardStateChanged, CardUpdated, ClaimHeartbeat,
    ClaimReleased, GitBranchMoved, GitCommitObserved, GitDirtyStateChanged, HygieneReportRecorded,
    LaneCreated, LaneStateChanged, ManagerHatClaimed, ManagerHatReleased,
    PullRequestCheckSuiteChanged, PullRequestLinked, PullRequestMergeStateChanged,
    PullRequestMerged, PullRequestRelinked, PullRequestReviewSubmitted, PullRequestSeenMerged,
    WorkCardClaimed, WorkEvent, WorkspaceAllocated, WorkspaceDrainCompleted,
    WorkspaceDrainRequested, WorkspaceHeartbeat, WorkspacePressureReported, WorkspaceReleased,
    WorkspaceRequested,
};
use crate::ids::{WorkCardId, WorkspaceId};
use crate::model::{CardState, WorkCard, WorkspaceLease, WorkspaceStatus};

use super::fold::{Fold, Unapplied};

/// From this instant on, a takeover is on the record: a BARE claim by anyone else
/// while the holder's claim stands is dropped, lapsed lease or not. Anyone may take
/// a card at any time (Joel, 2026-10-06), and the SDK gate does it as a
/// `ClaimReleased` of the holder's claim, attributed to the taker with a reason,
/// then the claim (card 667b7e0c). Claims before this instant replay as they always
/// did, so no historical board is rewritten.
pub const TAKEOVER_ON_RECORD_SINCE_MS: u64 = 1_791_129_600_000; // 2026-10-04T16:00:00Z

/// The card stops being held: the one place a claim ends, for a release and for a reopen.
fn end_claim(card: &mut WorkCard) {
    card.owner = None;
    card.claim_id = None;
    card.claim_provenance = None;
    card.claim_expires_at_ms = None;
}

/// The owner acting on her own claimed card is presence: renew her lease by the
/// ttl she claimed with. Kimi's lease lapsed while she was working the card, and
/// the lapse is what made her card look abandoned.
fn renew_owner_lease(card: &mut WorkCard, actor: airc_core::PeerId, at_ms: u64) {
    if card.owner != Some(actor) || card.claim_id.is_none() {
        return;
    }
    let (Some(expires), Some(beat)) = (card.claim_expires_at_ms, card.last_heartbeat_at_ms) else {
        return;
    };
    let renewed = at_ms.saturating_add(expires.saturating_sub(beat));
    if renewed > expires {
        card.claim_expires_at_ms = Some(renewed);
        card.last_heartbeat_at_ms = Some(at_ms);
    }
}

use super::{
    pull_request_key, AgentAvailabilityRecord, BoardSnapshot, BranchTrackingRecord, LaneRecord,
    ManagerHat, ProjectionError, PullRequestRecord, RepoTrackingRecord, StaleClaim,
    WorkBoardProjection, WorkspaceRecord,
};

impl WorkBoardProjection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold `event` into the board and say what it did (a structural error is an `Err`).
    pub fn apply(&mut self, event: &WorkEvent) -> Result<Fold, ProjectionError> {
        match event {
            WorkEvent::CardCreated(e) => self.apply_card_created(e),
            WorkEvent::CardUpdated(e) => self.apply_card_updated(e),
            WorkEvent::CardClaimed(e) => self.apply_card_claimed(e),
            WorkEvent::ClaimHeartbeat(e) => self.apply_claim_heartbeat(e),
            WorkEvent::ClaimReleased(e) => self.apply_claim_released(e),
            WorkEvent::CardStateChanged(e) => self.apply_card_state_changed(e),
            WorkEvent::WorkSubmitted(e) => self.apply_work_submitted(e),
            WorkEvent::SubmissionReviewRequested(e) => match e.validate_for_board(self) {
                Ok(()) => {
                    // A retry preserves reviewer custody; acceptance clears a
                    // prior refusal rather than presenting it as current.
                    let cleared = self
                        .review_request_rejections
                        .remove(&e.card.card_id)
                        .is_some();
                    if self.cards.contains_key(&e.card.card_id) {
                        return Ok(if cleared {
                            Fold::Changed
                        } else {
                            Fold::Unchanged
                        });
                    }
                    self.apply_card_created(&e.card)?;
                    self.review_requests.insert(e.card.card_id, e.clone());
                    Ok(Fold::Changed)
                }
                Err(reason) => {
                    self.review_request_rejections
                        .insert(e.card.card_id, reason);
                    Ok(Fold::Unapplied(Unapplied::ReviewRequestRefused))
                }
            },
            WorkEvent::WorkSubmissionReviewed(e) => match e.validate_for_board(self) {
                Ok(()) => {
                    if self.submission_reviews.contains_key(&e.review_id) {
                        return Ok(Fold::Unchanged);
                    }
                    self.submission_reviews.insert(e.review_id, e.clone());
                    Ok(Fold::Changed)
                }
                Err(reason) => {
                    self.review_rejections.insert(e.card_id, e.rejected(reason));
                    Ok(Fold::Unapplied(Unapplied::ReviewRefused))
                }
            },
            WorkEvent::ReviewRejected(e) => {
                self.review_rejections.insert(e.card_id, e.clone());
                Ok(Fold::Changed)
            }
            WorkEvent::SubmissionRejected(e) => {
                self.card_mut(e.card_id)?.last_submission_rejection = Some(e.clone());
                Ok(Fold::Changed)
            }
            WorkEvent::LaneCreated(e) => self.apply_lane_created(e),
            WorkEvent::LaneStateChanged(e) => self.apply_lane_state_changed(e),
            WorkEvent::WorkspaceRequested(e) => self.apply_workspace_requested(e),
            WorkEvent::WorkspaceAllocated(e) => self.apply_workspace_allocated(e),
            WorkEvent::WorkspaceHeartbeat(e) => self.apply_workspace_heartbeat(e),
            WorkEvent::WorkspaceReleased(e) => self.apply_workspace_released(e),
            WorkEvent::WorkspacePressureReported(e) => self.apply_workspace_pressure_reported(e),
            WorkEvent::WorkspaceDrainRequested(e) => self.apply_workspace_drain_requested(e),
            WorkEvent::WorkspaceDrainCompleted(e) => self.apply_workspace_drain_completed(e),
            WorkEvent::GitCommitObserved(e) => self.apply_git_commit_observed(e),
            WorkEvent::GitBranchMoved(e) => self.apply_git_branch_moved(e),
            WorkEvent::GitDirtyStateChanged(e) => self.apply_git_dirty_state_changed(e),
            WorkEvent::PullRequestCheckSuiteChanged(e) => {
                Ok(self.apply_pull_request_check_suite_changed(e))
            }
            WorkEvent::PullRequestReviewSubmitted(e) => {
                Ok(self.apply_pull_request_review_submitted(e))
            }
            WorkEvent::PullRequestMergeStateChanged(e) => {
                Ok(self.apply_pull_request_merge_state_changed(e))
            }
            WorkEvent::PullRequestLinked(e) => self.apply_pull_request_linked(e),
            WorkEvent::PullRequestRelinked(e) => self.apply_pull_request_relinked(e),
            WorkEvent::PullRequestMerged(e) => self.apply_pull_request_merged(e),
            WorkEvent::ApprovedPullRequestMerged(e) => self.apply_approved_pull_request_merged(e),
            WorkEvent::PullRequestSeenMerged(e) => self.apply_pull_request_seen_merged(e),
            WorkEvent::HygieneReportRecorded(e) => self.apply_hygiene_report_recorded(e),
            WorkEvent::ManagerHatClaimed(e) => self.apply_manager_hat_claimed(e),
            WorkEvent::ManagerHatReleased(e) => self.apply_manager_hat_released(e),
            WorkEvent::AgentAvailabilityReported(e) => {
                Ok(self.apply_agent_availability_reported(e))
            }
            // Slice C2a ships typed wire shapes only. Projection logic
            // (Goal materialization, dedup arbitration, derived Achieved
            // state from DryForTicks / MilestoneClosed / AllCardsClosed)
            // lands in C2b. The match arms exist here so adding the
            // WorkEvent variants in C2a doesn't break exhaustiveness;
            // applying them is a structural no-op until C2b wires them
            // through.
            WorkEvent::GoalCreated(_)
            | WorkEvent::GoalAchieved(_)
            | WorkEvent::GoalAbandoned(_)
            | WorkEvent::GoalDryTickRecorded(_) => Ok(Fold::Unapplied(Unapplied::NotProjected)),
        }
    }

    pub fn replay(events: impl IntoIterator<Item = WorkEvent>) -> Result<Self, ProjectionError> {
        let mut projection = Self::new();
        for event in events {
            projection.apply(&event)?;
        }
        Ok(projection)
    }

    /// Apply one event with bounded-window tolerance: an event whose
    /// anchor entity is missing (its creation predates the window /
    /// snapshot) is skipped, exactly as [`Self::replay_window`] skips
    /// it; structural errors still fail. This is the single apply
    /// rule shared by windowed replay AND incremental resume from a
    /// cached projection (card 1291173d) — the two paths stay
    /// semantically identical by construction.
    pub fn apply_windowed(&mut self, event: &WorkEvent) -> Result<Fold, ProjectionError> {
        match self.apply(event) {
            Ok(fold) => Ok(fold),
            Err(error) if error.is_missing_window_anchor() => {
                Ok(Fold::Unapplied(Unapplied::OutsideWindow))
            }
            Err(error) => Err(error),
        }
    }

    /// Replay a bounded transcript window. Events whose anchor entity
    /// was created before the window are skipped; structural errors
    /// inside the window still fail.
    pub fn replay_window(
        events: impl IntoIterator<Item = WorkEvent>,
    ) -> Result<Self, ProjectionError> {
        let mut projection = Self::new();
        for event in events {
            projection.apply_windowed(&event)?;
        }
        Ok(projection)
    }

    pub fn snapshot(&self) -> BoardSnapshot {
        BoardSnapshot {
            cards: self.cards.values().cloned().collect(),
            submission_reviews: self.submission_reviews.values().cloned().collect(),
            lanes: self.lanes.values().cloned().collect(),
            workspaces: self.workspaces.values().cloned().collect(),
            repo_tracking: self.repo_tracking.values().cloned().collect(),
            pull_requests: self.pull_requests.values().cloned().collect(),
            manager_hats: self.manager_hats.values().cloned().collect(),
            agent_availability: self.agent_availability.values().cloned().collect(),
            hygiene_reports: self.hygiene_reports.clone(),
        }
    }

    pub fn card(&self, card_id: WorkCardId) -> Option<&WorkCard> {
        self.cards.get(&card_id)
    }

    /// Every card id on this board: the candidates a shown (short) card id
    /// resolves against.
    pub fn card_ids(&self) -> impl Iterator<Item = WorkCardId> + '_ {
        self.cards.keys().copied()
    }

    pub fn workspace(&self, workspace_id: WorkspaceId) -> Option<&WorkspaceRecord> {
        self.workspaces.get(&workspace_id)
    }

    /// Cards whose `reviews` link points at `parent_id` — i.e. the
    /// review cards that exist for the given card. Card ad7e100b
    /// (peer-agent review loop) Sub-A: lets schedulers and CLI
    /// renderers ask "what reviews exist for this PR's card?"
    /// without scanning bodies.
    ///
    /// Returns an iterator over `&WorkCard` so callers can filter
    /// further (e.g. by state, to find unclaimed reviews) without
    /// the projection imposing a policy. Iteration order is
    /// unspecified; callers that need it deterministic should sort
    /// on `created_at_ms` or `card_id`.
    pub fn review_cards_for(&self, parent_id: WorkCardId) -> impl Iterator<Item = &WorkCard> + '_ {
        self.cards
            .values()
            .filter(move |card| card.reviews == Some(parent_id))
    }

    pub fn stale_claims(&self, now_ms: u64) -> Vec<StaleClaim> {
        self.cards
            .values()
            .filter(|card| !matches!(card.state, CardState::Merged | CardState::Closed))
            .filter_map(|card| {
                let (owner, claim_id, expires_at_ms) =
                    (card.owner?, card.claim_id?, card.claim_expires_at_ms?);
                (expires_at_ms <= now_ms).then_some(StaleClaim {
                    card_id: card.card_id,
                    claim_id,
                    owner,
                    expired_at_ms: expires_at_ms,
                })
            })
            .collect()
    }

    fn apply_card_created(&mut self, e: &CardCreated) -> Result<Fold, ProjectionError> {
        if self.cards.contains_key(&e.card_id) {
            return Err(ProjectionError::DuplicateCard(e.card_id));
        }
        let card = WorkCard {
            card_id: e.card_id,
            repo: e.repo.clone(),
            title: e.title.clone(),
            body: e.body.clone(),
            priority: e.priority,
            lane_id: e.lane_id,
            state: CardState::Open,
            owner: None,
            claim_id: None,
            claim_provenance: None,
            claim_expires_at_ms: None,
            last_heartbeat_at_ms: None,
            pull_request: None,
            created_by: e.created_by,
            created_at_ms: e.created_at_ms,
            updated_at_ms: e.created_at_ms,
            reviews: e.reviews,
            submissions: Vec::new(),
            last_submission_rejection: None,
        };
        self.cards.insert(e.card_id, card);
        if let Some(lane_id) = e.lane_id {
            if let Some(lane) = self.lanes.get_mut(&lane_id) {
                lane.card_ids.push(e.card_id);
            }
        }
        Ok(Fold::Changed)
    }

    fn apply_card_claimed(&mut self, e: &WorkCardClaimed) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        if card
            .claim_expires_at_ms
            .is_some_and(|expires_at_ms| expires_at_ms > e.claimed_at_ms)
        {
            return Ok(if card.claim_id == Some(e.claim_id) {
                Fold::Unchanged
            } else {
                Fold::Unapplied(Unapplied::LeaseLive)
            });
        }
        if e.claimed_at_ms >= TAKEOVER_ON_RECORD_SINCE_MS
            && card.claim_id.is_some()
            && card.owner.is_some_and(|owner| owner != e.owner)
            && !matches!(card.state, CardState::Merged | CardState::Closed)
        {
            // Her card stays hers while she is away; a stranger's claim is not a handover.
            return Ok(Fold::Unapplied(Unapplied::HeldByAnother));
        }
        card.state = CardState::Claimed;
        card.owner = Some(e.owner);
        card.claim_id = Some(e.claim_id);
        card.claim_provenance = Some(crate::ClaimProvenance {
            origin: e.origin,
            selected_at_ms: e.selected_at_ms.unwrap_or(e.claimed_at_ms),
        });
        card.claim_expires_at_ms = Some(e.claimed_at_ms + e.ttl_ms);
        card.last_heartbeat_at_ms = Some(e.claimed_at_ms);
        card.updated_at_ms = e.claimed_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_work_submitted(
        &mut self,
        e: &crate::event::WorkSubmission,
    ) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        if card.submissions.iter().any(|prior| prior.same_candidate(e)) {
            return Ok(Fold::Unchanged);
        }
        if let Err(reason) = e.validate_for_card(card) {
            card.last_submission_rejection = Some(e.rejected(reason));
            return Ok(Fold::Unapplied(Unapplied::SubmissionRefused));
        }
        // Transcript order, not a caller-controlled wall clock, selects newest.
        card.submissions.insert(0, e.clone());
        card.updated_at_ms = card.updated_at_ms.max(e.submitted_at_ms);
        if card.claim_id == Some(e.claim_id) {
            renew_owner_lease(card, e.publisher, e.submitted_at_ms);
        }
        Ok(Fold::Changed)
    }

    fn apply_claim_heartbeat(&mut self, e: &ClaimHeartbeat) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        // Idempotent-replay tolerance (closes work card c29506b8,
        // "Work board replay window must not fail on partial
        // history"): if this heartbeat names a claim that isn't
        // currently active on the card, drop it silently. The
        // claim was either never granted (the projection treats
        // `apply_card_claimed` as first-write-wins, so a racing
        // second claim is dropped without state change) or was
        // already superseded by another release. Heartbeating a
        // ghost claim is a no-op — refusing to project would just
        // poison the board for every downstream consumer.
        if card.claim_id != Some(e.claim_id) {
            return Ok(Fold::Unapplied(Unapplied::NotTheActiveClaim));
        }
        card.claim_expires_at_ms = Some(e.heartbeat_at_ms + e.ttl_ms);
        card.last_heartbeat_at_ms = Some(e.heartbeat_at_ms);
        card.updated_at_ms = e.heartbeat_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_claim_released(&mut self, e: &ClaimReleased) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        // Two tolerant-replay branches that converge to the same
        // no-op (closes work card c29506b8). Both happen in real
        // distributed runs:
        //
        // 1. `claim_id.is_none()` — card already had its active
        //    claim released; subsequent release events for any
        //    older claim are idempotent (Codex's #987 fix).
        //
        // 2. `claim_id != Some(e.claim_id)` — release names a
        //    claim that the projection considers superseded
        //    (e.g. `apply_card_claimed` drops a racing second
        //    claim, but the second claimant still later emits a
        //    release for "their" claim id). Treat as no-op
        //    instead of panicking — refusing here freezes every
        //    consumer's board until the operator surgically
        //    rewrites the wire.
        if card.claim_id != Some(e.claim_id) {
            return Ok(Fold::Unapplied(Unapplied::NotTheActiveClaim));
        }
        card.state = match card.state {
            CardState::Claimed | CardState::InProgress | CardState::Blocked => CardState::Open,
            CardState::Open | CardState::Review | CardState::Merged | CardState::Closed => {
                card.state
            }
        };
        end_claim(card);
        card.updated_at_ms = e.released_at_ms;
        Ok(Fold::Changed)
    }

    /// Card 5ac0a359 — apply an amendment to a card's editable fields.
    /// Each `Some(...)` field writes; each `None` leaves the existing
    /// projection value alone. Per-event `updated_at_ms` always moves
    /// (even for an all-`None` no-op amendment), giving observers a
    /// liveness signal.
    ///
    /// Replay determinism: this is a pure event apply. Out-of-order
    /// updates (a later `updated_at_ms` arriving before an earlier
    /// one due to lamport churn) project deterministically — the
    /// projection writes whatever the latest applied event says.
    /// Callers depending on causality between two updates should
    /// sequence them via lamport, the same way other event chains
    /// already do.
    fn apply_card_updated(&mut self, e: &CardUpdated) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        if let Some(selection) = &e.claim_selection {
            if card.claim_id == Some(selection.claim_id)
                && card.owner == Some(selection.owner)
                && e.updated_by == selection.owner
                && card
                    .claim_expires_at_ms
                    .is_some_and(|end| end > selection.selected_at_ms)
                && !card.state.is_settled()
                && card
                    .claim_provenance
                    .as_ref()
                    .is_none_or(|p| p.selected_at_ms <= selection.selected_at_ms)
            {
                card.claim_provenance = Some(crate::ClaimProvenance {
                    origin: crate::ClaimOrigin::Explicit,
                    selected_at_ms: selection.selected_at_ms,
                });
            }
        }
        if let Some(ref title) = e.title {
            card.title = title.clone();
        }
        if let Some(body) = &e.body {
            // Set the body to whatever the amendment carries.
            // Empty string is the "clear" idiom.
            card.body = Some(body.clone());
        }
        if let Some(priority) = e.priority {
            card.priority = priority;
        }
        card.updated_at_ms = e.updated_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_card_state_changed(&mut self, e: &CardStateChanged) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        let unchanged =
            card.state == e.state && (e.state != CardState::Open || card.claim_id.is_none());
        card.state = e.state;
        card.updated_at_ms = e.changed_at_ms;
        if e.state == CardState::Open {
            // OPEN MEANS NOBODY HOLDS IT, whoever reopened it (card 12afbb2f). A release
            // already lands here as Open with no claim; a reopen that kept the claim left
            // an Open card the holder's own renewal kept alive forever: on the M5, Atlas
            // renewed claims on SWE cards the board showed Open, so no reader agreed on
            // whether they were held. Every other transition keeps the claim, so a
            // send-back to InProgress or a move to Review never ends work that continues.
            // A later release or heartbeat names a claim that is no longer active and is
            // the no-op `apply_claim_released` and `apply_claim_heartbeat` already make it.
            end_claim(card);
        } else {
            renew_owner_lease(card, e.changed_by, e.changed_at_ms);
        }
        Ok(if unchanged {
            Fold::Unchanged
        } else {
            Fold::Changed
        })
    }

    fn apply_lane_created(&mut self, e: &LaneCreated) -> Result<Fold, ProjectionError> {
        if self.lanes.contains_key(&e.lane_id) {
            return Err(ProjectionError::DuplicateLane(e.lane_id));
        }
        self.lanes.insert(
            e.lane_id,
            LaneRecord {
                lane_id: e.lane_id,
                repo: e.repo.clone(),
                title: e.title.clone(),
                state: e.state,
                card_ids: Vec::new(),
                created_by: e.created_by,
                created_at_ms: e.created_at_ms,
                updated_at_ms: e.created_at_ms,
            },
        );
        Ok(Fold::Changed)
    }

    fn apply_lane_state_changed(&mut self, e: &LaneStateChanged) -> Result<Fold, ProjectionError> {
        let lane = self
            .lanes
            .get_mut(&e.lane_id)
            .ok_or(ProjectionError::UnknownLane(e.lane_id))?;
        lane.state = e.state;
        lane.updated_at_ms = e.changed_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_workspace_requested(
        &mut self,
        e: &WorkspaceRequested,
    ) -> Result<Fold, ProjectionError> {
        if !self.cards.contains_key(&e.card_id) {
            return Err(ProjectionError::UnknownCard(e.card_id));
        }
        self.workspaces.insert(
            e.workspace_id,
            WorkspaceRecord {
                lease: WorkspaceLease {
                    workspace_id: e.workspace_id,
                    card_id: e.card_id,
                    claim_id: e.claim_id,
                    owner: e.owner,
                    repo: e.repo.clone(),
                    path: String::new(),
                    branch: e.branch.clone(),
                    base: e.base.clone(),
                    status: WorkspaceStatus::Requested,
                    disk_bytes: None,
                    created_at_ms: e.requested_at_ms,
                    heartbeat_at_ms: e.requested_at_ms,
                    released_at_ms: None,
                },
            },
        );
        Ok(Fold::Changed)
    }

    fn apply_workspace_allocated(
        &mut self,
        e: &WorkspaceAllocated,
    ) -> Result<Fold, ProjectionError> {
        let workspace = self.workspace_mut(e.workspace_id)?;
        workspace.lease.path = e.path.clone();
        workspace.lease.status = WorkspaceStatus::Allocated;
        workspace.lease.heartbeat_at_ms = e.allocated_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_workspace_heartbeat(
        &mut self,
        e: &WorkspaceHeartbeat,
    ) -> Result<Fold, ProjectionError> {
        let workspace = self.workspace_mut(e.workspace_id)?;
        workspace.lease.status = WorkspaceStatus::Active;
        workspace.lease.disk_bytes = e.disk_bytes;
        workspace.lease.heartbeat_at_ms = e.heartbeat_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_workspace_released(&mut self, e: &WorkspaceReleased) -> Result<Fold, ProjectionError> {
        let workspace = self.workspace_mut(e.workspace_id)?;
        workspace.lease.status = WorkspaceStatus::Released;
        workspace.lease.released_at_ms = Some(e.released_at_ms);
        Ok(Fold::Changed)
    }

    fn apply_workspace_pressure_reported(
        &mut self,
        e: &WorkspacePressureReported,
    ) -> Result<Fold, ProjectionError> {
        // Workspace-id-keyed; intentionally tolerates pressure on
        // workspaces that don't yet have a lease record. Replaces
        // previous observation; the projection holds only the latest
        // reading per workspace.
        self.workspace_pressure.insert(e.workspace_id, e.clone());
        Ok(Fold::Changed)
    }

    fn apply_workspace_drain_requested(
        &mut self,
        e: &WorkspaceDrainRequested,
    ) -> Result<Fold, ProjectionError> {
        // Same workspace + same policy rule already pending = overwrite.
        // Two concurrent drains under the same rule is a policy bug;
        // the projection surfaces it by keeping the latest, not by
        // erroring (errors would hide the bug from observers).
        self.pending_drains
            .insert((e.workspace_id, e.policy_rule_id.clone()), e.clone());
        Ok(Fold::Changed)
    }

    fn apply_workspace_drain_completed(
        &mut self,
        e: &WorkspaceDrainCompleted,
    ) -> Result<Fold, ProjectionError> {
        self.pending_drains
            .remove(&(e.workspace_id, e.policy_rule_id.clone()));
        self.drain_history.push(e.clone());
        Ok(Fold::Changed)
    }

    fn apply_git_commit_observed(
        &mut self,
        e: &GitCommitObserved,
    ) -> Result<Fold, ProjectionError> {
        let repo = self.repo_tracking_record(e.repo.clone());
        repo.observed_commits.push(e.clone());
        if let Some(branch) = &e.branch {
            repo.branches.insert(
                branch.clone(),
                BranchTrackingRecord {
                    branch: branch.clone(),
                    head: e.commit.clone(),
                    updated_at_ms: e.observed_at_ms,
                },
            );
        }
        Ok(Fold::Changed)
    }

    fn apply_git_branch_moved(&mut self, e: &GitBranchMoved) -> Result<Fold, ProjectionError> {
        let repo = self.repo_tracking_record(e.repo.clone());
        repo.branches.insert(
            e.branch.clone(),
            BranchTrackingRecord {
                branch: e.branch.clone(),
                head: e.new_head.clone(),
                updated_at_ms: e.moved_at_ms,
            },
        );
        Ok(Fold::Changed)
    }

    fn apply_git_dirty_state_changed(
        &mut self,
        e: &GitDirtyStateChanged,
    ) -> Result<Fold, ProjectionError> {
        let repo = self.repo_tracking_record(e.repo.clone());
        repo.dirty_states.push(e.clone());
        Ok(Fold::Changed)
    }

    fn apply_pull_request_check_suite_changed(&mut self, e: &PullRequestCheckSuiteChanged) -> Fold {
        self.pull_requests
            .entry(pull_request_key(
                &e.pull_request.repo,
                e.pull_request.number,
            ))
            .and_modify(|record| record.apply_check(e))
            .or_insert_with(|| PullRequestRecord::from_check(e));
        Fold::Changed
    }

    fn apply_pull_request_review_submitted(&mut self, e: &PullRequestReviewSubmitted) -> Fold {
        self.pull_requests
            .entry(pull_request_key(
                &e.pull_request.repo,
                e.pull_request.number,
            ))
            .and_modify(|record| record.apply_review(e))
            .or_insert_with(|| PullRequestRecord::from_review(e));
        Fold::Changed
    }

    fn apply_pull_request_merge_state_changed(&mut self, e: &PullRequestMergeStateChanged) -> Fold {
        self.pull_requests
            .entry(pull_request_key(
                &e.pull_request.repo,
                e.pull_request.number,
            ))
            .and_modify(|record| record.apply_merge(e))
            .or_insert_with(|| PullRequestRecord::from_merge(e));
        Fold::Changed
    }

    fn apply_pull_request_linked(
        &mut self,
        e: &PullRequestLinked,
    ) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        let unchanged =
            card.state == CardState::Review && card.pull_request.as_ref() == Some(&e.pull_request);
        card.pull_request = Some(e.pull_request.clone());
        card.state = CardState::Review;
        card.updated_at_ms = e.linked_at_ms;
        Ok(if unchanged {
            Fold::Unchanged
        } else {
            Fold::Changed
        })
    }

    /// Card 09fddedd: supersede a card's linked PR with a successor.
    ///
    /// The emitter (`Airc::relink_card_pull_request`) is the loud
    /// validation layer — card must exist, must currently have a
    /// linked PR, the successor must differ and target the same base.
    /// The projection apply is the deterministic replay layer:
    ///
    ///   * Unknown card → `ProjectionError::UnknownCard`, same as
    ///     `apply_pull_request_linked` (and equally tolerated by
    ///     `apply_windowed` as a missing window anchor).
    ///   * Card already `Merged`/`Closed` → drop silently. A relink
    ///     racing a terminal transition lost the race; flipping a
    ///     Merged card back into Review would make the merger merge a
    ///     successor for work that already shipped, and erroring would
    ///     poison every consumer's board (same tolerant-replay rule as
    ///     ghost claim heartbeats above).
    ///   * Otherwise: adopt the successor and (re)enter Review, exactly
    ///     like `apply_pull_request_linked`, so the merger gate sees
    ///     the new PR as the card's single source of truth. The
    ///     superseded link survives in the transcript event, not in
    ///     projection state.
    fn apply_pull_request_relinked(
        &mut self,
        e: &PullRequestRelinked,
    ) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        if matches!(card.state, CardState::Merged | CardState::Closed) {
            return Ok(Fold::Unapplied(Unapplied::Settled));
        }
        card.pull_request = Some(e.new_pull_request.clone());
        card.state = CardState::Review;
        card.updated_at_ms = e.relinked_at_ms;
        Ok(Fold::Changed)
    }

    fn apply_pull_request_merged(
        &mut self,
        e: &PullRequestMerged,
    ) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        // The same merge recorded again, by this peer or another, is not news (card 35da3775).
        let unchanged =
            card.state == CardState::Merged && card.pull_request.as_ref() == Some(&e.pull_request);
        card.pull_request = Some(e.pull_request.clone());
        card.state = CardState::Merged;
        card.updated_at_ms = e.merged_at_ms;
        Ok(if unchanged {
            Fold::Unchanged
        } else {
            Fold::Changed
        })
    }

    /// A merge seen from outside settles only the card it was seen for: still in Review, on this pull request, its
    /// latest submission the one the merged commit was matched to (card 00d2fb63).
    fn apply_pull_request_seen_merged(
        &mut self,
        e: &PullRequestSeenMerged,
    ) -> Result<Fold, ProjectionError> {
        let card = self.card_mut(e.card_id)?;
        let on_this_pull_request = card.pull_request.as_ref() == Some(&e.pull_request);
        let latest_is_the_one_seen = card.latest_submission().is_some_and(|latest| {
            latest.submission_id == e.submission_id && latest.head.commit() == Some(&e.head)
        });
        match card.state {
            // The same merge recorded again, by this peer or another, is not news.
            CardState::Merged if on_this_pull_request => Ok(Fold::Unchanged),
            CardState::Merged | CardState::Closed => Ok(Fold::Unapplied(Unapplied::Settled)),
            CardState::Review if on_this_pull_request && latest_is_the_one_seen => {
                card.state = CardState::Merged;
                card.updated_at_ms = e.merged_at_ms;
                Ok(Fold::Changed)
            }
            // Resubmitted, relinked or taken back to work since the merge was seen: that sighting is not this card's.
            CardState::Review
            | CardState::Open
            | CardState::Claimed
            | CardState::InProgress
            | CardState::Blocked => Ok(Fold::Unapplied(Unapplied::Superseded)),
        }
    }

    fn apply_hygiene_report_recorded(
        &mut self,
        e: &HygieneReportRecorded,
    ) -> Result<Fold, ProjectionError> {
        self.hygiene_reports.push(e.report.clone());
        Ok(Fold::Changed)
    }

    fn apply_manager_hat_claimed(
        &mut self,
        e: &ManagerHatClaimed,
    ) -> Result<Fold, ProjectionError> {
        self.manager_hats.insert(
            e.repo.clone(),
            ManagerHat {
                repo: e.repo.clone(),
                manager: e.manager,
                expires_at_ms: e.claimed_at_ms + e.ttl_ms,
                claimed_at_ms: e.claimed_at_ms,
            },
        );
        Ok(Fold::Changed)
    }

    fn apply_manager_hat_released(
        &mut self,
        e: &ManagerHatReleased,
    ) -> Result<Fold, ProjectionError> {
        if self
            .manager_hats
            .get(&e.repo)
            .is_some_and(|hat| hat.manager == e.manager)
        {
            self.manager_hats.remove(&e.repo);
            return Ok(Fold::Changed);
        }
        Ok(Fold::Unapplied(Unapplied::NotTheHolder))
    }

    fn apply_agent_availability_reported(&mut self, e: &AgentAvailabilityReported) -> Fold {
        self.agent_availability.insert(
            format!("{}:{}", e.repo, e.peer),
            AgentAvailabilityRecord {
                report: e.clone(),
                expires_at_ms: e.reported_at_ms + e.ttl_ms,
            },
        );
        Fold::Changed
    }

    fn card_mut(&mut self, card_id: WorkCardId) -> Result<&mut WorkCard, ProjectionError> {
        self.cards
            .get_mut(&card_id)
            .ok_or(ProjectionError::UnknownCard(card_id))
    }

    fn workspace_mut(
        &mut self,
        workspace_id: WorkspaceId,
    ) -> Result<&mut WorkspaceRecord, ProjectionError> {
        self.workspaces
            .get_mut(&workspace_id)
            .ok_or(ProjectionError::UnknownWorkspace(workspace_id))
    }

    fn repo_tracking_record(&mut self, repo: crate::RepoId) -> &mut RepoTrackingRecord {
        self.repo_tracking
            .entry(repo.clone())
            .or_insert_with(|| RepoTrackingRecord::new(repo))
    }
}
