//! `SeaORM` Entity

use super::sea_orm_active_enums::DeletionRequestStatus;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "deletion_request")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	pub user_id: Option<i32>,
	pub status: DeletionRequestStatus,
	#[sea_orm(column_type = "Text", nullable)]
	pub reason: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub resolved_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User,
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
