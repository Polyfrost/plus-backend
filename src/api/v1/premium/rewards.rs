//! Premium rewards, granted without a claim: a welcome reward to every paid
//! up member, and each month's drop to everyone paid up during that month.

use std::{
	collections::{HashMap, HashSet},
	time::Duration,
};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, Utc};
use entities::{
	discount, ownership_grant,
	prelude::*,
	premium_reward, premium_reward_grant,
	sea_orm_active_enums::{OwnershipEventKind, TransactionProvider, TransactionStatus},
	subscription, transaction, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
	prelude::{DateTimeWithTimeZone, Expr},
	sea_query::OnConflict,
};
use serde::{Deserialize, Serialize};
use serde_json::{from_value, json, to_value};
use tracing::warn;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::{Require, perm},
		v0::{
			cosmetics::grant::notify,
			websocket::{send_to_owner, structs::ClientBoundPacket, unequip_revoked},
		},
		v1::{
			discounts::enabled_by_default,
			events::{
				EventError,
				rewards::{self, Granted, Reward, deliver, grant},
			},
		},
	},
	database::record_ownership_events,
	store::{
		ownership::{self, Settled},
		subscriptions::{self, Interval},
	},
};

const MAX_REWARDS: usize = 20;
const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How far back the sweep looks, so a drop added late in a month still
/// reaches members whose cycle has since ended.
const SWEEP_LOOKBACK_DAYS: u64 = 40;

/// The time one paid cycle covers.
type Span = (DateTime<Utc>, DateTime<Utc>);

