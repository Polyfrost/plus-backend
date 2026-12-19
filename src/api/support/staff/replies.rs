use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportChannel,
		SupportDeliveryKind,
		SupportDeliveryStatus,
		SupportTicketStatus
	},
	support_contacts,
	support_deliveries,
	support_messages,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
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
		support::{
			SupportError,
			SupportResult,
			agent::tracked,
			cards::{CARD, Card},
			contacts,
			copy,
			deliveries,
			discord::{self, Say},
			escalation,
			events,
			held,
			kb,
			localized,
			macros,
			messages::{self, NewMessage},
			ownership::{self, Owner},
			persona,
			player::{announce_messages, announce_ticket},
			push::{Audience, PushKind},
			realtime,
			requests,
			solve_check,
			staff::{
				MessagePath,
				TicketPath,
				access::{
					Need,
					NoteGate,
					Ownership,
					StaffGate,
					SupportStaff,
					TicketAccess,
					owner_of,
					ownership_of
				},
				images,
				public_name,
				views::{StaffAttachment, StaffMessage, staff_message}
			},
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) const MESSAGE_DELETED: &str = "message_deleted";
const SPLIT_REPLY: &str = "split_reply";

pub(in crate::api) const PART: &str = "part";
pub(in crate::api) const DISCORD_ID: &str = "discord_message_id";
const MAX_PARTS: usize = 6;
const FENCE: &str = "```";

/// Splits an agent reply into the chat messages a person would send: one per
/// line, blank lines dropped, a code block kept whole. A reply that would need
/// more than [`MAX_PARTS`] messages stays one message.
pub(in crate::api) fn reply_parts(content: &str) -> Vec<String> {
	let mut parts = Vec::new();
	let mut block: Option<(String, usize)> = None;
	for line in content.lines() {
		let (run, info) = fence(line);
		match &mut block {
			Some((code, open)) => {
				code.push('\n');
				code.push_str(line);
				if run >= *open && info.trim().is_empty() {
					parts.extend(block.take().map(|(code, _)| code));
				}
			}
			None if run > 0 => block = Some((line.to_owned(), run)),
			None if line.trim().is_empty() => {}
			None => parts.push(line.trim_end().to_owned())
		}
	}
	parts.extend(block.map(|(code, _)| code));
	if parts.len() > 1 && parts.len() <= MAX_PARTS {
		parts
	} else {
		vec![content.to_owned()]
	}
}

/// The length of the backtick run that opens or closes a code block on `line`,
/// or 0, and the text after it. A fence's info string can't hold a backtick.
fn fence(line: &str) -> (usize, &str) {
	let trimmed = line.trim_start();
	let rest = trimmed.trim_start_matches('`');
	let run = trimmed.len() - rest.len();
	if run >= FENCE.len() && !rest.contains('`') {
		(run, rest)
	} else {
		(0, rest)
	}
}

fn typing_gap(part: &str) -> TimeDelta {
	let chars = i64::try_from(part.chars().count()).unwrap_or(i64::MAX);
	TimeDelta::milliseconds(800 + 35 * chars.min(1_000)).min(TimeDelta::seconds(4))
}

pub(in crate::api) fn part_of(delivery: &support_deliveries::Model) -> Option<u64> {
	delivery.payload.get(PART).and_then(Value::as_u64)
}

pub(in crate::api) struct Reply<'a> {
	pub(in crate::api) author_kind: SupportAuthorKind,
	pub(in crate::api) author_user_id: Option<i32>,
	pub(in crate::api) card: Option<Card>,
	pub(in crate::api) content: &'a str,
	pub(in crate::api) macro_id: Option<Uuid>,
	pub(in crate::api) article_id: Option<Uuid>,
	pub(in crate::api) agent_run_id: Option<Uuid>,
	pub(in crate::api) keep_status: bool,
	pub(in crate::api) offers_fix: bool
}

pub(in crate::api) struct SentReply {
	pub(in crate::api) ticket: support_tickets::Model,
	pub(in crate::api) message: support_messages::Model,
	pub(in crate::api) user: Option<user::Model>,
	pub(in crate::api) discord_delivery: Option<Uuid>
}

pub(in crate::api) fn next_status(
	status: SupportTicketStatus,
	keep_status: bool
) -> SupportTicketStatus {
	match status {
		SupportTicketStatus::OnHold | SupportTicketStatus::Resolved => status,
		_ if keep_status => status,
		_ => SupportTicketStatus::Pending
	}
}

