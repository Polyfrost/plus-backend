use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_friction_issues (
		id uuid PRIMARY KEY,
		pattern text NOT NULL,
		repo text NOT NULL,
		number integer,
		tickets bigint NOT NULL,
		total bigint NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		closed_at timestamptz
	)",
	"CREATE UNIQUE INDEX support_friction_issues_open ON support_friction_issues \
	 (pattern) WHERE closed_at IS NULL",
	// These are fixed in the release that adds this table. Closed rows this high keep
	// them from being filed on the weeks before it.
	"INSERT INTO support_friction_issues (id, pattern, repo, tickets, total, closed_at) \
	 SELECT gen_random_uuid(), pattern, 'Polyfrost/support-agent', 1000000, 1, now() \
	 FROM unnest(ARRAY['person_before_reply', 'person_after_file_request', \
	 'bug_not_filed']) AS pattern"
];

const DOWN: &str = "DROP TABLE IF EXISTS support_friction_issues";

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
		manager.get_connection().execute_unprepared(DOWN).await?;
		Ok(())
	}
}
