use axum::http::{Method, StatusCode};
use chrono::{Duration, Utc};
use entities::{chat_games, group_members, prelude::*};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
	Actor, Chat, GroupKind, HOUR, ImpersonationMode, Player, mint_special_chat_token,
};
use crate::api::permissions::perm;

const STARTED: &str = "Started a game of 8-Ball";

struct Game {
	id: Uuid,
	message: i64,
}

fn start_body() -> Value {
	json!({ "kind": "8_ball", "content": STARTED, "state": "secret rack", "preview": "secret board" })
}

fn next(turn: i32) -> Value {
	json!({ "turn": turn, "state": "s", "preview": "p" })
}

/// The status and error code of a response, for comparing both at once.
pub(super) fn refusal((status, body): (StatusCode, Value)) -> Value {
	json!([status.as_u16(), body["error"]])
}

impl Chat {
	async fn sealed() -> Option<Self> {
		Self::start(&[
			"--s3-bucket-endpoint=http://localhost:1",
			"--settings-path=/nonexistent/settings.json",
			"--message-encryption-keys=a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"--message-encryption-key-id=a",
		])
		.await
	}

	pub(super) async fn dm(&self, a: &Player, b: &Player) -> i32 {
		self.befriend(a, b).await;
		self.group(GroupKind::Dm, &[a, b]).await
	}

	async fn start_with(
		&self,
		token: &str,
		group: i32,
		body: Value,
	) -> (StatusCode, Value) {
		let path = format!("/v1/groups/{group}/games");
		self.call(token, Method::POST, &path, Some(body)).await
	}

	async fn start_game(&self, from: &Player, group: i32) -> Game {
		let (status, message) = self.start_with(&from.token, group, start_body()).await;
		assert_eq!(status, StatusCode::CREATED, "{message}");
		Game {
			id: message["game"]["id"]
				.as_str()
				.and_then(|id| id.parse().ok())
				.expect("test step"),
			message: message["id"].as_i64().expect("test step"),
		}
	}

	async fn act(
		&self,
		token: &str,
		game: &Game,
		action: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let path = format!("/v1/games/{}/{action}", game.id);
		self.call(token, Method::POST, &path, body).await
	}

	async fn join(&self, player: &Player, game: &Game) -> (StatusCode, Value) {
		self.act(&player.token, game, "join", None).await
	}

	async fn play(
		&self,
		player: &Player,
		game: &Game,
		body: Value,
	) -> (StatusCode, Value) {
		self.act(&player.token, game, "moves", Some(body)).await
	}

	async fn resign(&self, player: &Player, game: &Game) -> (StatusCode, Value) {
		self.act(&player.token, game, "resign", None).await
	}

	async fn open_game(&self, token: &str, game: &Game) -> (StatusCode, Value) {
		let path = format!("/v1/games/{}", game.id);
		self.call(token, Method::GET, &path, None).await
	}

	async fn game_row(&self, game: &Game) -> Option<chat_games::Model> {
		ChatGames::find_by_id(game.id)
			.one(&self.state.database)
			.await
			.expect("test step")
	}

	async fn idle(&self, game: &Game, by: Duration) {
		ChatGames::update_many()
			.col_expr(chat_games::Column::UpdatedAt, Expr::value(Utc::now() - by))
			.filter(chat_games::Column::Id.eq(game.id))
			.exec(&self.state.database)
			.await
			.expect("test step");
	}

	async fn leave(&self, player: &Player, group: i32) {
		GroupMembers::delete_many()
			.filter(group_members::Column::GroupId.eq(group))
			.filter(group_members::Column::UserId.eq(player.row.id))
			.exec(&self.state.database)
			.await
			.expect("test step");
	}
}

