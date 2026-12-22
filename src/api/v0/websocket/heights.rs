use std::{collections::HashMap, sync::Arc};

use chrono::Utc;
use entities::{player_cosmetic_height, prelude::*, user};
use sea_orm::{
	ColumnTrait as _, Condition, ConnectionTrait, DbErr, EntityTrait as _, QueryFilter as _,
	Set,
	sea_query::{OnConflict, extension::postgres::PgFunc},
};
use uuid::Uuid;

use super::{
	broadcast_to_watchers, colors::owned_cosmetic, send_to_owner_connections,
	structs::{ClientBoundPacket, WebsocketError},
};
use crate::{
	api::{
		ApiState,
		v0::cosmetics::{Catalog, HeightRange},
	},
	store::product_settings::Key,
};

pub type Heights = HashMap<Key, i16>;

pub(super) fn catalog_error(error: Arc<DbErr>) -> DbErr {
	DbErr::Custom(error.to_string())
}

/// The heights `ids` show at. A range narrowed since the player chose clamps it.
pub(super) fn resolve(
	ids: impl IntoIterator<Item = i32>,
	heights: &Heights,
	unit: impl Fn(i32) -> Option<(Key, HeightRange)>,
) -> HashMap<i32, i16> {
	if heights.is_empty() {
		return HashMap::new();
	}
	ids.into_iter()
		.filter_map(|id| {
			let (key, range) = unit(id)?;
			Some((id, (*heights.get(&key)?).clamp(range.min, range.max)))
		})
		.collect()
}

fn group_rows(
	rows: impl IntoIterator<Item = player_cosmetic_height::Model>,
) -> HashMap<i32, Heights> {
	let mut players: HashMap<i32, Heights> = HashMap::new();
	for row in rows {
		let key = row
			.cosmetic_id
			.map(Key::Cosmetic)
			.or(row.cosmetic_group_id.map(Key::Group));
		if let Some(key) = key {
			players.entry(row.player_id).or_default().insert(key, row.height);
		}
	}
	players
}

pub(super) async fn load_heights(
	db: &impl ConnectionTrait,
	player_ids: Vec<i32>,
) -> Result<HashMap<i32, Heights>, DbErr> {
	if player_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let rows = PlayerCosmeticHeight::find()
		.filter(
			player_cosmetic_height::Column::PlayerId
				.into_expr()
				.eq(PgFunc::any(player_ids)),
		)
		.all(db)
		.await?;
	Ok(group_rows(rows))
}

