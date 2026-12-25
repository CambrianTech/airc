//! Checkout retirements: the affirmative record that a checkout on this machine was removed
//! (continuum card 8f4d85b9; UNIFIED-PAGING.md, "A checkout has one lifecycle owner").

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(CheckoutRetirements::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(CheckoutRetirements::Instance)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(CheckoutRetirements::Repo)
                            .string()
                            .not_null(),
                    )
                    .col(ColumnDef::new(CheckoutRetirements::Card).uuid().not_null())
                    .col(ColumnDef::new(CheckoutRetirements::Claim).uuid())
                    .col(ColumnDef::new(CheckoutRetirements::RetainedBranch).string())
                    .col(
                        ColumnDef::new(CheckoutRetirements::RetiredAtMs)
                            .big_integer()
                            .not_null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(CheckoutRetirements::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum CheckoutRetirements {
    Table,
    Instance,
    Repo,
    Card,
    Claim,
    RetainedBranch,
    RetiredAtMs,
}
