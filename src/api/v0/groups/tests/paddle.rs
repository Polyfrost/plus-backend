use std::{
	env,
	time::{Duration as StdDuration, Instant},
};

use axum::http::{Method, StatusCode};
use chrono::Duration;
use entities::{
	paddle_matches, paddle_ratings, prelude::*, relationships,
	sea_orm_active_enums::PlayerStatus, user,
};
use futures::future::join_all;
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde_json::{Value, json};
use tokio::{
	join,
	sync::{RwLock, RwLockReadGuard},
};
use uuid::Uuid;

use super::{
	Actor, Chat, GroupKind, HOUR, ImpersonationMode, Player, TokenAccess,
	calls::{Device, time},
	games::refusal,
	mint_special_chat_token,
};
use crate::api::{
	eos::fake_epic::asked,
	permissions::perm,
	state::ClientFeature,
	v0::{
		groups::paddle::{elo_change, prune, sweep},
		websocket::unregister_connection,
	},
};

/// Held for writing by tests that sweep, which reaches every match in the shared database.
static ALL_MATCHES: RwLock<()> = RwLock::const_new(());

const EOS: [&str; 3] = [
	"--eos-trusted-client-id=test",
	"--eos-trusted-client-secret=test",
	"--eos-deployment-id=test",
];

fn path(game: &Value, action: &str) -> String {
	let id = game["id"].as_str().expect("test step");
	format!("/v1/paddle/matches/{id}{action}")
}

fn id(game: &Value) -> Uuid {
	game["id"]
		.as_str()
		.and_then(|id| id.parse().ok())
		.expect("test step")
}

fn room(game: &Value) -> String {
	format!("m{}", id(game).simple())
}

fn refused(status: u16, code: &str) -> Value {
	json!([status, code])
}

impl Chat {
	async fn over_eos(eos: &[&str]) -> Option<Self> {
		let settings = env::temp_dir().join(format!("{}.json", Uuid::new_v4()));
		let settings = format!("--settings-path={}", settings.display());
		let args = ["--s3-bucket-endpoint=http://localhost:1", &settings];
		Self::start(&[&args, eos].concat()).await
	}

	async fn for_paddle() -> Option<Self> {
		let chat = Self::over_eos(&EOS).await?;
		chat.set(json!({ "paddle_enabled": true }));
		Some(chat)
	}

	async fn with_paddle() -> Option<(Self, RwLockReadGuard<'static, ()>)> {
		let guard = ALL_MATCHES.read().await;
		Some((Self::for_paddle().await?, guard))
	}

	async fn open(&self, player: &Player) -> Device {
		self.connect_with(player, TokenAccess::Player, &[ClientFeature::Paddle])
			.await
	}

	async fn opponent(&self) -> (Player, Device) {
		let player = self.player().await;
		let device = self.open(&player).await;
		(player, device)
	}

	async fn friend_of(&self, player: &Player) -> (Player, Device) {
		let (friend, device) = self.opponent().await;
		self.befriend(player, &friend).await;
		(friend, device)
	}

	async fn unfriend(&self, a: &Player, b: &Player) {
		Relationships::delete_many()
			.filter(relationships::Column::UserAId.eq(a.row.id.min(b.row.id)))
			.filter(relationships::Column::UserBId.eq(a.row.id.max(b.row.id)))
			.exec(&self.state.database)
			.await
			.expect("test step");
	}

	async fn challenge(&self, from: &Player, to: &Player) -> (StatusCode, Value) {
		let body = json!({ "player": to.uuid() });
		self.call(&from.token, Method::POST, "/v1/paddle/matches", Some(body))
			.await
	}

	async fn challenged(&self, from: &Player, to: &Player) -> Value {
		let (status, game) = self.challenge(from, to).await;
		assert_eq!(status, StatusCode::CREATED, "{game}");
		game
	}

	async fn on_match(
		&self,
		player: &Player,
		game: &Value,
		action: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let path = path(game, &format!("/{action}"));
		self.call(&player.token, Method::POST, &path, body).await
	}

	async fn done(&self, player: &Player, game: &Value, action: &str) -> Value {
		let (status, game) = self.on_match(player, game, action, None).await;
		assert!(status.is_success(), "{action} {game}");
		game
	}

	async fn playing(&self, a: &Player, b: &Player) -> Value {
		let game = self.challenged(a, b).await;
		self.done(b, &game, "accept").await
	}

	async fn reports(
		&self,
		player: &Player,
		game: &Value,
		own: i32,
		other: i32,
	) -> (StatusCode, Value) {
		let body = json!({ "own": own, "other": other });
		self.on_match(player, game, "report", Some(body)).await
	}

	async fn allow_viewers(
		&self,
		player: &Player,
		game: &Value,
		on: bool,
	) -> (StatusCode, Value) {
		let body = json!({ "allowed": on });
		self.on_match(player, game, "viewers", Some(body)).await
	}

	async fn share_in(
		&self,
		player: &Player,
		game: &Value,
		group: i32,
	) -> (StatusCode, Value) {
		let body = json!({ "group_id": group });
		self.on_match(player, game, "share", Some(body)).await
	}

	async fn open_match(&self, player: &Player, game: &Value) -> (StatusCode, Value) {
		self.call(&player.token, Method::GET, &path(game, ""), None)
			.await
	}

	async fn match_of(&self, player: &Player, game: &Value) -> Value {
		let (status, game) = self.open_match(player, game).await;
		assert_eq!(status, StatusCode::OK, "{game}");
		game
	}

	async fn match_peers(&self, player: &Player, game: &Value) -> (StatusCode, Value) {
		self.call(&player.token, Method::GET, &path(game, "/peers"), None)
			.await
	}

	async fn enter(
		&self,
		player: &Player,
		provider: &str,
		game: &Value,
	) -> (StatusCode, Value) {
		let body = json!({ "room": format!("match:{}", id(game)) });
		let path = format!("/v1/voice/{provider}/credentials");
		self.call(&player.token, Method::POST, &path, Some(body))
			.await
	}

