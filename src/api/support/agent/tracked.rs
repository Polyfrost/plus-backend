use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::SupportMessages,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportIssueState,
		SupportResolution,
		SupportTicketStatus
	},
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum,
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	Set,
	Statement,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				turns::{gathering_only, hold_turn},
				update::{check_issue_resolution, release_target}
			},
			events,
			guardrails::{self, Problem},
			messages,
			redaction,
			settings::SupportAgentSettings,
			snooze::{self, SnoozeRelease},
			staff::tickets::{
				check_staff_resolution,
				detail_for,
				has_filed_issue,
				validate_resolution
			},
			tickets
		}
	},
	utils::encryption::MessageCipher
};

const MAX_KEY_CHARS: usize = 80;
const MAX_TITLE_CHARS: usize = 200;
const MAX_PER_TICKET: usize = 20;
const EVENT_KIND: &str = "tracked_issue";
pub(in crate::api) const WAKE_OPEN: &str = "tracked_open";
const WAIT_REASON: &str = "tracked_waiting";
const WAIT_OVER: &str = "tracked_wait_over";
const SELECT: &str =
	"SELECT t.id, t.key, t.title, t.state, t.resolution::text AS resolution, \
	 t.resolution_detail, t.issue_id, t.snooze_release, t.created_at, t.updated_at, \
	 t.done_at, i.repo, i.number, i.url, i.state::text AS issue_state FROM \
	 support_tracked_issues t LEFT JOIN support_ticket_issues l ON l.ticket_id = \
	 t.ticket_id AND l.issue_id = t.issue_id LEFT JOIN support_issues i ON i.id = \
	 l.issue_id AND i.gone_at IS NULL WHERE t.ticket_id = $1 ORDER BY t.id";
const UPSERT: &str =
	"INSERT INTO support_tracked_issues (ticket_id, key, title, state, resolution, \
	 resolution_detail, issue_id, snooze_release, done_at) VALUES ($1, $2, $3, $4, \
	 CAST($5 AS support_resolution), $6, $7, $8, $9) ON CONFLICT (ticket_id, key) DO \
	 UPDATE SET title = COALESCE(EXCLUDED.title, support_tracked_issues.title), state = \
	 EXCLUDED.state, resolution = EXCLUDED.resolution, resolution_detail = \
	 EXCLUDED.resolution_detail, issue_id = EXCLUDED.issue_id, snooze_release = \
	 EXCLUDED.snooze_release, done_at = EXCLUDED.done_at, updated_at = now()";
const ATTACH: &str = "INSERT INTO support_tracked_issues (ticket_id, key, issue_id) \
                      SELECT $1, $2, $3 WHERE EXISTS (SELECT 1 FROM \
                      support_tracked_issues WHERE ticket_id = $1 AND key = $2) OR \
                      (SELECT count(*) FROM support_tracked_issues WHERE ticket_id = \
                      $1) < $4 ON CONFLICT (ticket_id, key) DO UPDATE SET issue_id = \
                      EXCLUDED.issue_id, updated_at = now()";
const UNFINISHED: &str = "SELECT key, state, snooze_release IS NOT NULL AS release FROM \
                          support_tracked_issues WHERE ticket_id = $1 AND state <> \
                          'done' ORDER BY id";
const LINKED: &str = "SELECT i.id FROM support_ticket_issues l JOIN support_issues i ON \
                      i.id = l.issue_id WHERE l.ticket_id = $1 AND lower(i.repo) = \
                      lower($2) AND i.number = $3";
const FINISH_ALL: &str = "UPDATE support_tracked_issues SET state = 'done', resolution \
                          = CAST($2 AS support_resolution), resolution_detail = $3, \
                          snooze_release = NULL, done_at = now(), updated_at = now() \
                          WHERE ticket_id = $1 AND state <> 'done' RETURNING key";
const FINISH_WAITING_PLAYER: &str =
	"UPDATE support_tracked_issues SET state = 'done', resolution = CAST($2 AS \
	 support_resolution), resolution_detail = $3, done_at = now(), updated_at = now() \
	 WHERE ticket_id = $1 AND state = 'waiting_player' RETURNING key";
const REPLY_WAITING: &str =
	"SELECT ticket_id AS id FROM support_messages WHERE ticket_id = $1 AND author_kind \
	 = 'agent' AND deleted_at IS NULL AND (delivery = 'held' OR (draft_state = \
	 'pending' AND delivery <> 'dropped')) LIMIT 1";
// An agent ending a release wait reopens the ticket for its own turn, so that
// one doesn't ask for a new reply.
const OUTDATED: &str =
	"SELECT m.ticket_id AS id FROM support_messages m WHERE m.id = $1 AND (EXISTS \
	 (SELECT 1 FROM support_events e WHERE e.ticket_id = m.ticket_id AND e.created_at > \
	 m.created_at AND (e.data->>'wake' IS NOT NULL OR (e.kind = 'status' AND \
	 e.data->>'to' = 'open' AND e.data->>'reason' IS DISTINCT FROM \
	 'tracked_wait_over'))) OR EXISTS (SELECT 1 FROM support_agent_turns a WHERE \
	 a.ticket_id = m.ticket_id AND a.started_at > m.created_at))";
const DRAFT_ISSUE: &str =
	"SELECT l.ticket_id AS id FROM support_ticket_issues l JOIN support_issues i ON \
	 i.id = l.issue_id WHERE l.ticket_id = $1 AND i.state = 'draft' LIMIT 1";
const RELEASE_WAITS: &str =
	"SELECT t.id, t.ticket_id, t.snooze_release FROM support_tracked_issues t JOIN \
	 support_tickets k ON k.id = t.ticket_id WHERE t.state = 'waiting_release' AND \
	 t.snooze_release->>'project_id' = $1 AND k.status NOT IN ('resolved', 'closed') \
	 AND ($2::uuid IS NULL OR EXISTS (SELECT 1 FROM support_ticket_issues l WHERE \
	 l.ticket_id = t.ticket_id AND l.issue_id = t.issue_id AND l.issue_id = $2))";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum TrackedState {
	Open,
	WaitingPlayer,
	WaitingRelease,
	Done
}

impl TrackedState {
	fn as_str(self) -> &'static str {
		match self {
			Self::Open => "open",
			Self::WaitingPlayer => "waiting_player",
			Self::WaitingRelease => "waiting_release",
			Self::Done => "done"
		}
	}

	fn parse(text: &str) -> Self {
		match text {
			"waiting_player" => Self::WaitingPlayer,
			"waiting_release" => Self::WaitingRelease,
			"done" => Self::Done,
			_ => Self::Open
		}
	}
}

#[derive(Debug, FromQueryResult)]
struct Row {
	id: i64,
	key: String,
	title: Option<String>,
	state: String,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue_id: Option<Uuid>,
	snooze_release: Option<Value>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	done_at: Option<DateTime<FixedOffset>>,
	repo: Option<String>,
	number: Option<i32>,
	url: Option<String>,
	issue_state: Option<String>
}

impl Row {
	fn state(&self) -> TrackedState { TrackedState::parse(&self.state) }

	fn release(&self) -> Option<SnoozeRelease> {
		self.snooze_release
			.clone()
			.and_then(|value| from_value(value).ok())
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedLink {
	issue_id: Uuid,
	repo: String,
	number: Option<i32>,
	url: Option<String>,
	state: Option<SupportIssueState>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedIssue {
	key: String,
	title: Option<String>,
	state: TrackedState,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue: Option<TrackedLink>,
	snooze_release: Option<SnoozeRelease>,
	created_at: DateTime<FixedOffset>,
	updated_at: DateTime<FixedOffset>,
	done_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::api) struct IssueRef {
	repo: String,
	number: i32
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(in crate::api) struct TrackedFields {
	title: Option<String>,
	state: Option<TrackedState>,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	snooze_release: Option<SnoozeRelease>,
	issue_ref: Option<IssueRef>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TrackedChange {
	key: String,
	#[serde(flatten)]
	fields: TrackedFields
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TrackedUpsert {
	ticket_id: Uuid,
	turn_id: Uuid,
	issues: Vec<TrackedChange>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct TrackedList {
	pub(in crate::api) tracked_issues: Vec<TrackedIssue>
}

#[derive(Debug, Clone, Copy)]
pub(in crate::api) enum Actor {
	Agent(Uuid),
	Staff(i32)
}

impl Actor {
	fn user(self) -> Option<i32> {
		match self {
			Self::Agent(_) => None,
			Self::Staff(id) => Some(id)
		}
	}

	fn stamp(self, mut data: Value) -> Value {
		match self {
			Self::Agent(run_id) => {
				data["by"] = json!("agent");
				data["run_id"] = json!(run_id);
			}
			Self::Staff(_) => data["by"] = json!("staff")
		}
		data
	}
}

pub(in crate::api) struct Cleaned<'a> {
	key: String,
	title: Option<String>,
	detail: Option<String>,
	fields: &'a TrackedFields
}

#[derive(Debug, FromQueryResult)]
struct Unfinished {
	key: String,
	state: String,
	release: bool
}

pub(in crate::api) struct Open {
	pub(in crate::api) open: Vec<String>,
	pub(in crate::api) not_done: Vec<String>,
	pub(in crate::api) release_wait: bool,
	pub(in crate::api) release_only: bool,
	pub(in crate::api) reply_waits: bool
}

impl Open {
	/// The agent still owes the player work: an issue is `open`, every unfinished
	/// one waits on a release, or an agent reply is still held or drafted. Such a
	/// ticket never moves to `pending`.
	pub(in crate::api) fn owes_work(&self) -> bool {
		!self.open.is_empty() || self.release_only || self.reply_waits
	}
}

#[derive(Debug, FromQueryResult)]
struct IdRow {
	id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct WaitRow {
	id: i64,
	ticket_id: Uuid,
	snooze_release: Value
}

pub(in crate::api) fn clean_key(raw: &str) -> SupportResult<String> {
	let key = raw
		.split_whitespace()
		.collect::<Vec<_>>()
		.join("-")
		.to_lowercase();
	if key.is_empty() {
		return Err(SupportError::invalid("key can't be empty"));
	}
	// Some secrets only match in their original case.
	if redaction::redact(raw) != raw {
		return Err(SupportError::invalid(
			"key can't hold personal data such as an IP address or a token"
		));
	}
	if key.chars().count() > MAX_KEY_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"key can be at most 80 characters"
		));
	}
	if !key
		.chars()
		.all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
	{
		return Err(SupportError::invalid(
			"key is a short slug of letters, digits, '-', '_' and '.'"
		));
	}
	Ok(key)
}

fn clean_text(raw: Option<&str>, name: &str) -> SupportResult<Option<String>> {
	let Some(raw) = raw else {
		return Ok(None);
	};
	let text = redaction::redact(raw.trim()).trim().to_owned();
	if text.chars().count() > MAX_TITLE_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("{name} can be at most 200 characters")
		));
	}
	Ok(Some(text).filter(|text| !text.is_empty()))
}

pub(in crate::api) fn clean<'a>(
	key: &str,
	fields: &'a TrackedFields,
	agent: Option<&SupportAgentSettings>
) -> SupportResult<Cleaned<'a>> {
	let key = clean_key(key)?;
	let title = clean_text(fields.title.as_deref(), "title")?;
	let detail = clean_text(fields.resolution_detail.as_deref(), "resolution_detail")?;
	if let Some(agent) = agent {
		if let Some(resolution) = fields.resolution {
			check_issue_resolution(resolution)?;
		}
		for text in title.iter().chain(&detail) {
			match guardrails::check_agent_text(text, agent) {
				Ok(()) | Err(Problem::Money) => {}
				Err(problem) =>
					return Err(SupportError::unprocessable(
						problem.code(),
						"Tracked issues can't hold mentions, invites or requests for \
						 secrets"
					)),
			}
		}
	}
	Ok(Cleaned {
		key,
		title,
		detail,
		fields
	})
}

async fn rows(db: &impl ConnectionTrait, ticket_id: Uuid) -> Result<Vec<Row>, DbErr> {
	Row::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SELECT,
		[ticket_id.into()]
	))
	.all(db)
	.await
}

