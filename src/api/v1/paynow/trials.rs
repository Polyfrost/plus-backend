//! PayNow trials, mirrored so a player on one counts as a Premium member.
//! Converting to paid is an ordinary order.

use chrono::Utc;
use entities::{prelude::*, subscription_trial};
use sea_orm::{
	ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
	QuerySelect, Set, prelude::DateTimeWithTimeZone, sea_query::OnConflict,
};
use tracing::{debug, warn};

use super::webhook::{Handled, claim_event, run};
use crate::{
	api::{ApiState, v1::premium::spawn_refresh},
	database::{DatabaseUserExt, parse_time},
	paynow::models::{Customer, PayNowTrial},
	store::subscriptions::{self, CANCELED},
};

pub(super) const TRIAL_ACTIVATED: &str = "ON_TRIAL_ACTIVATED";
pub(super) const TRIAL_COMPLETED: &str = "ON_TRIAL_COMPLETED";
pub(super) const TRIAL_CANCELED: &str = "ON_TRIAL_CANCELED";

const FINAL: [&str; 2] = [CANCELED, "completed"];

/// Events arrive out of order: a late activation never reopens a trial.
fn is_final(status: &str) -> bool {
	FINAL.contains(&status)
}

pub(super) async fn handle(
	state: &ApiState,
	event_id: &str,
	event_type: &str,
	body: PayNowTrial,
) -> Handled {
	let Some(player) = body.customer.as_ref().and_then(Customer::uuid) else {
		warn!(trial = %body.id, "PayNow trial has no player");
		return Ok(None);
	};

	let event_id = event_id.to_owned();
	let event_type = event_type.to_owned();
	let player_id = run(state, move |txn| {
		Box::pin(async move {
			if !claim_event(txn, &event_id, &event_type).await? {
				return Ok(None);
			}
			let user = User::get_or_create(txn, player).await?;
			let plan_id = subscriptions::plan_of(txn, &body.product_id).await?;
			let trial = mirror(txn, body, user.id, plan_id).await?;
			debug!(trial = %trial.provider_trial_id, status = %trial.status, "Mirrored PayNow trial");
			Ok(Some(user.id))
		})
	})
	.await?;
	if let Some(player_id) = player_id {
		spawn_refresh(state, player_id);
	}
	Ok(None)
}

async fn mirror(
	txn: &impl ConnectionTrait,
	body: PayNowTrial,
	player_id: i32,
	plan_id: Option<i32>,
) -> Result<subscription_trial::Model, DbErr> {
	let ends_at: Option<DateTimeWithTimeZone> = parse_time(body.ends_at.as_deref());

	let inserted = SubscriptionTrial::insert(subscription_trial::ActiveModel {
		provider_trial_id: Set(body.id.clone()),
		player_id: Set(player_id),
		plan_id: Set(plan_id),
		status: Set(body.status.clone()),
		ends_at: Set(ends_at),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(subscription_trial::Column::ProviderTrialId)
			.do_nothing()
			.to_owned(),
	)
	.exec_without_returning(txn)
	.await?;

	let stored = SubscriptionTrial::find()
		.filter(subscription_trial::Column::ProviderTrialId.eq(&body.id))
		.lock_exclusive()
		.one(txn)
		.await?
		.ok_or_else(|| DbErr::RecordNotFound(format!("trial {}", body.id)))?;
	if inserted > 0 || is_final(&stored.status) {
		return Ok(stored);
	}

	let mut update: subscription_trial::ActiveModel = stored.clone().into();
	update.status = Set(body.status);
	update.plan_id = Set(plan_id.or(stored.plan_id));
	update.ends_at = Set(ends_at.or(stored.ends_at));
	update.updated_at = Set(Utc::now().fixed_offset());
	update.update(txn).await
}

#[cfg(test)]
mod tests {
	use super::is_final;

	#[test]
	fn a_finished_trial_stays_finished() {
		assert!(!is_final("created"));
		assert!(!is_final("active"));
		assert!(is_final("canceled"));
		assert!(is_final("completed"));
	}
}