#[tokio::test]
async fn a_dm_game_goes_back_and_forth_until_someone_wins() {
	let Some(chat) = Chat::sealed().await else {
		return;
	};
	let (mut a, mut b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;

	let (status, sent) = chat.start_with(&a.token, dm, start_body()).await;
	assert_eq!(status, StatusCode::CREATED, "{sent}");
	let card = sent["game"].clone();
	let game = Game {
		id: card["id"]
			.as_str()
			.and_then(|id| id.parse().ok())
			.expect("test step"),
		message: sent["id"].as_i64().expect("test step"),
	};
	assert_eq!(
		card,
		json!({
			"id": game.id, "kind": "8_ball", "status": "active", "turn": 1, "starter": a.uuid(),
			"opponent": b.uuid(), "next_player": b.uuid(), "winner": null,
			"preview": "secret board", "updated_at": card["updated_at"]
		})
	);
	assert_eq!(
		(&sent["content"], &sent["content_generated"]),
		(&json!(STARTED), &json!(true))
	);
	let heard = b.heard("GroupMessageReceived");
	assert_eq!((heard.len(), &heard[0]["game"]), (1, &card));
	assert_eq!(
		(&heard[0]["content"], &heard[0]["content_generated"]),
		(&json!(STARTED), &json!(true))
	);
	assert_eq!(chat.history(&b, dm).await["messages"][0]["game"], card);
	let v0 = format!("/groups/{dm}/messages");
	let (_, listed) = chat.call(&b.token, Method::GET, &v0, None).await;
	assert_eq!(listed[0]["content"], STARTED, "all an old client shows");

	let row = chat.game_row(&game).await.expect("test step");
	for stored in [&row.state, &row.preview] {
		assert!(stored.starts_with("enc:v1:a:"), "{stored}");
	}
	let (status, opened) = chat.open_game(&b.token, &game).await;
	assert_eq!(
		(status, &opened["state"]),
		(StatusCode::OK, &json!("secret rack"))
	);
	assert_eq!(
		(
			&opened["group_id"],
			&opened["message_id"],
			&opened["preview"]
		),
		(&json!(dm), &json!(game.message), &card["preview"])
	);

	assert_eq!(
		refusal(chat.play(&a, &game, next(1)).await),
		json!([409, "game_not_your_turn"])
	);
	for old in [0, 2] {
		assert_eq!(
			refusal(chat.play(&b, &game, next(old)).await),
			json!([409, "game_turn"])
		);
	}
	assert!(a.heard("GroupGameUpdated").is_empty());

	let (status, moved) = chat
		.play(
			&b,
			&game,
			json!({ "turn": 1, "state": "after b", "preview": "board b" }),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{moved}");
	assert_eq!(
		(&moved["turn"], &moved["state"]),
		(&json!(2), &json!("after b"))
	);
	let row = chat.game_row(&game).await.expect("test step");
	assert!(row.state.starts_with("enc:v1:a:") && row.preview.starts_with("enc:v1:a:"));
	let heard = a.heard("GroupGameUpdated");
	assert_eq!(
		heard,
		[json!({
			"type": "GroupGameUpdated", "group_id": dm, "message_id": game.message,
			"actor": b.uuid(),
			"game": {
				"id": game.id, "kind": "8_ball", "status": "active", "turn": 2,
				"starter": a.uuid(), "opponent": b.uuid(), "next_player": a.uuid(),
				"winner": null, "preview": "board b", "updated_at": moved["updated_at"]
			}
		})]
	);
	assert_eq!(
		b.heard("GroupGameUpdated").len(),
		1,
		"the player's other devices"
	);

	let last = json!({ "turn": 2, "state": "end", "preview": "end", "result": "win" });
	let (status, ended) = chat.play(&a, &game, last).await;
	assert_eq!(status, StatusCode::OK, "{ended}");
	assert_eq!(
		(
			&ended["status"],
			&ended["winner"],
			&ended["next_player"],
			&ended["turn"]
		),
		(
			&json!("finished"),
			&json!(a.uuid()),
			&Value::Null,
			&json!(3)
		)
	);
	for player in [&a, &b] {
		assert_eq!(
			refusal(chat.play(player, &game, next(3)).await),
			json!([409, "game_over"])
		);
		assert_eq!(
			refusal(chat.resign(player, &game).await),
			json!([409, "game_over"])
		);
	}
}

#[tokio::test]
async fn a_result_is_seen_from_the_side_that_sends_it() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;
	for (result, winner) in [("lose", json!(a.uuid())), ("draw", Value::Null)] {
		let game = chat.start_game(&a, dm).await;
		let mut body = next(1);
		body["result"] = json!(result);
		let (status, ended) = chat.play(&b, &game, body).await;
		assert_eq!(
			(status, &ended["status"], &ended["winner"]),
			(StatusCode::OK, &json!("finished"), &winner)
		);
	}
}

#[tokio::test]
async fn only_one_of_two_moves_at_once_counts() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;
	for _ in 0..5 {
		let game = chat.start_game(&a, dm).await;
		let moves = tokio::join!(
			chat.play(&b, &game, next(1)),
			chat.play(&b, &game, next(1)),
			chat.play(&b, &game, next(1))
		);
		let mut statuses = [moves.0.0, moves.1.0, moves.2.0];
		statuses.sort();
		assert_eq!(
			statuses,
			[StatusCode::OK, StatusCode::CONFLICT, StatusCode::CONFLICT]
		);
		assert_eq!(a.heard("GroupGameUpdated").len(), 1);
		assert_eq!(chat.game_row(&game).await.map(|row| row.turn), Some(2));
	}
}

