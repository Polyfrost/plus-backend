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
enum Calls {
	Table,
	Id,
	GroupId,
	StarterId,
	CreatedAt,
	StartedAt,
	EndedAt,
}

#[derive(DeriveIden)]
struct CallMemberState;

#[derive(DeriveIden)]
enum CallMembers {
	Table,
	CallId,
	PlayerId,
	State,
	JoinedAt,
	LeftAt,
}

const GROUP_INDEX: &str = "calls_group_id_idx";
const STARTER_INDEX: &str = "calls_starter_id_created_at_idx";
const PLAYER_INDEX: &str = "call_members_player_id_call_id_idx";
const ONE_LIVE_CALL: &str = "CREATE UNIQUE INDEX calls_live_group_id_idx ON calls (group_id) WHERE ended_at IS NULL";
const ONE_JOINED_CALL: &str = "CREATE UNIQUE INDEX call_members_joined_player_id_idx \
	 ON call_members (player_id) WHERE state = 'joined'";

fn states() -> [Alias; 5] {
	["ringing", "joined", "declined", "missed", "left"].map(Alias::new)
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(CallMemberState)
					.values(states())
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(Calls::Table)
					.col(ColumnDef::new(Calls::Id).uuid().not_null().primary_key())
					.col(ColumnDef::new(Calls::GroupId).integer().not_null())
					.col(ColumnDef::new(Calls::StarterId).integer().null())
					.col(
						ColumnDef::new(Calls::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(ColumnDef::new(Calls::StartedAt).timestamp_with_time_zone())
					.col(ColumnDef::new(Calls::EndedAt).timestamp_with_time_zone())
					.foreign_key(
						ForeignKey::create()
							.from(Calls::Table, Calls::GroupId)
							.to(Groups::Table, Groups::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Calls::Table, Calls::StarterId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(CallMembers::Table)
					.col(ColumnDef::new(CallMembers::CallId).uuid().not_null())
					.col(ColumnDef::new(CallMembers::PlayerId).integer().not_null())
					.col(
						ColumnDef::new(CallMembers::State)
							.enumeration(CallMemberState, states())
							.not_null(),
					)
					.col(ColumnDef::new(CallMembers::JoinedAt).timestamp_with_time_zone())
					.col(ColumnDef::new(CallMembers::LeftAt).timestamp_with_time_zone())
					.primary_key(
						Index::create()
							.col(CallMembers::CallId)
							.col(CallMembers::PlayerId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(CallMembers::Table, CallMembers::CallId)
							.to(Calls::Table, Calls::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(CallMembers::Table, CallMembers::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(GROUP_INDEX)
					.table(Calls::Table)
					.col(Calls::GroupId)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(STARTER_INDEX)
					.table(Calls::Table)
					.col(Calls::StarterId)
					.col(Calls::CreatedAt)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(PLAYER_INDEX)
					.table(CallMembers::Table)
					.col(CallMembers::PlayerId)
					.col(CallMembers::CallId)
					.to_owned(),
			)
			.await?;
		let db = manager.get_connection();
		db.execute_unprepared(ONE_LIVE_CALL).await?;
		db.execute_unprepared(ONE_JOINED_CALL).await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(CallMembers::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(Calls::Table).to_owned())
			.await?;
		manager
			.drop_type(Type::drop().name(CallMemberState).to_owned())
			.await
	}
}
