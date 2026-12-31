use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind, SupportTicketStatus},
	support_alerts,
	support_messages,
	support_tickets,
	user
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Set
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				filing,
				turns::{asks_for_person, raise_priority}
			},
			alerts,
			cards::Card,
			contacts,
			discord,
			events,
			guardrails::{self, HUMAN, SELF_HARM},
			held,
			localized,
			messages::{self, NewMessage},
			ownership::{self, Owner},
			persona,
			player::{announce_messages, announce_ticket},
			screening::SCREENED,
			settings::SupportAgentSettings,
			tickets,
			wait
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const NEEDS_HUMAN: &str = "needs_human";
pub(in crate::api) const GATHERING_EVENT: &str = "info_gathering";
const MAX_DETAIL: usize = 500;

pub(in crate::api) fn detail(text: Option<&str>) -> Option<String> {
	let text = text?.split_whitespace().collect::<Vec<_>>().join(" ");
	(!text.is_empty()).then(|| text.chars().take(MAX_DETAIL).collect())
}

pub(in crate::api) struct Handoff<'a> {
	pub(in crate::api) reason: &'a str,
	pub(in crate::api) note: Option<&'a str>,
	pub(in crate::api) run_id: Option<Uuid>,
	pub(in crate::api) turn_id: Option<Uuid>,
	pub(in crate::api) extra: Value
}

pub(in crate::api) enum Outcome {
	Handed {
		ticket: support_tickets::Model,
		note: Option<Box<support_messages::Model>>,
		line: Box<support_messages::Model>,
		queued: bool,
		alert: Option<Box<support_alerts::Model>>,
		user: Option<Box<user::Model>>
	},
	Stopped(support_tickets::Model),
	Skipped(support_tickets::Model)
}

impl Outcome {
	pub(in crate::api) fn ticket(&self) -> &support_tickets::Model {
		match self {
			Self::Handed { ticket, .. }
			| Self::Stopped(ticket)
			| Self::Skipped(ticket) => ticket
		}
	}
}

pub(super) async fn stop_gathering(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	reason: &str,
	extra: Value
) -> SupportResult<support_tickets::Model> {
	held::drop_held(db, ticket.id, GATHERING_EVENT).await?;
	let ticket_id = ticket.id;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.info_gathering_since = Set(None);
	active.updated_at = Set(Utc::now().fixed_offset());
	let ticket = active.update(db).await?;
	let mut data = json!({ "action": "stopped", "reason": reason });
	if let (Value::Object(data), Value::Object(extra)) = (&mut data, extra) {
		data.extend(extra);
	}
	events::write(db, ticket_id, None, GATHERING_EVENT, data).await?;
	Ok(ticket)
}

