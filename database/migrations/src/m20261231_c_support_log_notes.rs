use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "CREATE TABLE support_log_notes (
		attachment_id uuid PRIMARY KEY REFERENCES support_attachments (id) ON DELETE CASCADE,
		notes jsonb NOT NULL,
		partial boolean NOT NULL,
		model text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now()
	);";

const DOWN: &str = "DROP TABLE support_log_notes;";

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
