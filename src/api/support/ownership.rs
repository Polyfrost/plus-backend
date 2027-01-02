use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_events,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{Expr, LockBehavior, LockType}
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::{has, perm, roles_of, union},
	support::{
		SupportResult,
		away,
		events,
		held,
		push::{self, Audience, PushKind},
		settings::SupportSettings,
		staff::access::{Ownership, owner_of, ownership_of}
	}
};

const BATCH: u64 = 100;
/// Keeps a backlog, such as after a shorter timeout, from being pushed or
/// released all at once.
const PER_SWEEP: u64 = 1;

pub(super) const RELEASE_WARNING: &str = "release_warning";
pub(super) const RELEASE_TIMEOUT: &str = "timeout";
pub(super) const RELEASE_PERMISSION: &str = "permission";

/// The oldest message the owner hasn't answered counts, so a player who writes
/// again doesn't push the release back.
const CLOCK_SQL: &str = concat!(
	"GREATEST(support_tickets.owned_at, support_tickets.owner_last_reply_at, ",
	"(SELECT min(m.created_at) FROM support_messages m ",
	"WHERE m.ticket_id = support_tickets.id AND m.author_kind = 'contact' ",
	"AND NOT m.awaiting_choice AND m.created_at > GREATEST(support_tickets.owned_at, ",
	"support_tickets.owner_last_reply_at)), ",
	"(SELECT max(e.created_at) FROM support_events e ",
	"WHERE e.ticket_id = support_tickets.id ",
	"AND e.kind IN ('status', 'escalate', 'snooze')))"
);

const OWNER_REPLY_CLOCK_SQL: &str =
	"GREATEST(support_tickets.owned_at, support_tickets.owner_last_reply_at)";

const TAKEN_FROM_AGENT_SQL: &str = concat!(
	"NOT EXISTS (SELECT 1 FROM support_events e ",
	"WHERE e.ticket_id = support_tickets.id AND e.kind = 'takeover' ",
	"AND e.data->>'from' = 'agent' ",
	"AND e.created_at >= support_tickets.owned_at ",
	"AND e.created_at > COALESCE((SELECT max(m.created_at) FROM support_messages m ",
	"WHERE m.ticket_id = support_tickets.id AND m.author_kind = 'contact' ",
	"AND NOT m.internal AND NOT m.awaiting_choice), '-infinity'::timestamptz))"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
	Claimed(i32),
	Assigned { user_id: i32, by: i32 },
	UpForGrabs,
	Agent
}

pub(super) async fn set_owner(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	owner: Owner,
	actor: Option<i32>,
	kind: &str,
	data: Value
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let ticket_id = ticket.id;
	let mut data = data;
	if let (
		Some(since),
		Owner::Claimed(_) | Owner::Assigned { .. },
		Value::Object(fields)
	) = (ticket.up_for_grabs_since, owner, &mut data)
	{
		fields.insert("up_since".to_owned(), json!(since));
	}
	held::drop_held(db, ticket_id, kind).await?;
	let mut active: support_tickets::ActiveModel = ticket.into();
	match owner {
		Owner::Claimed(user_id) => {
			active.assignee_id = Set(Some(user_id));
			active.assignment = Set(Some(SupportAssignment::Claimed));
			active.assigned_by_id = Set(None);
			active.owned_at = Set(Some(now));
			active.up_for_grabs_since = Set(None);
		}
		Owner::Assigned { user_id, by } => {
			active.assignee_id = Set(Some(user_id));
			active.assignment = Set(Some(SupportAssignment::Assigned));
			active.assigned_by_id = Set(Some(by));
			active.owned_at = Set(Some(now));
			active.up_for_grabs_since = Set(None);
		}
		Owner::UpForGrabs => {
			active.assignee_id = Set(None);
			active.assignment = Set(None);
			active.assigned_by_id = Set(None);
			active.owned_at = Set(None);
			active.up_for_grabs_since = Set(Some(now));
		}
		Owner::Agent => {
			active.assignee_id = Set(None);
			active.assignment = Set(Some(SupportAssignment::Agent));
			active.assigned_by_id = Set(None);
			active.owned_at = Set(Some(now));
			active.up_for_grabs_since = Set(None);
			active.agent_paused_until = Set(None);
			active.agent_paused_by = Set(None);
			active.filing_since = Set(None);
			active.whispered_at = Set(None);
		}
	}
	active.owner_last_reply_at = Set(None);
	active.info_gathering_since = Set(None);
	active.updated_at = Set(now);
	let updated = active.update(db).await?;
	events::write(db, ticket_id, actor, kind, data).await?;
	Ok(updated)
}

