use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_crash_fingerprints")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub fingerprint: String,
	pub project_id: Option<Uuid>,
	#[sea_orm(column_type = "Text")]
	pub exception: String,
	pub frames: Vec<String>,
	pub first_seen_at: DateTimeWithTimeZone,
	pub last_seen_at: DateTimeWithTimeZone,
	pub versions: Json,
	pub issue_id: Option<Uuid>,
	pub ignored_at: Option<DateTimeWithTimeZone>,
	pub ignored_by: Option<i32>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::IgnoredBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
