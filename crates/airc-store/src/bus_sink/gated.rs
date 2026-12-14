//! Work a derivation does outside an append, under the same rule as an append: one transaction
//! under the file's write gate, so no append interleaves with it ([`SqliteDurableSink::gated`]);
//! and reads of derived rows as one consistent snapshot ([`SqliteDurableSink::snapshot`]). A rebuild of a room's derived
//! rows runs here a chunk at a time, reading the room's log in owner order
//! ([`Gated::log_after`]), and can take a room live at its tip with nothing arriving in between.

use airc_bus::envelope::{Cursor, Envelope};
use airc_bus::BusError;
use airc_core::{HeaderFilter, RoomId, Settlement};
use sea_orm::{ColumnTrait, TransactionTrait};
use sea_orm::{DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use super::{from_model, SqliteDurableSink};
use crate::entities::bus_event;
use crate::DerivationError;

/// One gated transaction.
pub struct Gated<'t> {
    txn: &'t DatabaseTransaction,
}

impl<'t> Gated<'t> {
    pub fn txn(&self) -> &'t DatabaseTransaction {
        self.txn
    }

    /// The first `limit` events of `room` after `after` (from the start for `None`) whose headers
    /// match `headers`, in owner order. Exact only on a settled file ([`SqliteDurableSink::settlement`]):
    /// until then an older row's header data may not be derived yet.
    pub async fn log_after(
        &self,
        room: RoomId,
        after: Option<Cursor>,
        headers: &HeaderFilter,
        limit: u64,
    ) -> Result<Vec<Envelope>, BusError> {
        let mut query = bus_event::Entity::find()
            .filter(bus_event::Column::RoomId.eq(room.as_uuid()))
            .filter(crate::header_query::predicate::<bus_event::Entity>(headers))
            .filter(crate::derive::derived::<bus_event::Entity>());
        if let Some(after) = after {
            query = query.filter(crate::cursor_range::bus_after(after));
        }
        query
            .order_by_asc(bus_event::Column::Epoch)
            .order_by_asc(bus_event::Column::Counter)
            .order_by_asc(bus_event::Column::EventId)
            .limit(limit)
            .all(self.txn)
            .await
            .map_err(BusError::sink_source)?
            .into_iter()
            .map(from_model)
            .collect()
    }
}

impl SqliteDurableSink {
    /// Runs `work` in one transaction under the file's write gate; its error rolls it back.
    pub async fn gated<T>(
        &self,
        work: impl AsyncFnOnce(&Gated<'_>) -> Result<T, DerivationError>,
    ) -> Result<T, BusError> {
        let _write = self.admit_write().await?;
        let txn = self.db.begin().await.map_err(BusError::sink_source)?;
        let value = work(&Gated { txn: &txn })
            .await
            .map_err(BusError::SinkSource)?;
        txn.commit().await.map_err(BusError::sink_source)?;
        Ok(value)
    }

    /// Runs `read` in one read transaction on the reader pool: one consistent snapshot (WAL), so a
    /// listing and its counts agree, and no read waits on the write gate.
    pub async fn snapshot<T>(
        &self,
        read: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, DerivationError>,
    ) -> Result<T, BusError> {
        let txn = self.readers.begin().await.map_err(BusError::sink_source)?;
        let value = read(&txn).await.map_err(BusError::SinkSource)?;
        txn.commit().await.map_err(BusError::sink_source)?;
        Ok(value)
    }

    /// The writer connection of a test sink, for a domain's rows over it. Fixture only.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture_connection(&self) -> &sea_orm::DatabaseConnection {
        &self.db
    }

    /// SQLite's plan for `built` on the reader pool, so a domain's tests can prove its selections
    /// walk their index. Fixture only.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn fixture_query_plan(
        &self,
        built: sea_orm::Statement,
    ) -> Result<Vec<String>, crate::StoreError> {
        crate::sqlite_only::query_plan(&self.readers, built).await
    }

    /// Whether filtered reads of this file are exact yet.
    pub fn settlement(&self) -> Settlement {
        self.gate.settling.settlement()
    }

    /// Fires when the file's settlement changes, so a rebuild waits for it instead of polling.
    pub fn settlement_changes(&self) -> tokio::sync::watch::Receiver<Settlement> {
        self.gate.settling.subscribe()
    }
}