#[tokio::test]
async fn the_first_to_join_plays_and_the_rest_only_watch() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, b, c, outsider) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b, &c]).await;
	let game = chat.start_game(&a, group).await;
	let (_, opened) = chat.open_game(&b.token, &game).await;
	assert_eq!(
		(
			&opened["status"],
			&opened["opponent"],
			&opened["next_player"]
		),
		(&json!("open"), &Value::Null, &Value::Null)
	);

	assert_eq!(
		refusal(chat.join(&a, &game).await),
		json!([409, "game_own"])
	);
	assert_eq!(
		refusal(chat.play(&b, &game, next(1)).await),
		json!([403, "game_not_a_player"])
	);
	assert_eq!(
		refusal(chat.play(&a, &game, next(1)).await),
		json!([409, "game_not_your_turn"])
	);
	assert_eq!(chat.join(&outsider, &game).await.0, StatusCode::FORBIDDEN);

	let joins = tokio::join!(chat.join(&b, &game), chat.join(&c, &game));
	let (player, watcher) = if joins.0.0 == StatusCode::OK {
		(&b, &c)
	} else {
		(&c, &b)
	};
	let mut joins = [joins.0, joins.1];
	joins.sort_by_key(|(status, _)| *status);
	let [(status, joined), refused] = joins;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		(
			&joined["status"],
			&joined["opponent"],
			&joined["next_player"],
			&joined["turn"]
		),
		(
			&json!("active"),
			&json!(player.uuid()),
			&json!(player.uuid()),
			&json!(1)
		)
	);
	assert_eq!(joined["state"], "secret rack");
	assert_eq!(refusal(refused), json!([409, "game_taken"]));
	assert_eq!(
		chat.join(player, &game).await.0,
		StatusCode::OK,
		"a retry is fine"
	);
	let heard = a.heard("GroupGameUpdated");
	assert_eq!(
		(heard.len(), &heard[0]["actor"]),
		(1, &json!(player.uuid()))
	);

	assert_eq!(
		chat.open_game(&watcher.token, &game).await.0,
		StatusCode::OK
	);
	for refused in [
		chat.play(watcher, &game, next(1)).await,
		chat.resign(watcher, &game).await,
	] {
		assert_eq!(refusal(refused), json!([403, "game_not_a_player"]));
	}
	for (status, _) in [
		chat.open_game(&outsider.token, &game).await,
		chat.join(&outsider, &game).await,
		chat.play(&outsider, &game, next(1)).await,
		chat.resign(&outsider, &game).await,
		chat.start_with(&outsider.token, group, start_body()).await,
	] {
		assert_eq!(status, StatusCode::FORBIDDEN);
	}

	chat.leave(player, group).await;
	for (status, _) in [
		chat.open_game(&player.token, &game).await,
		chat.join(player, &game).await,
		chat.play(player, &game, next(1)).await,
		chat.resign(player, &game).await,
	] {
		assert_eq!(status, StatusCode::FORBIDDEN, "left the chat");
	}
	let (status, ended) = chat.resign(&a, &game).await;
	assert_eq!(
		(status, &ended["status"], &ended["winner"]),
		(StatusCode::OK, &json!("finished"), &json!(player.uuid()))
	);
}

#[tokio::test]
async fn resigning_hands_the_win_over() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, mut b) = (chat.player().await, chat.player().await);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let game = chat.start_game(&a, group).await;
	let (status, closed) = chat.resign(&a, &game).await;
	assert_eq!(
		(status, &closed["status"], &closed["winner"]),
		(StatusCode::OK, &json!("finished"), &Value::Null)
	);
	assert_eq!(
		refusal(chat.join(&b, &game).await),
		json!([409, "game_over"])
	);
	assert_eq!(b.heard("GroupGameUpdated").len(), 1);

	let game = chat.start_game(&a, group).await;
	chat.join(&b, &game).await;
	let (_, ended) = chat.resign(&a, &game).await;
	assert_eq!(ended["winner"], b.uuid(), "out of turn");
}

