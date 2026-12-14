//! `work_cards` table: A work card: the columns its listings select on, and the card itself (CBOR).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "work_cards")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub room_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub card_id: Uuid,
    pub state: i16,
    pub priority: i16,
    pub owner: Option<Uuid>,
    pub claim_id: Option<Uuid>,
    pub lease_expires_at_ms: Option<i64>,
    pub activity_at_ms: i64,
    pub reviews: Option<Uuid>,
    pub record: Vec<u8>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
