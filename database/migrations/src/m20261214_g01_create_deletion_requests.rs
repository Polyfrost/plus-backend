use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

use crate::m20250917_163702_create_users_table::User;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct DeletionRequestStatus;

#[derive(DeriveIden, EnumIter)]
enum DeletionRequestStatusVariants {
	Pending,
	Cancelled,
	Completed,
	Rejected,
}

/// A player's own GDPR erasure request.
#[derive(DeriveIden)]
enum DeletionRequest {
	Table,
	Id,
	/// Nulled when the account is erased, so the request outlives it.
	UserId,
	Status,
	Reason,
	CreatedAt,
	ResolvedAt,
}

const ONE_PENDING_IDX: &str = "deletion_request_one_pending_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(DeletionRequestStatus)
					.values(DeletionRequestStatusVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(DeletionRequest::Table)
					.col(
						ColumnDef::new(DeletionRequest::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(DeletionRequest::UserId).integer())
					.col(
						ColumnDef::new(DeletionRequest::Status)
							.custom(DeletionRequestStatus)
							.not_null()
							.default(Expr::val("pending").as_enum(DeletionRequestStatus)),
					)
					.col(ColumnDef::new(DeletionRequest::Reason).text())
					.col(
						ColumnDef::new(DeletionRequest::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(ColumnDef::new(DeletionRequest::ResolvedAt).timestamp_with_time_zone())
					.foreign_key(
						ForeignKey::create()
							.from(DeletionRequest::Table, DeletionRequest::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name(ONE_PENDING_IDX)
					.table(DeletionRequest::Table)
					.col(DeletionRequest::UserId)
					.unique()
					.and_where(
						Expr::col(DeletionRequest::Status)
							.eq(Expr::val("pending").as_enum(DeletionRequestStatus)),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(DeletionRequest::Table).to_owned())
			.await?;
		manager
			.drop_type(Type::drop().name(DeletionRequestStatus).to_owned())
			.await
	}
}
