use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{TransactionProvider, TransactionStatus},
	subscription, transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, EntityTrait, Set, TransactionTrait, prelude::DateTimeWithTimeZone,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{AdminPlayerError, ManagePlayers, ViewPlayers, find_managed, find_player};
use crate::{
	api::{
		ApiState,
		permissions::Require,
		v1::{
			premium::spawn_refresh,
			subscriptions::{SubscriptionView, of_player, views},
		},
	},
	store::subscriptions::{ACTIVE, Interval},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSubscriptions")
		.summary("List a player's subscriptions")
		.description(
			"The player's subscriptions, newest first, as PayNow last reported \
			 them or as staff granted them, with whether each renews. Requires \
			 `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
) -> Result<Json<Vec<SubscriptionView>>, AdminPlayerError> {
	let player = find_player(&state.database, uuid).await?;
	Ok(Json(of_player(&state.database, player.id).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreateRequest {
	/// The Premium plan.
	plan_id: i32,
	/// Defaults to now. May be in the past, never the future.
	starts_at: Option<DateTimeWithTimeZone>,
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminCreatePlayerSubscription")
		.summary("Give a player a subscription")
		.description(
			"Gives the player one period of a Premium plan from `starts_at`, as a paid \
			 cycle would, without billing or telling PayNow: the perks, and the rewards \
			 due for it. It never renews; canceling it now takes the rewards back. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No such player or plan")
		})
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("A period in the future or already over")
		})
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn create(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path(uuid): Path<Uuid>,
	Json(body): Json<CreateRequest>,
) -> Result<Json<SubscriptionView>, AdminPlayerError> {
	let db = &state.database;
	let player = find_managed(db, &caller, uuid).await?;
	let plan = SubscriptionPlan::find_by_id(body.plan_id)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such plan"))?;
	let interval = Interval::months(plan.interval_months)
		.ok_or(AdminPlayerError::Invalid("That plan has no interval"))?;
	let now = Utc::now();
	let start = body.starts_at.map_or(now, |at| at.to_utc());
	if start > now {
		return Err(AdminPlayerError::Invalid("A subscription cannot start in the future"));
	}
	let end = interval
		.after(start)
		.filter(|end| *end > now)
		.ok_or(AdminPlayerError::Invalid("That period is already over"))?
		.fixed_offset();

	let txn = db.begin().await?;
	let row = subscription::ActiveModel {
		provider_subscription_id: Set(None),
		player_id: Set(player.id),
		plan_id: Set(Some(plan.id)),
		product_id: Set(plan.store_product_id.unwrap_or_default()),
		status: Set(ACTIVE.to_owned()),
		billing_cycle_sequence: Set(1),
		current_period_start: Set(Some(start.fixed_offset())),
		current_period_end: Set(Some(end)),
		..Default::default()
	}
	.insert(&txn)
	.await?;
	// The paid cycle the rewards follow.
	transaction::ActiveModel {
		player_id: Set(player.id),
		provider: Set(TransactionProvider::AdminGrant),
		status: Set(TransactionStatus::Completed),
		raw_metadata: Set(json!({ "reason": "admin_subscription" })),
		subscription_id: Set(Some(row.id)),
		completed_at: Set(Some(start.fixed_offset())),
		..Default::default()
	}
	.insert(&txn)
	.await?;
	txn.commit().await?;
	spawn_refresh(&state, player.id);

	views(db, vec![row])
		.await?
		.pop()
		.map(Json)
		.ok_or(AdminPlayerError::Missing("No such subscription"))
}
