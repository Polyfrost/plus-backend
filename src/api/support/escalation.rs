use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAuthorKind, SupportChannel, SupportTicketStatus},
	support_alerts,
	support_events,
	support_messages,
	support_projects,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			alerts::{self, ESCALATION_OVERDUE, ESCALATION_UNREACHABLE},
			away,
			events,
			messages::{self, NewMessage},
			push::{self, Audience, PushKind},
			staff::access::owner_of,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const NEEDS_DEV: &str = "needs_dev";
pub(super) const EVENT_KIND: &str = "escalate";
const ESCALATED: &str = "escalate";
const CLEARED: &str = "cleared";
const BATCH: u64 = 200;
const ALERT_KINDS: [&str; 2] = [ESCALATION_UNREACHABLE, ESCALATION_OVERDUE];
const OVERDUE_PENDING_SQL: &str = "NOT EXISTS (SELECT 1 FROM support_alerts a WHERE \
                                   a.kind = 'escalation_overdue' AND \
                                   a.data->>'ticket_id' = support_tickets.id::text AND \
                                   a.created_at >= support_tickets.escalated_at)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Escalator {
	Staff(i32),
	Agent(Uuid)
}

impl Escalator {
	fn user_id(self) -> Option<i32> {
		match self {
			Self::Staff(id) => Some(id),
			Self::Agent(_) => None
		}
	}
}

pub(super) struct Escalated {
	pub(super) ticket: support_tickets::Model,
	pub(super) note: Option<support_messages::Model>,
	pub(super) notified: Option<i32>,
	alert: Option<support_alerts::Model>
}

pub(super) struct Cleared {
	pub(super) ticket: support_tickets::Model,
	alerts: Vec<support_alerts::Model>
}

fn with_tag(tags: &[String], add: bool) -> Vec<String> {
	let tagged = tags.iter().any(|tag| tag == NEEDS_DEV);
	match (add, tagged) {
		(true, false) => {
			let mut tags = tags.to_vec();
			tags.push(NEEDS_DEV.to_owned());
			tags
		}
		(false, true) => tags
			.iter()
			.filter(|tag| *tag != NEEDS_DEV)
			.cloned()
			.collect(),
		_ => tags.to_vec()
	}
}

async fn reachable_maintainer(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Option<i32>, DbErr> {
	let Some(project_id) = ticket.project_ids.first() else {
		return Ok(None);
	};
	let Some(project) = SupportProjects::find_by_id(*project_id).one(db).await? else {
		return Ok(None);
	};
	for user_id in project.maintainer_ids {
		if away::is_away(db, user_id).await? {
			continue;
		}
		if push::still_staff(db, user_id).await?.is_some() {
			return Ok(Some(user_id));
		}
	}
	Ok(None)
}

pub(super) async fn escalate(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	by: Escalator,
	note: Option<&str>
) -> SupportResult<Escalated> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if ticket.escalated_at.is_some() {
		return Err(SupportError::conflict(
			"already_escalated",
			"This ticket is already waiting on a developer"
		));
	}
	let note = match note {
		Some(content) => Some(
			messages::insert(db, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(match by {
					Escalator::Staff(_) => SupportAuthorKind::Staff,
					Escalator::Agent(_) => SupportAuthorKind::Agent
				}),
				author_user_id: by.user_id(),
				channel: Some(SupportChannel::Panel),
				content,
				internal: true,
				agent_run_id: match by {
					Escalator::Agent(run_id) => Some(run_id),
					Escalator::Staff(_) => None
				},
				..Default::default()
			})
			.await?
		),
		None => None
	};
	let now = Utc::now().fixed_offset();
	let previous_tags = ticket.tags.clone();
	let tags = with_tag(&ticket.tags, true);
	let tagged = tags != previous_tags;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.escalated_at = Set(Some(now));
	active.tags = Set(tags);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	let notified = reachable_maintainer(db, &ticket).await?;
	let mut data = json!({
		"action": ESCALATED,
		"project_id": ticket.project_ids.first(),
		"note_message_id": note.as_ref().map(|note| note.id),
		"notified_user_id": notified,
	});
	if let Escalator::Agent(run_id) = by {
		data["run_id"] = json!(run_id);
	}
	events::write(db, ticket_id, by.user_id(), EVENT_KIND, data).await?;
	if tagged {
		events::write(
			db,
			ticket_id,
			by.user_id(),
			"tag",
			json!({ "from": previous_tags, "to": ticket.tags, "by": EVENT_KIND })
		)
		.await?;
	}
	let alert = match notified {
		Some(_) => None,
		None => Some(
			alerts::raise(
				db,
				ESCALATION_UNREACHABLE,
				json!({
					"ticket_id": ticket.id,
					"number": ticket.number,
					"project_id": ticket.project_ids.first(),
				})
			)
			.await?
		)
	};
	Ok(Escalated {
		ticket,
		note,
		notified,
		alert
	})
}

