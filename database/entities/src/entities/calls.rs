use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "calls")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub group_id: i32,
	pub starter_id: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub started_at: Option<DateTimeWithTimeZone>,
	pub ended_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::call_members::Entity")]
	CallMembers,
	#[sea_orm(
		belongs_to = "super::groups::Entity",
		from = "Column::GroupId",
		to = "super::groups::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Groups,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::StarterId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	Starter,
}

impl Related<super::call_members::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::CallMembers.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
