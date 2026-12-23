//! `checkout_retirements` table: one checkout on this machine that its retirement removed.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "checkout_retirements")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub instance: Uuid,
    pub repo: String,
    pub card: Uuid,
    pub claim: Option<Uuid>,
    pub retained_branch: Option<String>,
    pub retired_at_ms: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
