use aide::{axum::routing::post_with, transform::TransformOperation};
use axum::{Json, extract::State};
use entities::{prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, QueryFilter, sea_query::extension::postgres::PgFunc,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
	PlayerError,
	mojang::{MojangProfile, fetch_profile_by_uuid},
};
use crate::{
	api::{ApiState, v0::account::AuthenticatedPlayer},
	database::{DELETED_USER, DELETED_USER_NAME, DatabaseUserExt},
};

const MAX_IDS: usize = 100;

fn endpoint_doc(op: TransformOperation) -> TransformOperation {
	op.id("resolvePlayers")
		.summary("Resolve player UUIDs to usernames")
		.description(
			"Batch-resolves up to 100 Minecraft UUIDs to their last-known \
			 username. The nil UUID, which messages from erased players carry, \
			 resolves to `Deleted User`. UUIDs with no known username (never logged in) or that \
			 don't exist are simply omitted from the response.",
		)
		.tag("players")
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResolveRequest {
	ids: Vec<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ResolvedPlayer {
	id: Uuid,
	username: String,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct ResolveResponse {
	players: Vec<ResolvedPlayer>,
}

pub(super) fn router() -> aide::axum::ApiRouter<ApiState> {
	aide::axum::ApiRouter::new()
		.api_route("/resolve", post_with(self::endpoint, self::endpoint_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn endpoint(
	State(state): State<ApiState>,
	AuthenticatedPlayer(_player): AuthenticatedPlayer,
	Json(mut body): Json<ResolveRequest>,
) -> Result<Json<ResolveResponse>, PlayerError> {
	body.ids.truncate(MAX_IDS);
	let mut players = Vec::with_capacity(body.ids.len());
	if body.ids.contains(&DELETED_USER) {
		players.push(ResolvedPlayer {
			id: DELETED_USER,
			username: DELETED_USER_NAME.to_owned(),
		});
	}

	let rows = User::find()
		.filter(user::Column::MinecraftUuid.into_expr().eq(PgFunc::any(body.ids)))
		.all(&state.database)
		.await?;

	for row in rows {
		match row.username {
			Some(username) => players.push(ResolvedPlayer {
				id: row.minecraft_uuid,
				username,
			}),
			None if state.special_chat_targets.contains(&row.minecraft_uuid) => {
				if let Ok(Some(MojangProfile { name: username, .. })) =
					fetch_profile_by_uuid(&state.client, row.minecraft_uuid).await
				{
					let _ = User::set_username(&state.database, row.id, &username).await;
					players.push(ResolvedPlayer {
						id: row.minecraft_uuid,
						username,
					});
				}
			}
			None => {}
		}
	}

	Ok(Json(ResolveResponse { players }))
}
