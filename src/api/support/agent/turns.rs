use std::time::Duration;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportTicketStatus,
		SupportTurnOutcome
	},
	support_agent_turns,
	support_contacts,
	support_events,
	support_messages,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	JoinType,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	QueryTrait,
	RelationTrait,
	Set,
	Statement,
	TransactionTrait,
	Value,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		mcp::audit::action_via,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				TurnPath,
				assign::{CATEGORY_PICK_VIA, INTAKE_VIA, SWITCHED_ON_VIA},
				canary,
				fanout,
				filing,
				handoff::{self, Handoff, Outcome, hand_off},
				pacing::{self, Pick},
				requests,
				require_on,
				tickets::sent_by_staff,
				tracked,
				triage::{self, covered_since},
				whisper
			},
			alerts,
			contacts,
			discord,
			escalation,
			events,
			fix_wait::WAITING_FIX,
			guardrails::{self, HUMAN, HUMAN_ONLY, SELF_HARM},
			held,
			incidents,
			messages,
			player::{announce_solved, announce_ticket},
			realtime,
			requests as ticket_requests,
			screening::{self, OnFlag, SCREENED},
			settings::{AgentMode, SupportAgentSettings},
			solve_check::{self, By, Choice, Solved},
			staff::access::APPEAL,
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::MessageCipher
};

const MAX_LABEL: usize = 100;
const DATA_LOSS: &str = "data_loss";
/// Marks the one turn the agent gets to answer the first request for a person.
const PERSON_REQUEST: &str = "person_request";
const REOPEN_LIMIT: i64 = 2;
const REPEAT_LIMIT: i64 = 3;
const REPEAT_DAYS: i64 = 7;
const HOURLY_RETRY: Duration = Duration::from_secs(60);
const SELF_HARM_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const OWNERSHIP_EVENTS: [&str; 8] = [
	"claim",
	"release",
	"auto_release",
	"away_release",
	"assign",
	"takeover",
	"handoff",
	"hand_back"
];

pub(super) fn paused(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	ticket.agent_paused_until.is_some_and(|until| until > now)
}

pub(super) fn may_act(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	if ticket.status == SupportTicketStatus::Closed {
		return false;
	}
	if ticket.assignment == Some(SupportAssignment::Agent) {
		return !paused(ticket, now);
	}
	ticket.solve_check.is_some() || ticket.info_gathering_since.is_some()
}

/// Like [`may_act`], and also lets a filing turn or a whisper turn read the
/// ticket.
pub(super) fn may_read(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	may_act(ticket, now) || filing::offered(ticket) || whisper::offered(ticket)
}

pub(super) fn not_actionable(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> SupportError {
	if ticket.status == SupportTicketStatus::Closed {
		SupportError::conflict("closed", "This ticket is closed")
	} else if ticket.assignment == Some(SupportAssignment::Agent) && paused(ticket, now) {
		SupportError::conflict("paused", "Staff paused the agent on this ticket")
	} else {
		SupportError::conflict("not_agent_owned", "The agent doesn't own this ticket")
	}
}

fn startable(
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> SupportResult<()> {
	if !may_act(ticket, now) && !filing::offered(ticket) {
		return Err(not_actionable(ticket, now));
	}
	if ticket.greeting_hold_at.is_some() {
		return Err(SupportError::conflict(
			"greeting_hold",
			"The player hasn't described the problem yet"
		));
	}
	Ok(())
}

pub(in crate::api) fn live(
	turn: &support_agent_turns::Model,
	now: DateTime<FixedOffset>,
	agent: &SupportAgentSettings
) -> bool {
	let lock =
		TimeDelta::seconds(i64::try_from(agent.turn_lock_secs).unwrap_or(i64::MAX));
	turn.ended_at.is_none() && turn.started_at + lock > now
}

pub(super) fn stale() -> SupportError {
	SupportError::conflict("turn_stale", "This turn no longer holds the ticket")
}

pub(super) fn gathering_only() -> SupportError {
	SupportError::conflict(
		"gathering_only",
		"Only replies, requests and notes are allowed while gathering info"
	)
}

pub(super) async fn lock_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	let peek = tickets::by_id(db, id)
		.await?
		.ok_or(SupportError::NotFound)?;
	contacts::lock(db, peek.contact_id).await?;
	SupportTickets::find_by_id(id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::Unavailable)
}

pub(super) struct Held {
	pub(super) ticket: support_tickets::Model,
	pub(super) turn: support_agent_turns::Model
}

async fn owner_changed_since(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>
) -> Result<bool, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.is_in(OWNERSHIP_EVENTS))
		.filter(support_events::Column::CreatedAt.gt(since))
		.count(db)
		.await?
		> 0)
}

