//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "premium_reward_grant")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub reward_id: i32,
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	#[sea_orm(column_type = "JsonBinary")]
	pub granted: Json,
	pub granted_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::premium_reward::Entity",
		from = "Column::RewardId",
		to = "super::premium_reward::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	PremiumReward,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
}

impl Related<super::premium_reward::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::PremiumReward.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
