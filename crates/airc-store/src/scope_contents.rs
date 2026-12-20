//! What a scope's store file holds, read without writing it.
//!
//! A card checkout's own `.airc/events.sqlite` is deleted with the checkout when the card is
//! finished (`airc-cli` worktree retirement). A message published while no peer is reachable is not
//! queued anywhere else: the author's transcript is its only copy until a peer pulls it
//! (`airc-lib` backfill). So the store is only deleted when it holds no event at all.

use std::path::Path;

use sea_orm::{ConnectOptions, Database, EntityTrait};

use crate::entities::{bus_event, event};
use crate::error::StoreError;

/// Whether the store file at `path` holds any event, in its transcript or its bus tier. The file is
/// opened read-only and is never created, migrated or checkpointed; a store that cannot be read that
/// way is an error, and the caller keeps it.
///
/// A store is in WAL mode, and a closed one has two shapes. Closed cleanly, its log was checkpointed
/// and removed: the main file is the whole store, and SQLite reads it without a log only as an
/// immutable file. Left by a process that was stopped, its log is still beside it: a read-only
/// connection reads through it (the M5, 2026-12-11: of 193 card scopes 189 had their log and 4 did
/// not, and those 4 refused a plain read-only open).
pub async fn holds_events(path: &Path) -> Result<bool, StoreError> {
    let path = path.to_owned();
    let mut log = path.clone().into_os_string();
    log.push("-wal");
    let whole_in_its_file = !Path::new(&log).exists();
    let mut opts = ConnectOptions::new("sqlite::memory:".to_owned());
    opts.max_connections(1).sqlx_logging(false);
    opts.map_sqlx_sqlite_opts(move |_| {
        crate::bus_sink::read_only_options(&path).immutable(whole_in_its_file)
    });
    let db = Database::connect(opts).await?;
    let held = event::Entity::find().one(&db).await?.is_some()
        || bus_event::Entity::find().one(&db).await?.is_some();
    db.close().await?;
    Ok(held)
}