fn solved_buttons(ticket: &support_tickets::Model, message: &support_messages::Model) -> Value {
	let team = matches!(
		message.author_kind,
		SupportAuthorKind::Staff | SupportAuthorKind::Agent
	);
	if team && message.offers_fix && realtime::status_unsolved(ticket.status) {
		json!([discord::solved_row(ticket.id)])
	} else {
		json!([])
	}
}

async fn macro_article(
	db: &impl ConnectionTrait,
	macro_id: Uuid
) -> SupportResult<Option<Uuid>> {
	let Some(link) = SupportMacros::find_by_id(macro_id)
		.one(db)
		.await?
		.and_then(|found| found.kb_url)
	else {
		return Ok(None);
	};
	let articles = SupportKbArticles::find().all(db).await?;
	Ok(kb::article_for_link(&articles, &link).map(|article| article.id))
}

pub(in crate::api) async fn send_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	let message = insert_reply(db, cipher, &ticket, &reply).await?;
	deliver_held(db, cipher, ticket, message, reply).await
}

async fn insert_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	reply: &Reply<'_>
) -> SupportResult<support_messages::Model> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let article_id = match (reply.article_id, reply.macro_id) {
		(Some(id), _) => Some(id),
		(None, Some(macro_id)) if reply.author_kind != SupportAuthorKind::Agent =>
			macro_article(db, macro_id).await?,
		(None, _) => None
	};
	Ok(messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(reply.author_kind),
		author_user_id: reply.author_user_id,
		channel: Some(SupportChannel::Panel),
		content: reply.content,
		macro_id: reply.macro_id,
		article_id,
		agent_run_id: reply.agent_run_id,
		offers_fix: reply.offers_fix,
		..Default::default()
	})
	.await?)
}

pub(in crate::api) async fn deliver_held(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	message: support_messages::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	deliver_reply(db, cipher, ticket, contact, message, reply).await
}

async fn deliver_reply(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	contact: support_contacts::Model,
	message: support_messages::Model,
	reply: Reply<'_>
) -> SupportResult<SentReply> {
	let agent = reply.author_kind == SupportAuthorKind::Agent;
	let disclose = agent && !ticket.ai_disclosed && !message.internal;
	let (message, content) = if disclose {
		let content = format!(
			"{}\n\n{}",
			localized::answering(ticket.language.as_deref(), persona::name(&ticket)),
			reply.content
		);
		let mut active: support_messages::ActiveModel = message.into();
		active.content = Set(cipher.encrypt(&content));
		(active.update(db).await?, content)
	} else {
		(message, reply.content.to_owned())
	};
	let card = match reply.card.clone() {
		Some(card) => card,
		None if agent => Card::agent(
			persona::name(&ticket),
			disclose.then(|| {
				localized::answering(ticket.language.as_deref(), persona::name(&ticket))
			})
		),
		None => Card::system()
	};
	let discord_delivery = match discord::route(db, &ticket, &contact).await? {
		Some(route) => {
			let text = if disclose { reply.content } else { content.as_str() };
			let parts = if agent && !message.internal {
				reply_parts(text)
			} else {
				vec![text.to_owned()]
			};
			let split = parts.len() > 1;
			let last = parts.len() - 1;
			let buttons = solved_buttons(&ticket, &message);
			let solved = buttons.as_array().is_some_and(|rows| !rows.is_empty());
			let mut due = Utc::now();
			let mut first = None;
			for (index, part) in parts.iter().enumerate() {
				let ends = index == last;
				let mut extra = json!({});
				extra[discord::SOLVED_BUTTONS] = json!(solved && ends);
				if split {
					extra[PART] = json!(index);
				}
				let id = discord::say(db, cipher, &route.discord_user_id, Say {
					message_id: Some(message.id),
					components: if ends { buttons.clone() } else { json!([]) },
					card: if index == 0 {
						card.clone()
					} else {
						Card {
							name: None,
							label: None,
							..card.clone()
						}
					},
					extra,
					..Say::text(Some(ticket.id), part)
				})
				.await?;
				if index > 0 {
					due += typing_gap(part);
					SupportDeliveries::update_many()
						.col_expr(
							support_deliveries::Column::NextAttemptAt,
							Expr::value(due.fixed_offset())
						)
						.filter(support_deliveries::Column::Id.eq(id))
						.exec(db)
						.await?;
				}
				if solved && ends {
					discord::drop_older_solved_buttons(db, ticket.id, id).await?;
				}
				first.get_or_insert(id);
			}
			first
		}
		None => None
	};

	let now = Utc::now().fixed_offset();
	let previous = ticket.status;
	let owner_replied = reply.author_kind == SupportAuthorKind::Staff
		&& reply.author_user_id.is_some()
		&& reply.author_user_id == owner_of(&ticket);
	let automatic = reply.author_kind == SupportAuthorKind::Auto;
	let gathering = reply.author_kind == SupportAuthorKind::Agent
		&& ticket.info_gathering_since.is_some();
	let owes_work = ticket.assignment == Some(SupportAssignment::Agent)
		&& tracked::unfinished(db, ticket.id).await?.owes_work();
	let status = next_status(
		previous,
		reply.keep_status || automatic || gathering || owes_work
	);
	let first_response = ticket.first_response_at.is_none() && !automatic;
	let asked = (reply.author_kind == SupportAuthorKind::Agent)
		.then(|| solve_check::mark_asked(&ticket, now))
		.flatten();
	let mut active: support_tickets::ActiveModel = ticket.into();
	if let Some(check) = asked {
		active.solve_check = Set(Some(check));
	}
	if disclose {
		active.ai_disclosed = Set(true);
	}
	active.status = Set(status);
	active.updated_at = Set(now);
	if !automatic {
		active.last_reply_at = Set(Some(now));
		active.pending_since = Set(None);
		active.reminded_at = Set(None);
		active.greeting_hold_at = Set(None);
	}
	if first_response {
		active.first_response_at = Set(Some(now));
	}
	let stops_gathering = owner_replied && active.info_gathering_since.as_ref().is_some();
	if owner_replied {
		active.owner_last_reply_at = Set(Some(now));
		active.info_gathering_since = Set(None);
	}
	let ticket = active.update(db).await?;
	if stops_gathering {
		held::drop_held(db, ticket.id, "gathering_stopped").await?;
	}
	if status != previous {
		events::write(
			db,
			ticket.id,
			reply.author_user_id,
			"status",
			json!({ "from": previous, "to": status, "reason": "reply", "message_id": message.id })
		)
		.await?;
	}
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(db).await?,
		None => None
	};
	Ok(SentReply {
		ticket,
		message,
		user,
		discord_delivery
	})
}

