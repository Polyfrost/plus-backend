use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "ALTER TABLE support_tickets ADD COLUMN whispered_at timestamptz;
	CREATE INDEX support_tickets_whispered_idx ON support_tickets (whispered_at)
		WHERE whispered_at IS NOT NULL;
	ALTER TABLE support_agent_turns
		ADD COLUMN whisper boolean NOT NULL DEFAULT false,
		ADD COLUMN answer_id bigint REFERENCES support_messages (id) ON DELETE SET NULL;
	CREATE INDEX support_agent_turns_answer_idx ON support_agent_turns (answer_id)
		WHERE answer_id IS NOT NULL;
	CREATE INDEX support_screenings_due ON support_screenings (ticket_id)
		WHERE state IN ('pending', 'withheld');";

const DOWN: &str = "DROP INDEX support_screenings_due;
	ALTER TABLE support_agent_turns
		DROP COLUMN answer_id,
		DROP COLUMN whisper;
	ALTER TABLE support_tickets DROP COLUMN whispered_at;";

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
