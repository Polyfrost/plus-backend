use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{player_bias, prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, prelude::DateTimeWithTimeZone,
	sea_query::OnConflict,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::EventError;
use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
		v0::players::{PlayerError, lookup::resolve_username, mojang::is_minecraft_username},
	},
	database::DatabaseUserExt,
};

const MAX_PLAYERS: usize = 100;
const MAX_MULTIPLIER: f64 = 1_000_000.0;
const MAX_NOTE_LENGTH: usize = 200;

#[derive(Debug, Deserialize, JsonSchema)]
struct BiasBody {
	players: Vec<String>,
	multiplier: f64,
	#[serde(default)]
	note: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BiasSaved {
	saved: Vec<Uuid>,
	not_found: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BiasView {
	player: Uuid,
	username: Option<String>,
	multiplier: f64,
	note: Option<String>,
	created_at: DateTimeWithTimeZone,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/player-bias",
			get_with(self::list, self::list_doc).post_with(self::set, self::set_doc),
		)
		.api_route("/admin/player-bias/{player}", delete_with(self::remove, self::remove_doc))
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPlayerBias")
		.summary("List players with changed odds")
		.description(
			"Lists every player whose odds in a `lucky_drop` event are multiplied, \
			 newest first. Requires `MANAGE_EVENTS`.",
		)
		.tag("events")
}

fn set_doc(op: TransformOperation) -> TransformOperation {
	op.id("setPlayerBias")
		.summary("Change players' odds")
		.description(
			"Multiplies the odds of each of `players`, given by username or UUID, \
			 in every `lucky_drop` event that has `biased` on. 10 makes a win ten \
			 times as likely. A player already listed gets the new multiplier and \
			 note. Names nobody has come back in `not_found`. Rolls already made \
			 stay as they are. Requires `MANAGE_EVENTS`.",
		)
		.tag("events")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("removePlayerBias")
		.summary("Reset a player's odds")
		.description("Puts a player back on the normal odds. Requires `MANAGE_EVENTS`.")
		.tag("events")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
) -> Result<Json<Vec<BiasView>>, EventError> {
	Ok(Json(
		PlayerBias::find()
			.find_also_related(User)
			.order_by_desc(player_bias::Column::CreatedAt)
			.all(&state.database)
			.await?
			.into_iter()
			.filter_map(|(bias, player)| Some((bias, player?)))
			.map(|(bias, player)| BiasView {
				player: player.minecraft_uuid,
				username: player.username,
				multiplier: bias.multiplier,
				note: bias.note,
				created_at: bias.created_at,
			})
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn set(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Json(body): Json<BiasBody>,
) -> Result<Json<BiasSaved>, EventError> {
	if body.players.is_empty() || body.players.len() > MAX_PLAYERS {
		return Err(EventError::Invalid("Give between 1 and 100 players"));
	}
	if !body.multiplier.is_finite() || body.multiplier <= 0.0 || body.multiplier > MAX_MULTIPLIER {
		return Err(EventError::Invalid("A multiplier must be above 0 and at most 1000000"));
	}
	let note = body
		.note
		.map(|note| note.trim().to_owned())
		.filter(|note| !note.is_empty());
	if note.as_ref().is_some_and(|note| note.chars().count() > MAX_NOTE_LENGTH) {
		return Err(EventError::Invalid("A note can be at most 200 characters"));
	}

	let mut saved = Vec::new();
	let mut not_found = Vec::new();
	for name in &body.players {
		let name = name.trim();
		let Some(player) = find(&state, name).await? else {
			not_found.push(name.to_owned());
			continue;
		};
		PlayerBias::insert(player_bias::ActiveModel {
			user_id: Set(player.id),
			multiplier: Set(body.multiplier),
			note: Set(note.clone()),
			created_at: ActiveValue::NotSet,
		})
		.on_conflict(
			OnConflict::column(player_bias::Column::UserId)
				.update_columns([player_bias::Column::Multiplier, player_bias::Column::Note])
				.to_owned(),
		)
		.exec_without_returning(&state.database)
		.await?;
		saved.push(player.minecraft_uuid);
	}

	Ok(Json(BiasSaved { saved, not_found }))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_EVENTS }>,
	Path(player): Path<Uuid>,
) -> Result<StatusCode, EventError> {
	let player = User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
		.ok_or(EventError::NoBias)?;
	let result = PlayerBias::delete_by_id(player.id).exec(&state.database).await?;
	if result.rows_affected == 0 {
		return Err(EventError::NoBias);
	}

	Ok(StatusCode::NO_CONTENT)
}

async fn find(state: &ApiState, name: &str) -> Result<Option<user::Model>, EventError> {
	let id = match Uuid::parse_str(name) {
		Ok(id) => id,
		Err(_) if !is_minecraft_username(name) => return Ok(None),
		Err(_) => match resolve_username(state, name).await {
			Ok(found) => found.id,
			Err(PlayerError::PlayerMissing) => return Ok(None),
			Err(PlayerError::Database(error)) => return Err(error.into()),
		},
	};
	Ok(Some(User::get_or_create(&state.database, id).await?))
}
