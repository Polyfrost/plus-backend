use std::collections::{BTreeSet, HashMap};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery,
		SupportTicketStatus
	},
	support_alerts,
	support_events,
	support_link_approvals,
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				drafts::{self, Delivered, newer_input},
				fanout,
				handoff::{self, Outcome},
				pacing,
				require_on,
				turns::{
					data_loss_after_delivery,
					lock_ticket,
					may_act,
					over_caps,
					turn_at
				},
				update
			},
			alerts,
			events,
			guardrails,
			held::{self, LINK_APPROVAL},
			history::{self, ReasonQuery},
			persona,
			player::{announce_messages, announce_ticket},
			read_log::{self, Reach},
			settings::AgentMode,
			staff::{
				access::{ManageGate, StaffGate},
				events::StaffEvent,
				replies::{Reply, SentReply, after_reply, deliver_held},
				views::user_names
			}
		}
	},
	utils::encryption::MessageCipher
};

const SWEEP_LIMIT: i64 = 200;
const LIST_LIMIT: u64 = 200;
const OVERDUE_REWRITES_SQL: &str =
	"SELECT DISTINCT m.ticket_id, m.id AS message_id FROM support_messages m JOIN \
	 support_events e ON e.ticket_id = m.ticket_id AND e.kind = 'link_approval' AND \
	 e.data->>'action' = 'rewrite' AND e.data->>'message_id' = m.id::text WHERE \
	 m.delivery = 'held' AND m.deleted_at IS NULL AND e.created_at <= $1 AND ($2::uuid \
	 IS NULL OR m.ticket_id = $2) AND NOT EXISTS (SELECT 1 FROM support_agent_turns t \
	 WHERE t.ticket_id = m.ticket_id AND t.ended_at IS NULL AND t.started_at > $1) \
	 LIMIT $3";

type ApprovalReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Decision {
	Approve,
	Deny,
	AlwaysAllow
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct DecideApproval {
	decision: Decision
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ApprovalPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Decided {
	status: SupportLinkApprovalStatus,
	reply_sent: bool
}

pub(super) fn decide_doc(op: TransformOperation) -> TransformOperation {
	op.id("decideSupportLinkApproval")
		.summary("Approve or deny a link in a held agent reply")
		.description(
			"`approve` lets the link go out, `deny` takes it out of the reply, and \
			 `always_allow` approves it and adds its host to the link allowlist (needs \
			 `ADMINISTRATOR`, refused with `409 shared_host` for shared hosts; \
			 `reason`, at most 500 characters, goes on its settings history row). Once \
			 every link on the reply is answered, the reply goes to the player. When a \
			 link was denied or expired, the agent first gets one chance per player \
			 message to answer again without it (`reply_sent: false`): the reply stays \
			 held, and goes out without the link if no new reply comes within \
			 `support_agent.turn_lock_secs`. `409 decided` when the request was already \
			 answered, expired or cancelled. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

enum Released {
	Reply {
		sent: SentReply,
		ticket: support_tickets::Model,
		lines: Vec<support_messages::Model>,
		alert: Option<Box<support_alerts::Model>>,
		moved: bool,
		handed: Option<Outcome>
	},
	Draft(Box<Delivered>),
	Rewrite {
		ticket: support_tickets::Model,
		wake: String
	}
}

impl Released {
	fn went_out(&self) -> bool { !matches!(self, Self::Rewrite { .. }) }
}

#[derive(Debug, FromQueryResult)]
struct Overdue {
	ticket_id: Uuid,
	message_id: i64
}

/// Held replies the agent was asked to rewrite before `cutoff`, with no turn
/// running that started since.
async fn overdue_rewrites(
	db: &impl ConnectionTrait,
	cutoff: DateTime<FixedOffset>,
	ticket_id: Option<Uuid>
) -> Result<Vec<Overdue>, DbErr> {
	Overdue::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		OVERDUE_REWRITES_SQL,
		[cutoff.into(), ticket_id.into(), SWEEP_LIMIT.into()]
	))
	.all(db)
	.await
}

/// Asks the agent to answer again without the refused links of a held reply,
/// and returns the wake reason. Once per player message, and only when a turn
/// can start.
async fn ask_rewrite(
	db: &impl ConnectionTrait,
	settings: &Settings,
	ticket: &support_tickets::Model,
	message_id: i64
) -> SupportResult<Option<String>> {
	let agent = &settings.support_agent;
	let now = Utc::now();
	if ticket.assignment != Some(SupportAssignment::Agent)
		|| !may_act(ticket, now.fixed_offset())
		|| !matches!(require_on(settings, ticket), Ok(AgentMode::Send))
		|| pacing::step() >= 3
	{
		return Ok(None);
	}
	let approvals = SupportLinkApprovals::find()
		.filter(support_link_approvals::Column::MessageId.eq(message_id))
		.order_by_asc(support_link_approvals::Column::CreatedAt)
		.all(db)
		.await?;
	if approvals
		.iter()
		.any(|approval| approval.status == SupportLinkApprovalStatus::Open)
	{
		return Ok(None);
	}
	let refused: Vec<&str> = approvals
		.iter()
		.filter(|approval| refused(approval))
		.map(|approval| approval.url.as_str())
		.collect();
	let Some(message) = SupportMessages::find_by_id(message_id)
		.one(db)
		.await?
		.filter(|message| {
			message.delivery == SupportMessageDelivery::Held
				&& message.deleted_at.is_none()
				&& message.draft_state.is_none()
		})
	else {
		return Ok(None);
	};
	if refused.is_empty()
		|| held::rewriting(db, ticket.id).await?.is_some()
		|| over_caps(db, agent, ticket, now).await?.is_some()
	{
		return Ok(None);
	}
	let mut wake = format!(
		"link_not_approved: staff didn't approve {} so your last reply wasn't sent. \
		 Answer the player again without it",
		refused.join(" or ")
	);
	let changes = queued_changes(&message);
	if !changes.is_empty() {
		wake.push_str(&format!(
			". The ticket changes waiting on that reply ({}) weren't made. After the \
			 new reply, send the ones that still fit again",
			changes.join(", ")
		));
	}
	events::write(
		db,
		ticket.id,
		None,
		LINK_APPROVAL,
		json!({ "action": held::REWRITE, "message_id": message_id, "wake": wake })
	)
	.await?;
	Ok(Some(wake))
}

fn queued_changes(message: &support_messages::Model) -> Vec<&str> {
	let actions = message
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("actions"))
		.and_then(Value::as_array);
	let mut names: Vec<&str> = actions
		.into_iter()
		.flatten()
		.filter_map(|action| action.get("fields")?.as_object())
		.flat_map(|fields| fields.keys().map(String::as_str))
		.collect();
	names.sort_unstable();
	names.dedup();
	names
}

fn refused(approval: &support_link_approvals::Model) -> bool {
	matches!(
		approval.status,
		SupportLinkApprovalStatus::Denied | SupportLinkApprovalStatus::Expired
	)
}

async fn settle(
	state: &ApiState,
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	message_id: i64,
	actor: Option<i32>
) -> SupportResult<Option<Released>> {
	if let Some(wake) = ask_rewrite(db, settings, &ticket, message_id).await? {
		return Ok(Some(Released::Rewrite { ticket, wake }));
	}
	release(state, db, cipher, settings, ticket, message_id, actor).await
}

/// The held reply without its refused links, once no link waits for an answer.
async fn answered_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	message_id: i64
) -> SupportResult<Option<(support_messages::Model, String)>> {
	let Some(message) = SupportMessages::find_by_id(message_id)
		.lock_exclusive()
		.one(db)
		.await?
		.filter(|message| {
			message.delivery == SupportMessageDelivery::Held
				&& message.deleted_at.is_none()
		})
	else {
		return Ok(None);
	};
	let approvals = SupportLinkApprovals::find()
		.filter(support_link_approvals::Column::MessageId.eq(message.id))
		.all(db)
		.await?;
	if approvals
		.iter()
		.any(|approval| approval.status == SupportLinkApprovalStatus::Open)
	{
		return Ok(None);
	}
	let mut content = cipher
		.decrypt(&message.content)
		.map_err(|_| SupportError::internal("couldn't read the held reply"))?;
	for approval in approvals.iter().filter(|approval| refused(approval)) {
		content = guardrails::without_link(&content, &approval.url);
	}
	Ok(Some((message, content.trim().to_owned())))
}

