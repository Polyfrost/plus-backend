use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE event_roll (
		event_id integer NOT NULL REFERENCES event(id) ON DELETE CASCADE,
		user_id integer NOT NULL REFERENCES \"user\"(id) ON DELETE CASCADE,
		day date NOT NULL,
		chance double precision NOT NULL,
		won boolean NOT NULL,
		rolled_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (event_id, user_id, day)
	)",
	"CREATE INDEX event_roll_user ON event_roll (user_id)",
	"CREATE TABLE player_bias (
		user_id integer PRIMARY KEY REFERENCES \"user\"(id) ON DELETE CASCADE,
		multiplier double precision NOT NULL CHECK (multiplier > 0),
		note text,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
];

const DOWN: &[&str] = &["DROP TABLE player_bias", "DROP TABLE event_roll"];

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
