use sea_orm_migration::prelude::{extension::postgres::Type, *};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum SubscriptionPlan {
	Table,
	Id,
	Name,
	Description,
	IntervalMonths,
	TrialDays,
	BasePrice,
	StoreProductId,
	Enabled,
	CreatedAt,
}

#[derive(DeriveIden)]
enum PremiumReward {
	Table,
	Id,
	Name,
	Month,
	Rewards,
	Enabled,
	CreatedAt,
}

#[derive(DeriveIden)]
enum PremiumRewardGrant {
	Table,
	RewardId,
	UserId,
	Granted,
	GrantedAt,
}

#[derive(DeriveIden)]
enum SubscriptionTrial {
	Table,
	Id,
	ProviderTrialId,
	PlayerId,
	PlanId,
	Status,
	EndsAt,
	CreatedAt,
	UpdatedAt,
}

#[derive(DeriveIden)]
enum ProductSettings {
	Table,
	CosmeticId,
	CosmeticGroupId,
	BundleId,
	PlanId,
	SubscriptionMonths,
}

#[derive(DeriveIden)]
enum ProductRegionPrice {
	Table,
	CosmeticId,
	CosmeticGroupId,
	BundleId,
	PlanId,
	PaynowRegionId,
}

#[derive(DeriveIden)]
enum TransactionLine {
	Table,
	PlanId,
}

#[derive(DeriveIden)]
enum Subscription {
	Table,
	BundleId,
	PlanId,
}

