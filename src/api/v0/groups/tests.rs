mod attachments;
mod calls;
mod games;
mod paddle;
mod phone;

use std::time::Duration;

use aide::openapi::OpenApi;
use axum::{
	Router,
	body::{Body, to_bytes},
	http::{Method, Request, StatusCode, header},
};
use bpaf::Parser as _;
use chrono::{DateTime, TimeDelta, Utc};
use entities::{
	blocks, group_members, group_message_reactions, groups,
	prelude::*,
	relationships,
	sea_orm_active_enums::{
		GroupKind, ImpersonationMode, ImpersonationVia, MessageDeletedBy,
		RelationshipKind,
	},
	staff_impersonations, user,
};
use rustls::crypto::aws_lc_rs;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::Service as _;
use uuid::Uuid;

use super::{
	announce_typing, messages::mark_deleted, reactions::MAX_REACTIONS_PER_PLAYER,
};
use crate::{
	api::{
		ApiState,
		admin_audit::Actor,
		impersonation::Impersonation,
		v0::{
			self,
			account::{
				TokenAccess, mint_impersonation_token, mint_special_chat_token,
				mint_token,
			},
			websocket::outbound::{PacketReceiver, packet_channel},
		},
		v1,
	},
	commands::serve_args,
};

const HOUR: Duration = Duration::from_secs(60 * 60);
const THUMBS_UP: &str = "%F0%9F%91%8D";

struct Chat {
	state: ApiState,
	app: Router,
}

struct Player {
	row: user::Model,
	token: String,
	packets: PacketReceiver,
	unclaimed: Vec<Value>,
}

impl Player {
	/// Takes every packet of this type out of what arrived so far.
	fn heard(&mut self, kind: &str) -> Vec<Value> {
		while let Ok(packet) = self.packets.try_recv() {
			self.unclaimed
				.push(serde_json::to_value(packet).expect("test step"));
		}
		self.unclaimed
			.extract_if(.., |packet| packet["type"] == kind)
			.collect()
	}

	fn uuid(&self) -> String {
		self.row.minecraft_uuid.to_string()
	}
}

impl Chat {
	/// Runs against a scratch database when `SUPPORT_TEST_DATABASE_URL` is set. The
	/// asset bucket is never read, but its client wants `AWS_ACCESS_KEY_ID` and
	/// `AWS_SECRET_ACCESS_KEY` to hold something.
	async fn new() -> Option<Self> {
		Self::start(&[
			"--s3-bucket-endpoint=http://localhost:1",
			"--settings-path=/nonexistent/settings.json",
		])
		.await
	}

