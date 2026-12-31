use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportChannel,
		SupportDeliveryKind,
		SupportDeliveryStatus
	},
	support_deliveries,
	support_messages,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QuerySelect,
	Set,
	TransactionTrait
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		deliveries,
		events,
		staff::{
			MessagePath,
			access::{Need, NoteGate, StaffGate},
			views::{StaffMessage, staff_message}
		},
		tickets
	}
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "SupportStaffReaction")]
pub(in crate::api) enum Reaction {
	ThumbsUp,
	Heart
}

impl Reaction {
	fn as_str(self) -> &'static str {
		match self {
			Self::ThumbsUp => "thumbs_up",
			Self::Heart => "heart"
		}
	}

	fn emoji(self) -> &'static str {
		match self {
			Self::ThumbsUp => "\u{1f44d}",
			Self::Heart => "\u{2764}\u{fe0f}"
		}
	}

	pub(in crate::api) fn parse(value: &str) -> Option<Self> {
		[Self::ThumbsUp, Self::Heart]
			.into_iter()
			.find(|reaction| reaction.as_str() == value)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SetReaction {
	/// `null` takes the reaction off.
	reaction: Option<Reaction>
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("setSupportMessageReaction")
		.summary("React to a player's Discord message")
		.description(
			"Puts the team's reaction on a message the player sent in the bot's DMs, or \
			 takes it off when `reaction` is `null`. A message has one team reaction, \
			 so a new one replaces it. The player sees it on Discord as the bot's. It \
			 isn't a reply: the ticket keeps its status and owner. Needs \
			 `MANAGE_SUPPORT` or `SUPPORT_DEV` on the ticket. `422 reaction_target` on \
			 a message that didn't come from Discord, or that waits for the player to \
			 pick a ticket. If Discord refuses it, the reaction is taken back and the \
			 ticket gets a `reaction_failed` event."
		)
		.tag("support")
}

pub(super) async fn set(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<MessagePath>,
	Json(body): Json<SetReaction>
) -> SupportResult<Json<StaffMessage>> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let ticket = tickets::by_id(&txn, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(&txn, &ticket, Need::Note).await?;
	let message = react(
		&txn,
		&ticket,
		path.message_id,
		body.reaction,
		Some(staff.user.id)
	)
	.await?;
	txn.commit().await?;
	state.support_runtime.stream().wake();
	// A `message` event would have the agent answer the player's message again.
	state.support_runtime.staff_events().ticket_updated(&ticket);
	Ok(Json(
		staff_message(&state.database, cipher, &ticket, message).await?
	))
}

async fn react(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	message_id: i64,
	reaction: Option<Reaction>,
	staff_id: Option<i32>
) -> SupportResult<support_messages::Model> {
	let message = SupportMessages::find_by_id(message_id)
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::DeletedAt.is_null())
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let not_on_discord = || {
		SupportError::unprocessable(
			"reaction_target",
			"You can only react to messages the player sent on Discord"
		)
	};
	if message.author_kind != SupportAuthorKind::Contact
		|| message.channel != SupportChannel::Discord
		|| message.awaiting_choice
	{
		return Err(not_on_discord());
	}
	let discord_message_id = message
		.discord_message_id
		.clone()
		.ok_or_else(not_on_discord)?;
	let discord_user_id = contacts::by_id(db, ticket.contact_id)
		.await?
		.and_then(|contact| contact.discord_user_id)
		.ok_or_else(not_on_discord)?;
	let previous = message.staff_reaction.as_deref().and_then(Reaction::parse);
	if previous == reaction {
		return Ok(message);
	}
	let mut active: support_messages::ActiveModel = message.into();
	active.staff_reaction = Set(reaction.map(|reaction| reaction.as_str().to_owned()));
	let updated = active.update(db).await?;
	deliveries::enqueue(
		db,
		Some(&discord_user_id),
		SupportDeliveryKind::React,
		json!({
			"discord_message_id": discord_message_id,
			"add": reaction.map(Reaction::emoji),
			"remove": previous.map(Reaction::emoji),
			"reaction": reaction,
			"previous": previous,
		}),
		Some(ticket.id),
		Some(updated.id)
	)
	.await?;
	events::write(
		db,
		ticket.id,
		staff_id,
		"reaction",
		json!({ "message_id": updated.id, "reaction": reaction })
	)
	.await?;
	Ok(updated)
}

