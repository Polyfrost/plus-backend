use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDraftState,
		SupportMessageDelivery,
		SupportTicketStatus
	},
	support_agent_turns,
	support_attachments,
	support_dm_choices,
	support_events,
	support_messages,
	support_tickets
};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement,
	TransactionTrait,
	sea_query::Expr
};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::{
				handoff::{self, Handoff, Outcome, hand_off},
				pacing,
				triage::{Triage, covered_since, triage},
				turns::{lock_ticket, paused}
			},
			alerts,
			events,
			messages,
			settings::AgentMode
		}
	},
	utils::encryption::MessageCipher
};

const BATCH: i64 = 100;
const WAKE_SQL: &str = "support_events.data->>'wake' IS NOT NULL";
pub(in crate::api) const AUDIT_WAKE: &str = "audit";
const AUDIT_EVENT: &str = "audit_wake";
const AUDIT_QUIET: TimeDelta = TimeDelta::hours(2);
const AUDITS_PER_SWEEP: usize = 20;

const AUDIT_DUE_SQL: &str =
	"SELECT t.id, t.category, t.project_ids FROM support_tickets t WHERE t.assignment = \
	 'agent' AND t.status IN ('open', 'pending', 'on_hold') AND t.escalated_at IS NULL \
	 AND t.incident_id IS NULL AND t.greeting_hold_at IS NULL AND t.solve_check IS NULL \
	 AND (t.agent_paused_until IS NULL OR t.agent_paused_until <= now()) AND NOT EXISTS \
	 (SELECT 1 FROM support_agent_turns a WHERE a.ticket_id = t.id AND a.started_at > \
	 $1) AND NOT EXISTS (SELECT 1 FROM support_messages m WHERE m.ticket_id = t.id AND \
	 m.created_at > $1) AND NOT EXISTS (SELECT 1 FROM support_messages m WHERE \
	 m.ticket_id = t.id AND m.deleted_at IS NULL AND (m.draft_state = 'pending' OR \
	 m.delivery = 'held')) AND NOT EXISTS (SELECT 1 FROM support_events e WHERE \
	 e.ticket_id = t.id AND e.kind = 'audit_wake' AND e.created_at > $2) AND ($4::uuid \
	 IS NULL OR t.id = $4) ORDER BY (SELECT MAX(e.created_at) FROM support_events e \
	 WHERE e.ticket_id = t.id AND e.kind = 'audit_wake') ASC NULLS FIRST, t.updated_at \
	 ASC, t.id ASC LIMIT $3";

const OVERDUE_SQL: &str =
	"SELECT t.id, t.updated_at FROM support_tickets t WHERE t.assignment = 'agent' AND \
	 t.status <> 'closed' AND t.greeting_hold_at IS NULL AND (t.agent_paused_until IS \
	 NULL OR t.agent_paused_until <= now()) AND NOT EXISTS (SELECT 1 FROM \
	 support_agent_turns r WHERE r.ticket_id = t.id AND r.ended_at IS NULL AND \
	 r.started_at > $2) AND EXISTS (SELECT 1 FROM support_messages m WHERE m.ticket_id \
	 = t.id AND m.deleted_at IS NULL AND NOT m.awaiting_choice AND ((m.author_kind = \
	 'contact' AND NOT m.internal) OR m.to_agent) AND m.created_at <= $1 AND \
	 m.created_at > COALESCE((SELECT MAX(a.started_at) FROM support_agent_turns a WHERE \
	 a.ticket_id = t.id AND a.ended_at IS NOT NULL AND a.outcome IS DISTINCT FROM \
	 'error'), '-infinity'::timestamptz) AND m.created_at > COALESCE((SELECT \
	 MAX(h.created_at) FROM support_messages h WHERE h.ticket_id = t.id AND \
	 h.author_kind = 'agent' AND h.deleted_at IS NULL AND (h.delivery = 'held' OR \
	 h.draft_state = 'pending')), '-infinity'::timestamptz) AND m.created_at > \
	 COALESCE((SELECT MAX(p.created_at) FROM support_messages p WHERE p.ticket_id = \
	 t.id AND p.author_kind IN ('staff', 'auto') AND NOT p.internal AND p.deleted_at IS \
	 NULL), '-infinity'::timestamptz)) AND ($4::timestamptz IS NULL OR (t.updated_at, \
	 t.id) > ($4, $5)) ORDER BY t.updated_at ASC, t.id ASC LIMIT $3";

#[derive(Debug, FromQueryResult)]
struct OverdueRow {
	id: Uuid,
	updated_at: DateTime<FixedOffset>
}