	async fn profile(&self, viewer: &Player, player: &Player) -> Value {
		let path = format!("/v1/paddle/players/{}", player.uuid());
		let (status, body) = self.call(&viewer.token, Method::GET, &path, None).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		body
	}

	/// Rating, wins and losses.
	async fn record(&self, player: &Player) -> Value {
		let profile = self.profile(player, player).await;
		json!([profile["rating"], profile["wins"], profile["losses"]])
	}

	async fn rate_at(&self, player: &Player, rating: i32) {
		PaddleRatings::insert(paddle_ratings::ActiveModel {
			player_id: Set(player.row.id),
			rating: Set(rating),
			..Default::default()
		})
		.exec_without_returning(&self.state.database)
		.await
		.expect("test step");
	}

	/// Moves the match's own times back.
	async fn age_match(&self, game: &Value, by: Duration) {
		let game = PaddleMatches::find_by_id(id(game))
			.one(&self.state.database)
			.await
			.expect("test step")
			.expect("test step");
		PaddleMatches::update(paddle_matches::ActiveModel {
			id: Set(game.id),
			created_at: Set(game.created_at - by),
			started_at: Set(game.started_at.map(|at| at - by)),
			reported_at: Set(game.reported_at.map(|at| at - by)),
			ended_at: Set(game.ended_at.map(|at| at - by)),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step");
	}

	async fn sweep_matches(&self) {
		sweep(&self.state).await.expect("test step");
	}

	/// As if everyone who is gone had left 31 seconds ago.
	fn paddle_grace_is_over(&self) {
		let then = Instant::now()
			.checked_sub(StdDuration::from_secs(31))
			.expect("test step");
		for since in self.state.paddle.gone().values_mut() {
			*since = then;
		}
	}
}

#[test]
fn a_rating_follows_elo_with_k_32() {
	assert_eq!(elo_change(1000, 1000), 16);
	assert_eq!(elo_change(1400, 1000), 3);
	assert_eq!(elo_change(1000, 1400), 29);
	assert_eq!(elo_change(4000, 0), 0);
	assert_eq!(elo_change(0, 4000), 32);
}

#[tokio::test]
async fn a_match_is_challenged_played_and_rated() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (b, mut b_pc) = chat.friend_of(&a).await;
	let (mut a_laptop, mut b_laptop) = (chat.open(&a).await, chat.open(&b).await);
	let calls = &[ClientFeature::Calls];
	let mut old = chat.connect_with(&b, TokenAccess::Player, calls).await;
	assert_eq!(chat.record(&a).await, json!([1000, 0, 0]));

	let game = chat.challenged(&a, &b).await;
	let waiting = json!({
		"id": game["id"], "challenger": a.uuid(), "opponent": b.uuid(),
		"status": "waiting", "score": null, "viewers_allowed": true, "viewers": 0,
		"winner": null, "rating_change": null,
		"created_at": game["created_at"], "started_at": null, "ended_at": null,
	});
	assert_eq!(game, waiting);
	for device in [&mut b_pc, &mut b_laptop] {
		assert_eq!(
			device.heard(),
			[json!({ "type": "PaddleChallenge", "match": waiting })]
		);
	}
	for device in [&mut a_pc, &mut a_laptop] {
		assert_eq!(
			device.heard(),
			[json!({ "type": "PaddleMatchUpdated", "match": waiting })]
		);
	}

	assert_eq!(
		refusal(chat.on_match(&a, &game, "accept", None).await),
		refused(403, "match_not_yours")
	);
	let playing = chat.done(&b, &game, "accept").await;
	assert_eq!(playing["status"], "playing");
	assert!(playing["started_at"].is_string());
	assert_eq!(chat.done(&b, &game, "accept").await, playing);
	for device in [&mut a_pc, &mut a_laptop, &mut b_pc, &mut b_laptop] {
		assert_eq!(
			device.heard(),
			[json!({ "type": "PaddleMatchUpdated", "match": playing })]
		);
	}

	let (status, one) = chat.reports(&a, &game, 3, 1).await;
	assert_eq!(
		(status, &one["status"]),
		(StatusCode::OK, &json!("playing"))
	);
	assert_eq!(one["score"], Value::Null);
	assert_eq!(chat.record(&a).await, json!([1000, 0, 0]));
	let (status, over) = chat.reports(&b, &game, 1, 3).await;
	assert_eq!(status, StatusCode::OK, "{over}");
	assert_eq!(over["status"], "finished");
	assert_eq!(over["score"], json!({ "challenger": 3, "opponent": 1 }));
	assert_eq!(
		(&over["winner"], &over["rating_change"]),
		(&json!(a.uuid()), &json!(16))
	);
	assert!(over["ended_at"].is_string());
	assert_eq!(
		b_laptop.heard().last().map(|packet| &packet["match"]),
		Some(&over)
	);
	assert_eq!(chat.reports(&a, &game, 3, 1).await, (StatusCode::OK, over));
	assert_eq!(chat.record(&a).await, json!([1016, 1, 0]));
	assert_eq!(chat.record(&b).await, json!([984, 0, 1]));
	assert!(old.heard().is_empty());

	let rematch = chat.playing(&b, &a).await;
	assert_ne!(rematch["id"], game["id"]);
	chat.reports(&b, &rematch, 3, 2).await;
	let (_, over) = chat.reports(&a, &rematch, 2, 3).await;
	assert_eq!(over["rating_change"], 17);
	assert_eq!(chat.record(&a).await, json!([999, 1, 1]));
	assert_eq!(chat.record(&b).await, json!([1001, 1, 1]));
}

#[tokio::test]
async fn a_blocked_friend_and_a_stranger_get_the_same_answer() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (stranger, mut stranger_pc) = chat.opponent().await;
	let (blocks, mut blocks_pc) = chat.friend_of(&a).await;
	let (blocked, mut blocked_pc) = chat.friend_of(&a).await;
	let (banned, _banned) = chat.friend_of(&a).await;
	chat.block(&blocks, &a).await;
	chat.block(&a, &blocked).await;
	User::update_many()
		.col_expr(user::Column::Blacklisted, Expr::value(true))
		.filter(user::Column::Id.eq(banned.row.id))
		.exec(&chat.state.database)
		.await
		.expect("test step");