pub(in crate::api) async fn after_reply(state: &ApiState, sent: &SentReply) {
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().ticket_updated(&sent.ticket);
	runtime.staff_events().message(&sent.ticket, &sent.message);
	let Some(user) = &sent.user else {
		return;
	};
	announce_messages(state, user, &sent.ticket, vec![sent.message.clone()]).await;
	announce_ticket(state, user, &sent.ticket).await;
	if sent.discord_delivery.is_none()
		&& sent.message.author_kind != SupportAuthorKind::Auto
		&& realtime::client_connected(state, user.minecraft_uuid).await
		&& let Err(error) =
			tickets::start_pending_clock(&state.database, &sent.ticket).await
	{
		tracing::warn!(error = %error, "couldn't start a support reply clock");
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PostStaffMessage {
	content: String,
	#[serde(default)]
	internal: bool,
	#[serde(default)]
	to_agent: bool,
	macro_id: Option<Uuid>,
	article_id: Option<Uuid>,
	#[serde(default)]
	as_helper: bool,
	#[serde(default)]
	triage: bool,
	#[serde(default)]
	offers_fix: bool,
	#[serde(default)]
	image_ids: Vec<Uuid>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EditStaffMessage {
	content: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PostedStaffMessage {
	message: StaffMessage,
	attachments: Vec<StaffAttachment>,
	claimed: bool
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("postSupportStaffMessage")
		.summary("Reply on a ticket, or add a note or whisper")
		.description(
			"`internal` adds a note; `to_agent` adds a whisper (always internal). A \
			 public reply goes to the player in game and in the launcher, and on \
			 Discord when their latest message there came from Discord, and moves the \
			 ticket to `pending` unless it's `on_hold` or `resolved`. The first public \
			 reply on an up-for-grabs ticket claims it unless `triage`, `as_helper` or \
			 a triage macro is used. `409 not_owner` when someone else owns the ticket \
			 and `as_helper` isn't set; `409 agent_owner` on an agent-owned ticket, \
			 except a helper reply from a `SUPPORT_DEV` maintainer of the ticket's \
			 project; `409 closed` on a closed ticket. Notes, whispers and helper \
			 replies need `MANAGE_SUPPORT` or `SUPPORT_DEV` on the ticket; other public \
			 replies need `MANAGE_SUPPORT`. A macro's actions apply only on a reply \
			 that isn't a helper reply and comes from `MANAGE_SUPPORT`. `offers_fix` \
			 marks a public reply that offers a fix (the panel's \"Send and ask if \
			 fixed\"): on Discord it carries the It's fixed and I fixed it myself \
			 buttons, and the buttons leave older fix offers on the ticket. Ignored on \
			 notes and whispers. `image_ids` takes up to 4 images uploaded to this \
			 ticket through `POST /admin/support/tickets/{id}/images`; `content` may \
			 be empty when there are images. A reply's images go to the player in \
			 game and on Discord; a note's or whisper's stay with the team. \
			 `attachments` lists the images now on the message. `422 \
			 too_many_images` over 4, `422 image_missing` when an image expired, was \
			 already used or belongs to another ticket."
		)
		.tag("support")
}

pub(super) fn check_content(content: &str, max: usize) -> SupportResult<()> {
	if content.trim().is_empty() {
		return Err(SupportError::invalid("The message is empty"));
	}
	if content.chars().count() > max {
		return Err(SupportError::unprocessable(
			"too_long",
			format!("Messages can be at most {max} characters")
		));
	}
	Ok(())
}

async fn locked_ticket(
	db: &impl ConnectionTrait,
	id: Uuid
) -> SupportResult<support_tickets::Model> {
	SupportTickets::find_by_id(id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

fn check_public(
	staff: &SupportStaff,
	access: TicketAccess,
	ticket: &support_tickets::Model,
	as_helper: bool
) -> SupportResult<()> {
	if !access.manage && !(access.maintainer && as_helper) {
		return Err(SupportError::Forbidden(
			"Without MANAGE_SUPPORT, public replies go out as helper replies"
		));
	}
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	if ownership_of(ticket) == Ownership::Agent && !(as_helper && access.maintainer) {
		return Err(SupportError::conflict(
			"agent_owner",
			"The agent owns this ticket. Take over, or whisper to the agent."
		));
	}
	if let Some(owner) = owner_of(ticket)
		&& owner != staff.user.id
		&& !as_helper
	{
		return Err(SupportError::conflict(
			"not_owner",
			"Someone else owns this ticket. Reply as helper, or ask them to hand it \
			 over."
		));
	}
	Ok(())
}

pub(super) async fn post_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<PostStaffMessage>
) -> SupportResult<(StatusCode, Json<PostedStaffMessage>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let image_ids = images::check_ids(&body.image_ids)?;
	if image_ids.is_empty() || !body.content.trim().is_empty() {
		check_content(&body.content, settings.support.limits.max_message_chars)?;
	}
	let internal = body.internal || body.to_agent;
	let macro_triage = match body.macro_id {
		Some(id) =>
			SupportMacros::find_by_id(id)
				.one(&state.database)
				.await?
				.ok_or_else(|| SupportError::invalid("That macro doesn't exist"))?
				.triage,
		None => false
	};

	if let Some(id) = body.article_id
		&& SupportKbArticles::find_by_id(id)
			.one(&state.database)
			.await?
			.is_none()
	{
		return Err(SupportError::invalid("That help article doesn't exist"));
	}

	let txn = state.database.begin().await?;
	let ticket = locked_ticket(&txn, path.id).await?;
	let access = staff.require(&txn, &ticket, Need::Note).await?;
	if internal {
		let message = messages::insert(&txn, cipher, NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(SupportAuthorKind::Staff),
			author_user_id: Some(staff.user.id),
			channel: Some(SupportChannel::Panel),
			content: &body.content,
			internal: true,
			to_agent: body.to_agent,
			macro_id: body.macro_id,
			..Default::default()
		})
		.await?;
		let added =
			images::attach(&txn, &state.s3_bucket, &ticket, &message, &image_ids).await?;
		txn.commit().await?;
		state
			.support_runtime
			.staff_events()
			.message(&ticket, &message);
		escalation::after_team_message(&state, staff.user.id, &message).await;
		let message = staff_message(&state.database, cipher, &ticket, message).await?;
		return Ok((
			StatusCode::CREATED,
			Json(PostedStaffMessage {
				message,
				attachments: added.iter().map(StaffAttachment::from).collect(),
				claimed: false
			})
		));
	}

	check_public(&staff, access, &ticket, body.as_helper)?;
	let claims = access.manage
		&& ownership_of(&ticket) == Ownership::UpForGrabs
		&& !body.as_helper
		&& !body.triage
		&& !macro_triage;
	let ticket = if claims {
		let me = staff.user.id;
		ownership::set_owner(
			&txn,
			ticket,
			Owner::Claimed(me),
			Some(me),
			"claim",
			json!({ "auto": true })
		)
		.await?
	} else {
		ticket
	};
	let name = contacts::display_name(&staff.user);
	let shown = public_name::shown_name(&txn, &staff.user).await?;
	let mut reply = Reply {
		author_kind: SupportAuthorKind::Staff,
		author_user_id: Some(staff.user.id),
		card: Some(Card::staff(&shown)),
		content: &body.content,
		macro_id: body.macro_id,
		article_id: body.article_id,
		agent_run_id: None,
		keep_status: false,
		offers_fix: body.offers_fix
	};
	let message = insert_reply(&txn, cipher, &ticket, &reply).await?;
	let added =
		images::attach(&txn, &state.s3_bucket, &ticket, &message, &image_ids).await?;
	if let Some(card) = reply.card.as_mut() {
		card.files = images::card_files(&added);
	}
	let mut sent = deliver_held(&txn, cipher, ticket, message, reply).await?;
	let applied = macros::on_staff_send(
		&txn,
		cipher,
		sent.ticket.clone(),
		body.macro_id,
		staff.user.id,
		access.manage && !body.as_helper
	)
	.await?;
	txn.commit().await?;
	sent.ticket = applied.ticket;
	after_reply(&state, &sent).await;
	requests::announce(&state, &sent.ticket, &applied.requests).await;
	escalation::after_team_message(&state, staff.user.id, &sent.message).await;
	if body.as_helper
		&& let Some(owner) = owner_of(&sent.ticket)
		&& owner != staff.user.id
	{
		state.support_runtime.push().ticket(
			Audience::User(owner),
			PushKind::OwnerReply,
			&sent.ticket,
			Some(copy::helper_replied(&name, sent.ticket.number))
		);
	}
	if body.macro_id.is_some() {
		state
			.support_runtime
			.staff_events()
			.messages(&sent.ticket, &applied.lines);
		if let Some(user) = &sent.user {
			announce_messages(&state, user, &sent.ticket, applied.lines).await;
		}
	}
	let message =
		staff_message(&state.database, cipher, &sent.ticket, sent.message).await?;
	Ok((
		StatusCode::CREATED,
		Json(PostedStaffMessage {
			message,
			attachments: added.iter().map(StaffAttachment::from).collect(),
			claimed: claims
		})
	))
}

pub(super) fn edit_doc(op: TransformOperation) -> TransformOperation {
	op.id("editSupportStaffMessage")
		.summary("Edit a team message")
		.description(
			"Your own replies and notes can be edited at any time; others' need \
			 `ADMINISTRATOR`. The edit is pushed to Discord and in game; if Discord \
			 can't be updated, the ticket gets a `discord_update_failed` event. A reply \
			 still waiting to go out on Discord goes out with the new text. `409 \
			 split_reply` when the reply went out as several Discord messages: delete \
			 it and send a new one instead."
		)
		.tag("support")
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportStaffMessage")
		.summary("Delete a team message")
		.description(
			"Your own replies and notes can be deleted at any time; others' need \
			 `ADMINISTRATOR`, except agent messages, which `MANAGE_SUPPORT` can delete. \
			 The message is removed on Discord and leaves a placeholder line in game. A \
			 reply still waiting to go out on Discord is dropped. Deleting a pending \
			 agent draft or an agent reply held for link approval discards it: it never \
			 goes out, the actions waiting with it are dropped, its open link approvals \
			 are cancelled, and the ticket gets an `agent_draft` `discarded` event (for \
			 a draft) and a `link_approval` `dropped` event with reason `discarded` \
			 (for a held reply)."
		)
		.tag("support")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
	Edit,
	Delete
}

fn may_change(
	staff: &SupportStaff,
	access: TicketAccess,
	message: &support_messages::Model,
	change: Change
) -> SupportResult<()> {
	let admin = staff.holds(perm::ADMINISTRATOR);
	let allowed = match message.author_kind {
		SupportAuthorKind::Contact | SupportAuthorKind::System => {
			return Err(SupportError::Forbidden(
				"Only team messages can be changed here"
			));
		}
		SupportAuthorKind::Staff if message.author_user_id == Some(staff.user.id) =>
			access.can_note(),
		SupportAuthorKind::Agent if change == Change::Delete => access.manage,
		SupportAuthorKind::Staff | SupportAuthorKind::Agent | SupportAuthorKind::Auto =>
			admin,
	};
	if allowed || admin {
		Ok(())
	} else {
		Err(SupportError::Forbidden("You can't change this message"))
	}
}

async fn original_delivery(
	db: &impl ConnectionTrait,
	message_id: i64
) -> SupportResult<Option<support_deliveries::Model>> {
	Ok(SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Sent))
		.filter(Expr::cust("COALESCE(payload->>'part', '0') = '0'"))
		.order_by_desc(support_deliveries::Column::CreatedAt)
		.limit(1)
		.one(db)
		.await?)
}

async fn is_split(db: &impl ConnectionTrait, message_id: i64) -> SupportResult<bool> {
	Ok(SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(Expr::cust("payload->>'part' IS NOT NULL"))
		.count(db)
		.await?
		> 0)
}

async fn delete_later_parts(
	db: &impl ConnectionTrait,
	message: &support_messages::Model
) -> SupportResult<bool> {
	let sent = SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message.id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Sent))
		.all(db)
		.await?;
	let mut pushed = false;
	for part in sent
		.iter()
		.filter(|row| part_of(row).is_some_and(|part| part > 0))
	{
		let Some(discord_message_id) =
			part.payload.get(DISCORD_ID).and_then(Value::as_str)
		else {
			continue;
		};
		deliveries::enqueue(
			db,
			part.discord_user_id.as_deref(),
			SupportDeliveryKind::Delete,
			json!({ DISCORD_ID: discord_message_id }),
			Some(message.ticket_id),
			Some(message.id)
		)
		.await?;
		pushed = true;
	}
	Ok(pushed)
}