#[derive(DeriveIden)]
enum Role {
	Table,
	BadgeAssetId,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Asset {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum TransactionProvider {
	#[sea_orm(iden = "transaction_provider")]
	Enum,
	#[sea_orm(iden = "subscription")]
	Subscription,
}

const REGION_PRICE_PLAN_IDX: &str = "product_region_price_plan";
const TRIAL_PLAYER_IDX: &str = "subscription_trial_player_idx";
const REWARD_GRANT_USER_IDX: &str = "premium_reward_grant_user_idx";

/// sea-query cannot drop a CHECK, and these were created unnamed.
const DROP_ONE_PRODUCT_CHECKS: &str = "
DO $$
DECLARE c record;
BEGIN
	FOR c IN
		SELECT conname, conrelid::regclass AS tbl FROM pg_constraint
		WHERE contype = 'c'
			AND conrelid IN ('product_settings'::regclass, 'product_region_price'::regclass)
			AND pg_get_constraintdef(oid) LIKE '%num_nonnulls%'
	LOOP
		EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', c.tbl, c.conname);
	END LOOP;
END $$;
";

fn exactly_one(columns: [SimpleExpr; 4]) -> SimpleExpr {
	Expr::expr(Func::cust(Alias::new("num_nonnulls")).args(columns)).eq(1)
}

/// Bundle plans have no equivalent here, so refuse to drop any in use.
async fn ensure_no_bundle_plans(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
	let in_use = |table: DynIden, column: DynIden| {
		Query::select()
			.expr(Expr::val(1))
			.from(table)
			.and_where(Expr::col(column).is_not_null())
			.limit(1)
			.to_owned()
	};
	let db = manager.get_connection();
	for query in [
		in_use(Subscription::Table.into_iden(), Subscription::BundleId.into_iden()),
		in_use(
			ProductSettings::Table.into_iden(),
			ProductSettings::SubscriptionMonths.into_iden(),
		),
	] {
		if db.query_one(manager.get_database_backend().build(&query)).await?.is_some() {
			return Err(DbErr::Migration(
				"bundles are still sold as subscriptions; move them to plans first".to_owned(),
			));
		}
	}
	Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		ensure_no_bundle_plans(manager).await?;
		manager
			.alter_type(
				Type::alter()
					.name(TransactionProvider::Enum)
					.add_value(TransactionProvider::Subscription)
					.if_not_exists(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(SubscriptionPlan::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(SubscriptionPlan::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(SubscriptionPlan::Name).text().not_null())
					.col(ColumnDef::new(SubscriptionPlan::Description).text().null())
					.col(
						ColumnDef::new(SubscriptionPlan::IntervalMonths)
							.integer()
							.not_null()
							.check(Expr::col(SubscriptionPlan::IntervalMonths).gte(1)),
					)
					.col(
						ColumnDef::new(SubscriptionPlan::TrialDays)
							.integer()
							.null()
							.check(
								Expr::col(SubscriptionPlan::TrialDays)
									.is_null()
									.or(Expr::col(SubscriptionPlan::TrialDays).gte(1)),
							),
					)
					.col(ColumnDef::new(SubscriptionPlan::BasePrice).float().null())
					.col(
						ColumnDef::new(SubscriptionPlan::StoreProductId)
							.text()
							.null()
							.unique_key(),
					)
					.col(
						ColumnDef::new(SubscriptionPlan::Enabled)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(SubscriptionPlan::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.to_owned(),
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared(DROP_ONE_PRODUCT_CHECKS)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(ProductSettings::Table)
					.drop_column(ProductSettings::SubscriptionMonths)
					.add_column(
						ColumnDef::new(ProductSettings::PlanId)
							.integer()
							.null()
							.unique_key()
							.check(exactly_one([
								Expr::col(ProductSettings::CosmeticId).into(),
								Expr::col(ProductSettings::CosmeticGroupId).into(),
								Expr::col(ProductSettings::BundleId).into(),
								Expr::col(ProductSettings::PlanId).into(),
							])),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(ProductSettings::Table)
							.from_col(ProductSettings::PlanId)
							.to_tbl(SubscriptionPlan::Table)
							.to_col(SubscriptionPlan::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(ProductRegionPrice::Table)
					.add_column(
						ColumnDef::new(ProductRegionPrice::PlanId)
							.integer()
							.null()
							.check(exactly_one([
								Expr::col(ProductRegionPrice::CosmeticId).into(),
								Expr::col(ProductRegionPrice::CosmeticGroupId).into(),
								Expr::col(ProductRegionPrice::BundleId).into(),
								Expr::col(ProductRegionPrice::PlanId).into(),
							])),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(ProductRegionPrice::Table)
							.from_col(ProductRegionPrice::PlanId)
							.to_tbl(SubscriptionPlan::Table)
							.to_col(SubscriptionPlan::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name(REGION_PRICE_PLAN_IDX)
					.table(ProductRegionPrice::Table)
					.col(ProductRegionPrice::PlanId)
					.col(ProductRegionPrice::PaynowRegionId)
					.unique()
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(TransactionLine::Table)
					.add_column(ColumnDef::new(TransactionLine::PlanId).integer().null())
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(TransactionLine::Table)
							.from_col(TransactionLine::PlanId)
							.to_tbl(SubscriptionPlan::Table)
							.to_col(SubscriptionPlan::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(Subscription::Table)
					.drop_column(Subscription::BundleId)
					.add_column(ColumnDef::new(Subscription::PlanId).integer().null())
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(Subscription::Table)
							.from_col(Subscription::PlanId)
							.to_tbl(SubscriptionPlan::Table)
							.to_col(SubscriptionPlan::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(SubscriptionTrial::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(SubscriptionTrial::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(SubscriptionTrial::ProviderTrialId)
							.text()
							.not_null()
							.unique_key(),
					)
					.col(
						ColumnDef::new(SubscriptionTrial::PlayerId)
							.integer()
							.not_null(),
					)
					.col(ColumnDef::new(SubscriptionTrial::PlanId).integer().null())
					.col(ColumnDef::new(SubscriptionTrial::Status).text().not_null())
					.col(
						ColumnDef::new(SubscriptionTrial::EndsAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(
						ColumnDef::new(SubscriptionTrial::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(SubscriptionTrial::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(SubscriptionTrial::Table, SubscriptionTrial::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(SubscriptionTrial::Table, SubscriptionTrial::PlanId)
							.to(SubscriptionPlan::Table, SubscriptionPlan::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.if_not_exists()
					.name(TRIAL_PLAYER_IDX)
					.table(SubscriptionTrial::Table)
					.col(SubscriptionTrial::PlayerId)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PremiumReward::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PremiumReward::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(PremiumReward::Name).text().not_null())
					.col(ColumnDef::new(PremiumReward::Month).date().null())
					.col(
						ColumnDef::new(PremiumReward::Rewards)
							.json_binary()
							.not_null(),
					)
					.col(
						ColumnDef::new(PremiumReward::Enabled)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(PremiumReward::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(PremiumRewardGrant::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PremiumRewardGrant::RewardId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PremiumRewardGrant::UserId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PremiumRewardGrant::Granted)
							.json_binary()
							.not_null(),
					)
					.col(
						ColumnDef::new(PremiumRewardGrant::GrantedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.primary_key(
						Index::create()
							.col(PremiumRewardGrant::RewardId)
							.col(PremiumRewardGrant::UserId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PremiumRewardGrant::Table, PremiumRewardGrant::RewardId)
							.to(PremiumReward::Table, PremiumReward::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PremiumRewardGrant::Table, PremiumRewardGrant::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.if_not_exists()
					.name(REWARD_GRANT_USER_IDX)
					.table(PremiumRewardGrant::Table)
					.col(PremiumRewardGrant::UserId)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(Role::Table)
					.add_column(ColumnDef::new(Role::BadgeAssetId).integer().null())
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(Role::Table)
							.from_col(Role::BadgeAssetId)
							.to_tbl(Asset::Table)
							.to_col(Asset::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await
	}

	// Postgres cannot drop an enum value, and the old one-product checks are
	// not restored.
	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(Role::Table)
					.drop_column(Role::BadgeAssetId)
					.to_owned(),
			)
			.await?;
		for table in [
			PremiumRewardGrant::Table.into_iden(),
			PremiumReward::Table.into_iden(),
			SubscriptionTrial::Table.into_iden(),
		] {
			manager
				.drop_table(Table::drop().table(table).to_owned())
				.await?;
		}
		manager
			.alter_table(
				Table::alter()
					.table(Subscription::Table)
					.drop_column(Subscription::PlanId)
					.add_column(ColumnDef::new(Subscription::BundleId).integer().null())
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(TransactionLine::Table)
					.drop_column(TransactionLine::PlanId)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(ProductRegionPrice::Table)
					.drop_column(ProductRegionPrice::PlanId)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(ProductSettings::Table)
					.drop_column(ProductSettings::PlanId)
					.add_column(
						ColumnDef::new(ProductSettings::SubscriptionMonths)
							.integer()
							.null(),
					)
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(SubscriptionPlan::Table).to_owned())
			.await
	}
}
