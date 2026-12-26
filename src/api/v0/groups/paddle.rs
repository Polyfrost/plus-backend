use std::{
	collections::{HashMap, HashSet},
	sync::{Mutex as StdMutex, MutexGuard, PoisonError},
	time::{Duration as StdDuration, Instant},
};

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
use chrono::{DateTime, Duration, FixedOffset};
use entities::{
	group_messages, paddle_matches, paddle_ratings, prelude::*,
	sea_orm_active_enums::PaddleMatchStatus, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
	QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
	sea_query::{IntoCondition, OnConflict, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use tokio::{
	sync::Mutex,
	time::{MissedTickBehavior, interval},
};
use tracing::warn;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		state::ClientFeature,
		v0::{
			groups::{
				ChatPlayer, GroupError, OwnPlayer,
				calls::{has_client, is_busy, now},
				create::blocked_among,
				find_user_by_uuid,
				messages::{GroupMessage, SendMessageRequest, post_message},
			},
			social::friend_ids,
			websocket::{send_to_owners_with, structs::ClientBoundPacket},
		},
		v1::party::leave_voice_room,
	},
	database::author_uuid,
};

const CHALLENGE_TIME: Duration = Duration::seconds(60);
/// How long a match waits for the second report, and for a different one to be cleared up.
const REPORT_TIME: Duration = Duration::seconds(30);
/// Ends a match that nobody reports.
const MAX_PLAY_TIME: Duration = Duration::minutes(30);
const RECONNECT_GRACE: StdDuration = StdDuration::from_secs(30);
const SWEEP_INTERVAL: StdDuration = StdDuration::from_secs(1);
const MAX_VIEWERS: usize = 8;
const KEPT: Duration = Duration::days(90);
const UNANSWERED_LIMIT: u64 = 3;
const UNANSWERED_WINDOW: Duration = Duration::minutes(5);
const START_RATING: i32 = 1000;
const ELO_K: f64 = 32.0;
const SHARED_TEXT: &str = "Shared a Paddle match.";

type Time = DateTime<FixedOffset>;
type Match = paddle_matches::Model;

#[derive(thiserror::Error, Debug)]
pub enum PaddleError {
	#[error("Paddle matches are off right now.")]
	Off,
	#[error("Your account or this version of PolyPlus can't play Paddle matches.")]
	NotAllowed,
	#[error("That match isn't available anymore.")]
	Missing,
	#[error("You can't do that in this match.")]
	NotYours,
	#[error("You're already in a match.")]
	Busy,
	#[error("This match hasn't started yet.")]
	NotPlaying,
	#[error("This match is over.")]
	Over,
	#[error("That score isn't possible.")]
	BadScore,
	#[error("You already reported another score.")]
	AlreadyReported,
	#[error("Watching is off for this match.")]
	ViewersOff,
	#[error("This match has no room for more viewers.")]
	Full,
	#[error("You're challenging people too quickly. Try again in a minute.")]
	TooFast,
	#[error("They didn't answer. Try again in a few minutes.")]
	Unanswered,
}

impl IntoResponse for PaddleError {
	fn into_response(self) -> Response {
		let (status, code) = match self {
			Self::Off => (StatusCode::FORBIDDEN, "paddle_off"),
			Self::NotAllowed => (StatusCode::FORBIDDEN, "paddle_not_allowed"),
			Self::Missing => (StatusCode::NOT_FOUND, "match_missing"),
			Self::NotYours => (StatusCode::FORBIDDEN, "match_not_yours"),
			Self::Busy => (StatusCode::CONFLICT, "match_busy"),
			Self::NotPlaying => (StatusCode::CONFLICT, "match_not_playing"),
			Self::Over => (StatusCode::CONFLICT, "match_over"),
			Self::BadScore => (StatusCode::BAD_REQUEST, "match_bad_score"),
			Self::AlreadyReported => (StatusCode::CONFLICT, "match_already_reported"),
			Self::ViewersOff => (StatusCode::FORBIDDEN, "match_viewers_off"),
			Self::Full => (StatusCode::CONFLICT, "match_full"),
			Self::TooFast => (StatusCode::TOO_MANY_REQUESTS, "match_rate"),
			Self::Unanswered => (StatusCode::TOO_MANY_REQUESTS, "match_unanswered"),
		};
		let body = serde_json::json!({ "error": code, "message": self.to_string() });
		(status, Json(body)).into_response()
	}
}

#[derive(Debug, Default)]
pub(in crate::api) struct PaddleRuntime {
	/// Held for every change to a match, so a rating changes once and packets keep their order.
	/// shortcut: one lock for all matches, split it by player when requests wait on it.
	changes: Mutex<()>,
	/// Since when each player of a live match has no client that can play it.
	gone: StdMutex<HashMap<i32, Instant>>,
}

