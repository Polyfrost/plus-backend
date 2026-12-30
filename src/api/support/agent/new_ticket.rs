use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind, SupportChannel},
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
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				drafts::draft_mode,
				require_on,
				turns::hold_turn
			},
			contacts,
			copy,
			discord,
			events,
			incidents,
			intake::{self, ContactMessage, Context, FollowUp, Landing},
			messages,
			player::{announce_landed, announce_messages},
			rules
		}
	},
	utils::encryption::MessageCipher
};

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentNewTicket {
	turn_id: Uuid,
	message_id: i64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct AgentOpenedTicket {
	ticket_id: Uuid,
	number: i64
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentOpenTicket")
		.summary("Open another ticket for the same player")
		.description(
			"For a player who asks for a new ticket for a different problem. \
			 `message_id` is the player's message on this ticket that describes it: the \
			 new ticket opens with a copy of its text, as if the player had used New \
			 ticket. Its files stay here. Both tickets get a line with the other's \
			 number. The player's limits apply: `409 open_tickets`, `429 \
			 new_tickets_per_day` or `cooldown`, and the block and alt account checks. \
			 `409 already_opened` when the message already opened one, `409 send_only` \
			 in shadow and draft modes, `409 turn_stale`, `409 not_agent_owned`."
		)
		.tag("support-agent")
}

struct Player<'a> {
	contact: &'a support_contacts::Model,
	user: Option<&'a user::Model>
}

struct Opened {
	follow_up: Box<FollowUp>,
	original_line: support_messages::Model
}

fn split_event(
	action: &str,
	other: &support_tickets::Model,
	message_id: i64
) -> serde_json::Value {
	json!({
		"action": action,
		"ticket_id": other.id,
		"number": other.number,
		"message_ids": [message_id],
		"by": "agent"
	})
}

async fn already_opened(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	message_id: i64
) -> SupportResult<bool> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("merge"))
		.filter(Expr::cust_with_values(
			"support_events.data @> $1::jsonb",
			[json!({ "action": "split_to", "message_ids": [message_id] })]
		))
		.count(db)
		.await?
		> 0)
}

async fn open_from(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	original: &support_tickets::Model,
	player: Player<'_>,
	message_id: i64
) -> SupportResult<Opened> {
	let source = SupportMessages::find_by_id(message_id)
		.filter(support_messages::Column::TicketId.eq(original.id))
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Contact))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::AwaitingChoice.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.one(db)
		.await?
		.ok_or_else(|| {
			SupportError::invalid("message_id isn't a player message on this ticket")
		})?;
	let content = cipher.decrypt(&source.content)?;
	if content.trim().is_empty() {
		return Err(SupportError::invalid(
			"That message has no text. Pick one that says what the problem is"
		));
	}
	if already_opened(db, original.id, message_id).await? {
		return Err(SupportError::conflict(
			"already_opened",
			"That message already opened a new ticket"
		));
	}
	let context = Context {
		cipher,
		settings: &settings.support,
		agent: &settings.support_agent,
		contact: player.contact,
		user: player.user,
		alt: None
	};
	let landing = intake::open_new(db, &context, ContactMessage {
		content: &content,
		attachments: 0,
		author_user_id: source.author_user_id,
		channel: source.channel,
		discord_message_id: None,
		reply_to_id: None,
		idempotency_key: None,
		queued_at: None,
		created_at: None
	})
	.await?;
	let mut follow_up = match landing {
		Landing::FollowUp(follow_up) => follow_up,
		Landing::Refused(refusal) =>
			return Err(refusal.into_game_error(&settings.support)),
		Landing::Added(_) =>
			return Err(SupportError::internal("a new ticket landed on an old one")),
	};
	let mut active: support_tickets::ActiveModel =
		follow_up.opening.ticket.clone().into();
	active.previous_ticket_id = Set(Some(original.id));
	let ticket = active.update(db).await?;
	follow_up.opening.ticket = ticket.clone();
	follow_up.previous = Some(original.clone());
	follow_up.lines.push(
		messages::system_line(db, cipher, ticket.id, &copy::split_from(original.number))
			.await?
	);
	let original_line = messages::system_line(
		db,
		cipher,
		original.id,
		&copy::opened_new_ticket(ticket.number)
	)
	.await?;
	let first = follow_up.opening.first.id;
	events::write(
		db,
		ticket.id,
		None,
		"merge",
		split_event("split_from", original, first)
	)
	.await?;
	events::write(
		db,
		original.id,
		None,
		"merge",
		split_event("split_to", &ticket, message_id)
	)
	.await?;
	Ok(Opened {
		follow_up,
		original_line
	})
}

