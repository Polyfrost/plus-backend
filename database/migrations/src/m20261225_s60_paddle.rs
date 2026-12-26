use sea_orm_migration::{prelude::*, sea_query::extension::postgres::Type};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
struct PaddleMatchStatus;

#[derive(DeriveIden)]
enum PaddleMatches {
	Table,
	Id,
	ChallengerId,
	OpponentId,
	Status,
	ChallengerAllowsViewers,
	OpponentAllowsViewers,
	ViewerIds,
	ChallengerReport,
	OpponentReport,
	WinnerId,
	RatingChange,
	CreatedAt,
	StartedAt,
	ReportedAt,
	EndedAt,
}

#[derive(DeriveIden)]
enum PaddleRatings {
	Table,
	PlayerId,
	Rating,
	Wins,
	Losses,
}

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	PaddleMatchId,
}

const CHALLENGER_INDEX: &str = "paddle_matches_challenger_id_created_at_idx";
const OPPONENT_INDEX: &str = "paddle_matches_opponent_id_idx";
const ENDED_INDEX: &str = "paddle_matches_ended_at_idx";
const MESSAGE_INDEX: &str = "group_messages_paddle_match_id_idx";
const MESSAGE_FK: &str = "group_messages_paddle_match_id_fkey";
const ONE_LIVE_CHALLENGER: &str = "CREATE UNIQUE INDEX paddle_matches_live_challenger_id_idx \
	 ON paddle_matches (challenger_id) WHERE ended_at IS NULL";
const ONE_LIVE_OPPONENT: &str = "CREATE UNIQUE INDEX paddle_matches_live_opponent_id_idx \
	 ON paddle_matches (opponent_id) WHERE status = 'playing'";

fn statuses() -> [Alias; 6] {
	[
		"waiting", "playing", "finished", "declined", "expired", "void",
	]
	.map(Alias::new)
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(PaddleMatchStatus)
					.values(statuses())
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(PaddleMatches::Table)
					.col(
						ColumnDef::new(PaddleMatches::Id)
							.uuid()
							.not_null()
							.primary_key(),
					)
					.col(
						ColumnDef::new(PaddleMatches::ChallengerId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PaddleMatches::OpponentId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PaddleMatches::Status)
							.enumeration(PaddleMatchStatus, statuses())
							.not_null(),
					)
					.col(
						ColumnDef::new(PaddleMatches::ChallengerAllowsViewers)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(PaddleMatches::OpponentAllowsViewers)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(PaddleMatches::ViewerIds)
							.array(ColumnType::Integer)
							.not_null()
							.default(Expr::cust("'{}'")),
					)
					.col(
						ColumnDef::new(PaddleMatches::ChallengerReport)
							.array(ColumnType::Integer),
					)
					.col(
						ColumnDef::new(PaddleMatches::OpponentReport)
							.array(ColumnType::Integer),
					)
					.col(ColumnDef::new(PaddleMatches::WinnerId).integer())
					.col(ColumnDef::new(PaddleMatches::RatingChange).integer())
					.col(
						ColumnDef::new(PaddleMatches::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(PaddleMatches::StartedAt)
							.timestamp_with_time_zone(),
					)
					.col(
						ColumnDef::new(PaddleMatches::ReportedAt)
							.timestamp_with_time_zone(),
					)
					.col(
						ColumnDef::new(PaddleMatches::EndedAt).timestamp_with_time_zone(),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PaddleMatches::Table, PaddleMatches::ChallengerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PaddleMatches::Table, PaddleMatches::OpponentId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PaddleMatches::Table, PaddleMatches::WinnerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(PaddleRatings::Table)
					.col(
						ColumnDef::new(PaddleRatings::PlayerId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(
						ColumnDef::new(PaddleRatings::Rating)
							.integer()
							.not_null()
							.default(1000),
					)
					.col(
						ColumnDef::new(PaddleRatings::Wins)
							.integer()
							.not_null()
							.default(0),
					)
					.col(
						ColumnDef::new(PaddleRatings::Losses)
							.integer()
							.not_null()
							.default(0),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PaddleRatings::Table, PaddleRatings::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.add_column(
						ColumnDef::new(GroupMessages::PaddleMatchId).uuid().null(),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name(MESSAGE_FK)
							.from_tbl(GroupMessages::Table)
							.from_col(GroupMessages::PaddleMatchId)
							.to_tbl(PaddleMatches::Table)
							.to_col(PaddleMatches::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(MESSAGE_INDEX)
					.table(GroupMessages::Table)
					.col(GroupMessages::PaddleMatchId)
					.and_where(Expr::col(GroupMessages::PaddleMatchId).is_not_null())
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(CHALLENGER_INDEX)
					.table(PaddleMatches::Table)
					.col(PaddleMatches::ChallengerId)
					.col(PaddleMatches::CreatedAt)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(OPPONENT_INDEX)
					.table(PaddleMatches::Table)
					.col(PaddleMatches::OpponentId)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(ENDED_INDEX)
					.table(PaddleMatches::Table)
					.col(PaddleMatches::EndedAt)
					.to_owned(),
			)
			.await?;
		let db = manager.get_connection();
		db.execute_unprepared(ONE_LIVE_CHALLENGER).await?;
		db.execute_unprepared(ONE_LIVE_OPPONENT).await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.drop_column(GroupMessages::PaddleMatchId)
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(PaddleRatings::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(PaddleMatches::Table).to_owned())
			.await?;
		manager
			.drop_type(Type::drop().name(PaddleMatchStatus).to_owned())
			.await
	}
}
