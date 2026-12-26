use std::{collections::HashMap, slice};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	chat_games::{ActiveModel, Column, Model},
	group_messages, groups,
	prelude::*,
	sea_orm_active_enums::{ChatGameStatus, GroupKind},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ActiveValue::{NotSet, Set},
	ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QuerySelect, Statement, TransactionTrait,
	sea_query::extension::postgres::PgFunc,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	message_privacy::{open, seal},
	v0::{
		account::TokenStaff,
		groups::{
			ChatPlayer, GroupError,
			messages::{
				GroupMessage, SendMessageRequest, load_authors, note_staff,
				notify_loaded, open_chat_members, post_message, sendable_chat,
			},
			require_membership,
		},
		websocket::structs::ClientBoundPacket,
	},
};

const MAX_IDLE: Duration = Duration::days(7);
const MAX_KIND_BYTES: usize = 32;
const MAX_STATE_BYTES: usize = 8 * 1024;
const MAX_PREVIEW_BYTES: usize = 512;
/// Games one player may have started in one chat that aren't over.
const MAX_OPEN_GAMES: u64 = 5;

#[derive(thiserror::Error, Debug)]
pub enum GameError {
	#[error("`kind` must be 1 to 32 of a-z, 0-9, `_` and `-`")]
	Kind,
	#[error("`state` can be up to 8 KB and `preview` up to 512 bytes")]
	TooBig,
	#[error("That game isn't available anymore.")]
	Missing,
	#[error("You're not playing in this game.")]
	NotAPlayer,
	#[error("Someone else already joined this game.")]
	Taken,
	#[error("You can't join your own game.")]
	Own,
	#[error("It's not your turn.")]
	NotYourTurn,
	#[error("The game has moved on. Open it again.")]
	Turn,
	#[error("This game is over.")]
	Over,
	#[error("This game ended because nobody played for 7 days.")]
	Expired,
	#[error("Finish the games you started in this chat first.")]
	TooManyOpen,
	#[error("You're playing too quickly. Try again in a minute.")]
	TooFast,
}

impl IntoResponse for GameError {
	fn into_response(self) -> Response {
		let (status, code) = match self {
			Self::Kind => (StatusCode::BAD_REQUEST, "game_kind"),
			Self::TooBig => (StatusCode::PAYLOAD_TOO_LARGE, "game_too_big"),
			Self::Missing => (StatusCode::NOT_FOUND, "game_missing"),
			Self::NotAPlayer => (StatusCode::FORBIDDEN, "game_not_a_player"),
			Self::Taken => (StatusCode::CONFLICT, "game_taken"),
			Self::Own => (StatusCode::CONFLICT, "game_own"),
			Self::NotYourTurn => (StatusCode::CONFLICT, "game_not_your_turn"),
			Self::Turn => (StatusCode::CONFLICT, "game_turn"),
			Self::Over => (StatusCode::CONFLICT, "game_over"),
			Self::Expired => (StatusCode::CONFLICT, "game_expired"),
			Self::TooManyOpen => (StatusCode::CONFLICT, "game_limit"),
			Self::TooFast => (StatusCode::TOO_MANY_REQUESTS, "game_rate"),
		};
		let body = serde_json::json!({ "error": code, "message": self.to_string() });
		(status, Json(body)).into_response()
	}
}