pub(super) fn release_data(ticket: &support_tickets::Model) -> Value {
	json!({ "from": owner_of(ticket), "assignment": ticket.assignment })
}

pub(super) async fn release(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	kind: &str,
	reason: Option<&str>
) -> Result<support_tickets::Model, DbErr> {
	let mut data = release_data(&ticket);
	if let Some(reason) = reason {
		data["reason"] = reason.into();
	}
	set_owner(db, ticket, Owner::UpForGrabs, actor, kind, data).await
}

fn snooze_over(now: DateTime<FixedOffset>) -> Condition {
	Condition::all()
		.add(support_tickets::Column::SnoozeRelease.is_null())
		.add(
			Condition::any()
				.add(support_tickets::Column::SnoozedUntil.is_null())
				.add(support_tickets::Column::SnoozedUntil.lte(now))
		)
}

fn waiting_on_owner(now: DateTime<FixedOffset>) -> Condition {
	Condition::all()
		.add(support_tickets::Column::AssigneeId.is_not_null())
		.add(support_tickets::Column::Status.eq(SupportTicketStatus::Open))
		.add(support_tickets::Column::EscalatedAt.is_null())
		.add(snooze_over(now))
}

fn waits_on_owner(ticket: &support_tickets::Model, now: DateTime<FixedOffset>) -> bool {
	ticket.assignee_id.is_some()
		&& ticket.status == SupportTicketStatus::Open
		&& ticket.escalated_at.is_none()
		&& ticket.snooze_release.is_none()
		&& ticket.snoozed_until.is_none_or(|until| until <= now)
}

pub(super) fn claim_running(now: DateTime<FixedOffset>) -> Condition {
	waiting_on_owner(now)
		.add(support_tickets::Column::Assignment.eq(SupportAssignment::Claimed))
}

fn assignment_running(now: DateTime<FixedOffset>) -> Condition {
	waiting_on_owner(now)
		.add(support_tickets::Column::Assignment.eq(SupportAssignment::Assigned))
}

pub(super) fn counts_as_claim(ticket: &support_tickets::Model) -> bool {
	waits_on_owner(ticket, Utc::now().fixed_offset())
}

