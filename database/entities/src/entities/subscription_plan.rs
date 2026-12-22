//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "subscription_plan")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub description: Option<String>,
	pub interval_months: i32,
	pub trial_days: Option<i32>,
	#[sea_orm(column_type = "Float", nullable)]
	pub base_price: Option<f32>,
	#[sea_orm(column_type = "Text", nullable, unique)]
	pub store_product_id: Option<String>,
	pub enabled: bool,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::subscription::Entity")]
	Subscription,
}

impl Related<super::subscription::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Subscription.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
