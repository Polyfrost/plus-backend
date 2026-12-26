use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum GroupMessageReads {
	Table,
	ReceiptAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessageReads::Table)
					.add_column(
						ColumnDef::new(GroupMessageReads::ReceiptAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessageReads::Table)
					.drop_column(GroupMessageReads::ReceiptAt)
					.to_owned(),
			)
			.await
	}
}
