use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// The gifts a player holds count against a limit across all their tickets, so a
// deleted ticket or cosmetic leaves its gift in place.
const UP: &str = "CREATE TABLE support_gifts (
		id uuid PRIMARY KEY,
		player_id integer NOT NULL REFERENCES \"user\" (id) ON DELETE CASCADE,
		cosmetic_id integer REFERENCES cosmetic (id) ON DELETE SET NULL,
		cosmetic_name text NOT NULL,
		ticket_id uuid REFERENCES support_tickets (id) ON DELETE SET NULL,
		transaction_id integer REFERENCES \"transaction\" (id) ON DELETE SET NULL,
		given_by integer REFERENCES \"user\" (id) ON DELETE SET NULL,
		reason text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		revoked_at timestamptz,
		revoked_by integer REFERENCES \"user\" (id) ON DELETE SET NULL
	);
	CREATE INDEX support_gifts_player_held ON support_gifts (player_id) WHERE revoked_at IS \
                  NULL;";

const DOWN: &str = "DROP TABLE support_gifts;";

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
