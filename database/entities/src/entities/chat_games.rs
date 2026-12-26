use super::sea_orm_active_enums::ChatGameStatus;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "chat_games")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub group_id: i32,
	#[sea_orm(unique)]
	pub message_id: i64,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	#[sea_orm(column_type = "Text")]
	pub state: String,
	#[sea_orm(column_type = "Text")]
	pub preview: String,
	pub starter_id: i32,
	pub opponent_id: Option<i32>,
	pub next_player_id: Option<i32>,
	pub turn: i32,
	pub status: ChatGameStatus,
	pub winner_id: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::group_messages::Entity",
		from = "Column::MessageId",
		to = "super::group_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	GroupMessages,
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
		on_delete = "Cascade"
	)]
	Starter,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::OpponentId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Opponent,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::NextPlayerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	NextPlayer,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::WinnerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Winner,
}

impl ActiveModelBehavior for ActiveModel {}