	async fn start(more: &[&str]) -> Option<Self> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		std::env::var("AWS_ACCESS_KEY_ID").ok()?;
		let args = serve_args()
			.to_options()
			.run_inner(
				[
					more,
					&[
						"--database-url",
						&url,
						"--database-max-connections=8",
						"--paynow-api-key=test",
						"--paynow-store-id=test",
						"--paynow-webhook-secret=test",
						"--paynow-return-url=http://localhost",
						"--paynow-cancel-url=http://localhost",
						"--s3-bucket-name=test",
						"--s3-bucket-region=test",
						"--s3-public-url=http://localhost:1",
						"--link-hash-salt=test",
					],
				]
				.concat()
				.as_slice(),
			)
			.expect("test step");
		// Every state migrates the database as it starts.
		static STARTING: Mutex<()> = Mutex::const_new(());
		let state = {
			let _one_at_a_time = STARTING.lock().await;
			let _ = aws_lc_rs::default_provider().install_default();
			ApiState::new(&args).await
		};
		let mut docs = OpenApi::default();
		let app = v0::setup_router()
			.await
			.nest("/v1", v1::setup_router().await)
			.finish_api(&mut docs)
			.with_state(state.clone());
		Some(Self { state, app })
	}

	async fn player(&self) -> Player {
		let row = User::insert(user::ActiveModel {
			minecraft_uuid: Set(Uuid::new_v4()),
			..Default::default()
		})
		.exec_with_returning(&self.state.database)
		.await
		.expect("test step");
		let (tx, packets) = packet_channel();
		self.state
			.realtime
			.delegate_listeners
			.write()
			.await
			.entry(row.minecraft_uuid)
			.or_default()
			.insert(Uuid::new_v4(), tx);
		let token = mint_token(
			&self.state,
			row.minecraft_uuid,
			false,
			HOUR,
			TokenAccess::Player,
			None,
		)
		.expect("test step");
		Player {
			row,
			token,
			packets,
			unclaimed: Vec::new(),
		}
	}

	async fn group(&self, kind: GroupKind, members: &[&Player]) -> i32 {
		let id = Groups::insert(groups::ActiveModel {
			kind: Set(kind),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step")
		.last_insert_id;
		GroupMembers::insert_many(members.iter().map(|member| {
			group_members::ActiveModel {
				group_id: Set(id),
				user_id: Set(member.row.id),
				..Default::default()
			}
		}))
		.exec_without_returning(&self.state.database)
		.await
		.expect("test step");
		id
	}

	async fn befriend(&self, a: &Player, b: &Player) {
		Relationships::insert(relationships::ActiveModel {
			user_a_id: Set(a.row.id.min(b.row.id)),
			user_b_id: Set(a.row.id.max(b.row.id)),
			kind: Set(RelationshipKind::Friend),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step");
	}

	async fn block(&self, blocker: &Player, blocked: &Player) {
		Blocks::insert(blocks::ActiveModel {
			blocker_id: Set(blocker.row.id),
			blocked_id: Set(blocked.row.id),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step");
	}

	async fn call(
		&self,
		token: &str,
		method: Method,
		path: &str,
		body: Option<Value>,
	) -> (StatusCode, Value) {
		let request = Request::builder()
			.method(method)
			.uri(path)
			.header(header::AUTHORIZATION, format!("Bearer {token}"))
			.header(header::CONTENT_TYPE, "application/json")
			.body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
			.expect("test step");
		let response = self.app.clone().call(request).await.expect("test step");
		let status = response.status();
		let body = to_bytes(response.into_body(), usize::MAX)
			.await
			.expect("test step");
		(status, serde_json::from_slice(&body).unwrap_or(Value::Null))
	}

	async fn send(&self, from: &Player, group: i32, body: Value) -> (StatusCode, Value) {
		let path = format!("/groups/{group}/messages");
		self.call(&from.token, Method::POST, &path, Some(body))
			.await
	}

	async fn say(&self, from: &Player, group: i32, content: &str) -> i64 {
		let (status, message) =
			self.send(from, group, json!({ "content": content })).await;
		assert_eq!(status, StatusCode::CREATED, "{message}");
		message["id"].as_i64().expect("test step")
	}

	async fn react(
		&self,
		token: &str,
		method: Method,
		group: i32,
		message: i64,
		emoji: &str,
	) -> StatusCode {
		let path = format!("/groups/{group}/messages/{message}/reactions/{emoji}");
		self.call(token, method, &path, None).await.0
	}

	async fn read(&self, token: &str, group: i32, message: i64) -> StatusCode {
		let body = json!({ "up_to_message_id": message });
		self.call(
			token,
			Method::POST,
			&format!("/v1/groups/{group}/read"),
			Some(body),
		)
		.await
		.0
	}

	async fn history(&self, player: &Player, group: i32) -> Value {
		let path = format!("/v1/groups/{group}/messages");
		self.call(&player.token, Method::GET, &path, None).await.1
	}

	async fn read_receipts(&self, player: &Player, on: bool) {
		let body = json!({ "read_receipts": on });
		let (status, settings) = self
			.call(
				&player.token,
				Method::PUT,
				"/v1/account/social-settings",
				Some(body),
			)
			.await;
		assert_eq!(
			(status, &settings["read_receipts"]),
			(StatusCode::OK, &json!(on))
		);
	}

	async fn delete(&self, message: i64) {
		let message = GroupMessages::find_by_id(message)
			.one(&self.state.database)
			.await
			.expect("test step")
			.expect("test step");
		mark_deleted(&self.state, message, MessageDeletedBy::Sender, None)
			.await
			.expect("test step");
	}

	async fn impersonate(
		&self,
		player: &Player,
		staff: &Player,
		mode: ImpersonationMode,
	) -> String {
		let id = Uuid::new_v4();
		StaffImpersonations::insert(staff_impersonations::ActiveModel {
			id: Set(id),
			staff_user_id: Set(Some(staff.row.id)),
			target_user_id: Set(Some(player.row.id)),
			mode: Set(mode),
			reason: Set("test".to_owned()),
			via: Set(ImpersonationVia::Panel),
			expires_at: Set((Utc::now() + HOUR).into()),
			..Default::default()
		})
		.exec_without_returning(&self.state.database)
		.await
		.expect("test step");
		let staff_id = staff.row.id;
		mint_impersonation_token(
			&self.state,
			player.row.minecraft_uuid,
			HOUR,
			&Impersonation { id, staff_id, mode },
		)
		.expect("test step")
	}
}

#[tokio::test]
async fn replies_quote_a_message_from_the_same_chat() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, mut b) = (chat.player().await, chat.player().await);
	let here = chat.group(GroupKind::Group, &[&a, &b]).await;
	let elsewhere = chat.group(GroupKind::Group, &[&a, &b]).await;
	let long = format!("first\n{}", "é".repeat(200));
	let target = chat.say(&a, here, &long).await;
	let other = chat.say(&a, elsewhere, "other chat").await;
	b.heard("GroupMessageReceived");

	let (status, _) = chat
		.send(&a, here, json!({ "content": "x", "reply_to": other }))
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);

	let key = Uuid::new_v4();
	let body = json!({ "content": "yes", "reply_to": target, "idempotency_key": key });
	let (status, reply) = chat.send(&a, here, body.clone()).await;
	assert_eq!(status, StatusCode::CREATED);
	let preview = format!("first {}…", "é".repeat(94));
	let quoted = json!({ "id": target, "sender": a.uuid(), "preview": preview });
	assert_eq!(reply["reply_to"], quoted);
	let received = b.heard("GroupMessageReceived");
	assert_eq!((received.len(), &received[0]["reply_to"]), (1, &quoted));
	assert_eq!(
		chat.history(&b, here).await["messages"][0]["reply_to"],
		quoted
	);
	assert_eq!(
		chat.history(&b, here).await["messages"][1]["reply_to"],
		Value::Null
	);

	chat.delete(target).await;
	let gone = json!({ "id": target, "sender": a.uuid(), "preview": null });
	assert_eq!(
		chat.history(&b, here).await["messages"][0]["reply_to"],
		gone
	);
	let (status, replay) = chat.send(&a, here, body).await;
	assert_eq!((status, &replay["reply_to"]), (StatusCode::OK, &gone));
	let (status, _) = chat
		.send(&a, here, json!({ "content": "x", "reply_to": target }))
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reactions_are_idempotent_capped_and_gone_with_the_message() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (a, mut b, outsider) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let elsewhere = chat.group(GroupKind::Group, &[&a]).await;
	let message = chat.say(&a, group, "hi").await;
	let (put, delete) = (|| Method::PUT, || Method::DELETE);

	let status = chat
		.react(&outsider.token, put(), group, message, THUMBS_UP)
		.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	let status = chat
		.react(&a.token, put(), elsewhere, message, THUMBS_UP)
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_eq!(
		chat.react(&a.token, put(), group, message, "x").await,
		StatusCode::BAD_REQUEST
	);
	assert!(b.heard("GroupReactionChanged").is_empty());

	for token in [&a.token, &a.token, &b.token] {
		let status = chat.react(token, put(), group, message, THUMBS_UP).await;
		assert_eq!(status, StatusCode::NO_CONTENT);
	}
	let changed = |player: &str, emoji: &str, reacted: bool, count: u64| {
		json!({
			"type": "GroupReactionChanged", "group_id": group, "message_id": message,
			"player": player, "emoji": emoji, "reacted": reacted, "count": count
		})
	};
	let (a_id, b_id) = (a.uuid(), b.uuid());
	assert_eq!(
		b.heard("GroupReactionChanged"),
		[changed(&a_id, "👍", true, 1), changed(&b_id, "👍", true, 2)]
	);
	assert_eq!(
		chat.history(&b, group).await["messages"][0]["reactions"],
		json!([{ "emoji": "👍", "count": 2, "players": [a_id, b_id] }])
	);

	for _ in 0..2 {
		let status = chat
			.react(&a.token, delete(), group, message, THUMBS_UP)
			.await;
		assert_eq!(status, StatusCode::NO_CONTENT);
	}
	assert_eq!(
		b.heard("GroupReactionChanged"),
		[changed(&a_id, "👍", false, 1)]
	);

	// A heart without its variation selector is the same heart.
	let hearts = ["%E2%9D%A4", "%E2%9D%A4%EF%B8%8F"];
	for heart in hearts {
		chat.react(&a.token, put(), group, message, heart).await;
	}
	assert_eq!(
		b.heard("GroupReactionChanged"),
		[changed(&a_id, "❤️", true, 1)]
	);

	let more = [
		"%F0%9F%98%82",
		"%F0%9F%98%AE",
		"%F0%9F%98%A2",
		"%F0%9F%98%A1",
		"%F0%9F%94%A5",
	];
	assert_eq!(more.len(), MAX_REACTIONS_PER_PLAYER);
	for (added, emoji) in more.iter().enumerate() {
		let expected = if added + 1 < MAX_REACTIONS_PER_PLAYER {
			StatusCode::NO_CONTENT
		} else {
			StatusCode::CONFLICT
		};
		assert_eq!(
			chat.react(&a.token, put(), group, message, emoji).await,
			expected
		);
	}

	chat.delete(message).await;
	assert_eq!(
		chat.history(&b, group).await["messages"][0]["reactions"],
		json!([])
	);
	let left = GroupMessageReactions::find()
		.filter(group_message_reactions::Column::MessageId.eq(message))
		.all(&chat.state.database)
		.await
		.expect("test step");
	assert!(left.is_empty());
	let status = chat.react(&b.token, put(), group, message, THUMBS_UP).await;
	assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn typing_reaches_only_the_other_members_and_is_limited() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, mut b, mut outsider) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;

	announce_typing(&chat.state, group, &outsider.row)
		.await
		.expect("test step");
	assert!(b.heard("GroupTyping").is_empty());

	for _ in 0..20 {
		announce_typing(&chat.state, group, &a.row)
			.await
			.expect("test step");
	}
	let heard = b.heard("GroupTyping");
	assert_eq!(heard.len(), 10);
	assert_eq!(
		heard[0],
		json!({ "type": "GroupTyping", "group_id": group, "player": a.uuid() })
	);
	assert!(a.heard("GroupTyping").is_empty());
	assert!(outsider.heard("GroupTyping").is_empty());
}

#[tokio::test]
async fn read_positions_only_move_forward() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, b, outsider) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let first = chat.say(&a, group, "one").await;
	let second = chat.say(&a, group, "two").await;

	assert_eq!(
		chat.read(&outsider.token, group, second).await,
		StatusCode::FORBIDDEN
	);
	assert_eq!(chat.history(&a, group).await["reads"], json!([]));
	let before = Utc::now();
	for message in [second, second, first] {
		assert_eq!(chat.read(&b.token, group, message).await, StatusCode::OK);
	}
	let heard = a.heard("GroupReadChanged");
	let read_at = heard[0]["read_at"].clone();
	assert_eq!(
		heard,
		[json!({
			"type": "GroupReadChanged", "group_id": group, "player": b.uuid(),
			"message_id": second, "read_at": read_at
		})]
	);
	let time = read_at
		.as_str()
		.and_then(|time| time.parse::<DateTime<Utc>>().ok());
	assert!(time.is_some_and(|time| (time - before).abs() < TimeDelta::minutes(1)));
	assert_eq!(
		chat.history(&a, group).await["reads"],
		json!([{ "player": b.uuid(), "message_id": second, "read_at": read_at }]),
		"reading it again doesn't change the time"
	);
	let (status, _) = chat
		.call(
			&outsider.token,
			Method::GET,
			&format!("/v1/groups/{group}/messages"),
			None,
		)
		.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn receipts_are_hidden_both_ways_while_off() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, mut b, c) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b, &c]).await;
	let message = chat.say(&a, group, "one").await;
	chat.read(&c.token, group, message).await;
	a.heard("GroupReadChanged");
	b.heard("GroupReadChanged");

	chat.read_receipts(&b, false).await;
	chat.read(&b.token, group, message).await;
	chat.read(&a.token, group, message).await;
	assert!(a.heard("GroupReadChanged").is_empty());
	assert!(b.heard("GroupReadChanged").is_empty());
	assert_eq!(chat.history(&b, group).await["reads"], json!([]));
	let only_c = chat.history(&a, group).await["reads"].clone();
	assert_eq!(only_c.as_array().map(Vec::len), Some(1));
	assert_eq!(
		(&only_c[0]["player"], &only_c[0]["message_id"]),
		(&json!(c.uuid()), &json!(message))
	);

	chat.read_receipts(&b, true).await;
	assert_eq!(
		chat.history(&a, group).await["reads"],
		only_c,
		"read while off stays private"
	);
	assert_eq!(
		chat.history(&b, group).await["reads"]
			.as_array()
			.map(Vec::len),
		Some(2)
	);
}