async fn tell_discord(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	contact: &support_contacts::Model,
	original: &support_tickets::Model,
	opened: &Opened
) -> SupportResult<()> {
	let opening = &opened.follow_up.opening;
	discord::line(
		db,
		cipher,
		contact,
		original,
		&copy::opened_new_ticket(opening.ticket.number),
		json!([])
	)
	.await?;
	if discord::send_welcome(
		db,
		cipher,
		&settings.support,
		opening.mode,
		contact,
		&opening.ticket,
		&opening.welcome
	)
	.await?
	.is_some()
	{
		let content = cipher.decrypt(&opening.first.content)?;
		incidents::offer_banner(db, cipher, contact, &opening.ticket, Some(&content))
			.await?;
	}
	if opening.greeting.is_some() {
		discord::line(
			db,
			cipher,
			contact,
			&opening.ticket,
			copy::GREETING_ONLY,
			json!([])
		)
		.await?;
	}
	Ok(())
}

pub(super) async fn open(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentNewTicket>
) -> SupportResult<(StatusCode, Json<AgentOpenedTicket>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let contact_id = SupportTickets::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?
		.contact_id;
	let txn = state.database.begin().await?;
	let contact = contacts::lock(&txn, contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let original = hold_turn(&txn, &settings, path.id, body.turn_id)
		.await?
		.ticket;
	if original.contact_id != contact.id {
		return Err(SupportError::Unavailable);
	}
	if original.assignment != Some(SupportAssignment::Agent) {
		return Err(SupportError::conflict(
			"not_agent_owned",
			"The agent doesn't own this ticket"
		));
	}
	if draft_mode(require_on(&settings, &original)?) {
		return Err(SupportError::conflict(
			"send_only",
			"A new ticket can't wait for a draft. Leave a note asking staff to split \
			 this one"
		));
	}
	let user = match contact.user_id {
		Some(id) => User::find_by_id(id).one(&txn).await?,
		None => None
	};
	let player = Player {
		contact: &contact,
		user: user.as_ref()
	};
	let opened =
		open_from(&txn, cipher, &settings, &original, player, body.message_id).await?;
	tell_discord(&txn, cipher, &settings, &contact, &original, &opened).await?;
	txn.commit().await?;

	let Opened {
		follow_up,
		original_line
	} = opened;
	let answer = AgentOpenedTicket {
		ticket_id: follow_up.opening.ticket.id,
		number: follow_up.opening.ticket.number
	};
	let landing = Landing::FollowUp(follow_up);
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	runtime.staff_events().landing(&landing);
	runtime.staff_events().message(&original, &original_line);
	if let Some(user) = &user {
		announce_messages(&state, user, &original, vec![original_line]).await;
		announce_landed(&state, user, &landing).await;
	}
	rules::spawn_for_landing(&state, &landing);
	Ok((StatusCode::CREATED, Json(answer)))
}

#[cfg(test)]
mod tests {
	use entities::{prelude::*, support_messages, support_tickets};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{ConnectionTrait, Database, DatabaseConnection, EntityTrait};
	use tokio::sync::OnceCell;
	use uuid::Uuid;

	use super::{Opened, Player, SupportAuthorKind, SupportChannel, open_from};
	use crate::{
		api::{
			settings::Settings,
			support::{
				SupportResult,
				messages::{self, NewMessage}
			}
		},
		utils::encryption::MessageCipher
	};

	const PROBLEM: &str = "my cape is also missing in the lobby since yesterday";

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("test step")
			.expect("test step")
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

	/// `discord_user_id` is a snowflake from 2015, so the account counts as old
	/// enough.
	async fn ticket(db: &DatabaseConnection) -> support_tickets::Model {
		let id = Uuid::new_v4();
		let discord = 100_000_000_000_000_000_u128 + id.as_u128() % 1_000_000_000_000;
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
			 '{discord}'); INSERT INTO support_tickets (id, contact_id, source, status, \
			 assignment, created_at) VALUES ('{id}', '{id}', 'discord', 'open', \
			 'agent', now() - interval '2 days')"
		))
		.await
		.expect("test step");
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn say(
		db: &DatabaseConnection,
		ticket: &support_tickets::Model,
		author: SupportAuthorKind
	) -> support_messages::Model {
		messages::insert(db, &cipher(), NewMessage {
			ticket_id: ticket.id,
			author_kind: Some(author),
			channel: Some(SupportChannel::Discord),
			content: PROBLEM,
			..Default::default()
		})
		.await
		.expect("test step")
	}

	async fn open(
		db: &DatabaseConnection,
		settings: &Settings,
		original: &support_tickets::Model,
		message_id: i64
	) -> SupportResult<Opened> {
		let contact = SupportContacts::find_by_id(original.contact_id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step");
		let player = Player {
			contact: &contact,
			user: None
		};
		open_from(db, &cipher(), settings, original, player, message_id).await
	}

	fn code(result: SupportResult<Opened>) -> &'static str {
		match result {
			Ok(_) => "opened",
			Err(error) => error.code()
		}
	}

	#[tokio::test]
	async fn the_players_own_words_open_a_linked_ticket_once() {
		let Some(db) = scratch().await else {
			return;
		};
		let mut settings = Settings::default();
		settings.support.alt.discord_only_unsolved = 9;
		let original = ticket(&db).await;
		let message = say(&db, &original, SupportAuthorKind::Contact).await;
		let opened = open(&db, &settings, &original, message.id)
			.await
			.expect("test step");
		let new = &opened.follow_up.opening.ticket;
		assert_eq!(new.contact_id, original.contact_id);
		assert_eq!(new.previous_ticket_id, Some(original.id));
		let first = cipher()
			.decrypt(&opened.follow_up.opening.first.content)
			.expect("test step");
		assert_eq!(first, PROBLEM);
		let line = cipher()
			.decrypt(&opened.original_line.content)
			.expect("test step");
		assert!(line.contains(&format!("#{}", new.number)));
		assert_eq!(
			code(open(&db, &settings, &original, message.id).await),
			"already_opened"
		);
	}

	#[tokio::test]
	async fn only_the_tickets_own_player_messages_count_and_limits_hold() {
		let Some(db) = scratch().await else {
			return;
		};
		let mut settings = Settings::default();
		settings.support.alt.discord_only_unsolved = 9;
		let original = ticket(&db).await;
		let staff = say(&db, &original, SupportAuthorKind::Staff).await;
		let other = ticket(&db).await;
		let theirs = say(&db, &other, SupportAuthorKind::Contact).await;
		for id in [staff.id, theirs.id] {
			assert_eq!(
				code(open(&db, &settings, &original, id).await),
				"invalid_request"
			);
		}
		let own = say(&db, &original, SupportAuthorKind::Contact).await;
		settings.support.limits.open_tickets = 1;
		assert_eq!(
			code(open(&db, &settings, &original, own.id).await),
			"open_tickets"
		);
		settings.support.limits.open_tickets = 9;
		settings.support.limits.new_tickets_per_day = 1;
		assert_eq!(
			code(open(&db, &settings, &original, own.id).await),
			"opened"
		);
		let again = say(&db, &original, SupportAuthorKind::Contact).await;
		assert_eq!(
			code(open(&db, &settings, &original, again.id).await),
			"new_tickets_per_day"
		);
	}
}
