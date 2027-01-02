use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_macro_images")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub macro_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub file_name: String,
	#[sea_orm(column_type = "Text")]
	pub content_type: String,
	pub size_bytes: i64,
	#[sea_orm(column_type = "Text")]
	pub s3_key: String,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_macros::Entity",
		from = "Column::MacroId",
		to = "super::support_macros::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportMacros
}

impl Related<super::support_macros::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMacros.def() }
}

impl ActiveModelBehavior for ActiveModel {}
