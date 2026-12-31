use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "ALTER TABLE support_tickets ADD COLUMN filing_since timestamptz;
	CREATE INDEX support_tickets_filing_idx ON support_tickets (filing_since)
		WHERE filing_since IS NOT NULL;
	ALTER TABLE support_agent_turns ADD COLUMN filing boolean NOT NULL DEFAULT false;";

const DOWN: &str = "ALTER TABLE support_agent_turns DROP COLUMN filing;
	ALTER TABLE support_tickets DROP COLUMN filing_since;";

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
