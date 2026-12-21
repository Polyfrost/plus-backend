//! Recurring purchases. Each paid cycle is its own order granting a fixed
//! window; `subscription` only mirrors PayNow's state.

use std::collections::HashMap;

use chrono::{DateTime, Days, Months, Utc};
use entities::{prelude::*, subscription, subscription_plan, subscription_trial};
use sea_orm::{
	ActiveModelTrait as _, DbErr, QuerySelect as _, Set, prelude::*,
	sea_query::OnConflict,
};

use crate::paynow::{PayNowClient, PayNowError};

/// Covers a late renewal order and PayNow's payment retries.
const GRACE_DAYS: u64 = 3;

pub(crate) const ACTIVE: &str = "active";
pub(crate) const CANCELED: &str = "canceled";
/// Statuses that never bill again.
const ENDED: [&str; 2] = [CANCELED, "expired"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scale {
	Day,
	Week,
	Month,
	Year,
}

/// How often a subscription bills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interval {
	pub value: u32,
	pub scale: Scale,
}

impl Interval {
	pub(crate) fn months(months: i32) -> Option<Self> {
		Some(Self {
			value: u32::try_from(months).ok().filter(|months| *months > 0)?,
			scale: Scale::Month,
		})
	}

	/// As PayNow reports it on an order line.
	pub(crate) fn parse(value: Option<i32>, scale: Option<&str>) -> Option<Self> {
		let value = u32::try_from(value?).ok().filter(|value| *value > 0)?;
		let scale = match scale?.to_ascii_lowercase().as_str() {
			"day" => Scale::Day,
			"week" => Scale::Week,
			"month" => Scale::Month,
			"year" => Scale::Year,
			_ => return None,
		};
		Some(Self { value, scale })
	}

	/// Calendar-aware: a month from 31 January is the end of February.
	pub(crate) fn after(self, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
		let value = u64::from(self.value);
		match self.scale {
			Scale::Day => from.checked_add_days(Days::new(value)),
			Scale::Week => from.checked_add_days(Days::new(value.checked_mul(7)?)),
			Scale::Month => from.checked_add_months(Months::new(self.value)),
			Scale::Year => from.checked_add_months(Months::new(self.value.checked_mul(12)?)),
		}
	}

	/// When access paid from `from` runs out.
	pub(crate) fn access_until(self, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
		self.after(from)?.checked_add_days(Days::new(GRACE_DAYS))
	}
}

/// What one `ON_SUBSCRIPTION_*` event says the subscription now is.
#[derive(Debug, Clone)]
pub(crate) struct Mirror {
	pub provider_subscription_id: String,
	pub player_id: i32,
	pub plan_id: Option<i32>,
	pub product_id: String,
	pub status: String,
	pub billing_cycle_sequence: i32,
	pub current_period_start: Option<DateTimeWithTimeZone>,
	pub current_period_end: Option<DateTimeWithTimeZone>,
	/// `None` keeps what is stored: the webhook does not always carry it.
	pub cancel_at_period_end: Option<bool>,
	pub canceled_at: Option<DateTimeWithTimeZone>,
	pub cancel_reason: Option<String>,
}

/// Events arrive out of order: an older cycle never wins, and a late
/// activation does not undo a cancellation in the same cycle.
pub(crate) fn supersedes(stored: (i32, &str), incoming: (i32, &str)) -> bool {
	let (stored_sequence, stored_status) = stored;
	let (incoming_sequence, incoming_status) = incoming;
	incoming_sequence > stored_sequence
		|| (incoming_sequence == stored_sequence
			&& (stored_status != CANCELED || incoming_status == CANCELED))
}

