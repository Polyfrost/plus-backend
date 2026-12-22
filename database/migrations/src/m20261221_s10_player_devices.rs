use sea_orm_migration::prelude::*;

use crate::m20250917_163702_create_users_table::User;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PlayerDevice {
	Table,
	PlayerId,
	Cpu,
	CpuCores,
	RamGb,
	Gpu,
	Os,
	FirstSeenAt,
	LastSeenAt,
}

#[derive(DeriveIden)]
enum PlayerAddress {
	Table,
	PlayerId,
	IpHash,
	LastSeenAt,
}

#[derive(DeriveIden)]
enum PerfReport {
	Table,
	PlayerId,
	Cpu,
	CpuCores,
	Gpu,
	Os,
	ReportedAt,
}

#[derive(DeriveIden)]
enum PerfPlayerDay {
	Table,
	PlayerId,
	Cpu,
	Gpu,
	FirstSeen,
	LastSeen,
}

#[derive(DeriveIden)]
enum GiftCodeAttempt {
	Table,
	UserId,
	IpHash,
	AttemptedAt,
}

const RAM_GB: &str = "coalesce((ram_mb + 512) / 1024, 0)::int";
/// Mesa appends its driver and kernel versions in brackets.
const GPU_NAME: &str = "split_part(coalesce(gpu, ''), ' (', 1)";
const CPU_NAME: &str = "coalesce(cpu, '')";

fn full_devices() -> SelectStatement {
	Query::select()
		.column(PerfReport::PlayerId)
		.expr(Expr::cust(CPU_NAME))
		.column(PerfReport::CpuCores)
		.expr(Expr::cust(RAM_GB))
		.expr(Expr::cust(GPU_NAME))
		.expr(Expr::col(PerfReport::Os).max())
		.expr(Expr::col(PerfReport::ReportedAt).min())
		.expr(Expr::col(PerfReport::ReportedAt).max())
		.from(PerfReport::Table)
		.cond_where(
			Cond::any()
				.add(Expr::col(PerfReport::Cpu).is_not_null())
				.add(Expr::col(PerfReport::Gpu).is_not_null()),
		)
		.group_by_columns([PerfReport::PlayerId, PerfReport::CpuCores])
		.add_group_by([CPU_NAME, RAM_GB, GPU_NAME].map(Expr::cust))
		.to_owned()
}

/// The rollup outlives the reports, but only knows the CPU and GPU.
fn partial_devices() -> SelectStatement {
	Query::select()
		.column(PerfPlayerDay::PlayerId)
		.column(PerfPlayerDay::Cpu)
		.expr(Expr::cust("0"))
		.expr(Expr::cust("0"))
		.expr(Expr::cust(GPU_NAME))
		.expr(Expr::cust("NULL::text"))
		.expr(Expr::col(PerfPlayerDay::FirstSeen).min())
		.expr(Expr::col(PerfPlayerDay::LastSeen).max())
		.from(PerfPlayerDay::Table)
		.cond_where(
			Cond::any()
				.add(Expr::col(PerfPlayerDay::Cpu).ne(""))
				.add(Expr::col(PerfPlayerDay::Gpu).ne("")),
		)
		.group_by_columns([PerfPlayerDay::PlayerId, PerfPlayerDay::Cpu])
		.add_group_by([Expr::cust(GPU_NAME)])
		.to_owned()
}

/// Redemptions log an attempt too, so attempts cover both.
fn gift_code_addresses() -> SelectStatement {
	Query::select()
		.column(GiftCodeAttempt::UserId)
		.column(GiftCodeAttempt::IpHash)
		.expr(Expr::col(GiftCodeAttempt::AttemptedAt).max())
		.from(GiftCodeAttempt::Table)
		.and_where(Expr::col(GiftCodeAttempt::IpHash).is_not_null())
		.group_by_columns([GiftCodeAttempt::UserId, GiftCodeAttempt::IpHash])
		.to_owned()
}

fn insert_devices(from: SelectStatement) -> Result<InsertStatement, DbErr> {
	Ok(Query::insert()
		.into_table(PlayerDevice::Table)
		.columns([
			PlayerDevice::PlayerId,
			PlayerDevice::Cpu,
			PlayerDevice::CpuCores,
			PlayerDevice::RamGb,
			PlayerDevice::Gpu,
			PlayerDevice::Os,
			PlayerDevice::FirstSeenAt,
			PlayerDevice::LastSeenAt,
		])
		.select_from(from)
		.map_err(|error| DbErr::Migration(error.to_string()))?
		.to_owned())
}

fn insert_addresses(from: SelectStatement) -> Result<InsertStatement, DbErr> {
	Ok(Query::insert()
		.into_table(PlayerAddress::Table)
		.columns([
			PlayerAddress::PlayerId,
			PlayerAddress::IpHash,
			PlayerAddress::LastSeenAt,
		])
		.select_from(from)
		.map_err(|error| DbErr::Migration(error.to_string()))?
		.to_owned())
}

fn seen_at(column: impl IntoIden) -> ColumnDef {
	ColumnDef::new(column)
		.timestamp_with_time_zone()
		.not_null()
		.default(Expr::current_timestamp())
		.to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(PlayerDevice::Table)
					.col(ColumnDef::new(PlayerDevice::PlayerId).integer().not_null())
					.col(ColumnDef::new(PlayerDevice::Cpu).text().not_null())
					.col(ColumnDef::new(PlayerDevice::CpuCores).integer().not_null())
					.col(ColumnDef::new(PlayerDevice::RamGb).integer().not_null())
					.col(ColumnDef::new(PlayerDevice::Gpu).text().not_null())
					.col(ColumnDef::new(PlayerDevice::Os).text())
					.col(seen_at(PlayerDevice::FirstSeenAt))
					.col(seen_at(PlayerDevice::LastSeenAt))
					.primary_key(
						Index::create()
							.col(PlayerDevice::PlayerId)
							.col(PlayerDevice::Cpu)
							.col(PlayerDevice::CpuCores)
							.col(PlayerDevice::RamGb)
							.col(PlayerDevice::Gpu),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerDevice::Table, PlayerDevice::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_table(
				Table::create()
					.table(PlayerAddress::Table)
					.col(ColumnDef::new(PlayerAddress::PlayerId).integer().not_null())
					.col(ColumnDef::new(PlayerAddress::IpHash).text().not_null())
					.col(seen_at(PlayerAddress::LastSeenAt))
					.primary_key(
						Index::create()
							.col(PlayerAddress::PlayerId)
							.col(PlayerAddress::IpHash),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerAddress::Table, PlayerAddress::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager.exec_stmt(insert_devices(full_devices())?).await?;
		manager.exec_stmt(insert_devices(partial_devices())?).await?;
		manager.exec_stmt(insert_addresses(gift_code_addresses())?).await?;

		manager
			.create_index(
				Index::create()
					.name("idx_player_device_hardware")
					.table(PlayerDevice::Table)
					.col(PlayerDevice::Cpu)
					.col(PlayerDevice::Gpu)
					.col(PlayerDevice::CpuCores)
					.col(PlayerDevice::RamGb)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.name("idx_player_address_ip_hash")
					.table(PlayerAddress::Table)
					.col(PlayerAddress::IpHash)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(PlayerAddress::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(PlayerDevice::Table).to_owned())
			.await
	}
}
