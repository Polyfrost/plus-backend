use std::{
	collections::HashSet,
	env,
	time::{Duration as StdDuration, Instant},
};

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use entities::{
	call_members, calls, groups,
	prelude::*,
	relationships,
	sea_orm_active_enums::{CallMemberState, PlayerStatus},
	user,
};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde_json::{Value, json};
use tokio::sync::{RwLock, RwLockReadGuard};
use uuid::Uuid;

use super::{
	Actor, Chat, GroupKind, HOUR, ImpersonationMode, PacketReceiver, Player, TokenAccess,
	games::refusal, mint_special_chat_token, mint_token, packet_channel,
};
use crate::api::{
	permissions::perm,
	state::{ClientFeature, ConnectionId, RealtimeConnection},
	v0::{
		account::ClientKind,
		groups::calls::{expect_back, prune, sweep},
		websocket::{outbound::Subscriptions, unregister_connection},
	},
};

/// Held for writing by tests that reach every call in the shared database.
static ALL_CALLS: RwLock<()> = RwLock::const_new(());

pub(super) struct Device {
	pub(super) id: ConnectionId,
	packets: PacketReceiver,
}

impl Device {
	pub(super) fn heard(&mut self) -> Vec<Value> {
		let mut heard = Vec::new();
		while let Ok(packet) = self.packets.try_recv() {
			heard.push(serde_json::to_value(packet).expect("test step"));
		}
		heard
	}

	pub(super) fn kinds(&mut self) -> Vec<String> {
		self.heard()
			.iter()
			.map(|packet| packet["type"].as_str().expect("test step").to_owned())
			.collect()
	}
}

fn state_in(call: &Value, player: &Player) -> Value {
	call["members"]
		.as_array()
		.and_then(|members| {
			members
				.iter()
				.find(|member| member["player"] == player.uuid())
		})
		.map_or(Value::Null, |member| member["state"].clone())
}

fn states<const N: usize>(call: &Value, players: [&Player; N]) -> Value {
	players
		.into_iter()
		.map(|player| state_in(call, player))
		.collect()
}

pub(super) fn time(value: &Value) -> DateTime<Utc> {
	value
		.as_str()
		.and_then(|time| time.parse().ok())
		.expect("test step")
}

impl Chat {
	async fn for_calls() -> Option<Self> {
		let settings = env::temp_dir().join(format!("{}.json", Uuid::new_v4()));
		let chat = Self::start(&[
			"--s3-bucket-endpoint=http://localhost:1",
			&format!("--settings-path={}", settings.display()),
		])
		.await?;
		chat.set(json!({ "calls_enabled": true }));
		Some(chat)
	}

	async fn with_calls() -> Option<(Self, RwLockReadGuard<'static, ()>)> {
		let guard = ALL_CALLS.read().await;
		Some((Self::for_calls().await?, guard))
	}

	pub(super) async fn connect_with(
		&self,
		player: &Player,
		access: TokenAccess,
		features: &[ClientFeature],
	) -> Device {
		let (tx, packets) = packet_channel();
		let id = Uuid::new_v4();
		let owner = player.row.minecraft_uuid;
		self.state.realtime.connections.write().await.insert(
			id,
			RealtimeConnection {
				owner,
				tx,
				subscriptions: Subscriptions::default(),
				kind: ClientKind::Other,
				access,
				features: features.iter().copied().collect::<HashSet<_>>(),
			},
		);
		self.state
			.realtime
			.connections_by_owner
			.write()
			.await
			.entry(owner)
			.or_default()
			.insert(id);
		Device { id, packets }
	}

	async fn connect(&self, player: &Player) -> Device {
		self.connect_with(player, TokenAccess::Player, &[ClientFeature::Calls])
			.await
	}

	async fn caller(&self) -> (Player, Device) {
		let player = self.player().await;
		let device = self.connect(&player).await;
		(player, device)
	}

	/// A group chat with a name. One without a name or owner is a Special Chat.
	pub(super) async fn named_group(&self, members: &[&Player]) -> i32 {
		let id = self.group(GroupKind::Group, members).await;
		Groups::update_many()
			.col_expr(groups::Column::Name, Expr::value("Friends"))
			.filter(groups::Column::Id.eq(id))
			.exec(&self.state.database)
			.await
			.expect("test step");
		id
	}

	async fn remove_from(&self, group: i32, by: &Player, player: &Player) {
		let path = format!("/groups/{group}/members/{}", player.uuid());
		let (status, body) = self.call(&by.token, Method::DELETE, &path, None).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
	}

	pub(super) async fn set_status(&self, player: &Player, status: PlayerStatus) {
		self.state
			.realtime
			.player_runtime
			.write()
			.await
			.entry(player.row.minecraft_uuid)
			.or_default()
			.status_override = Some(status);
	}

	async fn ring(&self, from: &Player, group: i32) -> (StatusCode, Value) {
		let body = json!({ "group_id": group });
		self.call(&from.token, Method::POST, "/v1/calls", Some(body))
			.await
	}

