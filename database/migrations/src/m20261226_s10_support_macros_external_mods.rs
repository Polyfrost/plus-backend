use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct Macro {
	name: &'static str,
	body: &'static str,
	actions: &'static str
}

const ADDED: &[Macro] = &[
	Macro {
		name: "Disable external mods",
		body: "Sometimes mods you add yourself clash with OneClient and cause crashes \
		       or other issues, so we want to know if it still happens without them. In \
		       the launcher, open your instance, go to the Mods tab, and disable \
		       everything under Local and Online. Then tell us if it still happens.",
		actions: "{}"
	},
	Macro {
		name: "Urchin tags and appeals",
		body: "Urchin isn't run by Polyfrost, so we can't see, change or remove its \
		       tags. To appeal a tag, please ask in Urchin's own Discord server.",
		actions: r#"{"status":"resolved","resolution":"answered"}"#
	}
];

const INSERT: &str = "INSERT INTO support_macros (id, name, body, actions) SELECT \
                      gen_random_uuid(), $1, $2, $3::jsonb WHERE NOT EXISTS (SELECT 1 \
                      FROM support_macros WHERE lower(name) = lower($1))";

const DELETE: &str = "DELETE FROM support_macros m WHERE m.name = $1 AND m.body = $2 \
                      AND m.actions = $3::jsonb AND NOT EXISTS (SELECT 1 FROM \
                      support_rules r WHERE r.macro_id = m.id)";

async fn run(manager: &SchemaManager<'_>, sql: &str) -> Result<(), DbErr> {
	for seed in ADDED {
		manager
			.get_connection()
			.execute(Statement::from_sql_and_values(DbBackend::Postgres, sql, [
				seed.name.into(),
				seed.body.into(),
				seed.actions.into()
			]))
			.await?;
	}
	Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		run(manager, INSERT).await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		run(manager, DELETE).await
	}
}
