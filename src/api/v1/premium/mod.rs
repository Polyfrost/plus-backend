//! OneClient Premium: one membership, paid for through any plan, with perks
//! from the server settings and rewards granted automatically.

mod plans;
mod rewards;

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{Json, extract::State};
use chrono::Utc;
use entities::{prelude::*, subscription_trial};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, prelude::DateTimeWithTimeZone};
use serde::Serialize;

pub(in crate::api) use self::rewards::spawn_premium_sweeper;
pub(super) use self::rewards::spawn_refresh;
use self::rewards::{MemberReward, of_member};
use crate::{
	api::{
		ApiState,
		v0::account::AuthenticatedPlayer,
		v1::{
			events::EventError,
			subscriptions::{SubscriptionView, of_player},
		},
	},
	store::subscriptions::{self, ACTIVE},
};

#[derive(Debug, Serialize, JsonSchema)]
struct PremiumStatus {
	/// Paid up, or on a trial: the perks apply.
	member: bool,
	/// Set while on a trial.
	trial_ends_at: Option<DateTimeWithTimeZone>,
	/// Newest first, with whether each renews.
	subscriptions: Vec<SubscriptionView>,
	/// The welcome rewards and every drop so far, with what was received.
	rewards: Vec<MemberReward>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/premium", get_with(self::status, self::status_doc))
		.merge(plans::router())
		.merge(rewards::router())
}

fn status_doc(op: TransformOperation) -> TransformOperation {
	op.id("getMyPremium")
		.summary("Get my Premium membership")
		.description(
			"Whether the caller is a member, their subscriptions, and the rewards so \
			 far with what they received. Rewards are granted automatically after each \
			 payment.",
		)
		.tag("premium")
}

#[tracing::instrument(level = "debug", skip(state))]
async fn status(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<PremiumStatus>, EventError> {
	let db = &state.database;
	let trial_ends_at = SubscriptionTrial::find()
		.filter(subscription_trial::Column::PlayerId.eq(player.id))
		.filter(subscription_trial::Column::Status.eq(ACTIVE))
		.filter(subscription_trial::Column::EndsAt.gt(Utc::now().fixed_offset()))
		.one(db)
		.await?
		.and_then(|trial| trial.ends_at);

	Ok(Json(PremiumStatus {
		member: subscriptions::is_subscriber(db, player.id).await?,
		trial_ends_at,
		subscriptions: of_player(db, player.id).await?,
		rewards: of_member(db, player.id).await?,
	}))
}