	async fn rung(&self, from: &Player, group: i32) -> Value {
		let (status, call) = self.ring(from, group).await;
		assert_eq!(status, StatusCode::CREATED, "{call}");
		call
	}

	async fn on_call(
		&self,
		player: &Player,
		call: &Value,
		action: &str,
	) -> (StatusCode, Value) {
		let path = format!(
			"/v1/calls/{}/{action}",
			call["id"].as_str().expect("test step")
		);
		self.call(&player.token, Method::POST, &path, None).await
	}

	async fn pick_up(&self, player: &Player, call: &Value) -> Value {
		let (status, call) = self.on_call(player, call, "accept").await;
		assert_eq!(status, StatusCode::OK, "{call}");
		call
	}

	async fn look(&self, player: &Player, call: &Value) -> (StatusCode, Value) {
		let path = format!("/v1/calls/{}", call["id"].as_str().expect("test step"));
		self.call(&player.token, Method::GET, &path, None).await
	}

	async fn seen_by(&self, player: &Player, call: &Value) -> Value {
		let (status, call) = self.look(player, call).await;
		assert_eq!(status, StatusCode::OK, "{call}");
		call
	}

	async fn recent_calls(&self, player: &Player) -> Value {
		let (status, body) = self
			.call(&player.token, Method::GET, "/v1/calls/recent", None)
			.await;
		assert_eq!(status, StatusCode::OK, "{body}");
		body
	}

	async fn peers_of(&self, player: &Player, call: &Value) -> (StatusCode, Value) {
		let path = format!(
			"/v1/calls/{}/peers",
			call["id"].as_str().expect("test step")
		);
		self.call(&player.token, Method::GET, &path, None).await
	}

	async fn voice(
		&self,
		player: &Player,
		provider: &str,
		call: &Value,
	) -> (StatusCode, Value) {
		let room = format!("call:{}", call["id"].as_str().expect("test step"));
		let path = format!("/v1/voice/{provider}/credentials");
		self.call(
			&player.token,
			Method::POST,
			&path,
			Some(json!({ "room": room })),
		)
		.await
	}

	/// Moves the call's own times back.
	async fn age_call(&self, call: &Value, by: Duration) {
		let id: Uuid = call["id"]
			.as_str()
			.and_then(|id| id.parse().ok())
			.expect("test step");
		let call = Calls::find_by_id(id)
			.one(&self.state.database)
			.await
			.expect("test step")
			.expect("test step");
		Calls::update(calls::ActiveModel {
			id: Set(id),
			created_at: Set(call.created_at - by),
			started_at: Set(call.started_at.map(|at| at - by)),
			ended_at: Set(call.ended_at.map(|at| at - by)),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step");
	}

	pub(super) async fn link_eos(&self, player: &Player) -> String {
		let puid = Uuid::new_v4().simple().to_string();
		User::update_many()
			.col_expr(user::Column::EosProductUserId, Expr::value(puid.clone()))
			.col_expr(
				user::Column::EosProductUserIdVerifiedAt,
				Expr::value(Utc::now()),
			)
			.filter(user::Column::Id.eq(player.row.id))
			.exec(&self.state.database)
			.await
			.expect("test step");
		puid
	}

	/// As if every player who is gone had left 31 seconds ago.
	fn grace_is_over(&self) {
		let then = Instant::now()
			.checked_sub(StdDuration::from_secs(31))
			.expect("test step");
		for since in self.state.calls.gone().values_mut() {
			*since = then;
		}
	}

	async fn sweep_calls(&self) {
		sweep(&self.state).await.expect("test step");
	}
}

#[tokio::test]
async fn a_dm_call_rings_is_answered_and_ends() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, mut a_pc), (b, mut b_pc)) = (chat.caller().await, chat.caller().await);
	let (mut a_laptop, mut b_laptop) = (chat.connect(&a).await, chat.connect(&b).await);
	let mut old = chat.connect_with(&b, TokenAccess::Player, &[]).await;
	let dm = chat.dm(&a, &b).await;

	let call = chat.rung(&a, dm).await;
	let created = &call["created_at"];
	let ringing = json!({
		"id": call["id"], "group_id": dm, "starter": a.uuid(),
		"members": [
			{ "player": b.uuid(), "state": "ringing", "joined_at": null, "left_at": null },
			{ "player": a.uuid(), "state": "joined", "joined_at": created, "left_at": null },
		],
		"video_allowed": true, "voice_provider": "eos_p2p",
		"created_at": created, "started_at": null, "ended_at": null,
	});
	assert_eq!(call, ringing);
	for device in [&mut b_pc, &mut b_laptop] {
		assert_eq!(
			device.heard(),
			[json!({ "type": "CallRinging", "call": ringing })]
		);
	}
	assert_eq!(
		a_laptop.heard(),
		[json!({ "type": "CallUpdated", "call": ringing })]
	);
	a_pc.heard();

	let answered = chat.pick_up(&b, &call).await;
	assert_eq!(states(&answered, [&a, &b]), json!(["joined", "joined"]));
	assert!(answered["started_at"].is_string());
	for device in [&mut a_pc, &mut a_laptop, &mut b_pc, &mut b_laptop] {
		let heard = device.heard();
		assert_eq!(heard.len(), 1);
		assert_eq!(heard[0]["type"], "CallUpdated");
		assert_eq!(
			states(&heard[0]["call"], [&a, &b]),
			json!(["joined", "joined"])
		);
	}
	assert!(old.heard().is_empty());

	assert_eq!(chat.pick_up(&b, &call).await, chat.seen_by(&b, &call).await);
	assert_eq!(chat.on_call(&b, &call, "decline").await.0, StatusCode::OK);
	assert!(a_pc.heard().is_empty());

	chat.age_call(&call, Duration::seconds(90)).await;
	let (status, ended) = chat.on_call(&a, &call, "leave").await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(states(&ended, [&a, &b]), json!(["left", "left"]));
	assert_eq!(ended["members"][0]["left_at"], ended["ended_at"]);
	assert_eq!(b_laptop.heard()[0]["call"]["ended_at"], ended["ended_at"]);

	let recent = chat.recent_calls(&a).await;
	assert_eq!(recent["calls_enabled"], true);
	assert_eq!(recent["calls"][0]["id"], call["id"]);
	assert_eq!(recent["calls"][0]["missed"], false);
	let duration = recent["calls"][0]["duration_secs"]
		.as_i64()
		.expect("test step");
	assert!((90..100).contains(&duration), "{duration}");
	assert_eq!(
		refusal(chat.on_call(&b, &call, "accept").await),
		json!([409, "call_over"])
	);
}