async fn release(
	state: &ApiState,
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	message_id: i64,
	actor: Option<i32>
) -> SupportResult<Option<Released>> {
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(None);
	}
	let Some((message, content)) = answered_reply(db, cipher, message_id).await? else {
		return Ok(None);
	};
	if message.draft_state == Some(SupportDraftState::Pending) {
		if ticket.assignment != Some(SupportAssignment::Agent)
			|| newer_input(db, cipher, ticket.id, message.created_at).await?
		{
			held::drop_held(db, ticket.id, "draft_stale").await?;
			return Ok(None);
		}
		let delivered =
			drafts::deliver(state, db, settings, ticket, message, &content, actor)
				.await?;
		return Ok(Some(Released::Draft(Box::new(delivered))));
	}
	Ok(Some(
		send_held(db, cipher, settings, ticket, message, content).await?
	))
}

async fn send_held(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	message: support_messages::Model,
	content: String
) -> SupportResult<Released> {
	let turn_id = turn_at(db, ticket.id, message.created_at).await?;
	let queued: Vec<update::Fields> = message
		.draft_actions
		.as_ref()
		.and_then(|value| value.get("actions"))
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter(|action| {
			action.get("kind").and_then(Value::as_str) == Some(update::ACTION)
		})
		.filter_map(|action| action.get("fields").cloned())
		.filter_map(|fields| serde_json::from_value(fields).ok())
		.collect();
	let mut active: support_messages::ActiveModel = message.clone().into();
	active.draft_actions = Set(None);
	active.content = Set(cipher.encrypt(&content));
	active.delivery = Set(SupportMessageDelivery::Sent);
	active.created_at = Set(Utc::now().fixed_offset());
	let message = active.update(db).await?;
	let split_lines =
		persona::splits_lines(&settings.support_agent, persona::name(&ticket));
	let sent = deliver_held(db, cipher, ticket, message.clone(), Reply {
		author_kind: SupportAuthorKind::Agent,
		author_user_id: None,
		card: None,
		content: &content,
		macro_id: message.macro_id,
		article_id: None,
		agent_run_id: message.agent_run_id,
		keep_status: false,
		offers_fix: message.offers_fix,
		files_ask: None,
		split_lines
	})
	.await?;
	let mut ticket = sent.ticket.clone();
	let mut lines = Vec::new();
	let mut alert = None;
	for fields in queued {
		if drafts::passed_on(&sent.ticket, &ticket) {
			break;
		}
		let applied = update::apply_queued(
			db,
			cipher,
			settings,
			ticket,
			fields,
			message.agent_run_id
		)
		.await?;
		ticket = applied.ticket;
		lines.extend(applied.lines);
		alert = alert.or(applied.alert);
	}
	let moved = ticket.category != sent.ticket.category
		|| ticket.project_ids != sent.ticket.project_ids;
	let handed = data_loss_after_delivery(
		db,
		cipher,
		&settings.support_agent,
		ticket.clone(),
		turn_id
	)
	.await?;
	if let Some(outcome) = &handed {
		ticket = outcome.ticket().clone();
	}
	Ok(Released::Reply {
		sent,
		ticket,
		lines,
		alert,
		moved,
		handed
	})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ListStatus {
	Open,
	Decided
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ApprovalsQuery {
	status: Option<ListStatus>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ApprovalView {
	id: Uuid,
	ticket_id: Uuid,
	ticket_number: Option<i64>,
	message_id: i64,
	url: String,
	host: String,
	link_text: Option<String>,
	text_names_other_site: bool,
	shared_host: bool,
	held_reply: Option<String>,
	status: SupportLinkApprovalStatus,
	always_allow: bool,
	decided_by: Option<i32>,
	created_at: DateTime<FixedOffset>,
	expires_at: DateTime<FixedOffset>,
	decided_at: Option<DateTime<FixedOffset>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Approvals {
	items: Vec<ApprovalView>,
	total: usize
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportLinkApprovals")
		.summary("Links waiting for approval")
		.description(
			"`status=open` (the default) lists the requests still waiting and not \
			 expired, oldest first; `status=decided` lists the last 200 answered, \
			 expired or cancelled ones, newest first. Each row has the ticket number, \
			 the link's text from the reply (`link_text`, `null` for a bare link), \
			 `text_names_other_site` when that text names a different site than the \
			 link goes to, `shared_host` when the host is on \
			 `support_agent.shared_hosts` (so it can't be always allowed) and the held \
			 reply as it stands. Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ApprovalReadGate,
	Query(query): Query<ApprovalsQuery>
) -> SupportResult<Json<Approvals>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	let rows = match query.status.unwrap_or(ListStatus::Open) {
		ListStatus::Open =>
			SupportLinkApprovals::find()
				.filter(
					support_link_approvals::Column::Status
						.eq(SupportLinkApprovalStatus::Open)
				)
				.filter(support_link_approvals::Column::ExpiresAt.gt(now))
				.order_by_asc(support_link_approvals::Column::CreatedAt)
				.limit(LIST_LIMIT)
				.all(db)
				.await?,
		ListStatus::Decided =>
			SupportLinkApprovals::find()
				.filter(
					Condition::any()
						.add(
							support_link_approvals::Column::Status
								.ne(SupportLinkApprovalStatus::Open)
						)
						.add(support_link_approvals::Column::ExpiresAt.lte(now))
				)
				.order_by_desc(support_link_approvals::Column::CreatedAt)
				.limit(LIST_LIMIT)
				.all(db)
				.await?,
	};
	let ticket_ids: Vec<Uuid> = rows.iter().map(|row| row.ticket_id).collect();
	let numbers: HashMap<Uuid, i64> = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ticket_ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket.number))
		.collect();
	let message_ids: Vec<i64> = rows.iter().map(|row| row.message_id).collect();
	let mut replies: HashMap<i64, String> = HashMap::new();
	for message in SupportMessages::find()
		.filter(support_messages::Column::Id.is_in(message_ids))
		.all(db)
		.await?
	{
		if message.deleted_at.is_none() {
			replies.insert(message.id, cipher.decrypt(&message.content)?);
		}
	}
	let items: Vec<ApprovalView> = rows
		.into_iter()
		.map(|row| {
			let held_reply = replies.get(&row.message_id).cloned();
			let link_text = held_reply
				.as_deref()
				.and_then(|reply| guardrails::link_text(reply, &row.url));
			ApprovalView {
				text_names_other_site: link_text
					.as_deref()
					.is_some_and(|label| guardrails::names_other_site(label, &row.host)),
				shared_host: guardrails::shared(
					&row.host,
					&settings.support_agent.shared_hosts
				),
				ticket_number: numbers.get(&row.ticket_id).copied(),
				link_text,
				held_reply,
				id: row.id,
				ticket_id: row.ticket_id,
				message_id: row.message_id,
				url: row.url,
				host: row.host,
				status: row.status,
				always_allow: row.always_allow,
				decided_by: row.decided_by,
				created_at: row.created_at,
				expires_at: row.expires_at,
				decided_at: row.decided_at
			}
		})
		.collect();
	read_log::panel_read(
		db,
		&staff,
		"GET /admin/support/link-approvals",
		Reach::Many,
		ticket_ids
	)
	.await;
	Ok(Json(Approvals {
		total: items.len(),
		items
	}))
}

fn decided() -> SupportError {
	SupportError::conflict("decided", "This link request was already answered")
}

pub(super) async fn decide(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ApprovalPath>,
	Query(query): Query<ReasonQuery>,
	Json(body): Json<DecideApproval>
) -> SupportResult<Json<Decided>> {
	let reason = query.cleaned()?;
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	if body.decision == Decision::AlwaysAllow && !staff.holds(perm::ADMINISTRATOR) {
		return Err(SupportError::Forbidden(
			"Only administrators can always allow a site"
		));
	}
	let peek = SupportLinkApprovals::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	if body.decision == Decision::AlwaysAllow
		&& guardrails::shared(&peek.host, &settings.support_agent.shared_hosts)
	{
		return Err(SupportError::conflict(
			"shared_host",
			"Anyone can post on this site, so approve its links one at a time"
		));
	}
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, peek.ticket_id).await?;
	let approval = SupportLinkApprovals::find_by_id(path.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	let now = Utc::now().fixed_offset();
	if approval.status != SupportLinkApprovalStatus::Open || approval.expires_at <= now {
		let by = match approval.decided_by {
			Some(id) => user_names(&txn, [id]).await?.remove(&id),
			None => None
		};
		return Err(match by {
			Some(name) =>
				SupportError::conflict("decided", format!("Already answered by {name}")),
			None => decided()
		});
	}
	let status = match body.decision {
		Decision::Deny => SupportLinkApprovalStatus::Denied,
		Decision::Approve | Decision::AlwaysAllow => SupportLinkApprovalStatus::Approved
	};
	let mut active: support_link_approvals::ActiveModel = approval.clone().into();
	active.status = Set(status);
	active.decided_by = Set(Some(staff.user.id));
	active.decided_at = Set(Some(now));
	active.always_allow = Set(body.decision == Decision::AlwaysAllow);
	active.update(&txn).await?;
	events::write(
		&txn,
		ticket.id,
		Some(staff.user.id),
		LINK_APPROVAL,
		json!({ "action": "decided", "approval_id": approval.id, "decision": body.decision, "host": approval.host })
	)
	.await?;
	let number = ticket.number;
	let sent = settle(
		&state,
		&txn,
		cipher,
		&settings,
		ticket,
		approval.message_id,
		Some(staff.user.id)
	)
	.await?;
	txn.commit().await?;
	if body.decision == Decision::AlwaysAllow {
		allow_host(&state, &approval, number, staff.user.id, reason).await;
	}
	let reply_sent = sent.as_ref().is_some_and(Released::went_out);
	finish(&state, approval.ticket_id, sent).await;
	Ok(Json(Decided { status, reply_sent }))
}

async fn allow_host(
	state: &ApiState,
	approval: &support_link_approvals::Model,
	number: i64,
	actor: i32,
	reason: Option<String>
) {
	let host = approval.host.as_str();
	let current = state.settings.get();
	let mut list = current.support_agent.link_allowlist.clone();
	if list
		.iter()
		.any(|entry| entry.trim().eq_ignore_ascii_case(host))
	{
		return;
	}
	list.push(host.to_owned());
	match state
		.settings
		.update(json!({ "support_agent": { "link_allowlist": list } }))
	{
		Ok((before, after)) => {
			history::record_or_log(
				state,
				&before,
				&after,
				Some(actor),
				history::with_reason(
					json!({
						"via": "always_allow",
						"approval_id": approval.id,
						"ticket_id": approval.ticket_id,
						"ticket_number": number,
					}),
					reason
				)
			)
			.await;
		}
		Err(error) =>
			tracing::warn!(%error, host, "couldn't add a host to the link allowlist"),
	}
}

async fn finish(state: &ApiState, ticket_id: Uuid, released: Option<Released>) {
	state.support_runtime.staff_events().publish(StaffEvent {
		name: LINK_APPROVAL,
		ticket_id,
		appeal: false,
		data: json!({
			"action": "decided",
			"reply_sent": released.as_ref().is_some_and(Released::went_out)
		})
	});
	match released {
		Some(Released::Reply {
			sent,
			ticket,
			lines,
			alert,
			moved,
			handed
		}) => {
			after_reply(state, &sent).await;
			let staff = state.support_runtime.staff_events();
			staff.ticket_updated(&ticket);
			staff.messages(&ticket, lines.iter());
			if let Some(alert) = &alert {
				alerts::announce(&state.support_runtime, alert);
			}
			if !lines.is_empty()
				&& let Some(user) = &sent.user
			{
				announce_messages(state, user, &ticket, lines).await;
				announce_ticket(state, user, &ticket).await;
			}
			if let Some(outcome) = &handed {
				handoff::after(state, outcome).await;
			}
			if moved {
				fanout::release_if_off(state, ticket.id).await;
			}
		}
		Some(Released::Draft(delivered)) =>
			drafts::after_delivered(state, *delivered).await,
		Some(Released::Rewrite { ticket, wake }) =>
			state.support_runtime.agent_events().wake(&ticket, &wake),
		None => {}
	}
}

pub(in crate::api) async fn expire(state: &ApiState) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let now = Utc::now().fixed_offset();
	let due: Vec<(Uuid, i64)> = SupportLinkApprovals::find()
		.select_only()
		.column(support_link_approvals::Column::TicketId)
		.column(support_link_approvals::Column::MessageId)
		.filter(
			support_link_approvals::Column::Status.eq(SupportLinkApprovalStatus::Open)
		)
		.filter(support_link_approvals::Column::ExpiresAt.lte(now))
		.limit(SWEEP_LIMIT.unsigned_abs())
		.into_tuple()
		.all(&state.database)
		.await?;
	let messages: BTreeSet<(Uuid, i64)> = due.into_iter().collect();
	let mut any = false;
	for (ticket_id, message_id) in messages {
		match expire_one(state, cipher, &settings, ticket_id, message_id, now).await {
			Ok(sent) => any |= sent,
			Err(error) => {
				tracing::warn!(
					%ticket_id,
					message_id,
					%error,
					"a link approval expiry failed"
				);
			}
		}
	}
	let cutoff = rewrite_cutoff(&settings, now);
	for overdue in overdue_rewrites(&state.database, cutoff, None).await? {
		match send_overdue(state, cipher, &settings, &overdue, cutoff).await {
			Ok(sent) => any |= sent,
			Err(error) => {
				tracing::warn!(
					ticket_id = %overdue.ticket_id,
					message_id = overdue.message_id,
					%error,
					"couldn't send a reply without its refused link"
				);
			}
		}
	}
	Ok(any)
}

fn rewrite_cutoff(
	settings: &Settings,
	now: DateTime<FixedOffset>
) -> DateTime<FixedOffset> {
	let grace = i64::try_from(settings.support_agent.turn_lock_secs).unwrap_or(i64::MAX);
	now - TimeDelta::seconds(grace)
}

async fn send_overdue(
	state: &ApiState,
	cipher: &MessageCipher,
	settings: &Settings,
	overdue: &Overdue,
	cutoff: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, overdue.ticket_id).await?;
	// A turn may have started or replied since the sweep looked.
	let still = overdue_rewrites(&txn, cutoff, Some(ticket.id)).await?;
	if !still.iter().any(|row| row.message_id == overdue.message_id) {
		return Ok(false);
	}
	drop_rewrite_wake(&txn, ticket.id).await?;
	let sent = release(
		state,
		&txn,
		cipher,
		settings,
		ticket,
		overdue.message_id,
		None
	)
	.await?;
	txn.commit().await?;
	let released = sent.is_some();
	finish(state, overdue.ticket_id, sent).await;
	Ok(released)
}

