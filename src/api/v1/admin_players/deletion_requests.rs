use std::collections::HashSet;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	deletion_request, prelude::*, sea_orm_active_enums::DeletionRequestStatus, subscription,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
	prelude::DateTimeWithTimeZone, sea_query::Expr,
};
use serde::Serialize;
use uuid::Uuid;

use super::{
	AdminPlayerError, ViewPlayers,
	erase::{Administrator, RENEWING, renewing},
};
use crate::api::{ApiState, v0::account::deletion_request::ERASE_AFTER};

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PendingDeletionRequest {
	id: i32,
	/// Null if the account is already gone.
	uuid: Option<Uuid>,
	username: Option<String>,
	reason: Option<String>,
	created_at: DateTimeWithTimeZone,
	/// When the sweeper erases the player, unless the request is cancelled or rejected.
	scheduled_for: DateTimeWithTimeZone,
	/// Why the sweeper can't erase the player yet; staff need to sort it out.
	blocked_reason: Option<&'static str>,
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPendingDeletionRequests")
		.summary("List pending data deletion requests")
		.description(
			"Erasure requests players filed while signed in, oldest first. Each is \
			 carried out automatically at `scheduled_for`, unless `blocked_reason` \
			 says why it can't be yet. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
}

pub(super) fn reject_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRejectDeletionRequest")
		.summary("Reject a pending data deletion request")
		.description("Stops the scheduled erasure. `ADMINISTRATOR` only, from a dashboard session.")
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No pending request with that id")
		})
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_: ViewPlayers,
) -> Result<Json<Vec<PendingDeletionRequest>>, AdminPlayerError> {
	let requests = DeletionRequest::find()
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.order_by_asc(deletion_request::Column::CreatedAt)
		.find_also_related(User)
		.all(&state.database)
		.await?;

	let players = requests
		.iter()
		.filter_map(|(_, player)| player.as_ref().map(|player| player.id));
	let blocked: HashSet<i32> = Subscription::find()
		.select_only()
		.column(subscription::Column::PlayerId)
		.filter(subscription::Column::PlayerId.is_in(players))
		.filter(renewing())
		.into_tuple()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();

	let mut views = Vec::with_capacity(requests.len());
	for (request, player) in requests {
		let renews = player.as_ref().is_some_and(|player| blocked.contains(&player.id));
		views.push(PendingDeletionRequest {
			id: request.id,
			uuid: player.as_ref().map(|player| player.minecraft_uuid),
			username: player.and_then(|player| player.username),
			reason: request.reason,
			created_at: request.created_at,
			scheduled_for: request.created_at + ERASE_AFTER,
			blocked_reason: renews.then_some(RENEWING),
		});
	}
	Ok(Json(views))
}

#[tracing::instrument(level = "debug", skip(state, actor))]
pub(super) async fn reject(
	State(state): State<ApiState>,
	actor: Administrator,
	Path(id): Path<i32>,
) -> Result<StatusCode, AdminPlayerError> {
	let rejected = DeletionRequest::update_many()
		.col_expr(deletion_request::Column::Status, Expr::value(DeletionRequestStatus::Rejected))
		.col_expr(deletion_request::Column::ResolvedAt, Expr::value(Utc::now()))
		.filter(deletion_request::Column::Id.eq(id))
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.exec(&state.database)
		.await?;
	if rejected.rows_affected == 0 {
		return Err(AdminPlayerError::Missing("No pending request with that id"));
	}
	tracing::info!(admin = actor.0.id, request = id, "deletion request rejected");
	Ok(StatusCode::NO_CONTENT)
}
