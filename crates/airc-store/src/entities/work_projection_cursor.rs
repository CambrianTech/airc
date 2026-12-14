//! `work_projection_cursors` table: the last event a room's board rows were folded through, advanced
//! in that event's transaction, and whether the rows are live through it or owed a rebuild.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "work_projection_cursors")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub room_id: Uuid,
    /// The last event the rows hold, all three set or none: none is a room whose rebuild has
    /// folded nothing yet.
    pub epoch: Option<i64>,
    pub counter: Option<i64>,
    pub event_id: Option<Uuid>,
    /// The rows' state as `airc-work-store` codes it: live through this cursor, or stale (a
    /// rebuild owes the room; no append folds past it until the rebuild ends).
    pub state: i16,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
