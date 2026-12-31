use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_friction_issues")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub pattern: String,
	#[sea_orm(column_type = "Text")]
	pub repo: String,
	pub number: Option<i32>,
	pub tickets: i64,
	pub total: i64,
	pub created_at: DateTimeWithTimeZone,
	pub closed_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