	let answer = chat.challenge(&a, &stranger).await;
	for player in [&blocks, &blocked, &banned, &a] {
		assert_eq!(chat.challenge(&a, player).await, answer);
	}
	assert_eq!(refusal(answer), refused(409, "unavailable"));
	for device in [&mut stranger_pc, &mut blocks_pc, &mut blocked_pc] {
		assert!(device.heard().is_empty());
	}
	for player in [&stranger, &blocks] {
		assert_eq!(
			chat.profile(&a, player).await,
			json!({ "paddle_enabled": true, "rating": 1000, "wins": 0, "losses": 0, "match": null })
		);
	}

	let (c, _c) = chat.opponent().await;
	let nobody = json!({ "player": Uuid::new_v4() });
	let (status, _) = chat
		.call(&c.token, Method::POST, "/v1/paddle/matches", Some(nobody))
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_challenger_cannot_tell_why_nobody_answers() {
	let _alone = ALL_MATCHES.write().await;
	let Some(chat) = Chat::for_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (quiet, mut quiet_pc) = chat.friend_of(&a).await;
	let (busy, mut busy_pc) = chat.friend_of(&a).await;
	let (plays, mut plays_pc) = chat.friend_of(&a).await;
	let (other, _other) = chat.friend_of(&plays).await;
	let (offline, no_paddle) = (chat.player().await, chat.player().await);
	let calls = &[ClientFeature::Calls];
	let mut old = chat
		.connect_with(&no_paddle, TokenAccess::Player, calls)
		.await;
	chat.befriend(&a, &offline).await;
	chat.befriend(&a, &no_paddle).await;
	chat.set_status(&busy, PlayerStatus::Busy).await;
	chat.playing(&plays, &other).await;
	plays_pc.heard();

	let mut seen = Vec::new();
	for friend in [&quiet, &busy, &plays, &offline, &no_paddle] {
		let game = chat.challenged(&a, friend).await;
		chat.sweep_matches().await;
		chat.paddle_grace_is_over();
		chat.sweep_matches().await;
		let before = chat.match_of(&a, &game).await;
		assert_eq!(before, game);
		let ringing = a_pc.kinds();
		chat.age_match(&game, Duration::seconds(58)).await;
		assert_eq!(chat.match_of(&a, &game).await["status"], "waiting");
		chat.age_match(&game, Duration::seconds(3)).await;
		assert_eq!(chat.match_of(&a, &game).await["status"], "expired");
		chat.sweep_matches().await;
		let after = a_pc.heard();
		assert_eq!(after.len(), 1);
		let mut expired = after[0]["match"].clone();
		let took = time(&expired["ended_at"]) - time(&expired["created_at"]);
		assert_eq!(took, Duration::seconds(60));
		for varies in ["id", "opponent", "created_at", "ended_at"] {
			expired[varies].take();
		}
		seen.push(json!([ringing, expired]));
	}
	assert!(seen.iter().all(|shape| *shape == seen[0]), "{seen:?}");
	assert_eq!(quiet_pc.kinds(), ["PaddleChallenge", "PaddleMatchUpdated"]);
	assert_eq!(busy_pc.kinds(), ["PaddleMatchUpdated"]);
	assert_eq!(plays_pc.kinds(), ["PaddleMatchUpdated"]);
	assert!(old.heard().is_empty());
	assert_eq!(chat.record(&a).await, json!([1000, 0, 0]));
}

#[tokio::test]
async fn a_player_is_in_one_match_at_a_time() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, mut c_pc) = chat.friend_of(&a).await;
	let busy = refused(409, "match_busy");
	let to_b = chat.challenged(&a, &b).await;
	assert_eq!(refusal(chat.challenge(&a, &c).await), busy);
	assert!(c_pc.heard().is_empty());

	let to_a = chat.challenged(&c, &a).await;
	chat.done(&a, &to_a, "accept").await;
	assert_eq!(chat.match_of(&b, &to_b).await["status"], "expired");
	assert_eq!(
		refusal(chat.on_match(&b, &to_b, "accept", None).await),
		refused(409, "match_over")
	);
	assert_eq!(refusal(chat.challenge(&a, &b).await), busy);
	let late = chat.challenged(&b, &a).await;
	assert_eq!(
		refusal(chat.on_match(&a, &late, "accept", None).await),
		busy
	);

	for _ in 0..5 {
		let (a, _a) = chat.opponent().await;
		let ((b, _b), (c, _c)) = (chat.friend_of(&a).await, chat.friend_of(&a).await);
		let (first, second) = join!(chat.challenge(&a, &b), chat.challenge(&a, &c));
		let mut codes = [first.0.as_u16(), second.0.as_u16()];
		codes.sort_unstable();
		assert_eq!(codes, [201, 409]);

		let ((d, _d), (e, _e)) = (chat.friend_of(&a).await, chat.friend_of(&a).await);
		let (from_d, from_e) =
			(chat.challenged(&d, &a).await, chat.challenged(&e, &a).await);
		let (first, second) = join!(
			chat.on_match(&a, &from_d, "accept", None),
			chat.on_match(&a, &from_e, "accept", None)
		);
		let mut codes = [first.0.as_u16(), second.0.as_u16()];
		codes.sort_unstable();
		assert_eq!(codes, [200, 409]);
	}
}

#[tokio::test]
async fn reports_at_the_same_time_change_the_rating_once() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	for _ in 0..5 {
		let (a, _a) = chat.opponent().await;
		let (b, _b) = chat.friend_of(&a).await;
		let game = chat.playing(&a, &b).await;
		let (one, two, three, four) = join!(
			chat.reports(&a, &game, 3, 0),
			chat.reports(&b, &game, 0, 3),
			chat.reports(&a, &game, 3, 0),
			chat.reports(&b, &game, 0, 3)
		);
		for (status, body) in [one, two, three, four] {
			assert_eq!(status, StatusCode::OK, "{body}");
		}
		assert_eq!(chat.record(&a).await, json!([1016, 1, 0]));
		assert_eq!(chat.record(&b).await, json!([984, 0, 1]));

		let game = chat.playing(&a, &b).await;
		chat.reports(&a, &game, 0, 3).await;
		let (_, _, _) = join!(
			chat.reports(&b, &game, 3, 0),
			chat.on_match(&a, &game, "forfeit", None),
			chat.on_match(&a, &game, "forfeit", None)
		);
		assert_eq!(chat.record(&a).await, json!([999, 1, 1]));
		assert_eq!(chat.record(&b).await, json!([1001, 1, 1]));
	}
}

