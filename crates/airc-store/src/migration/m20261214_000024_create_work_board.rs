//! The work board as rows the daemon's ingest updates in place (`rust-sqlite-substrate.md`, "The work
//! board is rows"): cards with the columns their listings select on, every other keyed board record,
//! the board's append-only history, and each room's projection watermark.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(WorkCards::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(WorkCards::RoomId).uuid().not_null())
                    .col(ColumnDef::new(WorkCards::CardId).uuid().not_null())
                    .col(ColumnDef::new(WorkCards::State).small_integer().not_null())
                    .col(
                        ColumnDef::new(WorkCards::Priority)
                            .small_integer()
                            .not_null(),
                    )
                    .col(ColumnDef::new(WorkCards::Owner).uuid().null())
                    .col(ColumnDef::new(WorkCards::ClaimId).uuid().null())
                    .col(
                        ColumnDef::new(WorkCards::LeaseExpiresAtMs)
                            .big_integer()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(WorkCards::ActivityAtMs)
                            .big_integer()
                            .not_null(),
                    )
                    .col(ColumnDef::new(WorkCards::Reviews).uuid().null())
                    .col(ColumnDef::new(WorkCards::Record).binary().not_null())
                    .primary_key(
                        Index::create()
                            .col(WorkCards::RoomId)
                            .col(WorkCards::CardId),
                    )
                    .to_owned(),
            )
            .await?;
        // One state is one ordered walk: room, state, priority, newest activity, card id.
        manager
            .create_index(
                Index::create()
                    .name("idx_work_cards_listing")
                    .table(WorkCards::Table)
                    .col(WorkCards::RoomId)
                    .col(WorkCards::State)
                    .col(WorkCards::Priority)
                    .col((WorkCards::ActivityAtMs, IndexOrder::Desc))
                    .col(WorkCards::CardId)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;
        // The review cards of a parent.
        manager
            .create_index(
                Index::create()
                    .name("idx_work_cards_reviews")
                    .table(WorkCards::Table)
                    .col(WorkCards::RoomId)
                    .col(WorkCards::Reviews)
                    .if_not_exists()
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(WorkRecords::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(WorkRecords::RoomId).uuid().not_null())
                    .col(ColumnDef::new(WorkRecords::Kind).small_integer().not_null())
                    .col(ColumnDef::new(WorkRecords::RecordKey).binary().not_null())
                    .col(ColumnDef::new(WorkRecords::Record).binary().not_null())
                    .primary_key(
                        Index::create()
                            .col(WorkRecords::RoomId)
                            .col(WorkRecords::Kind)
                            .col(WorkRecords::RecordKey),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(WorkHistory::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(WorkHistory::RoomId).uuid().not_null())
                    .col(ColumnDef::new(WorkHistory::Kind).small_integer().not_null())
                    .col(ColumnDef::new(WorkHistory::Seq).big_integer().not_null())
                    .col(ColumnDef::new(WorkHistory::Record).binary().not_null())
                    .primary_key(
                        Index::create()
                            .col(WorkHistory::RoomId)
                            .col(WorkHistory::Kind)
                            .col(WorkHistory::Seq),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(WorkProjectionCursors::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(WorkProjectionCursors::RoomId)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(WorkProjectionCursors::Epoch)
                            .big_integer()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(WorkProjectionCursors::Counter)
                            .big_integer()
                            .null(),
                    )
                    .col(ColumnDef::new(WorkProjectionCursors::EventId).uuid().null())
                    .col(
                        ColumnDef::new(WorkProjectionCursors::State)
                            .small_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [
            WorkCards::Table.into_iden(),
            WorkRecords::Table.into_iden(),
            WorkHistory::Table.into_iden(),
            WorkProjectionCursors::Table.into_iden(),
        ] {
            manager
                .drop_table(Table::drop().table(table).to_owned())
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum WorkCards {
    Table,
    RoomId,
    CardId,
    State,
    Priority,
    Owner,
    ClaimId,
    LeaseExpiresAtMs,
    ActivityAtMs,
    Reviews,
    Record,
}

#[derive(DeriveIden)]
enum WorkRecords {
    Table,
    RoomId,
    Kind,
    RecordKey,
    Record,
}

#[derive(DeriveIden)]
enum WorkHistory {
    Table,
    RoomId,
    Kind,
    Seq,
    Record,
}

#[derive(DeriveIden)]
enum WorkProjectionCursors {
    Table,
    RoomId,
    Epoch,
    Counter,
    EventId,
    State,
}
