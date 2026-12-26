use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, patch_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
};
use std::{collections::HashMap, time::Duration as StdDuration};

use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	chat_games, group_message_edits, group_message_reactions, group_messages, groups, parties,
	prelude::*,
	sea_orm_active_enums::{GroupKind, MessageDeletedBy, SessionInviteStatus},
	session_invites, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
	QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
	sea_query::extension::postgres::PgFunc,
};
use serde::{Deserialize, Serialize};
use tokio::time::interval;
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	admin_audit::{self, Actor, Via},
	message_privacy::{open, seal, seal_if_plain},
	v0::account::{TokenAccess, TokenStaff},
	v0::groups::{
		ChatPlayer, GroupError,
		attachments::{self, MessageAttachment, attach, find_sendable, load_attachments},
		calls,
		enforce_special_chat_cooldown,
		games::{self, ChatGame, StartRequest, load_game, load_games},
		load_group, load_members,
		outside_delegates,
		paddle::{self, SharedMatch, load_shared, load_shared_by},
		reactions::{MessageReaction, load_reactions},
		receipts::{ReadPosition, load_reads},
		require_membership,
		unread::{mark_read_up_to, push_for_group, push_for_members},
	},
	v0::social::{are_friends, is_blocked_either_way},
	v0::websocket::{send_to_owner, structs::ClientBoundPacket},
};
use crate::database::author_uuid;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SessionInviteInfo {
	id: i32,
	session_id: Uuid,
	status: SessionInviteStatus,
}

async fn load_invite_info(
	state: &ApiState,
	session_invite_id: Option<i32>,
) -> Result<Option<SessionInviteInfo>, GroupError> {
	let Some(id) = session_invite_id else {
		return Ok(None);
	};

	Ok(SessionInvites::find_by_id(id)
		.one(&state.database)
		.await?
		.map(|invite| SessionInviteInfo {
			id: invite.id,
			session_id: invite.session_id,
			status: invite.status,
		}))
}

async fn require_not_blocked_by_members(
	state: &ApiState,
	group: &groups::Model,
	members: &[user::Model],
	player_id: i32,
) -> Result<(), GroupError> {
	if group.kind != GroupKind::Dm {
		return Ok(());
	}

	for other in members.iter().filter(|member| member.id != player_id) {
		if is_blocked_either_way(state, player_id, other.id).await? {
			return Err(GroupError::Blocked);
		}
	}

	Ok(())
}

async fn require_dm_still_open(
	state: &ApiState,
	group: &groups::Model,
	members: &[user::Model],
	player_id: i32,
) -> Result<(), GroupError> {
	if group.kind != GroupKind::Dm {
		return Ok(());
	}

	let peer = members
		.iter()
		.find(|member| member.id != player_id)
		.filter(|peer| !peer.blacklisted)
		.ok_or(GroupError::AccountUnavailable)?;
	if !are_friends(state, player_id, peer.id).await? {
		return Err(GroupError::NoLongerFriends);
	}

	Ok(())
}

/// The chat's members, once `player_id` may send to it.
pub(super) async fn sendable_chat(
	state: &ApiState,
	group_id: i32,
	player_id: i32,
) -> Result<(groups::Model, Vec<user::Model>), GroupError> {
	let members = load_members(&state.database, group_id).await?;
	if !members.iter().any(|member| member.id == player_id) {
		return Err(GroupError::NotAMember);
	}
	let group = load_group(state, group_id).await?;
	require_dm_still_open(state, &group, &members, player_id).await?;
	require_not_blocked_by_members(state, &group, &members, player_id).await?;
	Ok((group, members))
}

/// [`sendable_chat`] for what is quietly skipped where sending is refused.
pub(super) async fn open_chat_members(
	state: &ApiState,
	group_id: i32,
	player_id: i32,
) -> Result<Option<Vec<user::Model>>, DbErr> {
	match sendable_chat(state, group_id, player_id).await {
		Ok((_, members)) => Ok(Some(members)),
		Err(GroupError::Database(error)) => Err(error),
		Err(_) => Ok(None),
	}
}