#[tokio::test]
async fn declining_ends_a_dm_call() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, mut a_pc), (b, mut b_pc)) = (chat.caller().await, chat.caller().await);
	let mut b_laptop = chat.connect(&b).await;
	let dm = chat.dm(&a, &b).await;
	let call = chat.rung(&a, dm).await;
	for device in [&mut a_pc, &mut b_pc, &mut b_laptop] {
		device.heard();
	}

	let (status, declined) = chat.on_call(&b, &call, "decline").await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(states(&declined, [&a, &b]), json!(["left", "declined"]));
	assert!(declined["ended_at"].is_string());
	assert_eq!(declined["started_at"], Value::Null);
	assert_eq!(a_pc.kinds(), ["CallUpdated"]);
	assert_eq!(b_laptop.kinds(), ["CallUpdated"]);
	assert_eq!(chat.recent_calls(&b).await["calls"][0]["missed"], false);

	let call = chat.rung(&a, dm).await;
	let (_, hung_up) = chat.on_call(&a, &call, "leave").await;
	assert_eq!(states(&hung_up, [&a, &b]), json!(["left", "missed"]));
	assert_eq!(chat.recent_calls(&b).await["calls"][0]["missed"], true);
}

#[tokio::test]
async fn only_friends_can_be_called() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, mut b_pc)) = (chat.caller().await, chat.caller().await);
	let ((c, mut c_pc), (d, mut d_pc)) = (chat.caller().await, chat.caller().await);
	let (stranger, _s) = chat.caller().await;

	let strangers = chat.group(GroupKind::Dm, &[&a, &b]).await;
	let with_stranger = chat.ring(&a, strangers).await;
	let blocked = chat.dm(&a, &c).await;
	chat.block(&c, &a).await;
	let with_blocked = chat.ring(&a, blocked).await;
	assert_eq!(with_stranger, with_blocked);
	assert_eq!(refusal(with_blocked), json!([409, "unavailable"]));
	assert_eq!(
		refusal(chat.ring(&c, blocked).await),
		json!([409, "unavailable"])
	);

	for kind in [GroupKind::Party, GroupKind::Support, GroupKind::Group] {
		let group = chat.group(kind, &[&a, &d]).await;
		assert_eq!(
			refusal(chat.ring(&d, group).await),
			json!([409, "call_wrong_chat"])
		);
	}
	assert_eq!(
		chat.ring(&stranger, strangers).await.0,
		StatusCode::FORBIDDEN
	);
	assert_eq!(chat.ring(&d, i32::MAX).await.0, StatusCode::NOT_FOUND);

	let group = chat.named_group(&[&a, &b, &c, &d]).await;
	assert_eq!(
		refusal(chat.ring(&a, group).await),
		json!([409, "call_nobody"])
	);
	chat.befriend(&a, &d).await;
	let call = chat.rung(&a, group).await;
	assert_eq!(call["video_allowed"], false);
	assert_eq!(
		states(&call, [&a, &b, &c, &d]),
		json!(["joined", null, null, "ringing"])
	);
	assert_eq!(d_pc.kinds(), ["CallRinging"]);
	assert!(b_pc.heard().is_empty() && c_pc.heard().is_empty());
	assert_eq!(
		refusal(chat.look(&b, &call).await),
		json!([404, "call_missing"])
	);
	assert_eq!(
		refusal(chat.on_call(&b, &call, "accept").await),
		json!([404, "call_missing"])
	);
	assert_eq!(
		refusal(chat.ring(&c, group).await),
		json!([409, "unavailable"])
	);
}

