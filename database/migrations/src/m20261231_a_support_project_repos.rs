use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const FORGECOMPAT: &str = "UPDATE support_projects SET github_repo = \
                           'Polyfrost/ForgeCompat' WHERE slug = 'forgecompat' AND \
                           github_repo IS NULL";

/// The 1.8.9 build has the same mod ID and Modrinth project as Polydium, so it
/// has no mod IDs or keywords here: logs and messages keep pointing at
/// Polydium.
const POLYDIUM_LEGACY: &str =
	"INSERT INTO support_projects (id, slug, name, github_repo, release_source, \
	 release_ref, in_oneclient_bundles, mod_ids, keywords) VALUES (gen_random_uuid(), \
	 'polydium-legacy', 'Polydium (Minecraft 1.8.9)', 'Polyfrost/Polydium-Legacy', \
	 'modrinth', 'hbSfT032', true, '{}', '{}') ON CONFLICT (slug) DO NOTHING";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		db.execute_unprepared(FORGECOMPAT).await?;
		db.execute_unprepared(POLYDIUM_LEGACY).await?;
		Ok(())
	}

	/// Staff may have edited these rows and issues may point at them, so they
	/// stay.
	async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> { Ok(()) }
}