/// Puts the message back to what the player sees after Discord refused a
/// change, unless a later change is on its way.
pub(in crate::api::support) async fn undo(
	db: &impl ConnectionTrait,
	message_id: i64,
	payload: &Value
) -> Result<(), DbErr> {
	let named = |key: &str| {
		payload
			.get(key)
			.and_then(Value::as_str)
			.and_then(Reaction::parse)
	};
	let wanted = named("reaction");
	// The bot takes the old reaction off before it adds the new one, so a
	// refused swap leaves none.
	let left = if wanted.is_some() {
		None
	} else {
		named("previous")
	};
	let newer = SupportDeliveries::find()
		.filter(support_deliveries::Column::MessageId.eq(message_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::React))
		.filter(support_deliveries::Column::Status.eq(SupportDeliveryStatus::Pending))
		.count(db)
		.await?;
	if newer > 0 {
		return Ok(());
	}
	let Some(message) = SupportMessages::find_by_id(message_id)
		.lock_exclusive()
		.one(db)
		.await?
	else {
		return Ok(());
	};
	if message.staff_reaction.as_deref().and_then(Reaction::parse) != wanted {
		return Ok(());
	}
	let mut active: support_messages::ActiveModel = message.into();
	active.staff_reaction = Set(left.map(|reaction| reaction.as_str().to_owned()));
	active.update(db).await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use entities::{
		prelude::*,
		sea_orm_active_enums::{SupportDeliveryKind, SupportDeliveryStatus},
		support_deliveries,
		support_messages
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ActiveModelTrait,
		ColumnTrait,
		ConnectionTrait,
		Database,
		DatabaseConnection,
		EntityTrait,
		QueryFilter,
		QueryOrder,
		Set
	};
	use uuid::Uuid;

	use super::{Reaction, react, undo};
	use crate::api::support::{SupportError, tickets};

	struct Setup {
		db: DatabaseConnection,
		ticket: Uuid
	}

	impl Setup {
		async fn new() -> Option<Self> {
			let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
			let db = Database::connect(url).await.expect("test step");
			Migrator::up(&db, None).await.expect("test step");
			let (contact, ticket) = (Uuid::new_v4(), Uuid::new_v4());
			db.execute_unprepared(&format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES \
				 ('{contact}', '{contact}'); INSERT INTO support_tickets (id, \
				 contact_id, source, status, assignment, ai_disclosed) VALUES \
				 ('{ticket}', '{contact}', 'discord', 'open', 'agent', true); INSERT \
				 INTO support_messages (ticket_id, author_kind, channel, content, \
				 discord_message_id) VALUES ('{ticket}', 'contact', 'discord', '', \
				 '{ticket}'), ('{ticket}', 'contact', 'ingame', '', NULL), ('{ticket}', \
				 'staff', 'panel', '', 'staff-{ticket}')"
			))
			.await
			.expect("test step");
			Some(Self { db, ticket })
		}

		async fn messages(&self) -> Vec<support_messages::Model> {
			SupportMessages::find()
				.filter(support_messages::Column::TicketId.eq(self.ticket))
				.order_by_asc(support_messages::Column::Id)
				.all(&self.db)
				.await
				.expect("test step")
		}

		async fn set(
			&self,
			message: i64,
			reaction: Option<Reaction>
		) -> Result<Option<String>, SupportError> {
			let ticket = tickets::by_id(&self.db, self.ticket)
				.await
				.expect("test step")
				.expect("test step");
			react(&self.db, &ticket, message, reaction, None)
				.await
				.map(|message| message.staff_reaction)
		}

		async fn sent(&self) -> Vec<support_deliveries::Model> {
			SupportDeliveries::find()
				.filter(support_deliveries::Column::TicketId.eq(self.ticket))
				.order_by_asc(support_deliveries::Column::CreatedAt)
				.order_by_asc(support_deliveries::Column::Id)
				.all(&self.db)
				.await
				.expect("test step")
		}
	}

	#[tokio::test]
	async fn a_reaction_replaces_the_last_one_and_leaves_the_ticket_alone() {
		let Some(setup) = Setup::new().await else {
			return;
		};
		let before = tickets::by_id(&setup.db, setup.ticket)
			.await
			.expect("test step");
		let id = setup.messages().await[0].id;
		for reaction in [
			Some(Reaction::ThumbsUp),
			Some(Reaction::ThumbsUp),
			Some(Reaction::Heart),
			None
		] {
			let stored = setup.set(id, reaction).await.expect("test step");
			assert_eq!(stored.as_deref(), reaction.map(Reaction::as_str));
		}
		let rows = setup.sent().await;
		assert!(
			rows.iter()
				.all(|row| row.kind == SupportDeliveryKind::React)
		);
		let changes: Vec<_> = rows
			.iter()
			.map(|row| (row.payload["add"].as_str(), row.payload["remove"].as_str()))
			.collect();
		let (up, heart) = (Reaction::ThumbsUp.emoji(), Reaction::Heart.emoji());
		assert_eq!(changes, [
			(Some(up), None),
			(Some(heart), Some(up)),
			(None, Some(heart))
		]);
		let after = tickets::by_id(&setup.db, setup.ticket)
			.await
			.expect("test step");
		assert_eq!(before, after);
	}

	#[tokio::test]
	async fn only_a_players_discord_message_takes_a_reaction() {
		let Some(setup) = Setup::new().await else {
			return;
		};
		for message in &setup.messages().await[1..] {
			assert!(setup.set(message.id, Some(Reaction::Heart)).await.is_err());
		}
		assert!(setup.sent().await.is_empty());
	}

	#[tokio::test]
	async fn a_refused_reaction_is_taken_back_unless_it_changed_since() {
		let Some(setup) = Setup::new().await else {
			return;
		};
		let id = setup.messages().await[0].id;
		let refuse = async |index: usize| {
			let row = setup.sent().await.swap_remove(index);
			let payload = row.payload.clone();
			let mut active: support_deliveries::ActiveModel = row.into();
			active.status = Set(SupportDeliveryStatus::Failed);
			active.update(&setup.db).await.expect("test step");
			undo(&setup.db, id, &payload).await.expect("test step");
			setup.messages().await[0].staff_reaction.clone()
		};
		let set = async |reaction| {
			setup.set(id, reaction).await.expect("test step");
		};

		set(Some(Reaction::ThumbsUp)).await;
		set(None).await;
		set(Some(Reaction::ThumbsUp)).await;
		assert_eq!(refuse(0).await.as_deref(), Some("thumbs_up"));
		assert_eq!(refuse(1).await.as_deref(), Some("thumbs_up"));
		assert_eq!(refuse(2).await, None);

		set(Some(Reaction::Heart)).await;
		set(None).await;
		assert_eq!(refuse(3).await, None);
		assert_eq!(refuse(4).await.as_deref(), Some("heart"));
	}
}
