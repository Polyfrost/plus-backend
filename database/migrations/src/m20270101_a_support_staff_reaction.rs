use sea_orm_migration::prelude::*;

use crate::enum_guard::refuse_if_used;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		db.execute_unprepared(
			"ALTER TABLE support_messages ADD COLUMN IF NOT EXISTS staff_reaction text"
		)
		.await?;
		db.execute_unprepared(
			"ALTER TYPE support_delivery_kind ADD VALUE IF NOT EXISTS 'react'"
		)
		.await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		refuse_if_used(manager, "support_delivery_kind", &["react"]).await?;
		manager
			.get_connection()
			.execute_unprepared(
				"ALTER TABLE support_messages DROP COLUMN IF EXISTS staff_reaction"
			)
			.await?;
		Ok(())
	}
}