pub(in crate::api) async fn sweep(
	state: &ApiState,
	booted: DateTime<Utc>
) -> SupportResult<bool> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if !agent.any_on() {
		return Ok(false);
	}
	let now = Utc::now();
	let window = agent
		.quiet_window_secs
		.saturating_add(agent.watchdog_minutes.saturating_mul(60));
	let Some(cutoff) = i64::try_from(window)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.and_then(|span| now.checked_sub_signed(span))
		.filter(|cutoff| *cutoff >= booted)
	else {
		return Ok(false);
	};
	let lock = i64::try_from(agent.turn_lock_secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.unwrap_or(TimeDelta::minutes(5));
	let mut rows = Vec::new();
	let mut after: Option<(DateTime<FixedOffset>, Uuid)> = None;
	loop {
		let page = OverdueRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			OVERDUE_SQL,
			[
				cutoff.fixed_offset().into(),
				(now - lock).fixed_offset().into(),
				BATCH.into(),
				after.map(|(at, _)| at).into(),
				after.map_or(Uuid::nil(), |(_, id)| id).into()
			]
		))
		.all(&state.database)
		.await?;
		let full = i64::try_from(page.len()).is_ok_and(|len| len >= BATCH);
		after = page.last().map(|row| (row.updated_at, row.id));
		rows.extend(page);
		if !full {
			break;
		}
	}
	let mut numbers = Vec::new();
	let mut queued = false;
	for row in rows {
		match timeout_one(state, row.id, cutoff.fixed_offset(), lock).await {
			Ok(Some(outcome)) => {
				if let Outcome::Handed {
					ticket,
					queued: sent,
					..
				} = &outcome
				{
					numbers.push(ticket.number);
					queued |= *sent;
				}
				handoff::after(state, &outcome).await;
			}
			Ok(None) => {}
			Err(error) => {
				tracing::warn!(id = %row.id, %error, "an agent watchdog check failed");
			}
		}
	}
	if !numbers.is_empty() {
		pacing::raise(
			state,
			alerts::AGENT_WATCHDOG,
			json!({ "numbers": numbers, "count": numbers.len() })
		)
		.await?;
	}
	Ok(queued)
}

fn answers(row: &support_messages::Model) -> bool {
	match row.author_kind {
		SupportAuthorKind::Agent =>
			row.delivery == SupportMessageDelivery::Held
				|| row.draft_state == Some(SupportDraftState::Pending)
				|| (!row.internal
					&& row.delivery == SupportMessageDelivery::Sent
					&& matches!(row.draft_state, None | Some(SupportDraftState::Sent))),
		SupportAuthorKind::Staff | SupportAuthorKind::Auto => !row.internal,
		_ => false
	}
}

async fn still_waiting(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	escalated: bool,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let woke = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(Expr::cust(WAKE_SQL))
		.filter(support_events::Column::CreatedAt.gt(cutoff))
		.count(db)
		.await?;
	if woke > 0 {
		return Ok(false);
	}
	if escalated {
		let acknowledged = SupportMessages::find()
			.filter(support_messages::Column::TicketId.eq(ticket_id))
			.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
			.filter(messages::player_visible())
			.filter(
				support_messages::Column::CreatedAt
					.gt(Utc::now().fixed_offset() - TimeDelta::days(1))
			)
			.count(db)
			.await?;
		if acknowledged > 0 {
			return Ok(false);
		}
	}
	let covered = covered_since(db, ticket_id).await?;
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.order_by_desc(support_messages::Column::Id)
		.limit(50)
		.all(db)
		.await?;
	let mut waiting = Vec::new();
	for row in rows {
		if answers(&row) {
			break;
		}
		if row.created_at > cutoff || covered.is_some_and(|at| row.created_at <= at) {
			continue;
		}
		if row.to_agent
			|| (row.author_kind == SupportAuthorKind::Contact && !row.internal)
		{
			waiting.push(row);
		}
	}
	if waiting.is_empty() {
		return Ok(false);
	}
	let ids: Vec<i64> = waiting.iter().map(|row| row.id).collect();
	let mut files: HashMap<i64, usize> = HashMap::new();
	for attachment in SupportAttachments::find()
		.filter(support_attachments::Column::MessageId.is_in(ids))
		.all(db)
		.await?
	{
		*files.entry(attachment.message_id).or_default() += 1;
	}
	let choice_ids: Vec<Uuid> = waiting.iter().filter_map(|row| row.choice_id).collect();
	let decided: HashMap<Uuid, Option<DateTime<FixedOffset>>> = if choice_ids.is_empty() {
		HashMap::new()
	} else {
		SupportDmChoices::find()
			.filter(support_dm_choices::Column::Id.is_in(choice_ids))
			.all(db)
			.await?
			.into_iter()
			.map(|choice| (choice.id, choice.decided_at))
			.collect()
	};
	for row in waiting {
		if row
			.choice_id
			.and_then(|id| decided.get(&id).copied().flatten())
			.is_some_and(|at| at > cutoff)
		{
			continue;
		}
		if row.to_agent {
			return Ok(true);
		}
		let text = cipher.decrypt(&row.content)?;
		if triage(&text, files.get(&row.id).copied().unwrap_or(0)) != Triage::Ack {
			return Ok(true);
		}
	}
	Ok(false)
}

