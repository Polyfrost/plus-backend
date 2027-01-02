use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "CREATE TABLE support_macro_images (
		id uuid PRIMARY KEY,
		macro_id uuid NOT NULL REFERENCES support_macros (id) ON DELETE CASCADE,
		file_name text NOT NULL,
		content_type text NOT NULL,
		size_bytes bigint NOT NULL,
		s3_key text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now()
	);
	CREATE INDEX support_macro_images_macro_idx ON support_macro_images (macro_id);";

const DOWN: &str = "DROP TABLE support_macro_images;";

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