#[tokio::test]
async fn the_caller_cannot_tell_busy_from_offline_from_not_answering() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let (a, mut a_pc) = chat.caller().await;
	let ((quiet, mut quiet_pc), (busy, mut busy_pc)) =
		(chat.caller().await, chat.caller().await);
	let (offline, no_calls) = (chat.player().await, chat.player().await);
	let mut old = chat.connect_with(&no_calls, TokenAccess::Player, &[]).await;
	chat.set_status(&busy, PlayerStatus::Busy).await;

	let mut seen = Vec::new();
	for friend in [&quiet, &busy, &offline, &no_calls] {
		let dm = chat.dm(&a, friend).await;
		let call = chat.rung(&a, dm).await;
		let ringing = chat.seen_by(&a, &call).await;
		chat.sweep_calls().await;
		let before = a_pc.heard();
		chat.age_call(&call, Duration::seconds(31)).await;
		chat.sweep_calls().await;
		let packets = [before, a_pc.heard()];
		let after = chat.seen_by(&a, &call).await;

		assert_eq!(states(&ringing, [&a, friend]), json!(["joined", "ringing"]));
		assert_eq!(states(&after, [&a, friend]), json!(["left", "missed"]));
		let ring = time(&after["ended_at"]) - time(&after["created_at"]);
		assert_eq!(ring, Duration::seconds(30));
		assert_eq!(chat.recent_calls(friend).await["calls"][0]["missed"], true);
		let shape = packets.map(|heard| {
			heard
				.iter()
				.map(|packet| {
					let call = &packet["call"];
					json!([
						packet["type"],
						states(call, [&a, friend]),
						call["ended_at"].is_null()
					])
				})
				.collect::<Vec<_>>()
		});
		seen.push(json!(shape));
	}
	assert!(seen.iter().all(|shape| *shape == seen[0]), "{seen:?}");
	assert_eq!(quiet_pc.kinds(), ["CallRinging", "CallUpdated"]);
	assert_eq!(busy_pc.kinds(), ["CallUpdated"]);
	assert!(old.heard().is_empty());
}

#[tokio::test]
async fn two_people_calling_each_other_end_up_in_one_call() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	for _ in 0..5 {
		let ((a, _a), (b, _b)) = (chat.caller().await, chat.caller().await);
		let dm = chat.dm(&a, &b).await;
		let (first, second) = tokio::join!(chat.ring(&a, dm), chat.ring(&b, dm));
		let mut codes = [first.0.as_u16(), second.0.as_u16()];
		codes.sort_unstable();
		assert_eq!(codes, [200, 201]);
		assert_eq!(first.1["id"], second.1["id"]);
		let call = chat.seen_by(&a, &first.1).await;
		assert_eq!(states(&call, [&a, &b]), json!(["joined", "joined"]));
	}
}

#[tokio::test]
async fn accepting_and_declining_at_once_has_one_outcome() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	for _ in 0..5 {
		let ((a, _a), (b, _b)) = (chat.caller().await, chat.caller().await);
		let dm = chat.dm(&a, &b).await;
		let call = chat.rung(&a, dm).await;
		let (accepted, declined) = tokio::join!(
			chat.on_call(&b, &call, "accept"),
			chat.on_call(&b, &call, "decline")
		);
		assert_eq!(declined.0, StatusCode::OK);
		let call = chat.seen_by(&a, &call).await;
		if accepted.0 == StatusCode::OK {
			assert_eq!(states(&call, [&a, &b]), json!(["joined", "joined"]));
			assert_eq!(call["ended_at"], Value::Null);
		} else {
			assert_eq!(refusal(accepted), json!([409, "call_over"]));
			assert_eq!(states(&call, [&a, &b]), json!(["left", "declined"]));
			assert!(call["ended_at"].is_string());
		}
	}
}

