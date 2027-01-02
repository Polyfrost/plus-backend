use std::collections::{BTreeSet, HashMap, HashSet};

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
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery,
		SupportTicketStatus
	},
	support_alerts,
	support_dismissed_link_sites,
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
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		settings::{Settings, SettingsError},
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
			guardrails::{self, Target},
			held::{self, LINK_APPROVAL},
			history::{self, ReasonQuery},
			persona,
			player::{announce_messages, announce_ticket},
			read_log::{self, Reach},
			settings::{AgentMode, SupportAgentSettings},
			staff::{
				access::{ManageGate, StaffGate, SupportStaff},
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
type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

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
			message.delivery == SupportMessageDelivery::Held && message.deleted_at.is_none()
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
		.filter(|action| action.get("kind").and_then(Value::as_str) == Some(update::ACTION))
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
		reply_to_id: None,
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
	decided_at: Option<DateTime<FixedOffset>>,
	reason: Option<String>,
	suggest_site: bool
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
			 `support_agent.shared_hosts` (so it can't be always allowed), the agent's \
			 `reason` for the link (`null` without one), `suggest_site` when it \
			 suggested always allowing the site, and the held reply as it stands. \
			 Requires `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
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
				shared_host: guardrails::covers_shared(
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
				decided_at: row.decided_at,
				reason: row.reason,
				suggest_site: row.suggest_site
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

fn shared_host() -> SupportError {
	SupportError::conflict(
		"shared_host",
		"Anyone can post on this site, so approve its links one at a time"
	)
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
		&& guardrails::covers_shared(&peek.host, &settings.support_agent.shared_hosts)
	{
		return Err(shared_host());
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
		let data = json!({
			"via": "always_allow",
			"approval_id": approval.id,
			"ticket_id": approval.ticket_id,
			"ticket_number": number,
		});
		if let Err(error) =
			allow_host(&state, &approval.host, data, staff.user.id, reason).await
		{
			tracing::warn!(%error, host = approval.host, "couldn't add a host to the link allowlist");
		}
	}
	let reply_sent = sent.as_ref().is_some_and(Released::went_out);
	finish(&state, approval.ticket_id, sent).await;
	Ok(Json(Decided { status, reply_sent }))
}

async fn allow_host(
	state: &ApiState,
	host: &str,
	data: Value,
	actor: i32,
	reason: Option<String>
) -> Result<(), SettingsError> {
	let current = state.settings.get();
	let mut list = current.support_agent.link_allowlist.clone();
	if list
		.iter()
		.any(|entry| entry.trim().eq_ignore_ascii_case(host))
	{
		return Ok(());
	}
	list.push(host.to_owned());
	let (before, after) = state
		.settings
		.update(json!({ "support_agent": { "link_allowlist": list } }))?;
	history::record_or_log(
		state,
		&before,
		&after,
		Some(actor),
		history::with_reason(data, reason)
	)
	.await;
	Ok(())
}

#[derive(Debug, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct LinkSite {
	host: String,
	asks: i64,
	reason: Option<String>,
	url: String,
	ticket_id: Uuid,
	ticket_number: i64,
	last_asked_at: DateTime<FixedOffset>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LinkSites {
	items: Vec<LinkSite>,
	total: usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SiteDecision {
	Allow,
	Dismiss
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct DecideSite {
	decision: SiteDecision
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SitePath {
	host: String
}

async fn pending_sites(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	staff: &SupportStaff
) -> Result<Vec<LinkSite>, DbErr> {
	let Some(scope) = staff.list_scope(db).await? else {
		return Ok(Vec::new());
	};
	let dismissed: HashSet<String> = SupportDismissedLinkSites::find()
		.all(db)
		.await?
		.into_iter()
		.map(|site| site.host)
		.collect();
	let rows = SupportLinkApprovals::find()
		.inner_join(SupportTickets)
		.select_only()
		.columns([
			support_link_approvals::Column::Host,
			support_link_approvals::Column::Reason,
			support_link_approvals::Column::Url,
			support_link_approvals::Column::TicketId
		])
		.column_as(Expr::cust("1::bigint"), "asks")
		.column_as(support_tickets::Column::Number, "ticket_number")
		.column_as(support_link_approvals::Column::CreatedAt, "last_asked_at")
		.filter(scope)
		.filter(support_link_approvals::Column::SuggestSite.eq(true))
		.filter(
			support_link_approvals::Column::Status.ne(SupportLinkApprovalStatus::Denied)
		)
		.order_by_desc(support_link_approvals::Column::CreatedAt)
		.order_by_desc(support_link_approvals::Column::Id)
		.into_model::<LinkSite>()
		.all(db)
		.await?;
	let mut sites: Vec<LinkSite> = Vec::new();
	for row in rows {
		let whole = Target {
			host: row.host.clone(),
			path: "/".to_owned()
		};
		let host = guardrails::site(&row.host).to_owned();
		if dismissed.contains(&host)
			|| guardrails::allowed(&whole, &agent.link_allowlist)
			|| guardrails::covers_shared(&host, &agent.shared_hosts)
		{
			continue;
		}
		match sites.iter_mut().find(|site| site.host == host) {
			Some(site) => site.asks += 1,
			None => sites.push(LinkSite { host, ..row })
		}
	}
	Ok(sites)
}

pub(super) fn list_sites_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportLinkSites")
		.summary("Sites the agent suggests always allowing")
		.description(
			"One item per site the agent suggested with a held link, newest first, \
			 whatever happened to the reply. `asks` counts the links it suggested the \
			 site with; `reason`, `url` and the ticket come from the newest one. \
			 `www.x.com` and `x.com` are one site, `x.com`. Leaves out sites already on \
			 `support_agent.link_allowlist`, dismissed ones, links staff denied, and those on \
			 `support_agent.shared_hosts` or with a subdomain there. Requires \
			 `VIEW_SUPPORT` or `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn list_sites(
	State(state): State<ApiState>,
	StaffGate(staff): ApprovalReadGate
) -> SupportResult<Json<LinkSites>> {
	let settings = state.settings.get();
	let items = pending_sites(&state.database, &settings.support_agent, &staff).await?;
	read_log::panel_read(
		&state.database,
		&staff,
		"GET /admin/support/link-sites",
		Reach::Many,
		items.iter().map(|site| site.ticket_id)
	)
	.await;
	Ok(Json(LinkSites {
		total: items.len(),
		items
	}))
}

pub(super) fn decide_site_doc(op: TransformOperation) -> TransformOperation {
	op.id("decideSupportLinkSite")
		.summary("Always allow or dismiss a suggested site")
		.description(
			"`allow` adds the site and its subdomains to `support_agent.link_allowlist` \
			 (`reason`, at most 500 characters, goes on its settings history row). \
			 `dismiss` hides the site for good, even when the agent suggests it again. \
			 Links already waiting for approval stay as they are. Answers `204`. `404` \
			 when the site has no pending suggestion, `409 shared_host` when it or a \
			 subdomain of it is on `support_agent.shared_hosts`. Requires \
			 `ADMINISTRATOR`."
		)
		.tag("support")
}

async fn site_to_decide(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	staff: &SupportStaff,
	host: &str
) -> SupportResult<LinkSite> {
	let host = host.trim().to_ascii_lowercase();
	let host = guardrails::site(&host);
	if guardrails::covers_shared(host, &agent.shared_hosts) {
		return Err(shared_host());
	}
	pending_sites(db, agent, staff)
		.await?
		.into_iter()
		.find(|site| site.host == host)
		.ok_or(SupportError::NotFound)
}

async fn dismiss_site(db: &impl ConnectionTrait, host: String) -> Result<(), DbErr> {
	SupportDismissedLinkSites::insert(support_dismissed_link_sites::ActiveModel {
		host: Set(host),
		dismissed_at: Set(Utc::now().fixed_offset())
	})
	.on_conflict(
		OnConflict::column(support_dismissed_link_sites::Column::Host)
			.do_nothing()
			.to_owned()
	)
	.exec_without_returning(db)
	.await?;
	Ok(())
}

pub(super) async fn decide_site(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Path(path): Path<SitePath>,
	Query(query): Query<ReasonQuery>,
	Json(body): Json<DecideSite>
) -> SupportResult<StatusCode> {
	let reason = query.cleaned()?;
	let settings = state.settings.get();
	let site =
		site_to_decide(&state.database, &settings.support_agent, &staff, &path.host)
			.await?;
	match body.decision {
		SiteDecision::Allow => {
			let data = json!({
				"via": "link_site",
				"ticket_id": site.ticket_id,
				"ticket_number": site.ticket_number,
			});
			allow_host(&state, &site.host, data, staff.user.id, reason).await?;
		}
		SiteDecision::Dismiss => dismiss_site(&state.database, site.host).await?
	}
	Ok(StatusCode::NO_CONTENT)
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
			if (!lines.is_empty() || ticket.status != sent.ticket.status)
				&& let Some(user) = &sent.user
			{
				if !lines.is_empty() {
					announce_messages(state, user, &ticket, lines).await;
				}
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
	use crate::api::support::{
		agent::reply::{AgentReply, LinkNote, open_approvals},
		messages::{self, NewMessage},
		staff::events::tests::staff
	};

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

	fn notes(entries: Value, content: &str) -> Vec<LinkNote> {
		let body: AgentReply = serde_json::from_value(
			json!({ "turn_id": Uuid::nil(), "content": content, "links": entries })
		)
		.expect("a bad entry never fails the reply");
		body.notes(content)
	}

	async fn hold_links(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		entries: Value,
		content: &str
	) -> Vec<support_link_approvals::Model> {
		let message = say(db, ticket, SupportAuthorKind::Agent, content).await;
		hold_noted(db, message, &notes(entries, content), content).await
	}

	async fn hold_noted(
		db: &DatabaseConnection,
		message: support_messages::Model,
		notes: &[LinkNote],
		content: &str
	) -> Vec<support_link_approvals::Model> {
		let links = guardrails::links(content)
			.expect("test step")
			.into_iter()
			.map(|link| {
				let target = guardrails::target(&link).expect("test step");
				(link, target)
			})
			.collect();
		let agent = SupportAgentSettings::default();
		open_approvals(db, message.ticket_id, message.id, links, notes, &agent)
			.await
			.expect("test step");
		SupportLinkApprovals::find()
			.filter(support_link_approvals::Column::MessageId.eq(message.id))
			.order_by_asc(support_link_approvals::Column::Id)
			.all(db)
			.await
			.expect("test step")
	}

	fn suggest(url: &str, reason: &str) -> Value {
		json!([{ "url": url, "reason": reason, "suggest_site": true }])
	}

	/// A domain no other run suggested, since the listing spans every ticket.
	fn fresh_site() -> String { format!("{}.com", Uuid::new_v4().simple()) }

	async fn pending(
		db: &DatabaseConnection,
		agent: &SupportAgentSettings,
		host: &str
	) -> Option<LinkSite> {
		let admin = staff(perm::ADMINISTRATOR);
		let mut found = pending_sites(db, agent, &admin).await.expect("test step");
		found.retain(|site| site.host.ends_with(host));
		assert!(found.len() <= 1, "{found:?}");
		found.pop()
	}

	#[tokio::test]
	async fn link_reasons_are_cleaned_and_saved_with_the_held_link() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let rows = hold_links(
			&db,
			&ticket,
			json!([
				"junk",
				{ "url": URL },
				{ "url": URL, "reason": 5 },
				{ "url": "https://other.example/x", "reason": "not in the reply" },
				{ "url": URL, "reason": " Wifi\n\u{0}drivers\tfor a@b.com ", "suggest_site": true },
				{ "url": "https://docs.google.com/d", "reason": "\n", "suggest_site": true },
				{ "url": "https://www.google.com/a", "reason": "x".repeat(300), "suggest_site": true }
			]),
			&format!("{URL} https://docs.google.com/d https://www.google.com/a https://plain.example/")
		)
		.await;
		let seen: Vec<_> = rows
			.iter()
			.map(|row| (row.reason.as_deref(), row.suggest_site))
			.collect();
		let long = "x".repeat(200);
		assert_eq!(seen, [
			(Some("Wifi drivers for <email>"), true),
			(None, false),
			(Some(long.as_str()), false),
			(None, false)
		]);
		assert!(notes(Value::Null, URL).is_empty());
		assert!(notes(json!("junk"), URL).is_empty());
	}

	#[tokio::test]
	async fn link_reasons_survive_a_draft() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let content = format!("Look at [Acer's site]({URL}).");
		let draft = say(&db, &ticket, SupportAuthorKind::Agent, &content).await;
		let id = draft.id;
		let saved = notes(suggest(URL, "Wifi drivers"), &content);
		let mut active: support_messages::ActiveModel = draft.into();
		active.draft_actions = Set(Some(drafts::actions(Uuid::nil(), &saved)));
		let draft = active.update(&db).await.expect("test step");
		drafts::queue(&db, &draft, json!({ "kind": "update", "fields": {} }))
			.await
			.expect("test step");
		let draft = SupportMessages::find_by_id(id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let kept = drafts::link_notes(&draft);
		let rows = hold_noted(&db, draft, &kept, &content).await;
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].reason.as_deref(), Some("Wifi drivers"));
		assert!(rows[0].suggest_site);
	}

	#[tokio::test]
	async fn suggested_sites_merge_www_and_skip_allowed_and_shared_ones() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let host = fresh_site();
		let mut agent = SupportAgentSettings::default();
		let bare = format!("https://{host}/old");
		hold_links(
			&db,
			&ticket,
			json!([{ "url": bare, "reason": "no" }]),
			&bare
		)
		.await;
		assert!(pending(&db, &agent, &host).await.is_none());
		hold_links(&db, &ticket, suggest(&bare, "first"), &bare).await;
		let www = format!("https://www.{host}/new");
		hold_links(&db, &ticket, suggest(&www, "second"), &www).await;
		let site = pending(&db, &agent, &host).await.expect("listed");
		assert_eq!((site.host.as_str(), site.asks), (host.as_str(), 2));
		assert_eq!(site.reason.as_deref(), Some("second"));
		assert_eq!((site.url.as_str(), site.ticket_id), (www.as_str(), ticket.id));
		assert_eq!(site.ticket_number, ticket.number);
		SupportLinkApprovals::update_many()
			.col_expr(
				support_link_approvals::Column::Status,
				Expr::cust("'denied'::support_link_approval_status")
			)
			.filter(support_link_approvals::Column::Url.eq(site.url))
			.exec(&db)
			.await
			.expect("test step");
		let left = pending(&db, &agent, &host).await.expect("still listed");
		assert_eq!((left.asks, left.reason.as_deref()), (1, Some("first")));
		agent.shared_hosts.push(format!("files.{host}"));
		assert!(pending(&db, &agent, &host).await.is_none());
		agent.shared_hosts.pop();
		agent.link_allowlist.push(host.clone());
		assert!(pending(&db, &agent, &host).await.is_none());
	}

	#[tokio::test]
	async fn only_suggested_sites_can_be_decided_on() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let host = fresh_site();
		let url = format!("https://{host}/a");
		let agent = SupportAgentSettings::default();
		let admin = staff(perm::ADMINISTRATOR);
		let decide = async |host: &str| site_to_decide(&db, &agent, &admin, host).await;
		assert!(matches!(
			decide(&host).await,
			Err(SupportError::NotFound)
		));
		hold_links(&db, &ticket, suggest(&url, "drivers"), &url).await;
		let refused = decide("docs.google.com").await.expect_err("shared");
		assert!(
			format!("{refused:?}").contains("shared_host"),
			"{refused:?}"
		);
		let site = decide(&format!("WWW.{host}"))
			.await
			.expect("pending");
		assert_eq!(site.host, host);
	}

	#[tokio::test]
	async fn sites_from_appeals_need_the_reports_permission() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let host = fresh_site();
		let url = format!("https://{host}/a");
		let agent = SupportAgentSettings::default();
		hold_links(&db, &ticket, suggest(&url, "drivers"), &url).await;
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.category = Set(Some("appeal".to_owned()));
		active.update(&db).await.expect("test step");
		let listed = async |bits: u64| {
			pending_sites(&db, &agent, &staff(bits))
				.await
				.expect("test step")
				.iter()
				.any(|site| site.host == host)
		};
		assert!(!listed(perm::VIEW_SUPPORT).await);
		assert!(listed(perm::VIEW_SUPPORT | perm::VIEW_REPORTS).await);
	}

	#[tokio::test]
	async fn a_dismissed_site_stays_dismissed() {
		let Some((db, ticket)) = scratch().await else {
			return;
		};
		let host = fresh_site();
		let url = format!("https://www.{host}/a");
		let agent = SupportAgentSettings::default();
		hold_links(&db, &ticket, suggest(&url, "drivers"), &url).await;
		let site = pending(&db, &agent, &host).await.expect("listed");
		dismiss_site(&db, site.host.clone())
			.await
			.expect("test step");
		dismiss_site(&db, site.host).await.expect("twice is fine");
		SupportLinkApprovals::delete_many()
			.filter(support_link_approvals::Column::TicketId.eq(ticket.id))
			.exec(&db)
			.await
			.expect("test step");
		hold_links(&db, &ticket, suggest(&url, "again"), &url).await;
		assert!(pending(&db, &agent, &host).await.is_none());
		let refused =
			site_to_decide(&db, &agent, &staff(perm::ADMINISTRATOR), &host).await;
		assert!(matches!(refused, Err(SupportError::NotFound)));
	}
}