/// Upserts the mirror row, applying `mirror` only if it supersedes it.
pub(crate) async fn mirror(
	txn: &impl ConnectionTrait,
	mirror: Mirror,
) -> Result<subscription::Model, DbErr> {
	let (stored, inserted) = insert_or_find(
		txn,
		&mirror.provider_subscription_id,
		subscription::ActiveModel {
			provider_subscription_id: Set(Some(mirror.provider_subscription_id.clone())),
			player_id: Set(mirror.player_id),
			plan_id: Set(mirror.plan_id),
			product_id: Set(mirror.product_id.clone()),
			status: Set(mirror.status.clone()),
			billing_cycle_sequence: Set(mirror.billing_cycle_sequence),
			current_period_start: Set(mirror.current_period_start),
			current_period_end: Set(mirror.current_period_end),
			cancel_at_period_end: Set(mirror.cancel_at_period_end.unwrap_or(false)),
			canceled_at: Set(mirror.canceled_at),
			cancel_reason: Set(mirror.cancel_reason.clone()),
			..Default::default()
		},
	)
	.await?;
	if inserted
		|| !supersedes(
			(stored.billing_cycle_sequence, &stored.status),
			(mirror.billing_cycle_sequence, &mirror.status),
		) {
		return Ok(stored);
	}

	let cancel_at_period_end = mirror
		.cancel_at_period_end
		.unwrap_or(stored.cancel_at_period_end);
	let plan_id = mirror.plan_id.or(stored.plan_id);
	let mut update: subscription::ActiveModel = stored.into();
	update.plan_id = Set(plan_id);
	update.status = Set(mirror.status);
	update.billing_cycle_sequence = Set(mirror.billing_cycle_sequence);
	update.current_period_start = Set(mirror.current_period_start);
	update.current_period_end = Set(mirror.current_period_end);
	update.cancel_at_period_end = Set(cancel_at_period_end);
	update.canceled_at = Set(mirror.canceled_at);
	update.cancel_reason = Set(mirror.cancel_reason);
	update.updated_at = Set(Utc::now().fixed_offset());
	update.update(txn).await
}

/// The subscription a paid cycle belongs to, created if no event made it yet.
/// An existing row is left to the events.
pub(crate) async fn link_order(
	txn: &impl ConnectionTrait,
	provider_subscription_id: &str,
	player_id: i32,
	product_id: &str,
	interval: Option<Interval>,
	completed_at: DateTime<Utc>,
) -> Result<subscription::Model, DbErr> {
	let plan_id = plan_of(txn, product_id).await?;
	let (stored, _) =
		insert_or_find(txn, provider_subscription_id, subscription::ActiveModel {
			provider_subscription_id: Set(Some(provider_subscription_id.to_owned())),
			player_id: Set(player_id),
			plan_id: Set(plan_id),
			product_id: Set(product_id.to_owned()),
			status: Set(ACTIVE.to_owned()),
			current_period_start: Set(Some(completed_at.fixed_offset())),
			current_period_end: Set(interval
				.and_then(|interval| interval.after(completed_at))
				.map(|at| at.fixed_offset())),
			..Default::default()
		},
	)
	.await?;
	Ok(stored)
}

/// The row, locked for the rest of the transaction, and whether it was new.
async fn insert_or_find(
	txn: &impl ConnectionTrait,
	provider_subscription_id: &str,
	row: subscription::ActiveModel,
) -> Result<(subscription::Model, bool), DbErr> {
	let inserted = Subscription::insert(row)
		.on_conflict(
			OnConflict::column(subscription::Column::ProviderSubscriptionId)
				.do_nothing()
				.to_owned(),
		)
		.exec_without_returning(txn)
		.await?;

	let stored = Subscription::find()
		.filter(subscription::Column::ProviderSubscriptionId.eq(provider_subscription_id))
		.lock_exclusive()
		.one(txn)
		.await?
		.ok_or_else(|| {
			DbErr::RecordNotFound(format!("subscription {provider_subscription_id}"))
		})?;
	Ok((stored, inserted > 0))
}

pub(crate) async fn plan_of(
	db: &impl ConnectionTrait,
	product_id: &str,
) -> Result<Option<i32>, DbErr> {
	Ok(SubscriptionPlan::find()
		.filter(subscription_plan::Column::StoreProductId.eq(product_id))
		.one(db)
		.await?
		.map(|plan| plan.id))
}

/// Staff-granted ones are never billed, so never renew.
pub(crate) fn will_renew(row: &subscription::Model) -> bool {
	row.provider_subscription_id.is_some()
		&& !ENDED.contains(&row.status.as_str()) && row.canceled_at.is_none() && !row.cancel_at_period_end
}