#[tokio::test]
async fn ringing_ends_after_thirty_seconds() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, _b), (c, _c)) = (
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
	);
	let dm = chat.dm(&a, &b).await;
	let call = chat.rung(&a, dm).await;
	chat.age_call(&call, Duration::seconds(28)).await;
	assert_eq!(
		states(&chat.seen_by(&a, &call).await, [&a, &b]),
		json!(["joined", "ringing"])
	);
	chat.age_call(&call, Duration::seconds(3)).await;
	assert_eq!(
		states(&chat.seen_by(&a, &call).await, [&a, &b]),
		json!(["left", "missed"])
	);
	assert_eq!(chat.recent_calls(&b).await["calls"][0]["missed"], true);
	assert_eq!(
		refusal(chat.on_call(&b, &call, "accept").await),
		json!([409, "call_over"])
	);
	assert_eq!(
		refusal(chat.voice(&a, "eos_p2p", &call).await),
		json!([404, "room_not_found"])
	);

	let again = chat.rung(&a, dm).await;
	assert_ne!(again["id"], call["id"]);

	chat.befriend(&a, &c).await;
	let group = chat.named_group(&[&a, &b, &c]).await;
	let call = chat.rung(&a, group).await;
	chat.pick_up(&b, &call).await;
	chat.age_call(&call, Duration::seconds(31)).await;
	chat.sweep_calls().await;
	let seen = chat.seen_by(&c, &call).await;
	assert_eq!(
		states(&seen, [&a, &b, &c]),
		json!(["joined", "joined", "missed"])
	);
	assert_eq!(seen["ended_at"], Value::Null);
	let late = chat.pick_up(&c, &call).await;
	assert_eq!(state_in(&late, &c), "joined");
}

#[tokio::test]
async fn only_joined_people_get_credentials_and_peers() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, _b), (c, _c), (outsider, _o)) = (
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
	);
	let mut puids = Vec::new();
	for player in [&a, &b, &c, &outsider] {
		puids.push(chat.link_eos(player).await);
	}
	chat.befriend(&a, &b).await;
	chat.befriend(&a, &c).await;
	let group = chat.named_group(&[&a, &b, &c, &outsider]).await;
	let call = chat.rung(&a, group).await;
	chat.pick_up(&b, &call).await;

	let (status, credentials) = chat.voice(&b, "eos_p2p", &call).await;
	assert_eq!(status, StatusCode::OK, "{credentials}");
	let claims = credentials["pass"]
		.as_str()
		.and_then(|pass| pass.split('.').nth(1))
		.and_then(|claims| URL_SAFE_NO_PAD.decode(claims).ok())
		.and_then(|claims| serde_json::from_slice::<Value>(&claims).ok())
		.expect("test step");
	assert_eq!(claims["call"], call["id"]);
	assert_eq!(claims["party"], Value::Null);
	assert_eq!(claims["puid"], puids[1]);
	assert_eq!(
		refusal(chat.voice(&b, "eos_rtc", &call).await),
		json!([409, "wrong_provider"])
	);
	let (_, peers) = chat.peers_of(&a, &call).await;
	assert_eq!(peers.as_array().map(Vec::len), Some(2));
	for (player, puid) in [(&a, &puids[0]), (&b, &puids[1])] {
		let peer = json!({ "player": player.uuid(), "eos_product_user_id": puid });
		assert!(peers.as_array().is_some_and(|peers| peers.contains(&peer)));
	}

	let no_room = json!([404, "room_not_found"]);
	assert_eq!(
		refusal(chat.voice(&outsider, "eos_p2p", &call).await),
		no_room
	);
	assert_eq!(
		refusal(chat.peers_of(&outsider, &call).await),
		json!([404, "call_missing"])
	);
	assert_eq!(refusal(chat.voice(&c, "eos_p2p", &call).await), no_room);
	assert_eq!(
		refusal(chat.peers_of(&c, &call).await),
		json!([403, "call_not_joined"])
	);

	chat.on_call(&b, &call, "leave").await;
	assert_eq!(chat.seen_by(&b, &call).await["ended_at"], Value::Null);
	assert_eq!(refusal(chat.voice(&b, "eos_p2p", &call).await), no_room);
	assert_eq!(
		refusal(chat.peers_of(&b, &call).await),
		json!([403, "call_not_joined"])
	);

	chat.on_call(&a, &call, "leave").await;
	assert_eq!(refusal(chat.voice(&a, "eos_p2p", &call).await), no_room);
	assert_eq!(
		refusal(chat.peers_of(&a, &call).await),
		json!([409, "call_over"])
	);
}

#[tokio::test]
async fn a_crash_leaves_the_call_after_a_grace() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, a_pc), (b, b_pc)) = (chat.caller().await, chat.caller().await);
	let b_laptop = chat.connect(&b).await;
	let dm = chat.dm(&a, &b).await;
	let call = chat.rung(&a, dm).await;
	chat.pick_up(&b, &call).await;

	unregister_connection(&chat.state, b_pc.id).await;
	assert!(chat.state.calls.gone().is_empty());
	unregister_connection(&chat.state, a_pc.id).await;
	chat.sweep_calls().await;
	assert_eq!(chat.seen_by(&a, &call).await["ended_at"], Value::Null);

	let mut a_pc = chat.connect(&a).await;
	chat.grace_is_over();
	chat.sweep_calls().await;
	assert_eq!(chat.seen_by(&a, &call).await["ended_at"], Value::Null);
	assert!(chat.state.calls.gone().is_empty());

	unregister_connection(&chat.state, b_laptop.id).await;
	chat.grace_is_over();
	chat.sweep_calls().await;
	assert_eq!(a_pc.kinds(), ["CallUpdated"]);
	assert!(chat.seen_by(&a, &call).await["ended_at"].is_string());

	let b_pc = chat.connect(&b).await;
	let call = chat.rung(&a, dm).await;
	chat.pick_up(&b, &call).await;
	unregister_connection(&chat.state, a_pc.id).await;
	unregister_connection(&chat.state, b_pc.id).await;
	chat.grace_is_over();
	chat.sweep_calls().await;
	let ended = chat.seen_by(&a, &call).await;
	assert_eq!(states(&ended, [&a, &b]), json!(["left", "left"]));
	assert!(ended["ended_at"].is_string());
}

