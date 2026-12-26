use std::collections::HashMap;

use aide::{
	axum::{ApiRouter, routing::put_with},
	transform::TransformOperation,
};
use axum::{
	extract::{Path, State},
	http::StatusCode,
};
use entities::{group_message_reactions, group_messages, prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait,
	QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
	sea_query::extension::postgres::PgFunc,
};
use serde::Serialize;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		v0::{
			account::TokenStaff,
			groups::{
				ChatPlayer, GroupError,
				messages::{note_staff, notify_loaded, sendable_chat},
			},
			websocket::structs::ClientBoundPacket,
		},
	},
	database::author_uuid,
};

/// Every one has a glyph in the mod's emoji font.
const REACTIONS: [&str; 16] = [
	"👍", "👎", "❤️", "😂", "😮", "😢", "😡", "🔥", "🎉", "👀", "💯", "🙏", "💀", "😭",
	"😍", "👏",
];
pub(super) const MAX_REACTIONS_PER_PLAYER: usize = 5;

#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MessageReaction {
	pub(super) emoji: String,
	pub(super) count: usize,
	/// Who reacted, first to last.
	pub(super) players: Vec<Uuid>,
}

/// Keyboards disagree on whether an emoji ends in a variation selector.
fn allowed_reaction(emoji: &str) -> Option<&'static str> {
	const VARIATION_SELECTOR: char = '\u{fe0f}';
	let bare = |emoji: &str| emoji.trim_end_matches(VARIATION_SELECTOR).to_owned();
	REACTIONS
		.into_iter()
		.find(|allowed| bare(allowed) == bare(emoji))
}

pub(super) async fn load_reactions(
	db: &impl ConnectionTrait,
	message_ids: Vec<i64>,
) -> Result<HashMap<i64, Vec<MessageReaction>>, DbErr> {
	let mut reactions: HashMap<i64, Vec<MessageReaction>> = HashMap::new();
	let rows = GroupMessageReactions::find()
		.filter(
			group_message_reactions::Column::MessageId
				.into_expr()
				.eq(PgFunc::any(message_ids)),
		)
		.find_also_related(User)
		.order_by_asc(group_message_reactions::Column::CreatedAt)
		.order_by_asc(group_message_reactions::Column::UserId)
		.all(db)
		.await?;
	for (row, player) in rows {
		let Some(player) = player.as_ref().map(author_uuid) else {
			continue;
		};
		let of_message = reactions.entry(row.message_id).or_default();
		match of_message
			.iter_mut()
			.find(|reaction| reaction.emoji == row.emoji)
		{
			Some(reaction) => {
				reaction.count += 1;
				reaction.players.push(player);
			}
			None => of_message.push(MessageReaction {
				emoji: row.emoji,
				count: 1,
				players: vec![player],
			}),
		}
	}
	Ok(reactions)
}

pub(super) async fn set_reaction(
	state: &ApiState,
	player: &user::Model,
	group_id: i32,
	message_id: i64,
	emoji: &str,
	reacted: bool,
) -> Result<(), GroupError> {
	let emoji = allowed_reaction(emoji).ok_or(GroupError::ReactionNotAllowed)?;
	let (_, members) = sendable_chat(state, group_id, player.id).await?;
	if state.reaction_limit.check(player.id).await.is_some() {
		return Err(GroupError::TooManyChanges);
	}

	let txn = state.database.begin().await?;
	// The lock keeps the cap and the count right when reactions arrive together.
	GroupMessages::find_by_id(message_id)
		.filter(group_messages::Column::GroupId.eq(group_id))
		.filter(group_messages::Column::DeletedAt.is_null())
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(GroupError::MessageMissing)?;
	let on_message = GroupMessageReactions::find()
		.filter(group_message_reactions::Column::MessageId.eq(message_id));
	let mine = on_message
		.clone()
		.filter(group_message_reactions::Column::UserId.eq(player.id))
		.all(&txn)
		.await?;
	if mine.iter().any(|reaction| reaction.emoji == emoji) == reacted {
		return Ok(());
	}
	if reacted {
		if mine.len() >= MAX_REACTIONS_PER_PLAYER {
			return Err(GroupError::TooManyReactions);
		}
		GroupMessageReactions::insert(group_message_reactions::ActiveModel {
			message_id: Set(message_id),
			user_id: Set(player.id),
			emoji: Set(emoji.to_owned()),
			created_at: ActiveValue::NotSet,
		})
		.exec_without_returning(&txn)
		.await?;
	} else {
		GroupMessageReactions::delete_by_id((message_id, player.id, emoji.to_owned()))
			.exec(&txn)
			.await?;
	}
	let count = on_message
		.filter(group_message_reactions::Column::Emoji.eq(emoji))
		.count(&txn)
		.await?;
	txn.commit().await?;

	notify_loaded(state, &members, None, || {
		ClientBoundPacket::GroupReactionChanged {
			group_id,
			message_id,
			player: player.minecraft_uuid,
			emoji: emoji.to_owned(),
			reacted,
			count,
		}
	})
	.await?;
	Ok(())
}

fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addMessageReaction")
		.summary("React to a message")
		.description(&format!(
			"Doing it again changes nothing. Allowed emoji, URL-encoded in the path: {}. \
			 Anything else returns 400. A player can have {MAX_REACTIONS_PER_PLAYER} \
			 different reactions on a message; one more returns 409 `too_many_reactions`. \
			 Needs the same access as sending a message. Members hear it as \
			 `GroupReactionChanged`.",
			REACTIONS.join(" "),
		))
		.tag("groups")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeMessageReaction")
		.summary("Take back a reaction")
		.description(
			"Doing it again changes nothing. Needs the same access as sending a message. \
			 Members hear it as `GroupReactionChanged`.",
		)
		.tag("groups")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/{id}/messages/{message_id}/reactions/{emoji}",
		put_with(self::add, self::add_doc).delete_with(self::remove, self::remove_doc),
	)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn add(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path((id, message_id, emoji)): Path<(i32, i64, String)>,
) -> Result<StatusCode, GroupError> {
	note_staff(staff);
	set_reaction(&state, &player, id, message_id, &emoji, true).await?;
	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn remove(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path((id, message_id, emoji)): Path<(i32, i64, String)>,
) -> Result<StatusCode, GroupError> {
	note_staff(staff);
	set_reaction(&state, &player, id, message_id, &emoji, false).await?;
	Ok(StatusCode::NO_CONTENT)
}