#[tokio::test]
async fn a_week_without_a_move_ends_the_game() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b, c) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b, &c]).await;
	let (joined, open) = (
		chat.start_game(&a, group).await,
		chat.start_game(&a, group).await,
	);
	chat.join(&b, &joined).await;
	for game in [&joined, &open] {
		chat.idle(game, Duration::days(7) - Duration::minutes(1))
			.await;
	}
	let (_, opened) = chat.open_game(&b.token, &joined).await;
	assert_eq!(opened["status"], "active");

	for game in [&joined, &open] {
		chat.idle(game, Duration::days(7) + Duration::minutes(1))
			.await;
		let (_, opened) = chat.open_game(&b.token, game).await;
		assert_eq!(
			(&opened["status"], &opened["next_player"], &opened["winner"]),
			(&json!("expired"), &Value::Null, &Value::Null)
		);
	}
	let expired = json!([409, "game_expired"]);
	assert_eq!(refusal(chat.play(&b, &joined, next(1)).await), expired);
	assert_eq!(refusal(chat.resign(&a, &joined).await), expired);
	assert_eq!(refusal(chat.join(&c, &open).await), expired);
	let messages = chat.history(&b, group).await["messages"].clone();
	assert_eq!(messages[0]["game"]["status"], "expired");

	let finished = chat.start_game(&a, group).await;
	chat.resign(&a, &finished).await;
	chat.idle(&finished, Duration::days(8)).await;
	assert_eq!(
		chat.open_game(&b.token, &finished).await.1["status"],
		"finished"
	);
}

#[tokio::test]
async fn games_follow_the_rules_for_messages() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, b, staff) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
	let started = chat.start_with(&a.token, dm, start_body()).await;
	assert_eq!(refusal(started), json!([409, "not_friends"]));
	chat.befriend(&a, &b).await;
	let game = chat.start_game(&a, dm).await;

	let read_only = chat
		.impersonate(&b, &staff, ImpersonationMode::ReadOnly)
		.await;
	assert_eq!(chat.open_game(&read_only, &game).await.0, StatusCode::OK);
	for (status, _) in [
		chat.start_with(&read_only, dm, start_body()).await,
		chat.act(&read_only, &game, "moves", Some(next(1))).await,
		chat.act(&read_only, &game, "resign", None).await,
	] {
		assert_eq!(status, StatusCode::FORBIDDEN);
	}
	let special = mint_special_chat_token(
		&chat.state,
		b.row.minecraft_uuid,
		HOUR,
		Actor::Player(staff.row.id),
	)
	.expect("test step");
	let (status, moved) = chat.act(&special, &game, "moves", Some(next(1))).await;
	assert_eq!(status, StatusCode::OK, "{moved}");
	chat.play(&a, &game, next(2)).await;
	a.heard("GroupGameUpdated");

	chat.block(&a, &b).await;
	let blocked = json!([409, "unavailable"]);
	assert_eq!(
		refusal(chat.start_with(&b.token, dm, start_body()).await),
		blocked
	);
	assert_eq!(refusal(chat.play(&b, &game, next(3)).await), blocked);
	assert_eq!(refusal(chat.join(&b, &game).await), blocked);
	assert_eq!(chat.open_game(&b.token, &game).await.0, StatusCode::OK);
	let (status, ended) = chat.resign(&b, &game).await;
	assert_eq!(
		(status, &ended["winner"]),
		(StatusCode::OK, &json!(a.uuid()))
	);
	assert!(
		a.heard("GroupGameUpdated").is_empty(),
		"nothing gets past a block"
	);
}

