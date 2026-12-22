use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum DiscountRedemption {
	Table,
	TransactionId,
}

const INDEX: &str = "discount_redemption_transaction_id_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_index(
				Index::create()
					.name(INDEX)
					.table(DiscountRedemption::Table)
					.col(DiscountRedemption::TransactionId)
					.and_where(Expr::col(DiscountRedemption::TransactionId).is_not_null())
					.if_not_exists()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_index(Index::drop().if_exists().name(INDEX).to_owned())
			.await
	}
}
