//! Machine leases: one exclusive resource on this machine and the incarnation that holds it
//! (MACHINE-WORKSPACE.md §4, card ff5d9be8).

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(MachineLeases::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(MachineLeases::Resource)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(MachineLeases::HolderPid)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(MachineLeases::HolderStarted)
                            .big_integer()
                            .not_null(),
                    )
                    .col(ColumnDef::new(MachineLeases::RequestId).uuid().not_null())
                    .col(
                        ColumnDef::new(MachineLeases::GrantedAtMs)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(MachineLeases::RenewedAtMs)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(MachineLeases::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum MachineLeases {
    Table,
    Resource,
    HolderPid,
    HolderStarted,
    RequestId,
    GrantedAtMs,
    RenewedAtMs,
}