/// Locks the ticket for a write that isn't allowed in a filing turn.
pub(super) async fn hold_turn(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<Held> {
	let held = hold_filing(db, settings, ticket_id, turn_id).await?;
	if held.turn.filing {
		return Err(filing::filing_only());
	}
	Ok(held)
}

/// Locks the ticket for a write that a filing turn may make too.
pub(super) async fn hold_filing(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<Held> {
	let held = hold_any(db, settings, ticket_id, turn_id).await?;
	if held.turn.whisper {
		return Err(whisper::whisper_only());
	}
	Ok(held)
}

/// Locks the ticket for what every turn may do, even one that only answers a
/// whisper. Nothing held this way may reach the player or change the ticket.
pub(super) async fn hold_any(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<Held> {
	let ticket = lock_ticket(db, ticket_id).await?;
	require_on(settings, &ticket)?;
	let now = Utc::now().fixed_offset();
	let turn = SupportAgentTurns::find_by_id(turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(db)
		.await?
		.filter(|turn| live(turn, now, &settings.support_agent))
		.ok_or_else(stale)?;
	let lost = if turn.whisper {
		turn.answer_id.is_some() || !whisper::offered(&ticket)
	} else if turn.filing {
		!filing::offered(&ticket)
	} else {
		!may_act(&ticket, now)
			|| owner_changed_since(db, ticket.id, turn.started_at).await?
			|| (ticket.assignment == Some(SupportAssignment::Agent)
				&& triage::staff_replied_since(db, ticket.id, turn.started_at).await?)
	};
	if lost {
		return Err(stale());
	}
	Ok(Held { ticket, turn })
}

pub(super) async fn hold(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket_id: Uuid,
	turn_id: Uuid
) -> SupportResult<support_tickets::Model> {
	Ok(hold_turn(db, settings, ticket_id, turn_id).await?.ticket)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TurnBudget {
	pub(super) tokens: u64,
	pub(super) log_bytes: u64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TurnStarted {
	pub(super) turn_id: Uuid,
	pub(super) key_ref: Option<String>,
	pub(super) models: Vec<&'static str>,
	pub(super) pacing_step: u8,
	pub(super) budget: TurnBudget,
	pub(super) link_approval_timeout_secs: u64,
	pub(super) prompt_version: Option<String>,
	pub(super) model: Option<String>,
	pub(super) canary: bool
}

pub(super) fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportAgentTurn")
		.summary("Start a turn on a ticket")
		.description(
			"Takes the ticket's turn lock and answers what the turn may use: `key_ref` \
			 (the key pool entry to call with, null when no pool is set), `models` (no \
			 `opus` from pacing step 1), `pacing_step`, the token and log byte `budget` \
			 left, and `link_approval_timeout_secs` for the prompt (from \
			 `support_agent.link_approval_timeout_secs`). `prompt_version` and `model` \
			 are what the turn runs: the canary's for a contact in a running canary \
			 (`canary: true`), else `support_agent.live_prompt_version` and \
			 `live_model`, `null` meaning the agent's own default. Starting a turn \
			 drops a reply still held for link approval and supersedes a pending draft. \
			 A reply whose link wasn't approved stays held until this turn's reply \
			 replaces it, unless the player wrote again. An unanswered whisper from \
			 staff buys one turn with a full turn `budget` when the ticket's budget is \
			 used up. One turn runs per ticket at a time: `409 turn_running` while \
			 another holds the lock, which expires after \
			 `support_agent.turn_lock_secs`. `503 agent_paused` at pacing's hard stop \
			 or with the key pool exhausted: the ticket goes to a person, or a Solved \
			 check resolves with the player's choice. `409 handed_off` when the backend \
			 handed the ticket to a person instead (a cap, the budget, a request for a \
			 person, human-only work, failed turns, a screening flag or cutoff). A \
			 first plain request for a person doesn't hand off when the agent has sent \
			 the player nothing yet: the turn starts with `asked_for_person: true` on \
			 the ticket, and the ticket goes to a person when the turn ends without a \
			 reply. A bug or crash ticket that went to staff before its bug was filed \
			 starts a turn with `filing_only: true`: it can only file or link the issue \
			 and write notes and findings, and every other write answers `409 \
			 filing_only`. `whisper=true` starts the turn that answers a staff whisper \
			 on a ticket the agent doesn't own (`answer_whisper` in the work list and \
			 the event stream), with `whisper_only: true` on the ticket: it can look \
			 things up and post one answer with `support_agent_note`, and every other \
			 write answers `409 whisper_only`. Nothing about the ticket changes and the \
			 player sees nothing. It never hands off or resolves the ticket: at a stop, \
			 a cap or a key pool with no credit the whisper keeps waiting, and when the \
			 player is cut off, the ticket is human-only work or 3 turns didn't answer, \
			 an internal note tells staff and the start answers `409 not_agent_owned`. \
			 The note also comes when an hour passes without an answer. The backend \
			 screens the ticket's player text first: when the classifier can't answer, \
			 no turn starts and the start answers `503 screening_unavailable`; retry it \
			 later. The watchdog hands the ticket to a person if screening stays down. \
			 `429 hourly_cap` while the hourly turn cap is reached, and for \
			 Discord-only contacts past its linked-first share. `409 not_agent_owned`, \
			 `409 paused`, `409 closed`, `409 greeting_hold` while a greeting-only \
			 ticket waits for the player's next message, `403` when the ticket's mode \
			 is `off`."
		)
		.tag("support-agent")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
	Paused,
	Screened,
	HandOff(&'static str)
}

impl Stop {
	fn reason(self) -> &'static str {
		match self {
			Self::Paused => "agent_paused",
			Self::Screened => "screened",
			Self::HandOff(reason) => reason
		}
	}
}

async fn ticket_usage(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<(u64, u64), DbErr> {
	let used: Option<(i64, i64)> = SupportAgentTurns::find()
		.select_only()
		.column_as(Expr::cust("COALESCE(SUM(tokens_in), 0)::bigint"), "tokens")
		.column_as(Expr::cust("COALESCE(SUM(log_bytes), 0)::bigint"), "bytes")
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::Filing.eq(false))
		.into_tuple()
		.one(db)
		.await?;
	let (tokens, bytes) = used.unwrap_or((0, 0));
	Ok((
		u64::try_from(tokens).unwrap_or(0),
		u64::try_from(bytes).unwrap_or(0)
	))
}

struct AgentStint {
	since: DateTime<FixedOffset>,
	intake: bool,
	/// Nobody read the earlier messages before the agent got the ticket.
	unread: bool
}

async fn agent_stint(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<AgentStint, DbErr> {
	let given = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.is_in(["hand_back", "assign"]))
		.filter(Expr::cust("support_events.data->>'to' = 'agent'"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?;
	Ok(match given {
		Some(event) => {
			let via = action_via(&event.data).filter(|_| event.kind == "assign");
			let intake = matches!(via, Some(INTAKE_VIA | CATEGORY_PICK_VIA));
			AgentStint {
				since: event.created_at,
				intake,
				unread: intake || via == Some(SWITCHED_ON_VIA)
			}
		}
		None => AgentStint {
			since: ticket.created_at,
			intake: true,
			unread: true
		}
	})
}

async fn failed_twice(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	fanout::failed_twice(db, ticket.id, (!stint.intake).then_some(stint.since)).await
}

async fn last_reopen(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("status"))
		.filter(Expr::cust("support_events.data->>'from' = 'resolved'"))
		.filter(Expr::cust("support_events.data->>'to' <> 'resolved'"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.map(|event| event.created_at))
}

async fn paused_ownership(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	since: DateTime<FixedOffset>,
	now: DateTime<FixedOffset>
) -> Result<TimeDelta, DbErr> {
	let rows = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(
			support_events::Column::Kind.is_in([
				escalation::EVENT_KIND,
				incidents::EVENT_KIND,
				"status"
			])
		)
		.order_by_asc(support_events::Column::Id)
		.all(db)
		.await?;
	let mut escalated = false;
	let mut in_incident = false;
	let mut waiting_fix = false;
	let mut paused_from: Option<DateTime<FixedOffset>> = None;
	let mut total = TimeDelta::zero();
	for event in rows {
		let action = event.data.get("action").and_then(|action| action.as_str());
		match (event.kind.as_str(), action) {
			(escalation::EVENT_KIND, Some("escalate")) => escalated = true,
			(escalation::EVENT_KIND, Some("cleared")) => escalated = false,
			(incidents::EVENT_KIND, Some(incidents::JOIN)) => in_incident = true,
			(incidents::EVENT_KIND, Some(incidents::DETACH)) => in_incident = false,
			("status", _) => waiting_fix = event.data["reason"] == WAITING_FIX,
			_ => continue
		}
		match (escalated || in_incident || waiting_fix, paused_from) {
			(true, None) => paused_from = Some(event.created_at),
			(false, Some(from)) => {
				let start = from.max(since);
				let end = event.created_at.max(since);
				total += end - start;
				paused_from = None;
			}
			_ => {}
		}
	}
	if let Some(from) = paused_from {
		total += now - from.max(since);
	}
	Ok(total)
}

async fn uncovered_contact_texts(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model
) -> SupportResult<Vec<(DateTime<FixedOffset>, String)>> {
	let ticket_id = ticket.id;
	let mut select = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null());
	if let Some(since) = covered_since(db, ticket_id).await? {
		select = select.filter(support_messages::Column::CreatedAt.gt(since));
	}
	let stint = agent_stint(db, ticket).await?;
	if !stint.unread {
		select = select.filter(support_messages::Column::CreatedAt.gt(stint.since));
	}
	let mut texts = Vec::new();
	for row in select.all(db).await? {
		// One unreadable message must not keep the ticket from reaching a person.
		match cipher.decrypt(&row.content) {
			Ok(text) => texts.push((row.created_at, text)),
			Err(error) => {
				tracing::warn!(%error, message_id = row.id, "couldn't read a player message");
			}
		}
	}
	Ok(texts)
}

/// Hands a ticket with an unanswered self-harm message to a person. Runs before
/// screening, the caps and the pause, so none of them can delay the crisis help.
async fn stop_for_self_harm(
	state: &ApiState,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket_id: Uuid
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, ticket_id).await?;
	require_on(settings, &ticket)?;
	startable(&ticket, Utc::now().fixed_offset())?;
	if ticket.assignment != Some(SupportAssignment::Agent)
		&& ticket.info_gathering_since.is_none()
	{
		return Ok(false);
	}
	if asks_for_person(&txn, cipher, &settings.support_agent, &ticket).await?
		!= Some(SELF_HARM)
	{
		return Ok(false);
	}
	let outcome = hand_off(&txn, cipher, &settings.support_agent, ticket, Handoff {
		reason: SELF_HARM,
		note: None,
		run_id: None,
		turn_id: None,
		extra: json!({ "by": "backend" })
	})
	.await?;
	txn.commit().await?;
	handoff::after(state, &outcome).await;
	Ok(true)
}

/// Runs [`stop_for_self_harm`] on tickets with a recent player message, so the crisis
/// help doesn't wait for an agent that is busy, out of budget or offline.
async fn sweep_self_harm(state: &ApiState) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(support_tickets::Column::GreetingHoldAt.is_null())
		.filter(Expr::cust(
			"(support_tickets.assignment = 'agent' OR support_tickets.info_gathering_since \
			 IS NOT NULL)"
		))
		.filter(Expr::cust(
			"EXISTS (SELECT 1 FROM support_messages m WHERE m.ticket_id = \
			 support_tickets.id AND m.author_kind = 'contact' AND NOT m.internal AND NOT \
			 m.awaiting_choice AND m.deleted_at IS NULL AND m.created_at > now() - \
			 INTERVAL '10 minutes')"
		))
		.all(&state.database)
		.await?;
	for ticket in tickets {
		// Looks before it locks, so a slow upload on one ticket can't hold up the others.
		let agent = &settings.support_agent;
		let checked = match asks_for_person(&state.database, cipher, agent, &ticket).await
		{
			Ok(Some(SELF_HARM)) =>
				stop_for_self_harm(state, cipher, &settings, ticket.id).await,
			Ok(_) => continue,
			Err(error) => Err(error)
		};
		if let Err(error) = checked {
			// Expected when the agent is off or paused on the ticket.
			tracing::debug!(%error, ticket_id = %ticket.id, "skipped the self-harm check");
		}
	}
	Ok(())
}

/// Has its own task, since the screening worker can be stuck on slow model calls.
pub(in crate::api) fn spawn_self_harm_worker(state: ApiState) {
	tokio::spawn(async move {
		loop {
			tokio::time::sleep(SELF_HARM_INTERVAL).await;
			if state.support_runtime.cipher().is_err() {
				continue;
			}
			if let Err(error) = sweep_self_harm(&state).await {
				tracing::warn!(%error, "the self-harm sweep failed");
			}
		}
	});
}

pub(in crate::api) async fn asks_for_person(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<Option<&'static str>> {
	Ok(person_ask(db, cipher, agent, ticket)
		.await?
		.map(|ask| ask.reason))
}

struct PersonAsk {
	reason: &'static str,
	last_at: DateTime<FixedOffset>
}

/// The most serious reason in the player's unanswered messages, and when they
/// last gave it.
async fn person_ask(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<Option<PersonAsk>> {
	let texts = uncovered_contact_texts(db, cipher, ticket).await?;
	let appeal = texts
		.iter()
		.any(|(_, text)| guardrails::mentions_appeal(text, agent));
	// Outside Appeal, Urchin context the agent already answered doesn't carry over
	// to a new appeal.
	let recent = ticket.category.as_deref() == Some(APPEAL) || {
		let said: Vec<&str> = texts.iter().map(|(_, text)| text.as_str()).collect();
		guardrails::about_urchin(&said.join("\n"))
	};
	let urchin = appeal && recent && about_urchin(db, cipher, ticket).await?;
	let asks: Vec<PersonAsk> = texts
		.iter()
		.filter_map(|(at, text)| {
			guardrails::person_reason(text, agent, urchin).map(|reason| PersonAsk {
				reason,
				last_at: *at
			})
		})
		.collect();
	Ok(asks.into_iter().max_by_key(|ask| {
		let rank = match ask.reason {
			SELF_HARM => 2,
			HUMAN_ONLY => 1,
			_ => 0
		};
		(rank, ask.last_at)
	}))
}

/// Whether the player wrote something since the agent's last turn that keeps the
/// agent off the ticket, even for filing its bug.
pub(super) async fn keeps_agent_off(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<bool> {
	Ok(asks_for_person(db, cipher, agent, ticket)
		.await?
		.is_some_and(|reason| reason != HUMAN))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
	/// Nothing was sent to the player yet, so the agent may answer this one.
	First,
	/// Part of the burst the agent's first reply already answered.
	Answered,
	Due
}

async fn request_turn(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<support_events::Model>, DbErr> {
	SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(PERSON_REQUEST))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await
}

async fn first_reply_at(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.order_by_asc(support_messages::Column::Id)
		.one(db)
		.await?
		.map(|reply| reply.created_at))
}

async fn person_request(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	last_at: DateTime<FixedOffset>
) -> Result<Request, DbErr> {
	if ticket.assignment != Some(SupportAssignment::Agent)
		|| agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
			!= AgentMode::Send
	{
		return Ok(Request::Due);
	}
	let replied = first_reply_at(db, ticket.id).await?;
	if request_turn(db, ticket.id).await?.is_some() {
		return Ok(if replied.is_some_and(|at| last_at <= at) {
			Request::Answered
		} else {
			Request::Due
		});
	}
	let handed_before = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("handoff"))
		.count(db)
		.await?
		> 0;
	Ok(if replied.is_none() && !handed_before {
		Request::First
	} else {
		Request::Due
	})
}

/// Why the player's messages send the ticket to a person now, and whether they
/// are a first request the agent may answer instead.
async fn person_stop(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<(Option<&'static str>, bool)> {
	let Some(ask) = person_ask(db, cipher, agent, ticket).await? else {
		return Ok((None, false));
	};
	if ask.reason != HUMAN {
		return Ok((Some(ask.reason), false));
	}
	Ok(
		match person_request(db, agent, ticket, ask.last_at).await? {
			Request::First => (None, true),
			Request::Answered => (None, false),
			Request::Due => (Some(HUMAN), false)
		}
	)
}

/// Whether `turn_id` was given to the agent to answer the first request for a
/// person and the player hasn't seen a reply yet.
async fn owes_request(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	turn_id: Uuid
) -> Result<bool, DbErr> {
	Ok(ticket.assignment == Some(SupportAssignment::Agent)
		&& request_turn(db, ticket.id)
			.await?
			.is_some_and(|event| event.data["turn_id"] == json!(turn_id))
		&& first_reply_at(db, ticket.id).await?.is_none())
}

pub(super) async fn running(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<support_agent_turns::Model>, DbErr> {
	SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::EndedAt.is_null())
		.one(db)
		.await
}

/// A filing turn that lost the ticket, or an answer to staff, must not keep the
/// player waiting.
fn moot(
	open: &support_agent_turns::Model,
	ticket: &support_tickets::Model,
	now: DateTime<FixedOffset>
) -> bool {
	if open.whisper {
		may_act(ticket, now)
	} else {
		open.filing && !filing::offered(ticket)
	}
}

/// Ends a turn whose agent is gone.
pub(super) async fn expire(
	db: &impl ConnectionTrait,
	turn: support_agent_turns::Model,
	now: DateTime<FixedOffset>
) -> Result<support_agent_turns::Model, DbErr> {
	let mut active: support_agent_turns::ActiveModel = turn.into();
	active.ended_at = Set(Some(now));
	active.outcome = Set(Some(SupportTurnOutcome::Error));
	active.failed = Set(true);
	active.update(db).await
}

/// Whether the turn running on the ticket still owes that answer.
pub(super) async fn answers_request(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	match running(db, ticket.id).await? {
		Some(turn) => owes_request(db, ticket, turn.id).await,
		None => Ok(false)
	}
}

/// How many replies the player got from the agent since the last reopen, once there
/// are enough that the agent has to judge whether going on helps. Only on its own
/// tickets, since it can't hand off any other.
pub(super) async fn reply_check_in(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<Option<u64>, DbErr> {
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Ok(None);
	}
	let reopened = last_reopen(db, ticket.id).await?;
	let replies = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.apply_if(reopened, |replies, since| {
			replies.filter(support_messages::Column::CreatedAt.gt(since))
		})
		.count(db)
		.await?;
	Ok((replies >= u64::from(agent.caps.replies_per_ticket)).then_some(replies))
}

pub(super) async fn over_caps(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	now: DateTime<Utc>
) -> SupportResult<Option<&'static str>> {
	let caps = &agent.caps;
	if ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.status != SupportTicketStatus::Resolved
		&& ticket.escalated_at.is_none()
		&& ticket.incident_id.is_none()
	{
		let given = agent_stint(db, ticket).await?.since;
		let since = last_reopen(db, ticket.id)
			.await?
			.map_or(given, |reopened| reopened.max(given));
		let paused = paused_ownership(db, ticket.id, since, now.fixed_offset()).await?;
		if now.fixed_offset() - since - paused
			> TimeDelta::days(i64::from(caps.ownership_days))
		{
			return Ok(Some("cap"));
		}
	}
	let contact_turns = SupportAgentTurns::find()
		.join(
			JoinType::InnerJoin,
			support_agent_turns::Relation::SupportTickets.def()
		)
		.filter(support_tickets::Column::ContactId.eq(ticket.contact_id))
		.filter(support_agent_turns::Column::Filing.eq(false))
		.filter(
			support_agent_turns::Column::StartedAt
				.gt((now - TimeDelta::days(1)).fixed_offset())
		)
		.count(db)
		.await?;
	if contact_turns >= u64::from(caps.turns_per_contact_per_day) {
		return Ok(Some("cap"));
	}
	let (tokens, bytes) = ticket_usage(db, ticket.id).await?;
	if (tokens >= agent.budget.ticket_input_tokens
		|| bytes >= agent.budget.ticket_log_bytes)
		&& !staff_whispered(db, ticket, now.fixed_offset()).await?
	{
		return Ok(Some("budget"));
	}
	Ok(None)
}

/// Whether staff whispered to the agent between the last turn before
/// `started_at` and `started_at`. Such a turn runs even with the ticket's
/// budget used up. Failed turns count as the last one too, so one whisper pays
/// for one turn.
pub(super) async fn staff_whispered(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	started_at: DateTime<FixedOffset>
) -> SupportResult<bool> {
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Ok(false);
	}
	let last = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::StartedAt.lt(started_at))
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.one(db)
		.await?
		.map(|turn| turn.started_at);
	let whispers = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::ToAgent.eq(true))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.lte(started_at))
		.apply_if(last, |whispers, last| {
			whispers.filter(support_messages::Column::CreatedAt.gt(last))
		})
		.all(db)
		.await?;
	for whisper in &whispers {
		if sent_by_staff(db, whisper).await? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Staff can't handle Urchin appeals, so the category doesn't keep the agent off
/// those.
pub(super) async fn category_needs_person(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<bool> {
	let category = ticket.category.as_deref();
	if !guardrails::human_only_category(category, agent) {
		return Ok(false);
	}
	Ok(category != Some(APPEAL) || !about_urchin(db, cipher, ticket).await?)
}

/// Whether everything the player wrote is about Urchin. A message that can't be
/// read counts as not, so the ticket goes to staff.
async fn about_urchin(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model
) -> SupportResult<bool> {
	let rows = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.all(db)
		.await?;
	let mut said = String::new();
	for row in rows {
		let Ok(text) = cipher.decrypt(&row.content) else {
			return Ok(false);
		};
		said.push_str(&text);
		said.push('\n');
	}
	Ok(guardrails::about_urchin(&said))
}

#[expect(clippy::too_many_arguments, reason = "everything that can stop a turn")]
async fn stop_for(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model,
	pick: &Pick,
	person: Option<&'static str>,
	now: DateTime<Utc>
) -> SupportResult<Option<Stop>> {
	if contact
		.agent_cutoff_until
		.is_some_and(|until| until > now.fixed_offset())
	{
		return Ok(Some(Stop::Screened));
	}
	if pacing::step() >= 3 || matches!(pick, Pick::Exhausted) {
		return Ok(Some(Stop::Paused));
	}
	let checking_only = ticket.assignment != Some(SupportAssignment::Agent)
		&& ticket.info_gathering_since.is_none();
	if checking_only {
		return Ok(None);
	}
	if let Some(reason) = person {
		return Ok(Some(Stop::HandOff(reason)));
	}
	if category_needs_person(db, cipher, agent, ticket).await? {
		return Ok(Some(Stop::HandOff(HUMAN_ONLY)));
	}
	if ticket.assignment == Some(SupportAssignment::Agent) {
		if replied_after_not_support(db, ticket).await? {
			return Ok(Some(Stop::HandOff(HUMAN_ONLY)));
		}
		if let Some(reason) = repeat_contact(db, ticket).await? {
			return Ok(Some(Stop::HandOff(reason)));
		}
		if data_loss_answered(db, ticket.id).await? {
			return Ok(Some(Stop::HandOff(DATA_LOSS)));
		}
	}
	Ok(over_caps(db, agent, ticket, now).await?.map(Stop::HandOff))
}

#[derive(Debug, FromQueryResult)]
struct Count {
	count: i64
}

const REOPENS_SQL: &str =
	"SELECT count(*) AS count FROM support_events e WHERE e.ticket_id = $1 AND e.kind = \
	 'status' AND e.data->>'from' = 'resolved' AND e.data->>'to' = 'open' AND \
	 e.created_at > $2 AND (SELECT r.data->>'reason' FROM support_events r WHERE \
	 r.ticket_id = e.ticket_id AND r.kind = 'status' AND r.data->>'to' = 'resolved' AND \
	 r.data->>'from' IS DISTINCT FROM 'resolved' AND r.id < e.id ORDER BY r.id DESC \
	 LIMIT 1) = 'agent'";

const NOT_SUPPORT_REPLIES_SQL: &str =
	"SELECT count(*) AS count FROM support_events WHERE ticket_id = $1 AND kind = \
	 'status' AND data->>'from' = 'resolved' AND data->>'to' = 'open' AND \
	 data->>'resolution' = 'not_support' AND data->>'reason' IN ('contact_reply', \
	 'same_problem', 'link') AND created_at > $2";

const REPEATS_SQL: &str = "SELECT count(*) AS count FROM support_tickets WHERE \
                           contact_id = $1 AND category = $2 AND created_at <= $3 AND \
                           created_at > $4 AND COALESCE(project_ids[1]::text, '') = $5";

async fn count(
	db: &impl ConnectionTrait,
	sql: &str,
	values: Vec<Value>
) -> Result<i64, DbErr> {
	Ok(Count::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		sql,
		values
	))
	.one(db)
	.await?
	.map_or(0, |row| row.count))
}

async fn replied_after_not_support(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	Ok(count(db, NOT_SUPPORT_REPLIES_SQL, vec![
		ticket.id.into(),
		stint.since.into(),
	])
	.await? > 0)
}

async fn repeat_contact(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<&'static str>, DbErr> {
	let stint = agent_stint(db, ticket).await?;
	let reopens =
		count(db, REOPENS_SQL, vec![ticket.id.into(), stint.since.into()]).await?;
	if reopens >= REOPEN_LIMIT {
		return Ok(Some("reopened_twice"));
	}
	let Some(category) = ticket.category.clone() else {
		return Ok(None);
	};
	if !stint.unread {
		return Ok(None);
	}
	let project = ticket
		.project_ids
		.first()
		.map(Uuid::to_string)
		.unwrap_or_default();
	let repeats = count(db, REPEATS_SQL, vec![
		ticket.contact_id.into(),
		category.into(),
		ticket.created_at.into(),
		(ticket.created_at - TimeDelta::days(REPEAT_DAYS)).into(),
		project.into(),
	])
	.await?;
	Ok((repeats >= REPEAT_LIMIT).then_some("repeat_tickets"))
}

/// Why a ticket the agent already owns needs a person now that its category or
/// project changed. `first` is whether it had no category before.
pub(in crate::api) async fn category_stop(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	first: bool
) -> SupportResult<Option<&'static str>> {
	let waits =
		ticket.greeting_hold_at.is_some() && ticket.category.as_deref() == Some(APPEAL);
	if !waits && category_needs_person(db, cipher, agent, ticket).await? {
		return Ok(Some(HUMAN_ONLY));
	}
	if let Some(reason) = repeat_contact(db, ticket).await? {
		return Ok(Some(reason));
	}
	if first
		&& pacing::paces(ticket.category.as_deref())
		&& agent_stint(db, ticket).await?.intake {
		return Ok(Some("pacing"));
	}
	Ok(None)
}

