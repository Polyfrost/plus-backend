use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Set on the anonymous row a GDPR erasure leaves behind.
#[derive(DeriveIden)]
enum User {
	Table,
	ErasedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(User::Table)
					.add_column_if_not_exists(
						ColumnDef::new(User::ErasedAt).timestamp_with_time_zone().null(),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(Table::alter().table(User::Table).drop_column(User::ErasedAt).to_owned())
			.await
	}
}