#[tokio::test]
async fn both_giving_up_at_the_same_time_has_one_loser() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	for _ in 0..10 {
		let (a, _a) = chat.opponent().await;
		let (b, _b) = chat.friend_of(&a).await;
		let game = chat.playing(&a, &b).await;
		let (first, second) = join!(
			chat.on_match(&a, &game, "forfeit", None),
			chat.on_match(&b, &game, "forfeit", None)
		);
		let mut codes = [first.0.as_u16(), second.0.as_u16()];
		codes.sort_unstable();
		assert_eq!(codes, [200, 409]);
		let mut records = [chat.record(&a).await, chat.record(&b).await];
		records.sort_unstable_by_key(|record| record[0].as_i64());
		assert_eq!(records, [json!([984, 0, 1]), json!([1016, 1, 0])]);
	}
}

#[tokio::test]
async fn only_matching_reports_change_the_rating() {
	let _alone = ALL_MATCHES.write().await;
	let Some(chat) = Chat::for_paddle().await else {
		return;
	};
	for second in [None, Some((3, 1)), Some((2, 3))] {
		let (a, mut a_pc) = chat.opponent().await;
		let (b, _b) = chat.friend_of(&a).await;
		let game = chat.playing(&a, &b).await;
		chat.reports(&a, &game, 3, 1).await;
		if let Some((own, other)) = second {
			let (status, game) = chat.reports(&b, &game, own, other).await;
			assert_eq!(
				(status, &game["status"]),
				(StatusCode::OK, &json!("playing"))
			);
			assert_eq!(game["score"], Value::Null);
		}
		assert_eq!(
			refusal(chat.reports(&a, &game, 1, 3).await),
			refused(409, "match_already_reported")
		);
		chat.age_match(&game, Duration::seconds(27)).await;
		chat.sweep_matches().await;
		assert_eq!(chat.match_of(&a, &game).await["status"], "playing");
		chat.age_match(&game, Duration::seconds(4)).await;
		a_pc.heard();
		chat.sweep_matches().await;
		let heard = a_pc.heard();
		assert_eq!(heard.len(), 1);
		assert_eq!(heard[0]["match"]["status"], "void");

		let game = chat.match_of(&a, &game).await;
		assert_eq!(
			[
				&game["status"],
				&game["score"],
				&game["winner"],
				&game["rating_change"]
			],
			[&json!("void"), &Value::Null, &Value::Null, &Value::Null]
		);
		if second.is_none() {
			assert_eq!(
				refusal(chat.reports(&b, &game, 1, 3).await),
				refused(409, "match_over")
			);
		}
		for player in [&a, &b] {
			assert_eq!(chat.record(player).await, json!([1000, 0, 0]));
		}
		chat.playing(&a, &b).await;
	}
}

#[tokio::test]
async fn a_late_report_counts_for_nothing_before_any_sweep() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let game = chat.playing(&a, &b).await;
	chat.reports(&a, &game, 3, 1).await;
	chat.age_match(&game, Duration::seconds(31)).await;
	assert_eq!(
		refusal(chat.reports(&b, &game, 1, 3).await),
		refused(409, "match_over")
	);
	assert_eq!(chat.match_of(&a, &game).await["status"], "void");
	assert_eq!(chat.record(&a).await, json!([1000, 0, 0]));
}

#[tokio::test]
async fn an_impossible_score_is_refused() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let game = chat.challenged(&a, &b).await;
	assert_eq!(
		refusal(chat.reports(&a, &game, 3, 0).await),
		refused(409, "match_not_playing")
	);
	chat.done(&b, &game, "accept").await;
	for (own, other) in [
		(3, 3),
		(2, 2),
		(0, 0),
		(4, 2),
		(2, 4),
		(3, -1),
		(-1, 3),
		(i32::MAX, 3),
	] {
		assert_eq!(
			refusal(chat.reports(&a, &game, own, other).await),
			refused(400, "match_bad_score"),
			"{own} {other}"
		);
	}
	chat.reports(&a, &game, 2, 3).await;
	let (_, over) = chat.reports(&b, &game, 3, 2).await;
	assert_eq!(over["status"], "finished");
}

#[tokio::test]
async fn giving_up_is_a_loss_at_once() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, mut b_pc) = chat.friend_of(&a).await;
	chat.rate_at(&a, 1400).await;

	let game = chat.challenged(&a, &b).await;
	assert_eq!(
		refusal(chat.on_match(&b, &game, "forfeit", None).await),
		refused(409, "match_not_playing")
	);
	let taken_back = chat.done(&a, &game, "forfeit").await;
	assert_eq!(taken_back["status"], "expired");
	assert_eq!(chat.record(&a).await, json!([1400, 0, 0]));

	let game = chat.playing(&a, &b).await;
	b_pc.heard();
	let over = chat.done(&a, &game, "forfeit").await;
	assert_eq!(
		[
			&over["status"],
			&over["score"],
			&over["winner"],
			&over["rating_change"]
		],
		[
			&json!("finished"),
			&Value::Null,
			&json!(b.uuid()),
			&json!(29)
		]
	);
	assert_eq!(
		b_pc.heard(),
		[json!({ "type": "PaddleMatchUpdated", "match": over })]
	);
	for player in [&a, &b] {
		assert_eq!(
			refusal(chat.on_match(player, &game, "forfeit", None).await),
			refused(409, "match_over")
		);
	}
	assert_eq!(chat.record(&a).await, json!([1371, 0, 1]));
	assert_eq!(chat.record(&b).await, json!([1029, 1, 0]));
}

