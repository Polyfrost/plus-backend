//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "premium_reward")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	pub month: Option<Date>,
	#[sea_orm(column_type = "JsonBinary")]
	pub rewards: Json,
	pub enabled: bool,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::premium_reward_grant::Entity")]
	PremiumRewardGrant,
}

impl Related<super::premium_reward_grant::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::PremiumRewardGrant.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
