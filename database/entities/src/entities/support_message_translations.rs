use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_message_translations")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub message_id: i64,
	#[sea_orm(column_type = "Text")]
	pub target_language: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub source_language: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub content: Option<String>,
	pub claimed_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_messages::Entity",
		from = "Column::MessageId",
		to = "super::support_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportMessages
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl ActiveModelBehavior for ActiveModel {}
