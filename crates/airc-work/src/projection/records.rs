//! A board's records behind a transaction, and the one fold over them.
//!
//! [`fold`] loads exactly the records an event [touches](super::touches::Touches) as a
//! [`RecordSet`], applies the event to it with the same [`WorkBoardProjection::apply_windowed`] every
//! replay uses, and writes the set back. The daemon's tables and the in-memory projection implement
//! [`BoardRecords`]; there is one fold and no second copy of its rules.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use super::touches::Touches;
use super::{
    AgentAvailabilityRecord, LaneRecord, ManagerHat, ProjectionError, PullRequestRecord,
    RepoTrackingRecord, WorkBoardProjection, WorkspaceRecord,
};
use crate::event::{
    WorkEvent, WorkspaceDrainCompleted, WorkspaceDrainRequested, WorkspacePressureReported,
};
use crate::ids::{LaneId, RepoId, WorkCardId, WorkReviewId, WorkspaceId};
use crate::model::{HygieneReport, WorkCard};

/// The records of one fold, keyed as [`Touches`] keys them: what a store loads for an event and
/// what it writes back. A key absent from a map is a record that does not exist. The history
/// vectors hold only what the fold appended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordSet {
    pub cards: BTreeMap<WorkCardId, WorkCard>,
    pub lanes: BTreeMap<LaneId, LaneRecord>,
    pub workspaces: BTreeMap<WorkspaceId, WorkspaceRecord>,
    pub workspace_pressure: BTreeMap<WorkspaceId, WorkspacePressureReported>,
    pub pending_drains: BTreeMap<(WorkspaceId, String), WorkspaceDrainRequested>,
    pub repo_tracking: BTreeMap<RepoId, RepoTrackingRecord>,
    pub pull_requests: BTreeMap<String, PullRequestRecord>,
    pub manager_hats: BTreeMap<RepoId, ManagerHat>,
    pub agent_availability: BTreeMap<String, AgentAvailabilityRecord>,
    pub submission_reviews: BTreeMap<WorkReviewId, crate::WorkSubmissionReview>,
    pub review_rejections: BTreeMap<WorkCardId, crate::RejectedWorkReview>,
    pub review_requests: BTreeMap<WorkCardId, crate::SubmissionReviewRequested>,
    pub review_request_rejections: BTreeMap<WorkCardId, crate::WorkReviewRejectionReason>,
    pub drains_completed: Vec<WorkspaceDrainCompleted>,
    pub hygiene_reports: Vec<HygieneReport>,
}

/// A board's keyed records, read and written inside the caller's transaction.
pub trait BoardRecords {
    /// A storage failure. A record that does not exist is never one: it is absent from `load`.
    type Error;

    /// The touched records that exist.
    fn load(
        &mut self,
        touches: &Touches,
    ) -> impl Future<Output = Result<RecordSet, Self::Error>> + Send;