fn view(cipher: &MessageCipher, row: Row) -> SupportResult<TrackedIssue> {
	let issue = match (row.issue_id, row.repo) {
		(Some(issue_id), Some(repo)) => Some(TrackedLink {
			issue_id,
			repo,
			number: row.number,
			url: row.url,
			state: row.issue_state.as_deref().and_then(|state| {
				SupportIssueState::try_from_value(&state.to_owned()).ok()
			})
		}),
		_ => None
	};
	Ok(TrackedIssue {
		title: row
			.title
			.as_deref()
			.map(|title| cipher.decrypt(title))
			.transpose()?,
		key: row.key,
		state: TrackedState::parse(&row.state),
		resolution: row.resolution,
		resolution_detail: row.resolution_detail,
		issue,
		snooze_release: row.snooze_release.and_then(|value| from_value(value).ok()),
		created_at: row.created_at,
		updated_at: row.updated_at,
		done_at: row.done_at
	})
}

pub(in crate::api) async fn of_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<Vec<TrackedIssue>> {
	rows(db, ticket_id)
		.await?
		.into_iter()
		.map(|row| view(cipher, row))
		.collect()
}

/// One line per tracked issue for the audit prompt.
pub(super) async fn summary(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid
) -> SupportResult<String> {
	Ok(of_ticket(db, cipher, ticket_id)
		.await?
		.iter()
		.map(|issue| {
			format!(
				"- {}: {} {}\n",
				issue.key,
				issue.state.as_str(),
				issue.title.as_deref().unwrap_or_default()
			)
		})
		.collect())
}

pub(in crate::api) async fn unfinished(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Open, DbErr> {
	let found = Unfinished::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		UNFINISHED,
		[ticket_id.into()]
	))
	.all(db)
	.await?;
	Ok(Open {
		open: found
			.iter()
			.filter(|row| TrackedState::parse(&row.state) == TrackedState::Open)
			.map(|row| row.key.clone())
			.collect(),
		release_wait: found.iter().any(|row| row.release),
		release_only: !found.is_empty() && found.iter().all(|row| row.release),
		reply_waits: exists(db, REPLY_WAITING, ticket_id).await?,
		not_done: found.into_iter().map(|row| row.key).collect()
	})
}

fn must_be_done(key: &str) -> SupportError {
	SupportError::conflict(
		"resolved",
		format!("The ticket is resolved, so tracked issue {key} must be done")
	)
}

/// Where an agent-owned ticket rests once no issue is `open`: `on_hold` when
/// every unfinished issue waits on a release, `pending` when it waits on the
/// player. A `pending` ticket goes `on_hold` at once; an `open` one moves only
/// after the last public message came from our side, so a player reply is
/// never skipped over. Before it goes `pending` that message must also be newer
/// than the last reopen, wake and turn start, with no agent reply still held or
/// drafted: the no-reply clocks would otherwise count from a reply that doesn't
/// cover the new work.
async fn rest_status(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	left: &Open,
	agent_owned: bool
) -> Result<Option<SupportTicketStatus>, DbErr> {
	if !agent_owned
		|| (left.not_done.is_empty() && !has_issues(db, ticket.id).await?)
	{
		return Ok(None);
	}
	let to = if left.release_only {
		SupportTicketStatus::OnHold
	} else {
		SupportTicketStatus::Pending
	};
	match ticket.status {
		SupportTicketStatus::Pending if left.release_only => Ok(Some(to)),
		SupportTicketStatus::Open
			if ticket.info_gathering_since.is_none()
				&& ticket.incident_id.is_none()
				&& answered(db, ticket.id, !left.release_only).await? =>
			Ok(Some(to)),
		_ => Ok(None)
	}
}

async fn exists(
	db: &impl ConnectionTrait,
	sql: &str,
	id: impl Into<sea_orm::Value>
) -> Result<bool, DbErr> {
	Ok(IdRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		[id.into()]
	))
	.one(db)
	.await?
	.is_some())
}

async fn has_issues(db: &impl ConnectionTrait, ticket_id: Uuid) -> Result<bool, DbErr> {
	exists(
		db,
		"SELECT ticket_id AS id FROM support_tracked_issues WHERE ticket_id = $1 LIMIT 1",
		ticket_id
	)
	.await
}

async fn answered(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	current: bool
) -> Result<bool, DbErr> {
	let last = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(messages::player_visible())
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::AuthorKind.is_in([
			SupportAuthorKind::Contact,
			SupportAuthorKind::Agent,
			SupportAuthorKind::Staff
		]))
		// A sent draft keeps its id, so only the time it went out orders it.
		.order_by_desc(support_messages::Column::CreatedAt)
		.order_by_desc(support_messages::Column::Id)
		.one(db)
		.await?;
	let Some(last) =
		last.filter(|message| message.author_kind != SupportAuthorKind::Contact)
	else {
		return Ok(false);
	};
	Ok(!current
		|| !exists(db, REPLY_WAITING, ticket_id).await?
			&& !exists(db, OUTDATED, last.id).await?)
}

async fn settle(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	to: SupportTicketStatus,
	reason: &'static str
) -> Result<support_tickets::Model, DbErr> {
	let from = ticket.status;
	let now = Utc::now().fixed_offset();
	let pending_since = tickets::pending_clock(&ticket, to, now);
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(to);
	active.pending_since = Set(pending_since);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket.id,
		actor,
		"status",
		json!({ "from": from, "to": to, "reason": reason })
	)
	.await?;
	Ok(ticket)
}

#[derive(Debug)]
pub(in crate::api) struct Reconciled {
	pub(in crate::api) ticket: support_tickets::Model,
	/// The ticket's status changed, so the player has to be told.
	pub(in crate::api) moved: bool,
	pub(in crate::api) wake: Option<&'static str>
}

impl Reconciled {
	pub(in crate::api) fn reopened(&self) -> bool {
		self.moved && self.ticket.status == SupportTicketStatus::Open
	}
}

/// Brings the ticket's status in line with its tracked issues after one of them
/// changed. Run it under the ticket lock before commit, then pass the result to
/// `snooze::wake_after`.
///
/// A resolved or closed ticket refuses unfinished issues, since resolving
/// finishes them all. An `open` issue wakes an agent-owned ticket with `wake`
/// whatever its status, and reopens a `pending` or `on_hold` ticket, ending
/// any ticket-level snooze; a ticket in an incident stays on hold, and one in a
/// Solved check stays `pending`. The wake is
/// stored as an event so the work queue sees it after a reconnect. Pass `None`
/// while the agent is mid-turn on the ticket, so its own change doesn't wake it
/// again.
pub(in crate::api) async fn reconcile(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	wake: Option<&'static str>
) -> SupportResult<Reconciled> {
	let left = unfinished(db, ticket.id).await?;
	if matches!(
		ticket.status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	) && let Some(key) = left.not_done.first()
	{
		return Err(must_be_done(key));
	}
	let agent_owned = ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.solve_check.is_none();
	if left.open.is_empty() {
		let rests = rest_status(db, &ticket, &left, agent_owned).await?;
		let ticket = match rests {
			Some(to) => settle(db, ticket, actor, to, WAIT_REASON).await?,
			None => ticket
		};
		return Ok(Reconciled {
			ticket,
			moved: rests.is_some(),
			wake: None
		});
	}
	let wake = wake.filter(|_| ticket.assignment == Some(SupportAssignment::Agent));
	let reopen = match ticket.status {
		SupportTicketStatus::OnHold => ticket.incident_id.is_none(),
		SupportTicketStatus::Pending => ticket.solve_check.is_none(),
		_ => false
	};
	let ticket = if reopen {
		let previous = ticket.status;
		let snoozed = ticket.snoozed_until.is_some() || ticket.snooze_release.is_some();
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.status = Set(SupportTicketStatus::Open);
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
		active.snoozed_until = Set(None);
		active.snooze_release = Set(None);
		active.updated_at = Set(Utc::now().fixed_offset());
		let ticket = active.update(db).await?;
		if snoozed {
			events::write(
				db,
				ticket.id,
				actor,
				snooze::EVENT_KIND,
				json!({ "action": "ended", "reason": WAKE_OPEN })
			)
			.await?;
		}
		events::write(
			db,
			ticket.id,
			actor,
			"status",
			json!({
				"from": previous,
				"to": SupportTicketStatus::Open,
				"reason": WAKE_OPEN,
				"keys": left.open,
			})
		)
		.await?;
		ticket
	} else {
		ticket
	};
	if let Some(wake) = wake {
		woke(db, ticket.id, actor, &left.open, wake).await?;
	}
	Ok(Reconciled {
		ticket,
		moved: reopen,
		wake
	})
}

/// [`reconcile`] after an edit. `before` is what was unfinished ahead of it. A
/// ticket on hold reopens when its releases held it and no longer do, or when its
/// last release wait ended, since nothing is left to wake it.
async fn reconcile_edit(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	before: &Open,
	actor: Option<i32>,
	wake: Option<&'static str>
) -> SupportResult<Reconciled> {
	let left = unfinished(db, ticket.id).await?;
	let freed = before.release_wait
		&& (before.release_only || !left.release_wait)
		&& ticket.status == SupportTicketStatus::OnHold
		&& ticket.incident_id.is_none()
		&& left.open.is_empty()
		&& !snooze::still_waiting(db, &ticket).await?
		&& !exists(db, DRAFT_ISSUE, ticket.id).await?;
	if !freed {
		return reconcile(db, ticket, actor, wake).await;
	}
	let ticket =
		settle(db, ticket, actor, SupportTicketStatus::Open, WAIT_OVER).await?;
	let wake = wake.filter(|_| ticket.assignment == Some(SupportAssignment::Agent));
	if let Some(wake) = wake {
		woke(db, ticket.id, actor, &[], wake).await?;
	}
	let done = reconcile(db, ticket, actor, None).await?;
	Ok(Reconciled {
		moved: true,
		wake,
		..done
	})
}

#[derive(Debug, FromQueryResult)]
struct KeyRow {
	key: String
}

/// Marks every unfinished tracked issue done with the ticket's resolution. Runs
/// whenever a ticket is resolved or closed, so neither holds open work.
pub(in crate::api) async fn finish_all(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	resolution: SupportResolution,
	detail: Option<String>,
	actor: Option<i32>,
	reason: &str
) -> Result<(), DbErr> {
	finish(db, FINISH_ALL, ticket_id, resolution, detail, actor, reason).await
}

async fn finish(
	db: &impl ConnectionTrait,
	sql: &str,
	ticket_id: Uuid,
	resolution: SupportResolution,
	detail: Option<String>,
	actor: Option<i32>,
	reason: &str
) -> Result<(), DbErr> {
	let keys: Vec<String> = KeyRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		[
			ticket_id.into(),
			resolution.to_value().into(),
			detail.into()
		]
	))
	.all(db)
	.await?
	.into_iter()
	.map(|row| row.key)
	.collect();
	if keys.is_empty() {
		return Ok(());
	}
	events::write(
		db,
		ticket_id,
		actor,
		EVENT_KIND,
		json!({
			"action": "finished",
			"keys": keys,
			"resolution": resolution,
			"reason": reason,
		})
	)
	.await?;
	Ok(())
}

/// Attaches `issue_id` to the tracked issue `key`, creating it `open` when new,
/// then reconciles the ticket. The agent is mid-turn, so nothing wakes.
pub(in crate::api) async fn attach(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	key: &str,
	issue_id: Uuid
) -> SupportResult<Reconciled> {
	let attached = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			ATTACH,
			[
				ticket.id.into(),
				key.into(),
				issue_id.into(),
				(MAX_PER_TICKET as i64).into()
			]
		))
		.await?
		.rows_affected();
	if attached == 0 {
		return Err(too_many());
	}
	reconcile(db, ticket, None, None).await
}