#[tokio::test]
async fn kinds_and_sizes_are_checked() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;
	let with = |field: &str, value: Value| {
		let mut body = start_body();
		body[field] = value;
		body
	};
	for kind in ["", "8 ball", "Chess", "é", "a/b", &"a".repeat(33)] {
		let started = chat
			.start_with(&a.token, dm, with("kind", json!(kind)))
			.await;
		assert_eq!(refusal(started), json!([400, "game_kind"]), "{kind}");
	}
	for (field, limit) in [("state", 8 * 1024), ("preview", 512)] {
		// Two bytes a letter: the limit is in bytes.
		let too_big = json!("é".repeat(limit / 2 + 1));
		let started = chat
			.start_with(&a.token, dm, with(field, too_big.clone()))
			.await;
		assert_eq!(refusal(started), json!([413, "game_too_big"]), "{field}");
		let game = chat.start_game(&a, dm).await;
		let mut body = next(1);
		body[field] = too_big;
		assert_eq!(
			refusal(chat.play(&b, &game, body.clone()).await),
			json!([413, "game_too_big"])
		);
		body[field] = json!("é".repeat(limit / 2));
		assert_eq!(chat.play(&b, &game, body).await.0, StatusCode::OK);
	}
	let max = chat.state.settings.get().chat.max_message_length;
	for content in [String::from(" "), "x".repeat(max + 1)] {
		let (status, _) = chat
			.start_with(&a.token, dm, with("content", json!(content)))
			.await;
		assert_eq!(status, StatusCode::BAD_REQUEST);
	}
	let messages = chat.history(&a, dm).await["messages"].clone();
	assert_eq!(
		messages.as_array().map(Vec::len),
		Some(2),
		"a refused game sends nothing"
	);
}

#[tokio::test]
async fn games_and_moves_are_limited() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;
	let elsewhere = chat.group(GroupKind::Group, &[&a, &b]).await;
	let first = chat.start_game(&a, dm).await;
	for _ in 1..5 {
		chat.start_game(&a, dm).await;
	}
	let too_many = json!([409, "game_limit"]);
	assert_eq!(
		refusal(chat.start_with(&a.token, dm, start_body()).await),
		too_many
	);
	let theirs = chat.start_game(&b, dm).await;
	chat.start_game(&a, elsewhere).await;
	chat.idle(&first, Duration::days(8)).await;
	chat.start_game(&a, dm).await;
	for _ in 0..2 {
		assert_eq!(
			refusal(chat.start_with(&a.token, dm, start_body()).await),
			too_many
		);
	}
	let too_fast = json!([429, "game_rate"]);
	assert_eq!(
		refusal(chat.start_with(&a.token, dm, start_body()).await),
		too_fast
	);

	for _ in 0..30 {
		let refused = chat.play(&b, &theirs, next(1)).await;
		assert_eq!(refusal(refused), json!([409, "game_not_your_turn"]));
	}
	assert_eq!(refusal(chat.play(&b, &theirs, next(1)).await), too_fast);
	assert_eq!(refusal(chat.resign(&b, &theirs).await), too_fast);
}

#[tokio::test]
async fn a_game_goes_with_its_message() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let dm = chat.dm(&a, &b).await;
	let game = chat.start_game(&a, dm).await;

	let path = format!("/groups/{dm}/messages/{}", game.message);
	let edit = json!({ "content": "your turn" });
	let (status, edited) = chat.call(&a.token, Method::PATCH, &path, Some(edit)).await;
	assert_eq!(
		(status, &edited["content_generated"]),
		(StatusCode::OK, &json!(false))
	);
	assert_eq!(edited["game"]["id"], json!(game.id));

	let (status, _) = chat.call(&a.token, Method::DELETE, &path, None).await;
	assert_eq!(status, StatusCode::NO_CONTENT);
	assert!(chat.game_row(&game).await.is_none());
	assert_eq!(
		chat.history(&b, dm).await["messages"][0]["game"],
		Value::Null
	);
	let missing = json!([404, "game_missing"]);
	assert_eq!(refusal(chat.play(&b, &game, next(1)).await), missing);
	assert_eq!(refusal(chat.open_game(&b.token, &game).await), missing);
}

#[tokio::test]
async fn erasing_either_player_removes_their_games() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, b, c) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b, &c]).await;
	let (started, joined, other) = (
		chat.start_game(&a, group).await,
		chat.start_game(&b, group).await,
		chat.start_game(&b, group).await,
	);
	chat.join(&a, &joined).await;
	chat.join(&c, &other).await;

	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let path = format!("/v1/admin/players/{}/erase", a.uuid());
	let confirm = json!({ "confirm": a.uuid() });
	let (status, body) = chat
		.call(&admin.token, Method::POST, &path, Some(confirm))
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	for gone in [&started, &joined] {
		assert!(chat.game_row(gone).await.is_none());
	}
	assert!(chat.game_row(&other).await.is_some());
	let messages = chat.history(&b, group).await["messages"].clone();
	assert_eq!(messages[1]["game"], Value::Null);
	assert_eq!(messages[1]["content"], STARTED);
}