#[derive(Debug, Deserialize, JsonSchema)]
struct RewardBody {
	name: String,
	/// The month this drops in, as any day of it. Left out, it is the
	/// welcome reward every member gets once.
	#[serde(default)]
	month: Option<NaiveDate>,
	rewards: Vec<Reward>,
	#[serde(default = "enabled_by_default")]
	enabled: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RewardView {
	id: i32,
	name: String,
	/// The first day of the month it drops in; null for a welcome reward.
	month: Option<NaiveDate>,
	rewards: Vec<Reward>,
	enabled: bool,
	grants: i64,
	created_at: DateTimeWithTimeZone,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GrantView {
	player: Uuid,
	username: Option<String>,
	granted: Vec<Granted>,
	granted_at: DateTimeWithTimeZone,
}

/// A reward as its member sees it.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MemberReward {
	id: i32,
	name: String,
	month: Option<NaiveDate>,
	rewards: Vec<Reward>,
	/// What the player received, once granted.
	granted: Option<Vec<Granted>>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/premium/rewards",
			get_with(self::list, self::list_doc)
				.post_with(self::create, self::create_doc),
		)
		.api_route(
			"/admin/premium/rewards/{id}",
			post_with(self::update, self::update_doc)
				.delete_with(self::remove, self::remove_doc),
		)
		.api_route(
			"/admin/premium/rewards/{id}/grants",
			get_with(self::grants, self::grants_doc),
		)
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPremiumRewards")
		.summary("List Premium rewards")
		.description(
			"Every welcome reward and monthly drop, newest month first, with how many \
			 members received it. Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createPremiumReward")
		.summary("Create a Premium reward")
		.description(
			"Rewards, the same kinds an event hands out, granted to members \
			 automatically. With a `month` it is that month's drop, for everyone paid \
			 up at any point in it; without, it is a welcome reward every paid up \
			 member gets once. Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updatePremiumReward")
		.summary("Replace a Premium reward")
		.description(
			"Replaces a reward's settings. Members who already received it keep what \
			 they got. Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("deletePremiumReward")
		.summary("Delete a Premium reward")
		.description(
			"Deletes a reward and its grant records. What was already granted is kept. \
			 Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn grants_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPremiumRewardGrants")
		.summary("List who received a Premium reward")
		.description(
			"Oldest first, for fulfilling external rewards. Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
) -> Result<Json<Vec<RewardView>>, EventError> {
	let counts: HashMap<i32, i64> = PremiumRewardGrant::find()
		.select_only()
		.column(premium_reward_grant::Column::RewardId)
		.column_as(
			Expr::col(premium_reward_grant::Column::UserId).count(),
			"grants",
		)
		.group_by(premium_reward_grant::Column::RewardId)
		.into_tuple::<(i32, i64)>()
		.all(&state.database)
		.await?
		.into_iter()
		.collect();

	PremiumReward::find()
		.order_by_desc(premium_reward::Column::Month)
		.order_by_desc(premium_reward::Column::Id)
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| {
			let grants = counts.get(&row.id).copied().unwrap_or_default();
			view(row, grants)
		})
		.collect::<Result<_, _>>()
		.map(Json)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn create(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Json(body): Json<RewardBody>,
) -> Result<Json<RewardView>, EventError> {
	let row = checked_row(&state.database, &body, ActiveValue::NotSet)
		.await?
		.insert(&state.database)
		.await?;
	Ok(Json(view(row, 0)?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(id): Path<i32>,
	Json(body): Json<RewardBody>,
) -> Result<Json<RewardView>, EventError> {
	let row = PremiumReward::update(
		checked_row(&state.database, &body, ActiveValue::Unchanged(id)).await?,
	)
	.exec(&state.database)
	.await
	.map_err(|error| match error {
		DbErr::RecordNotUpdated => EventError::NotFound,
		error => error.into(),
	})?;
	let grants = PremiumRewardGrant::find()
		.filter(premium_reward_grant::Column::RewardId.eq(id))
		.count(&state.database)
		.await?;
	Ok(Json(view(row, i64::try_from(grants).unwrap_or(i64::MAX))?))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(id): Path<i32>,
) -> Result<StatusCode, EventError> {
	let result = PremiumReward::delete_by_id(id)
		.exec(&state.database)
		.await?;
	if result.rows_affected == 0 {
		return Err(EventError::NotFound);
	}
	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn grants(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(id): Path<i32>,
) -> Result<Json<Vec<GrantView>>, EventError> {
	PremiumRewardGrant::find()
		.filter(premium_reward_grant::Column::RewardId.eq(id))
		.find_also_related(User)
		.order_by_asc(premium_reward_grant::Column::GrantedAt)
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|(grant, player)| Some((grant, player?)))
		.map(|(grant, player)| {
			Ok(GrantView {
				player: player.minecraft_uuid,
				username: player.username,
				granted: from_value(grant.granted)?,
				granted_at: grant.granted_at,
			})
		})
		.collect::<Result<_, _>>()
		.map(Json)
}

fn view(row: premium_reward::Model, grants: i64) -> Result<RewardView, EventError> {
	Ok(RewardView {
		id: row.id,
		name: row.name,
		month: row.month,
		rewards: from_value(row.rewards)?,
		enabled: row.enabled,
		grants,
		created_at: row.created_at,
	})
}

async fn checked_row(
	db: &impl ConnectionTrait,
	body: &RewardBody,
	id: ActiveValue<i32>,
) -> Result<premium_reward::ActiveModel, EventError> {
	if body.name.trim().is_empty() {
		return Err(EventError::Invalid("Name must not be empty"));
	}
	if body.rewards.is_empty() || body.rewards.len() > MAX_REWARDS {
		return Err(EventError::Invalid(
			"A Premium reward needs 1 to 20 rewards",
		));
	}
	rewards::validate(db, &body.rewards).await?;

	Ok(premium_reward::ActiveModel {
		id,
		name: Set(body.name.trim().to_owned()),
		month: Set(body.month.and_then(|day| day.with_day(1))),
		rewards: Set(to_value(&body.rewards)?),
		enabled: Set(body.enabled),
		created_at: ActiveValue::NotSet,
	})
}

/// Whether a reward for `month`, or the welcome reward, is owed to a player
/// whose paid cycles are `spans`.
fn is_due(month: Option<NaiveDate>, spans: &[Span], now: DateTime<Utc>) -> bool {
	let Some(month) = month else {
		return spans
			.iter()
			.any(|(from, until)| *from <= now && now < *until);
	};
	let Some(start) = month.and_hms_opt(0, 0, 0).map(|at| at.and_utc()) else {
		return false;
	};
	let Some(end) = start.checked_add_months(Months::new(1)) else {
		return false;
	};
	start <= now
		&& spans
			.iter()
			.any(|(from, until)| *from < end && start < *until)
}

/// Whether `spans` ever earned the reward, so a refund leaves it be.
fn was_earned(month: Option<NaiveDate>, spans: &[Span]) -> bool {
	match month {
		None => !spans.is_empty(),
		Some(_) => is_due(month, spans, DateTime::<Utc>::MAX_UTC),
	}
}

/// What each completed order of the player's subscriptions paid for. A trial
/// pays nothing, so never counts.
async fn paid_spans(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<Vec<Span>, DbErr> {
	let months: HashMap<i32, i32> = Subscription::find()
		.filter(subscription::Column::PlayerId.eq(player_id))
		.find_also_related(SubscriptionPlan)
		.all(db)
		.await?
		.into_iter()
		.map(|(row, plan)| (row.id, plan.map_or(1, |plan| plan.interval_months)))
		.collect();
	if months.is_empty() {
		return Ok(Vec::new());
	}

	Ok(Transaction::find()
		.filter(transaction::Column::SubscriptionId.is_in(months.keys().copied()))
		.filter(transaction::Column::Status.is_in([
			TransactionStatus::Completed,
			// Unattributed, so the plan line stands.
			TransactionStatus::PartiallyRefunded,
		]))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|order| {
			let interval = Interval::months(*months.get(&order.subscription_id?)?)?;
			let from = order.completed_at.unwrap_or(order.created_at).to_utc();
			Some((from, interval.access_until(from)?))
		})
		.collect())
}

/// Grants every reward the player is owed and has not had. Each reward is its
/// own transaction, so one that fails does not hold back the rest.
pub(in crate::api::v1) async fn grant_due(
	state: &ApiState,
	player: &user::Model,
) -> Result<(), EventError> {
	let db = &state.database;
	let spans = paid_spans(db, player.id).await?;
	if spans.is_empty() {
		return Ok(());
	}
	let had: HashSet<i32> = PremiumRewardGrant::find()
		.filter(premium_reward_grant::Column::UserId.eq(player.id))
		.all(db)
		.await?
		.into_iter()
		.map(|grant| grant.reward_id)
		.collect();
	let now = Utc::now();

	for row in PremiumReward::find()
		.filter(premium_reward::Column::Enabled.eq(true))
		.all(db)
		.await?
	{
		if had.contains(&row.id) || !is_due(row.month, &spans, now) {
			continue;
		}
		let rewards: Vec<Reward> = from_value(row.rewards)?;
		let metadata = json!({ "reason": "premium", "reward_id": row.id });
		let txn = db.begin().await?;
		let mut granted = Vec::with_capacity(rewards.len());
		for reward in &rewards {
			granted.push(
				grant(
					&txn,
					player,
					reward,
					TransactionProvider::Subscription,
					metadata.clone(),
				)
				.await?,
			);
		}
		// A sweep racing the webhook rolls its copy back here.
		let inserted = PremiumRewardGrant::insert(premium_reward_grant::ActiveModel {
			reward_id: Set(row.id),
			user_id: Set(player.id),
			granted: Set(to_value(&granted)?),
			granted_at: ActiveValue::NotSet,
		})
		.on_conflict(
			OnConflict::columns([
				premium_reward_grant::Column::RewardId,
				premium_reward_grant::Column::UserId,
			])
			.do_nothing()
			.to_owned(),
		)
		.exec_without_returning(&txn)
		.await?;
		if inserted == 0 {
			continue;
		}
		txn.commit().await?;

		for (reward, granted) in rewards.iter().zip(&granted) {
			deliver(state, player.minecraft_uuid, reward, granted).await;
		}
	}
	Ok(())
}

/// Takes back each reward the player no longer paid for, after a refund or
/// chargeback. A chargeback won makes it due again.
async fn revoke_unearned(
	state: &ApiState,
	player: &user::Model,
) -> Result<(), EventError> {
	let db = &state.database;
	let held = PremiumRewardGrant::find()
		.filter(premium_reward_grant::Column::UserId.eq(player.id))
		.all(db)
		.await?;
	if held.is_empty() {
		return Ok(());
	}
	let spans = paid_spans(db, player.id).await?;
	let rows: HashMap<i32, premium_reward::Model> = PremiumReward::find()
		.filter(
			premium_reward::Column::Id.is_in(held.iter().map(|grant| grant.reward_id)),
		)
		.all(db)
		.await?
		.into_iter()
		.map(|row| (row.id, row))
		.collect();

	for grant in held {
		let Some(row) = rows.get(&grant.reward_id) else {
			continue;
		};
		if was_earned(row.month, &spans) {
			continue;
		}
		let txn = db.begin().await?;
		// Whoever deletes it does the revoking.
		let deleted = PremiumRewardGrant::delete_many()
			.filter(premium_reward_grant::Column::RewardId.eq(row.id))
			.filter(premium_reward_grant::Column::UserId.eq(player.id))
			.exec(&txn)
			.await?;
		if deleted.rows_affected == 0 {
			continue;
		}
		let granted: Vec<Granted> = from_value(grant.granted)?;
		let gone = take_back(&txn, player.id, row.id, &granted).await?;
		txn.commit().await?;

		let mut cosmetic_ids: Vec<i32> = Vec::new();
		let mut emote_ids: Vec<i32> = Vec::new();
		for granted in &granted {
			if let Granted::Cosmetic { cosmetic_ids: cosmetics, emote_ids: emotes } = granted {
				cosmetic_ids.extend(cosmetics.iter().filter(|id| gone.contains(id)));
				emote_ids.extend(emotes.iter().filter(|id| gone.contains(id)));
			}
		}
		if !gone.is_empty() {
			let unequip = HashMap::from([(player.minecraft_uuid, cosmetic_ids.clone())]);
			unequip_revoked(state, &unequip).await;
			notify(
				state,
				player.minecraft_uuid,
				&cosmetic_ids,
				&emote_ids,
				true,
			)
			.await;
		}
		// Mirrors the now disabled coupons to PayNow.
		let rewards: Vec<Reward> = from_value(row.rewards.clone())?;
		for (reward, granted) in rewards.iter().zip(&granted) {
			if matches!(granted, Granted::Coupon { .. }) {
				deliver(state, player.minecraft_uuid, reward, granted).await;
			}
		}
		warn!(
			player = player.id,
			reward = row.id,
			"Took back an unpaid Premium reward"
		);
	}
	Ok(())
}

/// Undoes one reward's grant inside `txn`, returning the cosmetics the player
/// no longer owns. Coupons are disabled; external rewards are only forgotten.
async fn take_back(
	txn: &impl ConnectionTrait,
	player_id: i32,
	reward_id: i32,
	granted: &[Granted],
) -> Result<HashSet<i32>, DbErr> {
	let transaction_ids: Vec<i32> = Transaction::find()
		.filter(transaction::Column::PlayerId.eq(player_id))
		.filter(transaction::Column::Provider.eq(TransactionProvider::Subscription))
		.filter(transaction::Column::SubscriptionId.is_null())
		.filter(transaction::Column::Status.eq(TransactionStatus::Completed))
		.all(txn)
		.await?
		.into_iter()
		.filter(|row| row.raw_metadata["reward_id"] == json!(reward_id))
		.map(|row| row.id)
		.collect();

	let mut gone = HashSet::new();
	if !transaction_ids.is_empty() {
		let moved: Vec<i32> = OwnershipGrant::update_many()
			.col_expr(ownership_grant::Column::Active, Expr::value(false))
			.filter(ownership_grant::Column::TransactionId.is_in(transaction_ids.clone()))
			.filter(ownership_grant::Column::Active.eq(true))
			.exec_with_returning(txn)
			.await?
			.into_iter()
			.map(|grant| grant.cosmetic_id)
			.collect();
		gone.extend(
			ownership::settle(txn, player_id, &moved)
				.await?
				.into_iter()
				.filter(|(_, settled)| *settled == Settled::Removed)
				.map(|(id, _)| id),
		);
		let mut removed: Vec<i32> = gone.iter().copied().collect();
		removed.sort_unstable();
		record_ownership_events(
			txn,
			player_id,
			&removed,
			OwnershipEventKind::Revoked,
			TransactionProvider::Subscription,
			None,
			None,
			None,
		)
		.await?;
		Transaction::update_many()
			.col_expr(
				transaction::Column::Status,
				Expr::value(TransactionStatus::Refunded),
			)
			.filter(transaction::Column::Id.is_in(transaction_ids))
			.exec(txn)
			.await?;
	}

	let coupons: Vec<i32> = granted
		.iter()
		.filter_map(|granted| match granted {
			Granted::Coupon { discount_id, .. } => Some(*discount_id),
			_ => None,
		})
		.collect();
	if !coupons.is_empty() {
		Discount::update_many()
			.col_expr(discount::Column::Enabled, Expr::value(false))
			.filter(discount::Column::Id.is_in(coupons))
			.exec(txn)
			.await?;
	}
	Ok(gone)
}

/// Tells the player's clients where their membership stands now.
async fn announce(state: &ApiState, player: &user::Model) -> Result<(), DbErr> {
	let until = subscriptions::member_until(&state.database, player.id).await?;
	send_to_owner(state, player.minecraft_uuid, || {
		ClientBoundPacket::PremiumUpdated {
			member: until.is_some(),
			until,
		}
	})
	.await;
	Ok(())
}

/// Brings a player's Premium in line after anything that changes it: grants
/// what is owed, takes back what is no longer paid for, and tells the client.
/// Best effort; the sweep catches missed grants.
pub(in crate::api::v1) fn spawn_refresh(state: &ApiState, player_id: i32) {
	let state = state.clone();
	tokio::spawn(async move {
		let player = match User::find_by_id(player_id).one(&state.database).await {
			Ok(Some(player)) => player,
			Ok(None) => return,
			Err(error) => {
				warn!(player_id, "Unable to load a Premium member: {error}");
				return;
			}
		};
		if let Err(error) = revoke_unearned(&state, &player).await {
			warn!(player_id, "Unable to take back Premium rewards: {error}");
		}
		if let Err(error) = grant_due(&state, &player).await {
			warn!(player_id, "Unable to grant Premium rewards: {error}");
		}
		if let Err(error) = announce(&state, &player).await {
			warn!(player_id, "Unable to announce Premium membership: {error}");
		}
	});
}

pub(in crate::api) fn spawn_premium_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				warn!("Unable to sweep Premium rewards: {error}");
			}
		}
	});
}