async fn store_height(
	db: &impl ConnectionTrait,
	player_id: i32,
	key: Key,
	height: Option<i16>,
) -> Result<(), DbErr> {
	use player_cosmetic_height::Column;

	let (cosmetic_id, cosmetic_group_id, ..) = key.columns();
	let Some(height) = height else {
		PlayerCosmeticHeight::delete_many()
			.filter(Column::PlayerId.eq(player_id))
			.filter(
				Condition::all()
					.add_option(cosmetic_id.map(|id| Column::CosmeticId.eq(id)))
					.add_option(cosmetic_group_id.map(|id| Column::CosmeticGroupId.eq(id))),
			)
			.exec(db)
			.await?;
		return Ok(());
	};

	let target = if cosmetic_id.is_some() {
		Column::CosmeticId
	} else {
		Column::CosmeticGroupId
	};
	PlayerCosmeticHeight::insert(player_cosmetic_height::ActiveModel {
		player_id: Set(player_id),
		cosmetic_id: Set(cosmetic_id),
		cosmetic_group_id: Set(cosmetic_group_id),
		height: Set(height),
		updated_at: Set(Utc::now().into()),
		..Default::default()
	})
	.on_conflict(
		OnConflict::columns([Column::PlayerId, target])
			.update_columns([Column::Height, Column::UpdatedAt])
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;
	Ok(())
}

pub(super) async fn set_cosmetic_height(
	state: &ApiState,
	player: &user::Model,
	cosmetic_id: i32,
	height: Option<i16>,
) -> Result<(), WebsocketError> {
	owned_cosmetic(&state.database, player.id, cosmetic_id)
		.await?
		.ok_or(WebsocketError::UnownedCosmetic(cosmetic_id))?;
	let catalog = Catalog::with(state, &[cosmetic_id]).await.map_err(catalog_error)?;
	let (key, range) = catalog
		.height_unit(cosmetic_id)
		.ok_or(WebsocketError::InvalidHeight("the cosmetic's height is fixed"))?;
	if height.is_some_and(|height| !(range.min..=range.max).contains(&height)) {
		return Err(WebsocketError::InvalidHeight("out of the cosmetic's range"));
	}

	let owner = player.minecraft_uuid;
	let _updates = state.realtime.player_updates.lock(owner).await;
	store_height(&state.database, player.id, key, height).await?;

	let shares_key = |id: &i32| catalog.height_unit(*id).is_some_and(|(unit, _)| unit == key);
	let worn: Vec<i32> = {
		let mut player_runtime = state.realtime.player_runtime.write().await;
		let runtime = player_runtime.entry(owner).or_default();
		match height {
			Some(height) => runtime.heights.insert(key, height),
			None => runtime.heights.remove(&key),
		};
		runtime.equipped.values().copied().filter(shares_key).collect()
	};

	if !worn.is_empty() {
		announce(state, owner, worn, height).await;
	}
	let cosmetic_ids: Vec<i32> = catalog.ids().filter(shares_key).collect();
	send_to_owner_connections(&state.realtime, owner, || {
		ClientBoundPacket::PlayerHeightChanged {
			player: owner,
			cosmetic_ids: cosmetic_ids.clone(),
			height,
		}
	})
	.await;
	Ok(())
}

async fn announce(
	state: &ApiState,
	player: Uuid,
	cosmetic_ids: Vec<i32>,
	height: Option<i16>,
) {
	broadcast_to_watchers(&state.realtime, player, || {
		ClientBoundPacket::PlayerHeightChanged {
			player,
			cosmetic_ids: cosmetic_ids.clone(),
			height,
		}
	})
	.await;
}

/// Tells watchers the height of a cosmetic just put on, null included, as they
/// aren't told about changes made while it was off.
pub(super) async fn announce_equipped(
	state: &ApiState,
	player: Uuid,
	cosmetic_id: i32,
) -> Result<(), DbErr> {
	let catalog = Catalog::with(state, &[cosmetic_id]).await.map_err(catalog_error)?;
	if catalog.height_unit(cosmetic_id).is_none() {
		return Ok(());
	}
	let height = state
		.realtime
		.player_runtime
		.read()
		.await
		.get(&player)
		.and_then(|runtime| {
			resolve([cosmetic_id], &runtime.heights, |id| catalog.height_unit(id))
				.remove(&cosmetic_id)
		});
	announce(state, player, vec![cosmetic_id], height).await;
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use super::{Heights, resolve};
	use crate::{api::v0::cosmetics::HeightRange, store::product_settings::Key};

	#[test]
	fn heights_follow_their_unit_and_clamp_to_its_range() {
		let range = HeightRange { min: -4, max: 8 };
		let unit = |id| match id {
			1 | 2 => Some((Key::Group(1), range)),
			3 => Some((Key::Cosmetic(3), range)),
			4 => Some((Key::Cosmetic(4), range)),
			_ => None,
		};
		let heights = Heights::from([
			(Key::Group(1), 5),
			(Key::Cosmetic(1), 2),
			(Key::Cosmetic(3), 40),
			(Key::Cosmetic(5), 1),
		]);
		assert_eq!(resolve([1, 2, 3, 4, 5], &heights, unit), HashMap::from([(1, 5), (2, 5), (3, 8)]));
		assert!(resolve([1], &Heights::new(), unit).is_empty());
	}
}