async fn data_loss_state(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<bool>, DbErr> {
	let Some(marked) = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(DATA_LOSS))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	let answered = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.filter(support_messages::Column::CreatedAt.gt(marked.created_at))
		.count(db)
		.await?
		> 0;
	Ok(Some(answered))
}

async fn data_loss_answered(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(data_loss_state(db, ticket_id).await? == Some(true))
}

pub(super) async fn back_to_pending(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	started_at: DateTime<FixedOffset>
) -> Result<Option<support_tickets::Model>, DbErr> {
	if ticket.status != SupportTicketStatus::Open
		|| ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.solve_check.is_some()
	{
		return Ok(None);
	}
	let last = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("status"))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?;
	let reopened_by_reply = last.is_some_and(|event| {
		event.created_at <= started_at
			&& event.data["reason"] == "contact_reply"
			&& event.data["from"] == json!(SupportTicketStatus::Pending)
			&& event.data["to"] == json!(SupportTicketStatus::Open)
	});
	if !reopened_by_reply {
		return Ok(None);
	}
	let newer = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.gt(started_at))
		.count(db)
		.await?;
	if newer > 0 || tracked::unfinished(db, ticket.id).await?.owes_work() {
		return Ok(None);
	}
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Pending);
	active.pending_since = Set(Some(now));
	active.updated_at = Set(now);
	let moved = active.update(db).await?;
	events::write(
		db,
		moved.id,
		None,
		"status",
		json!({
			"from": SupportTicketStatus::Open,
			"to": SupportTicketStatus::Pending,
			"reason": "ack"
		})
	)
	.await?;
	Ok(Some(moved))
}