/// Puts what staff do with a Special Chat token in the audit log.
pub(super) fn note_staff(staff: Option<Actor>) {
	if let Some(staff) = staff {
		let via = match staff {
			Actor::Player(_) => Via::Panel,
			Actor::Token(_) => Via::Api,
		};
		admin_audit::note_actor(staff, via);
		admin_audit::note_gated();
	}
}

const REPLY_PREVIEW_CHARS: usize = 100;
const DEFAULT_PAGE_SIZE: u64 = 50;
const MAX_PAGE_SIZE: u64 = 200;

#[derive(Debug, Serialize, JsonSchema)]
pub struct GroupMessage {
	id: i64,
	sender: Uuid,
	content: String,
	sent_at: DateTime<FixedOffset>,
	edited_at: Option<DateTime<FixedOffset>>,
	deleted_at: Option<DateTime<FixedOffset>>,
	deleted_by: Option<MessageDeletedBy>,
	session_invite: Option<SessionInviteInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	sent_by: Option<SentBy>,
	sent_by_staff: bool,
	reply_to: Option<ReplyTo>,
	reactions: Vec<MessageReaction>,
	attachment: Option<MessageAttachment>,
	game: Option<ChatGame>,
	r#match: Option<SharedMatch>,
	/// The text only stands in for `attachment`, `game` or `match`, so apps that show those can hide it.
	content_generated: bool,
}

/// The message a reply answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ReplyTo {
	pub(crate) id: i64,
	pub(crate) sender: Uuid,
	/// The start of the message on one line, or null once it's deleted.
	pub(crate) preview: Option<String>,
}

fn reply_preview(content: &str) -> String {
	let line = content.split_whitespace().collect::<Vec<_>>().join(" ");
	match line.char_indices().nth(REPLY_PREVIEW_CHARS) {
		Some((end, _)) => format!("{}…", &line[..end]),
		None => line,
	}
}

pub(super) async fn load_authors(
	db: &impl ConnectionTrait,
	user_ids: Vec<i32>,
) -> Result<HashMap<i32, Uuid>, DbErr> {
	Ok(User::find()
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(user_ids)))
		.all(db)
		.await?
		.into_iter()
		.map(|user| (user.id, author_uuid(&user)))
		.collect())
}