/// A turn-based game sent with a chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ChatGame {
	id: Uuid,
	kind: String,
	status: ChatGameStatus,
	/// The number to send with the next move.
	turn: i32,
	starter: Uuid,
	/// Null until someone joins.
	opponent: Option<Uuid>,
	/// Null unless the game is `active`.
	next_player: Option<Uuid>,
	/// Null for a draw, and for a game nobody joined.
	winner: Option<Uuid>,
	/// What the players' apps draw on the chat card.
	preview: String,
	updated_at: DateTime<FixedOffset>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct GameDetail {
	#[serde(flatten)]
	game: ChatGame,
	group_id: i32,
	message_id: i64,
	state: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct StartRequest {
	/// A short lower-case id, such as `8_ball`.
	kind: String,
	/// The text apps without this game show.
	content: String,
	/// The game after the starter's first turn, up to 8 KB. The server never reads it.
	state: String,
	/// Up to 512 bytes, for the chat card.
	preview: String,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MoveResult {
	Win,
	Lose,
	Draw,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveRequest {
	/// The game's current `turn`.
	turn: i32,
	state: String,
	preview: String,
	/// Ends the game, seen from the player who sends it.
	result: Option<MoveResult>,
}

enum Action {
	Join,
	Move(MoveRequest),
	Resign,
}

fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startChatGame")
		.summary("Start a game in a chat")
		.description(&format!(
			"For a starter who has played their first turn, so the other player is next \
			 with `turn` 1. Sends a normal message with `content`, `content_generated` and \
			 `game`; every rule for sending a message applies. In a DM the other person is \
			 the opponent and the game is `active`. In a group chat it's `open` until \
			 someone joins. After 7 days without a move a game is `expired`. Errors: 400 \
			 `game_kind`, 413 `game_too_big`, 409 `game_limit` with {MAX_OPEN_GAMES} games \
			 of theirs still going in this chat, 429 `game_rate`.",
		))
		.tag("groups")
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getChatGame")
		.summary("Open a game")
		.description(
			"For every member of the chat, players or not. 404 `game_missing` once the \
			 message is deleted.",
		)
		.tag("groups")
}

fn join_doc(op: TransformOperation) -> TransformOperation {
	op.id("joinChatGame")
		.summary("Join a game in a group chat")
		.description(
			"The first member to join is the opponent and plays next. Joining a game \
			 you're already the opponent in changes nothing. Members hear it as \
			 `GroupGameUpdated`. Needs the same access as sending a message. Errors: 409 \
			 `game_taken`, `game_own`, `game_over` or `game_expired`, 404 `game_missing`, \
			 429 `game_rate`.",
		)
		.tag("groups")
}

fn move_doc(op: TransformOperation) -> TransformOperation {
	op.id("playChatGame")
		.summary("Play your turn in a game")
		.description(
			"Send the game's current `turn` with everything the turn did, also when it \
			 was several shots. The other player is next, unless `result` ends the game. \
			 Members hear it as `GroupGameUpdated`. Needs the same access as sending a \
			 message. Errors: 409 `game_not_your_turn`, `game_turn` for another turn \
			 number, `game_over` or `game_expired`, 403 `game_not_a_player`, 413 \
			 `game_too_big`, 404 `game_missing`, 429 `game_rate`.",
		)
		.tag("groups")
}

fn resign_doc(op: TransformOperation) -> TransformOperation {
	op.id("resignChatGame")
		.summary("Give up a game")
		.description(
			"Either player, also when it isn't their turn or messages can't be sent \
			 anymore. The other player wins; a game nobody joined just ends. Members hear \
			 it as `GroupGameUpdated`, unless a message wouldn't reach them. Errors: 409 \
			 `game_over` or `game_expired`, 403 `game_not_a_player`, 404 `game_missing`, \
			 429 `game_rate`.",
		)
		.tag("groups")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route("/{id}/games", post_with(self::start, self::start_doc))
}

pub(crate) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}", get_with(self::view, self::view_doc))
		.api_route("/{id}/join", post_with(self::join, self::join_doc))
		.api_route("/{id}/moves", post_with(self::play, self::move_doc))
		.api_route("/{id}/resign", post_with(self::resign, self::resign_doc))
}

/// `Expired` is only worked out here, never stored.
fn status_of(game: &Model) -> ChatGameStatus {
	if game.status != ChatGameStatus::Finished && game.updated_at < Utc::now() - MAX_IDLE
	{
		ChatGameStatus::Expired
	} else {
		game.status
	}
}

fn check_sizes(state: &str, preview: &str) -> Result<(), GameError> {
	if state.len() > MAX_STATE_BYTES || preview.len() > MAX_PREVIEW_BYTES {
		return Err(GameError::TooBig);
	}
	Ok(())
}

fn check_kind(kind: &str) -> Result<(), GameError> {
	let allowed = |byte: u8| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
	if kind.is_empty() || kind.len() > MAX_KIND_BYTES || !kind.bytes().all(allowed) {
		return Err(GameError::Kind);
	}
	Ok(())
}

async fn load_players(
	state: &ApiState,
	games: &[Model],
) -> Result<HashMap<i32, Uuid>, DbErr> {
	let ids = games
		.iter()
		.flat_map(|game| [Some(game.starter_id), game.opponent_id])
		.flatten()
		.collect();
	load_authors(&state.database, ids).await
}

