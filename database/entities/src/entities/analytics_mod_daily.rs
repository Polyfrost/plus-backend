use sea_orm::entity::prelude::*;

/// A materialized view. The empty `mod_id` row of a day counts its reporting players.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "analytics_mod_daily")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub day: Date,
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub mod_id: String,
	pub players: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