fn ago(now: DateTime<Utc>, secs: u64) -> DateTime<FixedOffset> {
	i64::try_from(secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.and_then(|span| now.checked_sub_signed(span))
		.unwrap_or(DateTime::<Utc>::MIN_UTC)
		.fixed_offset()
}

fn after(at: DateTime<FixedOffset>, secs: u64) -> Option<DateTime<FixedOffset>> {
	i64::try_from(secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.and_then(|span| at.checked_add_signed(span))
}

pub(super) fn stale_condition(now: DateTime<Utc>, timeout_secs: u64) -> Condition {
	let at = now.fixed_offset();
	let away = away::away_users(at);
	Condition::all()
		.add(support_tickets::Column::Assignment.eq(SupportAssignment::Assigned))
		.add(
			Condition::any()
				.add(waiting_on_owner(at).add(Expr::cust_with_values(
					format!("{OWNER_REPLY_CLOCK_SQL} <= $1"),
					[ago(now, timeout_secs)]
				)))
				.add(support_tickets::Column::AssigneeId.in_subquery(away))
		)
}

pub(super) async fn waiting_claims(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<u64, DbErr> {
	SupportTickets::find()
		.filter(claim_running(Utc::now().fixed_offset()))
		.filter(support_tickets::Column::AssigneeId.eq(user_id))
		.filter(Expr::cust(TAKEN_FROM_AGENT_SQL))
		.count(db)
		.await
}

pub(super) async fn waiting_claims_of(
	db: &impl ConnectionTrait,
	user_ids: &[i32]
) -> Result<HashMap<i32, u64>, DbErr> {
	if user_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let rows: Vec<(Option<i32>, i64)> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::AssigneeId)
		.column_as(Expr::cust("count(*)"), "held")
		.filter(claim_running(Utc::now().fixed_offset()))
		.filter(support_tickets::Column::AssigneeId.is_in(user_ids.to_vec()))
		.filter(Expr::cust(TAKEN_FROM_AGENT_SQL))
		.group_by(support_tickets::Column::AssigneeId)
		.into_tuple()
		.all(db)
		.await?;
	Ok(rows
		.into_iter()
		.filter_map(|(id, held)| Some((id?, u64::try_from(held).unwrap_or(0))))
		.collect())
}

pub(super) async fn releases_at_many(
	db: &impl ConnectionTrait,
	tickets: &[support_tickets::Model],
	settings: &SupportSettings
) -> Result<HashMap<Uuid, DateTime<FixedOffset>>, DbErr> {
	type Moment = Option<DateTime<FixedOffset>>;

	let now = Utc::now().fixed_offset();
	let ids: Vec<Uuid> = tickets
		.iter()
		.filter(|ticket| {
			ownership_of(ticket) == Ownership::Claimed && waits_on_owner(ticket, now)
		})
		.map(|ticket| ticket.id)
		.collect();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	let clocks: Vec<(Uuid, Moment, Moment)> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.column_as(Expr::cust(CLOCK_SQL), "clock")
		.column_as(
			Expr::cust(format!(
				"(SELECT max(w.created_at) FROM support_events w WHERE w.ticket_id = \
				 support_tickets.id AND w.kind = '{RELEASE_WARNING}')"
			)),
			"warned_at"
		)
		.filter(support_tickets::Column::Id.is_in(ids))
		.into_tuple()
		.all(db)
		.await?;
	Ok(clocks
		.into_iter()
		.filter_map(|(id, clock, warned_at)| {
			let clock = clock?;
			// a claim that wasn't warned yet can be warned now at the earliest
			let warned_at = warned_at.filter(|at| *at >= clock).unwrap_or(now);
			let release = after(clock, settings.claim_timeout_secs)?
				.max(after(warned_at, settings.release_warning_secs)?);
			Some((id, release))
		})
		.collect())
}

async fn clock_of(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	let clock: Option<Option<DateTime<FixedOffset>>> =
		SupportTickets::find_by_id(ticket_id)
			.select_only()
			.column_as(Expr::cust(CLOCK_SQL), "clock")
			.into_tuple()
			.one(db)
			.await?;
	Ok(clock.flatten())
}

pub(super) async fn releases_at(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	settings: &SupportSettings
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(releases_at_many(db, std::slice::from_ref(ticket), settings)
		.await?
		.remove(&ticket.id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseStep {
	Warn,
	Release
}

pub(super) fn release_step(
	now: DateTime<Utc>,
	clock: DateTime<Utc>,
	timeout_secs: u64,
	warning_secs: u64,
	warned_at: Option<DateTime<Utc>>
) -> Option<ReleaseStep> {
	let since = |at: DateTime<Utc>| {
		u64::try_from(now.signed_duration_since(at).num_seconds()).unwrap_or(0)
	};
	match warned_at {
		None => (since(clock) >= timeout_secs.saturating_sub(warning_secs))
			.then_some(ReleaseStep::Warn),
		Some(at) => (since(clock) >= timeout_secs && since(at) >= warning_secs)
			.then_some(ReleaseStep::Release)
	}
}

pub(super) async fn can_own(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<bool, DbErr> {
	match User::find_by_id(user_id).one(db).await? {
		Some(user) if !user.blacklisted => {}
		_ => return Ok(false)
	}
	let bits = union(&roles_of(db, user_id).await?);
	Ok(has(bits, perm::MANAGE_SUPPORT))
}

pub(super) async fn sweep(state: &ApiState) -> SupportResult<bool> {
	let back = away::sweep(state).await;
	let timeouts = sweep_timeouts(state).await;
	let assigned = remind_assigned(state).await;
	let lost = sweep_lost_owners(state).await;
	back.and(timeouts).and(assigned).and(lost).map(|()| false)
}

async fn sweep_timeouts(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let support = &settings.support;
	let now = Utc::now();
	let due = ago(
		now,
		support
			.claim_timeout_secs
			.saturating_sub(support.release_warning_secs)
	);
	let ids: Vec<Uuid> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(claim_running(now.fixed_offset()))
		.filter(Expr::cust_with_values(format!("{CLOCK_SQL} <= $1"), [due]))
		.order_by_asc(support_tickets::Column::OwnedAt)
		.limit(BATCH)
		.into_tuple()
		.all(&state.database)
		.await?;
	let mut acted = 0;
	for id in ids {
		match timeout_one(state, support, id).await {
			Ok(true) => acted += 1,
			Ok(false) => {}
			Err(error) =>
				tracing::warn!(%id, error = %error, "a claim release check failed"),
		}
		if acted == PER_SWEEP {
			break;
		}
	}
	Ok(())
}

async fn warned_at(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	clock: DateTime<FixedOffset>
) -> Result<Option<DateTime<Utc>>, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(RELEASE_WARNING))
		.filter(support_events::Column::CreatedAt.gte(clock))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.map(|event| event.created_at.to_utc()))
}

/// Someone chose the owner of an assigned ticket, so it is never released. The
/// owner is told once per wait.
async fn remind_assigned(state: &ApiState) -> SupportResult<()> {
	let timeout = state.settings.get().support.claim_timeout_secs;
	let txn = state.database.begin().await?;
	let late = late_assignments(&txn, Utc::now(), timeout).await?;
	txn.commit().await?;
	for (owner, ticket) in late {
		tell_owner(
			state,
			owner,
			&ticket,
			"The player is still waiting for your reply."
		);
	}
	Ok(())
}

async fn late_assignments(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>,
	timeout_secs: u64
) -> SupportResult<Vec<(i32, support_tickets::Model)>> {
	let found = SupportTickets::find()
		.filter(assignment_running(now.fixed_offset()))
		.filter(Expr::cust_with_values(format!("{CLOCK_SQL} <= $1"), [ago(
			now,
			timeout_secs
		)]))
		.filter(Expr::cust(format!(
			"NOT EXISTS (SELECT 1 FROM support_events w WHERE w.ticket_id = \
			 support_tickets.id AND w.kind = '{RELEASE_WARNING}' AND w.created_at >= \
			 {CLOCK_SQL})"
		)))
		.order_by_asc(support_tickets::Column::OwnedAt)
		.limit(PER_SWEEP)
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.all(db)
		.await?;
	let mut late = Vec::with_capacity(found.len());
	for ticket in found {
		let Some(owner) = ticket.assignee_id else {
			continue;
		};
		events::write(
			db,
			ticket.id,
			None,
			RELEASE_WARNING,
			json!({ "owner": owner, "assigned": true })
		)
		.await?;
		late.push((owner, ticket));
	}
	Ok(late)
}

fn tell_owner(state: &ApiState, owner: i32, ticket: &support_tickets::Model, text: &str) {
	state.support_runtime.push().ticket(
		Audience::User(owner),
		PushKind::ReleaseWarning,
		ticket,
		Some(text.to_owned())
	);
}

/// Whether the claim was released or its owner warned.
async fn timeout_one(
	state: &ApiState,
	settings: &SupportSettings,
	id: Uuid
) -> SupportResult<bool> {
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(id)
		.filter(claim_running(now.fixed_offset()))
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(false);
	};
	let Some(clock) = clock_of(&txn, ticket.id).await? else {
		return Ok(false);
	};
	let warned = warned_at(&txn, ticket.id, clock).await?;
	let step = release_step(
		now,
		clock.with_timezone(&Utc),
		settings.claim_timeout_secs,
		settings.release_warning_secs,
		warned
	);
	match step {
		Some(ReleaseStep::Release) => {
			let owner = ticket.assignee_id;
			let released =
				release(&txn, ticket, None, "auto_release", Some(RELEASE_TIMEOUT))
					.await?;
			txn.commit().await?;
			state
				.support_runtime
				.staff_events()
				.ticket_updated(&released);
			if let Some(owner) = owner {
				tell_owner(
					state,
					owner,
					&released,
					"Your claim ran out while the player waited. It's up for grabs \
					 again."
				);
			}
		}
		Some(ReleaseStep::Warn) => {
			events::write(
				&txn,
				ticket.id,
				None,
				RELEASE_WARNING,
				json!({
					"owner": ticket.assignee_id,
					"releases_at": after(clock, settings.claim_timeout_secs)
						.max(after(now.fixed_offset(), settings.release_warning_secs)),
				})
			)
			.await?;
			txn.commit().await?;
			if let Some(owner) = ticket.assignee_id {
				push::notify(state, owner, PushKind::ReleaseWarning, &ticket);
			}
		}
		None => return Ok(false)
	}
	Ok(true)
}

fn owned_open() -> Condition {
	Condition::all()
		.add(support_tickets::Column::AssigneeId.is_not_null())
		.add(
			support_tickets::Column::Assignment
				.is_in([SupportAssignment::Claimed, SupportAssignment::Assigned])
		)
		.add(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
}

async fn sweep_lost_owners(state: &ApiState) -> SupportResult<()> {
	let owners: Vec<Option<i32>> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::AssigneeId)
		.distinct()
		.filter(owned_open())
		.into_tuple()
		.all(&state.database)
		.await?;
	for owner in owners.into_iter().flatten() {
		if can_own(&state.database, owner).await? {
			continue;
		}
		let ids: Vec<Uuid> = SupportTickets::find()
			.select_only()
			.column(support_tickets::Column::Id)
			.filter(owned_open())
			.filter(support_tickets::Column::AssigneeId.eq(owner))
			.limit(BATCH)
			.into_tuple()
			.all(&state.database)
			.await?;
		for id in ids {
			if let Err(error) = lost_one(state, owner, id).await {
				tracing::warn!(%id, error = %error, "a support owner release failed");
			}
		}
	}
	Ok(())
}

async fn lost_one(state: &ApiState, owner: i32, id: Uuid) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(id)
		.filter(owned_open())
		.filter(support_tickets::Column::AssigneeId.eq(owner))
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	let released =
		release(&txn, ticket, None, "auto_release", Some(RELEASE_PERMISSION)).await?;
	txn.commit().await?;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&released);
	Ok(())
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};

	use super::{ReleaseStep, release_step};

	const HOUR: u64 = 60 * 60;

	#[test]
	fn claims_warn_six_hours_ahead_then_release() {
		let now = Utc::now();
		let at = |hours: i64| now - TimeDelta::hours(hours);
		let step = |hours: i64, warned: Option<i64>| {
			release_step(now, at(hours), 36 * HOUR, 6 * HOUR, warned.map(at))
		};
		assert_eq!(step(29, None), None);
		assert_eq!(step(30, None), Some(ReleaseStep::Warn));
		assert_eq!(step(31, Some(1)), None);
		assert_eq!(step(36, Some(6)), Some(ReleaseStep::Release));
		assert_eq!(step(90, None), Some(ReleaseStep::Warn));
		assert_eq!(step(95, Some(5)), None);
		assert_eq!(step(96, Some(6)), Some(ReleaseStep::Release));
		assert_eq!(step(-1, None), None);
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn an_overdue_assignment_is_reported_once_and_kept() {
		use entities::{
			prelude::SupportTickets,
			sea_orm_active_enums::SupportAssignment
		};
		use migrations::{Migrator, MigratorTrait};
		use sea_orm::{
			ColumnTrait,
			ConnectionTrait,
			Database,
			EntityTrait,
			QueryFilter,
			TransactionTrait
		};
		use uuid::Uuid;

		use super::{
			SupportSettings,
			claim_running,
			clock_of,
			late_assignments,
			releases_at,
			support_tickets
		};

		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let txn = db.begin().await.expect("test step");
		let [assigned, claimed, assigned_held, claimed_held] =
			[(); 4].map(|()| Uuid::new_v4());
		let user: i32 = txn
			.query_one(sea_orm::Statement::from_string(
				sea_orm::DbBackend::Postgres,
				format!(
					"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{assigned}') \
					 RETURNING id"
				)
			))
			.await
			.expect("test step")
			.expect("test step")
			.try_get("", "id")
			.expect("test step");
		for (id, assignment, status) in [
			(assigned, "assigned", "open"),
			(claimed, "claimed", "open"),
			(assigned_held, "assigned", "on_hold"),
			(claimed_held, "claimed", "on_hold")
		] {
			txn.execute_unprepared(&format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
				 assignment, assignee_id, assigned_by_id, owned_at) VALUES ('{id}', \
				 '{id}', 'discord', '{status}', '{assignment}', {user}, {by}, now() - \
				 interval '1000 days')",
				by = if assignment == "assigned" {
					user.to_string()
				} else {
					"NULL".to_owned()
				}
			))
			.await
			.expect("test step");
			for hours in [30, 2] {
				txn.execute_unprepared(&format!(
					"INSERT INTO support_messages (ticket_id, author_kind, channel, \
					 content, created_at) VALUES ('{id}', 'contact', 'discord', 'x', \
					 now() - interval '{hours} hours')"
				))
				.await
				.expect("test step");
			}
		}
		for id in [assigned_held, claimed_held] {
			txn.execute_unprepared(&format!(
				"INSERT INTO support_events (ticket_id, kind, data, created_at) VALUES \
				 ('{id}', 'status', '{{\"to\": \"on_hold\", \"reason\": \
				 \"waiting_fix\"}}', now() - interval '29 hours')"
			))
			.await
			.expect("test step");
		}
		let now = Utc::now();
		let claims: Vec<Uuid> = SupportTickets::find()
			.filter(claim_running(now.fixed_offset()))
			.filter(support_tickets::Column::AssigneeId.eq(user))
			.all(&txn)
			.await
			.expect("test step")
			.into_iter()
			.map(|ticket| ticket.id)
			.collect();
		assert_eq!(claims, vec![claimed]);
		let clock = clock_of(&txn, claimed)
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!((now - clock.to_utc()).num_hours(), 30);

		let settings = SupportSettings {
			claim_timeout_secs: 24 * HOUR,
			..SupportSettings::default()
		};
		let ticket = SupportTickets::find_by_id(claimed)
			.one(&txn)
			.await
			.expect("test step")
			.expect("test step");
		let left = async || {
			let at = releases_at(&txn, &ticket, &settings)
				.await
				.expect("test step")
				.expect("test step");
			(at.to_utc() - now + TimeDelta::minutes(5)).num_hours()
		};
		assert_eq!(left().await, 6);
		txn.execute_unprepared(&format!(
			"INSERT INTO support_events (ticket_id, kind, data, created_at) VALUES \
			 ('{claimed}', 'release_warning', '{{}}', now() - interval '2 hours')"
		))
		.await
		.expect("test step");
		assert_eq!(left().await, 4);

		let late = async || -> Vec<Uuid> {
			late_assignments(&txn, now, 24 * HOUR)
				.await
				.expect("test step")
				.into_iter()
				.map(|(_, ticket)| ticket.id)
				.filter(|id| {
					[assigned, claimed, assigned_held, claimed_held].contains(id)
				})
				.collect()
		};
		assert_eq!(late().await, vec![assigned]);
		assert_eq!(late().await, Vec::<Uuid>::new());
		let kept = SupportTickets::find_by_id(assigned)
			.one(&txn)
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!(kept.assignment, Some(SupportAssignment::Assigned));
	}
}
