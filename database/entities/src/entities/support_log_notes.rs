use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_log_notes")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub attachment_id: Uuid,
	#[sea_orm(column_type = "JsonBinary")]
	pub notes: Json,
	pub partial: bool,
	#[sea_orm(column_type = "Text")]
	pub model: String,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_attachments::Entity",
		from = "Column::AttachmentId",
		to = "super::support_attachments::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportAttachments
}

impl Related<super::support_attachments::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportAttachments.def() }
}

impl ActiveModelBehavior for ActiveModel {}
