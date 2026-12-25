use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Every live token gets a role of its own with the permissions it had, ranked
/// no higher than any existing role, so it still only reaches unranked players.
const UP: &[&str] = &[
	"ALTER TABLE api_token ADD COLUMN role_id integer REFERENCES role(id) ON DELETE SET NULL",
	"CREATE INDEX api_token_role ON api_token (role_id)",
	"INSERT INTO role (name, position, permissions)
		SELECT left('API token ' || id || ': ' || label, 64),
			(SELECT LEAST(0, min(position)) FROM role), permissions
		FROM api_token WHERE permissions <> 0 AND revoked_at IS NULL",
	"UPDATE api_token t SET role_id = r.id FROM role r
		WHERE t.permissions <> 0 AND t.revoked_at IS NULL
			AND r.name = left('API token ' || t.id || ': ' || t.label, 64)",
	"ALTER TABLE api_token DROP COLUMN permissions",
];

const DOWN: &[&str] = &[
	"ALTER TABLE api_token ADD COLUMN permissions bigint NOT NULL DEFAULT 0",
	"UPDATE api_token t SET permissions = r.permissions FROM role r WHERE r.id = t.role_id",
	"DELETE FROM role r USING api_token t
		WHERE r.id = t.role_id AND r.name = left('API token ' || t.id || ': ' || t.label, 64)",
	"ALTER TABLE api_token DROP COLUMN role_id",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for statement in UP {
			manager.get_connection().execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for statement in DOWN {
			manager.get_connection().execute_unprepared(statement).await?;
		}
		Ok(())
	}
}
