//! The one lifecycle compaction a legacy `auto_vacuum=0` event store needs, owned HERE so every
//! caller that opens one reaches the SAME decision point (Fable on #1724): the daemon's startup
//! before it binds (`airc-cli`'s machine store) and `Airc::attach_as` before a resident's store
//! admits its first write. `SqliteEventStore::open_path` deliberately does NOT compact: short CLI
//! opens (trust, identity, network commands) must never start the rebuild — 6.8 s per 2.9 GB, every
//! write held — against a live writer in another process; the per-path gate orders writers inside
//! ONE process only. An incremental file costs one pragma read here and passes through.

use std::time::Instant;

use crate::SqliteEventStore;
use airc_diagnostics::{
    DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSeverity, DiagnosticSink,
    StderrJsonDiagnosticSink,
};

pub async fn before_serving(store: &SqliteEventStore) {
    let event = match store.is_incremental().await {
        Ok(true) => return,
        Ok(false) => compact(store).await,
        Err(error) => DiagnosticEvent::warn(
            DiagnosticComponent::Persistence,
            DiagnosticCode::StoreCompacted,
            "Could not read the event store's vacuum mode before serving; not compacted",
        )
        .with_field("error", error),
    };
    StderrJsonDiagnosticSink.emit(event);
}

async fn compact(store: &SqliteEventStore) -> DiagnosticEvent {
    let before = store.footprint().await;
    let started = Instant::now();
    match store.compact().await {
        Ok(after) => {
            let mut event = DiagnosticEvent::new(
                DiagnosticSeverity::Info,
                DiagnosticComponent::Persistence,
                DiagnosticCode::StoreCompacted,
                "Compacted the legacy event store once, before serving",
            )
            .with_field("held_ms", started.elapsed().as_millis())
            .with_field("file_bytes_after", after.file_bytes);
            if let Ok(before) = before {
                event = event
                    .with_field("file_bytes_before", before.file_bytes)
                    .with_field("free_bytes_before", before.free_bytes);
            }
            event
        }
        Err(error) => DiagnosticEvent::error(
            DiagnosticComponent::Persistence,
            DiagnosticCode::StoreCompacted,
            "Compacting the legacy event store before serving failed",
        )
        .with_field("held_ms", started.elapsed().as_millis())
        .with_field("error", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqliteDurableSink;
    use airc_bus::envelope::{DeliveryClass, Envelope, Kind};
    use airc_bus::{DurableSink, Seq};
    use airc_core::{ClientId, EventId, PeerId, RoomId};

    /// Mirrors retention/tests.rs's helper: one durable heartbeat row per counter.
    fn bus_event(channel: RoomId, counter: u64) -> Envelope {
        let mut e = Envelope::new(
            channel,
            (PeerId::from_u128(0xa1), ClientId::from_u128(0xc1)),
            Kind::Event,
            DeliveryClass::Durable,
            bytes::Bytes::from_static(b"payload"),
        );
        e = e.with_event_id(EventId::from_u128(0x5000 + u128::from(counter)));
        e = e.with_header("airc.heartbeat.kind", "alive");
        e.seq = Seq::new(1, counter);
        e
    }

    /// A legacy file as every binary before #1653 left it: migrated, no vacuum mode set.
    async fn legacy_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("events.sqlite");
        let raw = sea_orm::Database::connect(crate::sqlite::sqlite_file_url(&path))
            .await
            .expect("test: connect");
        <crate::migration::Migrator as sea_orm_migration::MigratorTrait>::up(&raw, None)
            .await
            .expect("test: legacy migrate");
        drop(raw);
        path
    }

    // what this catches (the card's own measurement — Atlas: 12.26 GB file, 12.25 GB free): a legacy
    // auto_vacuum=0 store carrying REAL free pages is reclaimed by the one lifecycle entry point both
    // startup paths call — freelist back to zero and the file smaller on disk, not merely a mode flag
    // flipped on an empty file (Fable on #1724 item 3). The sequence IS the resident's: plain
    // open_path (which deliberately does not compact), writes, a drain leaving real freelist, then
    // before_serving — the call Airc::attach_as makes before admitting the store's first write.
    #[tokio::test]
    async fn before_serving_reclaims_a_legacy_file_with_real_free_pages() {
        let dir = tempfile::tempdir().expect("test: tempdir");
        let path = legacy_file(&dir).await;

        let store = SqliteEventStore::open_path(&path)
            .await
            .expect("test: open");
        assert!(
            !store.is_incremental().await.unwrap(),
            "precondition: the file is legacy"
        );
        let sink = SqliteDurableSink::open_path(&path)
            .await
            .expect("test: sink");
        for counter in 0..2_000u64 {
            sink.append(&bus_event(RoomId::from_u128(0xfeed), counter))
                .await
                .expect("test: heartbeat row");
        }
        let drained = store.drain().await.expect("test: drain");
        assert!(
            drained.after.free_bytes > 0,
            "precondition: the file carries real free pages"
        );
        let before = store.footprint().await.expect("test: footprint");

        // The lifecycle point — what attach_as reaches for a resident and the daemon's startup for its machine store.
        before_serving(&store).await;

        assert!(
            store.is_incremental().await.unwrap(),
            "the legacy file was rebuilt to incremental"
        );
        let after = store.footprint().await.expect("test: footprint after");
        assert_eq!(after.free_bytes, 0, "the rebuild returned every free page");
        assert!(
            after.file_bytes < before.file_bytes,
            "and the file shrank on disk: {} -> {}",
            before.file_bytes,
            after.file_bytes
        );
    }

    // what this catches (Fable on #1724 item 4, made honest): the old test opened twice IN SEQUENCE
    // and proved nothing concurrent. Two handles on one legacy file with real free pages race through
    // tokio::join! — the daemon and a resident core starting together — both run to completion, and
    // the file ends incremental with its freelist returned exactly once: compact() re-checks the mode
    // under the per-path write gate, so the second caller finds nothing left to rebuild.
    #[tokio::test]
    async fn concurrent_before_serving_calls_on_one_legacy_file_are_safe() {
        let dir = tempfile::tempdir().expect("test: tempdir");
        let path = legacy_file(&dir).await;

        let s1 = SqliteEventStore::open_path(&path)
            .await
            .expect("test: first handle");
        let s2 = SqliteEventStore::open_path(&path)
            .await
            .expect("test: second handle");
        // Give the file real free pages through one handle before the race.
        let sink = SqliteDurableSink::open_path(&path)
            .await
            .expect("test: sink");
        for counter in 0..2_000u64 {
            sink.append(&bus_event(RoomId::from_u128(0xfeed), counter))
                .await
                .expect("test: heartbeat row");
        }
        let drained = s1.drain().await.expect("test: drain");
        assert!(
            drained.after.free_bytes > 0,
            "precondition: real free pages"
        );

        tokio::join!(before_serving(&s1), before_serving(&s2));

        assert!(
            s1.is_incremental().await.unwrap(),
            "first handle sees incremental"
        );
        assert!(
            s2.is_incremental().await.unwrap(),
            "second handle sees incremental"
        );
        let fp = s1.footprint().await.expect("test: footprint");
        assert_eq!(fp.free_bytes, 0, "the freelist was returned exactly once");
    }

    // what this catches: an incremental file costs ONE pragma read at the lifecycle point and passes
    // through untouched — every store created since #1653 takes this path on every attach, so the
    // common case must never hold a write or rebuild anything.
    #[tokio::test]
    async fn before_serving_on_an_incremental_file_changes_nothing() {
        let dir = tempfile::tempdir().expect("test: tempdir");
        let path = legacy_file(&dir).await;

        let store = SqliteEventStore::open_path(&path)
            .await
            .expect("test: open");
        before_serving(&store).await; // the one rebuild; now incremental
        assert!(store.is_incremental().await.unwrap());
        let before = store.footprint().await.expect("test: footprint");

        before_serving(&store).await; // one pragma read, no rebuild
        let after = store.footprint().await.expect("test: footprint after");
        assert_eq!(after.file_bytes, before.file_bytes, "file untouched");
        assert_eq!(after.free_bytes, before.free_bytes, "freelist untouched");
    }
}
