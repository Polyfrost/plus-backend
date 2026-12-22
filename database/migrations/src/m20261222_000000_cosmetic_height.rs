use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Cosmetic {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum CosmeticGroup {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum HeightRange {
	HeightMin,
	HeightMax,
}

#[derive(DeriveIden)]
enum PlayerCosmeticHeight {
	Table,
	Id,
	PlayerId,
	CosmeticId,
	CosmeticGroupId,
	Height,
	UpdatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for table in [Cosmetic::Table.into_iden(), CosmeticGroup::Table.into_iden()] {
			let both_or_neither = Expr::col(HeightRange::HeightMin)
				.is_null()
				.eq(Expr::col(HeightRange::HeightMax).is_null());
			manager
				.alter_table(
					Table::alter()
						.table(table)
						.add_column(ColumnDef::new(HeightRange::HeightMin).small_integer().null())
						.add_column(
							ColumnDef::new(HeightRange::HeightMax)
								.small_integer()
								.null()
								.check(
									both_or_neither
										.and(Expr::col(HeightRange::HeightMin).lte(0))
										.and(Expr::col(HeightRange::HeightMax).gte(0))
										.and(
											Expr::col(HeightRange::HeightMin)
												.lt(Expr::col(HeightRange::HeightMax)),
										),
								),
						)
						.to_owned(),
				)
				.await?;
		}

		manager
			.create_table(
				Table::create()
					.table(PlayerCosmeticHeight::Table)
					.col(
						ColumnDef::new(PlayerCosmeticHeight::Id)
							.integer()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(PlayerCosmeticHeight::PlayerId)
							.integer()
							.not_null(),
					)
					.col(ColumnDef::new(PlayerCosmeticHeight::CosmeticId).integer().null())
					.col(
						ColumnDef::new(PlayerCosmeticHeight::CosmeticGroupId)
							.integer()
							.null(),
					)
					.col(
						ColumnDef::new(PlayerCosmeticHeight::Height)
							.small_integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PlayerCosmeticHeight::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.check(
						Expr::col(PlayerCosmeticHeight::CosmeticId)
							.is_null()
							.ne(Expr::col(PlayerCosmeticHeight::CosmeticGroupId).is_null()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerCosmeticHeight::Table, PlayerCosmeticHeight::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerCosmeticHeight::Table, PlayerCosmeticHeight::CosmeticId)
							.to(Cosmetic::Table, Cosmetic::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(
								PlayerCosmeticHeight::Table,
								PlayerCosmeticHeight::CosmeticGroupId,
							)
							.to(CosmeticGroup::Table, CosmeticGroup::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		for (name, column) in [
			("cosmetic", PlayerCosmeticHeight::CosmeticId),
			("group", PlayerCosmeticHeight::CosmeticGroupId),
		] {
			let column = column.into_iden();
			manager
				.create_index(
					Index::create()
						.name(format!("uq_player_cosmetic_height_{name}"))
						.table(PlayerCosmeticHeight::Table)
						.col(PlayerCosmeticHeight::PlayerId)
						.col(column.clone())
						.unique()
						.to_owned(),
				)
				.await?;
			manager
				.create_index(
					Index::create()
						.name(format!("idx_player_cosmetic_height_{name}"))
						.table(PlayerCosmeticHeight::Table)
						.col(column)
						.to_owned(),
				)
				.await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(PlayerCosmeticHeight::Table).to_owned())
			.await?;
		for table in [Cosmetic::Table.into_iden(), CosmeticGroup::Table.into_iden()] {
			manager
				.alter_table(
					Table::alter()
						.table(table)
						.drop_column(HeightRange::HeightMax)
						.drop_column(HeightRange::HeightMin)
						.to_owned(),
				)
				.await?;
		}
		Ok(())
	}
}
