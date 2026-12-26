use super::sea_orm_active_enums::PaddleMatchStatus;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "paddle_matches")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub challenger_id: i32,
	pub opponent_id: i32,
	pub status: PaddleMatchStatus,
	pub challenger_allows_viewers: bool,
	pub opponent_allows_viewers: bool,
	pub viewer_ids: Vec<i32>,
	/// The points of the challenger and the opponent, as the challenger reported them.
	pub challenger_report: Option<Vec<i32>>,
	/// The points of the challenger and the opponent, as the opponent reported them.
	pub opponent_report: Option<Vec<i32>>,
	pub winner_id: Option<i32>,
	pub rating_change: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub started_at: Option<DateTimeWithTimeZone>,
	pub reported_at: Option<DateTimeWithTimeZone>,
	pub ended_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ChallengerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Challenger,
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
		from = "Column::WinnerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Winner,
}

impl ActiveModelBehavior for ActiveModel {}