pub(super) fn after_escalate(state: &ApiState, escalated: &Escalated) {
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&escalated.ticket);
	if let Some(note) = &escalated.note {
		runtime.staff_events().message(&escalated.ticket, note);
	}
	if let Some(user_id) = escalated.notified {
		push::notify(state, user_id, PushKind::Escalation, &escalated.ticket);
	}
	if let Some(alert) = &escalated.alert {
		alerts::announce(runtime, alert);
	}
}

async fn open_alerts(
	db: &impl ConnectionTrait,
	ticket_id: Option<Uuid>
) -> Result<Vec<support_alerts::Model>, DbErr> {
	let mut select = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.is_in(ALERT_KINDS))
		.filter(support_alerts::Column::ResolvedAt.is_null());
	if let Some(ticket_id) = ticket_id {
		select = select.filter(Expr::cust_with_values(
			"support_alerts.data->>'ticket_id' = $1",
			[ticket_id.to_string()]
		));
	}
	select
		.order_by_asc(support_alerts::Column::CreatedAt)
		.limit(BATCH)
		.all(db)
		.await
}

pub(super) async fn clear(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	by: &str,
	message_id: Option<i64>
) -> Result<Option<Cleared>, DbErr> {
	if ticket.escalated_at.is_none() {
		return Ok(None);
	}
	let now = Utc::now().fixed_offset();
	let previous_tags = ticket.tags.clone();
	let tags = with_tag(&ticket.tags, false);
	let tagged = tags != previous_tags;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.escalated_at = Set(None);
	active.tags = Set(tags);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	events::write(
		db,
		ticket_id,
		actor,
		EVENT_KIND,
		json!({ "action": CLEARED, "by": by, "message_id": message_id })
	)
	.await?;
	if tagged {
		events::write(
			db,
			ticket_id,
			actor,
			"tag",
			json!({ "from": previous_tags, "to": ticket.tags, "by": EVENT_KIND })
		)
		.await?;
	}
	let mut resolved = Vec::new();
	for alert in open_alerts(db, Some(ticket_id)).await? {
		resolved.push(alerts::resolve(db, alert).await?);
	}
	Ok(Some(Cleared {
		ticket,
		alerts: resolved
	}))
}

pub(super) fn after_clear(state: &ApiState, cleared: &Cleared) {
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&cleared.ticket);
	for alert in &cleared.alerts {
		alerts::announce(runtime, alert);
	}
}

pub(super) async fn maintains_any(
	db: &impl ConnectionTrait,
	user_id: i32,
	project_ids: &[Uuid]
) -> Result<bool, DbErr> {
	if project_ids.is_empty() {
		return Ok(false);
	}
	Ok(SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(project_ids.to_vec()))
		.filter(Expr::cust_with_values(
			"$1 = ANY(support_projects.maintainer_ids)",
			[user_id]
		))
		.count(db)
		.await?
		> 0)
}