#[tokio::test]
async fn a_restart_gives_people_time_to_come_back() {
	let _alone = ALL_CALLS.write().await;
	let Some(chat) = Chat::for_calls().await else {
		return;
	};
	let ((mut a, _a), (b, _b)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let call = chat.rung(&a, dm).await;
	chat.pick_up(&b, &call).await;

	let Some(restarted) = Chat::for_calls().await else {
		return;
	};
	// Every state signs with its own key.
	a.token = mint_token(
		&restarted.state,
		a.row.minecraft_uuid,
		false,
		HOUR,
		TokenAccess::Player,
		None,
	)
	.expect("test step");
	expect_back(&restarted.state).await.expect("test step");
	restarted.sweep_calls().await;
	assert_eq!(restarted.seen_by(&a, &call).await["ended_at"], Value::Null);
	restarted.connect(&b).await;
	restarted.grace_is_over();
	restarted.sweep_calls().await;
	let ended = restarted.seen_by(&a, &call).await;
	assert!(ended["ended_at"].is_string());
}

#[tokio::test]
async fn a_player_is_in_one_call_at_a_time() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, mut b_pc), (c, _c)) = (
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
	);
	let (with_b, with_c) = (chat.dm(&a, &b).await, chat.dm(&a, &c).await);
	let first = chat.rung(&a, with_b).await;
	chat.pick_up(&b, &first).await;
	let second = chat.rung(&c, with_c).await;
	assert_eq!(chat.seen_by(&a, &first).await["ended_at"], Value::Null);
	b_pc.heard();

	chat.pick_up(&a, &second).await;
	let first = chat.seen_by(&b, &first).await;
	assert_eq!(states(&first, [&a, &b]), json!(["left", "left"]));
	assert!(first["ended_at"].is_string());
	assert_eq!(b_pc.kinds(), ["CallUpdated"]);

	let third = chat.rung(&a, with_b).await;
	assert!(chat.seen_by(&c, &second).await["ended_at"].is_string());
	assert_eq!(state_in(&third, &a), "joined");
}

#[tokio::test]
async fn losing_the_friendship_ends_a_dm_call() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, mut a_pc), (b, _b)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let ways = [
		(
			&a.token,
			Method::DELETE,
			format!("/social/friends/{}", b.uuid()),
		),
		(
			&b.token,
			Method::POST,
			format!("/social/blocked/{}", a.uuid()),
		),
		(
			&admin.token,
			Method::DELETE,
			format!("/v1/admin/players/{}/friends/{}", a.uuid(), b.uuid()),
		),
	];
	for (token, method, path) in ways {
		Relationships::delete_many()
			.filter(relationships::Column::UserAId.eq(a.row.id.min(b.row.id)))
			.filter(relationships::Column::UserBId.eq(a.row.id.max(b.row.id)))
			.exec(&chat.state.database)
			.await
			.expect("test step");
		chat.call(
			&b.token,
			Method::DELETE,
			&format!("/social/blocked/{}", a.uuid()),
			None,
		)
		.await;
		chat.befriend(&a, &b).await;
		let call = chat.rung(&a, dm).await;
		chat.pick_up(&b, &call).await;
		a_pc.heard();

		let (status, body) = chat.call(token, method, &path, None).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{path} {body}");
		let ended = chat.seen_by(&a, &call).await;
		assert_eq!(states(&ended, [&a, &b]), json!(["left", "left"]), "{path}");
		assert!(ended["ended_at"].is_string());
		let updates = a_pc.kinds();
		let updates = updates.iter().filter(|kind| *kind == "CallUpdated");
		assert_eq!(updates.count(), 1);
		assert_eq!(
			refusal(chat.ring(&a, dm).await),
			json!([409, "unavailable"])
		);
	}
}

#[tokio::test]
async fn leaving_the_chat_leaves_its_call() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, _b), (c, _c), (d, _d)) = (
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
	);
	for friend in [&b, &c, &d] {
		chat.befriend(&a, friend).await;
	}
	let group = chat.named_group(&[&a, &b, &c, &d]).await;
	let call = chat.rung(&a, group).await;
	chat.pick_up(&b, &call).await;
	chat.pick_up(&c, &call).await;

	chat.remove_from(group, &b, &b).await;
	chat.remove_from(group, &d, &d).await;
	let seen = chat.seen_by(&a, &call).await;
	assert_eq!(
		states(&seen, [&a, &b, &c, &d]),
		json!(["joined", "left", "joined", "missed"])
	);
	assert_eq!(seen["ended_at"], Value::Null);
	assert_eq!(
		chat.on_call(&b, &call, "accept").await.0,
		StatusCode::FORBIDDEN
	);

	chat.remove_from(group, &c, &c).await;
	assert!(chat.seen_by(&a, &call).await["ended_at"].is_string());
}