#[tokio::test]
async fn a_challenge_can_be_declined() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&a).await;
	let game = chat.challenged(&a, &b).await;
	assert_eq!(
		refusal(chat.on_match(&a, &game, "decline", None).await),
		refused(403, "match_not_yours")
	);
	for action in ["decline", "accept", "forfeit"] {
		assert_eq!(
			refusal(chat.on_match(&c, &game, action, None).await),
			refused(404, "match_missing")
		);
	}
	assert_eq!(
		refusal(chat.open_match(&c, &game).await),
		refused(404, "match_missing")
	);
	a_pc.heard();
	let declined = chat.done(&b, &game, "decline").await;
	assert_eq!(declined["status"], "declined");
	assert_eq!(
		a_pc.heard(),
		[json!({ "type": "PaddleMatchUpdated", "match": declined })]
	);
	assert_eq!(
		refusal(chat.on_match(&b, &game, "accept", None).await),
		refused(409, "match_over")
	);

	let game = chat.playing(&a, &b).await;
	assert_eq!(chat.done(&b, &game, "decline").await["status"], "playing");
}

#[tokio::test]
async fn a_lost_connection_ends_the_match_without_a_rating() {
	let _alone = ALL_MATCHES.write().await;
	let Some(chat) = Chat::for_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (b, b_pc) = chat.friend_of(&a).await;
	let b_laptop = chat.open(&b).await;
	let game = chat.playing(&a, &b).await;

	unregister_connection(&chat.state, b_pc.id).await;
	chat.sweep_matches().await;
	chat.paddle_grace_is_over();
	chat.sweep_matches().await;
	assert_eq!(chat.match_of(&a, &game).await["status"], "playing");

	unregister_connection(&chat.state, b_laptop.id).await;
	chat.sweep_matches().await;
	assert_eq!(chat.match_of(&a, &game).await["status"], "playing");
	let b_pc = chat.open(&b).await;
	chat.sweep_matches().await;
	chat.paddle_grace_is_over();
	chat.sweep_matches().await;
	assert_eq!(chat.match_of(&a, &game).await["status"], "playing");

	unregister_connection(&chat.state, b_pc.id).await;
	chat.sweep_matches().await;
	chat.paddle_grace_is_over();
	a_pc.heard();
	chat.sweep_matches().await;
	assert_eq!(a_pc.heard()[0]["match"]["status"], "void");
	for player in [&a, &b] {
		assert_eq!(chat.record(player).await, json!([1000, 0, 0]));
	}

	let _b = chat.open(&b).await;
	let game = chat.playing(&a, &b).await;
	chat.age_match(&game, Duration::minutes(29)).await;
	chat.sweep_matches().await;
	assert_eq!(chat.match_of(&a, &game).await["status"], "playing");
	chat.age_match(&game, Duration::minutes(2)).await;
	chat.sweep_matches().await;
	assert_eq!(chat.match_of(&a, &game).await["status"], "void");
}

#[tokio::test]
async fn only_friends_nobody_blocked_can_watch() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (b, mut b_pc) = chat.friend_of(&a).await;
	let ((of_a, _x), (of_b, mut of_b_pc)) =
		(chat.friend_of(&a).await, chat.friend_of(&b).await);
	let (stranger, _s) = chat.opponent().await;
	let (blocks, _t) = chat.friend_of(&a).await;
	let (blocked, _u) = chat.friend_of(&a).await;
	chat.block(&blocks, &b).await;
	chat.block(&b, &blocked).await;

	let game = chat.challenged(&a, &b).await;
	assert_eq!(chat.profile(&of_a, &a).await["match"], Value::Null);
	assert_eq!(
		refusal(chat.on_match(&of_a, &game, "watch", None).await),
		refused(409, "match_not_playing")
	);
	chat.done(&b, &game, "accept").await;
	for player in [&a, &b, &of_a, &of_b] {
		assert_eq!(chat.profile(player, &a).await["match"], game["id"]);
	}

	let answer = chat.on_match(&stranger, &game, "watch", None).await;
	for player in [&stranger, &blocks, &blocked] {
		assert_eq!(chat.on_match(player, &game, "watch", None).await, answer);
		assert_eq!(chat.open_match(player, &game).await, answer);
		assert_eq!(chat.profile(player, &a).await["match"], Value::Null);
	}
	assert_eq!(refusal(answer), refused(404, "match_missing"));
	assert_eq!(
		refusal(chat.on_match(&a, &game, "watch", None).await),
		refused(403, "match_not_yours")
	);

	for device in [&mut a_pc, &mut b_pc] {
		device.heard();
	}
	assert_eq!(chat.done(&of_a, &game, "watch").await["viewers"], 1);
	assert_eq!(chat.done(&of_b, &game, "watch").await["viewers"], 2);
	assert_eq!(chat.done(&of_b, &game, "watch").await["viewers"], 2);
	for device in [&mut a_pc, &mut b_pc] {
		let counts = device.heard();
		let counts = counts.iter().map(|packet| &packet["match"]["viewers"]);
		assert_eq!(counts.collect::<Vec<_>>(), [1, 2]);
	}
	chat.on_match(&of_a, &game, "unwatch", None).await;
	assert_eq!(chat.match_of(&a, &game).await["viewers"], 1);
	of_b_pc.heard();
	chat.done(&a, &game, "forfeit").await;
	assert_eq!(of_b_pc.heard()[0]["match"]["status"], "finished");
	assert_eq!(
		refusal(chat.on_match(&of_a, &game, "watch", None).await),
		refused(409, "match_over")
	);
}

#[tokio::test]
async fn eight_people_can_watch() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let game = chat.playing(&a, &b).await;
	let mut viewers = Vec::new();
	for _ in 0..9 {
		viewers.push(chat.friend_of(&a).await);
	}
	let answers = join_all(
		viewers
			.iter()
			.map(|(viewer, _)| chat.on_match(viewer, &game, "watch", None)),
	)
	.await;
	let full = answers
		.iter()
		.position(|(status, _)| *status != StatusCode::OK)
		.expect("test step");
	assert_eq!(refusal(answers[full].clone()), refused(409, "match_full"));
	assert_eq!(chat.match_of(&a, &game).await["viewers"], 8);
	let (watching, _) = &viewers[(full + 1) % 9];
	chat.done(watching, &game, "watch").await;
	chat.on_match(watching, &game, "unwatch", None).await;
	assert_eq!(
		chat.done(&viewers[full].0, &game, "watch").await["viewers"],
		8
	);
}

