use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Claims are matched to their slot by its label, so an old label would let a winner claim twice.
const UP: &str = "UPDATE event_claim SET slot = 'Loot Token' FROM event \
	WHERE event.id = event_claim.event_id AND event.config->>'kind' = 'lucky_drop' \
		AND event_claim.slot = 'Lucky drop';";

const DOWN: &str = "UPDATE event_claim SET slot = 'Lucky drop' FROM event \
	WHERE event.id = event_claim.event_id AND event.config->>'kind' = 'lucky_drop' \
		AND event_claim.slot = 'Loot Token';";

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
