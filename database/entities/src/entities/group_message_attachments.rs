use super::sea_orm_active_enums::MessageAttachmentKind;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "group_message_attachments")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub group_id: Option<i32>,
	pub uploader_id: Option<i32>,
	#[sea_orm(unique)]
	pub message_id: Option<i64>,
	#[sea_orm(unique)]
	pub report_message_id: Option<i64>,
	pub kind: MessageAttachmentKind,
	#[sea_orm(column_type = "Text")]
	pub content_type: String,
	pub size_bytes: i32,
	pub width: Option<i32>,
	pub height: Option<i32>,
	pub length_ms: Option<i32>,
	#[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
	pub waveform: Option<Vec<u8>>,
	#[sea_orm(column_type = "Text")]
	pub file_key: String,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::group_messages::Entity",
		from = "Column::MessageId",
		to = "super::group_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	GroupMessages,
	#[sea_orm(
		belongs_to = "super::groups::Entity",
		from = "Column::GroupId",
		to = "super::groups::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	Groups,
	#[sea_orm(
		belongs_to = "super::report_messages::Entity",
		from = "Column::ReportMessageId",
		to = "super::report_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	ReportMessages,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UploaderId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User,
}

impl Related<super::group_messages::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GroupMessages.def()
	}
}

impl Related<super::groups::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Groups.def()
	}
}

impl Related<super::report_messages::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::ReportMessages.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
