use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE IF NOT EXISTS support_message_translations (id bigserial PRIMARY KEY, \
	 message_id bigint NOT NULL REFERENCES support_messages (id) ON DELETE CASCADE, \
	 target_language text NOT NULL, source_language text, content text, claimed_at \
	 timestamptz NOT NULL, UNIQUE (message_id, target_language))",
	"ALTER TABLE support_staff_status ADD COLUMN IF NOT EXISTS languages text[]"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_staff_status DROP COLUMN IF EXISTS languages",
	"DROP TABLE IF EXISTS support_message_translations"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in UP {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in DOWN {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}
}