/// Keeps an agent that comes back later from answering a second time.
async fn drop_rewrite_wake(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<(), DbErr> {
	SupportEvents::update_many()
		.col_expr(
			support_events::Column::Data,
			Expr::cust("support_events.data - 'wake'")
		)
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq(LINK_APPROVAL))
		.filter(Expr::cust("support_events.data->>'action' = 'rewrite'"))
		.exec(db)
		.await?;
	Ok(())
}

async fn expire_one(
	state: &ApiState,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket_id: Uuid,
	message_id: i64,
	now: DateTime<FixedOffset>
) -> SupportResult<bool> {
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, ticket_id).await?;
	let expired = SupportLinkApprovals::update_many()
		.col_expr(
			support_link_approvals::Column::Status,
			Expr::cust("'expired'::support_link_approval_status")
		)
		.col_expr(
			support_link_approvals::Column::DecidedAt,
			Expr::value(Some(now))
		)
		.filter(support_link_approvals::Column::MessageId.eq(message_id))
		.filter(
			support_link_approvals::Column::Status.eq(SupportLinkApprovalStatus::Open)
		)
		.filter(support_link_approvals::Column::ExpiresAt.lte(now))
		.exec(&txn)
		.await?
		.rows_affected;
	if expired == 0 {
		return Ok(false);
	}
	events::write(
		&txn,
		ticket.id,
		None,
		LINK_APPROVAL,
		json!({ "action": "expired", "message_id": message_id, "count": expired })
	)
	.await?;
	let sent = settle(state, &txn, cipher, settings, ticket, message_id, None).await?;
	txn.commit().await?;
	let released = sent.as_ref().is_some_and(Released::went_out);
	finish(state, ticket_id, sent).await;
	Ok(released)
}

