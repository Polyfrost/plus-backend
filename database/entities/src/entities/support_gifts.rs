use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_gifts")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub player_id: i32,
	pub cosmetic_id: Option<i32>,
	#[sea_orm(column_type = "Text")]
	pub cosmetic_name: String,
	pub ticket_id: Option<Uuid>,
	pub transaction_id: Option<i32>,
	pub given_by: Option<i32>,
	#[sea_orm(column_type = "Text")]
	pub reason: String,
	pub created_at: DateTimeWithTimeZone,
	pub revoked_at: Option<DateTimeWithTimeZone>,
	pub revoked_by: Option<i32>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::cosmetic::Entity",
		from = "Column::CosmeticId",
		to = "super::cosmetic::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	Cosmetic,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::transaction::Entity",
		from = "Column::TransactionId",
		to = "super::transaction::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	Transaction,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::GivenBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	GivenBy,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::PlayerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Player,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::RevokedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	RevokedBy
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
