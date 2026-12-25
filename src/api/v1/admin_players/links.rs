use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{linked_account, prelude::*, sea_orm_active_enums::LinkProvider, user};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Deserialize;
use uuid::Uuid;

use super::{AdminPlayerError, ManagePlayers, find_managed};
use crate::api::{
	ApiState,
	permissions::Require,
	support::{DiscordIdentity, DiscordLinkSource, after_discord_unlink, link_discord},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkRequest {
	/// The account's id on the provider: a Discord user id.
	provider_user_id: String,
	username: Option<String>,
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminLinkPlayerAccount")
		.summary("Link an account to a player")
		.description(
			"Links an outside account to the player without its OAuth flow, replacing \
			 any account they linked on that provider. Support tickets follow the \
			 link, as when the player links it themselves. \
			 Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description("That account is linked to another player")
		})
}

pub(super) fn unlink_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminUnlinkPlayerAccount")
		.summary("Unlink a player's account")
		.description("Removes the player's linked account on that provider. Requires `MANAGE_PLAYERS`.")
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such player, or nothing linked on that provider")
		})
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn link(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, provider)): Path<(Uuid, LinkProvider)>,
	Json(body): Json<LinkRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_managed(db, &caller, uuid).await?;
	match provider {
		LinkProvider::Discord => link_discord_account(&state, &player, body).await?,
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn link_discord_account(
	state: &ApiState,
	player: &user::Model,
	body: LinkRequest,
) -> Result<(), AdminPlayerError> {
	let db = &state.database;
	let id = body.provider_user_id.trim().to_owned();
	if !(1..=20).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_digit()) {
		return Err(AdminPlayerError::Invalid("That is not a valid account id for the provider"));
	}
	// Checked before the old account is unlinked, so a refusal leaves it in place.
	let taken = LinkedAccount::find()
		.filter(linked_account::Column::Provider.eq(LinkProvider::Discord))
		.filter(linked_account::Column::ProviderUserId.eq(&id))
		.filter(linked_account::Column::UserId.ne(player.id))
		.one(db)
		.await?;
	if taken.is_some() {
		return Err(AdminPlayerError::Conflict("That account is linked to another player"));
	}
	let current = LinkedAccount::find_by_id((player.id, LinkProvider::Discord)).one(db).await?;
	let mut known_name = None;
	if let Some(current) = current {
		if current.provider_user_id == id {
			known_name = current.username;
		} else {
			after_discord_unlink(state, player, Some(&current), DiscordLinkSource::Admin).await?;
		}
	}
	let username = body
		.username
		.map(|name| name.trim().to_owned())
		.filter(|name| !name.is_empty())
		.or(known_name)
		.unwrap_or_else(|| id.clone());
	let discord = DiscordIdentity {
		id,
		display_name: username.clone(),
		username,
		avatar: None,
	};
	link_discord(state, player, &discord, DiscordLinkSource::Admin).await?;
	Ok(())
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn unlink(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, provider)): Path<(Uuid, LinkProvider)>,
) -> Result<StatusCode, AdminPlayerError> {
	let player = find_managed(&state.database, &caller, uuid).await?;
	let removed = match provider {
		LinkProvider::Discord => {
			after_discord_unlink(&state, &player, None, DiscordLinkSource::Admin).await?
		}
	};
	if removed.is_none() {
		return Err(AdminPlayerError::Missing("Nothing is linked on that provider"));
	}
	Ok(StatusCode::NO_CONTENT)
}
