use std::{
	cmp::Reverse,
	collections::HashMap,
	time::Duration,
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::{TimeDelta, Utc};
use entities::{player_address, player_device, prelude::*};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
	QuerySelect, QueryTrait,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, ExprTrait},
};
use serde::Serialize;
use tokio::time::interval;
use tracing::warn;
use uuid::Uuid;

use super::{AdminPlayerError, PlayerRef, ViewPlayers, find_player, players_by_id};
use crate::api::ApiState;

/// An address or device on more accounts than this is a VPN, a school or a
/// popular laptop, and says nothing about who owns them.
const MAX_ACCOUNTS: i64 = 10;
const MAX_ADDRESSES: u64 = 50;
const MAX_DEVICES: u64 = 50;
const MAX_RELATED: usize = 50;
const ADDRESS_RETENTION: TimeDelta = TimeDelta::days(90);
const DEVICE_RETENTION: TimeDelta = TimeDelta::days(365);
const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerDevices")
		.summary("Show a player's devices and possibly related accounts")
		.description(
			"Every device the player sent performance reports from, and accounts that \
			 share an address or identical hardware with them. These are hints, not \
			 proof: households share addresses, and two people can own the same \
			 machine. Anything seen on more than 10 accounts is ignored, and \
			 addresses are forgotten 90 days and devices a year after they were last used. Requires \
			 `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlayerDevices {
	/// Last seen first, at most 50.
	devices: Vec<Device>,
	/// Strongest match first, at most 50.
	possibly_related: Vec<Related>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
struct Device {
	cpu: Option<String>,
	/// Null on devices only known from older reports.
	cpu_cores: Option<i32>,
	ram_gb: Option<i32>,
	gpu: Option<String>,
	os: Option<String>,
	first_seen_at: DateTimeWithTimeZone,
	last_seen_at: DateTimeWithTimeZone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Strength {
	/// Identical hardware only.
	Weak,
	/// A shared address only.
	Medium,
	/// A shared address and identical hardware.
	Strong,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Related {
	player: PlayerRef,
	strength: Strength,
	/// How many addresses both used.
	shared_addresses: usize,
	shared_devices: Vec<Device>,
	/// When the other account last used any of them.
	last_seen_at: DateTimeWithTimeZone,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
) -> Result<Json<PlayerDevices>, AdminPlayerError> {
	let db = &state.database;
	let id = find_player(db, uuid).await?.id;

	let devices = PlayerDevice::find()
		.filter(player_device::Column::PlayerId.eq(id))
		.order_by_desc(player_device::Column::LastSeenAt)
		.limit(MAX_DEVICES)
		.all(db)
		.await?;

	let mut matches = matches(
		shared_addresses(db, id).await?,
		shared_devices(db, id, &devices).await?,
	);
	matches.truncate(MAX_RELATED);
	let mut players = players_by_id(db, matches.iter().map(|(id, _)| *id)).await?;

	Ok(Json(PlayerDevices {
		devices: merge_partial(devices).into_iter().map(Device::from).collect(),
		possibly_related: matches
			.into_iter()
			.filter_map(|(id, found)| {
				Some(Related {
					player: players.remove(&id)?,
					strength: found.strength(),
					shared_addresses: found.addresses,
					shared_devices: found.devices,
					last_seen_at: found.last_seen_at,
				})
			})
			.collect(),
	}))
}

async fn shared_addresses(
	db: &DatabaseConnection,
	id: i32,
) -> Result<Vec<player_address::Model>, DbErr> {
	let own: Vec<String> = PlayerAddress::find()
		.select_only()
		.column(player_address::Column::IpHash)
		.filter(player_address::Column::PlayerId.eq(id))
		.order_by_desc(player_address::Column::LastSeenAt)
		.limit(MAX_ADDRESSES)
		.into_tuple()
		.all(db)
		.await?;
	let telling = PlayerAddress::find()
		.select_only()
		.column(player_address::Column::IpHash)
		.filter(player_address::Column::IpHash.is_in(own))
		.group_by(player_address::Column::IpHash)
		.having(player_address::Column::PlayerId.count().lte(MAX_ACCOUNTS))
		.into_query();
	PlayerAddress::find()
		.filter(player_address::Column::IpHash.in_subquery(telling))
		.filter(player_address::Column::PlayerId.ne(id))
		.all(db)
		.await
}

async fn shared_devices(
	db: &DatabaseConnection,
	id: i32,
	devices: &[player_device::Model],
) -> Result<Vec<player_device::Model>, DbErr> {
	let same_hardware = devices
		.iter()
		.filter(|device| is_specific(device))
		.fold(Condition::any(), |any, device| {
			any.add(
				Condition::all()
					.add(player_device::Column::Cpu.eq(&device.cpu))
					.add(player_device::Column::Gpu.eq(&device.gpu))
					.add(player_device::Column::CpuCores.eq(device.cpu_cores))
					.add(player_device::Column::RamGb.eq(device.ram_gb)),
			)
		});
	// An empty condition would match every row.
	if same_hardware.is_empty() {
		return Ok(Vec::new());
	}
	let hardware = [
		player_device::Column::Cpu,
		player_device::Column::Gpu,
		player_device::Column::CpuCores,
		player_device::Column::RamGb,
	];
	let telling = hardware
		.into_iter()
		.fold(PlayerDevice::find().select_only(), |query, column| {
			query.column(column).group_by(column)
		})
		.filter(same_hardware)
		.having(player_device::Column::PlayerId.count().lte(MAX_ACCOUNTS))
		.into_query();
	PlayerDevice::find()
		.filter(
			Expr::tuple(hardware.map(|column| Expr::col(column).into()))
				.in_subquery(telling),
		)
		.filter(player_device::Column::PlayerId.ne(id))
		.all(db)
		.await
}

/// Whether enough is known about the hardware to compare it.
fn is_specific(device: &player_device::Model) -> bool {
	!device.cpu.is_empty()
		&& !device.gpu.is_empty()
		&& device.cpu_cores > 0
		&& device.ram_gb > 0
}

#[derive(Debug)]
struct Match {
	addresses: usize,
	devices: Vec<Device>,
	last_seen_at: DateTimeWithTimeZone,
}

impl Match {
	fn strength(&self) -> Strength {
		match (self.addresses > 0, self.devices.is_empty()) {
			(true, false) => Strength::Strong,
			(true, true) => Strength::Medium,
			(false, _) => Strength::Weak,
		}
	}
}

fn matches(
	addresses: Vec<player_address::Model>,
	devices: Vec<player_device::Model>,
) -> Vec<(i32, Match)> {
	let mut found: HashMap<i32, Match> = HashMap::new();
	let mut seen = |id, at: DateTimeWithTimeZone, device: Option<Device>| {
		let entry = found.entry(id).or_insert(Match {
			addresses: 0,
			devices: Vec::new(),
			last_seen_at: at,
		});
		entry.last_seen_at = entry.last_seen_at.max(at);
		match device {
			Some(device) => entry.devices.push(device),
			None => entry.addresses += 1,
		}
	};
	for row in addresses {
		seen(row.player_id, row.last_seen_at, None);
	}
	for row in devices {
		seen(row.player_id, row.last_seen_at, Some(row.into()));
	}
	let mut found: Vec<_> = found.into_iter().collect();
	found.sort_by_key(|(id, found)| {
		(Reverse((found.strength(), found.addresses, found.last_seen_at)), *id)
	});
	found
}

/// Folds a device known only by CPU and GPU into the full one it matches.
fn merge_partial(devices: Vec<player_device::Model>) -> Vec<player_device::Model> {
	let (partial, mut full): (Vec<_>, Vec<_>) =
		devices.into_iter().partition(|device| device.cpu_cores == 0);
	for device in partial {
		match full.iter_mut().find(|known| known.cpu == device.cpu && known.gpu == device.gpu) {
			Some(known) => known.first_seen_at = known.first_seen_at.min(device.first_seen_at),
			None => full.push(device),
		}
	}
	full.sort_by_key(|device| Reverse(device.last_seen_at));
	full
}

impl From<player_device::Model> for Device {
	fn from(row: player_device::Model) -> Self {
		Self {
			cpu: Some(row.cpu).filter(|cpu| !cpu.is_empty()),
			cpu_cores: Some(row.cpu_cores).filter(|cores| *cores > 0),
			ram_gb: Some(row.ram_gb).filter(|ram| *ram > 0),
			gpu: Some(row.gpu).filter(|gpu| !gpu.is_empty()),
			os: row.os,
			first_seen_at: row.first_seen_at,
			last_seen_at: row.last_seen_at,
		}
	}
}

pub(in crate::api) fn spawn_device_sweeper(database: DatabaseConnection) {
	tokio::spawn(async move {
		let mut interval = interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&database).await {
				warn!("Unable to forget old player devices and addresses: {error}");
			}
		}
	});
}

async fn sweep(db: &DatabaseConnection) -> Result<(), DbErr> {
	let now = Utc::now();
	PlayerAddress::delete_many()
		.filter(player_address::Column::LastSeenAt.lt(now - ADDRESS_RETENTION))
		.exec(db)
		.await?;
	PlayerDevice::delete_many()
		.filter(player_device::Column::LastSeenAt.lt(now - DEVICE_RETENTION))
		.exec(db)
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::DateTime;
	use entities::{player_address, player_device};

	use super::{Strength, matches, merge_partial};

	fn device(player_id: i32, cpu_cores: i32, seen: i64) -> player_device::Model {
		let at = DateTime::from_timestamp(seen, 0).expect("valid time").fixed_offset();
		player_device::Model {
			player_id,
			cpu: "Ryzen 5".into(),
			cpu_cores,
			ram_gb: cpu_cores,
			gpu: "RTX 3060".into(),
			os: None,
			first_seen_at: at,
			last_seen_at: at,
		}
	}

	fn address(player_id: i32) -> player_address::Model {
		let at = DateTime::from_timestamp(5, 0).expect("valid time").fixed_offset();
		player_address::Model {
			player_id,
			ip_hash: "a".into(),
			last_seen_at: at,
		}
	}

	#[test]
	fn address_and_device_outrank_either_alone() {
		let found: Vec<_> = matches(
			vec![address(2), address(3)],
			vec![device(1, 12, 9), device(3, 12, 1)],
		)
		.into_iter()
		.map(|(id, found)| (id, found.strength()))
		.collect();
		assert_eq!(found, [
			(3, Strength::Strong),
			(2, Strength::Medium),
			(1, Strength::Weak),
		]);
	}

	#[test]
	fn partial_devices_fold_into_their_full_one() {
		let merged = merge_partial(vec![device(1, 12, 9), device(1, 0, 2)]);
		assert_eq!(merged.len(), 1);
		assert_eq!(merged[0].first_seen_at.timestamp(), 2);
		assert_eq!(merge_partial(vec![device(1, 0, 2)]).len(), 1);
	}
}
