use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum AnalyticsDaily {
	Table,
	PeakConcurrent,
	OwnedItems,
}

#[derive(DeriveIden)]
enum AnalyticsJobState {
	Table,
	JobName,
}

const ANALYTICS_DAILY_JOB: &str = "analytics_daily";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsDaily::Table)
					.add_column(
						ColumnDef::new(AnalyticsDaily::PeakConcurrent)
							.integer()
							.not_null()
							.default(0),
					)
					.add_column(
						ColumnDef::new(AnalyticsDaily::OwnedItems)
							.json_binary()
							.null(),
					)
					.to_owned(),
			)
			.await?;

		manager
			.exec_stmt(
				Query::delete()
					.from_table(AnalyticsJobState::Table)
					.and_where(
						Expr::col(AnalyticsJobState::JobName).eq(ANALYTICS_DAILY_JOB),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsDaily::Table)
					.drop_column(AnalyticsDaily::OwnedItems)
					.drop_column(AnalyticsDaily::PeakConcurrent)
					.to_owned(),
			)
			.await
	}
}
