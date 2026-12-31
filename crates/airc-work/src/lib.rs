//! `airc-work` — typed work coordination domain for AIRC.
//!
//! This crate is the Rust contract for queue cards, lanes, work claims,
//! workspaces, PR links, hygiene reports, and manager-hat state. GitHub
//! issues/PRs are adapters that mirror these events; they are not the
//! runtime source of truth.

pub mod approval;
pub mod codec;
pub mod drain_policy;
pub mod event;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
pub mod goal;
pub mod goal_event;
pub mod ids;
pub mod issue_mirror;
pub mod local_git;
pub mod model;
pub mod projection;
pub mod pull_requests;
pub mod recipe;
pub mod replay;
mod shown_scope;

pub use airc_blobs::MediaRef as SubmissionArtifact;

pub use approval::{approval_of, Approval, ApprovalGap};
pub use codec::{
    decode_work_event, encode_work_event, work_event_headers, work_event_subscription,
    WorkEventCodecError, BODY_HINT_FORGE_WORK_EVENT, BODY_HINT_FORGE_WORK_REVIEW,
    HEADER_FORGE_WORK_CARD_ID, HEADER_FORGE_WORK_CLAIM_ID, HEADER_FORGE_WORK_EVENT_KIND,
    HEADER_FORGE_WORK_GIT_BRANCH, HEADER_FORGE_WORK_GIT_COMMIT, HEADER_FORGE_WORK_GOAL_ID,
    HEADER_FORGE_WORK_LANE_ID, HEADER_FORGE_WORK_POLICY_RULE_ID, HEADER_FORGE_WORK_PR_NUMBER,
    HEADER_FORGE_WORK_REPO, HEADER_FORGE_WORK_WORKSPACE_ID,
};
pub use drain_policy::{
    evaluate as evaluate_drain_policy, AdmitReason, DrainDecision, GitStatusSummary, PolicyConfig,
    PolicyInputs, PrStatus, PrTerminalState, ReportOnlyReason, DEFAULT_HEARTBEAT_STALE_MS,
};
pub use event::{
    submission_review_card_id, AgentAvailabilityReported, ApprovedPullRequestMerged, CardCreated,
    CardStateChanged, CardUpdated, ClaimHeartbeat, ClaimOrigin, ClaimReleased, GitBranchMoved,
    GitCommitObserved, GitDirtyStateChanged, HygieneReportRecorded, LaneCreated, LaneStateChanged,
    ManagerHatClaimed, ManagerHatReleased, PullRequestCheckSuiteChanged, PullRequestLinked,
    PullRequestMergeStateChanged, PullRequestMerged, PullRequestRelinked,
    PullRequestReviewSubmitted, PullRequestSeenMerged, RejectedSubmission, RejectedWorkReview,
    SubmissionHead, SubmissionRejectionReason, SubmissionReviewRequested, WorkCardClaimed,
    WorkEvent, WorkReviewOutcome, WorkReviewRejectionReason, WorkSubmission, WorkSubmissionReview,
    WorkspaceAllocated, WorkspaceDrainCompleted, WorkspaceDrainRequested, WorkspaceHeartbeat,
    WorkspacePressureReported, WorkspaceReleased, WorkspaceRequested,
};
pub use goal::{ExitCondition, Goal, GoalState};
pub use goal_event::{
    CardOrigin, ExternalSource, GoalAbandoned, GoalAchieved, GoalCreated, GoalDryTickRecorded,
};
pub use ids::{
    ClaimId, GoalId, LaneId, RepoId, SubmissionId, WorkCardId, WorkReviewId, WorkspaceId,
};
pub use local_git::{
    local_git_events_since, CommandGitRunner, GitCommandRunner, LocalGitError, LocalGitObserver,
    LocalGitSnapshot, LocalGitWorkspace,
};
pub use model::{
    AgentAvailabilityState, BranchName, CardState, CheckoutUse, ClaimProvenance, DirtyState,
    DrainCandidate, DrainCandidateCategory, DrainOutcome, GitObjectId, HygieneReport, LaneState,
    PrCheckState, PrMergeState, PrReviewState, PressureLevel, Priority, PullRequestRef, WorkCard,
    WorkspaceLease, WorkspaceStatus,
};
pub use projection::{
    AgentAvailabilityRecord, BoardSnapshot, BranchTrackingRecord, CheckoutCard, Fold, LaneRecord,
    ManagerHat, ProjectionError, PullRequestRecord, RepoTrackingRecord, StaleClaim, Unapplied,
    WorkBoardProjection, WorkspaceRecord, TAKEOVER_ON_RECORD_SINCE_MS,
};
pub use pull_requests::gh::{
    CommandGhRunner, GhCommandRunner, GhPullRequestSource, GhRunnerError, GH_JSON_FIELDS,
};
pub use pull_requests::{
    pull_request_events_since, InMemoryPullRequestSource, PullRequestObserver, PullRequestSnapshot,
    PullRequestSource, PullRequestSourceError, RepoPullRequestSnapshot,
};
pub use recipe::{NextStepProposal, Recipe, RecipeContext, RecipeRef, RecipeRegistry};
pub use replay::{
    decode_transcript_work_event, project_transcript_work_events, transcript_is_work_event,
    WorkReplayError, WorkReplayItem,
};