impl PaddleRuntime {
	pub(super) fn gone(&self) -> MutexGuard<'_, HashMap<i32, Instant>> {
		self.gone.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PaddleMatch {
	id: Uuid,
	challenger: Uuid,
	opponent: Uuid,
	status: PaddleMatchStatus,
	/// Set once both players reported the same score. Stays null after a forfeit.
	score: Option<PaddleScore>,
	/// Whether both players allow viewers.
	viewers_allowed: bool,
	/// How many people are watching.
	viewers: usize,
	winner: Option<Uuid>,
	/// What the winner's rating gained and the loser's lost.
	rating_change: Option<i32>,
	created_at: Time,
	/// When the challenge was accepted. Null until then.
	started_at: Option<Time>,
	/// Null while the match is `waiting` or `playing`.
	ended_at: Option<Time>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PaddleScore {
	challenger: i32,
	opponent: i32,
}

/// A match on the chat message that shares it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SharedMatch {
	id: Uuid,
	challenger: Uuid,
	opponent: Uuid,
	status: PaddleMatchStatus,
	score: Option<PaddleScore>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PaddlePlayer {
	/// Whether matches work right now. Without it, don't show a challenge button.
	paddle_enabled: bool,
	/// 1000 for someone who never finished a match.
	rating: i32,
	wins: i32,
	losses: i32,
	/// The match the player is in, when the caller plays in it or may watch it.
	#[serde(rename = "match")]
	live_match: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PeerRole {
	Player,
	Viewer,
}

#[derive(Debug, Serialize, JsonSchema)]
struct MatchPeer {
	player: Uuid,
	eos_product_user_id: String,
	/// Ignore game data that comes from a `viewer`.
	role: PeerRole,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ChallengeRequest {
	player: Uuid,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReportRequest {
	/// The caller's points.
	own: i32,
	/// The points of the other player.
	other: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ViewersRequest {
	allowed: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ShareRequest {
	group_id: i32,
}

fn challenge_doc(op: TransformOperation) -> TransformOperation {
	op.id("challengeToPaddle")
		.summary("Challenge a friend to a Paddle match")
		.description(
			"The friend hears `PaddleChallenge` and has 60 seconds to answer, then the \
			 challenge is `expired`. A rematch is a new challenge. Nothing tells the \
			 challenger whether someone is offline, Busy, in another match or not \
			 answering. Needs an open websocket with the `paddle` feature, like accepting, \
			 watching and sharing. Errors: 403 `paddle_off`, 403 `paddle_not_allowed` \
			 without that websocket, 404 for an unknown player, 409 `unavailable` for \
			 someone who isn't a friend, 409 `match_busy` while the caller plays or waits \
			 for an answer, 429 `match_rate` over 6 per minute, 429 `match_unanswered` \
			 after 3 unanswered challenges to the same friend in 5 minutes.",
		)
		.tag("paddle")
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getPaddleMatch")
		.summary("Get a Paddle match")
		.description(
			"For its players, also after it ended, and for people who watch or may watch \
			 it. 404 `match_missing` for everyone else.",
		)
		.tag("paddle")
}

fn accept_doc(op: TransformOperation) -> TransformOperation {
	op.id("acceptPaddleMatch")
		.summary("Accept a Paddle challenge")
		.description(
			"Starts the match. The first to 3 points wins. Withdraws the caller's own \
			 open challenge. Errors: 409 `match_over`, 409 `match_busy` while the caller \
			 plays another match, 403 `match_not_yours` for the challenger, 404 \
			 `match_missing`, 403 `paddle_off`, 403 `paddle_not_allowed`.",
		)
		.tag("paddle")
}

fn decline_doc(op: TransformOperation) -> TransformOperation {
	op.id("declinePaddleMatch")
		.summary("Decline a Paddle challenge")
		.description(
			"Changes nothing once the challenge was answered or ran out. Errors: 403 \
			 `match_not_yours` for the challenger, 404 `match_missing`.",
		)
		.tag("paddle")
}

fn forfeit_doc(op: TransformOperation) -> TransformOperation {
	op.id("forfeitPaddleMatch")
		.summary("Give up a Paddle match")
		.description(
			"Counts as a loss at once. While the challenge is still `waiting`, the \
			 challenger takes it back with this and no rating changes. Errors: 409 \
			 `match_over`, 409 `match_not_playing`, 403 `match_not_yours` for a viewer, 404 \
			 `match_missing`.",
		)
		.tag("paddle")
}

fn report_doc(op: TransformOperation) -> TransformOperation {
	op.id("reportPaddleMatch")
		.summary("Report the final score of a Paddle match")
		.description(
			"Both players report. When the reports match, the match is `finished` and both \
			 ratings change (Elo, K = 32). With one report, or two different ones, it's \
			 `void` 30 seconds after the first and no rating changes. The same goes for a \
			 player who is disconnected for 30 seconds and a match nobody reports within \
			 30 minutes. The first report of a player counts, and sending it again is \
			 fine. Errors: 400 `match_bad_score` unless one side has 3 points and the \
			 other 0 to 2, 409 `match_already_reported`, `match_over` or \
			 `match_not_playing`, 403 `match_not_yours` for a viewer, 404 `match_missing`.",
		)
		.tag("paddle")
}

fn watch_doc(op: TransformOperation) -> TransformOperation {
	op.id("watchPaddleMatch")
		.summary("Watch a Paddle match")
		.description(
			"For friends of either player, unless one of the players blocked them or is \
			 blocked by them. Up to 8 people. Errors: 404 `match_missing` for everyone \
			 else, 403 `match_viewers_off`, 403 `match_not_yours` for its players, 409 \
			 `match_full`, `match_over` or `match_not_playing`, 403 `paddle_off`, 403 \
			 `paddle_not_allowed`.",
		)
		.tag("paddle")
}

fn unwatch_doc(op: TransformOperation) -> TransformOperation {
	op.id("unwatchPaddleMatch")
		.summary("Stop watching a Paddle match")
		.description("Changes nothing for someone who isn't watching it.")
		.tag("paddle")
}

fn viewers_doc(op: TransformOperation) -> TransformOperation {
	op.id("setPaddleMatchViewers")
		.summary("Allow or refuse viewers in your Paddle match")
		.description(
			"Each player has their own switch, on at first, and people can watch while \
			 both are on. Turning it off removes everyone who is watching. Errors: 409 \
			 `match_over`, 403 `match_not_yours` for a viewer, 404 `match_missing`.",
		)
		.tag("paddle")
}

fn peers_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPaddleMatchPeers")
		.summary("List the EOS product user ids in a Paddle match")
		.description(
			"For checking who data in the room `match:<id>` comes from. Only for the \
			 players and viewers, and only while the match is `playing`. Lists the people \
			 whose id Epic confirmed. Errors: 409 `match_over` or `match_not_playing`, 404 \
			 `match_missing`, 403 `paddle_off`.",
		)
		.tag("paddle")
}

fn share_doc(op: TransformOperation) -> TransformOperation {
	op.id("sharePaddleMatch")
		.summary("Share your Paddle match in a chat")
		.description(
			"Sends a message with a `match`, for a match that is `playing` or `finished`. \
			 Only for its players. The chat's members can only watch it when they are a \
			 friend of a player. Counts as a chat message, with the same errors. Other \
			 errors: 409 `match_over` or `match_not_playing`, 403 `match_not_yours` for a \
			 viewer, 404 `match_missing`, 403 `paddle_off`, 403 `paddle_not_allowed`.",
		)
		.tag("paddle")
}

fn player_doc(op: TransformOperation) -> TransformOperation {
	op.id("getPaddlePlayer")
		.summary("Get a player's Paddle rating")
		.description(
			"`paddle_enabled` tells whether matches work now (`chat.paddle_enabled`, and \
			 the server has EOS set up). 404 for an unknown player.",
		)
		.tag("paddle")
}

pub(crate) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/matches", post_with(self::challenge, self::challenge_doc))
		.api_route("/matches/{id}", get_with(self::view, self::view_doc))
		.api_route(
			"/matches/{id}/accept",
			post_with(self::accept, self::accept_doc),
		)
		.api_route(
			"/matches/{id}/decline",
			post_with(self::decline, self::decline_doc),
		)
		.api_route(
			"/matches/{id}/forfeit",
			post_with(self::forfeit, self::forfeit_doc),
		)
		.api_route(
			"/matches/{id}/report",
			post_with(self::report, self::report_doc),
		)
		.api_route(
			"/matches/{id}/watch",
			post_with(self::watch, self::watch_doc),
		)
		.api_route(
			"/matches/{id}/unwatch",
			post_with(self::unwatch, self::unwatch_doc),
		)
		.api_route(
			"/matches/{id}/viewers",
			post_with(self::viewers, self::viewers_doc),
		)
		.api_route(
			"/matches/{id}/peers",
			get_with(self::peers, self::peers_doc),
		)
		.api_route(
			"/matches/{id}/share",
			post_with(self::share, self::share_doc),
		)
		.api_route("/players/{uuid}", get_with(self::player, self::player_doc))
}

fn players(game: &Match) -> [i32; 2] {
	[game.challenger_id, game.opponent_id]
}

fn other_player(game: &Match, player: i32) -> i32 {
	if player == game.challenger_id {
		game.opponent_id
	} else {
		game.challenger_id
	}
}

fn members(game: &Match) -> impl Iterator<Item = i32> {
	players(game)
		.into_iter()
		.chain(game.viewer_ids.iter().copied())
}

fn has_part(game: &Match, player: i32) -> bool {
	members(game).any(|member| member == player)
}

/// Who may be in the match's voice room.
fn in_room(game: &Match) -> Vec<i32> {
	if game.status == PaddleMatchStatus::Playing {
		members(game).collect()
	} else {
		Vec::new()
	}
}

fn allows_viewers(game: &Match) -> bool {
	game.challenger_allows_viewers && game.opponent_allows_viewers
}

fn end(game: &mut Match, status: PaddleMatchStatus, at: Time) {
	game.status = status;
	game.ended_at = Some(at);
	game.viewer_ids.clear();
}

fn win(game: &mut Match, winner: i32, at: Time) {
	game.winner_id = Some(winner);
	end(game, PaddleMatchStatus::Finished, at);
}

/// Ends the match without a result.
fn cancel(game: &mut Match, at: Time) {
	match game.status {
		PaddleMatchStatus::Waiting => end(game, PaddleMatchStatus::Expired, at),
		PaddleMatchStatus::Playing => end(game, PaddleMatchStatus::Void, at),
		_ => {}
	}
}

/// Brings the match up to `now`.
fn settle(game: &mut Match, now: Time) {
	let due = if game.status == PaddleMatchStatus::Waiting {
		game.created_at + CHALLENGE_TIME
	} else if let Some(reported_at) = game.reported_at {
		reported_at + REPORT_TIME
	} else {
		game.started_at.unwrap_or(game.created_at) + MAX_PLAY_TIME
	};
	if now >= due {
		cancel(game, due);
	}
}

fn settled(mut game: Match, now: Time) -> Match {
	settle(&mut game, now);
	game
}

/// [`settle`], also for players who are `away` and matches being off.
fn tidy(game: &mut Match, now: Time, on: bool, away: &HashSet<i32>) {
	settle(game, now);
	game.viewer_ids.retain(|viewer| !away.contains(viewer));
	// The challenger would see that someone is offline if their challenge ended early.
	let needed = match game.status {
		PaddleMatchStatus::Waiting => vec![game.challenger_id],
		_ => players(game).to_vec(),
	};
	if !on || needed.iter().any(|player| away.contains(player)) {
		cancel(game, now);
	}
}

fn require_playing(game: &Match) -> Result<(), PaddleError> {
	match game.status {
		PaddleMatchStatus::Playing => Ok(()),
		PaddleMatchStatus::Waiting => Err(PaddleError::NotPlaying),
		_ => Err(PaddleError::Over),
	}
}

fn apply_report(
	game: &mut Match,
	player: i32,
	(own, other): (i32, i32),
	now: Time,
) -> Result<(), PaddleError> {
	if !matches!((own, other), (3, 0..=2) | (0..=2, 3)) {
		return Err(PaddleError::BadScore);
	}
	let playing = require_playing(game);
	let (points, report) = if player == game.challenger_id {
		(vec![own, other], &mut game.challenger_report)
	} else {
		(vec![other, own], &mut game.opponent_report)
	};
	match report {
		Some(sent) if *sent == points => return Ok(()),
		Some(_) => return Err(PaddleError::AlreadyReported),
		None => {}
	}
	playing?;
	*report = Some(points);
	game.reported_at.get_or_insert(now);
	if game.challenger_report == game.opponent_report {
		let winner = if own > other {
			player
		} else {
			other_player(game, player)
		};
		win(game, winner, now);
	}
	Ok(())
}

/// The points that move from the loser to the winner.
pub(super) fn elo_change(winner: i32, loser: i32) -> i32 {
	let expected = 1.0 / (1.0 + 10_f64.powf(f64::from(loser - winner) / 400.0));
	#[allow(clippy::cast_possible_truncation)]
	let change = (ELO_K * (1.0 - expected)).round() as i32;
	change
}

/// Newest first.
async fn load(
	db: &impl ConnectionTrait,
	which: impl IntoCondition,
) -> Result<Vec<Match>, DbErr> {
	PaddleMatches::find()
		.filter(which)
		.order_by_desc(paddle_matches::Column::Id)
		.all(db)
		.await
}

async fn load_one(state: &ApiState, id: Uuid) -> Result<Match, GroupError> {
	Ok(PaddleMatches::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(PaddleError::Missing)?)
}

async fn load_live(state: &ApiState) -> Result<Vec<Match>, DbErr> {
	load(&state.database, paddle_matches::Column::EndedAt.is_null()).await
}

/// The match this player is in. An unanswered challenge only counts for who sent it.
async fn load_live_of(state: &ApiState, player: i32) -> Result<Option<Match>, DbErr> {
	let own = paddle_matches::Column::ChallengerId.eq(player).or(
		paddle_matches::Column::OpponentId
			.eq(player)
			.and(paddle_matches::Column::Status.eq(PaddleMatchStatus::Playing)),
	);
	let live = own.and(paddle_matches::Column::EndedAt.is_null());
	Ok(load(&state.database, live).await?.pop())
}

async fn load_users(
	db: &impl ConnectionTrait,
	ids: Vec<i32>,
) -> Result<HashMap<i32, user::Model>, DbErr> {
	Ok(User::find()
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(ids)))
		.all(db)
		.await?
		.into_iter()
		.map(|user| (user.id, user))
		.collect())
}

fn score(game: &Match) -> Option<PaddleScore> {
	let agreed = game.challenger_report == game.opponent_report;
	match game.challenger_report.as_deref() {
		Some(&[challenger, opponent]) if agreed => Some(PaddleScore {
			challenger,
			opponent,
		}),
		_ => None,
	}
}

fn show(game: &Match, users: &HashMap<i32, user::Model>) -> PaddleMatch {
	let uuid = |id: i32| users.get(&id).map(author_uuid).unwrap_or_default();
	PaddleMatch {
		id: game.id,
		challenger: uuid(game.challenger_id),
		opponent: uuid(game.opponent_id),
		status: game.status,
		score: score(game),
		viewers_allowed: allows_viewers(game),
		viewers: game.viewer_ids.len(),
		winner: game.winner_id.map(uuid),
		rating_change: game.rating_change,
		created_at: game.created_at,
		started_at: game.started_at,
		ended_at: game.ended_at,
	}
}

async fn show_one(
	state: &ApiState,
	game: &Match,
) -> Result<Json<PaddleMatch>, GroupError> {
	let users = load_users(&state.database, players(game).to_vec()).await?;
	Ok(Json(show(game, &users)))
}

/// The matches that these messages share, by match id.
pub(super) async fn load_shared(
	state: &ApiState,
	messages: impl IntoIterator<Item = &group_messages::Model>,
) -> Result<HashMap<Uuid, SharedMatch>, DbErr> {
	let ids = messages
		.into_iter()
		.filter(|message| message.deleted_at.is_none())
		.filter_map(|message| message.paddle_match_id)
		.collect::<Vec<_>>();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	let shared = paddle_matches::Column::Id.into_expr().eq(PgFunc::any(ids));
	let games = load(&state.database, shared).await?;
	let ids = games.iter().flat_map(players).collect();
	let users = load_users(&state.database, ids).await?;
	let now = now();
	Ok(games
		.into_iter()
		.map(|game| {
			let shown = show(&settled(game, now), &users);
			let shared = SharedMatch {
				id: shown.id,
				challenger: shown.challenger,
				opponent: shown.opponent,
				status: shown.status,
				score: shown.score,
			};
			(shared.id, shared)
		})
		.collect())
}

pub(super) async fn load_shared_by(
	state: &ApiState,
	message: &group_messages::Model,
) -> Result<Option<SharedMatch>, DbErr> {
	Ok(load_shared(state, [message]).await?.into_values().next())
}

pub(super) fn is_on(state: &ApiState) -> bool {
	state.eos.is_some() && state.settings.get().chat.paddle_enabled
}

fn require_on(state: &ApiState) -> Result<(), PaddleError> {
	if is_on(state) {
		Ok(())
	} else {
		Err(PaddleError::Off)
	}
}

/// Like for calls, a client whose account may not chat leaves out the `paddle` feature.
async fn require_allowed(
	state: &ApiState,
	player: &user::Model,
) -> Result<(), PaddleError> {
	require_on(state)?;
	if has_client(state, player.minecraft_uuid, ClientFeature::Paddle).await {
		Ok(())
	} else {
		Err(PaddleError::NotAllowed)
	}
}

/// Whether the player is someone who can watch, whatever state the match is in.
async fn may_watch(state: &ApiState, game: &Match, player: i32) -> Result<bool, DbErr> {
	let players = players(game);
	if players.contains(&player) {
		return Ok(false);
	}
	let friends = friend_ids(&state.database, player).await?;
	Ok(players.iter().any(|id| friends.contains(id))
		&& blocked_among(&state.database, player, players.to_vec())
			.await?
			.is_empty())
}

/// Whether the match can be shown to this player.
async fn is_shown_to(state: &ApiState, game: &Match, player: i32) -> Result<bool, DbErr> {
	Ok(has_part(game, player)
		|| (game.status == PaddleMatchStatus::Playing
			&& allows_viewers(game)
			&& may_watch(state, game, player).await?))
}

/// The match, up to date, for one of its players. Needs the lock.
async fn load_own(state: &ApiState, id: Uuid, player: i32) -> Result<Match, GroupError> {
	let game = load_one(state, id).await?;
	if !is_shown_to(state, &game, player).await? {
		return Err(PaddleError::Missing.into());
	}
	if !players(&game).contains(&player) {
		return Err(PaddleError::NotYours.into());
	}
	Ok(change(state, game, |game| settle(game, now())).await?)
}

/// Moves the points of a match that was just won.
async fn rate(
	db: &impl ConnectionTrait,
	game: &Match,
	winner: i32,
) -> Result<i32, DbErr> {
	let saved = PaddleRatings::find()
		.filter(paddle_ratings::Column::PlayerId.is_in(players(game)))
		.all(db)
		.await?;
	let [mut won, mut lost] = [winner, other_player(game, winner)].map(|player| {
		let rating = saved.iter().find(|rating| rating.player_id == player);
		rating.cloned().unwrap_or(unrated(player))
	});
	let change = elo_change(won.rating, lost.rating);
	won.rating += change;
	won.wins += 1;
	lost.rating -= change;
	lost.losses += 1;
	PaddleRatings::insert_many(
		[won, lost].map(|rating| rating.into_active_model().reset_all()),
	)
	.on_conflict(
		OnConflict::column(paddle_ratings::Column::PlayerId)
			.update_columns([
				paddle_ratings::Column::Rating,
				paddle_ratings::Column::Wins,
				paddle_ratings::Column::Losses,
			])
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;
	Ok(change)
}

fn unrated(player: i32) -> paddle_ratings::Model {
	paddle_ratings::Model {
		player_id: player,
		rating: START_RATING,
		wins: 0,
		losses: 0,
	}
}

/// Saves a match, then tells everyone in it and closes the room for who has no place in it
/// anymore. `before` is None for a new one. Needs the lock.
async fn commit(
	state: &ApiState,
	before: Option<&Match>,
	mut game: Match,
) -> Result<(Match, PaddleMatch), DbErr> {
	let told = before.map_or_else(
		|| HashSet::from([game.challenger_id]),
		|before| members(before).chain(members(&game)).collect(),
	);
	let ids = told.iter().copied().chain(players(&game)).collect();
	let users = load_users(&state.database, ids).await?;

	let txn = state.database.begin().await?;
	if game.rating_change.is_none()
		&& let Some(winner) = game.winner_id
	{
		game.rating_change = Some(rate(&txn, &game, winner).await?);
	}
	let row = game.clone().into_active_model().reset_all();
	if before.is_some() {
		row.update(&txn).await?;
	} else {
		row.insert(&txn).await?;
	}
	txn.commit().await?;

	let staying = in_room(&game);
	for player in before.map(in_room).unwrap_or_default() {
		if !staying.contains(&player)
			&& let Some(user) = users.get(&player)
		{
			leave_voice_room(state, room_name(game.id), user);
		}
	}
	let shown = show(&game, &users);
	let listeners = told
		.iter()
		.filter_map(|player| users.get(player))
		.map(|user| user.minecraft_uuid)
		.collect::<Vec<_>>();
	send_to_owners_with(state, &listeners, ClientFeature::Paddle, || {
		ClientBoundPacket::PaddleMatchUpdated {
			r#match: shown.clone(),
		}
	})
	.await;
	Ok((game, shown))
}

/// Changes one match. Needs the lock.
async fn change(
	state: &ApiState,
	before: Match,
	apply: impl FnOnce(&mut Match),
) -> Result<Match, DbErr> {
	let mut after = before.clone();
	apply(&mut after);
	if after == before {
		return Ok(before);
	}
	Ok(commit(state, Some(&before), after).await?.0)
}

async fn is_unanswered(
	state: &ApiState,
	challenger: i32,
	opponent: i32,
) -> Result<bool, DbErr> {
	let latest = PaddleMatches::find()
		.filter(paddle_matches::Column::ChallengerId.eq(challenger))
		.filter(paddle_matches::Column::OpponentId.eq(opponent))
		.filter(paddle_matches::Column::CreatedAt.gt(now() - UNANSWERED_WINDOW))
		.order_by_desc(paddle_matches::Column::Id)
		.limit(UNANSWERED_LIMIT)
		.all(&state.database)
		.await?;
	Ok(latest.len() as u64 == UNANSWERED_LIMIT
		&& latest.iter().all(|game| game.started_at.is_none()))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn challenge(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Json(body): Json<ChallengeRequest>,
) -> Result<(StatusCode, Json<PaddleMatch>), GroupError> {
	require_allowed(&state, &player).await?;
	if state.paddle_start_limit.check(player.id).await.is_some() {
		return Err(PaddleError::TooFast.into());
	}

	let _changes = state.paddle.changes.lock().await;
	let opponent = find_user_by_uuid(&state, body.player).await?;
	let is_friend = friend_ids(&state.database, player.id)
		.await?
		.contains(&opponent.id);
	let blocked = blocked_among(&state.database, player.id, vec![opponent.id]).await?;
	if !is_friend || !blocked.is_empty() || opponent.blacklisted {
		return Err(GroupError::Blocked);
	}
	if let Some(game) = load_live_of(&state, player.id).await? {
		let game = change(&state, game, |game| settle(game, now())).await?;
		if game.ended_at.is_none() {
			return Err(PaddleError::Busy.into());
		}
	}
	if is_unanswered(&state, player.id, opponent.id).await? {
		return Err(PaddleError::Unanswered.into());
	}

	let game = Match {
		id: Uuid::now_v7(),
		challenger_id: player.id,
		opponent_id: opponent.id,
		status: PaddleMatchStatus::Waiting,
		challenger_allows_viewers: true,
		opponent_allows_viewers: true,
		viewer_ids: Vec::new(),
		challenger_report: None,
		opponent_report: None,
		winner_id: None,
		rating_change: None,
		created_at: now(),
		started_at: None,
		reported_at: None,
		ended_at: None,
	};
	let (_, shown) = commit(&state, None, game).await?;
	let is_playing = load_live_of(&state, opponent.id)
		.await?
		.is_some_and(|game| game.status == PaddleMatchStatus::Playing);
	if !is_playing && !is_busy(&state, opponent.minecraft_uuid).await {
		send_to_owners_with(
			&state,
			[&opponent.minecraft_uuid],
			ClientFeature::Paddle,
			|| ClientBoundPacket::PaddleChallenge {
				r#match: shown.clone(),
			},
		)
		.await;
	}
	Ok((StatusCode::CREATED, Json(shown)))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<PaddleMatch>, GroupError> {
	let game = settled(load_one(&state, id).await?, now());
	if !is_shown_to(&state, &game, player.id).await? {
		return Err(PaddleError::Missing.into());
	}
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn accept(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<PaddleMatch>, GroupError> {
	require_allowed(&state, &player).await?;
	let _changes = state.paddle.changes.lock().await;
	let game = load_own(&state, id, player.id).await?;
	if game.opponent_id != player.id {
		return Err(PaddleError::NotYours.into());
	}
	if game.status == PaddleMatchStatus::Playing {
		return show_one(&state, &game).await;
	}
	if game.ended_at.is_some() {
		return Err(PaddleError::Over.into());
	}
	if let Some(other) = load_live_of(&state, player.id).await? {
		let other = change(&state, other, |other| settle(other, now())).await?;
		if other.status == PaddleMatchStatus::Playing {
			return Err(PaddleError::Busy.into());
		}
		change(&state, other, |other| cancel(other, now())).await?;
	}
	let game = change(&state, game, |game| {
		game.status = PaddleMatchStatus::Playing;
		game.started_at = Some(now());
	})
	.await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn decline(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<PaddleMatch>, GroupError> {
	let _changes = state.paddle.changes.lock().await;
	let game = load_own(&state, id, player.id).await?;
	if game.opponent_id != player.id {
		return Err(PaddleError::NotYours.into());
	}
	let game = change(&state, game, |game| {
		if game.status == PaddleMatchStatus::Waiting {
			end(game, PaddleMatchStatus::Declined, now());
		}
	})
	.await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn forfeit(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<PaddleMatch>, GroupError> {
	let _changes = state.paddle.changes.lock().await;
	let game = load_own(&state, id, player.id).await?;
	let takes_back =
		game.status == PaddleMatchStatus::Waiting && game.challenger_id == player.id;
	if !takes_back {
		require_playing(&game)?;
	}
	let game = change(&state, game, |game| {
		if takes_back {
			cancel(game, now());
		} else {
			let winner = other_player(game, player.id);
			win(game, winner, now());
		}
	})
	.await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn report(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
	Json(body): Json<ReportRequest>,
) -> Result<Json<PaddleMatch>, GroupError> {
	let _changes = state.paddle.changes.lock().await;
	let before = load_own(&state, id, player.id).await?;
	let mut after = before.clone();
	apply_report(&mut after, player.id, (body.own, body.other), now())?;
	let game = change(&state, before, |game| *game = after).await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn watch(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<PaddleMatch>, GroupError> {
	require_allowed(&state, &player).await?;
	let _changes = state.paddle.changes.lock().await;
	let game = load_one(&state, id).await?;
	if players(&game).contains(&player.id) {
		return Err(PaddleError::NotYours.into());
	}
	if !may_watch(&state, &game, player.id).await? {
		return Err(PaddleError::Missing.into());
	}
	let game = change(&state, game, |game| settle(game, now())).await?;
	require_playing(&game)?;
	if !allows_viewers(&game) {
		return Err(PaddleError::ViewersOff.into());
	}
	if !game.viewer_ids.contains(&player.id) && game.viewer_ids.len() >= MAX_VIEWERS {
		return Err(PaddleError::Full.into());
	}
	let game = change(&state, game, |game| {
		if !game.viewer_ids.contains(&player.id) {
			game.viewer_ids.push(player.id);
		}
	})
	.await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn unwatch(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<StatusCode, GroupError> {
	let _changes = state.paddle.changes.lock().await;
	if let Some(game) = PaddleMatches::find_by_id(id).one(&state.database).await? {
		change(&state, game, |game| {
			game.viewer_ids.retain(|viewer| *viewer != player.id);
		})
		.await?;
	}
	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn viewers(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
	Json(body): Json<ViewersRequest>,
) -> Result<Json<PaddleMatch>, GroupError> {
	let _changes = state.paddle.changes.lock().await;
	let game = load_own(&state, id, player.id).await?;
	if game.ended_at.is_some() {
		return Err(PaddleError::Over.into());
	}
	let game = change(&state, game, |game| {
		if player.id == game.challenger_id {
			game.challenger_allows_viewers = body.allowed;
		} else {
			game.opponent_allows_viewers = body.allowed;
		}
		if !allows_viewers(game) {
			game.viewer_ids.clear();
		}
	})
	.await?;
	show_one(&state, &game).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn peers(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Vec<MatchPeer>>, GroupError> {
	require_on(&state)?;
	let game = load_one(&state, id).await?;
	if !has_part(&game, player.id) {
		return Err(PaddleError::Missing.into());
	}
	let game = settled(game, now());
	require_playing(&game)?;
	let users = load_users(&state.database, in_room(&game)).await?;
	let peers = in_room(&game)
		.into_iter()
		.filter_map(|member| {
			let user = users.get(&member)?;
			user.eos_product_user_id_verified_at?;
			Some(MatchPeer {
				player: user.minecraft_uuid,
				eos_product_user_id: user.eos_product_user_id.clone()?,
				role: if players(&game).contains(&member) {
					PeerRole::Player
				} else {
					PeerRole::Viewer
				},
			})
		})
		.collect();
	Ok(Json(peers))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn share(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
	Json(body): Json<ShareRequest>,
) -> Result<(StatusCode, Json<GroupMessage>), GroupError> {
	require_allowed(&state, &player).await?;
	let game = {
		let _changes = state.paddle.changes.lock().await;
		load_own(&state, id, player.id).await?
	};
	if game.status != PaddleMatchStatus::Finished {
		require_playing(&game)?;
	}
	let caller = ChatPlayer {
		actual_id: player.id,
		player,
		impersonation: None,
	};
	let message = SendMessageRequest {
		content: SHARED_TEXT.to_owned(),
		..Default::default()
	};
	post_message(&state, caller, None, body.group_id, message, None, Some(id)).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn player(
	State(state): State<ApiState>,
	OwnPlayer(caller): OwnPlayer,
	Path(uuid): Path<Uuid>,
) -> Result<Json<PaddlePlayer>, GroupError> {
	let player = find_user_by_uuid(&state, uuid).await?;
	let rating = PaddleRatings::find_by_id(player.id)
		.one(&state.database)
		.await?
		.unwrap_or(unrated(player.id));
	let live = load_live_of(&state, player.id)
		.await?
		.map(|game| settled(game, now()))
		.filter(|game| game.ended_at.is_none() && is_on(&state));
	let live_match = match live {
		Some(game) if is_shown_to(&state, &game, caller.id).await? => Some(game.id),
		_ => None,
	};
	Ok(Json(PaddlePlayer {
		paddle_enabled: is_on(&state),
		rating: rating.rating,
		wins: rating.wins,
		losses: rating.losses,
		live_match,
	}))
}

pub(in crate::api) fn room_name(game: Uuid) -> String {
	format!("m{}", game.simple())
}

/// Whether the player may be in this match's voice room right now.
pub(in crate::api) async fn may_enter_room(
	state: &ApiState,
	game: Uuid,
	player: i32,
) -> Result<bool, DbErr> {
	if !is_on(state) {
		return Ok(false);
	}
	Ok(PaddleMatches::find_by_id(game)
		.one(&state.database)
		.await?
		.is_some_and(|game| in_room(&settled(game, now())).contains(&player)))
}

/// Ends the match of two players who aren't friends anymore, and takes them out of the
/// matches they can't watch anymore.
pub(crate) async fn friendship_ended(
	state: &ApiState,
	a: i32,
	b: i32,
) -> Result<(), DbErr> {
	let _changes = state.paddle.changes.lock().await;
	for game in load_live(state).await? {
		if players(&game).contains(&a) && players(&game).contains(&b) {
			change(state, game, |game| cancel(game, now())).await?;
			continue;
		}
		let mut left = Vec::new();
		for viewer in [a, b] {
			if game.viewer_ids.contains(&viewer)
				&& !may_watch(state, &game, viewer).await?
			{
				left.push(viewer);
			}
		}
		change(state, game, |game| {
			game.viewer_ids.retain(|viewer| !left.contains(viewer));
		})
		.await?;
	}
	Ok(())
}

/// Takes the player out of every live match.
pub(crate) async fn leave_matches(state: &ApiState, player: i32) -> Result<(), DbErr> {
	let _changes = state.paddle.changes.lock().await;
	for game in load_live(state).await? {
		change(state, game, |game| {
			game.viewer_ids.retain(|viewer| *viewer != player);
			if players(game).contains(&player) {
				cancel(game, now());
			}
		})
		.await?;
	}
	Ok(())
}

/// Who of these players has had no client that can play for too long.
async fn find_away(state: &ApiState, users: &HashMap<i32, user::Model>) -> HashSet<i32> {
	let mut missing = HashSet::new();
	for user in users.values() {
		if !has_client(state, user.minecraft_uuid, ClientFeature::Paddle).await {
			missing.insert(user.id);
		}
	}
	let now = Instant::now();
	let mut gone = state.paddle.gone();
	gone.retain(|player, _| missing.contains(player));
	for player in missing {
		gone.entry(player).or_insert(now);
	}
	gone.iter()
		.filter(|(_, since)| since.elapsed() >= RECONNECT_GRACE)
		.map(|(player, _)| *player)
		.collect()
}

pub(super) async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let games = load_live(state).await?;
	let members = games.iter().flat_map(members).collect();
	let users = load_users(&state.database, members).await?;
	let away = find_away(state, &users).await;
	let on = is_on(state);
	for game in games {
		let mut due = game.clone();
		tidy(&mut due, now(), on, &away);
		if due == game {
			continue;
		}
		let _changes = state.paddle.changes.lock().await;
		if let Some(game) = PaddleMatches::find_by_id(game.id)
			.one(&state.database)
			.await?
		{
			change(state, game, |game| tidy(game, now(), on, &away)).await?;
		}
	}
	Ok(())
}

/// Ends what no request ends: challenges nobody answers, matches nobody reports, players
/// whose game crashed, and every match once the setting is off.
pub(crate) fn spawn_match_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(SWEEP_INTERVAL);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				warn!("Unable to sweep Paddle matches: {error}");
			}
		}
	});
}

pub(super) async fn prune(state: &ApiState) -> Result<(), DbErr> {
	PaddleMatches::delete_many()
		.filter(paddle_matches::Column::EndedAt.lt(now() - KEPT))
		.exec(&state.database)
		.await?;
	Ok(())
}
