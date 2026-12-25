use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// The query builder has no syntax for materialized views. The empty `mod_id`
/// row of a day counts its reporting players.
const VIEW: &str = "CREATE MATERIALIZED VIEW analytics_mod_daily AS \
	SELECT (reported_at AT TIME ZONE 'UTC')::date AS day, \
		coalesce(mod_id, '') AS mod_id, \
		count(DISTINCT player_id) AS players \
	FROM player_mod \
	GROUP BY GROUPING SETS ((1, player_mod.mod_id), (1))";

#[derive(DeriveIden)]
enum AnalyticsModDaily {
	Table,
	Day,
	ModId,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(VIEW).await?;
		// Refreshing concurrently requires a unique index.
		manager
			.create_index(
				Index::create()
					.name("analytics_mod_daily_day_mod_id_idx")
					.table(AnalyticsModDaily::Table)
					.col(AnalyticsModDaily::Day)
					.col(AnalyticsModDaily::ModId)
					.unique()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared("DROP MATERIALIZED VIEW analytics_mod_daily")
			.await?;
		Ok(())
	}
}