#[tokio::test]
async fn either_player_can_turn_viewers_off() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, mut c_pc) = chat.friend_of(&a).await;
	let game = chat.playing(&a, &b).await;
	for (off, other) in [(&a, &b), (&b, &a)] {
		chat.done(&c, &game, "watch").await;
		c_pc.heard();
		let (status, closed) = chat.allow_viewers(off, &game, false).await;
		assert_eq!(status, StatusCode::OK);
		assert_eq!(
			(&closed["viewers_allowed"], &closed["viewers"]),
			(&json!(false), &json!(0))
		);
		assert_eq!(
			c_pc.heard(),
			[json!({ "type": "PaddleMatchUpdated", "match": closed })]
		);
		let (_, still) = chat.allow_viewers(other, &game, true).await;
		assert_eq!(still["viewers_allowed"], false);
		assert_eq!(
			refusal(chat.on_match(&c, &game, "watch", None).await),
			refused(403, "match_viewers_off")
		);
		assert_eq!(
			refusal(chat.open_match(&c, &game).await),
			refused(404, "match_missing")
		);
		assert_eq!(chat.profile(&c, &a).await["match"], Value::Null);
		let (_, open) = chat.allow_viewers(off, &game, true).await;
		assert_eq!(open["viewers_allowed"], true);
	}
}

#[tokio::test]
async fn a_viewer_changes_nothing() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&a).await;
	let dm = chat.group(GroupKind::Dm, &[&a, &c]).await;
	let game = chat.playing(&a, &b).await;
	let watched = chat.done(&c, &game, "watch").await;
	let not_yours = refused(403, "match_not_yours");
	for action in ["accept", "decline", "forfeit"] {
		assert_eq!(
			refusal(chat.on_match(&c, &game, action, None).await),
			not_yours,
			"{action}"
		);
	}
	assert_eq!(refusal(chat.reports(&c, &game, 3, 0).await), not_yours);
	assert_eq!(
		refusal(chat.allow_viewers(&c, &game, false).await),
		not_yours
	);
	assert_eq!(refusal(chat.share_in(&c, &game, dm).await), not_yours);
	assert_eq!(chat.match_of(&a, &game).await, watched);
}

#[tokio::test]
async fn losing_the_friendship_ends_watching_and_playing() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&a).await;
	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let mut game = chat.playing(&a, &b).await;
	let ways = |player: &Player| {
		[
			(
				a.token.clone(),
				Method::DELETE,
				format!("/social/friends/{}", player.uuid()),
			),
			(
				a.token.clone(),
				Method::POST,
				format!("/social/blocked/{}", player.uuid()),
			),
			(
				admin.token.clone(),
				Method::DELETE,
				format!("/v1/admin/players/{}/friends/{}", a.uuid(), player.uuid()),
			),
		]
	};
	let unblock = async |player: &Player| {
		let path = format!("/social/blocked/{}", player.uuid());
		chat.call(&a.token, Method::DELETE, &path, None).await;
		chat.unfriend(&a, player).await;
		chat.befriend(&a, player).await;
	};
	for (token, method, path) in ways(&c) {
		chat.done(&c, &game, "watch").await;
		let (status, body) = chat.call(&token, method, &path, None).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{path} {body}");
		let game = chat.match_of(&a, &game).await;
		assert_eq!(
			(&game["viewers"], &game["status"]),
			(&json!(0), &json!("playing")),
			"{path}"
		);
		unblock(&c).await;
	}

	chat.befriend(&b, &c).await;
	chat.done(&c, &game, "watch").await;
	let path = format!("/social/friends/{}", c.uuid());
	chat.call(&a.token, Method::DELETE, &path, None).await;
	assert_eq!(chat.match_of(&a, &game).await["viewers"], 1);

	for (token, method, path) in ways(&b) {
		chat.call(&token, method, &path, None).await;
		assert_eq!(chat.match_of(&a, &game).await["status"], "void", "{path}");
		assert_eq!(chat.record(&a).await, json!([1000, 0, 0]));
		unblock(&b).await;
		game = chat.playing(&a, &b).await;
	}
}

#[tokio::test]
async fn only_players_and_viewers_get_into_the_room() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&a).await;
	let (friend, _f) = chat.friend_of(&a).await;
	let (stranger, _s) = chat.opponent().await;
	let mut puids = Vec::new();
	for player in [&a, &b, &c, &friend, &stranger] {
		puids.push(chat.link_eos(player).await);
	}
	let no_room = refused(404, "room_not_found");
	let missing = refused(404, "match_missing");

	let game = chat.challenged(&a, &b).await;
	assert_eq!(refusal(chat.enter(&a, "eos_rtc", &game).await), no_room);
	assert_eq!(
		refusal(chat.match_peers(&a, &game).await),
		refused(409, "match_not_playing")
	);
	chat.done(&b, &game, "accept").await;
	chat.done(&c, &game, "watch").await;
	for player in [&friend, &stranger] {
		assert_eq!(refusal(chat.enter(player, "eos_rtc", &game).await), no_room);
		assert_eq!(refusal(chat.match_peers(player, &game).await), missing);
	}
	for (player, puid) in [&a, &b, &c].into_iter().zip(&puids) {
		assert_eq!(
			refusal(chat.enter(player, "eos_p2p", &game).await),
			refused(409, "wrong_provider")
		);
		let (status, token) = chat.enter(player, "eos_rtc", &game).await;
		assert_eq!(status, StatusCode::OK, "{token}");
		assert_eq!(token["room_name"], room(&game));
		assert_eq!(token["participant_token"], "test");
		let (_, peers) = chat.match_peers(player, &game).await;
		let role = |index| if index == 2 { "viewer" } else { "player" };
		let expected = [&a, &b, &c].into_iter().zip(&puids).enumerate().map(
			|(index, (player, puid))| {
				json!({ "player": player.uuid(), "eos_product_user_id": puid, "role": role(index) })
			},
		);
		assert_eq!(peers, expected.collect::<Value>());
		let participants = asked(&room(&game), 1).await;
		let asked_for = participants.last().expect("test step");
		assert_eq!(asked_for[0], "POST");
		assert_eq!(asked_for[2]["participants"][0]["puid"], *puid);
		assert_eq!(asked_for[2]["participants"][0]["hardMuted"], true);
	}

	chat.allow_viewers(&b, &game, false).await;
	let removed = asked(&room(&game), 4).await;
	assert_eq!(removed[3], json!(["DELETE", puids[2], null]));
	assert_eq!(refusal(chat.enter(&c, "eos_rtc", &game).await), no_room);
	assert_eq!(refusal(chat.match_peers(&c, &game).await), missing);

	chat.done(&a, &game, "forfeit").await;
	let closed = asked(&room(&game), 6).await;
	for puid in &puids[..2] {
		assert!(closed[4..].contains(&json!(["DELETE", puid, null])));
	}
	assert_eq!(refusal(chat.enter(&a, "eos_rtc", &game).await), no_room);
	assert_eq!(
		refusal(chat.match_peers(&a, &game).await),
		refused(409, "match_over")
	);
}

