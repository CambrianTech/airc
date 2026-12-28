//! Counting matching history in the store, never by paging events out of it.
//!
//! [`CountHistory`] is the narrow capability every [`crate::EventStore`] backing
//! carries: how many rows in `(after, through]` of the given channels match a
//! [`HeaderFilter`], read newest first and stopping past `HISTORY_COUNT_CAP`. The header predicate is the store's own query layer
//! ([`crate::header_query`], typed subqueries on the header entity); no event
//! body is read or allocated.

use async_trait::async_trait;
use sea_orm::{EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use airc_core::{HeaderFilter, HistoryCount, RoomId, RuntimeSelf, TranscriptCursor};

use crate::entities::event;
use crate::error::StoreError;
use crate::sqlite::SqliteEventStore;

#[async_trait]
pub trait CountHistory: Send + Sync {
    /// Matching events strictly after `after` and at or before `through`,
    /// without `exclude`'s own sends.
    async fn count_history(
        &self,
        after: &TranscriptCursor,
        through: &TranscriptCursor,
        channels: &[RoomId],
        headers: &HeaderFilter,
        exclude: Option<&RuntimeSelf>,
    ) -> Result<HistoryCount, StoreError>;
}

fn to_u64(field: &'static str, value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidStoredValue {
        field,
        value: i128::from(value),
    })
}

#[async_trait]
impl CountHistory for SqliteEventStore {
    async fn count_history(
        &self,
        after: &TranscriptCursor,
        through: &TranscriptCursor,
        channels: &[RoomId],
        headers: &HeaderFilter,
        exclude: Option<&RuntimeSelf>,
    ) -> Result<HistoryCount, StoreError> {
        let reads_derived = crate::derive::reads_derived(headers, false, exclude.is_some());
        let (count, settlement) = self
            .gate()
            .settling
            .read::<event::Entity, _, _, _, _>(
                self.connection(),
                reads_derived,
                std::convert::identity,
                |reach| async move {
                    let span = match reach {
                        crate::settling::Reach::Newest(span) => *span,
                        crate::settling::Reach::Whole => {
                            return self
                                .count_indexed(
                                    after,
                                    through,
                                    channels,
                                    headers,
                                    exclude,
                                    reads_derived,
                                )
                                .await
                        }
                    };
                    let events = span
                        .all(self.connection())
                        .await?
                        .into_iter()
                        .map(crate::sqlite::from_model)
                        .collect::<Result<Vec<_>, StoreError>>()?;
                    Ok(crate::matched::count(
                        events.iter(),
                        after,
                        through,
                        channels,
                        headers,
                        exclude,
                    ))
                },
            )
            .await?;
        Ok(HistoryCount {
            settlement,
            ..count
        })
    }
}

impl SqliteEventStore {
    /// The count by the store's indexes, within the newest rows of the range the cap allows
    /// ([`Self::walk_floor`]): it never walks the whole range.
    async fn count_indexed(
        &self,
        after: &TranscriptCursor,
        through: &TranscriptCursor,
        channels: &[RoomId],
        headers: &HeaderFilter,
        exclude: Option<&RuntimeSelf>,
        reads_derived: bool,
    ) -> Result<HistoryCount, StoreError> {
        let floor = self.walk_floor(after, through, channels).await?;
        let after = floor.as_ref().unwrap_or(after);
        let mut query = event::Entity::find()
            .filter(crate::event_query::in_range(after, through, channels))
            .filter(crate::header_query::predicate::<event::Entity>(headers));
        if reads_derived {
            // An owed row has no header rows yet, so a negated filter would count it falsely.
            query = query.filter(crate::derive::derived::<event::Entity>());
        }
        if let Some(rule) = exclude {
            query = query.filter(crate::header_query::not_runtime_self::<event::Entity>(rule));
        }
        let times: Vec<i64> = query
            .select_only()
            .column(event::Column::OccurredAtMs)
            .order_by_desc(event::Column::Lamport)
            .order_by_desc(event::Column::EventId)
            .limit(airc_core::HISTORY_COUNT_CAP + 1)
            .into_tuple()
            .all(self.connection())
            .await?;
        let times = times
            .into_iter()
            .map(|ms| to_u64("occurred_at_ms", ms))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(HistoryCount::of_newest(times).of_walk(floor.is_none()))
    }

    /// Where a count of `(after, through]` stops reading: the cursor just below its newest
    /// [`airc_core::HISTORY_COUNT_CAP`] rows, or `None` when the range holds no more than that.
    /// Only the order key is read.
    async fn walk_floor(
        &self,
        after: &TranscriptCursor,
        through: &TranscriptCursor,
        channels: &[RoomId],
    ) -> Result<Option<TranscriptCursor>, StoreError> {
        let below: Option<(i64, uuid::Uuid)> = event::Entity::find()
            .filter(crate::event_query::in_range(after, through, channels))
            .select_only()
            .columns([event::Column::Lamport, event::Column::EventId])
            .order_by_desc(event::Column::Lamport)
            .order_by_desc(event::Column::EventId)
            .offset(airc_core::HISTORY_COUNT_CAP)
            .into_tuple()
            .one(self.connection())
            .await?;
        below
            .map(|(lamport, event_id)| {
                Ok(TranscriptCursor {
                    lamport: to_u64("lamport", lamport)?,
                    event_id: airc_core::EventId(event_id),
                })
            })
            .transpose()
    }
}