    /// Writes `after` back for `touches`: a present record is upserted, an absent one deleted, and
    /// the appended history added.
    fn store(
        &mut self,
        touches: &Touches,
        after: RecordSet,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of keyed record a fold reached without its event declaring it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Card,
    Lane,
    Workspace,
    WorkspacePressure,
    PendingDrain,
    RepoTracking,
    PullRequest,
    ManagerHat,
    AgentAvailability,
    SubmissionReview,
    ReviewRejection,
    ReviewRequest,
}

#[derive(Debug, thiserror::Error)]
pub enum FoldError<E> {
    #[error("board records: {0}")]
    Records(E),
    #[error(transparent)]
    Projection(#[from] ProjectionError),
}

/// Applies one event to the board's records: load what it touches, fold, write back.
pub async fn fold<R: BoardRecords>(
    records: &mut R,
    event: &WorkEvent,
) -> Result<(), FoldError<R::Error>> {
    let touches = event.touches();
    let loaded = records.load(&touches).await.map_err(FoldError::Records)?;
    // A missing anchor (an entity created before the log's window) changes nothing, exactly as
    // [`WorkBoardProjection::apply_windowed`] skips it.
    let after = match WorkBoardProjection::folded(loaded, &touches, event) {
        Ok(after) => after,
        Err(error) if error.is_missing_window_anchor() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    records
        .store(&touches, after)
        .await
        .map_err(FoldError::Records)
}

fn taken<K: Ord + Clone, V: Clone>(from: &BTreeMap<K, V>, keys: &BTreeSet<K>) -> BTreeMap<K, V> {
    keys.iter()
        .filter_map(|key| from.get(key).map(|value| (key.clone(), value.clone())))
        .collect()
}

fn put<K: Ord + Clone, V>(
    into: &mut BTreeMap<K, V>,
    keys: &BTreeSet<K>,
    mut after: BTreeMap<K, V>,
) {
    for key in keys {
        match after.remove(key) {
            Some(value) => {
                into.insert(key.clone(), value);
            }
            None => {
                into.remove(key);
            }
        }
    }
}

fn outside<K: Ord, V>(map: &BTreeMap<K, V>, keys: &BTreeSet<K>) -> bool {
    map.keys().any(|key| !keys.contains(key))
}

impl WorkBoardProjection {
    /// `loaded` after `event`, by the one fold. Refused if the fold read or wrote a record
    /// `touches` does not name: such a read finds nothing and would fold a different board.
    pub(super) fn folded(
        loaded: RecordSet,
        touches: &Touches,
        event: &WorkEvent,
    ) -> Result<RecordSet, ProjectionError> {
        let mut working = Self::working(loaded, touches);
        working.apply_records(event)?;
        working.checked(touches)
    }

    /// Notes a read of a record `declared` does not cover, when this is a working set.
    pub(super) fn reading(&self, kind: RecordKind, declared: impl FnOnce(&Touches) -> bool) {
        if self.scope.as_ref().is_some_and(|t| !declared(t)) {
            self.read_outside.set(Some(kind));
        }
    }

    /// A working set: a projection holding only `set`, scoped to `touches`.
    pub(super) fn working(set: RecordSet, touches: &Touches) -> Self {
        Self {
            cards: set.cards,
            lanes: set.lanes,
            workspaces: set.workspaces,
            workspace_pressure: set.workspace_pressure,
            pending_drains: set.pending_drains,
            drain_history: Vec::new(),
            repo_tracking: set.repo_tracking,
            pull_requests: set.pull_requests,
            manager_hats: set.manager_hats,
            agent_availability: set.agent_availability,
            hygiene_reports: Vec::new(),
            submission_reviews: set.submission_reviews,
            review_rejections: set.review_rejections,
            review_requests: set.review_requests,
            review_request_rejections: set.review_request_rejections,
            scope: Some(touches.clone()),
            read_outside: std::cell::Cell::new(None),
        }
    }

    /// The working set's records after its fold, refused if it read or wrote outside `touches`.
    pub(super) fn checked(self, touches: &Touches) -> Result<RecordSet, ProjectionError> {
        if let Some(kind) = self.read_outside.get() {
            return Err(ProjectionError::UndeclaredRead(kind));
        }
        if let Some(kind) = self.undeclared(touches) {
            return Err(ProjectionError::Undeclared(kind));
        }
        Ok(RecordSet {
            cards: self.cards,
            lanes: self.lanes,
            workspaces: self.workspaces,
            workspace_pressure: self.workspace_pressure,
            pending_drains: self.pending_drains,
            repo_tracking: self.repo_tracking,
            pull_requests: self.pull_requests,
            manager_hats: self.manager_hats,
            agent_availability: self.agent_availability,
            submission_reviews: self.submission_reviews,
            review_rejections: self.review_rejections,
            review_requests: self.review_requests,
            review_request_rejections: self.review_request_rejections,
            drains_completed: self.drain_history,
            hygiene_reports: self.hygiene_reports,
        })
    }

    /// The first kind of record this working set holds outside `t`.
    fn undeclared(&self, t: &Touches) -> Option<RecordKind> {
        [
            (outside(&self.cards, &t.cards), RecordKind::Card),
            (outside(&self.lanes, &t.lanes), RecordKind::Lane),
            (
                outside(&self.workspaces, &t.workspaces),
                RecordKind::Workspace,
            ),
            (
                outside(&self.workspace_pressure, &t.workspace_pressure),
                RecordKind::WorkspacePressure,
            ),
            (
                outside(&self.pending_drains, &t.pending_drains),
                RecordKind::PendingDrain,
            ),
            (
                outside(&self.repo_tracking, &t.repo_tracking),
                RecordKind::RepoTracking,
            ),
            (
                outside(&self.pull_requests, &t.pull_requests),
                RecordKind::PullRequest,
            ),
            (
                outside(&self.manager_hats, &t.manager_hats),
                RecordKind::ManagerHat,
            ),
            (
                outside(&self.agent_availability, &t.agent_availability),
                RecordKind::AgentAvailability,
            ),
            (
                outside(&self.submission_reviews, &t.submission_reviews),
                RecordKind::SubmissionReview,
            ),
            (
                outside(&self.review_rejections, &t.review_rejections),
                RecordKind::ReviewRejection,
            ),
            (
                outside(&self.review_requests, &t.review_requests)
                    || outside(&self.review_request_rejections, &t.review_requests),
                RecordKind::ReviewRequest,
            ),
        ]
        .into_iter()
        .find_map(|(outside, kind)| outside.then_some(kind))
    }

    /// The records `t` names that exist on this board.
    pub(super) fn records(&self, t: &Touches) -> RecordSet {
        RecordSet {
            cards: taken(&self.cards, &t.cards),
            lanes: taken(&self.lanes, &t.lanes),
            workspaces: taken(&self.workspaces, &t.workspaces),
            workspace_pressure: taken(&self.workspace_pressure, &t.workspace_pressure),
            pending_drains: taken(&self.pending_drains, &t.pending_drains),
            repo_tracking: taken(&self.repo_tracking, &t.repo_tracking),
            pull_requests: taken(&self.pull_requests, &t.pull_requests),
            manager_hats: taken(&self.manager_hats, &t.manager_hats),
            agent_availability: taken(&self.agent_availability, &t.agent_availability),
            submission_reviews: taken(&self.submission_reviews, &t.submission_reviews),
            review_rejections: taken(&self.review_rejections, &t.review_rejections),
            review_requests: taken(&self.review_requests, &t.review_requests),
            review_request_rejections: taken(&self.review_request_rejections, &t.review_requests),
            drains_completed: Vec::new(),
            hygiene_reports: Vec::new(),
        }
    }

    /// Writes `after` back for `t`: present upserted, absent removed, history appended.
    pub(super) fn stored(&mut self, t: &Touches, after: RecordSet) {
        put(&mut self.cards, &t.cards, after.cards);
        put(&mut self.lanes, &t.lanes, after.lanes);
        put(&mut self.workspaces, &t.workspaces, after.workspaces);
        put(
            &mut self.workspace_pressure,
            &t.workspace_pressure,
            after.workspace_pressure,
        );
        put(
            &mut self.pending_drains,
            &t.pending_drains,
            after.pending_drains,
        );
        self.drain_history.extend(after.drains_completed);
        put(
            &mut self.repo_tracking,
            &t.repo_tracking,
            after.repo_tracking,
        );
        put(
            &mut self.pull_requests,
            &t.pull_requests,
            after.pull_requests,
        );
        put(&mut self.manager_hats, &t.manager_hats, after.manager_hats);
        put(
            &mut self.agent_availability,
            &t.agent_availability,
            after.agent_availability,
        );
        self.hygiene_reports.extend(after.hygiene_reports);
        put(
            &mut self.submission_reviews,
            &t.submission_reviews,
            after.submission_reviews,
        );
        put(
            &mut self.review_rejections,
            &t.review_rejections,
            after.review_rejections,
        );
        put(
            &mut self.review_requests,
            &t.review_requests,
            after.review_requests,
        );
        put(
            &mut self.review_request_rejections,
            &t.review_requests,
            after.review_request_rejections,
        );
    }
}

impl WorkBoardProjection {
    /// A whole board from every record a store holds for it: a board read from rows instead of a
    /// replay. The projection keeps no state beyond its records.
    pub fn from_records(set: RecordSet) -> Self {
        let mut board = Self::new();
        board.cards = set.cards;
        board.lanes = set.lanes;
        board.workspaces = set.workspaces;
        board.workspace_pressure = set.workspace_pressure;
        board.pending_drains = set.pending_drains;
        board.drain_history = set.drains_completed;
        board.repo_tracking = set.repo_tracking;
        board.pull_requests = set.pull_requests;
        board.manager_hats = set.manager_hats;
        board.agent_availability = set.agent_availability;
        board.hygiene_reports = set.hygiene_reports;
        board.submission_reviews = set.submission_reviews;
        board.review_rejections = set.review_rejections;
        board.review_requests = set.review_requests;
        board.review_request_rejections = set.review_request_rejections;
        board
    }
}

/// The in-memory projection is a board's records too: the replay a table is proven against.
impl BoardRecords for WorkBoardProjection {
    type Error = std::convert::Infallible;

    fn load(&mut self, t: &Touches) -> impl Future<Output = Result<RecordSet, Self::Error>> + Send {
        std::future::ready(Ok(self.records(t)))
    }

    fn store(
        &mut self,
        t: &Touches,
        after: RecordSet,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.stored(t, after);
        std::future::ready(Ok(()))
    }
}