fn live_components(delivery: &support_deliveries::Model) -> Value {
	if delivery.payload.get(discord::SOLVED_BUTTONS) == Some(&json!(false)) {
		return json!([]);
	}
	delivery
		.payload
		.get("components")
		.cloned()
		.unwrap_or_else(|| json!([]))
}

fn discord_text(
	cipher: &MessageCipher,
	delivery: &support_deliveries::Model,
	before: &str,
	after: &str
) -> SupportResult<String> {
	let delivered = match delivery.payload.get("content").and_then(Value::as_str) {
		Some(sealed) => cipher.decrypt(sealed)?,
		None => String::new()
	};
	Ok(if !before.is_empty() && delivered.contains(before) {
		delivered.replacen(before, after, 1)
	} else {
		after.to_owned()
	})
}

async fn change_queued(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	message: &support_messages::Model,
	change: Change,
	before: &str,
	after: &str
) -> SupportResult<()> {
	let queued = SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message.id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(
			Condition::any()
				.add(
					support_deliveries::Column::Status.eq(SupportDeliveryStatus::Pending)
				)
				.add(
					Condition::all()
						.add(
							support_deliveries::Column::Status
								.eq(SupportDeliveryStatus::Failed)
						)
						.add(support_deliveries::Column::LastError.ne(discord::RESENT))
						.add(support_deliveries::Column::LastError.ne(MESSAGE_DELETED))
				)
		)
		.lock_exclusive()
		.all(db)
		.await?;
	let now = Utc::now().fixed_offset();
	for row in queued {
		let mut active: support_deliveries::ActiveModel = row.clone().into();
		match change {
			Change::Edit => {
				let mut payload = row.payload.clone();
				if let Some(fields) = payload.as_object_mut() {
					let text = discord_text(cipher, &row, before, after)?;
					fields.insert(
						"content".to_owned(),
						Value::String(cipher.encrypt(&text))
					);
				}
				active.payload = Set(payload);
			}
			Change::Delete => {
				active.status = Set(SupportDeliveryStatus::Failed);
				active.last_error = Set(Some(MESSAGE_DELETED.to_owned()));
				active.acked_at = Set(Some(now));
			}
		}
		active.update(db).await?;
	}
	Ok(())
}