async fn timeout_one(
	state: &ApiState,
	id: Uuid,
	cutoff: DateTime<FixedOffset>,
	lock: TimeDelta
) -> SupportResult<Option<Outcome>> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, id).await?;
	let now = Utc::now().fixed_offset();
	if ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.status == SupportTicketStatus::Closed
		|| ticket.greeting_hold_at.is_some()
		|| paused(&ticket, now)
	{
		return Ok(None);
	}
	let running = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::EndedAt.is_null())
		.filter(support_agent_turns::Column::StartedAt.gt(now - lock))
		.count(&txn)
		.await?;
	if running > 0 {
		return Ok(None);
	}
	if !still_waiting(
		&txn,
		cipher,
		ticket.id,
		ticket.escalated_at.is_some(),
		cutoff
	)
	.await?
	{
		return Ok(None);
	}
	let outcome = hand_off(&txn, cipher, ticket, Handoff {
		reason: "agent_timeout",
		note: None,
		run_id: None,
		turn_id: None,
		extra: json!({ "by": "watchdog" })
	})
	.await?;
	txn.commit().await?;
	Ok(Some(outcome))
}

#[derive(Debug, FromQueryResult)]
struct AuditRow {
	id: Uuid,
	category: Option<String>,
	project_ids: Vec<Uuid>
}

async fn due_audits(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>,
	every: TimeDelta,
	only: Option<Uuid>
) -> Result<Vec<AuditRow>, DbErr> {
	AuditRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		AUDIT_DUE_SQL,
		[
			(now - AUDIT_QUIET).fixed_offset().into(),
			(now - every).fixed_offset().into(),
			BATCH.into(),
			only.into()
		]
	))
	.all(db)
	.await
}

async fn audit_wakes_last_hour(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>
) -> Result<u64, DbErr> {
	SupportEvents::find()
		.filter(support_events::Column::Kind.eq(AUDIT_EVENT))
		.filter(
			support_events::Column::CreatedAt
				.gt((now - TimeDelta::hours(1)).fixed_offset())
		)
		.count(db)
		.await
}

/// Wakes the agent with reason `audit` on quiet tickets it owns, so it re-reads
/// each one about once per `audit_wake_hours` and catches dropped work.
pub(in crate::api) async fn wake_audits(state: &ApiState) -> SupportResult<bool> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if agent.audit_wake_hours == 0 || !agent.any_on() {
		return Ok(false);
	}
	let now = Utc::now();
	let half_cap = u64::from(agent.caps.turns_per_hour.div_ceil(2));
	if pacing::step() >= 2 || pacing::exhausted() {
		return Ok(false);
	}
	// Audit wakes can sit queued before their turns start, so this hour's wakes
	// count against the half cap too. Audits that already started count twice,
	// which only makes this stricter.
	let used = pacing::turns_last_hour(&state.database, now).await?
		+ audit_wakes_last_hour(&state.database, now).await?;
	let room = half_cap.saturating_sub(used);
	if room == 0 {
		return Ok(false);
	}
	let every = TimeDelta::hours(i64::from(agent.audit_wake_hours));
	// ponytail: tickets in an `off` scope are skipped after the LIMIT, so more
	// than BATCH of them at the front of the order would starve the rest.
	let rows = due_audits(&state.database, now, every, None).await?;
	let due = rows
		.into_iter()
		.filter(|row| {
			agent.effective_mode(row.category.as_deref(), &row.project_ids)
				!= AgentMode::Off
		})
		.take(AUDITS_PER_SWEEP.min(usize::try_from(room).unwrap_or(usize::MAX)));
	for row in due {
		match audit_one(state, row.id, every).await {
			Ok(Some(ticket)) => state
				.support_runtime
				.agent_events()
				.wake(&ticket, AUDIT_WAKE),
			Ok(None) => {}
			Err(error) => {
				tracing::warn!(id = %row.id, %error, "an agent audit wake failed");
			}
		}
	}
	Ok(false)
}

async fn audit_one(
	state: &ApiState,
	id: Uuid,
	every: TimeDelta
) -> SupportResult<Option<support_tickets::Model>> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, id).await?;
	// A turn, message or draft may have landed since the sweep's select.
	if due_audits(&txn, Utc::now(), every, Some(id))
		.await?
		.is_empty()
	{
		return Ok(None);
	}
	events::write(
		&txn,
		ticket.id,
		None,
		AUDIT_EVENT,
		json!({ "wake": AUDIT_WAKE })
	)
	.await?;
	txn.commit().await?;
	Ok(Some(ticket))
}
