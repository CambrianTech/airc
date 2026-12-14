//! One room's work board as rows, read and written inside the caller's transaction: the daemon's
//! [`BoardRecords`] (`rust-sqlite-substrate.md`, "The work board is rows").
//!
//! A card is a `work_cards` row: the columns its listings select on, and the card itself (CBOR).
//! Every other keyed record is a `work_records` row under its kind's stable code, its key and value
//! CBOR. Appended history is `work_history`, in fold order. Every statement is an ORM statement.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use airc_core::RoomId;
use airc_store::entities::{work_card, work_history, work_record};
use airc_work::{BoardRecords, CardState, Priority, RecordSet, Touches, WorkCard};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect,
};
use serde::{de::DeserializeOwned, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum BoardRowsError {
    #[error("board rows: {0}")]
    Db(#[from] sea_orm::DbErr),
    #[error("board row encoding: {0}")]
    Encode(#[from] ciborium::ser::Error<std::io::Error>),
    #[error("board row decoding: {0}")]
    Decode(#[from] ciborium::de::Error<std::io::Error>),
}

/// One room's board rows on a connection or an open transaction.
pub struct BoardRows<'c, C> {
    conn: &'c C,
    room: RoomId,
}

impl<'c, C> BoardRows<'c, C> {
    pub fn new(conn: &'c C, room: RoomId) -> Self {
        Self { conn, room }
    }
}

/// The stored code of each keyed record kind. Stored, so never renumbered.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Keyed {
    Lane = 1,
    Workspace = 2,
    WorkspacePressure = 3,
    PendingDrain = 4,
    RepoTracking = 5,
    PullRequest = 6,
    ManagerHat = 7,
    AgentAvailability = 8,
    SubmissionReview = 9,
    ReviewRejection = 10,
    ReviewRequest = 11,
    ReviewRequestRejection = 12,
}

impl Keyed {
    pub(crate) fn from_code(code: i16) -> Option<Self> {
        Some(match code {
            1 => Self::Lane,
            2 => Self::Workspace,
            3 => Self::WorkspacePressure,
            4 => Self::PendingDrain,
            5 => Self::RepoTracking,
            6 => Self::PullRequest,
            7 => Self::ManagerHat,
            8 => Self::AgentAvailability,
            9 => Self::SubmissionReview,
            10 => Self::ReviewRejection,
            11 => Self::ReviewRequest,
            12 => Self::ReviewRequestRejection,
            _ => return None,
        })
    }
}

/// The stored code of each append-only history. Stored, so never renumbered.
#[derive(Debug, Clone, Copy)]
pub(crate) enum History {
    DrainCompleted = 1,
    HygieneReport = 2,
}

impl History {
    pub(crate) fn from_code(code: i16) -> Option<Self> {
        match code {
            1 => Some(Self::DrainCompleted),
            2 => Some(Self::HygieneReport),
            _ => None,
        }
    }
}

/// A card state's stored code: the listing index orders and seeks on it. Never renumbered.
pub fn state_code(state: CardState) -> i16 {
    match state {
        CardState::Open => 0,
        CardState::Claimed => 1,
        CardState::InProgress => 2,
        CardState::Blocked => 3,
        CardState::Review => 4,
        CardState::Merged => 5,
        CardState::Closed => 6,
    }
}

/// A priority's stored code, most urgent first. Never renumbered.
pub fn priority_code(priority: Priority) -> i16 {
    match priority {
        Priority::P0 => 0,
        Priority::P1 => 1,
        Priority::P2 => 2,
        Priority::P3 => 3,
    }
}

pub(crate) fn encoded<T: Serialize>(value: &T) -> Result<Vec<u8>, BoardRowsError> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes)?;
    Ok(bytes)
}

pub(crate) fn decoded<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, BoardRowsError> {
    Ok(ciborium::from_reader(bytes)?)
}

fn card_row(room: RoomId, card: &WorkCard) -> Result<work_card::ActiveModel, BoardRowsError> {
    Ok(work_card::ActiveModel {
        room_id: Set(room.as_uuid()),
        card_id: Set(card.card_id.as_uuid()),
        state: Set(state_code(card.state)),
        priority: Set(priority_code(card.priority)),
        owner: Set(card.owner.map(|owner| owner.as_uuid())),
        claim_id: Set(card.claim_id.map(|claim| claim.as_uuid())),
        lease_expires_at_ms: Set(card.claim_expires_at_ms.map(|ms| ms as i64)),
        activity_at_ms: Set(card.updated_at_ms as i64),
        reviews: Set(card.reviews.map(|parent| parent.as_uuid())),
        record: Set(encoded(card)?),
    })
}