/// Keeps a ticket from resolving by itself while a tracked issue is still owed,
/// and moves it to where it now rests. Gives the ticket back when nothing is.
///
/// `silence` is how the player's own issues end when the player went quiet: that
/// settles every `waiting_player` issue, so only `open` and `waiting_release`
/// ones are owed. With `None`, any unfinished issue is. An agent reply that
/// hasn't gone out is owed too: silence means nothing before the player got it,
/// and the issues it answers can already be `done`.
pub(in crate::api::support) async fn keep_owed(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	silence: Option<(SupportResolution, Option<String>)>,
	reason: &str
) -> Result<Result<Reconciled, support_tickets::Model>, DbErr> {
	let mut left = unfinished(db, ticket.id).await?;
	let reply_waits = ticket.assignment == Some(SupportAssignment::Agent)
		&& left.reply_waits;
	let owed = if silence.is_some() {
		!left.open.is_empty() || left.release_wait
	} else {
		!left.not_done.is_empty()
	};
	if !owed && !reply_waits {
		return Ok(Err(ticket));
	}
	if let Some((resolution, detail)) = silence.filter(|_| !reply_waits) {
		finish(
			db,
			FINISH_WAITING_PLAYER,
			ticket.id,
			resolution,
			detail,
			actor,
			reason
		)
		.await?;
		left = unfinished(db, ticket.id).await?;
	}
	let snoozed = ticket.snoozed_until.is_some() || ticket.snooze_release.is_some();
	let to = match ticket.status {
		SupportTicketStatus::Open => SupportTicketStatus::Open,
		_ if snoozed || ticket.incident_id.is_some() => SupportTicketStatus::OnHold,
		_ if !left.open.is_empty() || left.not_done.is_empty() =>
			SupportTicketStatus::Open,
		_ if left.release_only => SupportTicketStatus::OnHold,
		_ if reply_waits => SupportTicketStatus::Open,
		_ => SupportTicketStatus::Pending
	};
	let wake = (!snoozed
		&& !left.open.is_empty()
		&& ticket.assignment == Some(SupportAssignment::Agent))
	.then_some(WAKE_OPEN);
	let moved = to != ticket.status;
	let ticket = if moved {
		let reason = if to == SupportTicketStatus::Open {
			WAKE_OPEN
		} else {
			WAIT_REASON
		};
		settle(db, ticket, actor, to, reason).await?
	} else {
		ticket
	};
	if let Some(wake) = wake {
		woke(db, ticket.id, actor, &left.open, wake).await?;
	}
	Ok(Ok(Reconciled {
		ticket,
		moved,
		wake
	}))
}

async fn woke(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	actor: Option<i32>,
	keys: &[String],
	wake: &str
) -> Result<(), DbErr> {
	events::write(
		db,
		ticket_id,
		actor,
		EVENT_KIND,
		json!({ "action": "woke", "keys": keys, "wake": wake })
	)
	.await?;
	Ok(())
}

/// [`reconcile`] for a turn that just ended. A ticket on hold stays there: its
/// hold can be a draft issue, a staff snooze or an incident. One a person took
/// over is left to them.
pub(super) async fn after_turn(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> SupportResult<Option<Reconciled>> {
	match ticket.status {
		SupportTicketStatus::Open | SupportTicketStatus::Pending
			if ticket.assignment == Some(SupportAssignment::Agent) =>
			reconcile(db, ticket, None, None).await.map(Some),
		_ => Ok(None)
	}
}

/// [`after_turn`] for a held or drafted reply that just went out, since its turn
/// can be over. Tells whether the ticket moved.
pub(super) async fn after_delivery(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> SupportResult<(support_tickets::Model, bool)> {
	Ok(match after_turn(db, ticket.clone()).await? {
		Some(settled) => (settled.ticket, settled.moved),
		None => (ticket, false)
	})
}

/// Takes `issue_id` off the ticket's tracked issues when the two are unlinked. Run
/// it under the ticket lock.
pub(in crate::api) async fn clear_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue_id: Uuid
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_tracked_issues SET issue_id = NULL, updated_at = now() WHERE \
		 ticket_id = $1 AND issue_id = $2",
		[ticket_id.into(), issue_id.into()]
	))
	.await?;
	Ok(())
}

fn too_many() -> SupportError {
	SupportError::unprocessable("too_many", "A ticket tracks at most 20 issues")
}

pub(in crate::api) async fn release_waits(
	db: &impl ConnectionTrait,
	project_id: Uuid,
	issue_id: Option<Uuid>
) -> Result<Vec<(i64, Uuid, SnoozeRelease)>, DbErr> {
	Ok(WaitRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		RELEASE_WAITS,
		[project_id.to_string().into(), issue_id.into()]
	))
	.all(db)
	.await?
	.into_iter()
	.filter_map(|row| {
		from_value(row.snooze_release)
			.ok()
			.map(|release| (row.id, row.ticket_id, release))
	})
	.collect())
}

#[derive(Debug, FromQueryResult)]
struct Locked {
	key: String,
	snooze_release: Option<Value>
}

/// `issue_id` limits it to a wait that is still for that linked issue.
pub(in crate::api) async fn reopen_on_release(
	db: &impl ConnectionTrait,
	id: i64,
	ticket_id: Uuid,
	expected: &SnoozeRelease,
	issue_id: Option<Uuid>
) -> Result<Option<(String, SnoozeRelease)>, DbErr> {
	let Some(locked) = Locked::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"SELECT t.key, t.snooze_release FROM support_tracked_issues t WHERE t.id = $1 \
		 AND t.ticket_id = $2 AND t.state = 'waiting_release' AND ($3::uuid IS NULL OR \
		 EXISTS (SELECT 1 FROM support_ticket_issues l WHERE l.ticket_id = t.ticket_id \
		 AND l.issue_id = t.issue_id AND l.issue_id = $3)) FOR UPDATE OF t",
		[id.into(), ticket_id.into(), issue_id.into()]
	))
	.one(db)
	.await?
	else {
		return Ok(None);
	};
	let current: Option<SnoozeRelease> = locked
		.snooze_release
		.and_then(|value| from_value(value).ok());
	let Some(release) = current.filter(|current| current == expected) else {
		return Ok(None);
	};
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		"UPDATE support_tracked_issues SET state = 'open', snooze_release = NULL, \
		 updated_at = now() WHERE id = $1",
		[id.into()]
	))
	.await?;
	Ok(Some((locked.key, release)))
}

async fn linked_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue: &IssueRef
) -> SupportResult<Uuid> {
	IdRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LINKED,
		[
			ticket_id.into(),
			issue.repo.trim().into(),
			issue.number.into()
		]
	))
	.one(db)
	.await?
	.map(|row| row.id)
	.ok_or_else(|| {
		SupportError::unprocessable(
			"not_linked",
			format!(
				"{}#{} isn't linked to this ticket. Link it to the ticket first",
				issue.repo, issue.number
			)
		)
	})
}

struct Merged {
	key: String,
	title: Option<String>,
	state: TrackedState,
	resolution: Option<SupportResolution>,
	resolution_detail: Option<String>,
	issue_id: Option<Uuid>,
	snooze_release: Option<SnoozeRelease>,
	done_at: Option<DateTime<FixedOffset>>
}

fn merge(existing: Option<&Row>, change: Cleaned<'_>) -> SupportResult<Merged> {
	let Cleaned {
		key,
		title,
		detail,
		fields
	} = change;
	let before = existing.map_or(TrackedState::Open, Row::state);
	let state = fields.state.unwrap_or(
		if fields.snooze_release.is_some() {
			TrackedState::WaitingRelease
		} else {
			before
		}
	);
	if (fields.resolution.is_some() || detail.is_some()) && state != TrackedState::Done {
		return Err(SupportError::invalid(format!(
			"{key}: a resolution needs state done"
		)));
	}
	if fields.snooze_release.is_some() && state != TrackedState::WaitingRelease {
		return Err(SupportError::invalid(format!(
			"{key}: snooze_release needs state waiting_release"
		)));
	}
	let (resolution, resolution_detail) = match state {
		TrackedState::Done => {
			let resolution = fields
				.resolution
				.or(existing.and_then(|row| row.resolution))
				.ok_or_else(|| {
					SupportError::invalid(format!("{key}: done needs a resolution"))
				})?;
			let detail = detail.or_else(|| {
				existing
					.filter(|row| row.resolution == Some(resolution))
					.and_then(|row| row.resolution_detail.clone())
			});
			validate_resolution(resolution, detail.as_deref())?;
			(Some(resolution), detail_for(resolution, detail))
		}
		_ => (None, None)
	};
	let snooze_release = match state {
		TrackedState::WaitingRelease => fields
			.snooze_release
			.clone()
			.or_else(|| existing.and_then(Row::release)),
		_ => None
	};
	if state == TrackedState::WaitingRelease && snooze_release.is_none() {
		return Err(SupportError::invalid(format!(
			"{key}: waiting_release needs a snooze_release"
		)));
	}
	let done_at = match state {
		TrackedState::Done => existing
			.and_then(|row| row.done_at)
			.filter(|_| before == TrackedState::Done)
			.or_else(|| Some(Utc::now().fixed_offset())),
		_ => None
	};
	Ok(Merged {
		issue_id: existing.and_then(|row| row.issue_id),
		title,
		key,
		state,
		resolution,
		resolution_detail,
		snooze_release,
		done_at
	})
}

async fn store(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	merged: &Merged
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		UPSERT,
		[
			ticket_id.into(),
			merged.key.clone().into(),
			merged
				.title
				.as_deref()
				.map(|title| cipher.encrypt(title))
				.into(),
			merged.state.as_str().into(),
			merged
				.resolution
				.map(|resolution| resolution.to_value())
				.into(),
			merged.resolution_detail.clone().into(),
			merged.issue_id.into(),
			merged
				.snooze_release
				.as_ref()
				.map(SnoozeRelease::stored)
				.into(),
			merged.done_at.into()
		]
	))
	.await?;
	Ok(())
}

pub(in crate::api) struct Written {
	pub(in crate::api) tracked_issues: Vec<TrackedIssue>,
	pub(in crate::api) reconciled: Reconciled
}

/// Applies `changes` to the locked `ticket`, then reconciles its status.
pub(in crate::api) async fn write(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	changes: Vec<Cleaned<'_>>,
	actor: Actor
) -> SupportResult<Written> {
	let ticket_id = ticket.id;
	let mut keys = HashSet::new();
	for change in &changes {
		if !keys.insert(change.key.clone()) {
			return Err(SupportError::invalid(format!(
				"{} is listed twice",
				change.key
			)));
		}
	}
	let existing: HashMap<String, Row> = rows(db, ticket_id)
		.await?
		.into_iter()
		.map(|row| (row.key.clone(), row))
		.collect();
	let unfinished_before = unfinished(db, ticket_id).await?;
	let added = keys
		.iter()
		.filter(|key| !existing.contains_key(*key))
		.count();
	// A merge can leave more than the cap; edits to those issues still go through.
	if added > 0 && existing.len() + added > MAX_PER_TICKET {
		return Err(too_many());
	}
	for change in changes {
		let before = existing.get(&change.key);
		let issue_ref = change.fields.issue_ref.as_ref();
		let mut merged = merge(before, change)?;
		if let Some(resolution) = merged.resolution {
			if let Actor::Staff(_) = actor {
				check_staff_resolution(
					resolution,
					before.and_then(|row| row.resolution)
				)?;
			}
			if resolution == SupportResolution::BugFiled
				&& !has_filed_issue(db, ticket_id).await?
			{
				return Err(SupportError::unprocessable(
					"no_issue",
					"bug_filed needs a filed issue linked to the ticket"
				));
			}
		}
		if let Some(release) = merged.snooze_release.take() {
			merged.snooze_release = Some(release_target(db, &release).await?);
		}
		if let Some(issue) = issue_ref {
			merged.issue_id = Some(linked_issue(db, ticket_id, issue).await?);
		}
		store(db, cipher, ticket_id, &merged).await?;
		events::write(
			db,
			ticket_id,
			actor.user(),
			EVENT_KIND,
			actor.stamp(json!({
				"key": merged.key,
				"state": merged.state,
				"resolution": merged.resolution,
			}))
		)
		.await?;
	}
	let wake = matches!(actor, Actor::Staff(_)).then_some(WAKE_OPEN);
	Ok(Written {
		tracked_issues: of_ticket(db, cipher, ticket_id).await?,
		reconciled: reconcile_edit(
			db,
			ticket,
			&unfinished_before,
			actor.user(),
			wake
		)
		.await?
	})
}

/// Deletes `key` from the locked `ticket`, then reconciles its status.
pub(in crate::api) async fn remove(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	key: &str,
	actor: i32
) -> SupportResult<Reconciled> {
	let ticket_id = ticket.id;
	let before = unfinished(db, ticket_id).await?;
	let removed = db
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"DELETE FROM support_tracked_issues WHERE ticket_id = $1 AND key = $2",
			[ticket_id.into(), key.into()]
		))
		.await?
		.rows_affected();
	if removed == 0 {
		return Err(SupportError::NotFound);
	}
	events::write(
		db,
		ticket_id,
		Some(actor),
		EVENT_KIND,
		Actor::Staff(actor).stamp(json!({ "action": "deleted", "key": key }))
	)
	.await?;
	reconcile_edit(db, ticket, &before, Some(actor), Some(WAKE_OPEN)).await
}