pub(super) async fn data_loss_pending(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(data_loss_state(db, ticket_id).await? == Some(false))
}

pub(super) async fn turn_at(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	at: DateTime<FixedOffset>
) -> Result<Option<Uuid>, DbErr> {
	Ok(SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::StartedAt.lte(at))
		.order_by_desc(support_agent_turns::Column::StartedAt)
		.one(db)
		.await?
		.map(|turn| turn.id))
}

pub(super) async fn data_loss_after_delivery(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	turn_id: Option<Uuid>
) -> SupportResult<Option<Outcome>> {
	let Some(turn_id) = turn_id else {
		return Ok(None);
	};
	if ticket.assignment != Some(SupportAssignment::Agent)
		|| ticket.status == SupportTicketStatus::Closed
		|| !data_loss_answered(db, ticket.id).await?
	{
		return Ok(None);
	}
	let succeeded = SupportAgentTurns::find_by_id(turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.one(db)
		.await?
		.is_some_and(|turn| turn.ended_at.is_some() && !turn.failed);
	if !succeeded {
		return Ok(None);
	}
	Ok(Some(
		hand_off(db, cipher, agent, ticket, Handoff {
			reason: DATA_LOSS,
			note: None,
			run_id: None,
			turn_id: Some(turn_id),
			extra: json!({ "by": "backend" })
		})
		.await?
	))
}

pub(super) async fn raise_priority(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	reason: &str
) -> Result<support_tickets::Model, DbErr> {
	if ticket.priority >= 1 {
		return Ok(ticket);
	}
	let from = ticket.priority;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.priority = Set(1);
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket_id,
		None,
		"priority",
		json!({ "from": from, "to": 1, "by": "backend", "reason": reason })
	)
	.await?;
	Ok(ticket)
}

async fn mark_data_loss(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model
) -> SupportResult<support_tickets::Model> {
	if ticket.assignment != Some(SupportAssignment::Agent) {
		return Ok(ticket);
	}
	let seen = uncovered_contact_texts(db, cipher, &ticket)
		.await?
		.iter()
		.any(|(_, text)| guardrails::data_loss(text, agent));
	if !seen {
		return Ok(ticket);
	}
	let marked = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(DATA_LOSS))
		.count(db)
		.await?
		> 0;
	if marked {
		return Ok(ticket);
	}
	let ticket = raise_priority(db, ticket, DATA_LOSS).await?;
	events::write(db, ticket.id, None, DATA_LOSS, json!({ "by": "backend" })).await?;
	Ok(ticket)
}

pub(super) enum Stopped {
	Handed(Box<Outcome>),
	Solved(Box<(Solved, Option<user::Model>)>)
}

pub(super) async fn apply_stop(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	contact: &support_contacts::Model,
	stop: Stop
) -> SupportResult<Stopped> {
	if matches!(stop, Stop::Paused | Stop::Screened)
		&& let Some(check) = solve_check::read(&ticket)
	{
		let choice: Choice = check.choice;
		let solved = solve_check::resolve_with(
			db,
			cipher,
			contact,
			ticket,
			None,
			choice,
			By::Unanswered,
			"solve_check_no_turn"
		)
		.await?;
		let user = match contact.user_id {
			Some(id) => User::find_by_id(id).one(db).await?,
			None => None
		};
		return Ok(Stopped::Solved(Box::new((solved, user))));
	}
	let outcome = hand_off(db, cipher, agent, ticket, Handoff {
		reason: stop.reason(),
		note: None,
		run_id: None,
		turn_id: None,
		extra: json!({ "by": "backend" })
	})
	.await?;
	Ok(Stopped::Handed(Box::new(outcome)))
}

pub(super) async fn after_stop(state: &ApiState, stopped: &Stopped) {
	match stopped {
		Stopped::Handed(outcome) => handoff::after(state, outcome).await,
		Stopped::Solved(solved) =>
			announce_solved(state, solved.1.as_ref(), &solved.0).await,
	}
}

fn handed_off(reason: &str) -> SupportError {
	SupportError::conflict(
		"handed_off",
		format!("The ticket went to a person ({reason})")
	)
}

