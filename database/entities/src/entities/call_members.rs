use super::sea_orm_active_enums::CallMemberState;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "call_members")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub call_id: Uuid,
	#[sea_orm(primary_key, auto_increment = false)]
	pub player_id: i32,
	pub state: CallMemberState,
	pub joined_at: Option<DateTimeWithTimeZone>,
	pub left_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::calls::Entity",
		from = "Column::CallId",
		to = "super::calls::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Calls,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::PlayerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
}

impl Related<super::calls::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Calls.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