fn rank(state: TrackedState) -> u8 {
	match state {
		TrackedState::Open => 0,
		TrackedState::WaitingPlayer | TrackedState::WaitingRelease => 1,
		TrackedState::Done => 2
	}
}

fn joined_title(into: Option<String>, from: Option<String>) -> Option<String> {
	match (into, from) {
		(Some(into), Some(from)) if into != from => Some(
			format!("{into}; {from}")
				.chars()
				.take(MAX_TITLE_CHARS)
				.collect()
		),
		(into, from) => into.or(from)
	}
}

fn combined(cipher: &MessageCipher, into: &Row, from: &Row) -> SupportResult<Merged> {
	let open = |row: &Row| {
		row.title
			.as_deref()
			.map(|title| cipher.decrypt(title))
			.transpose()
	};
	let (kept, other) = if rank(from.state()) < rank(into.state()) {
		(from, into)
	} else {
		(into, from)
	};
	// Two different waits can't both be kept on one row, so the issue goes back
	// to open for someone to look at.
	let clash = rank(from.state()) == 1
		&& rank(into.state()) == 1
		&& (from.state() != into.state() || from.release() != into.release());
	let state = if clash {
		TrackedState::Open
	} else {
		kept.state()
	};
	Ok(Merged {
		key: into.key.clone(),
		title: joined_title(open(into)?, open(from)?),
		state,
		resolution: kept.resolution,
		resolution_detail: kept.resolution_detail.clone(),
		issue_id: kept.issue_id.or(other.issue_id),
		snooze_release: (state == TrackedState::WaitingRelease)
			.then(|| kept.release())
			.flatten(),
		done_at: kept.done_at
	})
}

fn free_key(key: &str, taken: &HashSet<String>) -> String {
	let mut number = 2;
	loop {
		let suffix = format!("-{number}");
		let stem: String = key.chars().take(MAX_KEY_CHARS - suffix.len()).collect();
		let free = stem + &suffix;
		if !taken.contains(&free) {
			return free;
		}
		number += 1;
	}
}

pub(in crate::api) async fn move_on_merge(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	from: Uuid,
	into: Uuid,
	actor: i32
) -> SupportResult<()> {
	let moving = rows(db, from).await?;
	if moving.is_empty() {
		return Ok(());
	}
	let existing: HashMap<String, Row> = rows(db, into)
		.await?
		.into_iter()
		.map(|row| (row.key.clone(), row))
		.collect();
	let mut taken: HashSet<String> = existing
		.keys()
		.cloned()
		.chain(moving.iter().map(|row| row.key.clone()))
		.collect();
	let mut keys = Vec::new();
	for row in moving {
		let same = existing.get(&row.key);
		// One row holds one issue, so two filed problems both stay.
		let apart = same.is_some_and(|kept| {
			kept.issue_id.is_some()
				&& row.issue_id.is_some()
				&& kept.issue_id != row.issue_id
		});
		let key = if apart {
			free_key(&row.key, &taken)
		} else {
			row.key.clone()
		};
		taken.insert(key.clone());
		keys.push(key.clone());
		match same.filter(|_| !apart) {
			Some(kept) => {
				store(db, cipher, into, &combined(cipher, kept, &row)?).await?;
				db.execute(Statement::from_sql_and_values(
					DbBackend::Postgres,
					"DELETE FROM support_tracked_issues WHERE id = $1",
					[row.id.into()]
				))
				.await?;
			}
			None => {
				db.execute(Statement::from_sql_and_values(
					DbBackend::Postgres,
					"UPDATE support_tracked_issues SET ticket_id = $1, key = $3, \
					 updated_at = now() WHERE id = $2",
					[into.into(), row.id.into(), key.into()]
				))
				.await?;
			}
		}
	}
	events::write(
		db,
		into,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "merged_from", "ticket_id": from, "keys": keys })
	)
	.await?;
	events::write(
		db,
		from,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "merged_into", "ticket_id": into, "keys": keys })
	)
	.await?;
	Ok(())
}

pub(in crate::api) async fn keep_on_split(
	db: &impl ConnectionTrait,
	original: Uuid,
	split: Uuid,
	actor: i32
) -> Result<(), DbErr> {
	let keys: Vec<String> = rows(db, original)
		.await?
		.into_iter()
		.map(|row| row.key)
		.collect();
	if keys.is_empty() {
		return Ok(());
	}
	events::write(
		db,
		original,
		Some(actor),
		EVENT_KIND,
		json!({ "action": "split_kept", "ticket_id": split, "keys": keys })
	)
	.await?;
	Ok(())
}

pub(super) fn upsert_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentIssues")
		.summary("Track the separate problems in a ticket")
		.description(
			"Creates or updates the ticket's tracked issues by `key` (a short slug, \
			 lowercased, spaces become `-`, letters, digits, `-`, `_` and `.`, up to 80 \
			 characters) and answers the ticket's full list. Use one per separate \
			 problem the player raised. Fields left out keep their value; a new key \
			 starts `open`. `state` is `open` (your move), `waiting_player`, \
			 `waiting_release` or `done`. `done` needs a `resolution` (the ticket \
			 resolutions the agent may use; `bug_filed` needs a filed issue linked to \
			 the ticket, `422 no_issue`) and `resolution_detail` with \
			 `third_party_mod`. `snooze_release` (`{project_id, mod_id?, version}`) \
			 implies `waiting_release`, which needs one; when that version reaches the \
			 player the issue goes back to `open`, the ticket reopens from `on_hold` \
			 and you're woken with `release`. `issue_ref` (`{repo, number}`) attaches a \
			 GitHub issue already linked to the ticket (`422 not_linked`). A `key` with \
			 personal data is refused. `title` and \
			 `resolution_detail` are redacted, at most 200 characters each. The ticket \
			 can't be resolved while any tracked issue isn't `done`, nor put `on_hold` \
			 or `pending` while one is `open`, nor set `pending` while every unfinished \
			 one is `waiting_release` (use `on_hold`). Your replies leave the ticket \
			 `open` in those cases. Setting one `open` on a `pending` or `on_hold` \
			 ticket reopens it, unless it's in an incident. When staff resolve or \
			 close the ticket, or the player presses Solved, its unfinished issues become `done` with the ticket's \
			 resolution. The no-reply clock finishes only the `waiting_player` ones \
			 while another is `open` or `waiting_release`, and the ticket goes back to \
			 `open` or `on_hold`. At most 20 per ticket (`422 too_many`). Same \
			 ownership rules as the ticket update: `409 gathering_only`, `409 \
			 not_agent_owned`, `409 turn_stale`. On a resolved or closed ticket every \
			 issue must stay `done` (`409 resolved`)."
		)
		.tag("support-agent")
}

pub(super) async fn upsert(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Json(body): Json<TrackedUpsert>
) -> SupportResult<Json<TrackedList>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	if body.issues.is_empty() {
		return Err(SupportError::invalid("issues can't be empty"));
	}
	let changes = body
		.issues
		.iter()
		.map(|change| clean(&change.key, &change.fields, Some(&settings.support_agent)))
		.collect::<SupportResult<Vec<_>>>()?;
	let txn = state.database.begin().await?;
	let ticket = hold_turn(&txn, &settings, body.ticket_id, body.turn_id)
		.await?
		.ticket;
	let checking = ticket.solve_check.is_some() && ticket.info_gathering_since.is_none();
	if ticket.assignment != Some(SupportAssignment::Agent) && !checking {
		return Err(if ticket.info_gathering_since.is_some() {
			gathering_only()
		} else {
			SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
		});
	}
	let written =
		write(&txn, cipher, ticket, changes, Actor::Agent(caller.run_id)).await?;
	txn.commit().await?;
	let done = &written.reconciled;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&done.ticket);
	// The agent is mid-turn on this ticket, so its own change doesn't wake it.
	snooze::wake_after(&state, &done.ticket, None, done.moved).await;
	Ok(Json(TrackedList {
		tracked_issues: written.tracked_issues
	}))
}

#[cfg(test)]
mod tests {
	use chrono::{TimeDelta, Utc};
	use entities::{
		prelude::*,
		sea_orm_active_enums::{
			SupportAuthorKind,
			SupportResolution,
			SupportTicketStatus
		},
		support_tickets
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ConnectionTrait,
		Database,
		DatabaseConnection,
		DbBackend,
		EntityTrait,
		FromQueryResult,
		Statement
	};
	use tokio::sync::OnceCell;
	use uuid::Uuid;

	use super::{
		Actor,
		Reconciled,
		TrackedFields,
		TrackedState,
		WAKE_OPEN,
		after_delivery,
		after_turn,
		answered,
		clean,
		clean_key,
		clear_issue,
		keep_on_split,
		merge,
		move_on_merge,
		of_ticket,
		reconcile,
		release_waits,
		remove,
		reopen_on_release,
		rows,
		unfinished,
		write
	};
	use crate::{
		api::support::{
			SupportError,
			incidents,
			messages::{self, NewMessage},
			releases,
			settings::SupportSettings,
			snooze::{self, SnoozeRelease},
			solve_check::{self, By, Choice},
			staff::replies::{Reply, send_reply},
			sweepers,
			tickets
		},
		utils::encryption::MessageCipher
	};

	fn fields(state: Option<TrackedState>) -> TrackedFields {
		TrackedFields {
			state,
			..TrackedFields::default()
		}
	}

	fn done(resolution: SupportResolution) -> TrackedFields {
		TrackedFields {
			resolution: Some(resolution),
			..fields(Some(TrackedState::Done))
		}
	}

