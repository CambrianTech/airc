//! `machine_leases` table: one exclusive resource on this machine and its holder's incarnation.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "machine_leases")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub resource: String,
    pub holder_pid: i64,
    pub holder_started: i64,
    pub request_id: Uuid,
    pub granted_at_ms: i64,
    pub renewed_at_ms: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
