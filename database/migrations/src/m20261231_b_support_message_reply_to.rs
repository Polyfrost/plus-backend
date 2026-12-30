use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_messages ADD COLUMN IF NOT EXISTS reply_to_id bigint \
	 REFERENCES support_messages (id) ON DELETE SET NULL",
	"CREATE INDEX IF NOT EXISTS support_messages_reply_to_id_idx ON support_messages \
	 (reply_to_id) WHERE reply_to_id IS NOT NULL",
	"ALTER TABLE support_queued_messages ADD COLUMN IF NOT EXISTS reply_to_id bigint \
	 REFERENCES support_messages (id) ON DELETE SET NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_queued_messages DROP COLUMN IF EXISTS reply_to_id",
	"ALTER TABLE support_messages DROP COLUMN IF EXISTS reply_to_id"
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
