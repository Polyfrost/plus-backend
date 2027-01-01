use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_staff_status,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	QueryTrait,
	Set,
	TransactionTrait,
	sea_query::{Expr, OnConflict, SelectStatement}
};
use serde_json::json;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		feed::OWNERSHIP_EVENTS,
		ownership::{self, Owner}
	}
};

const MAX_NOTE_CHARS: usize = 500;
pub(super) const AWAY_RELEASE: &str = "away_release";
/// Keeps an away time that ended long ago from claiming tickets out of the
/// blue.
const ENDED_WITHIN: TimeDelta = TimeDelta::days(1);
/// Any later owner, release or handoff writes a newer ownership event, so only
/// tickets nobody took since come back.
const LOST_BY_AWAY_SQL: &str = concat!(
	"(SELECT e.kind = 'away_release' AND e.actor_user_id = $1 FROM support_events e ",
	"WHERE e.ticket_id = support_tickets.id AND e.kind = ANY($2) ",
	"ORDER BY e.id DESC LIMIT 1)"
);

pub(super) async fn is_away(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<bool, DbErr> {
	let now = Utc::now().fixed_offset();
	Ok(SupportStaffStatus::find_by_id(user_id)
		.one(db)
		.await?
		.and_then(|status| status.away_until)
		.is_some_and(|until| until > now))
}

pub(super) fn away_users(at: DateTime<FixedOffset>) -> SelectStatement {
	SupportStaffStatus::find()
		.select_only()
		.column(support_staff_status::Column::UserId)
		.filter(support_staff_status::Column::AwayUntil.gt(at))
		.into_query()
}

pub(super) enum AwayChange {
	Keep,
	Until(DateTime<FixedOffset>),
	Back
}

pub(super) fn clean_note(note: Option<String>) -> SupportResult<Option<String>> {
	let note = note
		.map(|note| note.trim().to_owned())
		.filter(|note| !note.is_empty());
	if note
		.as_ref()
		.is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
	{
		return Err(SupportError::invalid(
			"away_note can be at most 500 characters"
		));
	}
	Ok(note)
}

async fn reclaim(
	db: &impl ConnectionTrait,
	user_id: i32
) -> SupportResult<Vec<support_tickets::Model>> {
	if !ownership::can_own(db, user_id).await? {
		return Ok(Vec::new());
	}
	let kinds: Vec<String> = OWNERSHIP_EVENTS.map(str::to_owned).to_vec();
	let lost = SupportTickets::find()
		.filter(support_tickets::Column::Assignment.is_null())
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust_with_values(LOST_BY_AWAY_SQL, [
			sea_orm::Value::from(user_id),
			kinds.into()
		]))
		.lock_exclusive()
		.all(db)
		.await?;
	let mut claimed = Vec::with_capacity(lost.len());
	for ticket in lost {
		claimed.push(
			ownership::set_owner(
				db,
				ticket,
				Owner::Claimed(user_id),
				Some(user_id),
				"claim",
				json!({ "auto": true, "via": "back" })
			)
			.await?
		);
	}
	Ok(claimed)
}

/// Ends away times that ran out, and gives their tickets back.
pub(super) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let now = Utc::now().fixed_offset();
	let over = SupportStaffStatus::find()
		.filter(support_staff_status::Column::AwayUntil.lte(now))
		.filter(support_staff_status::Column::AwayUntil.gt(now - ENDED_WITHIN))
		.all(&state.database)
		.await?;
	for status in over {
		if let Err(error) = end_away(state, status.user_id).await {
			tracing::warn!(user_id = status.user_id, error = %error, "couldn't give tickets back after an away time");
		}
	}
	Ok(())
}

async fn end_away(state: &ApiState, user_id: i32) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let claimed = clear_ended(&txn, user_id).await?;
	txn.commit().await?;
	for ticket in &claimed {
		state.support_runtime.staff_events().ticket_updated(ticket);
	}
	Ok(())
}

async fn clear_ended(
	db: &impl ConnectionTrait,
	user_id: i32
) -> SupportResult<Vec<support_tickets::Model>> {
	let Some(status) = SupportStaffStatus::find_by_id(user_id)
		.filter(support_staff_status::Column::AwayUntil.lte(Utc::now().fixed_offset()))
		.lock_exclusive()
		.one(db)
		.await?
	else {
		return Ok(Vec::new());
	};
	let mut active: support_staff_status::ActiveModel = status.into();
	active.away_until = Set(None);
	active.away_note = Set(None);
	active.update(db).await?;
	reclaim(db, user_id).await
}

