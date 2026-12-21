use super::sea_orm_active_enums::{ImpersonationMode, ImpersonationVia};
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "staff_impersonations")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub staff_user_id: Option<i32>,
	pub target_user_id: Option<i32>,
	pub mode: ImpersonationMode,
	#[sea_orm(column_type = "Text")]
	pub reason: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub full_reason: Option<String>,
	pub via: ImpersonationVia,
	pub started_at: DateTimeWithTimeZone,
	pub expires_at: DateTimeWithTimeZone,
	pub ended_at: Option<DateTimeWithTimeZone>,
	pub ended_by: Option<i32>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::StaffUserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User1,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::TargetUserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User2,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::EndedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User3,
}

impl ActiveModelBehavior for ActiveModel {}
