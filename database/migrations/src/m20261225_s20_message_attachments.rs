use sea_orm_migration::{prelude::*, sea_query::extension::postgres::Type};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Groups {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	Id,
	ContentGenerated,
}

#[derive(DeriveIden)]
enum ReportMessages {
	Table,
	Id,
}

#[derive(DeriveIden)]
struct MessageAttachmentKind;

#[derive(DeriveIden)]
enum GroupMessageAttachments {
	Table,
	Id,
	GroupId,
	UploaderId,
	MessageId,
	ReportMessageId,
	Kind,
	ContentType,
	SizeBytes,
	Width,
	Height,
	LengthMs,
	Waveform,
	FileKey,
	CreatedAt,
}

const GROUP_INDEX: &str = "group_message_attachments_group_id_idx";
const UPLOADER_INDEX: &str = "group_message_attachments_uploader_id_created_at_idx";
const UNUSED_INDEX: &str = "group_message_attachments_unused_idx";

fn kinds() -> [Alias; 2] {
	["photo", "voice"].map(Alias::new)
}

/// Rows outlive what they belong to, so the sweeper can still find their files.
fn owner(
	column: GroupMessageAttachments,
	table: impl IntoTableRef,
	id: impl IntoIden,
) -> ForeignKeyCreateStatement {
	ForeignKey::create()
		.from(GroupMessageAttachments::Table, column)
		.to(table, id)
		.on_delete(ForeignKeyAction::SetNull)
		.to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.add_column(
						ColumnDef::new(GroupMessages::ContentGenerated)
							.boolean()
							.not_null()
							.default(false),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_type(
				Type::create()
					.as_enum(MessageAttachmentKind)
					.values(kinds())
					.to_owned(),
			)
			.await?;

		use GroupMessageAttachments as Column;
		manager
			.create_table(
				Table::create()
					.table(Column::Table)
					.col(ColumnDef::new(Column::Id).uuid().not_null().primary_key())
					.col(ColumnDef::new(Column::GroupId).integer().null())
					.col(ColumnDef::new(Column::UploaderId).integer().null())
					.col(
						ColumnDef::new(Column::MessageId)
							.big_integer()
							.null()
							.unique_key(),
					)
					.col(
						ColumnDef::new(Column::ReportMessageId)
							.big_integer()
							.null()
							.unique_key(),
					)
					.col(
						ColumnDef::new(Column::Kind)
							.enumeration(MessageAttachmentKind, kinds())
							.not_null(),
					)
					.col(ColumnDef::new(Column::ContentType).text().not_null())
					.col(ColumnDef::new(Column::SizeBytes).integer().not_null())
					.col(ColumnDef::new(Column::Width).integer().null())
					.col(ColumnDef::new(Column::Height).integer().null())
					.col(ColumnDef::new(Column::LengthMs).integer().null())
					.col(ColumnDef::new(Column::Waveform).binary().null())
					.col(ColumnDef::new(Column::FileKey).text().not_null())
					.col(
						ColumnDef::new(Column::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(&mut owner(Column::GroupId, Groups::Table, Groups::Id))
					.foreign_key(&mut owner(Column::UploaderId, User::Table, User::Id))
					.foreign_key(&mut owner(
						Column::MessageId,
						GroupMessages::Table,
						GroupMessages::Id,
					))
					.foreign_key(&mut owner(
						Column::ReportMessageId,
						ReportMessages::Table,
						ReportMessages::Id,
					))
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(GROUP_INDEX)
					.table(Column::Table)
					.col(Column::GroupId)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(UPLOADER_INDEX)
					.table(Column::Table)
					.col(Column::UploaderId)
					.col(Column::CreatedAt)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(UNUSED_INDEX)
					.table(Column::Table)
					.col(Column::CreatedAt)
					.and_where(Expr::col(Column::MessageId).is_null())
					.and_where(Expr::col(Column::ReportMessageId).is_null())
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(GroupMessageAttachments::Table)
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(MessageAttachmentKind).to_owned())
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.drop_column(GroupMessages::ContentGenerated)
					.to_owned(),
			)
			.await
	}
}