	fn release(project_id: Uuid) -> SnoozeRelease {
		SnoozeRelease {
			project_id,
			mod_id: None,
			version: "1.2.0".to_owned()
		}
	}

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	fn code(error: SupportError) -> &'static str {
		match error {
			SupportError::Unprocessable { code, .. }
			| SupportError::Conflict { code, .. } => code,
			SupportError::Invalid(_) => "invalid",
			SupportError::NotFound => "not_found",
			_ => "other"
		}
	}

	async fn scratch() -> Option<DatabaseConnection> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		static MIGRATED: OnceCell<()> = OnceCell::const_new();
		let db = Database::connect(url).await.expect("test step");
		MIGRATED
			.get_or_init(|| async { Migrator::up(&db, None).await.expect("test step") })
			.await;
		Some(db)
	}

	async fn project(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_projects (id, slug, name) VALUES ('{id}', '{id}', \
				 'Test')"
			)
		)
		.await;
		id
	}

	async fn run(db: &DatabaseConnection, sql: &str) {
		db.execute_unprepared(sql).await.expect("test step");
	}

	async fn contact(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}')"
			)
		)
		.await;
		id
	}

	async fn ticket(
		db: &DatabaseConnection,
		contact: Uuid,
		incident: Option<Uuid>
	) -> Uuid {
		let id = Uuid::new_v4();
		let incident = incident.map_or("NULL".to_owned(), |id| format!("'{id}'"));
		run(
			db,
			&format!(
				"INSERT INTO support_tickets (id, contact_id, source, status, \
				 assignment, incident_id) VALUES ('{id}', '{contact}', 'discord', \
				 'on_hold', 'agent', {incident})"
			)
		)
		.await;
		id
	}

	async fn staff(db: &DatabaseConnection) -> i32 {
		#[derive(FromQueryResult)]
		struct Id {
			id: i32
		}
		Id::find_by_statement(Statement::from_string(
			DbBackend::Postgres,
			format!(
				"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{}') RETURNING id",
				Uuid::new_v4()
			)
		))
		.one(db)
		.await
		.expect("test step")
		.expect("test step")
		.id
	}

	async fn load(db: &DatabaseConnection, id: Uuid) -> support_tickets::Model {
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn status(db: &DatabaseConnection, id: Uuid) -> SupportTicketStatus {
		load(db, id).await.status
	}

	async fn incident(db: &DatabaseConnection) -> Uuid {
		let id = Uuid::new_v4();
		run(
			db,
			&format!(
				"INSERT INTO support_incidents (id, title, public_message) VALUES \
				 ('{id}', 'Outage', 'Known')"
			)
		)
		.await;
		id
	}

	#[derive(Debug, FromQueryResult)]
	struct EventRow {
		actor_user_id: Option<i32>,
		data: serde_json::Value
	}

	async fn tracked_events(db: &DatabaseConnection, ticket_id: Uuid) -> Vec<EventRow> {
		EventRow::find_by_statement(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT actor_user_id, data FROM support_events WHERE ticket_id = $1 AND \
			 kind = 'tracked_issue' ORDER BY id",
			[ticket_id.into()]
		))
		.all(db)
		.await
		.expect("test step")
	}

	#[test]
	fn keys_are_normalised_slugs() {
		assert_eq!(
			clean_key("  Crash On Launch ").ok().as_deref(),
			Some("crash-on-launch")
		);
		assert_eq!(
			clean_key("HUD.scale_bug").ok().as_deref(),
			Some("hud.scale_bug")
		);
		assert!(clean_key("   ").is_err());
		assert!(clean_key("a/b#1").is_err());
		assert!(clean_key("server-203.0.113.42").is_err());
		assert!(clean_key("eyJhbGci.eyJzdWIi.SflKxwRJ").is_err());
		assert!(clean_key("crash-1.21.11").is_ok());
		assert!(clean_key(&"x".repeat(81)).is_err());
		assert!(clean_key(&"x".repeat(80)).is_ok());
	}

	#[test]
	fn done_needs_a_resolution_and_a_release_implies_waiting() {
		let merged = |fields: &TrackedFields| {
			merge(None, clean("crash", fields, None).expect("test step"))
		};
		assert!(merged(&fields(Some(TrackedState::Done))).is_err());
		let fixed = merged(&done(SupportResolution::Fixed)).expect("test step");
		assert!(fixed.done_at.is_some());
		assert!(merged(&done(SupportResolution::ThirdPartyMod)).is_err());
		let named = TrackedFields {
			resolution_detail: Some(" Sodium ".to_owned()),
			..done(SupportResolution::ThirdPartyMod)
		};
		assert_eq!(
			merged(&named)
				.expect("test step")
				.resolution_detail
				.as_deref(),
			Some("Sodium")
		);
		let early = TrackedFields {
			resolution: Some(SupportResolution::Fixed),
			..fields(None)
		};
		assert!(merged(&early).is_err());
		let waiting = TrackedFields {
			snooze_release: Some(release(Uuid::nil())),
			..fields(None)
		};
		let waiting = merged(&waiting).expect("test step");
		assert_eq!(waiting.state, TrackedState::WaitingRelease);
		assert!(waiting.snooze_release.is_some());
		assert_eq!(
			merged(&fields(None)).expect("test step").state,
			TrackedState::Open
		);
	}

	// The tests below run against a scratch database when SUPPORT_TEST_DATABASE_URL
	// is set.
	#[tokio::test]
	async fn a_reached_release_reopens_only_that_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let project = Uuid::new_v4();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let release = release(project);
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release) VALUES ('{ticket_id}', 'crash', 'waiting_release', \
				 '{}'), ('{ticket_id}', 'hud', 'waiting_player', NULL); INSERT INTO \
				 support_tracked_issues (ticket_id, key, title, state, resolution, \
				 done_at) VALUES ('{ticket_id}', 'old', '{}', 'done', 'fixed', now())",
				release.stored(),
				cipher.encrypt("Old crash")
			)
		)
		.await;

		let waits = release_waits(&db, project, None).await.expect("test step");
		assert_eq!(waits.len(), 1);
		let (id, _, waited) = &waits[0];
		let [issue, unrelated] = [(); 2].map(|()| Uuid::new_v4());
		run(
			&db,
			&format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{issue}', \
				 'test/{issue}', 'Crash', 'open'); INSERT INTO support_ticket_issues \
				 (ticket_id, issue_id) VALUES ('{ticket_id}', '{issue}'); UPDATE \
				 support_tracked_issues SET issue_id = '{issue}' WHERE id = {id}"
			)
		)
		.await;
		for (linked, found) in [(issue, 1), (unrelated, 0)] {
			let waits = release_waits(&db, project, Some(linked))
				.await
				.expect("test step");
			assert_eq!(waits.len(), found);
		}
		assert_eq!(waited, &release);
		let other = SnoozeRelease {
			version: "9.9.9".to_owned(),
			..release.clone()
		};
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &other, None)
				.await
				.expect("test step"),
			None
		);
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &release, Some(unrelated))
				.await
				.expect("test step"),
			None
		);
		let (key, reached) = reopen_on_release(&db, *id, ticket_id, &release, Some(issue))
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!(key, "crash");
		assert_eq!(reached, release);
		let ticket = SupportTickets::find_by_id(ticket_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let ended = snooze::end_tracked(
			&db,
			&cipher,
			ticket,
			&key,
			&reached.version,
			snooze::ENDED_BY_RELEASE
		)
		.await
		.expect("test step");
		assert_eq!(ended.ticket.status, SupportTicketStatus::Open);
		assert!(ended.moved);
		assert_eq!(ended.wake, Some(snooze::WAKE_RELEASE));
		assert!(ended.note.internal && ended.note.to_agent);
		assert_eq!(
			cipher.decrypt(&ended.note.content).expect("test step"),
			"The release for crash (1.2.0) reached the player. The ticket is open again."
		);
		let left = unfinished(&db, ticket_id).await.expect("test step");
		assert_eq!(left.open, ["crash"]);
		assert_eq!(left.not_done, ["crash", "hud"]);
		assert!(!left.release_wait);
		let listed = of_ticket(&db, &cipher, ticket_id).await.expect("test step");
		assert_eq!(listed.len(), 3);
		assert_eq!(listed[2].title.as_deref(), Some("Old crash"));
		assert_eq!(listed[2].resolution, Some(SupportResolution::Fixed));
		assert_eq!(listed[0].state, TrackedState::Open);
		assert_eq!(
			reopen_on_release(&db, *id, ticket_id, &release, None)
				.await
				.expect("test step"),
			None
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
	}

	#[tokio::test]
	async fn staff_edit_and_delete_tracked_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let staff = staff(&db).await;
		let actor = Actor::Staff(staff);
		let edit = |key: &'static str, fields: TrackedFields| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let change = clean(key, &fields, None)?;
				let ticket = load(db, ticket_id).await;
				Ok::<_, SupportError>(
					write(db, cipher, ticket, vec![change], actor)
						.await?
						.tracked_issues
				)
			}
		};

		let titled = TrackedFields {
			title: Some("Crash on launch".to_owned()),
			..fields(None)
		};
		edit("Crash", titled).await.expect("test step");
		let list = edit("crash", done(SupportResolution::Fixed))
			.await
			.expect("test step");
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].state, TrackedState::Done);
		assert_eq!(list[0].title.as_deref(), Some("Crash on launch"));
		assert_eq!(
			code(
				edit("hud", done(SupportResolution::KnownIssue))
					.await
					.expect_err("refused")
			),
			"invalid"
		);
		assert_eq!(
			code(
				edit("hud", done(SupportResolution::BugFiled))
					.await
					.expect_err("refused")
			),
			"no_issue"
		);
		let named = TrackedFields {
			resolution_detail: Some("Sodium".to_owned()),
			..done(SupportResolution::ThirdPartyMod)
		};
		let list = edit("hud", named).await.expect("test step");
		assert_eq!(list[1].resolution_detail.as_deref(), Some("Sodium"));
		let events = tracked_events(&db, ticket_id).await;
		assert_eq!(events.len(), 4);
		assert!(
			events
				.iter()
				.all(|event| event.actor_user_id == Some(staff))
		);
		assert_eq!(events[0].data["by"], "staff");
		assert_eq!(events[1].data["wake"], WAKE_OPEN);

		remove(&db, load(&db, ticket_id).await, "hud", staff)
			.await
			.expect("test step");
		assert_eq!(
			code(
				remove(&db, load(&db, ticket_id).await, "hud", staff)
					.await
					.expect_err("gone")
			),
			"not_found"
		);
		assert_eq!(
			of_ticket(&db, &cipher, ticket_id)
				.await
				.expect("test step")
				.len(),
			1
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn merge_keeps_the_target_row_and_the_less_finished_state() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let project = project(&db).await;
		let contact = contact(&db).await;
		let from = ticket(&db, contact, None).await;
		let into = ticket(&db, contact, None).await;
		let agent = Actor::Agent(Uuid::new_v4());
		let set = |ticket_id: Uuid, key: &'static str, fields: TrackedFields| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let change = clean(key, &fields, None).expect("test step");
				let ticket = load(db, ticket_id).await;
				write(db, cipher, ticket, vec![change], agent)
					.await
					.expect("test step");
			}
		};
		set(from, "crash", TrackedFields {
			title: Some("Crash on launch".to_owned()),
			..fields(None)
		})
		.await;
		set(from, "hud", TrackedFields {
			snooze_release: Some(release(project)),
			..fields(None)
		})
		.await;
		set(from, "audio", done(SupportResolution::Answered)).await;
		set(into, "crash", TrackedFields {
			title: Some("Crashes in menu".to_owned()),
			..done(SupportResolution::Fixed)
		})
		.await;
		set(into, "audio", fields(Some(TrackedState::WaitingPlayer))).await;
		set(from, "net", TrackedFields {
			snooze_release: Some(release(project)),
			..fields(None)
		})
		.await;
		set(into, "net", fields(Some(TrackedState::WaitingPlayer))).await;

		let staff = staff(&db).await;
		move_on_merge(&db, &cipher, from, into, staff)
			.await
			.expect("test step");
		assert!(
			of_ticket(&db, &cipher, from)
				.await
				.expect("test step")
				.is_empty()
		);
		let merged = of_ticket(&db, &cipher, into).await.expect("test step");
		let by_key = |key: &str| {
			merged
				.iter()
				.find(|issue| issue.key == key)
				.expect("test step")
		};
		assert_eq!(merged.len(), 4);
		let crash = by_key("crash");
		assert_eq!(crash.state, TrackedState::Open);
		assert_eq!(crash.resolution, None);
		assert!(crash.done_at.is_none());
		assert_eq!(
			crash.title.as_deref(),
			Some("Crashes in menu; Crash on launch")
		);
		assert_eq!(by_key("audio").state, TrackedState::WaitingPlayer);
		let hud = by_key("hud");
		assert_eq!(hud.state, TrackedState::WaitingRelease);
		assert_eq!(hud.snooze_release, Some(release(project)));
		let net = by_key("net");
		assert_eq!(net.state, TrackedState::Open);
		assert_eq!(net.snooze_release, None);

		let moved = tracked_events(&db, into).await;
		assert_eq!(
			moved.last().expect("test step").data["action"],
			"merged_from"
		);
		assert_eq!(
			tracked_events(&db, from)
				.await
				.last()
				.expect("test step")
				.data["action"],
			"merged_into"
		);

		keep_on_split(&db, into, from, staff)
			.await
			.expect("test step");
		assert_eq!(
			of_ticket(&db, &cipher, into)
				.await
				.expect("test step")
				.len(),
			4
		);
		let kept = tracked_events(&db, into).await;
		assert_eq!(kept.last().expect("test step").data["action"], "split_kept");
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn detach_keeps_a_ticket_waiting_on_a_tracked_release_on_hold() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let incident = incident(&db).await;
		let waiting = ticket(&db, contact, Some(incident)).await;
		let plain = ticket(&db, contact, Some(incident)).await;
		let mixed = ticket(&db, contact, Some(incident)).await;
		let asked = ticket(&db, contact, Some(incident)).await;
		let claimed = ticket(&db, contact, Some(incident)).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET assignment = 'claimed' WHERE id = \
				 '{claimed}'; INSERT INTO support_tracked_issues (ticket_id, key, \
				 state) VALUES ('{asked}', 'crash', 'waiting_player'); \
				 INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release) VALUES ('{mixed}', 'hud', 'waiting_release', '{}'), \
				 ('{mixed}', 'crash', 'open', NULL)",
				release(project(&db).await).stored()
			)
		)
		.await;
		let change = TrackedFields {
			snooze_release: Some(release(project(&db).await)),
			..fields(None)
		};
		write(
			&db,
			&cipher,
			load(&db, waiting).await,
			vec![clean("hud", &change, None).expect("test step")],
			Actor::Agent(Uuid::new_v4())
		)
		.await
		.expect("test step");

		let mut wakes = Vec::new();
		for id in [waiting, claimed, plain, mixed, asked] {
			let left = incidents::detach(&db, load(&db, id).await, None, "staff")
				.await
				.expect("test step");
			wakes.push(left.wake);
			let stored = EventRow::find_by_statement(Statement::from_sql_and_values(
				DbBackend::Postgres,
				"SELECT actor_user_id, data FROM support_events WHERE ticket_id = $1 \
				 AND data->>'wake' IS NOT NULL",
				[id.into()]
			))
			.all(&db)
			.await
			.expect("test step");
			assert_eq!(stored.len(), usize::from(left.wake.is_some()));
		}
		let woken = Some(WAKE_OPEN);
		assert_eq!(wakes, [None, None, woken, woken, woken]);
		assert_eq!(status(&db, asked).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::OnHold);
		assert_eq!(status(&db, plain).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, mixed).await, SupportTicketStatus::Open);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident}'")
		)
		.await;
	}

	#[tokio::test]
	async fn a_resolved_ticket_refuses_unfinished_tracked_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'resolved' WHERE id = \
				 '{ticket_id}'; INSERT INTO support_tracked_issues (ticket_id, key, \
				 state) VALUES ('{ticket_id}', 'crash', 'waiting_player'); INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, resolution, done_at) \
				 VALUES ('{ticket_id}', 'old', 'done', 'fixed', now())"
			)
		)
		.await;
		let refused = reconcile(&db, load(&db, ticket_id).await, None, None)
			.await
			.err()
			.expect("test step");
		assert_eq!(code(refused), "resolved");
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'open' WHERE id = '{ticket_id}'"
			)
		)
		.await;
		reconcile(&db, load(&db, ticket_id).await, None, None)
			.await
			.expect("test step");
	}

	#[tokio::test]
	async fn resolving_finishes_every_unfinished_tracked_issue() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let ticket_id = ticket(&db, contact, None).await;
		let staff = staff(&db).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state, \
				 snooze_release) VALUES ('{ticket_id}', 'crash', 'waiting_release', \
				 '{}'), ('{ticket_id}', 'hud', 'open', NULL); INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, resolution, done_at) \
				 VALUES ('{ticket_id}', 'old', 'done', 'answered', now())",
				release(project(&db).await).stored()
			)
		)
		.await;

		let resolved = tickets::resolve(
			&db,
			load(&db, ticket_id).await,
			SupportResolution::Fixed,
			None,
			Some(staff),
			"staff"
		)
		.await
		.expect("test step");
		assert_eq!(resolved.status, SupportTicketStatus::Resolved);
		let listed = of_ticket(&db, &cipher, ticket_id).await.expect("test step");
		assert!(listed.iter().all(|issue| issue.state == TrackedState::Done));
		let crash = &listed[0];
		assert_eq!(crash.resolution, Some(SupportResolution::Fixed));
		assert_eq!(crash.snooze_release, None);
		assert!(crash.done_at.is_some());
		assert_eq!(listed[2].resolution, Some(SupportResolution::Answered));
		let events = tracked_events(&db, ticket_id).await;
		let finished = events.last().expect("test step");
		assert_eq!(finished.data["action"], "finished");
		assert_eq!(finished.actor_user_id, Some(staff));
		let mut keys: Vec<&str> = finished.data["keys"]
			.as_array()
			.expect("test step")
			.iter()
			.filter_map(|key| key.as_str())
			.collect();
		keys.sort_unstable();
		assert_eq!(keys, ["crash", "hud"]);

		let open = fields(Some(TrackedState::Open));
		let reopen = clean("hud", &open, None).expect("test step");
		let refused = write(&db, &cipher, resolved, vec![reopen], Actor::Staff(staff))
			.await
			.err()
			.expect("refused");
		assert_eq!(code(refused), "resolved");
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff}")).await;
	}

	#[tokio::test]
	async fn an_incident_fix_leaves_unfinished_work_unresolved() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let settings = SupportSettings::default();
		let contact = contact(&db).await;
		let incident_id = incident(&db).await;
		let incident = SupportIncidents::find_by_id(incident_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let working = ticket(&db, contact, Some(incident_id)).await;
		let finished = ticket(&db, contact, Some(incident_id)).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key) VALUES \
				 ('{working}', 'crash')"
			)
		)
		.await;

		let sent = releases::fix_ticket(
			&db,
			&cipher,
			&settings,
			&incident,
			None,
			load(&db, working).await
		)
		.await
		.expect("test step")
		.expect("sent");
		assert!(sent.delivered.message.is_some());
		assert!(sent.moved);
		let after = load(&db, working).await;
		assert_eq!(after.status, SupportTicketStatus::Open);
		assert_eq!(after.resolution, None);
		assert_eq!(after.incident_id, None);
		assert_eq!(unfinished(&db, working).await.expect("test step").open, [
			"crash"
		]);
		assert!(
			releases::fix_ticket(
				&db,
				&cipher,
				&settings,
				&incident,
				None,
				load(&db, working).await
			)
			.await
			.expect("test step")
			.is_none()
		);

		let resolved = releases::fix_ticket(
			&db,
			&cipher,
			&settings,
			&incident,
			None,
			load(&db, finished).await
		)
		.await
		.expect("test step")
		.expect("sent");
		assert_eq!(
			resolved.delivered.ticket.status,
			SupportTicketStatus::Resolved
		);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident_id}'")
		)
		.await;
	}

	#[tokio::test]
	async fn a_staff_open_issue_reopens_and_wakes_a_held_ticket() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff_id = staff(&db).await;
		let staff = Actor::Staff(staff_id);
		let incident = incident(&db).await;
		let put = |ticket_id: Uuid, state: TrackedState| {
			let db = &db;
			let cipher = &cipher;
			async move {
				let fields = fields(Some(state));
				let change = clean("crash", &fields, None).expect("test step");
				write(db, cipher, load(db, ticket_id).await, vec![change], staff)
					.await
					.expect("test step")
					.reconciled
			}
		};

		let held = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET snoozed_until = now() + interval '1 day' \
				 WHERE id = '{held}'"
			)
		)
		.await;
		let done = put(held, TrackedState::Open).await;
		assert!(done.reopened());
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, held).await, SupportTicketStatus::Open);
		assert_eq!(load(&db, held).await.snoozed_until, None);
		let woke = tracked_events(&db, held).await;
		assert_eq!(woke.last().expect("test step").data["wake"], WAKE_OPEN);

		let waiting = ticket(&db, contact, None).await;
		let done = put(waiting, TrackedState::WaitingPlayer).await;
		assert!(!done.reopened());
		assert_eq!(done.wake, None);
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::OnHold);

		let in_incident = ticket(&db, contact, Some(incident)).await;
		let done = put(in_incident, TrackedState::Open).await;
		assert!(!done.reopened());
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, in_incident).await, SupportTicketStatus::OnHold);
		let woke = tracked_events(&db, in_incident).await;
		assert_eq!(woke.last().expect("test step").data["wake"], WAKE_OPEN);

		let pending = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending' WHERE id = '{pending}'"
			)
		)
		.await;
		let done = put(pending, TrackedState::Open).await;
		assert!(done.reopened());
		assert_eq!(done.wake, Some(WAKE_OPEN));
		assert_eq!(status(&db, pending).await, SupportTicketStatus::Open);
		run(
			&db,
			&format!("DELETE FROM support_contacts WHERE id = '{contact}'")
		)
		.await;
		run(&db, &format!("DELETE FROM \"user\" WHERE id = {staff_id}")).await;
		run(
			&db,
			&format!("DELETE FROM support_incidents WHERE id = '{incident}'")
		)
		.await;
	}

	#[tokio::test]
	async fn a_pending_ticket_waiting_only_on_releases_goes_on_hold() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let release_only = ticket(&db, contact, None).await;
		let mixed = ticket(&db, contact, None).await;
		for id in [release_only, mixed] {
			run(
				&db,
				&format!("UPDATE support_tickets SET status = 'pending' WHERE id = '{id}'")
			)
			.await;
			run(
				&db,
				&format!(
					"INSERT INTO support_tracked_issues (ticket_id, key, state, \
					 snooze_release) VALUES ('{id}', 'hud', 'waiting_release', \
					 '{{\"project_id\": \"{}\", \"version\": \"1.0.0\"}}')",
					Uuid::nil()
				)
			)
			.await;
		}
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key, state) VALUES \
				 ('{mixed}', 'crash', 'waiting_player')"
			)
		)
		.await;
		for id in [release_only, mixed] {
			reconcile(&db, load(&db, id).await, None, None)
				.await
				.expect("test step");
		}
		assert_eq!(status(&db, release_only).await, SupportTicketStatus::OnHold);
		assert_eq!(status(&db, mixed).await, SupportTicketStatus::Pending);
	}

	#[tokio::test]
	async fn no_reply_keeps_a_ticket_that_still_owes_work() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let staff_id = staff(&db).await;
		for (owner, state, rests) in [
			(None, "waiting_release", SupportTicketStatus::OnHold),
			(
				Some(staff_id),
				"waiting_release",
				SupportTicketStatus::OnHold
			),
			(Some(staff_id), "open", SupportTicketStatus::Open)
		] {
			let id = ticket(&db, contact, None).await;
			if let Some(owner) = owner {
				run(
					&db,
					&format!(
						"UPDATE support_tickets SET assignment = 'claimed', \
						 assignee_id = {owner} WHERE id = '{id}'"
					)
				)
				.await;
			}
			let release = match state {
				"open" => "NULL".to_owned(),
				_ => format!("'{}'", release(Uuid::nil()).stored())
			};
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'pending' WHERE id = '{id}'; \
					 INSERT INTO support_tracked_issues (ticket_id, key, state, \
					 snooze_release) VALUES ('{id}', 'hud', '{state}', {release}), \
					 ('{id}', 'crash', 'waiting_player', NULL)"
				)
			)
			.await;
			no_reply(&db, id).await.expect_err("kept");
			assert_eq!(status(&db, id).await, rests);
			assert_eq!(
				unfinished(&db, id).await.expect("test step").not_done,
				["hud"]
			);
		}
		let waiting = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending' WHERE id = '{waiting}'; \
				 INSERT INTO support_tracked_issues (ticket_id, key, state) VALUES \
				 ('{waiting}', 'crash', 'waiting_player')"
			)
		)
		.await;
		no_reply(&db, waiting).await.expect("resolved");
		assert_eq!(status(&db, waiting).await, SupportTicketStatus::Resolved);
	}

	async fn no_reply(
		db: &DatabaseConnection,
		id: Uuid
	) -> Result<support_tickets::Model, Reconciled> {
		tickets::auto_resolve(
			db,
			load(db, id).await,
			SupportResolution::NoReply,
			None,
			None,
			"no_reply",
			true
		)
		.await
		.expect("test step")
	}

	#[tokio::test]
	async fn a_filed_issue_or_rule_never_resolves_unfinished_issues() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		for (state, snooze, rests) in [
			("open", "NULL", SupportTicketStatus::Open),
			("waiting_player", "NULL", SupportTicketStatus::Pending),
			(
				"open",
				"now() + interval '1 day'",
				SupportTicketStatus::OnHold
			)
		] {
			let id = ticket(&db, contact, None).await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET snoozed_until = {snooze} WHERE id = \
					 '{id}'; INSERT INTO support_tracked_issues (ticket_id, key, state) \
					 VALUES ('{id}', 'crash', '{state}')"
				)
			)
			.await;
			let before = load(&db, id).await;
			assert_eq!(before.status, SupportTicketStatus::OnHold);
			let kept = tickets::auto_resolve(
				&db,
				before.clone(),
				SupportResolution::BugFiled,
				None,
				None,
				"issue_filed",
				false
			)
			.await
			.expect("test step")
			.expect_err("kept");
			assert_eq!(kept.ticket.status, rests);
			assert_eq!(kept.ticket.snoozed_until, before.snoozed_until);
			assert_eq!(kept.wake.is_some(), rests == SupportTicketStatus::Open);
			assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
				"crash"
			]);
		}
	}

	#[tokio::test]
	async fn a_solved_press_ends_owed_work_but_a_quiet_player_does_not() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact_id = contact(&db).await;
		let contact = SupportContacts::find_by_id(contact_id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let id = ticket(&db, contact_id, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending', solve_check = \
				 '{{\"choice\": \"fixed\"}}' WHERE id = '{id}'; INSERT INTO \
				 support_tracked_issues (ticket_id, key, state) VALUES ('{id}', \
				 'crash', 'open'), ('{id}', 'hud', 'waiting_player')"
			)
		)
		.await;
		let solve = async |by: By| {
			solve_check::resolve_with(
				&db,
				&cipher(),
				&contact,
				load(&db, id).await,
				None,
				Choice::Fixed,
				by,
				"solve_check"
			)
			.await
			.expect("test step")
		};
		let kept = solve(By::Silence).await;
		assert_eq!(kept.ticket.status, SupportTicketStatus::Open);
		assert_eq!(kept.ticket.solve_check, None);
		assert!(kept.lines.is_empty());
		assert_eq!(kept.wake, Some(WAKE_OPEN));
		assert_eq!(unfinished(&db, id).await.expect("test step").not_done, [
			"crash"
		]);
		let solved = solve(By::Player).await;
		assert_eq!(solved.ticket.status, SupportTicketStatus::Resolved);
		assert!(
			unfinished(&db, id)
				.await
				.expect("test step")
				.not_done
				.is_empty()
		);
	}

	#[tokio::test]
	async fn a_turn_end_leaves_holds_alone() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		for (status, snooze, after) in [
			("on_hold", "NULL", SupportTicketStatus::OnHold),
			(
				"on_hold",
				"now() + interval '1 day'",
				SupportTicketStatus::OnHold
			),
			("pending", "NULL", SupportTicketStatus::Open)
		] {
			let id = ticket(&db, contact, None).await;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = '{status}', snoozed_until = \
					 {snooze} WHERE id = '{id}'; INSERT INTO support_tracked_issues \
					 (ticket_id, key) VALUES ('{id}', 'crash')"
				)
			)
			.await;
			let before = load(&db, id).await;
			after_turn(&db, before.clone()).await.expect("test step");
			let now = load(&db, id).await;
			assert_eq!(now.status, after);
			assert_eq!(now.snoozed_until, before.snoozed_until);
		}
	}

	#[tokio::test]
	async fn an_open_ticket_rests_once_our_reply_is_last_and_no_issue_is_open() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let answered = ticket(&db, contact, None).await;
		let asking = ticket(&db, contact, None).await;
		let all_done = ticket(&db, contact, None).await;
		let system_last = ticket(&db, contact, None).await;
		let checking = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET solve_check = '{{\"choice\":\"fixed\"}}' \
				 WHERE id = '{checking}'"
			)
		)
		.await;
		for (id, author) in [
			(answered, SupportAuthorKind::Agent),
			(asking, SupportAuthorKind::Contact),
			(all_done, SupportAuthorKind::Agent),
			(system_last, SupportAuthorKind::Contact),
			(checking, SupportAuthorKind::Agent)
		] {
			messages::insert(&db, &cipher, NewMessage {
				ticket_id: id,
				author_kind: Some(author),
				content: "hi",
				..Default::default()
			})
			.await
			.expect("test step");
			if id == system_last {
				messages::insert(&db, &cipher, NewMessage {
					ticket_id: id,
					author_kind: Some(SupportAuthorKind::System),
					content: "reopened",
					..Default::default()
				})
				.await
				.expect("test step");
			}
			run(
				&db,
				&format!("UPDATE support_tickets SET status = 'open' WHERE id = '{id}'")
			)
			.await;
			run(
				&db,
				&format!(
					"INSERT INTO support_tracked_issues (ticket_id, key, state) VALUES \
					 ('{id}', 'crash', 'waiting_player')"
				)
			)
			.await;
			if id == all_done {
				run(
					&db,
					&format!(
						"UPDATE support_tracked_issues SET state = 'done', resolution = \
						 'fixed', done_at = now() WHERE ticket_id = '{id}'"
					)
				)
				.await;
			}
			reconcile(&db, load(&db, id).await, None, None)
				.await
				.expect("test step");
		}
		assert_eq!(status(&db, answered).await, SupportTicketStatus::Pending);
		assert_eq!(status(&db, asking).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, all_done).await, SupportTicketStatus::Pending);
		assert_eq!(status(&db, system_last).await, SupportTicketStatus::Open);
		assert_eq!(status(&db, checking).await, SupportTicketStatus::Open);
	}

	#[tokio::test]
	async fn ending_the_last_release_wait_takes_a_ticket_off_hold() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let wait = release(project(&db).await).stored();
		let held = async |extra: &str| {
			let id = ticket(&db, contact, None).await;
			run(
				&db,
				&format!(
					"INSERT INTO support_tracked_issues (ticket_id, key, state, \
					 snooze_release) VALUES ('{id}', 'hud', 'waiting_release', \
					 '{wait}'){}",
					extra.replace("{id}", &id.to_string())
				)
			)
			.await;
			id
		};
		let delete = async |id: Uuid| {
			remove(&db, load(&db, id).await, "hud", staff)
				.await
				.expect("test step")
		};

		let alone = held("").await;
		let done = delete(alone).await;
		assert_eq!(done.ticket.status, SupportTicketStatus::Open);
		assert!(done.reopened());
		assert_eq!(done.wake, Some(WAKE_OPEN));

		let finished = held("").await;
		let fixed = self::done(SupportResolution::Fixed);
		let change = clean("hud", &fixed, None).expect("test step");
		let done = write(
			&db,
			&cipher,
			load(&db, finished).await,
			vec![change],
			Actor::Staff(staff)
		)
		.await
		.expect("test step")
		.reconciled;
		assert_eq!(done.ticket.status, SupportTicketStatus::Open);
		assert_eq!(done.wake, Some(WAKE_OPEN));

		let asked = held(", ('{id}', 'crash', 'waiting_player', NULL)").await;
		messages::insert(&db, &cipher, NewMessage {
			ticket_id: asked,
			author_kind: Some(SupportAuthorKind::Agent),
			content: "hi",
			..Default::default()
		})
		.await
		.expect("test step");
		assert!(
			!snooze::still_waiting(&db, &load(&db, asked).await)
				.await
				.expect("test step")
		);
		let done = delete(asked).await;
		assert_eq!(done.ticket.status, SupportTicketStatus::Open);
		assert_eq!(done.wake, Some(WAKE_OPEN));

		let more = held(&format!(
			", ('{{id}}', 'crash', 'waiting_release', '{wait}')"
		))
		.await;
		assert_eq!(delete(more).await.ticket.status, SupportTicketStatus::OnHold);

		let titled = TrackedFields {
			title: Some("HUD scale".to_owned()),
			..TrackedFields::default()
		};
		let asks = fields(Some(TrackedState::WaitingPlayer));
		let mixed = held(", ('{id}', 'crash', 'waiting_player', NULL)").await;
		let only = held("").await;
		for (id, fields, status) in [
			(mixed, &titled, SupportTicketStatus::OnHold),
			(only, &titled, SupportTicketStatus::OnHold),
			(only, &asks, SupportTicketStatus::Open)
		] {
			let change = clean("hud", fields, None).expect("test step");
			let done = write(
				&db,
				&cipher,
				load(&db, id).await,
				vec![change],
				Actor::Staff(staff)
			)
			.await
			.expect("test step")
			.reconciled;
			assert_eq!(done.ticket.status, status);
		}

		let drafted = held("").await;
		let issue = Uuid::new_v4();
		run(
			&db,
			&format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{issue}', \
				 'test/{issue}', 'Crash', 'draft'); INSERT INTO support_ticket_issues \
				 (ticket_id, issue_id) VALUES ('{drafted}', '{issue}')"
			)
		)
		.await;
		assert_eq!(
			delete(drafted).await.ticket.status,
			SupportTicketStatus::OnHold
		);
	}

	#[tokio::test]
	async fn a_claimed_pending_ticket_reopens_for_an_open_issue_but_not_at_turn_end() {
		let Some(db) = scratch().await else {
			return;
		};
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let id = ticket(&db, contact, None).await;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET status = 'pending', assignment = 'claimed', \
				 assignee_id = {staff} WHERE id = '{id}'; INSERT INTO \
				 support_tracked_issues (ticket_id, key) VALUES ('{id}', 'crash')"
			)
		)
		.await;
		let ended = after_turn(&db, load(&db, id).await)
			.await
			.expect("test step");
		assert!(ended.is_none());
		let done = reconcile(&db, load(&db, id).await, Some(staff), Some(WAKE_OPEN))
			.await
			.expect("test step");
		assert!(done.reopened());
		assert_eq!(done.wake, None);
		assert_eq!(status(&db, id).await, SupportTicketStatus::Open);
	}

	#[tokio::test]
	async fn the_no_reply_clock_starts_once_pending_and_our_last_reply_was_seen() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		for (seen, starts) in [
			("NULL", false),
			("now() - interval '2 hours'", false),
			("now()", true)
		] {
			let id = ticket(&db, contact, None).await;
			let [reply, older] = [1, 2].map(|hours| NewMessage {
				ticket_id: id,
				author_kind: Some(SupportAuthorKind::Agent),
				content: "ok",
				created_at: Some((Utc::now() - TimeDelta::hours(hours)).fixed_offset()),
				..Default::default()
			});
			// A sent draft: the latest reply has the lower id.
			let reply = messages::insert(&db, &cipher, reply).await.expect("test step");
			let older = messages::insert(&db, &cipher, older).await.expect("test step");
			run(
				&db,
				&format!(
					"UPDATE support_tickets t SET status = 'open', last_reply_at = \
					 m.created_at, player_seen_at = {seen} FROM support_messages m WHERE \
					 t.id = '{id}' AND m.id = {}; \
					 INSERT INTO support_tracked_issues (ticket_id, key, state) VALUES \
					 ('{id}', 'crash', 'waiting_player')",
					reply.id
				)
			)
			.await;
			let done = reconcile(&db, load(&db, id).await, None, None)
				.await
				.expect("test step");
			assert!(done.moved);
			assert_eq!(done.ticket.status, SupportTicketStatus::Pending);
			assert_eq!(done.ticket.pending_since.is_some(), starts);
			// The reply is an hour old, but the player's turn only starts now.
			let since = sweepers::waiting_since(&db, id).await.expect("test step");
			assert!(since > Utc::now() - TimeDelta::minutes(5));
			tickets::player_saw(&db, id, older.id)
				.await
				.expect("test step");
			assert_eq!(load(&db, id).await.pending_since.is_some(), starts);
			tickets::player_saw(&db, id, reply.id)
				.await
				.expect("test step");
			let ticket = load(&db, id).await;
			assert!(ticket.pending_since.is_some());
			assert!(ticket.player_seen_at >= ticket.last_reply_at);
		}
		let open = ticket(&db, contact, None).await;
		run(
			&db,
			&format!("UPDATE support_tickets SET status = 'open' WHERE id = '{open}'")
		)
		.await;
		let reply = messages::insert(&db, &cipher, NewMessage {
			ticket_id: open,
			author_kind: Some(SupportAuthorKind::Agent),
			content: "ok",
			..Default::default()
		})
		.await
		.expect("test step");
		tickets::player_saw(&db, open, reply.id)
			.await
			.expect("test step");
		let open = load(&db, open).await;
		assert!(open.player_seen_at.is_some());
		assert_eq!(open.pending_since, None);
	}

	#[tokio::test]
	async fn a_sent_draft_is_our_latest_reply() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let id = ticket(&db, contact(&db).await, None).await;
		let mut sent = Vec::new();
		for author in [SupportAuthorKind::Agent, SupportAuthorKind::Contact] {
			let message = messages::insert(&db, &cipher, NewMessage {
				ticket_id: id,
				author_kind: Some(author),
				content: "ok",
				..Default::default()
			})
			.await
			.expect("test step");
			sent.push(message.id);
		}
		assert!(!answered(&db, id, true).await.expect("test step"));
		run(
			&db,
			&format!(
				"UPDATE support_messages SET draft_state = 'sent', created_at = now() + \
				 interval '1 minute' WHERE id = {}",
				sent[0]
			)
		)
		.await;
		assert!(answered(&db, id, true).await.expect("test step"));
	}

	#[tokio::test]
	async fn an_old_reply_does_not_rest_a_ticket_after_a_wake_or_a_turn() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let woken = "INSERT INTO support_events (ticket_id, kind, data) VALUES ('{id}', \
		             'snooze', '{\"wake\":\"release\"}')";
		let reopened = "INSERT INTO support_events (ticket_id, kind, data) VALUES \
		                ('{id}', 'status', '{\"to\":\"open\"}')";
		let in_turn = "INSERT INTO support_agent_turns (id, ticket_id, run_id) VALUES \
		               (gen_random_uuid(), '{id}', gen_random_uuid())";
		let after_turn = "INSERT INTO support_agent_turns (id, ticket_id, run_id, \
		                  started_at, ended_at) VALUES (gen_random_uuid(), '{id}', \
		                  gen_random_uuid(), now() - interval '1 minute', now())";
		for (since, state, rests) in [
			(woken, "done", SupportTicketStatus::Open),
			(reopened, "done", SupportTicketStatus::Open),
			(in_turn, "waiting_player", SupportTicketStatus::Open),
			(after_turn, "waiting_player", SupportTicketStatus::Open),
			(woken, "waiting_release", SupportTicketStatus::OnHold)
		] {
			let id = ticket(&db, contact, None).await;
			let reply = async || {
				messages::insert(&db, &cipher, NewMessage {
					ticket_id: id,
					author_kind: Some(SupportAuthorKind::Agent),
					content: "hi",
					..Default::default()
				})
				.await
				.expect("test step")
			};
			let old = reply().await;
			let release = match state {
				"waiting_release" => format!("'{}'", release(Uuid::nil()).stored()),
				_ => "NULL".to_owned()
			};
			let done = match state {
				"done" => "'answered', now()",
				_ => "NULL, NULL"
			};
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'open' WHERE id = '{id}'; \
					 UPDATE support_messages SET created_at = now() - interval '20 \
					 days' WHERE id = {}; INSERT INTO support_tracked_issues \
					 (ticket_id, key, state, snooze_release, resolution, done_at) \
					 VALUES ('{id}', 'crash', '{state}', {release}, {done}); {}",
					old.id,
					since.replace("{id}", &id.to_string())
				)
			)
			.await;
			let settled = async || {
				reconcile(&db, load(&db, id).await, None, None)
					.await
					.expect("test step")
					.ticket
					.status
			};
			assert_eq!(settled().await, rests);
			if rests == SupportTicketStatus::Open {
				reply().await;
				assert_eq!(settled().await, SupportTicketStatus::Pending);
			}
		}
	}

	#[tokio::test]
	async fn a_ticket_rests_only_once_the_waiting_reply_goes_out() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		for (state, before, after) in [
			(
				"'waiting_player', NULL".to_owned(),
				SupportTicketStatus::Open,
				SupportTicketStatus::Pending
			),
			(
				format!("'waiting_release', '{}'", release(Uuid::nil()).stored()),
				SupportTicketStatus::OnHold,
				SupportTicketStatus::OnHold
			)
		] {
			let id = ticket(&db, contact, None).await;
			let mut sent = Vec::new();
			for _ in 0..2 {
				let message = messages::insert(&db, &cipher, NewMessage {
					ticket_id: id,
					author_kind: Some(SupportAuthorKind::Agent),
					content: "hi",
					..Default::default()
				})
				.await
				.expect("test step");
				sent.push(message.id);
			}
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'open' WHERE id = '{id}'; \
					 UPDATE support_messages SET internal = true, draft_state = \
					 'pending' WHERE id = {}; INSERT INTO support_tracked_issues \
					 (ticket_id, key, state, snooze_release) VALUES ('{id}', 'crash', \
					 {state})",
					sent[1]
				)
			)
			.await;
			after_turn(&db, load(&db, id).await)
				.await
				.expect("test step");
			assert_eq!(status(&db, id).await, before);
			run(
				&db,
				&format!(
					"UPDATE support_messages SET internal = false, draft_state = 'sent', \
					 created_at = now() WHERE id = {}",
					sent[1]
				)
			)
			.await;
			let (ticket, moved) = after_delivery(&db, load(&db, id).await)
				.await
				.expect("test step");
			assert_eq!(ticket.status, after);
			assert_eq!(moved, before != after);
		}
	}

	#[tokio::test]
	async fn a_merge_keeps_two_filed_issues_with_the_same_key() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		let [from, into] = [
			ticket(&db, contact, None).await,
			ticket(&db, contact, None).await
		];
		let release = release(Uuid::nil()).stored();
		let key = "x".repeat(80);
		for id in [from, into] {
			let issue = Uuid::new_v4();
			run(
				&db,
				&format!(
					"INSERT INTO support_issues (id, repo, title, state) VALUES \
					 ('{issue}', 'test/{issue}', 'Crash', 'open'); INSERT INTO \
					 support_tracked_issues (ticket_id, key, state, snooze_release, \
					 issue_id) VALUES ('{id}', '{key}', 'waiting_release', '{release}', \
					 '{issue}')"
				)
			)
			.await;
		}
		move_on_merge(&db, &cipher, from, into, staff)
			.await
			.expect("test step");
		let merged = rows(&db, into).await.expect("test step");
		assert_eq!(merged.len(), 2);
		assert_ne!(merged[0].issue_id, merged[1].issue_id);
		assert!(merged.iter().any(|row| row.key == key));
		assert!(
			merged
				.iter()
				.any(|row| row.key == format!("{}-2", "x".repeat(78)))
		);
		assert!(
			merged
				.iter()
				.all(|row| row.state() == TrackedState::WaitingRelease)
		);
	}

	#[tokio::test]
	async fn nothing_resolves_by_itself_while_the_agents_reply_waits() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let held = "delivery = 'held'";
		let draft = "internal = true, draft_state = 'pending'";
		for (waiting, tracked) in [(held, true), (draft, true), (held, false)] {
			let id = ticket(&db, contact, None).await;
			let reply = messages::insert(&db, &cipher, NewMessage {
				ticket_id: id,
				author_kind: Some(SupportAuthorKind::Agent),
				content: "Here is the fix",
				..Default::default()
			})
			.await
			.expect("test step");
			run(
				&db,
				&format!(
					"UPDATE support_messages SET {waiting} WHERE id = {}; INSERT INTO \
					 support_tracked_issues (ticket_id, key, state, resolution, \
					 done_at) VALUES ('{id}', 'crash', 'done', 'answered', now())",
					reply.id
				)
			)
			.await;
			if !tracked {
				run(
					&db,
					&format!(
						"DELETE FROM support_tracked_issues WHERE ticket_id = '{id}'"
					)
				)
				.await;
			}
			let filed = async || {
				tickets::auto_resolve(
					&db,
					load(&db, id).await,
					SupportResolution::BugFiled,
					None,
					None,
					"issue_filed",
					false
				)
				.await
				.expect("test step")
			};
			let kept = filed().await.expect_err("kept");
			assert_eq!(kept.ticket.status, SupportTicketStatus::Open);
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'pending' WHERE id = '{id}'; \
					 UPDATE support_tracked_issues SET state = 'waiting_player', \
					 resolution = NULL, done_at = NULL WHERE ticket_id = '{id}'"
				)
			)
			.await;
			let kept = no_reply(&db, id).await.expect_err("kept");
			assert_eq!(kept.ticket.status, SupportTicketStatus::Open);
			assert_eq!(
				unfinished(&db, id)
					.await
					.expect("test step")
					.not_done
					.len(),
				usize::from(tracked)
			);
			run(
				&db,
				&format!(
					"UPDATE support_tracked_issues SET state = 'done', resolution = \
					 'answered', done_at = now() WHERE ticket_id = '{id}'; UPDATE \
					 support_messages SET delivery = 'sent', internal = false, \
					 draft_state = 'sent' WHERE id = {}",
					reply.id
				)
			)
			.await;
			filed().await.expect("resolved");
		}
	}

	#[tokio::test]
	async fn a_helper_reply_leaves_a_ticket_open_while_the_agents_reply_waits() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		let staff = staff(&db).await;
		for (waiting, after) in [
			("delivery = 'held'", SupportTicketStatus::Open),
			(
				"internal = true, draft_state = 'pending'",
				SupportTicketStatus::Open
			),
			("delivery = 'dropped'", SupportTicketStatus::Pending)
		] {
			let id = ticket(&db, contact, None).await;
			let reply = messages::insert(&db, &cipher, NewMessage {
				ticket_id: id,
				author_kind: Some(SupportAuthorKind::Agent),
				content: "Here is the fix",
				..Default::default()
			})
			.await
			.expect("test step");
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET status = 'open' WHERE id = '{id}'; \
					 UPDATE support_messages SET {waiting} WHERE id = {}",
					reply.id
				)
			)
			.await;
			let sent = send_reply(&db, &cipher, load(&db, id).await, Reply {
				author_kind: SupportAuthorKind::Staff,
				author_user_id: Some(staff),
				card: None,
				content: "Hi",
				macro_id: None,
				article_id: None,
				agent_run_id: None,
				keep_status: false,
				offers_fix: false,
				files_ask: None
			})
			.await
			.expect("test step");
			assert_eq!(sent.ticket.status, after);
		}
	}

	#[tokio::test]
	async fn closing_finishes_tracked_issues_with_the_picked_resolution() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let id = ticket(&db, contact(&db).await, None).await;
		run(
			&db,
			&format!(
				"INSERT INTO support_tracked_issues (ticket_id, key) VALUES ('{id}', \
				 'crash')"
			)
		)
		.await;
		let picked = Some((SupportResolution::Fixed, None));
		let (closed, _) =
			tickets::close(&db, load(&db, id).await, picked, None, "staff")
				.await
				.expect("test step");
		assert_eq!(closed.status, SupportTicketStatus::Closed);
		assert_eq!(closed.resolution, Some(SupportResolution::Fixed));
		assert!(closed.resolved_at.is_some());
		let listed = of_ticket(&db, &cipher, id).await.expect("test step");
		assert_eq!(listed[0].state, TrackedState::Done);
		assert_eq!(listed[0].resolution, Some(SupportResolution::Fixed));
	}

	#[tokio::test]
	async fn only_the_reply_the_ticket_waits_on_counts_as_taken_by_discord() {
		let Some(db) = scratch().await else {
			return;
		};
		let cipher = cipher();
		let contact = contact(&db).await;
		for (status, error, wrote, seen) in [
			("failed", "cannot_dm", false, false),
			("failed", "cannot_dm", true, true),
			("failed", "resent", false, false),
			("sent", "", false, false)
		] {
			let id = ticket(&db, contact, None).await;
			let mut sent = Vec::new();
			for (author, minutes) in [
				(SupportAuthorKind::Agent, 3),
				(SupportAuthorKind::Contact, if wrote { 2 } else { 4 }),
				(SupportAuthorKind::Auto, 1)
			] {
				let at = Utc::now() - TimeDelta::minutes(minutes);
				let message = messages::insert(&db, &cipher, NewMessage {
					ticket_id: id,
					author_kind: Some(author),
					content: "hi",
					created_at: Some(at.fixed_offset()),
					..Default::default()
				})
				.await
				.expect("test step");
				sent.push(message.id);
			}
			let [reply, _, notice] = sent[..] else {
				panic!("three messages");
			};
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET last_reply_at = (SELECT created_at FROM \
					 support_messages WHERE id = {reply}) WHERE id = '{id}'; INSERT \
					 INTO support_deliveries (id, discord_user_id, kind, payload, \
					 message_id, ticket_id, status, last_error) VALUES \
					 (gen_random_uuid(), 'x', 'deliver', '{{}}', {reply}, '{id}', \
					 '{status}', NULLIF('{error}', '')), (gen_random_uuid(), 'x', \
					 'deliver', '{{}}', {notice}, '{id}', 'sent', NULL)"
				)
			)
			.await;
			let taken = async |message: i64| {
				tickets::discord_took(&db, id, message)
					.await
					.expect("test step");
				load(&db, id).await.player_seen_at.is_some()
			};
			assert_eq!(taken(notice).await, seen);
			if !wrote {
				assert_eq!(taken(reply).await, error != "cannot_dm");
			}
		}
	}

	#[tokio::test]
	async fn relinking_an_issue_does_not_bring_back_its_tracked_wait() {
		let Some(db) = scratch().await else {
			return;
		};
		let id = ticket(&db, contact(&db).await, None).await;
		let project = project(&db).await;
		let issue = Uuid::new_v4();
		let link = format!(
			"INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES ('{id}', \
			 '{issue}')"
		);
		run(
			&db,
			&format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{issue}', \
				 'test/{issue}', 'Crash', 'open'); {link}; INSERT INTO \
				 support_tracked_issues (ticket_id, key, state, snooze_release, \
				 issue_id) VALUES ('{id}', 'crash', 'waiting_release', '{}', '{issue}')",
				release(project).stored()
			)
		)
		.await;
		let waits = async |issue: Option<Uuid>| {
			release_waits(&db, project, issue)
				.await
				.expect("test step")
				.len()
		};
		assert_eq!(waits(Some(issue)).await, 1);
		clear_issue(&db, id, issue).await.expect("test step");
		run(
			&db,
			&format!(
				"DELETE FROM support_ticket_issues WHERE ticket_id = '{id}'; {link}"
			)
		)
		.await;
		assert_eq!(waits(Some(issue)).await, 0);
		assert_eq!(waits(None).await, 1);
	}
}