#[tokio::test]
async fn a_match_runs_next_to_a_call() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	chat.set(json!({ "paddle_enabled": true, "calls_enabled": true }));
	let (a, b) = (chat.player().await, chat.player().await);
	let both = &[ClientFeature::Paddle, ClientFeature::Calls];
	let _a = chat.connect_with(&a, TokenAccess::Player, both).await;
	let _b = chat.connect_with(&b, TokenAccess::Player, both).await;
	chat.link_eos(&a).await;
	let dm = chat.dm(&a, &b).await;
	let body = json!({ "group_id": dm });
	let (_, call) = chat
		.call(&a.token, Method::POST, "/v1/calls", Some(body))
		.await;
	let call = call["id"].as_str().expect("test step");
	let accept = format!("/v1/calls/{call}/accept");
	chat.call(&b.token, Method::POST, &accept, None).await;

	let game = chat.playing(&a, &b).await;
	assert_eq!(chat.enter(&a, "eos_rtc", &game).await.0, StatusCode::OK);
	let body = json!({ "room": format!("call:{call}") });
	let path = "/v1/voice/eos_rtc/credentials";
	let (status, token) = chat.call(&a.token, Method::POST, path, Some(body)).await;
	assert_eq!(status, StatusCode::OK);
	assert_ne!(token["room_name"], room(&game));
	chat.done(&a, &game, "forfeit").await;
	let path = format!("/v1/calls/{call}");
	let (_, call) = chat.call(&a.token, Method::GET, &path, None).await;
	assert_eq!(call["ended_at"], Value::Null);
}

#[tokio::test]
async fn a_shared_match_is_a_message() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (friend, _f) = chat.friend_of(&a).await;
	let (mut other, _o) = chat.opponent().await;
	let group = chat.named_group(&[&a, &friend, &other]).await;
	let game = chat.challenged(&a, &b).await;
	assert_eq!(
		refusal(chat.share_in(&a, &game, group).await),
		refused(409, "match_not_playing")
	);
	chat.done(&b, &game, "accept").await;

	let (status, message) = chat.share_in(&a, &game, group).await;
	assert_eq!(status, StatusCode::CREATED, "{message}");
	let mut card = json!({
		"id": game["id"], "challenger": a.uuid(), "opponent": b.uuid(),
		"status": "playing", "score": null,
	});
	assert_eq!(message["match"], card);
	assert_eq!(message["content_generated"], true);
	assert_eq!(
		message["content"],
		"Shared a Paddle match."
	);
	let received = other.heard("GroupMessageReceived");
	assert_eq!((received.len(), &received[0]["match"]), (1, &card));
	assert_eq!(
		chat.share_in(&b, &game, group).await.0,
		StatusCode::FORBIDDEN
	);

	assert_eq!(
		chat.on_match(&friend, &game, "watch", None).await.0,
		StatusCode::OK
	);
	assert_eq!(
		refusal(chat.on_match(&other, &game, "watch", None).await),
		refused(404, "match_missing")
	);

	chat.say(&a, group, "hi").await;
	chat.reports(&a, &game, 1, 3).await;
	chat.reports(&b, &game, 3, 1).await;
	card["status"] = json!("finished");
	card["score"] = json!({ "challenger": 1, "opponent": 3 });
	let history = chat.history(&other, group).await;
	assert_eq!(history["messages"][0]["match"], Value::Null);
	assert_eq!(history["messages"][1]["match"], card);
	assert_eq!(
		chat.share_in(&b, &game, group).await.0,
		StatusCode::FORBIDDEN
	);

	chat.delete(message["id"].as_i64().expect("test step"))
		.await;
	let history = chat.history(&other, group).await;
	assert_eq!(history["messages"][1]["match"], Value::Null);
}

#[tokio::test]
async fn challenges_are_limited() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&a).await;
	let mut games = Vec::new();
	for _ in 0..3 {
		let game = chat.challenged(&a, &b).await;
		chat.done(&a, &game, "forfeit").await;
		games.push(game);
	}
	let unanswered = refused(429, "match_unanswered");
	assert_eq!(refusal(chat.challenge(&a, &b).await), unanswered);
	let game = chat.challenged(&a, &c).await;
	chat.done(&a, &game, "forfeit").await;
	let game = chat.challenged(&b, &a).await;
	chat.done(&b, &game, "forfeit").await;
	for game in &games {
		chat.age_match(game, Duration::minutes(5)).await;
	}
	chat.challenged(&a, &b).await;
	assert_eq!(
		refusal(chat.challenge(&a, &c).await),
		refused(429, "match_rate")
	);
}