fn card(state: &ApiState, game: &Model, players: &HashMap<i32, Uuid>) -> ChatGame {
	let status = status_of(game);
	let uuid = |id: i32| players.get(&id).copied();
	ChatGame {
		id: game.id,
		kind: game.kind.clone(),
		status,
		turn: game.turn,
		starter: uuid(game.starter_id).unwrap_or_default(),
		opponent: game.opponent_id.and_then(uuid),
		next_player: game
			.next_player_id
			.filter(|_| status == ChatGameStatus::Active)
			.and_then(uuid),
		winner: game.winner_id.and_then(uuid),
		preview: open(state, &game.preview),
		updated_at: game.updated_at,
	}
}

/// Games by their message.
pub(super) async fn load_games(
	state: &ApiState,
	message_ids: Vec<i64>,
) -> Result<HashMap<i64, ChatGame>, DbErr> {
	let games = ChatGames::find()
		.filter(Column::MessageId.into_expr().eq(PgFunc::any(message_ids)))
		.all(&state.database)
		.await?;
	if games.is_empty() {
		return Ok(HashMap::new());
	}
	let players = load_players(state, &games).await?;
	Ok(games
		.iter()
		.map(|game| (game.message_id, card(state, game, &players)))
		.collect())
}

pub(super) async fn load_game(
	state: &ApiState,
	message_id: i64,
) -> Result<Option<ChatGame>, DbErr> {
	Ok(load_games(state, vec![message_id])
		.await?
		.remove(&message_id))
}

async fn detail(state: &ApiState, game: &Model) -> Result<GameDetail, DbErr> {
	let players = load_players(state, slice::from_ref(game)).await?;
	Ok(GameDetail {
		game: card(state, game, &players),
		group_id: game.group_id,
		message_id: game.message_id,
		state: open(state, &game.state),
	})
}

/// Adds the game to the message that announces it.
pub(super) async fn create(
	state: &ApiState,
	txn: &DatabaseTransaction,
	group: &groups::Model,
	members: &[user::Model],
	message: &group_messages::Model,
	game: &StartRequest,
) -> Result<(), GroupError> {
	// The count stays right when one player starts several games at once.
	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock(hashtext('chat_games'), $1)",
		[message.sender_id.into()],
	))
	.await?;
	let open_games = ChatGames::find()
		.filter(Column::GroupId.eq(group.id))
		.filter(Column::StarterId.eq(message.sender_id))
		.filter(Column::Status.ne(ChatGameStatus::Finished))
		.filter(Column::UpdatedAt.gte(Utc::now() - MAX_IDLE))
		.count(txn)
		.await?;
	if open_games >= MAX_OPEN_GAMES {
		return Err(GameError::TooManyOpen.into());
	}
	let opponent = members
		.iter()
		.map(|member| member.id)
		.find(|id| group.kind == GroupKind::Dm && *id != message.sender_id);
	ChatGames::insert(ActiveModel {
		id: Set(Uuid::new_v4()),
		group_id: Set(group.id),
		message_id: Set(message.id),
		kind: Set(game.kind.clone()),
		state: Set(seal(state, &game.state)),
		preview: Set(seal(state, &game.preview)),
		starter_id: Set(message.sender_id),
		opponent_id: Set(opponent),
		next_player_id: Set(opponent),
		turn: Set(1),
		status: Set(match opponent {
			Some(_) => ChatGameStatus::Active,
			None => ChatGameStatus::Open,
		}),
		winner_id: Set(None),
		created_at: NotSet,
		updated_at: Set(Utc::now().into()),
	})
	.exec_without_returning(txn)
	.await?;
	Ok(())
}

fn finish(game: &mut Model, winner: Option<i32>) {
	game.status = ChatGameStatus::Finished;
	game.next_player_id = None;
	game.winner_id = winner;
}