#[tokio::test]
async fn a_group_call_is_joined_by_starting_it_and_holds_eight() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let (a, _a) = chat.caller().await;
	let mut others = Vec::new();
	for _ in 0..8 {
		others.push(chat.caller().await);
	}
	chat.befriend(&a, &others[0].0).await;
	let everyone = std::iter::once(&a)
		.chain(others.iter().map(|(player, _)| player))
		.collect::<Vec<_>>();
	let group = chat.named_group(&everyone).await;
	let call = chat.rung(&a, group).await;

	for (player, _) in &others[1..8] {
		let (status, joined) = chat.ring(player, group).await;
		assert_eq!((status, &joined["id"]), (StatusCode::OK, &call["id"]));
		assert_eq!(state_in(&joined, player), "joined");
	}
	let full = json!([409, "call_full"]);
	assert_eq!(
		refusal(chat.on_call(&others[0].0, &call, "accept").await),
		full
	);
	chat.on_call(&others[7].0, &call, "leave").await;
	chat.pick_up(&others[0].0, &call).await;
	assert_eq!(refusal(chat.ring(&others[7].0, group).await), full);
}

#[tokio::test]
async fn calls_are_limited_per_player_and_per_pair() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, mut b_pc), (c, mut c_pc)) = (
		chat.caller().await,
		chat.caller().await,
		chat.caller().await,
	);
	let dm = chat.dm(&a, &b).await;
	chat.befriend(&a, &c).await;
	let group = chat.named_group(&[&a, &b, &c]).await;
	let mut calls = Vec::new();
	for _ in 0..3 {
		let call = chat.rung(&a, dm).await;
		chat.on_call(&a, &call, "leave").await;
		calls.push(call);
	}
	b_pc.heard();
	assert_eq!(
		refusal(chat.ring(&a, dm).await),
		json!([429, "call_unanswered"])
	);

	let call = chat.rung(&a, group).await;
	assert_eq!(states(&call, [&b, &c]), json!(["ringing", "ringing"]));
	assert!(b_pc.heard().is_empty());
	assert_eq!(c_pc.kinds(), ["CallRinging"]);
	chat.on_call(&a, &call, "leave").await;

	for call in &calls {
		chat.age_call(call, Duration::minutes(5)).await;
	}
	let answered = chat.rung(&a, dm).await;
	chat.pick_up(&b, &answered).await;
	assert_eq!(refusal(chat.ring(&a, dm).await), json!([429, "call_rate"]));

	let (d, _d) = chat.caller().await;
	let dm = chat.dm(&d, &b).await;
	for round in 0..4 {
		let call = chat.rung(&d, dm).await;
		if round == 1 {
			chat.pick_up(&b, &call).await;
		}
		chat.on_call(&d, &call, "leave").await;
	}
}

#[tokio::test]
async fn the_switch_ends_calls_and_shows_before_a_button() {
	let _alone = ALL_CALLS.write().await;
	let Some(chat) = Chat::for_calls().await else {
		return;
	};
	let ((a, mut a_pc), (b, _b)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	assert_eq!(chat.history(&a, dm).await["calls_enabled"], true);
	let call = chat.rung(&a, dm).await;
	chat.pick_up(&b, &call).await;
	a_pc.heard();

	chat.set(json!({ "calls_enabled": false }));
	let off = json!([403, "calls_off"]);
	assert_eq!(refusal(chat.ring(&a, dm).await), off);
	assert_eq!(refusal(chat.on_call(&b, &call, "accept").await), off);
	assert_eq!(refusal(chat.peers_of(&a, &call).await), off);
	assert_eq!(
		refusal(chat.voice(&a, "eos_p2p", &call).await),
		json!([404, "room_not_found"])
	);
	assert_eq!(chat.history(&a, dm).await["calls_enabled"], false);
	assert_eq!(chat.recent_calls(&a).await["calls_enabled"], false);
	chat.sweep_calls().await;
	assert_eq!(a_pc.kinds(), ["CallUpdated"]);
	assert!(chat.seen_by(&a, &call).await["ended_at"].is_string());

	let Some(fresh) = Chat::new().await else {
		return;
	};
	let (c, d) = (fresh.player().await, fresh.player().await);
	let dm = fresh.dm(&c, &d).await;
	assert_eq!(fresh.history(&c, dm).await["calls_enabled"], false);
}

#[tokio::test]
async fn accounts_that_may_not_chat_and_staff_stay_out() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, mut b_pc)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let mut watching = chat
		.connect_with(&b, TokenAccess::SpecialChat, &[ClientFeature::Calls])
		.await;
	let call = chat.rung(&a, dm).await;
	assert_eq!(b_pc.kinds(), ["CallRinging"]);
	assert!(watching.heard().is_empty());

	unregister_connection(&chat.state, b_pc.id).await;
	let _old = chat
		.connect_with(&b, TokenAccess::Player, &[ClientFeature::VoiceProvider])
		.await;
	let not_allowed = json!([403, "calls_not_allowed"]);
	assert_eq!(
		refusal(chat.on_call(&b, &call, "accept").await),
		not_allowed
	);
	assert_eq!(refusal(chat.ring(&b, dm).await), not_allowed);

	let staff = chat.player().await;
	let id = call["id"].as_str().expect("test step");
	for mode in [ImpersonationMode::Full, ImpersonationMode::ReadOnly] {
		let token = chat.impersonate(&a, &staff, mode).await;
		let writes = [
			("/v1/calls".to_owned(), Some(json!({ "group_id": dm }))),
			(format!("/v1/calls/{id}/accept"), None),
			(format!("/v1/calls/{id}/leave"), None),
		];
		for (path, body) in writes {
			let (status, _) = chat.call(&token, Method::POST, &path, body).await;
			assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
		}
		let path = format!("/v1/calls/{id}/peers");
		let (status, _) = chat.call(&token, Method::GET, &path, None).await;
		assert_eq!(status, StatusCode::FORBIDDEN);
	}
	let token = mint_special_chat_token(
		&chat.state,
		a.row.minecraft_uuid,
		HOUR,
		Actor::Player(b.row.id),
	)
	.expect("test step");
	let (status, _) = chat
		.call(&token, Method::GET, "/v1/calls/recent", None)
		.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(chat.seen_by(&a, &call).await["ended_at"], Value::Null);
}

