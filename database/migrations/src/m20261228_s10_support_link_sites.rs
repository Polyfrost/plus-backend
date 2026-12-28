use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Approvals are deleted with their ticket, so dismissals have their own table.
const UP: &str = "ALTER TABLE support_link_approvals
		ADD COLUMN reason text,
		ADD COLUMN suggest_site boolean NOT NULL DEFAULT false;
	CREATE TABLE support_dismissed_link_sites (
		host text PRIMARY KEY,
		dismissed_at timestamptz NOT NULL DEFAULT now()
	);";

const DOWN: &str = "DROP TABLE support_dismissed_link_sites;
	ALTER TABLE support_link_approvals
		DROP COLUMN suggest_site,
		DROP COLUMN reason;";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(UP).await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(DOWN).await?;
		Ok(())
	}
}