async fn push_discord_change(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	message: &support_messages::Model,
	change: Change,
	before: &str,
	after: &str
) -> SupportResult<bool> {
	if message.internal {
		return Ok(false);
	}
	let parts = change == Change::Delete && delete_later_parts(db, message).await?;
	change_queued(db, cipher, message, change, before, after).await?;
	let Some(discord_message_id) = message.discord_message_id.as_deref() else {
		return Ok(parts);
	};
	let Some(delivery) = original_delivery(db, message.id).await? else {
		return Ok(parts);
	};
	let (kind, payload) = match change {
		Change::Edit => (
			SupportDeliveryKind::Edit,
			json!({
				"discord_message_id": discord_message_id,
				"content": cipher.encrypt(&discord_text(cipher, &delivery, before, after)?),
				"components": live_components(&delivery),
				"card": delivery.payload.get(CARD).cloned().unwrap_or(Value::Null),
			})
		),
		Change::Delete => (
			SupportDeliveryKind::Delete,
			json!({ "discord_message_id": discord_message_id })
		)
	};
	deliveries::enqueue(
		db,
		delivery.discord_user_id.as_deref(),
		kind,
		payload,
		Some(message.ticket_id),
		Some(message.id)
	)
	.await?;
	Ok(true)
}

async fn change_message(
	state: &ApiState,
	staff: &SupportStaff,
	path: &MessagePath,
	change: Change,
	content: Option<&str>
) -> SupportResult<(support_tickets::Model, support_messages::Model)> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let ticket = tickets::by_id(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let access = staff.require(&txn, &ticket, Need::Read).await?;
	let message = SupportMessages::find_by_id(path.message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	may_change(staff, access, &message, change)?;
	if change == Change::Edit && is_split(&txn, message.id).await? {
		return Err(SupportError::conflict(
			SPLIT_REPLY,
			"This reply went out as several Discord messages and can't be edited. \
			 Delete it and send a new one."
		));
	}
	let discarded = change == Change::Delete
		&& held::discard(&txn, &ticket, &message, Some(staff.user.id)).await?;
	let before = cipher.decrypt(&message.content)?;
	let sealed_before = message.content.clone();
	let now = Utc::now().fixed_offset();
	let mut active: support_messages::ActiveModel = message.into();
	match (change, content) {
		(Change::Edit, Some(content)) => {
			active.content = Set(cipher.encrypt(content));
			active.edited_at = Set(Some(now));
		}
		_ => active.deleted_at = Set(Some(now))
	}
	let updated = active.update(&txn).await?;
	let data = match change {
		Change::Edit => json!({ "message_id": updated.id, "previous": sealed_before }),
		Change::Delete => json!({ "message_id": updated.id, "by": "staff" })
	};
	let kind = match change {
		Change::Edit => "edit",
		Change::Delete => "delete"
	};
	events::write(&txn, ticket.id, Some(staff.user.id), kind, data).await?;
	let pushed = push_discord_change(
		&txn,
		cipher,
		&updated,
		change,
		&before,
		content.unwrap_or_default()
	)
	.await?;
	txn.commit().await?;
	if pushed {
		state.support_runtime.stream().wake();
	}
	state
		.support_runtime
		.staff_events()
		.message(&ticket, &updated);
	if discarded {
		state.support_runtime.staff_events().ticket_updated(&ticket);
		state
			.support_runtime
			.agent_events()
			.wake(&ticket, held::WAKE_DISCARDED);
	}
	if !updated.internal
		&& !updated.awaiting_choice
		&& !discarded
		&& let Some(user) = player_of(state, &ticket).await?
	{
		let (content, deleted) = match change {
			Change::Edit => (content.map(str::to_owned), false),
			Change::Delete => (Some(copy::REMOVED_BY_TEAM.to_owned()), true)
		};
		realtime::to_player(state, user.minecraft_uuid, || {
			ClientBoundPacket::SupportMessageUpdated {
				ticket_id: ticket.id,
				message_id: updated.id,
				content: content.clone(),
				deleted
			}
		})
		.await;
	}
	Ok((ticket, updated))
}

pub(super) async fn retract(
	state: &ApiState,
	staff: &SupportStaff,
	ticket_id: Uuid,
	message_id: i64
) -> SupportResult<()> {
	let path = MessagePath {
		id: ticket_id,
		message_id
	};
	change_message(state, staff, &path, Change::Delete, None).await?;
	Ok(())
}

async fn player_of(
	state: &ApiState,
	ticket: &support_tickets::Model
) -> SupportResult<Option<user::Model>> {
	let Some(contact) = contacts::by_id(&state.database, ticket.contact_id).await? else {
		return Ok(None);
	};
	Ok(match contact.user_id {
		Some(id) => User::find_by_id(id).one(&state.database).await?,
		None => None
	})
}

pub(super) async fn edit_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessagePath>,
	Json(body): Json<EditStaffMessage>
) -> SupportResult<Json<StaffMessage>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	check_content(&body.content, settings.support.limits.max_message_chars)?;
	let (ticket, updated) =
		change_message(&state, &staff, &path, Change::Edit, Some(&body.content)).await?;
	Ok(Json(
		staff_message(&state.database, cipher, &ticket, updated).await?
	))
}

