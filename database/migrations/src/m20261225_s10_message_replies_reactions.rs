use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	Id,
	ReplyToId,
}

#[derive(DeriveIden)]
enum GroupMessageReads {
	Table,
	ReceiptMessageId,
}

#[derive(DeriveIden)]
enum SocialSettings {
	Table,
	ReadReceipts,
}

#[derive(DeriveIden)]
enum GroupMessageReactions {
	Table,
	MessageId,
	UserId,
	Emoji,
	CreatedAt,
}

const REPLY_FK: &str = "group_messages_reply_to_id_fkey";
const REPLY_INDEX: &str = "group_messages_reply_to_id_idx";
const RECEIPT_FK: &str = "group_message_reads_receipt_message_id_fkey";
const RECEIPT_INDEX: &str = "group_message_reads_receipt_message_id_idx";
const REACTIONS_USER_INDEX: &str = "group_message_reactions_user_id_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.add_column(
						ColumnDef::new(GroupMessages::ReplyToId)
							.big_integer()
							.null(),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name(REPLY_FK)
							.from_tbl(GroupMessages::Table)
							.from_col(GroupMessages::ReplyToId)
							.to_tbl(GroupMessages::Table)
							.to_col(GroupMessages::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(REPLY_INDEX)
					.table(GroupMessages::Table)
					.col(GroupMessages::ReplyToId)
					.and_where(Expr::col(GroupMessages::ReplyToId).is_not_null())
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(GroupMessageReads::Table)
					.add_column(
						ColumnDef::new(GroupMessageReads::ReceiptMessageId)
							.big_integer()
							.null(),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name(RECEIPT_FK)
							.from_tbl(GroupMessageReads::Table)
							.from_col(GroupMessageReads::ReceiptMessageId)
							.to_tbl(GroupMessages::Table)
							.to_col(GroupMessages::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(RECEIPT_INDEX)
					.table(GroupMessageReads::Table)
					.col(GroupMessageReads::ReceiptMessageId)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(SocialSettings::Table)
					.add_column(
						ColumnDef::new(SocialSettings::ReadReceipts)
							.boolean()
							.not_null()
							.default(true),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GroupMessageReactions::Table)
					.col(
						ColumnDef::new(GroupMessageReactions::MessageId)
							.big_integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GroupMessageReactions::UserId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GroupMessageReactions::Emoji)
							.text()
							.not_null(),
					)
					.col(
						ColumnDef::new(GroupMessageReactions::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.primary_key(
						Index::create()
							.col(GroupMessageReactions::MessageId)
							.col(GroupMessageReactions::UserId)
							.col(GroupMessageReactions::Emoji),
					)
					.foreign_key(
						ForeignKey::create()
							.from(
								GroupMessageReactions::Table,
								GroupMessageReactions::MessageId,
							)
							.to(GroupMessages::Table, GroupMessages::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(
								GroupMessageReactions::Table,
								GroupMessageReactions::UserId,
							)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(REACTIONS_USER_INDEX)
					.table(GroupMessageReactions::Table)
					.col(GroupMessageReactions::UserId)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(GroupMessageReactions::Table).to_owned())
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(SocialSettings::Table)
					.drop_column(SocialSettings::ReadReceipts)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessageReads::Table)
					.drop_column(GroupMessageReads::ReceiptMessageId)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.drop_column(GroupMessages::ReplyToId)
					.to_owned(),
			)
			.await
	}
}
