use sea_orm_migration::{
	prelude::*,
	sea_orm::{DbBackend, Statement}
};

#[derive(DeriveMigrationName)]
pub struct Migration;

struct Macro {
	name: &'static str,
	body: &'static str
}

const ADDED: &[Macro] = &[
	Macro {
		name: "Disable external mods",
		body: "Let's check if a mod you added is causing this:\n1. In OneClient, open \
		       your instance and go to Mods, then the Local tab.\n2. Right-click any \
		       mod and pick Select all, then press Disable.\n3. Do the same in the \
		       Online tab.\n4. Start the game and try again.\nYour mods aren't deleted. \
		       You can turn them back on the same way. Did that fix it?"
	},
	Macro {
		name: "Find the mod causing it",
		body: "OneClient can find the mod that causes this for you:\n1. Close the game. \
		       In OneClient, open your instance's Settings.\n2. Next to Mod \
		       Diagnostics, press Start the process, then Start.\n3. Launch the game, \
		       check if the problem happens, close it and answer the question.\n4. \
		       Repeat until it names a mod.\nYour mods are put back when it ends. Which \
		       mod did it find?"
	},
	Macro {
		name: "Verify files",
		body: "Some of the game's files may be broken or missing. Close the game, open \
		       your instance's Settings in OneClient and press Verify Files. It takes a \
		       few minutes and downloads anything broken again. Then start the game and \
		       let us know if it still happens."
	},
	Macro {
		name: "Open the instance folder",
		body: "To open your instance's folder, go to your instances in OneClient, pick \
		       the instance and press the folder button next to Launch. Your mods, \
		       config, logs and crash-reports folders are in there."
	},
	Macro {
		name: "Add your own mods",
		body: "You can add your own mods to an instance. In OneClient, open the \
		       instance and go to Mods:\n- To download one, open the Online tab and \
		       press Add Content.\n- If you already have the file, open the Local tab \
		       and press Add from file, or drag the file onto the window.\nThe mod has \
		       to be made for the same Minecraft version and loader as the instance."
	},
	Macro {
		name: "Copy mods to another version",
		body: "OneClient can copy mods, resource packs and shaders you installed in the \
		       launcher to another instance. Close the game, open the Settings of the \
		       instance you want to copy to, press Migrate... and pick the instance to \
		       copy from. That one isn't changed."
	},
	Macro {
		name: "Share an instance",
		body: "To share your setup, open your instance's Settings in OneClient and \
		       press Share... next to Share Instance. You get a code friends can use in \
		       OneClient, or you can save it as a file for other launchers. Your worlds \
		       aren't included."
	}
];

const INSERT: &str = "INSERT INTO support_macros (id, name, body, actions) SELECT \
                      gen_random_uuid(), $1, $2, '{}'::jsonb WHERE NOT EXISTS (SELECT 1 \
                      FROM support_macros WHERE lower(name) = lower($1))";

const DELETE: &str = "DELETE FROM support_macros m WHERE m.name = $1 AND m.body = $2 \
                      AND m.actions = '{}'::jsonb AND NOT EXISTS (SELECT 1 FROM \
                      support_rules r WHERE r.macro_id = m.id)";

async fn run(manager: &SchemaManager<'_>, sql: &str) -> Result<(), DbErr> {
	for seed in ADDED {
		manager
			.get_connection()
			.execute(Statement::from_sql_and_values(DbBackend::Postgres, sql, [
				seed.name.into(),
				seed.body.into()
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