// ponytail: one pass per recent member; batch by reward if members reach the
// thousands.
async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let now = Utc::now();
	let since = now
		.checked_sub_days(Days::new(SWEEP_LOOKBACK_DAYS))
		.unwrap_or(now);
	let player_ids: HashSet<i32> = Subscription::find()
		.filter(subscription::Column::CurrentPeriodEnd.gt(since.fixed_offset()))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|row| row.player_id)
		.collect();
	if player_ids.is_empty() {
		return Ok(());
	}

	for player in User::find()
		.filter(user::Column::Id.is_in(player_ids))
		.all(&state.database)
		.await?
	{
		if let Err(error) = grant_due(state, &player).await {
			warn!(
				player = player.id,
				"Unable to grant Premium rewards: {error}"
			);
		}
	}
	Ok(())
}

/// The welcome rewards and every drop up to this month, newest first, with
/// what the player received of each.
pub(super) async fn of_member(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<Vec<MemberReward>, EventError> {
	let mut granted: HashMap<i32, Vec<Granted>> = PremiumRewardGrant::find()
		.filter(premium_reward_grant::Column::UserId.eq(player_id))
		.all(db)
		.await?
		.into_iter()
		.map(|grant| Ok((grant.reward_id, from_value(grant.granted)?)))
		.collect::<Result<_, EventError>>()?;
	let now = Utc::now().date_naive();

	PremiumReward::find()
		.filter(premium_reward::Column::Enabled.eq(true))
		.order_by_desc(premium_reward::Column::Month)
		.order_by_desc(premium_reward::Column::Id)
		.all(db)
		.await?
		.into_iter()
		.filter(|row| row.month.is_none_or(|month| month <= now))
		.map(|row| {
			Ok(MemberReward {
				granted: granted.remove(&row.id),
				id: row.id,
				name: row.name,
				month: row.month,
				rewards: from_value(row.rewards)?,
			})
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use chrono::{DateTime, NaiveDate, Utc};

	use super::{is_due, was_earned};

	fn at(value: &str) -> DateTime<Utc> {
		value.parse().expect("fixture is a valid date")
	}

	fn month(value: &str) -> Option<NaiveDate> {
		Some(value.parse().expect("fixture is a valid day"))
	}

	#[test]
	fn a_drop_reaches_whoever_was_paid_up_during_its_month() {
		let now = at("2026-12-20T00:00:00Z");
		// Paid 5 November, ran out on 8 December with grace.
		let lapsed = [(at("2026-11-05T00:00:00Z"), at("2026-12-08T00:00:00Z"))];
		let paid_up = [(at("2026-12-10T00:00:00Z"), at("2027-01-13T00:00:00Z"))];

		assert!(
			is_due(month("2026-12-01"), &lapsed, now),
			"paid for part of December"
		);
		assert!(is_due(month("2026-11-01"), &lapsed, now));
		assert!(
			!is_due(month("2026-10-01"), &lapsed, now),
			"before they joined"
		);
		assert!(
			!is_due(month("2027-01-01"), &paid_up, now),
			"not dropped yet"
		);

		assert!(
			is_due(None, &paid_up, now),
			"welcome needs a cycle running now"
		);
		assert!(!is_due(None, &lapsed, now));
		assert!(!is_due(month("2026-12-01"), &[], now));
	}

	#[test]
	fn a_refund_keeps_only_what_the_remaining_payments_earned() {
		let november = [(at("2026-11-05T00:00:00Z"), at("2026-12-08T00:00:00Z"))];

		assert!(was_earned(None, &november), "welcome needs any payment");
		assert!(
			was_earned(month("2026-12-01"), &november),
			"grace reaches December"
		);
		assert!(!was_earned(month("2027-01-01"), &november));
		assert!(
			!was_earned(None, &[]),
			"refunding every payment takes it all"
		);
		assert!(!was_earned(month("2026-11-01"), &[]));
	}
}