/// Paid up, or on a trial: Premium perks apply.
pub(crate) async fn is_subscriber(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<bool, DbErr> {
	Ok(member_until(db, player_id).await?.is_some())
}

/// When the player's perks lapse unless renewed, or `None` if not a member.
pub(crate) async fn member_until(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<Option<DateTime<Utc>>, DbErr> {
	Ok(members(db, &[player_id]).await?.remove(&player_id))
}

/// The players who are Premium members now, with when each lapses.
pub(crate) async fn members(
	db: &impl ConnectionTrait,
	player_ids: &[i32],
) -> Result<HashMap<i32, DateTime<Utc>>, DbErr> {
	let mut members = HashMap::new();
	if player_ids.is_empty() {
		return Ok(members);
	}
	let now = Utc::now();
	let since = now.checked_sub_days(Days::new(GRACE_DAYS)).unwrap_or(now);
	let paid = Subscription::find()
		.filter(subscription::Column::PlayerId.is_in(player_ids.iter().copied()))
		.filter(subscription::Column::Status.is_not_in(ENDED))
		.filter(subscription::Column::CurrentPeriodEnd.gt(since.fixed_offset()))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| {
			let until = row.current_period_end?.to_utc();
			Some((
				row.player_id,
				until.checked_add_days(Days::new(GRACE_DAYS))?,
			))
		});
	let trials = SubscriptionTrial::find()
		.filter(subscription_trial::Column::PlayerId.is_in(player_ids.iter().copied()))
		.filter(subscription_trial::Column::Status.eq(ACTIVE))
		.filter(subscription_trial::Column::EndsAt.gt(now.fixed_offset()))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|trial| Some((trial.player_id, trial.ends_at?.to_utc())));
	for (player_id, until) in paid.chain(trials) {
		let latest = members.entry(player_id).or_insert(until);
		*latest = (*latest).max(until);
	}
	Ok(members)
}

/// Whether the player already has a renewing subscription.
pub(crate) async fn renewing(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<bool, DbErr> {
	Ok(Subscription::find()
		.filter(subscription::Column::PlayerId.eq(player_id))
		.all(db)
		.await?
		.iter()
		.any(will_renew))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CancelError {
	#[error("PayNow could not cancel the subscription: {0}")]
	PayNow(#[from] PayNowError),
	#[error("Cancelled on PayNow, but not recorded: {0}")]
	Database(#[from] DbErr),
}

/// Cancels at PayNow, then records it ahead of the webhook. A staff-granted
/// one is only recorded.
pub(crate) async fn cancel(
	db: &impl ConnectionTrait,
	client: &PayNowClient,
	row: subscription::Model,
	at_period_end: bool,
) -> Result<subscription::Model, CancelError> {
	if let Some(id) = &row.provider_subscription_id {
		client.cancel_subscription(id, at_period_end).await?;
	}
	let now = Utc::now().fixed_offset();
	let mut update: subscription::ActiveModel = row.into();
	if at_period_end {
		update.cancel_at_period_end = Set(true);
	} else {
		update.status = Set(CANCELED.to_owned());
		update.cancel_at_period_end = Set(false);
		update.canceled_at = Set(Some(now));
	}
	update.updated_at = Set(now);
	Ok(update.update(db).await?)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn at(value: &str) -> DateTime<Utc> {
		value.parse().expect("fixture is a valid date")
	}

	#[test]
	fn intervals_add_calendar_time() {
		let start = at("2026-01-31T12:00:00Z");
		let month = Interval::parse(Some(1), Some("month")).expect("valid interval");
		assert_eq!(month.after(start), Some(at("2026-02-28T12:00:00Z")));
		assert_eq!(month.access_until(start), Some(at("2026-03-03T12:00:00Z")));

		let year = Interval::parse(Some(1), Some("year")).expect("valid interval");
		assert_eq!(year.after(at("2028-02-29T00:00:00Z")), Some(at("2029-02-28T00:00:00Z")));

		let weeks = Interval::parse(Some(2), Some("WEEK")).expect("valid interval");
		assert_eq!(weeks.after(start), Some(at("2026-02-14T12:00:00Z")));

		assert_eq!(Interval::parse(Some(0), Some("month")), None);
		assert_eq!(Interval::parse(Some(1), Some("invalid")), None);
	}

	#[test]
	fn only_a_newer_cycle_or_a_cancellation_supersedes() {
		assert!(supersedes((1, ACTIVE), (2, ACTIVE)));
		assert!(supersedes((2, ACTIVE), (2, CANCELED)));
		assert!(supersedes((1, CANCELED), (2, ACTIVE)));
		assert!(!supersedes((3, ACTIVE), (2, CANCELED)));
		assert!(!supersedes((1, CANCELED), (1, ACTIVE)));
	}
}
