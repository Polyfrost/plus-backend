//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "api_token")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text")]
	pub label: String,
	#[sea_orm(column_type = "Text", unique)]
	pub token_hash: String,
	pub exempt_prefixes: Vec<String>,
	pub created_at: DateTimeWithTimeZone,
	pub revoked_at: Option<DateTimeWithTimeZone>,
	pub scopes: Vec<String>,
	pub role_id: Option<i32>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::role::Entity",
		from = "Column::RoleId",
		to = "super::role::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	Role,
}

impl Related<super::role::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Role.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