#[tokio::test]
async fn finished_calls_are_kept_for_ninety_days() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, _b)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let old = chat.rung(&a, dm).await;
	chat.on_call(&a, &old, "leave").await;
	let kept = chat.rung(&a, dm).await;
	chat.on_call(&a, &kept, "leave").await;
	chat.age_call(&old, Duration::days(91)).await;
	chat.age_call(&kept, Duration::days(89)).await;

	prune(&chat.state).await.expect("test step");
	let recent = chat.recent_calls(&b).await;
	let ids = recent["calls"]
		.as_array()
		.expect("test step")
		.iter()
		.map(|call| &call["id"])
		.collect::<Vec<_>>();
	assert_eq!(ids, [&kept["id"]]);
}

#[tokio::test]
async fn recent_calls_are_the_newest_fifty() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, _b)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let ids = (0..51).map(|_| Uuid::now_v7()).collect::<Vec<_>>();
	for id in &ids {
		let at = Utc::now().fixed_offset();
		let call = calls::Model {
			id: *id,
			group_id: dm,
			starter_id: Some(a.row.id),
			created_at: at,
			started_at: None,
			ended_at: Some(at),
		};
		Calls::insert(calls::ActiveModel::from(call))
			.exec_without_returning(&chat.state.database)
			.await
			.expect("test step");
		let member = call_members::Model {
			call_id: *id,
			player_id: b.row.id,
			state: CallMemberState::Missed,
			joined_at: None,
			left_at: None,
		};
		CallMembers::insert(call_members::ActiveModel::from(member))
			.exec_without_returning(&chat.state.database)
			.await
			.expect("test step");
	}
	let recent = chat.recent_calls(&b).await;
	let shown = recent["calls"]
		.as_array()
		.expect("test step")
		.iter()
		.map(|call| call["id"].as_str().and_then(|id| id.parse().ok()))
		.collect::<Option<Vec<Uuid>>>()
		.expect("test step");
	let newest = ids.iter().rev().take(50).copied().collect::<Vec<_>>();
	assert_eq!(shown, newest);
	assert_eq!(chat.recent_calls(&a).await["calls"], json!([]));
}

#[tokio::test]
async fn erasing_a_player_removes_them_from_calls() {
	let Some((chat, _guard)) = Chat::with_calls().await else {
		return;
	};
	let ((a, _a), (b, mut b_pc)) = (chat.caller().await, chat.caller().await);
	let dm = chat.dm(&a, &b).await;
	let call = chat.rung(&a, dm).await;
	chat.pick_up(&b, &call).await;
	b_pc.heard();

	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let path = format!("/v1/admin/players/{}/erase", a.uuid());
	let confirm = json!({ "confirm": a.uuid() });
	let (status, body) = chat
		.call(&admin.token, Method::POST, &path, Some(confirm))
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(b_pc.kinds().iter().any(|kind| kind == "CallUpdated"));
	let left = chat.seen_by(&b, &call).await;
	assert_eq!(left["starter"], json!(Uuid::nil()));
	assert_eq!(left["members"].as_array().map(Vec::len), Some(1));
	assert_eq!(state_in(&left, &b), "left");
	assert!(left["ended_at"].is_string());
}