async fn answer(
	state: &ApiState,
	author: i32,
	message: &support_messages::Model
) -> SupportResult<()> {
	if message.author_kind != SupportAuthorKind::Staff || message.deleted_at.is_some() {
		return Ok(());
	}
	let txn = state.database.begin().await?;
	let Some(ticket) = SupportTickets::find_by_id(message.ticket_id)
		.lock_exclusive()
		.one(&txn)
		.await?
	else {
		return Ok(());
	};
	let Some(escalated_at) = ticket.escalated_at else {
		return Ok(());
	};
	if message.created_at < escalated_at
		|| !maintains_any(&txn, author, &ticket.project_ids).await?
	{
		return Ok(());
	}
	let owner = owner_of(&ticket);
	let Some(cleared) =
		clear(&txn, ticket, Some(author), "maintainer", Some(message.id)).await?
	else {
		return Ok(());
	};
	txn.commit().await?;
	after_clear(state, &cleared);
	if message.internal
		&& let Some(owner) = owner
		&& owner != author
	{
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			&cleared.ticket,
			Some(format!(
				"A developer answered on ticket #{}.",
				cleared.ticket.number
			))
		);
	}
	Ok(())
}

pub(in crate::api) async fn after_team_message(
	state: &ApiState,
	author: i32,
	message: &support_messages::Model
) {
	if let Err(error) = answer(state, author, message).await {
		tracing::warn!(%error, "couldn't clear an escalation after a maintainer's answer");
	}
}

pub(super) async fn note_of(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model
) -> SupportResult<Option<String>> {
	if ticket.escalated_at.is_none() {
		return Ok(None);
	}
	let Some(event) = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(EVENT_KIND))
		.order_by_desc(support_events::Column::Id)
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	if event.data.get("action").and_then(Value::as_str) != Some(ESCALATED) {
		return Ok(None);
	}
	let Some(message_id) = event.data.get("note_message_id").and_then(Value::as_i64)
	else {
		return Ok(None);
	};
	let Some(note) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(None);
	};
	if note.ticket_id != ticket.id || note.deleted_at.is_some() {
		return Ok(None);
	}
	Ok(Some(cipher.decrypt(&note.content)?))
}

async fn raise_overdue(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let secs = state.settings.get().support.escalation_overdue_secs;
	let cutoff = Utc::now() - TimeDelta::seconds(secs as i64);
	let overdue = SupportTickets::find()
		.filter(support_tickets::Column::EscalatedAt.lte(cutoff.fixed_offset()))
		.filter(support_tickets::Column::Status.is_in(tickets::UNSOLVED))
		.filter(Expr::cust(OVERDUE_PENDING_SQL))
		.order_by_asc(support_tickets::Column::EscalatedAt)
		.limit(BATCH)
		.all(db)
		.await?;
	for ticket in overdue {
		let alert = alerts::raise(
			db,
			ESCALATION_OVERDUE,
			json!({
				"ticket_id": ticket.id,
				"number": ticket.number,
				"project_id": ticket.project_ids.first(),
				"escalated_at": ticket.escalated_at,
			})
		)
		.await?;
		alerts::announce(&state.support_runtime, &alert);
	}
	Ok(())
}

async fn settle_alerts(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	for alert in open_alerts(db, None).await? {
		let ticket_id = alert
			.data
			.get("ticket_id")
			.and_then(Value::as_str)
			.and_then(|id| Uuid::parse_str(id).ok());
		let live = match ticket_id {
			Some(id) => tickets::by_id(db, id).await?.is_some_and(|ticket| {
				ticket.escalated_at.is_some()
					&& tickets::UNSOLVED.contains(&ticket.status)
			}),
			None => false
		};
		if !live {
			let resolved = alerts::resolve(db, alert).await?;
			alerts::announce(&state.support_runtime, &resolved);
		}
	}
	Ok(())
}

pub(super) async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	settle_alerts(state).await?;
	raise_overdue(state).await
}