/// Returns whether anything changed.
fn apply(game: &mut Model, player: i32, action: Action) -> Result<bool, GameError> {
	match status_of(game) {
		ChatGameStatus::Finished => return Err(GameError::Over),
		ChatGameStatus::Expired => return Err(GameError::Expired),
		ChatGameStatus::Open | ChatGameStatus::Active => {}
	}
	let other = if player == game.starter_id {
		Ok(game.opponent_id)
	} else if Some(player) == game.opponent_id {
		Ok(Some(game.starter_id))
	} else {
		Err(GameError::NotAPlayer)
	};
	match action {
		Action::Join if player == game.starter_id => return Err(GameError::Own),
		Action::Join if other.is_ok() => return Ok(false),
		Action::Join if game.opponent_id.is_some() => return Err(GameError::Taken),
		Action::Join => {
			game.opponent_id = Some(player);
			game.next_player_id = Some(player);
			game.status = ChatGameStatus::Active;
		}
		Action::Move(turn) => {
			let other = other?;
			if game.next_player_id != Some(player) {
				return Err(GameError::NotYourTurn);
			}
			if game.turn != turn.turn {
				return Err(GameError::Turn);
			}
			game.turn += 1;
			game.state = turn.state;
			game.preview = turn.preview;
			match turn.result {
				None => game.next_player_id = other,
				Some(MoveResult::Win) => finish(game, Some(player)),
				Some(MoveResult::Lose) => finish(game, other),
				Some(MoveResult::Draw) => finish(game, None),
			}
		}
		Action::Resign => finish(game, other?),
	}
	Ok(true)
}

async fn find_game(state: &ApiState, id: Uuid) -> Result<Model, GroupError> {
	Ok(ChatGames::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(GameError::Missing)?)
}

async fn act(
	state: &ApiState,
	player: &user::Model,
	id: Uuid,
	action: Action,
) -> Result<Json<GameDetail>, GroupError> {
	let group_id = find_game(state, id).await?.group_id;
	let members = if matches!(action, Action::Resign) {
		require_membership(state, group_id, player.id).await?;
		open_chat_members(state, group_id, player.id).await?
	} else {
		Some(sendable_chat(state, group_id, player.id).await?.1)
	};
	if state.game_move_limit.check(player.id).await.is_some() {
		return Err(GameError::TooFast.into());
	}

	let txn = state.database.begin().await?;
	let mut game = ChatGames::find_by_id(id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.ok_or(GameError::Missing)?;
	let changed = apply(&mut game, player.id, action)?;
	if changed {
		game.updated_at = Utc::now().into();
		game = ActiveModel::from(game).reset_all().update(&txn).await?;
	}
	txn.commit().await?;

	let detail = detail(state, &game).await?;
	if changed && let Some(members) = members {
		notify_loaded(state, &members, None, || {
			ClientBoundPacket::GroupGameUpdated {
				group_id,
				message_id: detail.message_id,
				game: detail.game.clone(),
				actor: player.minecraft_uuid,
			}
		})
		.await?;
	}
	Ok(Json(detail))
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn start(
	State(state): State<ApiState>,
	caller: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<i32>,
	Json(body): Json<StartRequest>,
) -> Result<(StatusCode, Json<GroupMessage>), GroupError> {
	check_kind(&body.kind)?;
	check_sizes(&body.state, &body.preview)?;
	if state
		.game_start_limit
		.check(caller.player.id)
		.await
		.is_some()
	{
		return Err(GameError::TooFast.into());
	}
	let message = SendMessageRequest {
		content: body.content.clone(),
		..Default::default()
	};
	post_message(&state, caller, staff, id, message, Some(&body), None).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<GameDetail>, GroupError> {
	let game = find_game(&state, id).await?;
	require_membership(&state, game.group_id, player.id).await?;
	Ok(Json(detail(&state, &game).await?))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn join(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<Uuid>,
) -> Result<Json<GameDetail>, GroupError> {
	note_staff(staff);
	act(&state, &player, id, Action::Join).await
}

#[tracing::instrument(level = "debug", skip(state, body))]
async fn play(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<Uuid>,
	Json(mut body): Json<MoveRequest>,
) -> Result<Json<GameDetail>, GroupError> {
	note_staff(staff);
	check_sizes(&body.state, &body.preview)?;
	body.state = seal(&state, &body.state);
	body.preview = seal(&state, &body.preview);
	act(&state, &player, id, Action::Move(body)).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn resign(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<Uuid>,
) -> Result<Json<GameDetail>, GroupError> {
	note_staff(staff);
	act(&state, &player, id, Action::Resign).await
}