#[tokio::test]
async fn a_closed_dm_stops_reactions_typing_and_receipts() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	for unfriend in [false, true] {
		let (mut a, b) = (chat.player().await, chat.player().await);
		let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
		chat.befriend(&a, &b).await;
		let message = chat.say(&a, dm, "hi").await;
		chat.read(&b.token, dm, message).await;
		assert_eq!(a.heard("GroupReadChanged").len(), 1);
		let newer = chat.say(&a, dm, "again").await;

		if unfriend {
			Relationships::delete_many()
				.filter(relationships::Column::UserAId.is_in([a.row.id, b.row.id]))
				.exec(&chat.state.database)
				.await
				.expect("test step");
		} else {
			chat.block(&a, &b).await;
		}
		for method in [Method::PUT, Method::DELETE] {
			let status = chat.react(&b.token, method, dm, message, THUMBS_UP).await;
			assert_eq!(status, StatusCode::CONFLICT);
		}
		announce_typing(&chat.state, dm, &b.row)
			.await
			.expect("test step");
		assert_eq!(chat.read(&b.token, dm, newer).await, StatusCode::OK);
		for kind in ["GroupTyping", "GroupReadChanged", "GroupReactionChanged"] {
			assert!(a.heard(kind).is_empty(), "{kind}");
		}
		assert_eq!(chat.history(&a, dm).await["reads"], json!([]));
	}
}