#[cfg(test)]
mod tests {
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{Database, DatabaseConnection};
	use tokio::sync::OnceCell;

	use super::*;
	use crate::api::support::messages::{self, NewMessage};

	const URL: &str = "https://www.acer.com/support";

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	async fn scratch() -> Option<(DatabaseConnection, support_tickets::Model)> {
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

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
	}

	async fn say(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		author: SupportAuthorKind,
		content: &str
	) -> support_messages::Model {
		messages::insert(db, &cipher(), NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(author),
			content,
			..Default::default()
		})
		.await
		.expect("test step")
	}

	async fn held_with(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		status: &str
	) -> i64 {
		let content = format!("Look at [Acer's site]({URL}).");
		let id = say(db, ticket, SupportAuthorKind::Agent, &content).await.id;
		db.execute_unprepared(&format!(
			"UPDATE support_messages SET delivery = 'held' WHERE id = {id}; INSERT INTO \
			 support_link_approvals (id, ticket_id, message_id, url, host, status, \
			 expires_at) VALUES ('{}', '{}', {id}, '{URL}', 'www.acer.com', '{status}', \
			 now())",
			Uuid::new_v4(),
			ticket.id
		))
		.await
		.expect("test step");
		id
	}

	#[tokio::test]
	async fn a_refused_link_wakes_the_agent_once_per_player_message() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let ask = async |id| {
			ask_rewrite(&db, &settings, &ticket, id)
				.await
				.expect("test step")
		};
		say(&db, &ticket, SupportAuthorKind::Contact, "wifi is broken").await;
		let open = held_with(&db, &ticket, "open").await;
		assert_eq!(ask(open).await, None);
		let approved = held_with(&db, &ticket, "approved").await;
		assert_eq!(ask(approved).await, None);
		let expired = held_with(&db, &ticket, "expired").await;
		db.execute_unprepared(&format!(
			"UPDATE support_messages SET draft_actions = '{{\"actions\": [{{\"kind\": \
			 \"update\", \"fields\": {{\"status\": \"resolved\", \"resolution\": \
			 \"answered\"}}}}]}}' WHERE id = {expired}"
		))
		.await
		.expect("test step");
		let wake = ask(expired).await.expect("woken");
		assert!(wake.contains("(resolution, status) weren't made"), "{wake}");
		assert!(
			wake.starts_with("link_not_approved: ") && wake.contains(URL),
			"{wake}"
		);
		let held = held::rewriting(&db, ticket.id).await.expect("test step");
		assert_eq!(held, Some(true));
		let again = held_with(&db, &ticket, "expired").await;
		assert_eq!(ask(again).await, None);
		say(&db, &ticket, SupportAuthorKind::Contact, "hello?").await;
		let held = held::rewriting(&db, ticket.id).await.expect("test step");
		assert_eq!(held, None);
		let denied = held_with(&db, &ticket, "denied").await;
		assert!(ask(denied).await.is_some());
	}

	#[tokio::test]
	async fn a_reply_goes_out_without_the_link_when_no_new_one_comes() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let settings = Settings::default();
		let id = held_with(&db, &ticket, "expired").await;
		ask_rewrite(&db, &settings, &ticket, id)
			.await
			.expect("test step")
			.expect("woken");
		let now = Utc::now().fixed_offset();
		let overdue = async |cutoff| {
			overdue_rewrites(&db, cutoff, Some(ticket.id))
				.await
				.expect("test step")
				.len()
		};
		assert_eq!(overdue(rewrite_cutoff(&settings, now)).await, 0);
		let later = now + TimeDelta::seconds(1);
		assert_eq!(overdue(later).await, 1);
		let turn = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_agent_turns (id, ticket_id, run_id, started_at) VALUES \
			 ('{turn}', '{}', '{turn}', now() + interval '1 minute')",
			ticket.id
		))
		.await
		.expect("test step");
		assert_eq!(overdue(later).await, 0);
		db.execute_unprepared(&format!(
			"UPDATE support_agent_turns SET ended_at = now(), outcome = 'error' WHERE \
			 id = '{turn}'"
		))
		.await
		.expect("test step");
		assert_eq!(overdue(later).await, 1);
		let (message, content) = answered_reply(&db, &cipher(), id)
			.await
			.expect("test step")
			.expect("held");
		assert_eq!(content, "Look at Acer's site.");
		drop_rewrite_wake(&db, ticket.id).await.expect("test step");
		let ticket_id = ticket.id;
		send_held(&db, &cipher(), &settings, ticket.clone(), message, content)
			.await
			.expect("test step");
		let sent = SupportMessages::find_by_id(id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!(sent.delivery, SupportMessageDelivery::Sent);
		assert_eq!(overdue(later).await, 0);
		let wakes = SupportEvents::find()
			.filter(support_events::Column::TicketId.eq(ticket_id))
			.filter(Expr::cust("support_events.data->>'wake' IS NOT NULL"))
			.all(&db)
			.await
			.expect("test step");
		assert!(wakes.is_empty(), "{wakes:?}");
	}
}
