use sea_orm_migration::{prelude::*, sea_query::extension::postgres::Type};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Groups {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	Id,
}

#[derive(DeriveIden)]
struct ChatGameStatus;

#[derive(DeriveIden)]
enum ChatGames {
	Table,
	Id,
	GroupId,
	MessageId,
	Kind,
	State,
	Preview,
	StarterId,
	OpponentId,
	NextPlayerId,
	Turn,
	Status,
	WinnerId,
	CreatedAt,
	UpdatedAt,
}

const GROUP_INDEX: &str = "chat_games_group_id_starter_id_idx";
const STARTER_INDEX: &str = "chat_games_starter_id_idx";
const OPPONENT_INDEX: &str = "chat_games_opponent_id_idx";

fn statuses() -> [Alias; 4] {
	["open", "active", "finished", "expired"].map(Alias::new)
}

fn owned_by(
	column: ChatGames,
	table: impl IntoTableRef,
	id: impl IntoIden,
) -> ForeignKeyCreateStatement {
	ForeignKey::create()
		.from(ChatGames::Table, column)
		.to(table, id)
		.on_delete(ForeignKeyAction::Cascade)
		.to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		use ChatGames as Column;

		manager
			.create_type(
				Type::create()
					.as_enum(ChatGameStatus)
					.values(statuses())
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(Column::Table)
					.col(ColumnDef::new(Column::Id).uuid().not_null().primary_key())
					.col(ColumnDef::new(Column::GroupId).integer().not_null())
					.col(
						ColumnDef::new(Column::MessageId)
							.big_integer()
							.not_null()
							.unique_key(),
					)
					.col(ColumnDef::new(Column::Kind).text().not_null())
					.col(ColumnDef::new(Column::State).text().not_null())
					.col(ColumnDef::new(Column::Preview).text().not_null())
					.col(ColumnDef::new(Column::StarterId).integer().not_null())
					.col(ColumnDef::new(Column::OpponentId).integer().null())
					.col(ColumnDef::new(Column::NextPlayerId).integer().null())
					.col(ColumnDef::new(Column::Turn).integer().not_null())
					.col(
						ColumnDef::new(Column::Status)
							.enumeration(ChatGameStatus, statuses())
							.not_null(),
					)
					.col(ColumnDef::new(Column::WinnerId).integer().null())
					.col(
						ColumnDef::new(Column::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(Column::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(&mut owned_by(
						Column::GroupId,
						Groups::Table,
						Groups::Id,
					))
					.foreign_key(&mut owned_by(
						Column::MessageId,
						GroupMessages::Table,
						GroupMessages::Id,
					))
					.foreign_key(&mut owned_by(Column::StarterId, User::Table, User::Id))
					.foreign_key(&mut owned_by(Column::OpponentId, User::Table, User::Id))
					.foreign_key(&mut owned_by(
						Column::NextPlayerId,
						User::Table,
						User::Id,
					))
					.foreign_key(&mut owned_by(Column::WinnerId, User::Table, User::Id))
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(GROUP_INDEX)
					.table(Column::Table)
					.col(Column::GroupId)
					.col(Column::StarterId)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(STARTER_INDEX)
					.table(Column::Table)
					.col(Column::StarterId)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(OPPONENT_INDEX)
					.table(Column::Table)
					.col(Column::OpponentId)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(ChatGames::Table).to_owned())
			.await?;
		manager
			.drop_type(Type::drop().name(ChatGameStatus).to_owned())
			.await
	}
}
