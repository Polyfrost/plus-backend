//! `SeaORM` Entity

use super::sea_orm_active_enums::MessageDeletedBy;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "group_messages")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub group_id: i32,
	pub sender_id: i32,
	pub content: String,
	pub sent_at: DateTimeWithTimeZone,
	pub edited_at: Option<DateTimeWithTimeZone>,
	pub deleted_at: Option<DateTimeWithTimeZone>,
	pub idempotency_key: Option<Uuid>,
	pub session_invite_id: Option<i32>,
	pub sent_by_id: Option<i32>,
	pub deleted_by: Option<MessageDeletedBy>,
	pub impersonation_id: Option<Uuid>,
	pub sent_by_token_id: Option<i32>,
	pub reply_to_id: Option<i64>,
	pub content_generated: bool,
	pub paddle_match_id: Option<Uuid>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::groups::Entity",
		from = "Column::GroupId",
		to = "super::groups::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Groups,
	#[sea_orm(
		belongs_to = "super::paddle_matches::Entity",
		from = "Column::PaddleMatchId",
		to = "super::paddle_matches::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	PaddleMatches,
	#[sea_orm(
		belongs_to = "Entity",
		from = "Column::ReplyToId",
		to = "Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SelfRef,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::SenderId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Sender,
	#[sea_orm(
		belongs_to = "super::session_invites::Entity",
		from = "Column::SessionInviteId",
		to = "super::session_invites::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SessionInvites,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::SentById",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User2,
}

impl Related<super::groups::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Groups.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