#[tokio::test]
async fn matches_are_off_until_switched_on() {
	let _alone = ALL_MATCHES.write().await;
	let off = refused(403, "paddle_off");
	for (eos, setting) in [
		(&EOS[..], json!({})),
		(&[], json!({ "paddle_enabled": true })),
	] {
		let Some(chat) = Chat::over_eos(eos).await else {
			return;
		};
		chat.set(setting);
		let (a, _a) = chat.opponent().await;
		let (b, _b) = chat.friend_of(&a).await;
		let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
		assert_eq!(refusal(chat.challenge(&a, &b).await), off);
		assert_eq!(chat.profile(&a, &b).await["paddle_enabled"], false);
		assert_eq!(chat.history(&a, dm).await["paddle_enabled"], false);
	}

	let Some(chat) = Chat::for_paddle().await else {
		return;
	};
	let (a, mut a_pc) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
	assert_eq!(chat.history(&a, dm).await["paddle_enabled"], true);
	let game = chat.playing(&a, &b).await;
	a_pc.heard();
	chat.set(json!({ "paddle_enabled": false }));
	for action in ["accept", "watch"] {
		assert_eq!(refusal(chat.on_match(&b, &game, action, None).await), off);
	}
	assert_eq!(refusal(chat.share_in(&a, &game, dm).await), off);
	assert_eq!(refusal(chat.match_peers(&a, &game).await), off);
	assert_eq!(
		refusal(chat.enter(&a, "eos_rtc", &game).await),
		refused(404, "room_not_found")
	);
	assert_eq!(chat.profile(&a, &a).await["match"], Value::Null);
	chat.sweep_matches().await;
	assert_eq!(a_pc.heard()[0]["match"]["status"], "void");
}

#[tokio::test]
async fn accounts_that_may_not_chat_and_staff_play_no_matches() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let b = chat.player().await;
	chat.befriend(&a, &b).await;
	let paddle = &[ClientFeature::Paddle];
	let mut staff_pc = chat
		.connect_with(&b, TokenAccess::SpecialChat, paddle)
		.await;
	let game = chat.challenged(&a, &b).await;
	assert!(staff_pc.heard().is_empty());
	let not_allowed = refused(403, "paddle_not_allowed");
	assert_eq!(
		refusal(chat.on_match(&b, &game, "accept", None).await),
		not_allowed
	);
	assert_eq!(refusal(chat.challenge(&b, &a).await), not_allowed);
	let playing = {
		let (c, _c) = chat.friend_of(&b).await;
		let (d, _d) = chat.friend_of(&c).await;
		let game = chat.playing(&c, &d).await;
		assert_eq!(
			refusal(chat.on_match(&b, &game, "watch", None).await),
			not_allowed
		);
		game
	};

	let staff = chat.player().await;
	for mode in [ImpersonationMode::Full, ImpersonationMode::ReadOnly] {
		let token = chat.impersonate(&a, &staff, mode).await;
		let body = json!({ "player": b.uuid() });
		let mut writes = vec![("/v1/paddle/matches".to_owned(), Some(body))];
		for action in ["accept", "decline", "forfeit", "watch", "unwatch"] {
			writes.push((path(&game, &format!("/{action}")), None));
		}
		for (path, body) in writes {
			let (status, _) = chat.call(&token, Method::POST, &path, body).await;
			assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
		}
		let peers = path(&playing, "/peers");
		let (status, _) = chat.call(&token, Method::GET, &peers, None).await;
		assert_eq!(status, StatusCode::FORBIDDEN);
	}
	let token = mint_special_chat_token(
		&chat.state,
		a.row.minecraft_uuid,
		HOUR,
		Actor::Player(b.row.id),
	)
	.expect("test step");
	let (status, _) = chat.call(&token, Method::GET, &path(&game, ""), None).await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(chat.match_of(&a, &game).await["status"], "waiting");
}

#[tokio::test]
async fn finished_matches_are_kept_for_ninety_days() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, _b) = chat.friend_of(&a).await;
	let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
	let old = chat.playing(&a, &b).await;
	chat.share_in(&a, &old, dm).await;
	chat.done(&a, &old, "forfeit").await;
	let kept = chat.playing(&a, &b).await;
	chat.done(&a, &kept, "forfeit").await;
	chat.age_match(&old, Duration::days(91)).await;
	chat.age_match(&kept, Duration::days(89)).await;

	prune(&chat.state).await.expect("test step");
	assert_eq!(
		refusal(chat.open_match(&a, &old).await),
		refused(404, "match_missing")
	);
	assert_eq!(chat.match_of(&a, &kept).await["status"], "finished");
	assert_eq!(chat.record(&b).await, json!([1031, 2, 0]));
	let history = chat.history(&b, dm).await;
	assert_eq!(history["messages"].as_array().map(Vec::len), Some(1));
	assert_eq!(history["messages"][0]["match"], Value::Null);
}

#[tokio::test]
async fn erasing_a_player_removes_their_matches() {
	let Some((chat, _guard)) = Chat::with_paddle().await else {
		return;
	};
	let (a, _a) = chat.opponent().await;
	let (b, mut b_pc) = chat.friend_of(&a).await;
	let (c, _c) = chat.friend_of(&b).await;
	let (d, _d) = chat.friend_of(&c).await;
	let old = chat.playing(&a, &b).await;
	chat.done(&a, &old, "forfeit").await;
	let game = chat.playing(&a, &b).await;
	let watched = chat.playing(&c, &d).await;
	chat.befriend(&a, &c).await;
	chat.done(&a, &watched, "watch").await;
	b_pc.heard();

	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let erase = format!("/v1/admin/players/{}/erase", a.uuid());
	let confirm = json!({ "confirm": a.uuid() });
	let (status, body) = chat
		.call(&admin.token, Method::POST, &erase, Some(confirm))
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let told = b_pc.heard();
	assert!(
		told.iter()
			.any(|packet| packet["match"]["status"] == "void")
	);
	for game in [&old, &game] {
		assert_eq!(
			refusal(chat.open_match(&b, game).await),
			refused(404, "match_missing")
		);
	}
	let rating = PaddleRatings::find_by_id(a.row.id)
		.one(&chat.state.database)
		.await
		.expect("test step");
	assert!(rating.is_none());
	assert_eq!(chat.record(&b).await, json!([1016, 1, 0]));
	assert_eq!(chat.match_of(&c, &watched).await["viewers"], 0);
}
