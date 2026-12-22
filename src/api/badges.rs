//! The in-game badge beside a player's name: a monochrome icon from their
//! highest role that has one, tinted with that role's colour. Premium members
//! count as holding the role set in `premium.badge_role_id`.

use std::collections::{HashMap, HashSet};

use entities::{prelude::*, role, user, user_role};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, DbErr, EntityTrait, QueryFilter, QuerySelect,
	sea_query::extension::postgres::PgFunc,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	api::{ApiState, v0::cosmetics::CachedAssetInfo},
	store::subscriptions,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct RoleBadge {
	/// A monochrome image to tint.
	pub(crate) icon_url: String,
	/// 0xRRGGBB, or null to draw it as is.
	pub(crate) color: Option<i32>,
}

/// The highest role that has a badge.
fn pick<'a>(roles: impl IntoIterator<Item = &'a role::Model>) -> Option<&'a role::Model> {
	roles
		.into_iter()
		.filter(|role| role.badge_asset_id.is_some())
		.max_by_key(|role| (role.position, role.id))
}

pub(crate) async fn role_badges(
	state: &ApiState,
	players: &[Uuid],
) -> Result<HashMap<Uuid, RoleBadge>, DbErr> {
	let db = &state.database;
	let roles: HashMap<i32, role::Model> = Role::find()
		.filter(role::Column::BadgeAssetId.is_not_null())
		.all(db)
		.await?
		.into_iter()
		.map(|role| (role.id, role))
		.collect();
	if roles.is_empty() || players.is_empty() {
		return Ok(HashMap::new());
	}
	let users: HashMap<i32, Uuid> = User::find()
		.select_only()
		.columns([user::Column::Id, user::Column::MinecraftUuid])
		.filter(user::Column::MinecraftUuid.into_expr().eq(PgFunc::any(players.to_vec())))
		.into_tuple::<(i32, Uuid)>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let ids: Vec<i32> = users.keys().copied().collect();

	let mut held: HashMap<i32, Vec<&role::Model>> = HashMap::new();
	for link in UserRole::find()
		.filter(user_role::Column::UserId.into_expr().eq(PgFunc::any(ids.clone())))
		.filter(user_role::Column::RoleId.is_in(roles.keys().copied()))
		.all(db)
		.await?
	{
		if let Some(role) = roles.get(&link.role_id) {
			held.entry(link.user_id).or_default().push(role);
		}
	}
	let premium = state.settings.get().premium.badge_role_id;
	if let Some(premium) = premium.and_then(|id| roles.get(&id)) {
		for member in subscriptions::members(db, &ids).await?.into_keys() {
			held.entry(member).or_default().push(premium);
		}
	}

	let asset_ids: HashSet<i32> = held
		.values()
		.flatten()
		.filter_map(|role| role.badge_asset_id)
		.collect();
	let assets: HashMap<i32, _> = Asset::find()
		.filter(entities::asset::Column::Id.is_in(asset_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|asset| (asset.id, asset))
		.collect();

	Ok(held
		.iter()
		.filter_map(|(user_id, roles)| {
			let role = pick(roles.iter().copied())?;
			let asset = assets.get(&role.badge_asset_id?);
			let icon_url = CachedAssetInfo::asset_url(asset, &state.s3_public_url)?;
			Some((*users.get(user_id)?, RoleBadge {
				icon_url,
				color: role.color,
			}))
		})
		.collect())
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::role;

	use super::pick;

	fn role(id: i32, position: i32, badge: Option<i32>) -> role::Model {
		role::Model {
			id,
			name: format!("role {id}"),
			color: None,
			position,
			permissions: 0,
			created_at: Utc::now().fixed_offset(),
			badge_asset_id: badge,
		}
	}

	#[test]
	fn the_highest_role_with_a_badge_wins() {
		let roles = [
			role(1, 10, Some(1)),
			role(2, 50, None),
			role(3, 30, Some(3)),
		];
		assert_eq!(pick(&roles).map(|role| role.id), Some(3));
		assert_eq!(pick(&[role(4, 1, None)]), None);
	}
}