async fn load_replied(
	state: &ApiState,
	message_ids: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, ReplyTo>, DbErr> {
	let message_ids = message_ids.into_iter().collect::<Vec<_>>();
	if message_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let messages = GroupMessages::find()
		.filter(
			group_messages::Column::Id
				.into_expr()
				.eq(PgFunc::any(message_ids)),
		)
		.all(&state.database)
		.await?;
	let senders = load_authors(
		&state.database,
		messages.iter().map(|message| message.sender_id).collect(),
	)
	.await?;
	Ok(messages
		.into_iter()
		.filter_map(|message| {
			Some((
				message.id,
				ReplyTo {
					id: message.id,
					sender: *senders.get(&message.sender_id)?,
					preview: message
						.deleted_at
						.is_none()
						.then(|| reply_preview(&open(state, &message.content))),
				},
			))
		})
		.collect())
}

async fn load_reply(
	state: &ApiState,
	reply_to_id: Option<i64>,
) -> Result<Option<ReplyTo>, DbErr> {
	Ok(load_replied(state, reply_to_id).await?.into_values().next())
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SentBy {
	id: Uuid,
	username: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GroupHistory {
	messages: Vec<GroupMessage>,
	edit_window_secs: u64,
	/// How far the other members have read, for those who share it. Empty when the
	/// caller's own read receipts are off.
	reads: Vec<ReadPosition>,
	/// Whether photos and voice messages can be sent and opened right now.
	attachments_enabled: bool,
	/// Whether calls work right now. Without it, don't show a call button.
	calls_enabled: bool,
	/// Whether Paddle matches work right now. Without it, don't show a challenge button.
	paddle_enabled: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct SendMessageRequest {
	/// May be left out when there is an `attachment_id`.
	#[serde(default)]
	pub(super) content: String,
	/// Optional client-generated key to make retried sends idempotent.
	pub(super) idempotency_key: Option<Uuid>,
	/// The message in this chat that this one answers.
	pub(super) reply_to: Option<i64>,
	/// What uploading a photo or voice message to this chat returned.
	pub(super) attachment_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditMessageRequest {
	content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HistoryQuery {
	/// Return messages sent before this message id (for pagination).
	before: Option<i64>,
	limit: Option<u64>,
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listGroupMessages")
		.summary("List messages in a DM or group chat")
		.tag("groups")
}

fn history_doc(op: TransformOperation) -> TransformOperation {
	op.id("listConversationMessages")
		.summary("List messages in a DM or group chat")
		.description(
			"Newest first. `edit_window_secs` is how long a sender can still edit a 			 message after sending it (`chat.edit_window_secs`). `reads` is each other \
			 member's read position, kept current by `GroupReadChanged`. \
			 `attachments_enabled` tells whether photos and voice messages work now \
			 (`chat.attachments_enabled`), and `calls_enabled` and `paddle_enabled` the \
			 same for calls (`chat.calls_enabled`) and Paddle matches \
			 (`chat.paddle_enabled`).",
		)
		.tag("groups")
}

fn send_doc(op: TransformOperation) -> TransformOperation {
	op.id("sendGroupMessage")
		.summary("Send a message to a DM or group chat")
		.description(
			"`reply_to` must be a message in this chat that isn't deleted, or it returns \
			 404. `attachment_id` comes from `uploadGroupAttachment` and works once, for \
			 the player and chat it was uploaded for, within an hour; otherwise 404 \
			 `attachment_missing`. Without `content` the text becomes `Sent a photo` or \
			 `Sent a voice message`, with `content_generated` set.",
		)
		.tag("groups")
}

fn edit_doc(op: TransformOperation) -> TransformOperation {
	op.id("editGroupMessage")
		.summary("Edit a message you sent")
		.description(
			"Only inside the edit window (`chat.edit_window_secs`, 15 minutes by default). \
			 After it, returns 409 `edit_window_closed`. An attachment, game or match stays, and new \
			 text clears `content_generated`.",
		)
		.tag("groups")
}

fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteGroupMessage")
		.summary("Delete a message")
		.description(
			"Senders can delete their own messages. A group owner can delete any message \
			 in their group, and a party leader any message in party chat. \
			 `GroupMessageDeleted.deleted_by` tells members who did it. A game on the \
			 message ends and is removed with it.",
		)
		.tag("groups")
}

fn read_doc(op: TransformOperation) -> TransformOperation {
	op.id("markGroupRead")
		.summary("Mark a group chat as read up to a message")
		.tag("groups")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}/messages", get_with(self::list, self::list_doc))
		.api_route("/{id}/messages", post_with(self::send, self::send_doc))
		.api_route(
			"/{id}/messages/{message_id}",
			patch_with(self::edit, self::edit_doc),
		)
		.api_route(
			"/{id}/messages/{message_id}",
			delete_with(self::delete, self::delete_doc),
		)
		.api_route("/{id}/read/{message_id}", post_with(self::mark_read, self::read_doc))
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}/messages", get_with(self::history, self::history_doc))
}

pub(super) async fn notify_other_members(
	state: &ApiState,
	group_id: i32,
	exclude: i32,
	make_packet: impl Fn() -> ClientBoundPacket,
) -> Result<(), sea_orm::DbErr> {
	notify_members(state, group_id, Some(exclude), make_packet).await
}

pub(crate) async fn notify_members(
	state: &ApiState,
	group_id: i32,
	exclude: Option<i32>,
	make_packet: impl Fn() -> ClientBoundPacket,
) -> Result<(), sea_orm::DbErr> {
	let members = load_members(&state.database, group_id).await?;
	notify_loaded(state, &members, exclude, make_packet).await
}

/// [`notify_members`] for callers that already hold the group's members.
pub(super) async fn notify_loaded(
	state: &ApiState,
	members: &[user::Model],
	exclude: Option<i32>,
	make_packet: impl Fn() -> ClientBoundPacket,
) -> Result<(), DbErr> {
	let delegates = outside_delegates(&state.database, members).await?;

	for recipient in members
		.iter()
		.chain(&delegates)
		.filter(|recipient| Some(recipient.id) != exclude)
	{
		send_to_owner(state, recipient.minecraft_uuid, &make_packet).await;
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip(state))]
async fn list(
	State(state): State<ApiState>,
	ChatPlayer {
		player, actual_id, ..
	}: ChatPlayer,
	access: TokenAccess,
	Path(id): Path<i32>,
	Query(query): Query<HistoryQuery>,
) -> Result<Json<Vec<GroupMessage>>, GroupError> {
	let staff_view = access == TokenAccess::SpecialChat || actual_id != player.id;
	Ok(Json(load_history(&state, &player, id, query, false, staff_view).await?))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn history(
	State(state): State<ApiState>,
	ChatPlayer {
		player, actual_id, ..
	}: ChatPlayer,
	access: TokenAccess,
	Path(id): Path<i32>,
	Query(query): Query<HistoryQuery>,
) -> Result<Json<GroupHistory>, GroupError> {
	let staff_view = access == TokenAccess::SpecialChat || actual_id != player.id;
	let messages = load_history(&state, &player, id, query, true, staff_view).await?;
	let reads = load_reads(&state, id, player.id).await?;
	Ok(Json(GroupHistory {
		reads,
		messages,
		edit_window_secs: state.settings.get().chat.edit_window_secs,
		attachments_enabled: state.settings.get().chat.attachments_enabled,
		calls_enabled: state.settings.get().chat.calls_enabled,
		paddle_enabled: paddle::is_on(&state),
	}))
}

async fn load_history(
	state: &ApiState,
	player: &user::Model,
	id: i32,
	query: HistoryQuery,
	include_deleted: bool,
	staff_view: bool,
) -> Result<Vec<GroupMessage>, GroupError> {
	require_membership(state, id, player.id).await?;

	let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE).min(MAX_PAGE_SIZE);

	let mut select = GroupMessages::find().filter(group_messages::Column::GroupId.eq(id));
	if !include_deleted {
		select = select.filter(group_messages::Column::DeletedAt.is_null());
	}
	if let Some(before) = query.before {
		select = select.filter(group_messages::Column::Id.lt(before));
	}

	let rows = select
		.order_by_desc(group_messages::Column::Id)
		.limit(limit)
		.all(&state.database)
		.await?;

	let senders = load_authors(
		&state.database,
		rows.iter().map(|row| row.sender_id).collect(),
	)
	.await?;
	let replied =
		load_replied(state, rows.iter().filter_map(|row| row.reply_to_id)).await?;
	let mut reactions =
		load_reactions(&state.database, rows.iter().map(|row| row.id).collect()).await?;
	let live = rows.iter().filter(|row| row.deleted_at.is_none());
	let mut attachments =
		load_attachments(&state.database, live.map(|row| row.id).collect()).await?;
	let mut games = load_games(state, rows.iter().map(|row| row.id).collect()).await?;
	let matches = load_shared(state, &rows).await?;

	let staff_ids = rows
		.iter()
		.filter_map(|row| row.sent_by_id)
		.filter(|_| staff_view)
		.collect::<Vec<_>>();
	let staff = if staff_ids.is_empty() {
		HashMap::new()
	} else {
		User::find()
			.filter(user::Column::Id.into_expr().eq(PgFunc::any(staff_ids)))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|user| {
				(
					user.id,
					SentBy {
						id: author_uuid(&user),
						username: user.username,
					},
				)
			})
			.collect::<HashMap<_, _>>()
	};

	let invite_ids = rows
		.iter()
		.filter_map(|row| row.session_invite_id)
		.collect::<Vec<_>>();
	let invites = if invite_ids.is_empty() {
		HashMap::new()
	} else {
		SessionInvites::find()
			.filter(session_invites::Column::Id.into_expr().eq(PgFunc::any(invite_ids)))
			.all(&state.database)
			.await?
			.into_iter()
			.map(|invite| {
				(
					invite.id,
					SessionInviteInfo {
						id: invite.id,
						session_id: invite.session_id,
						status: invite.status,
					},
				)
			})
			.collect::<HashMap<_, _>>()
	};

	Ok(rows
		.into_iter()
		.filter_map(|row| {
			let session_invite = row
				.session_invite_id
				.and_then(|id| invites.get(&id))
				.cloned();
			let sent_by = row.sent_by_id.and_then(|id| staff.get(&id)).cloned();
			senders.get(&row.sender_id).map(|uuid| GroupMessage {
				id: row.id,
				sender: *uuid,
				content: if row.deleted_at.is_some() {
					String::new()
				} else {
					open(state, &row.content)
				},
				sent_at: row.sent_at,
				edited_at: row.edited_at,
				deleted_at: row.deleted_at,
				deleted_by: row.deleted_by,
				session_invite,
				sent_by,
				sent_by_staff: row.impersonation_id.is_some(),
				reply_to: row.reply_to_id.and_then(|id| replied.get(&id)).cloned(),
				reactions: reactions.remove(&row.id).unwrap_or_default(),
				attachment: attachments.remove(&row.id),
				game: games.remove(&row.id),
				r#match: row.paddle_match_id.and_then(|id| matches.get(&id)).cloned(),
				content_generated: row.content_generated,
			})
		})
		.collect())
}

/// Persists a message and pushes it to every member and delegate except
/// `sent_by_id` (or `sender` when sent directly).
#[allow(clippy::too_many_arguments)]
async fn deliver(
	state: &ApiState,
	group: &groups::Model,
	members: &[user::Model],
	sender: &user::Model,
	sent_by_id: Option<i32>,
	sent_by_token_id: Option<i32>,
	exclude: Option<i32>,
	impersonation_id: Option<Uuid>,
	content: &str,
	idempotency_key: Option<Uuid>,
	reply_to: Option<&ReplyTo>,
	attachment: Option<&MessageAttachment>,
	game: Option<&StartRequest>,
	paddle_match_id: Option<Uuid>,
) -> Result<(group_messages::Model, Option<ChatGame>, Option<SharedMatch>), GroupError> {
	let group_id = group.id;
	let generated = attachment.filter(|_| content.is_empty());
	let content = generated.map_or(content, |attachment| attachment.generated_text());
	let txn = state.database.begin().await?;
	let mut message = GroupMessages::insert(group_messages::ActiveModel {
		group_id: Set(group_id),
		sender_id: Set(sender.id),
		sent_by_id: Set(sent_by_id),
		sent_by_token_id: Set(sent_by_token_id),
		content: Set(seal(state, content)),
		sent_at: ActiveValue::NotSet,
		edited_at: Set(None),
		deleted_at: Set(None),
		idempotency_key: Set(idempotency_key),
		impersonation_id: Set(impersonation_id),
		reply_to_id: Set(reply_to.map(|reply| reply.id)),
		content_generated: Set(
			generated.is_some() || game.is_some() || paddle_match_id.is_some(),
		),
		paddle_match_id: Set(paddle_match_id),
		..Default::default()
	})
	.exec_with_returning(&txn)
	.await?;
	if let Some(attachment) = attachment {
		attach(&txn, attachment, &message).await?;
	}
	if let Some(game) = game {
		games::create(state, &txn, group, members, &message, game).await?;
	}
	txn.commit().await?;
	message.content = content.to_owned();
	let game = match game {
		Some(_) => load_game(state, message.id).await?,
		None => None,
	};
	let shared = load_shared_by(state, &message).await?;
	push_for_members(
		state,
		group_id,
		members.iter().map(|member| member.minecraft_uuid).collect(),
	);

	notify_loaded(state, members, exclude, || {
		ClientBoundPacket::GroupMessageReceived {
			group_id,
			message_id: message.id,
			sender: sender.minecraft_uuid,
			content: message.content.clone(),
			sent_at: message.sent_at,
			session_invite_id: None,
			session_invite_status: None,
			sent_by_staff: impersonation_id.is_some(),
			reply_to: reply_to.cloned(),
			attachment: attachment.cloned(),
			game: game.clone(),
			r#match: shared.clone(),
			content_generated: message.content_generated,
		}
	})
	.await?;

	Ok((message, game, shared))
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn send(
	State(state): State<ApiState>,
	caller: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<i32>,
	Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<GroupMessage>), GroupError> {
	post_message(&state, caller, staff, id, body, None, None).await
}

pub(super) async fn post_message(
	state: &ApiState,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	staff: Option<Actor>,
	id: i32,
	body: SendMessageRequest,
	game: Option<&StartRequest>,
	paddle_match_id: Option<Uuid>,
) -> Result<(StatusCode, Json<GroupMessage>), GroupError> {
	note_staff(staff);
	let (staff_user, staff_token) = match staff {
		Some(Actor::Player(id)) => (Some(id), None),
		Some(Actor::Token(id)) => (None, Some(id)),
		None => (None, None),
	};
	let (group, members) = sendable_chat(state, id, player.id).await?;

	let content = body.content.trim();
	let max = state.settings.get().chat.max_message_length;
	let missing = content.is_empty() && body.attachment_id.is_none();
	if missing || content.chars().count() > max {
		return Err(GroupError::InvalidContent(max));
	}

	if let Some(key) = body.idempotency_key
		&& let Some(existing) = GroupMessages::find()
			.filter(group_messages::Column::GroupId.eq(id))
			.filter(group_messages::Column::IdempotencyKey.eq(key))
			.one(&state.database)
			.await?
	{
		let reactions = load_reactions(&state.database, vec![existing.id])
			.await?
			.remove(&existing.id)
			.unwrap_or_default();
		let attachment = load_attachments(&state.database, vec![existing.id])
			.await?
			.remove(&existing.id)
			.filter(|_| existing.deleted_at.is_none());
		return Ok((
			StatusCode::OK,
			Json(GroupMessage {
				id: existing.id,
				sender: player.minecraft_uuid,
				content: if existing.deleted_at.is_some() {
					String::new()
				} else {
					open(state, &existing.content)
				},
				sent_at: existing.sent_at,
				edited_at: existing.edited_at,
				deleted_at: existing.deleted_at,
				deleted_by: existing.deleted_by,
				session_invite: None,
				sent_by: None,
				sent_by_staff: existing.impersonation_id.is_some(),
				reply_to: load_reply(state, existing.reply_to_id).await?,
				reactions,
				attachment,
				game: load_game(state, existing.id).await?,
				r#match: load_shared_by(state, &existing).await?,
				content_generated: existing.content_generated,
			}),
		));
	}

	if let Some(target) = body.reply_to {
		load_live_message(state, id, target).await?;
	}
	let reply_to = load_reply(state, body.reply_to).await?;
	let attachment = match body.attachment_id {
		Some(attachment) => Some(find_sendable(state, attachment, id, player.id).await?),
		None => None,
	};

	if state.chat_limit.check(player.id).await.is_some() {
		return Err(GroupError::TooManyMessages);
	}

	enforce_special_chat_cooldown(state, &group, &members, player.id).await?;

	let (message, game, shared) = deliver(
		state,
		&group,
		&members,
		&player,
		staff_user.or((actual_id != player.id).then_some(actual_id)),
		staff_token,
		(impersonation.is_none() && actual_id != player.id).then_some(actual_id),
		impersonation,
		content,
		body.idempotency_key,
		reply_to.as_ref(),
		attachment.as_ref(),
		game,
		paddle_match_id,
	)
	.await?;

	Ok((
		StatusCode::CREATED,
		Json(GroupMessage {
			id: message.id,
			sender: player.minecraft_uuid,
			content: message.content,
			sent_at: message.sent_at,
			edited_at: message.edited_at,
			deleted_at: None,
			deleted_by: None,
			session_invite: None,
			sent_by: None,
			sent_by_staff: impersonation.is_some(),
			reply_to,
			reactions: Vec::new(),
			attachment,
			game,
			r#match: shared,
			content_generated: message.content_generated,
		}),
	))
}

pub(crate) async fn load_live_message(
	state: &ApiState,
	group_id: i32,
	message_id: i64,
) -> Result<group_messages::Model, GroupError> {
	GroupMessages::find_by_id(message_id)
		.one(&state.database)
		.await?
		.filter(|message| message.group_id == group_id && message.deleted_at.is_none())
		.ok_or(GroupError::MessageMissing)
}

async fn load_own_message(
	state: &ApiState,
	group_id: i32,
	message_id: i64,
	sender_id: i32,
) -> Result<group_messages::Model, GroupError> {
	let message = load_live_message(state, group_id, message_id).await?;

	if message.sender_id != sender_id {
		return Err(GroupError::MessageForbidden);
	}

	Ok(message)
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn edit(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	Path((id, message_id)): Path<(i32, i64)>,
	Json(body): Json<EditMessageRequest>,
) -> Result<Json<GroupMessage>, GroupError> {
	let members = load_members(&state.database, id).await?;
	if !members.iter().any(|member| member.id == player.id) {
		return Err(GroupError::NotAMember);
	}
	let message = load_own_message(&state, id, message_id, player.id).await?;
	let group = load_group(&state, id).await?;
	require_dm_still_open(&state, &group, &members, player.id).await?;
	require_not_blocked_by_members(&state, &group, &members, player.id).await?;

	let settings = state.settings.get();
	let window = Duration::seconds(
		i64::try_from(settings.chat.edit_window_secs).unwrap_or(i64::MAX),
	);
	if Utc::now() - message.sent_at.with_timezone(&Utc) > window {
		return Err(GroupError::EditWindowClosed(
			settings.chat.edit_window_secs.div_ceil(60).max(1),
		));
	}

	let content = body.content.trim();
	let max = settings.chat.max_message_length;
	if content.is_empty() || content.chars().count() > max {
		return Err(GroupError::InvalidContent(max));
	}

	let session_invite_id = message.session_invite_id;
	let txn = state.database.begin().await?;
	let message = GroupMessages::find_by_id(message.id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|message| message.deleted_at.is_none())
		.ok_or(GroupError::MessageMissing)?;
	let mut message = if open(&state, &message.content) == content {
		message
	} else {
		GroupMessageEdits::insert(group_message_edits::ActiveModel {
			message_id: Set(message.id),
			content: Set(seal_if_plain(&state, message.content.clone())),
			replaced_at: ActiveValue::NotSet,
			..Default::default()
		})
		.exec_without_returning(&txn)
		.await?;
		let mut active: group_messages::ActiveModel = message.into();
		active.content = Set(seal(&state, content));
		active.content_generated = Set(false);
		active.edited_at = Set(Some(Utc::now().into()));
		active.update(&txn).await?
	};
	txn.commit().await?;
	message.content = content.to_owned();

	let exclude = (impersonation.is_none() && actual_id != player.id).then_some(actual_id);
	notify_loaded(&state, &members, exclude, || ClientBoundPacket::GroupMessageEdited {
		group_id: id,
		message_id: message.id,
		content: message.content.clone(),
		session_invite_status: None,
	})
	.await?;

	let reactions = load_reactions(&state.database, vec![message.id])
		.await?
		.remove(&message.id)
		.unwrap_or_default();
	let attachment = load_attachments(&state.database, vec![message.id])
		.await?
		.remove(&message.id);
	let game = load_game(&state, message.id).await?;
	let shared = load_shared_by(&state, &message).await?;
	Ok(Json(GroupMessage {
		id: message.id,
		sender: player.minecraft_uuid,
		content: message.content,
		sent_at: message.sent_at,
		edited_at: message.edited_at,
		deleted_at: None,
		deleted_by: None,
		session_invite: load_invite_info(&state, session_invite_id).await?,
		sent_by: None,
		sent_by_staff: message.impersonation_id.is_some(),
		reply_to: load_reply(&state, message.reply_to_id).await?,
		reactions,
		attachment,
		game,
		r#match: shared,
		content_generated: message.content_generated,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn delete(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Path((id, message_id)): Path<(i32, i64)>,
) -> Result<StatusCode, GroupError> {
	let group = load_group(&state, id).await?;
	let message = load_live_message(&state, id, message_id).await?;
	let deleted_by = deleter_role(&state, &group, &message, player.id)
		.await?
		.ok_or(GroupError::MessageForbidden)?;
	if deleted_by != MessageDeletedBy::Sender {
		require_membership(&state, id, player.id).await?;
	}

	mark_deleted(&state, message, deleted_by, None).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn deleter_role(
	state: &ApiState,
	group: &groups::Model,
	message: &group_messages::Model,
	player_id: i32,
) -> Result<Option<MessageDeletedBy>, GroupError> {
	if message.sender_id == player_id {
		return Ok(Some(MessageDeletedBy::Sender));
	}
	Ok(match group.kind {
		GroupKind::Group if group.owner_id == Some(player_id) => {
			Some(MessageDeletedBy::Owner)
		}
		GroupKind::Party => Parties::find()
			.filter(parties::Column::ChatGroupId.eq(group.id))
			.filter(parties::Column::LeaderId.eq(player_id))
			.one(&state.database)
			.await?
			.map(|_| MessageDeletedBy::PartyLeader),
		_ => None,
	})
}

pub(crate) async fn mark_deleted(
	state: &ApiState,
	message: group_messages::Model,
	deleted_by: MessageDeletedBy,
	exclude: Option<i32>,
) -> Result<(), DbErr> {
	let (group_id, message_id) = (message.group_id, message.id);
	let mut active: group_messages::ActiveModel = message.into();
	active.deleted_at = Set(Some(Utc::now().into()));
	active.deleted_by = Set(Some(deleted_by));
	let txn = state.database.begin().await?;
	active.update(&txn).await?;
	GroupMessageReactions::delete_many()
		.filter(group_message_reactions::Column::MessageId.eq(message_id))
		.exec(&txn)
		.await?;
	ChatGames::delete_many()
		.filter(chat_games::Column::MessageId.eq(message_id))
		.exec(&txn)
		.await?;
	txn.commit().await?;
	push_for_group(state, group_id);

	notify_members(state, group_id, exclude, || {
		ClientBoundPacket::GroupMessageDeleted {
			group_id,
			message_id,
			deleted_by,
		}
	})
	.await
}

pub(in crate::api) fn spawn_deleted_content_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(StdDuration::from_secs(60 * 60));
		loop {
			interval.tick().await;
			if let Err(error) = blank_deleted_content(&state).await {
				warn!("Unable to blank deleted message content: {error}");
			}
		}
	});
}

pub(super) async fn blank_deleted_content(state: &ApiState) -> Result<(), DbErr> {
	let retention = Duration::seconds(
		i64::try_from(state.settings.get().chat.deleted_content_retention_secs)
			.unwrap_or(i64::MAX),
	);
	let cutoff: DateTime<FixedOffset> = (Utc::now() - retention).into();
	let backend = state.database.get_database_backend();

	let edits = state
		.database
		.execute(Statement::from_sql_and_values(
			backend,
			"UPDATE group_message_edits SET content = '' WHERE content <> '' AND message_id IN \
			 (SELECT id FROM group_messages WHERE deleted_at < $1)",
			[cutoff.into()],
		))
		.await?;
	let messages = state
		.database
		.execute(Statement::from_sql_and_values(
			backend,
			"UPDATE group_messages SET content = '' WHERE deleted_at < $1 AND content <> ''",
			[cutoff.into()],
		))
		.await?;

	if messages.rows_affected() > 0 || edits.rows_affected() > 0 {
		tracing::info!(
			messages = messages.rows_affected(),
			edits = edits.rows_affected(),
			"Blanked deleted message content"
		);
	}
	attachments::sweep(state, cutoff).await?;
	calls::prune(state).await?;
	paddle::prune(state).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn mark_read(
	State(state): State<ApiState>,
	ChatPlayer {
		player,
		actual_id,
		impersonation,
	}: ChatPlayer,
	access: TokenAccess,
	Path((id, message_id)): Path<(i32, i64)>,
) -> Result<StatusCode, GroupError> {
	require_membership(&state, id, player.id).await?;
	if impersonation.is_some() {
		return Ok(StatusCode::NO_CONTENT);
	}

	// Clients may send an id that matches no row here, such as a local pending id. Storing one ahead
	// of every real message would hide later ones from the unread count, so clamp to the newest.
	let message_id = match GroupMessages::find_by_id(message_id)
		.filter(group_messages::Column::GroupId.eq(id))
		.one(&state.database)
		.await?
	{
		Some(_) => Some(message_id),
		None => {
			GroupMessages::find()
				.filter(group_messages::Column::GroupId.eq(id))
				.order_by_desc(group_messages::Column::Id)
				.select_only()
				.column(group_messages::Column::Id)
				.into_tuple::<i64>()
				.one(&state.database)
				.await?
		}
	};

	let Some(message_id) = message_id else {
		return Ok(StatusCode::NO_CONTENT);
	};

	let staff_view = access == TokenAccess::SpecialChat || actual_id != player.id;
	mark_read_up_to(&state, id, &player, message_id, staff_view).await?;

	Ok(StatusCode::NO_CONTENT)
}
