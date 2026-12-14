//! A board's records behind a transaction, and the one fold over them.
//!
//! [`fold`] loads exactly the records an event [touches](super::touches::Touches) into a working
//! [`WorkBoardProjection`], applies the event with the same [`WorkBoardProjection::apply_windowed`]
//! every replay uses, and writes those records back. The daemon's SQLite tables and the in-memory
//! projection implement [`BoardRecords`]; there is one fold and no second copy of its rules.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use super::touches::Touches;
use super::{ProjectionError, WorkBoardProjection};
use crate::event::WorkEvent;

/// A board's keyed records, read and written inside the caller's transaction.
pub trait BoardRecords {
    /// A storage failure. A record that does not exist is never one: it is absent from `load`.
    type Error;

    /// The touched records that exist, as a working projection holding only them.
    fn load(
        &mut self,
        touches: &Touches,
    ) -> impl Future<Output = Result<WorkBoardProjection, Self::Error>> + Send;

    /// Writes `after`'s touched records back: a present record is upserted, an absent one deleted,
    /// and its append-only history (drains completed, hygiene reports) appended.
    fn store(
        &mut self,
        touches: &Touches,
        after: WorkBoardProjection,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of keyed record a fold wrote without its event declaring it.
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
    let mut working = records.load(&touches).await.map_err(FoldError::Records)?;
    working.apply_windowed(event)?;
    let working = working.checked(&touches)?;
    records
        .store(&touches, working)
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
    /// The first kind of record this working projection holds outside `touches`.
    /// Notes a read of a record `declared` does not cover, when this is a working set.
    pub(super) fn reading(&self, kind: RecordKind, declared: impl FnOnce(&Touches) -> bool) {
        if self.scope.as_ref().is_some_and(|t| !declared(t)) {
            self.read_outside.set(Some(kind));
        }
    }

    /// The working set after its fold, refused if the fold read or wrote outside `touches`.
    pub(super) fn checked(mut self, touches: &Touches) -> Result<Self, ProjectionError> {
        if let Some(kind) = self.read_outside.take() {
            return Err(ProjectionError::UndeclaredRead(kind));
        }
        if let Some(kind) = self.undeclared(touches) {
            return Err(ProjectionError::Undeclared(kind));
        }
        self.scope = None;
        Ok(self)
    }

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
}

impl WorkBoardProjection {
    /// The records `t` names that exist, as a working projection holding only them.
    pub(super) fn loaded(&self, t: &Touches) -> WorkBoardProjection {
        WorkBoardProjection {
            cards: taken(&self.cards, &t.cards),
            lanes: taken(&self.lanes, &t.lanes),
            workspaces: taken(&self.workspaces, &t.workspaces),
            workspace_pressure: taken(&self.workspace_pressure, &t.workspace_pressure),
            pending_drains: taken(&self.pending_drains, &t.pending_drains),
            drain_history: Vec::new(),
            repo_tracking: taken(&self.repo_tracking, &t.repo_tracking),
            pull_requests: taken(&self.pull_requests, &t.pull_requests),
            manager_hats: taken(&self.manager_hats, &t.manager_hats),
            agent_availability: taken(&self.agent_availability, &t.agent_availability),
            hygiene_reports: Vec::new(),
            submission_reviews: taken(&self.submission_reviews, &t.submission_reviews),
            review_rejections: taken(&self.review_rejections, &t.review_rejections),
            review_requests: taken(&self.review_requests, &t.review_requests),
            review_request_rejections: taken(&self.review_request_rejections, &t.review_requests),
            scope: Some(t.clone()),
            read_outside: std::cell::Cell::new(None),
        }
    }

    /// Writes `after`'s records for `t` back: present upserted, absent removed, history appended.
    pub(super) fn stored(&mut self, t: &Touches, after: WorkBoardProjection) {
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
        self.drain_history.extend(after.drain_history);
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

/// The in-memory projection is a board's records too: the replay a table is proven against.
impl BoardRecords for WorkBoardProjection {
    type Error = std::convert::Infallible;

    fn load(
        &mut self,
        t: &Touches,
    ) -> impl Future<Output = Result<WorkBoardProjection, Self::Error>> + Send {
        std::future::ready(Ok(self.loaded(t)))
    }

    fn store(
        &mut self,
        t: &Touches,
        after: WorkBoardProjection,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.stored(t, after);
        std::future::ready(Ok(()))
    }
}