pub(super) async fn set_away(
	state: &ApiState,
	user_id: i32,
	change: AwayChange,
	note: Option<Option<String>>
) -> SupportResult<()> {
	let now = Utc::now().fixed_offset();
	if let AwayChange::Until(until) = change
		&& until <= now
	{
		return Err(SupportError::invalid("away_until must be in the future"));
	}
	let note = note.map(clean_note).transpose()?;
	let txn = state.database.begin().await?;
	let current = SupportStaffStatus::find_by_id(user_id)
		.lock_exclusive()
		.one(&txn)
		.await?;
	let was_away = current
		.as_ref()
		.and_then(|status| status.away_until)
		.is_some_and(|until| until > now);
	let (away_until, away_note) = match change {
		AwayChange::Back => (None, None),
		AwayChange::Until(until) => (
			Some(until),
			note.unwrap_or_else(|| {
				current
					.as_ref()
					.filter(|_| was_away)
					.and_then(|status| status.away_note.clone())
			})
		),
		AwayChange::Keep => {
			if !was_away {
				if note.is_some() {
					return Err(SupportError::invalid(
						"Set away_until to go away before adding a note"
					));
				}
				return Ok(());
			}
			(
				current.as_ref().and_then(|status| status.away_until),
				note.unwrap_or_else(|| {
					current.as_ref().and_then(|status| status.away_note.clone())
				})
			)
		}
	};
	SupportStaffStatus::insert(support_staff_status::ActiveModel {
		user_id: Set(user_id),
		away_until: Set(away_until),
		away_note: Set(away_note),
		notify: Set(json!({})),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(support_staff_status::Column::UserId)
			.update_columns([
				support_staff_status::Column::AwayUntil,
				support_staff_status::Column::AwayNote
			])
			.to_owned()
	)
	.exec_without_returning(&txn)
	.await?;
	let mut moved = Vec::new();
	if matches!(change, AwayChange::Back)
		&& current.is_some_and(|status| status.away_until.is_some())
	{
		moved = reclaim(&txn, user_id).await?;
	}
	if !was_away && matches!(change, AwayChange::Until(_)) {
		let claimed = SupportTickets::find()
			.filter(support_tickets::Column::AssigneeId.eq(user_id))
			.filter(support_tickets::Column::Assignment.eq(SupportAssignment::Claimed))
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.lock_exclusive()
			.all(&txn)
			.await?;
		for ticket in claimed {
			moved.push(
				ownership::release(
					&txn,
					ticket,
					Some(user_id),
					AWAY_RELEASE,
					Some("away")
				)
				.await?
			);
		}
	}
	txn.commit().await?;
	for ticket in &moved {
		state.support_runtime.staff_events().ticket_updated(ticket);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use entities::prelude::{SupportStaffStatus, SupportTickets};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ConnectionTrait,
		Database,
		DbBackend,
		EntityTrait,
		Statement,
		TransactionTrait
	};
	use serde_json::json;
	use uuid::Uuid;

	use super::{AWAY_RELEASE, clear_ended, reclaim};
	use crate::api::{
		permissions::perm,
		support::ownership::{self, Owner}
	};

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn coming_back_claims_only_tickets_nobody_took_since() {
		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let txn = db.begin().await.expect("test step");
		let mut users = Vec::new();
		for _ in 0..2 {
			let row = txn
				.query_one(Statement::from_string(
					DbBackend::Postgres,
					format!(
						"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{}') RETURNING \
						 id",
						Uuid::new_v4()
					)
				))
				.await
				.expect("test step")
				.expect("test step");
			users.push(row.try_get::<i32>("", "id").expect("test step"));
		}
		let (me, other) = (users[0], users[1]);
		let [mine, closed, dropped, taken, theirs] = [(); 5].map(|()| Uuid::new_v4());
		for (id, owner) in [
			(mine, me),
			(closed, me),
			(dropped, me),
			(taken, me),
			(theirs, other)
		] {
			txn.execute_unprepared(&format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
				 assignment, assignee_id, owned_at) VALUES ('{id}', '{id}', 'discord', \
				 'open', 'claimed', {owner}, now())"
			))
			.await
			.expect("test step");
			let ticket = load(&txn, id).await;
			ownership::release(&txn, ticket, Some(owner), AWAY_RELEASE, Some("away"))
				.await
				.expect("test step");
		}
		txn.execute_unprepared(&format!(
			"UPDATE support_tickets SET status = 'closed' WHERE id = '{closed}'"
		))
		.await
		.expect("test step");
		for id in [dropped, taken] {
			let ticket = load(&txn, id).await;
			let owned = Owner::Claimed(other);
			ownership::set_owner(&txn, ticket, owned, Some(other), "claim", json!({}))
				.await
				.expect("test step");
		}
		let ticket = load(&txn, dropped).await;
		ownership::release(&txn, ticket, Some(other), "release", None)
			.await
			.expect("test step");
		assert!(
			reclaim(&txn, me).await.expect("test step").is_empty(),
			"someone who lost their staff role gets nothing back"
		);
		txn.execute_unprepared(&format!(
			"WITH r AS (INSERT INTO role (name, position, permissions) VALUES \
			 ('{mine}', 1, {bits}) RETURNING id) INSERT INTO user_role (user_id, \
			 role_id) SELECT {me}, id FROM r",
			bits = perm::MANAGE_SUPPORT
		))
		.await
		.expect("test step");
		let away_until = |at: &str| {
			format!(
				"INSERT INTO support_staff_status (user_id, away_until, away_note, \
				 notify) VALUES ({me}, {at}, 'lunch', '{{}}') ON CONFLICT (user_id) DO \
				 UPDATE SET away_until = EXCLUDED.away_until"
			)
		};
		txn.execute_unprepared(&away_until("now() + interval '1 hour'"))
			.await
			.expect("test step");
		assert!(
			clear_ended(&txn, me).await.expect("test step").is_empty(),
			"still away"
		);
		txn.execute_unprepared(&away_until("now() - interval '1 minute'"))
			.await
			.expect("test step");
		let back: Vec<Uuid> = clear_ended(&txn, me)
			.await
			.expect("test step")
			.into_iter()
			.map(|ticket| ticket.id)
			.collect();
		assert_eq!(back, vec![mine]);
		assert_eq!(load(&txn, mine).await.assignee_id, Some(me));
		let status = SupportStaffStatus::find_by_id(me)
			.one(&txn)
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!((status.away_until, status.away_note), (None, None));
	}

	async fn load(
		db: &impl ConnectionTrait,
		id: Uuid
	) -> entities::support_tickets::Model {
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}
}