impl<C: ConnectionTrait + Sync> BoardRows<'_, C> {
    /// Deletes every row of this room's board: where a rebuild from the room's log starts.
    pub async fn clear(&self) -> Result<(), BoardRowsError> {
        let room = self.room.as_uuid();
        work_card::Entity::delete_many()
            .filter(work_card::Column::RoomId.eq(room))
            .exec(self.conn)
            .await?;
        work_record::Entity::delete_many()
            .filter(work_record::Column::RoomId.eq(room))
            .exec(self.conn)
            .await?;
        work_history::Entity::delete_many()
            .filter(work_history::Column::RoomId.eq(room))
            .exec(self.conn)
            .await?;
        Ok(())
    }

    async fn cards(
        &self,
        ids: &BTreeSet<airc_work::WorkCardId>,
    ) -> Result<BTreeMap<airc_work::WorkCardId, WorkCard>, BoardRowsError> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        // bounded: the card ids one event's fold touches (`Touches`), by primary key
        work_card::Entity::find()
            .filter(work_card::Column::RoomId.eq(self.room.as_uuid()))
            .filter(work_card::Column::CardId.is_in(ids.iter().map(|id| id.as_uuid())))
            .all(self.conn)
            .await?
            .iter()
            .map(|row| {
                let card: WorkCard = decoded(&row.record)?;
                Ok((card.card_id, card))
            })
            .collect()
    }

    async fn keyed<K, V>(
        &self,
        kind: Keyed,
        keys: &BTreeSet<K>,
    ) -> Result<BTreeMap<K, V>, BoardRowsError>
    where
        K: Serialize + DeserializeOwned + Ord,
        V: DeserializeOwned,
    {
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        let encoded_keys = keys.iter().map(encoded).collect::<Result<Vec<_>, _>>()?;
        // bounded: the keys of one kind one event's fold touches (`Touches`), by primary key
        work_record::Entity::find()
            .filter(work_record::Column::RoomId.eq(self.room.as_uuid()))
            .filter(work_record::Column::Kind.eq(kind as i16))
            .filter(work_record::Column::RecordKey.is_in(encoded_keys))
            .all(self.conn)
            .await?
            .iter()
            .map(|row| Ok((decoded(&row.record_key)?, decoded(&row.record)?)))
            .collect()
    }

    async fn put_cards(
        &self,
        ids: &BTreeSet<airc_work::WorkCardId>,
        mut after: BTreeMap<airc_work::WorkCardId, WorkCard>,
    ) -> Result<(), BoardRowsError> {
        for id in ids {
            match after.remove(id) {
                Some(card) => {
                    work_card::Entity::insert(card_row(self.room, &card)?)
                        .on_conflict(
                            OnConflict::columns([
                                work_card::Column::RoomId,
                                work_card::Column::CardId,
                            ])
                            .update_columns([
                                work_card::Column::State,
                                work_card::Column::Priority,
                                work_card::Column::Owner,
                                work_card::Column::ClaimId,
                                work_card::Column::LeaseExpiresAtMs,
                                work_card::Column::ActivityAtMs,
                                work_card::Column::Reviews,
                                work_card::Column::Record,
                            ])
                            .to_owned(),
                        )
                        .exec(self.conn)
                        .await?;
                }
                None => {
                    work_card::Entity::delete_many()
                        .filter(work_card::Column::RoomId.eq(self.room.as_uuid()))
                        .filter(work_card::Column::CardId.eq(id.as_uuid()))
                        .exec(self.conn)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn put_keyed<K, V>(
        &self,
        kind: Keyed,
        keys: &BTreeSet<K>,
        mut after: BTreeMap<K, V>,
    ) -> Result<(), BoardRowsError>
    where
        K: Serialize + Ord,
        V: Serialize,
    {
        for key in keys {
            let record_key = encoded(key)?;
            match after.remove(key) {
                Some(value) => {
                    work_record::Entity::insert(work_record::ActiveModel {
                        room_id: Set(self.room.as_uuid()),
                        kind: Set(kind as i16),
                        record_key: Set(record_key),
                        record: Set(encoded(&value)?),
                    })
                    .on_conflict(
                        OnConflict::columns([
                            work_record::Column::RoomId,
                            work_record::Column::Kind,
                            work_record::Column::RecordKey,
                        ])
                        .update_column(work_record::Column::Record)
                        .to_owned(),
                    )
                    .exec(self.conn)
                    .await?;
                }
                None => {
                    work_record::Entity::delete_many()
                        .filter(work_record::Column::RoomId.eq(self.room.as_uuid()))
                        .filter(work_record::Column::Kind.eq(kind as i16))
                        .filter(work_record::Column::RecordKey.eq(record_key))
                        .exec(self.conn)
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn append<T: Serialize>(
        &self,
        kind: History,
        entries: Vec<T>,
    ) -> Result<(), BoardRowsError> {
        if entries.is_empty() {
            return Ok(());
        }
        let last: Option<Option<i64>> = work_history::Entity::find()
            .filter(work_history::Column::RoomId.eq(self.room.as_uuid()))
            .filter(work_history::Column::Kind.eq(kind as i16))
            .select_only()
            .column_as(work_history::Column::Seq.max(), "last")
            .into_tuple()
            .one(self.conn)
            .await?;
        let first = match last.flatten() {
            Some(last) => last + 1,
            None => 0,
        };
        let rows = entries
            .iter()
            .zip(first..)
            .map(|(entry, seq)| {
                Ok(work_history::ActiveModel {
                    room_id: Set(self.room.as_uuid()),
                    kind: Set(kind as i16),
                    seq: Set(seq),
                    record: Set(encoded(entry)?),
                })
            })
            .collect::<Result<Vec<_>, BoardRowsError>>()?;
        work_history::Entity::insert_many(rows)
            .exec(self.conn)
            .await?;
        Ok(())
    }

    async fn load_set(&self, t: &Touches) -> Result<RecordSet, BoardRowsError> {
        Ok(RecordSet {
            cards: self.cards(&t.cards).await?,
            lanes: self.keyed(Keyed::Lane, &t.lanes).await?,
            workspaces: self.keyed(Keyed::Workspace, &t.workspaces).await?,
            workspace_pressure: self
                .keyed(Keyed::WorkspacePressure, &t.workspace_pressure)
                .await?,
            pending_drains: self.keyed(Keyed::PendingDrain, &t.pending_drains).await?,
            repo_tracking: self.keyed(Keyed::RepoTracking, &t.repo_tracking).await?,
            pull_requests: self.keyed(Keyed::PullRequest, &t.pull_requests).await?,
            manager_hats: self.keyed(Keyed::ManagerHat, &t.manager_hats).await?,
            agent_availability: self
                .keyed(Keyed::AgentAvailability, &t.agent_availability)
                .await?,
            submission_reviews: self
                .keyed(Keyed::SubmissionReview, &t.submission_reviews)
                .await?,
            review_rejections: self
                .keyed(Keyed::ReviewRejection, &t.review_rejections)
                .await?,
            review_requests: self.keyed(Keyed::ReviewRequest, &t.review_requests).await?,
            review_request_rejections: self
                .keyed(Keyed::ReviewRequestRejection, &t.review_requests)
                .await?,
            drains_completed: Vec::new(),
            hygiene_reports: Vec::new(),
        })
    }

    async fn store_set(&self, t: &Touches, after: RecordSet) -> Result<(), BoardRowsError> {
        self.put_cards(&t.cards, after.cards).await?;
        self.put_keyed(Keyed::Lane, &t.lanes, after.lanes).await?;
        self.put_keyed(Keyed::Workspace, &t.workspaces, after.workspaces)
            .await?;
        self.put_keyed(
            Keyed::WorkspacePressure,
            &t.workspace_pressure,
            after.workspace_pressure,
        )
        .await?;
        self.put_keyed(Keyed::PendingDrain, &t.pending_drains, after.pending_drains)
            .await?;
        self.put_keyed(Keyed::RepoTracking, &t.repo_tracking, after.repo_tracking)
            .await?;
        self.put_keyed(Keyed::PullRequest, &t.pull_requests, after.pull_requests)
            .await?;
        self.put_keyed(Keyed::ManagerHat, &t.manager_hats, after.manager_hats)
            .await?;
        self.put_keyed(
            Keyed::AgentAvailability,
            &t.agent_availability,
            after.agent_availability,
        )
        .await?;
        self.put_keyed(
            Keyed::SubmissionReview,
            &t.submission_reviews,
            after.submission_reviews,
        )
        .await?;
        self.put_keyed(
            Keyed::ReviewRejection,
            &t.review_rejections,
            after.review_rejections,
        )
        .await?;
        self.put_keyed(
            Keyed::ReviewRequest,
            &t.review_requests,
            after.review_requests,
        )
        .await?;
        self.put_keyed(
            Keyed::ReviewRequestRejection,
            &t.review_requests,
            after.review_request_rejections,
        )
        .await?;
        self.append(History::DrainCompleted, after.drains_completed)
            .await?;
        self.append(History::HygieneReport, after.hygiene_reports)
            .await
    }
}

impl<C: ConnectionTrait + Sync> BoardRecords for BoardRows<'_, C> {
    type Error = BoardRowsError;

    fn load(
        &mut self,
        touches: &Touches,
    ) -> impl Future<Output = Result<RecordSet, Self::Error>> + Send {
        self.load_set(touches)
    }

    fn store(
        &mut self,
        touches: &Touches,
        after: RecordSet,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.store_set(touches, after)
    }
}