pub(super) fn hourly_refused() -> SupportError {
	SupportError::refused(
		"hourly_cap",
		"The agent reached its hourly turn cap. Try again later.",
		Some(HOURLY_RETRY)
	)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct StartQuery {
	/// Start the turn that only answers a staff whisper.
	#[serde(default)]
	whisper: bool
}

pub(super) async fn start(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Query(query): Query<StartQuery>
) -> SupportResult<(StatusCode, Json<TurnStarted>)> {
	if query.whisper {
		let started = whisper::start(&state, caller.run_id, path.id).await?;
		return Ok((StatusCode::CREATED, Json(started)));
	}
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let peek = tickets::by_id(&state.database, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	require_on(&settings, &peek)?;
	startable(&peek, Utc::now().fixed_offset())?;
	if stop_for_self_harm(&state, cipher, &settings, path.id).await? {
		return Err(handed_off(SELF_HARM));
	}
	let caught_up = screening::catch_up(&state, path.id, OnFlag::Act).await?;
	if caught_up.handed {
		return Err(handed_off(SCREENED));
	}
	let now = Utc::now();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.id).await?;
	require_on(&settings, &ticket)?;
	startable(&ticket, now.fixed_offset())?;
	if ticket.assignment == Some(SupportAssignment::Agent)
		&& ticket.solve_check.is_none()
		&& triage::staff_answered(&txn, ticket.id).await?
	{
		return Err(SupportError::conflict(
			"staff_answered",
			"Staff answered the player. Wait for the player's next message."
		));
	}
	let open = running(&txn, ticket.id).await?;
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let filing = filing::offered(&ticket);
	let mut ticket = ticket;
	let mut expired = false;
	if let Some(open) = open {
		if live(&open, now.fixed_offset(), agent)
			&& !moot(&open, &ticket, now.fixed_offset())
		{
			return Err(SupportError::conflict(
				"turn_running",
				"Another turn holds this ticket"
			));
		}
		if !open.replied && !open.whisper {
			let added = requests::unannounced(&txn, &open).await?;
			ticket_requests::tell_discord(&state, &txn, &ticket, &contact, &added)
				.await?;
		}
		let ended = expire(&txn, open, now.fixed_offset()).await?;
		if ended.filing && !ended.whisper {
			ticket = filing::turn_ended(&txn, ticket, &ended).await?;
		}
		expired = true;
	}
	if filing {
		let cut_off = contact
			.agent_cutoff_until
			.is_some_and(|until| until > now.fixed_offset());
		if cut_off
			|| filing::has_issue(&txn, ticket.id).await?
			|| keeps_agent_off(&txn, cipher, agent, &ticket).await?
		{
			ticket = filing::cancel(&txn, ticket).await?;
		}
		if !filing::offered(&ticket) {
			txn.commit().await?;
			return Err(not_actionable(&ticket, now.fixed_offset()));
		}
	}
	let mut hourly = pacing::turns_last_hour(&txn, now).await?;
	if filing {
		hourly += filing::turns_last_hour(&txn, now).await?;
	}
	let capped = hourly >= u64::from(agent.caps.turns_per_hour)
		|| ((filing || contact.user_id.is_none())
			&& hourly >= agent.caps.linked_first_turns());
	let pick = pacing::pick(&txn, agent, Some(&ticket), now).await?;
	let (person, first_request) = person_stop(&txn, cipher, agent, &ticket).await?;
	let mut stop =
		stop_for(&txn, cipher, agent, &ticket, &contact, &pick, person, now).await?;
	if stop.is_none() && !filing && expired && failed_twice(&txn, &ticket).await? {
		stop = Some(Stop::HandOff("agent_error"));
	}
	if stop.is_none() && first_request && (capped || caught_up.pending > 0) {
		stop = Some(Stop::HandOff(HUMAN));
	}
	if let Some(stop) = stop {
		let stopped = apply_stop(&txn, cipher, agent, ticket, &contact, stop).await?;
		txn.commit().await?;
		after_stop(&state, &stopped).await;
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(match stop {
			Stop::Paused => {
				if matches!(pick, Pick::Exhausted)
					&& let Err(error) = pacing::raise_once(
						&state,
						alerts::AGENT_POOL_EXHAUSTED,
						json!({ "since": now })
					)
					.await
				{
					tracing::warn!(%error, "couldn't raise the pool exhausted alert");
				}
				SupportError::AgentPaused
			}
			_ => handed_off(stop.reason())
		});
	}
	// After the stops, so a full hour never keeps a player from a person.
	if capped {
		txn.commit().await?;
		return Err(hourly_refused());
	}
	if caught_up.pending > 0 {
		txn.commit().await?;
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(SupportError::ScreeningUnavailable);
	}
	let waiting = triage::waiting(
		&txn,
		cipher,
		ticket.id,
		ticket.assignment == Some(SupportAssignment::Agent)
	)
	.await?;
	let ready_at = if filing {
		waiting.importing_until
	} else {
		waiting.ready_at(agent)
	};
	if let Some(ready) = ready_at
		&& ready > now.fixed_offset()
	{
		txn.commit().await?;
		if expired {
			fanout::check_breaker(&state).await;
		}
		return Err(SupportError::refused(
			"quiet_window",
			"The player may still be writing. Start the turn once the quiet window ends.",
			(ready - now.fixed_offset()).to_std().ok()
		));
	}
	let ticket = mark_data_loss(&txn, cipher, agent, ticket).await?;
	if !filing {
		if held::rewriting(&txn, ticket.id).await? != Some(true) {
			held::drop_held(&txn, ticket.id, "new_turn").await?;
		}
		held::supersede_drafts(&txn, ticket.id).await?;
	}
	let (used_tokens, used_bytes) =
		if filing || staff_whispered(&txn, &ticket, now.fixed_offset()).await? {
			(0, 0)
		} else {
			ticket_usage(&txn, ticket.id).await?
		};
	let budget = &agent.budget;
	let turn_id = Uuid::now_v7();
	let key_ref = pick.key_ref();
	let assigned = canary::assign(agent, contact.id);
	SupportAgentTurns::insert(support_agent_turns::ActiveModel {
		id: Set(turn_id),
		ticket_id: Set(ticket.id),
		run_id: Set(caller.run_id),
		model: Set(None),
		prompt_version: Set(None),
		started_at: Set(now.fixed_offset()),
		ended_at: Set(None),
		outcome: Set(None),
		tokens_in: Set(0),
		tokens_out: Set(0),
		cost_usd: Set(0.0),
		key_ref: Set(key_ref.clone()),
		log_bytes: Set(0),
		failed: Set(false),
		replied: Set(false),
		screening_error: Set(false),
		canary_id: Set(assigned.canary_id),
		main_model: Set(None),
		skip_breaker: Set(false),
		filing: Set(filing),
		whisper: Set(false),
		answer_id: Set(None)
	})
	.exec_without_returning(&txn)
	.await?;
	if first_request {
		events::write(
			&txn,
			ticket.id,
			None,
			PERSON_REQUEST,
			json!({ "turn_id": turn_id })
		)
		.await?;
	}
	let route = if filing {
		None
	} else {
		discord::route(&txn, &ticket, &contact).await?
	};
	txn.commit().await?;
	if expired {
		fanout::check_breaker(&state).await;
	}
	if let Some(route) = route {
		state
			.support_runtime
			.stream()
			.typing(&route.discord_user_id);
	}
	if let Some(user_id) = contact.user_id.filter(|_| !filing) {
		match User::find_by_id(user_id).one(&state.database).await {
			Ok(Some(user)) => {
				realtime::to_player(&state, user.minecraft_uuid, || {
					ClientBoundPacket::SupportTyping {
						ticket_id: ticket.id
					}
				})
				.await;
			}
			Ok(None) => {}
			Err(error) =>
				tracing::warn!(%error, "couldn't load the player for SupportTyping"),
		}
	}
	state.support_runtime.staff_events().ticket_updated(&ticket);
	let step = pacing::step();
	Ok((
		StatusCode::CREATED,
		Json(TurnStarted {
			turn_id,
			key_ref,
			models: pacing::models_for(step),
			pacing_step: step,
			budget: TurnBudget {
				tokens: budget
					.turn_input_tokens
					.min(budget.ticket_input_tokens.saturating_sub(used_tokens)),
				log_bytes: budget
					.turn_log_bytes
					.min(budget.ticket_log_bytes.saturating_sub(used_bytes))
			},
			link_approval_timeout_secs: agent.link_approval_timeout_secs,
			canary: assigned.canary_id.is_some(),
			prompt_version: assigned.prompt_version,
			model: assigned.model
		})
	))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EndTurn {
	outcome: SupportTurnOutcome,
	model: Option<String>,
	#[serde(default)]
	main_model: Option<String>,
	prompt_version: Option<String>,
	#[serde(default)]
	screening_error: bool,
	#[serde(default)]
	skip_breaker: bool,
	#[serde(default)]
	detail: Option<String>
}

pub(super) fn end_doc(op: TransformOperation) -> TransformOperation {
	op.id("endSupportAgentTurn")
		.summary("End a turn")
		.description(
			"Releases the ticket's turn lock and records the outcome, the highest model \
			 tier the turn used, `main_model` (the model that actually ran the turn, \
			 optional) and the prompt version. A canary turn counts toward the canary's \
			 numbers only when `main_model` matches the canary's model, or when it's \
			 left out. `ack` marks the messages the turn covered as handled, and moves \
			 a ticket those messages took from `pending` to `open` back to `pending`. A \
			 turn that covered the player's answer to a Solved check ends the check \
			 (`solve_check` clears) unless its outcome is `error`. An `error` outcome, \
			 or a turn longer than the lock, counts as a failed turn and is saved as \
			 `error`: the second failed turn in a row on a ticket hands it to a person \
			 with reason `agent_error`, and `support_agent.error_trip` failed turns in \
			 a row across all tickets turn the agent off. It turns back on by itself \
			 after 15 minutes, then 1 hour, then 4 hours if it trips again within a \
			 day, and takes back the tickets it lost. Set `screening_error` when the \
			 turn failed because screening couldn't answer: it still counts for the \
			 ticket but not toward the circuit breaker. Set `skip_breaker` when the \
			 turn failed for a reason outside the agent, such as a backend tool that \
			 answered too slowly: it also counts for the ticket but not toward the \
			 circuit breaker. `detail` is an optional plain reason for a failed turn, \
			 such as a model refusal; it's kept as a `turn_error` event and becomes the \
			 handoff's `detail` when the failure hands the ticket off. A turn that ends \
			 without answering the player's first request for a person hands the ticket \
			 to one with reason `human`. A failed filing turn is offered again up to 2 \
			 times and counts toward neither limit, and neither does a turn that \
			 answers a whisper: one that ends without an answer is offered again the \
			 same way. `409 turn_stale` when the turn already ended."
		)
		.tag("support-agent")
}

const TURN_ERROR: &str = "turn_error";

async fn last_turn_error(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<Option<String>> {
	let since = TimeDelta::hours(1);
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(TURN_ERROR))
		.filter(support_events::Column::CreatedAt.gt(Utc::now() - since))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
		.and_then(|event| {
			event
				.data
				.get("detail")
				.and_then(serde_json::Value::as_str)
				.map(str::to_owned)
		}))
}

fn label(value: Option<String>) -> SupportResult<Option<String>> {
	match value.map(|value| value.trim().to_owned()) {
		Some(value) if value.is_empty() => Ok(None),
		Some(value) if value.chars().count() > MAX_LABEL => Err(SupportError::invalid(
			"model and prompt_version can be at most 100 characters"
		)),
		other => Ok(other)
	}
}

async fn close_out(
	state: &ApiState,
	turn: &support_agent_turns::Model
) -> SupportResult<()> {
	let db = &state.database;
	let Some(ticket) = tickets::by_id(db, turn.ticket_id).await? else {
		return Ok(());
	};
	state.support_runtime.staff_events().ticket_updated(&ticket);
	let Some(contact) = contacts::by_id(db, ticket.contact_id).await? else {
		return Ok(());
	};
	if let Some(discord_user_id) = &contact.discord_user_id {
		state
			.support_runtime
			.stream()
			.typing_stopped(discord_user_id);
	}
	state.support_runtime.stream().wake();
	Ok(())
}

pub(super) async fn end(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<TurnPath>,
	Json(body): Json<EndTurn>
) -> SupportResult<StatusCode> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let model = label(body.model)?;
	let main_model = label(body.main_model)?;
	let prompt_version = label(body.prompt_version)?;
	let now = Utc::now().fixed_offset();
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, path.id).await?;
	let turn = SupportAgentTurns::find_by_id(path.turn_id)
		.filter(support_agent_turns::Column::TicketId.eq(path.id))
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if turn.ended_at.is_some() {
		return Err(stale());
	}
	let started_at = turn.started_at;
	let lock = TimeDelta::seconds(
		i64::try_from(settings.support_agent.turn_lock_secs).unwrap_or(i64::MAX)
	);
	let screening_error =
		body.screening_error && body.outcome == SupportTurnOutcome::Error;
	let skip_breaker = body.skip_breaker && body.outcome == SupportTurnOutcome::Error;
	let failed = body.outcome == SupportTurnOutcome::Error || now - started_at > lock;
	let outcome = if failed {
		SupportTurnOutcome::Error
	} else {
		body.outcome
	};
	let mut active: support_agent_turns::ActiveModel = turn.into();
	active.ended_at = Set(Some(now));
	active.outcome = Set(Some(outcome));
	active.model = Set(model);
	active.main_model = Set(main_model);
	active.prompt_version = Set(prompt_version);
	active.failed = Set(failed);
	active.screening_error = Set(screening_error);
	active.skip_breaker = Set(skip_breaker);
	let ended = active.update(&txn).await?;
	if ended.whisper {
		txn.commit().await?;
		state.support_runtime.staff_events().ticket_updated(&ticket);
		return Ok(StatusCode::NO_CONTENT);
	}
	if !ended.replied
		&& let Some(contact) = contacts::by_id(&txn, ticket.contact_id).await?
	{
		let added = requests::unannounced(&txn, &ended).await?;
		ticket_requests::tell_discord(&state, &txn, &ticket, &contact, &added).await?;
	}
	if ended.filing {
		filing::turn_ended(&txn, ticket, &ended).await?;
		txn.commit().await?;
		if let Err(error) = close_out(&state, &ended).await {
			tracing::warn!(%error, "couldn't tell staff a filing turn ended");
		}
		return Ok(StatusCode::NO_CONTENT);
	}
	// In the same transaction as the turn's end, which marks the request as
	// covered.
	let unanswered = if ticket.status != SupportTicketStatus::Closed
		&& owes_request(&txn, &ticket, ended.id).await?
		&& !owner_changed_since(&txn, ticket.id, ended.started_at).await?
	{
		Some(
			hand_off(&txn, cipher, &settings.support_agent, ticket, Handoff {
				reason: HUMAN,
				note: None,
				run_id: None,
				turn_id: Some(ended.id),
				extra: json!({ "by": "backend" })
			})
			.await?
		)
	} else {
		None
	};
	txn.commit().await?;
	if let Some(outcome) = &unanswered {
		handoff::after(&state, outcome).await;
	}
	if let Err(error) = close_out(&state, &ended).await {
		tracing::warn!(%error, "couldn't tell Discord a turn ended");
	}
	if !failed {
		let txn = state.database.begin().await?;
		let ticket = lock_ticket(&txn, path.id).await?;
		let ended = solve_check::turn_ended(&txn, ticket, started_at).await?;
		let ticket = match &ended {
			Some(ticket) => ticket.clone(),
			None => lock_ticket(&txn, path.id).await?
		};
		let handed = if ticket.assignment == Some(SupportAssignment::Agent)
			&& ticket.status != SupportTicketStatus::Closed
			&& data_loss_answered(&txn, ticket.id).await?
		{
			Some(
				hand_off(&txn, cipher, &settings.support_agent, ticket, Handoff {
					reason: DATA_LOSS,
					note: None,
					run_id: None,
					turn_id: Some(path.turn_id),
					extra: json!({ "by": "backend" })
				})
				.await?
			)
		} else {
			None
		};
		let acked = if handed.is_none() && outcome == SupportTurnOutcome::Ack {
			let ticket = lock_ticket(&txn, path.id).await?;
			back_to_pending(&txn, ticket, started_at).await?
		} else {
			None
		};
		txn.commit().await?;
		if let Some(ticket) = ended {
			state.support_runtime.staff_events().ticket_updated(&ticket);
		}
		if let Some(outcome) = &handed {
			handoff::after(&state, outcome).await;
		}
		if let Some(ticket) = &acked {
			state.support_runtime.staff_events().ticket_updated(ticket);
			let contact = contacts::by_id(&state.database, ticket.contact_id).await?;
			if let Some(user_id) = contact.and_then(|contact| contact.user_id)
				&& let Some(user) = User::find_by_id(user_id).one(&state.database).await?
			{
				announce_ticket(&state, &user, ticket).await;
			}
		}
	}
	if failed {
		let txn = state.database.begin().await?;
		let ticket = lock_ticket(&txn, path.id).await?;
		let detail = match handoff::detail(body.detail.as_deref()) {
			Some(detail) => {
				events::write(
					&txn,
					ticket.id,
					None,
					TURN_ERROR,
					json!({ "turn_id": path.turn_id, "detail": detail })
				)
				.await?;
				Some(detail)
			}
			None => last_turn_error(&txn, ticket.id).await?
		};
		let handed =
			if may_act(&ticket, now) && failed_twice(&txn, &ticket).await? {
				Some(
					hand_off(&txn, cipher, &settings.support_agent, ticket, Handoff {
						reason: "agent_error",
						note: None,
						run_id: None,
						turn_id: Some(path.turn_id),
						extra: json!({ "by": "backend", "detail": detail })
					})
					.await?
				)
			} else {
				None
			};
		txn.commit().await?;
		if let Some(outcome) = &handed {
			handoff::after(&state, outcome).await;
		}
		fanout::check_breaker(&state).await;
	}
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
pub(in crate::api::support) mod tests {
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{Database, DatabaseConnection};
	use tokio::sync::OnceCell;

