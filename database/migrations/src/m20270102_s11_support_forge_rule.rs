use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

const ANY_FML_CLASS: &str =
	r#"{"log_signatures":["MinecraftForge v\\d","net\\.minecraftforge\\.fml"]}"#;

/// ForgeCompat has FML's classes too, so on Fabric they show up in stack traces.
/// These lines only come from the Forge loader itself.
const FORGE_LOADER: &str = concat!(
	r#"{"log_signatures":["#,
	r#""MinecraftForge v\\d","#,
	r#""Forge Mod Loader version \\d","#,
	r#""tweak class name net\\.minecraftforge\\.fml","#,
	r#""--fml\\.forgeVersion","#,
	r#""Client brand changed to '[^']*\\bforge\\b"]}"#
);

/// Only the seeded pattern is replaced. One that staff changed stays.
const REPLACE: &str = "UPDATE support_rules SET match = $2::jsonb, updated_at = now() \
                       WHERE name = 'Forge' AND match = $1::jsonb";

async fn replace(
	manager: &SchemaManager<'_>,
	from: &str,
	to: &str
) -> Result<(), DbErr> {
	manager
		.get_connection()
		.execute(Statement::from_sql_and_values(DbBackend::Postgres, REPLACE, [
			from.into(),
			to.into()
		]))
		.await?;
	Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		replace(manager, ANY_FML_CLASS, FORGE_LOADER).await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		replace(manager, FORGE_LOADER, ANY_FML_CLASS).await
	}
}