/// An unanswered self-harm message replaces the caller's reason, so no path can hand a
/// ticket over without the crisis help.
pub(in crate::api) async fn hand_off(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	mut handoff: Handoff<'_>
) -> SupportResult<Outcome> {
	if ticket.status == SupportTicketStatus::Closed {
		return Ok(Outcome::Skipped(ticket));
	}
	let agent_owned = ticket.assignment == Some(SupportAssignment::Agent);
	if !agent_owned && ticket.info_gathering_since.is_none() {
		if ticket.filing_since.is_some() && handoff.reason == SCREENED {
			return Ok(Outcome::Skipped(filing::cancel(db, ticket).await?));
		}
		return Ok(Outcome::Skipped(ticket));
	}
	if !guardrails::safety_reason(handoff.reason)
		&& asks_for_person(db, cipher, agent, &ticket).await? == Some(SELF_HARM)
	{
		handoff.reason = SELF_HARM;
	}
	let safety = guardrails::safety_reason(handoff.reason);
	let (ticket, alert) = if safety {
		let ticket = raise_priority(db, ticket, handoff.reason).await?;
		let alert = alerts::raise(
			db,
			alerts::SAFETY_THREAT,
			json!({ "ticket_id": ticket.id, "number": ticket.number })
		)
		.await?;
		(ticket, Some(Box::new(alert)))
	} else {
		(ticket, None)
	};
	if !agent_owned && !safety {
		let ticket = stop_gathering(db, ticket, handoff.reason, handoff.extra).await?;
		return Ok(Outcome::Stopped(ticket));
	}
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	let note = match handoff.note {
		Some(content) => Some(
			messages::insert(db, cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(SupportAuthorKind::Agent),
				content,
				internal: true,
				agent_run_id: handoff.run_id,
				..Default::default()
			})
			.await?
		),
		None => None
	};
	if !agent_owned {
		let ticket = stop_gathering(db, ticket, handoff.reason, handoff.extra).await?;
		let text = localized::crisis(ticket.language.as_deref());
		let line = messages::system_line(db, cipher, ticket.id, text).await?;
		let queued = discord::line_as(
			db,
			cipher,
			&contact,
			&ticket,
			text,
			json!([]),
			Card::system()
		)
		.await?;
		return Ok(Outcome::Handed {
			ticket,
			note: note.map(Box::new),
			line: Box::new(line),
			queued: queued.is_some(),
			alert,
			user: user.map(Box::new)
		});
	}
	let spoke = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Agent))
		.filter(messages::player_visible())
		.count(db)
		.await?
		> 0;
	let language = ticket.language.as_deref();
	let handed = if spoke {
		localized::handoff_agent(language)
	} else {
		localized::handoff_system(language)
	};
	let content = wait::with_wait(handed, language);
	let content = if safety {
		format!("{}\n\n{content}", localized::crisis(language))
	} else {
		content
	};
	let (text, line, card) = if spoke {
		let line = messages::insert(db, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Agent),
			content: &content,
			agent_run_id: handoff.run_id,
			..Default::default()
		})
		.await?;
		(content, line, Card::agent(persona::name(&ticket), None))
	} else {
		let line = messages::system_line(db, cipher, ticket.id, &content).await?;
		(content, line, Card::system())
	};
	let queued =
		discord::line_as(db, cipher, &contact, &ticket, &text, json!([]), card).await?;
	let mut data = json!({
		"reason": handoff.reason,
		"run_id": handoff.run_id,
		"turn_id": handoff.turn_id,
		"note_message_id": note.as_ref().map(|note| note.id),
	});
	if let (Value::Object(data), Value::Object(extra)) = (&mut data, handoff.extra) {
		data.extend(extra);
	}
	let files = filing::due(db, &ticket, handoff.reason).await?;
	data[filing::OFFERED] = files.into();
	let ticket =
		ownership::set_owner(db, ticket, Owner::UpForGrabs, None, "handoff", data)
			.await?;
	let ticket = if files {
		filing::offer(db, ticket).await?
	} else {
		ticket
	};
	let ticket = if ticket.status == SupportTicketStatus::Pending
		|| ((safety || handoff.reason == HUMAN)
			&& ticket.status == SupportTicketStatus::Resolved)
	{
		tickets::reopen(db, ticket, None, "handoff", None)
			.await?
			.ticket
	} else {
		ticket
	};
	let ticket = if ticket.tags.iter().any(|tag| tag == NEEDS_HUMAN) {
		ticket
	} else {
		let previous = ticket.tags.clone();
		let mut tags = previous.clone();
		tags.push(NEEDS_HUMAN.to_owned());
		let ticket_id = ticket.id;
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.tags = Set(tags);
		let ticket = active.update(db).await?;
		events::write(
			db,
			ticket_id,
			None,
			"tag",
			json!({ "from": previous, "to": ticket.tags, "by": "handoff" })
		)
		.await?;
		ticket
	};
	Ok(Outcome::Handed {
		ticket,
		note: note.map(Box::new),
		line: Box::new(line),
		queued: queued.is_some(),
		alert,
		user: user.map(Box::new)
	})
}

pub(in crate::api) async fn after(state: &ApiState, outcome: &Outcome) {
	let runtime = &state.support_runtime;
	match outcome {
		Outcome::Handed {
			ticket,
			note,
			line,
			queued,
			alert,
			user
		} => {
			if *queued {
				runtime.stream().wake();
			}
			runtime.staff_events().ticket_updated(ticket);
			if let Some(note) = note {
				runtime.staff_events().message(ticket, note);
			}
			runtime.staff_events().message(ticket, line);
			if let Some(user) = user {
				announce_messages(state, user, ticket, vec![(**line).clone()]).await;
				announce_ticket(state, user, ticket).await;
			}
			if let Some(alert) = alert {
				alerts::announce(runtime, alert);
			}
			runtime.agent_events().file_bug(ticket);
		}
		Outcome::Stopped(ticket) => runtime.staff_events().ticket_updated(ticket),
		Outcome::Skipped(_) => {}
	}
}