pub(super) async fn delete_message(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessagePath>
) -> SupportResult<StatusCode> {
	change_message(&state, &staff, &path, Change::Delete, None).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use chrono::TimeDelta;
	use entities::{
		prelude::*,
		sea_orm_active_enums::{
			SupportAuthorKind,
			SupportDeliveryKind,
			SupportTicketStatus
		},
		support_deliveries
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ColumnTrait,
		ConnectionTrait,
		Database,
		EntityTrait,
		QueryFilter,
		QueryOrder
	};
	use serde_json::json;
	use uuid::Uuid;

	use super::{Reply, next_status, reply_parts, send_reply, typing_gap};
	use crate::{api::support::discord, utils::encryption::MessageCipher};

	#[tokio::test]
	async fn a_new_fix_offer_takes_the_buttons_off_a_split_replys_last_part() {
		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let cipher = MessageCipher::from_config(
			"a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"a"
		)
		.expect("test step")
		.expect("test step");
		let contact = Uuid::new_v4();
		let id = Uuid::new_v4();
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status, \
			 assignment, ai_disclosed) VALUES ('{id}', '{contact}', 'discord', 'open', \
			 'agent', true); INSERT INTO support_messages (ticket_id, author_kind, \
			 channel, content) VALUES ('{id}', 'contact', 'discord', '')"
		))
		.await
		.expect("test step");
		let offer = async |content: &str| {
			let ticket = SupportTickets::find_by_id(id)
				.one(&db)
				.await
				.expect("test step")
				.expect("test step");
			send_reply(&db, &cipher, ticket, Reply {
				author_kind: SupportAuthorKind::Agent,
				author_user_id: None,
				card: None,
				content,
				macro_id: None,
				article_id: None,
				agent_run_id: None,
				keep_status: false,
				offers_fix: true
			})
			.await
			.expect("test step")
		};
		let deliveries = async |kind: SupportDeliveryKind| {
			SupportDeliveries::find()
				.filter(support_deliveries::Column::TicketId.eq(id))
				.filter(support_deliveries::Column::Kind.eq(kind))
				.order_by_asc(support_deliveries::Column::NextAttemptAt)
				.all(&db)
				.await
				.expect("test step")
		};

		let split = offer("try this\nthen restart").await;
		let parts = deliveries(SupportDeliveryKind::Deliver).await;
		assert_eq!(parts.len(), 2);
		assert_eq!(parts[0].payload[discord::SOLVED_BUTTONS], json!(false));
		assert_eq!(parts[1].payload[discord::SOLVED_BUTTONS], json!(true));
		assert!(parts[0].payload["card"]["name"].is_string());
		assert!(parts[1].payload["card"]["name"].is_null());

		db.execute_unprepared(&format!(
			"UPDATE support_deliveries SET status = 'sent', payload = payload || \
			 jsonb_build_object('discord_message_id', '{contact}-' || \
			 (payload->>'part')) WHERE ticket_id = '{id}'; UPDATE support_messages SET \
			 discord_message_id = '{contact}-0' WHERE id = {}",
			split.message.id
		))
		.await
		.expect("test step");
		offer("or this").await;
		let edits = deliveries(SupportDeliveryKind::Edit).await;
		assert_eq!(edits.len(), 1);
		assert_eq!(
			edits[0].payload["discord_message_id"],
			json!(format!("{contact}-1"))
		);
		assert_eq!(edits[0].payload["content"], parts[1].payload["content"]);
		assert_eq!(edits[0].payload["components"], json!([]));
	}

	#[test]
	fn replies_split_by_line_and_keep_code_blocks_whole() {
		assert_eq!(
			reply_parts("hey\n\ntry this:\n```\na\n\nb\n```\nthen restart"),
			["hey", "try this:", "```\na\n\nb\n```", "then restart"]
		);
		assert_eq!(reply_parts("one line"), ["one line"]);
		assert_eq!(reply_parts("run `a```b` now\nok"), [
			"run `a```b` now",
			"ok"
		]);
		assert_eq!(reply_parts("see:\n````\n```\nx\n````\nok"), [
			"see:",
			"````\n```\nx\n````",
			"ok"
		]);
		let long = "a\nb\nc\nd\ne\nf\ng";
		assert_eq!(reply_parts(long), [long]);
		assert_eq!(reply_parts("a\nb\nc\nd\ne\nf").len(), 6);
	}

	#[test]
	fn typing_gaps_grow_with_length_and_stop_at_four_seconds() {
		assert_eq!(typing_gap("hi"), TimeDelta::milliseconds(870));
		assert_eq!(typing_gap(&"x".repeat(500)), TimeDelta::seconds(4));
	}

	#[test]
	fn public_replies_wait_on_the_player_except_on_hold_and_solved() {
		assert_eq!(
			next_status(SupportTicketStatus::Open, false),
			SupportTicketStatus::Pending
		);
		assert_eq!(
			next_status(SupportTicketStatus::Pending, false),
			SupportTicketStatus::Pending
		);
		assert_eq!(
			next_status(SupportTicketStatus::OnHold, false),
			SupportTicketStatus::OnHold
		);
		assert_eq!(
			next_status(SupportTicketStatus::Resolved, false),
			SupportTicketStatus::Resolved
		);
		assert_eq!(
			next_status(SupportTicketStatus::Open, true),
			SupportTicketStatus::Open
		);
	}
}
