//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "dm_delegates")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub owner_id: i32,
	#[sea_orm(primary_key, auto_increment = false)]
	pub delegate_id: i32,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::OwnerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User1,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::DelegateId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User2,
}

impl ActiveModelBehavior for ActiveModel {}