	use super::*;
	use crate::api::{permissions::perm, support::messages::NewMessage};

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	pub(in crate::api::support::agent) async fn scratch_ticket()
	-> Option<(DatabaseConnection, support_tickets::Model)> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		static MIGRATED: OnceCell<()> = OnceCell::const_new();
		let db = Database::connect(url).await.expect("test step");
		MIGRATED
			.get_or_init(|| async { Migrator::up(&db, None).await.expect("test step") })
			.await;
		let id = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
			 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
			 assignment) VALUES ('{id}', '{id}', 'discord', 'open', 'agent')"
		))
		.await
		.expect("test step");
		let ticket = SupportTickets::find_by_id(id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		Some((db, ticket))
	}

	fn status(ticket: &support_tickets::Model, from: &str, to: &str, by: &str) -> String {
		format!(
			"INSERT INTO support_events (ticket_id, kind, data, created_at) VALUES \
			 ('{}', 'status', '{}', clock_timestamp())",
			ticket.id,
			json!({ "from": from, "to": to, "reason": by })
		)
	}

	#[tokio::test]
	async fn a_players_turn_ends_a_running_answer_to_a_whisper() {
		let Some((db, mut ticket)) = scratch_ticket().await else {
			return;
		};
		let mut turn = begin_turn(&db, &ticket, true).await;
		turn.whisper = true;
		let now = Utc::now().fixed_offset();
		ticket.assignment = Some(SupportAssignment::Claimed);
		ticket.whispered_at = Some(now);
		assert!(!moot(&turn, &ticket, now));
		ticket.info_gathering_since = Some(now);
		assert!(moot(&turn, &ticket, now));
	}

	#[tokio::test]
	async fn many_replies_ask_for_a_check_in_but_never_hand_off() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let mut agent = SupportAgentSettings::default();
		agent.caps.replies_per_ticket = 2;
		let reply = |delivery: &str| {
			format!(
				"INSERT INTO support_messages (ticket_id, channel, author_kind, \
				 content, delivery, created_at) VALUES ('{}', 'discord', 'agent', '', \
				 '{delivery}', clock_timestamp())",
				ticket.id
			)
		};
		for (sql, expected) in [
			(reply("sent"), None),
			(reply("held"), None),
			(reply("sent"), Some(2)),
			(reply("sent"), Some(3)),
			(status(&ticket, "resolved", "resolved", "staff"), Some(3)),
			(status(&ticket, "resolved", "open", "contact_reply"), None),
			(reply("sent"), None),
			(reply("sent"), Some(2))
		] {
			db.execute_unprepared(&sql).await.expect("test step");
			let check_in = reply_check_in(&db, &agent, &ticket)
				.await
				.expect("test step");
			assert_eq!(check_in, expected);
			let stop = over_caps(&db, &agent, &ticket, Utc::now())
				.await
				.expect("test step");
			assert_eq!(stop, None);
		}
		let claimed = support_tickets::Model {
			assignment: Some(SupportAssignment::Claimed),
			..ticket
		};
		let check_in = reply_check_in(&db, &agent, &claimed)
			.await
			.expect("test step");
		assert_eq!(check_in, None);
	}

	pub(in crate::api::support) fn test_cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	fn sending() -> SupportAgentSettings {
		SupportAgentSettings {
			mode: AgentMode::Send,
			..Default::default()
		}
	}

	async fn say(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		author_kind: SupportAuthorKind,
		content: &str
	) {
		messages::insert(db, &test_cipher(), NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(author_kind),
			content,
			..Default::default()
		})
		.await
		.expect("test step");
	}

	pub(in crate::api::support::agent) async fn begin_turn(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		filing: bool
	) -> support_agent_turns::Model {
		let id = Uuid::now_v7();
		db.execute_unprepared(&format!(
			"INSERT INTO support_agent_turns (id, ticket_id, run_id, started_at, \
			 filing) VALUES ('{id}', '{}', '{id}', clock_timestamp(), {filing})",
			ticket.id
		))
		.await
		.expect("test step");
		SupportAgentTurns::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	pub(in crate::api::support::agent) async fn finish_turn(
		db: &DatabaseConnection,
		turn: &support_agent_turns::Model,
		failed: bool
	) -> support_agent_turns::Model {
		let mut active: support_agent_turns::ActiveModel = turn.clone().into();
		active.ended_at = Set(Some(Utc::now().fixed_offset()));
		active.outcome = Set(Some(
			if failed {
				SupportTurnOutcome::Error
			} else {
				SupportTurnOutcome::Replied
			}
		));
		active.failed = Set(failed);
		active.update(db).await.expect("test step")
	}

	async fn grant(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model
	) -> support_agent_turns::Model {
		let turn = begin_turn(db, ticket, false).await;
		events::write(
			db,
			ticket.id,
			None,
			PERSON_REQUEST,
			json!({ "turn_id": turn.id })
		)
		.await
		.expect("test step");
		turn
	}

	#[tokio::test]
	async fn the_first_request_for_a_person_gets_one_answer() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let (cipher, agent) = (test_cipher(), sending());
		let stop = async || {
			person_stop(&db, &cipher, &agent, &ticket)
				.await
				.expect("test step")
		};
		let player = SupportAuthorKind::Contact;
		assert_eq!(stop().await, (None, false));
		say(&db, &ticket, player, "my game crashes when I join").await;
		say(&db, &ticket, player, "human").await;
		say(&db, &ticket, player, "human").await;
		assert_eq!(stop().await, (None, true));

		let turn = grant(&db, &ticket).await;
		assert!(answers_request(&db, &ticket).await.expect("test step"));
		assert_eq!(stop().await, (Some(HUMAN), false));
		say(&db, &ticket, player, "human please").await;
		say(
			&db,
			&ticket,
			SupportAuthorKind::Agent,
			"Which mods do you use?"
		)
		.await;
		assert!(!answers_request(&db, &ticket).await.expect("test step"));
		assert!(
			!owes_request(&db, &ticket, turn.id)
				.await
				.expect("test step")
		);
		finish_turn(&db, &turn, false).await;
		assert_eq!(stop().await, (None, false));

		say(&db, &ticket, player, "human").await;
		assert_eq!(stop().await, (Some(HUMAN), false));
	}

	#[tokio::test]
	async fn an_unanswered_request_for_a_person_is_never_lost() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let (cipher, agent) = (test_cipher(), sending());
		say(&db, &ticket, SupportAuthorKind::Contact, "human").await;
		let turn = grant(&db, &ticket).await;
		for failed in [true, false] {
			finish_turn(&db, &turn, failed).await;
			assert!(
				owes_request(&db, &ticket, turn.id)
					.await
					.expect("test step")
			);
		}
		finish_turn(&db, &turn, true).await;
		let next = begin_turn(&db, &ticket, false).await;
		assert!(
			!owes_request(&db, &ticket, next.id)
				.await
				.expect("test step")
		);
		let stop = person_stop(&db, &cipher, &agent, &ticket)
			.await
			.expect("test step");
		assert_eq!(stop, (Some(HUMAN), false));

		messages::insert(&db, &cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Agent),
			content: "asked for a person",
			internal: true,
			..Default::default()
		})
		.await
		.expect("test step");
		assert!(
			owes_request(&db, &ticket, turn.id)
				.await
				.expect("test step")
		);
	}

	#[tokio::test]
	async fn a_safety_reason_next_to_a_first_request_hands_off_at_once() {
		let (cipher, agent) = (test_cipher(), sending());
		let crisis = agent.self_harm_keywords[0].clone();
		for (texts, expected) in [
			(["human", crisis.as_str()], SELF_HARM),
			([crisis.as_str(), "human"], SELF_HARM),
			(["human", "I want a refund"], HUMAN_ONLY),
			(["I want a refund", "human"], HUMAN_ONLY)
		] {
			let Some((db, ticket)) = scratch_ticket().await else {
				return;
			};
			for text in texts {
				say(&db, &ticket, SupportAuthorKind::Contact, text).await;
			}
			let stop = person_stop(&db, &cipher, &agent, &ticket)
				.await
				.expect("test step");
			assert_eq!(stop, (Some(expected), false), "{texts:?}");
		}
	}

	#[tokio::test]
	async fn a_safety_message_to_staff_keeps_the_agent_from_filing() {
		let (cipher, agent) = (test_cipher(), sending());
		let crisis = agent.self_harm_keywords[0].clone();
		for (text, expected) in [
			("human", false),
			("it crashes again", false),
			(crisis.as_str(), true),
			("I want a refund", true)
		] {
			let Some((db, ticket)) = scratch_ticket().await else {
				return;
			};
			let turn = begin_turn(&db, &ticket, false).await;
			finish_turn(&db, &turn, false).await;
			begin_turn(&db, &ticket, true).await;
			say(&db, &ticket, SupportAuthorKind::Contact, text).await;
			let kept = keeps_agent_off(&db, &cipher, &agent, &ticket)
				.await
				.expect("test step");
			assert_eq!(kept, expected, "{text}");
		}
	}

	#[tokio::test]
	async fn an_urchin_ticket_filed_under_appeal_stays_with_the_agent() {
		let (cipher, agent) = (test_cipher(), sending());
		let Some((db, mut ticket)) = scratch_ticket().await else {
			return;
		};
		ticket.category = Some(APPEAL.to_owned());
		for (text, expected) in [
			("how long do appeals take", Some(HUMAN_ONLY)),
			("im a marked cheater on urchin", None),
			("any update?", None),
			("can you also lift my hypixel ban", Some(HUMAN_ONLY))
		] {
			say(&db, &ticket, SupportAuthorKind::Contact, text).await;
			let stop = category_stop(&db, &cipher, &agent, &ticket, false)
				.await
				.expect("test step");
			assert_eq!(stop, expected, "{text}");
		}
	}

	#[tokio::test]
	async fn an_urchin_appeal_split_over_messages_stays_with_the_agent() {
		let (cipher, agent) = (test_cipher(), sending());
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let marked = "im a marked cheater on urchin";
		say(&db, &ticket, SupportAuthorKind::Contact, marked).await;
		say(&db, &ticket, SupportAuthorKind::Contact, "how can i appeal that").await;
		let ask = asks_for_person(&db, &cipher, &agent, &ticket)
			.await
			.expect("test step");
		assert_eq!(ask, None);
		say(&db, &ticket, SupportAuthorKind::Contact, "and i want a refund").await;
		let ask = asks_for_person(&db, &cipher, &agent, &ticket)
			.await
			.expect("test step");
		assert_eq!(ask, Some(HUMAN_ONLY));
	}

	#[tokio::test]
	async fn an_answered_urchin_question_doesnt_cover_a_new_appeal() {
		let (cipher, agent) = (test_cipher(), sending());
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let asked = "how do i remove the urchin tag";
		say(&db, &ticket, SupportAuthorKind::Contact, asked).await;
		let turn = begin_turn(&db, &ticket, false).await;
		finish_turn(&db, &turn, false).await;
		begin_turn(&db, &ticket, true).await;
		let appeal = "different question. can i appeal being removed from your discord";
		say(&db, &ticket, SupportAuthorKind::Contact, appeal).await;
		let ask = asks_for_person(&db, &cipher, &agent, &ticket)
			.await
			.expect("test step");
		assert_eq!(ask, Some(HUMAN_ONLY));
	}

	#[tokio::test]
	async fn a_greeting_under_appeal_is_held() {
		let (cipher, agent) = (test_cipher(), sending());
		let Some((db, mut ticket)) = scratch_ticket().await else {
			return;
		};
		ticket.category = Some(APPEAL.to_owned());
		let (ticket, greeting) =
			tickets::hold_if_greeting(&db, &cipher, &agent, ticket, "hi", 0)
				.await
				.expect("test step");
		assert!(greeting.is_some());
		assert_eq!(ticket.status, SupportTicketStatus::Pending);
		let mut ticket = ticket;
		ticket.category = Some(APPEAL.to_owned());
		let stop = category_stop(&db, &cipher, &agent, &ticket, false)
			.await
			.expect("test step");
		assert_eq!(stop, None);
		let needs = category_needs_person(&db, &cipher, &agent, &ticket)
			.await
			.expect("test step");
		assert!(needs);
	}

	#[tokio::test]
	async fn a_polyfrost_mute_appeal_about_urchin_goes_to_staff() {
		let (cipher, agent) = (test_cipher(), sending());
		let Some((db, mut ticket)) = scratch_ticket().await else {
			return;
		};
		ticket.category = Some(APPEAL.to_owned());
		say(
			&db,
			&ticket,
			SupportAuthorKind::Contact,
			"i got muted in your discord for talking about urchin, can you unmute me"
		)
		.await;
		let stop = category_stop(&db, &cipher, &agent, &ticket, false)
			.await
			.expect("test step");
		assert_eq!(stop, Some(HUMAN_ONLY));
	}

	#[tokio::test]
	async fn only_a_live_first_contact_gets_the_answer() {
		for name in ["replied", "handed before", "draft mode"] {
			let Some((db, ticket)) = scratch_ticket().await else {
				return;
			};
			let mut agent = sending();
			match name {
				"replied" =>
					say(&db, &ticket, SupportAuthorKind::Agent, "Which version?").await,
				"handed before" => {
					events::write(&db, ticket.id, None, "handoff", json!({}))
						.await
						.expect("test step");
				}
				_ => agent.mode = AgentMode::Draft
			}
			say(&db, &ticket, SupportAuthorKind::Contact, "human").await;
			let stop = person_stop(&db, &test_cipher(), &agent, &ticket)
				.await
				.expect("test step");
			assert_eq!(stop, (Some(HUMAN), false), "{name}");
		}
	}

	#[tokio::test]
	async fn a_helper_reply_answers_for_the_agent() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let cipher = test_cipher();
		let say = async |author_kind: SupportAuthorKind, to_agent: bool| {
			messages::insert(&db, &cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(author_kind),
				content: "it crashes when I join a server",
				to_agent,
				..Default::default()
			})
			.await
			.expect("test step");
		};
		let needs_turn = async || {
			triage::waiting(&db, &cipher, ticket.id, true)
				.await
				.expect("test step")
				.needs_turn
		};
		let answered = async || {
			triage::staff_answered(&db, ticket.id)
				.await
				.expect("test step")
		};
		let wake = async |kind: &str| {
			events::write(&db, ticket.id, None, kind, json!({ "wake": "x" }))
				.await
				.expect("test step");
		};
		say(SupportAuthorKind::Contact, false).await;
		assert!(needs_turn().await);
		assert!(!answered().await);
		wake(held::AGENT_DRAFT).await;

		let turn_id = Uuid::now_v7();
		db.execute_unprepared(&format!(
			"INSERT INTO support_agent_turns (id, ticket_id, run_id, started_at) VALUES \
			 ('{turn_id}', '{}', '{turn_id}', clock_timestamp())",
			ticket.id
		))
		.await
		.expect("test step");
		let settings = Settings::default();
		let holds = async || hold(&db, &settings, ticket.id, turn_id).await.is_ok();
		assert!(holds().await);

		say(SupportAuthorKind::Staff, false).await;
		assert!(!holds().await);
		assert!(!needs_turn().await);
		assert!(answered().await);

		wake("status").await;
		assert!(!answered().await);
		db.execute_unprepared(&format!(
			"DELETE FROM support_events WHERE ticket_id = '{}'",
			ticket.id
		))
		.await
		.expect("test step");
		assert!(answered().await);

		say(SupportAuthorKind::Staff, true).await;
		assert!(needs_turn().await);
		assert!(!answered().await);
		say(SupportAuthorKind::Staff, false).await;
		assert!(!answered().await);
		say(SupportAuthorKind::Contact, false).await;
		assert!(needs_turn().await);
	}

	#[tokio::test]
	async fn waiting_for_a_fix_pauses_the_ownership_cap() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		db.execute_unprepared(&format!(
			"UPDATE support_tickets SET created_at = now() - interval '9 days' WHERE id \
			 = '{}'",
			ticket.id
		))
		.await
		.expect("test step");
		let ticket = SupportTickets::find_by_id(ticket.id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let agent = SupportAgentSettings::default();
		for (days_ago, to, reason, expected) in [
			(8, "on_hold", "agent", Some("cap")),
			(7, "on_hold", WAITING_FIX, None),
			(1, "open", "contact_reply", None)
		] {
			db.execute_unprepared(&format!(
				"INSERT INTO support_events (ticket_id, kind, data, created_at) VALUES \
				 ('{}', 'status', '{}', now() - interval '{days_ago} days')",
				ticket.id,
				json!({ "to": to, "reason": reason })
			))
			.await
			.expect("test step");
			let stop = over_caps(&db, &agent, &ticket, Utc::now())
				.await
				.expect("test step");
			assert_eq!(stop, expected, "{reason}");
		}
	}

	#[tokio::test]
	async fn a_new_resolution_does_not_hide_a_reopen() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		for (from, to, by, expected) in [
			("open", "resolved", "agent", None),
			("resolved", "resolved", "staff", None),
			("resolved", "open", "contact_reply", None),
			("open", "resolved", "agent", None),
			("resolved", "open", "contact_reply", Some("reopened_twice"))
		] {
			db.execute_unprepared(&status(&ticket, from, to, by))
				.await
				.expect("test step");
			let stop = repeat_contact(&db, &ticket).await.expect("test step");
			assert_eq!(stop, expected);
		}
	}

	#[tokio::test]
	async fn a_staff_whisper_buys_one_turn_over_the_budget() {
		let Some((db, ticket)) = scratch_ticket().await else {
			return;
		};
		let mut agent = SupportAgentSettings::default();
		let turn = || {
			format!(
				"INSERT INTO support_agent_turns (id, ticket_id, run_id, started_at, \
				 ended_at, outcome, tokens_in) VALUES ('{}', '{}', '{}', \
				 clock_timestamp(), clock_timestamp(), 'error', {})",
				Uuid::new_v4(),
				ticket.id,
				Uuid::new_v4(),
				agent.budget.ticket_input_tokens
			)
		};
		let whisper = |bits: u64| {
			let name = Uuid::new_v4();
			format!(
				"WITH author AS (INSERT INTO \"user\" (minecraft_uuid) VALUES \
				 ('{name}') RETURNING id), granted AS (INSERT INTO role (name, \
				 position, permissions) VALUES ('{name}', 1, {bits}) RETURNING id), \
				 said AS (INSERT INTO support_messages (ticket_id, author_kind, \
				 author_user_id, channel, content, internal, to_agent, created_at) \
				 SELECT '{}', 'staff', id, 'panel', '', true, true, clock_timestamp() \
				 FROM author) INSERT INTO user_role (user_id, role_id) SELECT \
				 author.id, granted.id FROM author, granted",
				ticket.id
			)
		};
		for (sql, expected) in [
			(turn(), Some("budget")),
			(whisper(perm::SUPPORT_DEV), Some("budget")),
			(whisper(perm::MANAGE_SUPPORT), None),
			(turn(), Some("budget"))
		] {
			db.execute_unprepared(&sql).await.expect("test step");
			let stop = over_caps(&db, &agent, &ticket, Utc::now())
				.await
				.expect("test step");
			assert_eq!(stop, expected, "{sql}");
		}
		let turns = SupportAgentTurns::find()
			.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
			.order_by_asc(support_agent_turns::Column::StartedAt)
			.all(&db)
			.await
			.expect("test step");
		for (turn, expected) in turns.iter().zip([false, true]) {
			let bought = staff_whispered(&db, &ticket, turn.started_at)
				.await
				.expect("test step");
			assert_eq!(bought, expected);
		}
		db.execute_unprepared(&whisper(perm::MANAGE_SUPPORT))
			.await
			.expect("test step");
		agent.caps.turns_per_contact_per_day = 0;
		let stop = over_caps(&db, &agent, &ticket, Utc::now())
			.await
			.expect("test step");
		assert_eq!(stop, Some("cap"));
	}
}
