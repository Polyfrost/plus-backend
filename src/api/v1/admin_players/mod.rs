mod activity;
mod deletion_requests;
mod erase;
mod devices;
mod inventory;
mod links;
mod list;
mod orders;
mod social;
mod social_edits;
mod subscriptions;
mod summary;

use std::collections::HashMap;

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with, put_with},
	},
};
use axum::{
	http::StatusCode,
	response::{IntoResponse, Response},
};
use entities::{
	prelude::*,
	role,
	transaction,
	user,
	user_role,
};
use sea_orm::{ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
use uuid::Uuid;

use super::{
	analytics::AnalyticsError,
	store::{PlayerRef, players_by_id},
};
use crate::database::PURCHASE_PROVIDERS;

pub(in crate::api) use erase::spawn_erasure_sweeper;
use crate::api::{
	ApiState,
	admin_error_response,
	permissions::{Caller, Require, may_manage_member, perm, roles_of},
	support::SupportError,
};

pub(in crate::api) use devices::spawn_device_sweeper;

type ViewPlayers = Require<{ perm::VIEW_PLAYERS }>;
type ManagePlayers = Require<{ perm::MANAGE_PLAYERS }>;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum AdminPlayerError {
	#[error("No player with that UUID has signed in")]
	UnknownPlayer,
	#[error("{0}")]
	Missing(&'static str),
	#[error("{0}")]
	Invalid(&'static str),
	#[error("{0}")]
	Conflict(&'static str),
	#[error("{0}")]
	Forbidden(&'static str),
	#[error(transparent)]
	Support(#[from] SupportError),
	#[error(transparent)]
	Period(#[from] AnalyticsError),
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for AdminPlayerError {
	fn into_response(self) -> Response {
		if let Self::Support(error) = self {
			return error.into_response();
		}
		admin_error_response(
			match &self {
				Self::UnknownPlayer | Self::Missing(_) => StatusCode::NOT_FOUND,
				Self::Period(_) | Self::Invalid(_) => StatusCode::BAD_REQUEST,
				Self::Conflict(_) => StatusCode::CONFLICT,
				Self::Forbidden(_) => StatusCode::FORBIDDEN,
				Self::Support(error) => error.status(),
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/deletion-requests",
			get_with(deletion_requests::endpoint, deletion_requests::doc),
		)
		.api_route(
			"/admin/deletion-requests/{id}/reject",
			post_with(deletion_requests::reject, deletion_requests::reject_doc),
		)
		.api_route("/admin/players", get_with(list::endpoint, list::doc))
		.api_route("/admin/players/{uuid}", get_with(summary::endpoint, summary::doc))
		.api_route(
			"/admin/players/{uuid}/inventory",
			get_with(inventory::endpoint, inventory::doc),
		)
		.api_route("/admin/players/{uuid}/orders", get_with(orders::endpoint, orders::doc))
		.api_route("/admin/players/{uuid}/social", get_with(social::endpoint, social::doc))
		.api_route("/admin/players/{uuid}/groups", get_with(social::groups, social::groups_doc))
		.api_route(
			"/admin/players/{uuid}/groups/{group_id}",
			put_with(social_edits::join_group, social_edits::join_group_doc)
				.delete_with(social::leave_group, social::leave_group_doc),
		)
		.api_route(
			"/admin/players/{uuid}/groups/{group_id}/owner",
			put_with(social_edits::own_group, social_edits::own_group_doc),
		)
		.api_route(
			"/admin/players/{uuid}/friends/{other}",
			put_with(social_edits::befriend, social_edits::befriend_doc)
				.delete_with(social::unfriend, social::unfriend_doc),
		)
		.api_route(
			"/admin/players/{uuid}/blocks/{other}",
			delete_with(social::unblock, social::unblock_doc),
		)
		.api_route(
			"/admin/players/{uuid}/friend-requests",
			post_with(social_edits::request, social_edits::request_doc),
		)
		.api_route(
			"/admin/players/{uuid}/referrer",
			put_with(social_edits::set_referrer, social_edits::set_referrer_doc)
				.delete_with(social_edits::clear_referrer, social_edits::clear_referrer_doc),
		)
		.api_route(
			"/admin/players/{uuid}/orders/{transaction_id}/creator-code",
			put_with(social_edits::set_creator_code, social_edits::set_creator_code_doc)
				.delete_with(social_edits::clear_creator_code, social_edits::clear_creator_code_doc),
		)
		.api_route(
			"/admin/players/{uuid}/friend-requests/{id}",
			delete_with(social::cancel_request, social::cancel_request_doc),
		)
		.api_route("/admin/players/{uuid}/invites", put_with(social::set_invites, social::set_invites_doc))
		.api_route(
			"/admin/players/{uuid}/links/{provider}",
			put_with(links::link, links::link_doc).delete_with(links::unlink, links::unlink_doc),
		)
		.api_route(
			"/admin/players/{uuid}/subscriptions",
			get_with(subscriptions::endpoint, subscriptions::doc)
				.post_with(subscriptions::create, subscriptions::create_doc),
		)
		.api_route("/admin/players/{uuid}/erase", post_with(erase::endpoint, erase::doc))
		.api_route(
			"/admin/players/{uuid}/activity",
			get_with(activity::endpoint, activity::doc),
		)
		.api_route(
			"/admin/players/{uuid}/devices",
			get_with(devices::endpoint, devices::doc),
		)
}

async fn find_player(db: &impl ConnectionTrait, uuid: Uuid) -> Result<user::Model, AdminPlayerError> {
	User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.filter(user::Column::ErasedAt.is_null())
		.one(db)
		.await?
		.ok_or(AdminPlayerError::UnknownPlayer)
}

async fn find_managed(
	db: &impl ConnectionTrait,
	caller: &Caller,
	uuid: Uuid,
) -> Result<user::Model, AdminPlayerError> {
	let player = find_player(db, uuid).await?;
	check_rank(db, caller, &[player.id]).await?;
	Ok(player)
}

/// For edits that change both players, so neither can be reached through the other.
async fn find_managed_pair(
	db: &impl ConnectionTrait,
	caller: &Caller,
	uuid: Uuid,
	other: Uuid,
) -> Result<(user::Model, user::Model), AdminPlayerError> {
	if uuid == other {
		return Err(AdminPlayerError::Invalid("Pick a different player"));
	}
	let player = find_player(db, uuid).await?;
	let other = find_player(db, other).await?;
	check_rank(db, caller, &[player.id, other.id]).await?;
	Ok((player, other))
}

async fn check_rank(
	db: &impl ConnectionTrait,
	caller: &Caller,
	player_ids: &[i32],
) -> Result<(), AdminPlayerError> {
	let (own_id, own_roles) = match caller {
		Caller::Player(actor) => (Some(actor.id), Some(roles_of(db, actor.id).await?)),
		Caller::Key { .. } => (None, None),
	};
	let mut roles: HashMap<i32, Vec<role::Model>> = HashMap::new();
	for (held, role) in UserRole::find()
		.filter(user_role::Column::UserId.is_in(player_ids.iter().copied()))
		.find_also_related(Role)
		.all(db)
		.await?
	{
		roles.entry(held.user_id).or_default().extend(role);
	}
	let allowed = player_ids
		.iter()
		.filter(|id| Some(**id) != own_id)
		.all(|id| outranks(own_roles.as_deref(), roles.get(id).map_or(&[], Vec::as_slice)));
	if allowed {
		Ok(())
	} else {
		Err(AdminPlayerError::Forbidden("You can only edit players ranked below you"))
	}
}

/// API tokens (`None`) have no rank, so they only reach players without roles.
fn outranks(actor: Option<&[role::Model]>, target: &[role::Model]) -> bool {
	actor.map_or(target.is_empty(), |actor| may_manage_member(actor, target))
}

/// Purchases the player received or paid for.
fn purchases_of(player_id: i32) -> Condition {
	Condition::all()
		.add(transaction::Column::Provider.is_in(PURCHASE_PROVIDERS))
		.add(
			Condition::any()
				.add(transaction::Column::PlayerId.eq(player_id))
				.add(transaction::Column::Buyer.eq(player_id)),
		)
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::role;

	use super::outranks;
	use crate::api::permissions::perm;

	fn role(position: i32, permissions: u64) -> role::Model {
		role::Model {
			id: position,
			name: format!("r{position}"),
			color: None,
			position,
			permissions: permissions.cast_signed(),
			badge_asset_id: None,
			created_at: Utc::now().fixed_offset(),
		}
	}

	#[test]
	fn edits_only_reach_players_ranked_below() {
		let staff = [role(5, perm::MANAGE_PLAYERS)];
		assert!(outranks(Some(&staff), &[]));
		assert!(outranks(Some(&staff), &[role(4, 0)]));
		assert!(!outranks(Some(&staff), &[role(5, 0)]));
		assert!(!outranks(Some(&staff), &[role(1, perm::ADMINISTRATOR)]));
		assert!(outranks(None, &[]));
		assert!(!outranks(None, &[role(0, 0)]));
	}
}