#[tokio::test]
async fn staff_viewing_a_chat_send_no_receipts() {
	let Some(chat) = Chat::new().await else {
		return;
	};
	let (mut a, b, staff) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let message = chat.say(&a, group, "hi").await;

	let full = chat.impersonate(&b, &staff, ImpersonationMode::Full).await;
	let read_only = chat
		.impersonate(&b, &staff, ImpersonationMode::ReadOnly)
		.await;
	let special = mint_special_chat_token(
		&chat.state,
		b.row.minecraft_uuid,
		HOUR,
		Actor::Player(staff.row.id),
	)
	.expect("test step");

	assert_eq!(chat.read(&full, group, message).await, StatusCode::OK);
	assert_eq!(
		chat.read(&read_only, group, message).await,
		StatusCode::FORBIDDEN
	);
	let v0_read = format!("/groups/{group}/read/{message}");
	let (status, _) = chat.call(&special, Method::POST, &v0_read, None).await;
	assert_eq!(status, StatusCode::NO_CONTENT);
	assert!(a.heard("GroupReadChanged").is_empty());
	assert_eq!(chat.history(&a, group).await["reads"], json!([]));

	let status = chat
		.react(&read_only, Method::PUT, group, message, THUMBS_UP)
		.await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	let status = chat
		.react(&special, Method::PUT, group, message, THUMBS_UP)
		.await;
	assert_eq!(status, StatusCode::NO_CONTENT);

	let (status, _) = chat.call(&b.token, Method::POST, &v0_read, None).await;
	assert_eq!(status, StatusCode::NO_CONTENT);
	assert_eq!(a.heard("GroupReadChanged").len(), 1);
}
