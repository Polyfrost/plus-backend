use std::{env, fs};

use axum::{
	body::{Body, Bytes, to_bytes},
	http::{HeaderMap, Method, Request, StatusCode, header},
};
use chrono::{Duration, Utc};
use entities::{
	group_members, group_message_attachments, group_messages, prelude::*, role,
	staff_access_log, user_role,
};
use sea_orm::{
	ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
	sea_query::Expr,
};
use serde_json::{Value, json};
use tower::Service as _;
use uuid::Uuid;

use super::{Chat, GroupKind, HOUR, ImpersonationMode, Player, TokenAccess, mint_token};
use crate::api::{
	permissions::perm,
	v0::groups::{
		media::samples::{SECRET, jpeg, png, voice},
		messages::blank_deleted_content,
	},
};

impl Chat {
	/// Also needs an empty S3 bucket called `test` at `SUPPORT_TEST_S3_ENDPOINT`.
	async fn with_files() -> Option<Self> {
		Self::with_files_at(&env::var("SUPPORT_TEST_S3_ENDPOINT").ok()?).await
	}

	async fn with_files_at(endpoint: &str) -> Option<Self> {
		let settings = env::temp_dir().join(format!("{}.json", Uuid::new_v4()));
		let chat = Self::start(&[
			&format!("--s3-bucket-endpoint={endpoint}"),
			&format!("--settings-path={}", settings.display()),
			"--message-encryption-keys=a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"--message-encryption-key-id=a",
		])
		.await?;
		chat.set(json!({ "attachments_enabled": true }));
		fs::remove_file(settings).expect("test step");
		Some(chat)
	}

	pub(super) fn set(&self, chat: Value) {
		self.state
			.settings
			.update(json!({ "chat": chat }))
			.expect("test step");
	}

	async fn fetch(
		&self,
		token: &str,
		method: Method,
		path: &str,
		body: Vec<u8>,
	) -> (StatusCode, HeaderMap, Bytes) {
		let request = Request::builder()
			.method(method)
			.uri(path)
			.header(header::AUTHORIZATION, format!("Bearer {token}"))
			.header(header::CONTENT_TYPE, "image/png")
			.body(Body::from(body))
			.expect("test step");
		let response = self.app.clone().call(request).await.expect("test step");
		let (parts, body) = response.into_parts();
		let body = to_bytes(body, usize::MAX).await.expect("test step");
		(parts.status, parts.headers, body)
	}

	async fn upload_as(
		&self,
		token: &str,
		group: i32,
		query: &str,
		file: Vec<u8>,
	) -> (StatusCode, Value) {
		let path = format!("/v1/groups/{group}/attachments{query}");
		let (status, _, body) = self.fetch(token, Method::POST, &path, file).await;
		(status, serde_json::from_slice(&body).unwrap_or(Value::Null))
	}

	async fn upload(&self, from: &Player, group: i32) -> Uuid {
		let (status, attachment) =
			self.upload_as(&from.token, group, "", png(4, 3)).await;
		assert_eq!(status, StatusCode::CREATED, "{attachment}");
		id_of(&attachment)
	}

	async fn refused_upload(&self, from: &Player, group: i32, file: Vec<u8>) -> Value {
		let (status, body) = self.upload_as(&from.token, group, "", file).await;
		json!([status.as_u16(), body["error"]])
	}

	async fn download(&self, token: &str, group: i32, id: Uuid) -> (StatusCode, Bytes) {
		let path = format!("/v1/groups/{group}/attachments/{id}");
		let (status, _, body) = self.fetch(token, Method::GET, &path, Vec::new()).await;
		(status, body)
	}

	/// Sends a message that is only this attachment.
	async fn show(&self, from: &Player, group: i32, id: Uuid) -> i64 {
		let (status, message) =
			self.send(from, group, json!({ "attachment_id": id })).await;
		assert_eq!(status, StatusCode::CREATED, "{message}");
		message["id"].as_i64().expect("test step")
	}

	async fn stored(&self, id: Uuid) -> Option<Bytes> {
		let key = format!("chat/attachments/{}", id.simple());
		let object = self.state.s3_bucket.get_object(key).await.ok()?;
		Some(object.bytes().clone())
	}

	async fn row(&self, id: Uuid) -> Option<group_message_attachments::Model> {
		GroupMessageAttachments::find_by_id(id)
			.one(&self.state.database)
			.await
			.expect("test step")
	}

	async fn age(&self, id: Uuid, by: Duration) {
		GroupMessageAttachments::update_many()
			.col_expr(
				group_message_attachments::Column::CreatedAt,
				Expr::value(Utc::now() - by),
			)
			.filter(group_message_attachments::Column::Id.eq(id))
			.exec(&self.state.database)
			.await
			.expect("test step");
	}

	async fn sweep(&self) {
		blank_deleted_content(&self.state).await.expect("test step");
	}

	pub(super) async fn staff(&self, permissions: u64) -> Player {
		let mut staff = self.player().await;
		let role_id = Role::insert(role::ActiveModel {
			name: Set(Uuid::new_v4().to_string()),
			permissions: Set(permissions.cast_signed()),
			..Default::default()
		})
		.exec(&self.state.database)
		.await
		.expect("test step")
		.last_insert_id;
		UserRole::insert(user_role::ActiveModel {
			user_id: Set(staff.row.id),
			role_id: Set(role_id),
		})
		.exec_without_returning(&self.state.database)
		.await
		.expect("test step");
		staff.token = mint_token(
			&self.state,
			staff.row.minecraft_uuid,
			false,
			HOUR,
			TokenAccess::Dashboard,
			Some(Utc::now()),
		)
		.expect("test step");
		staff
	}
}

fn id_of(attachment: &Value) -> Uuid {
	attachment["id"]
		.as_str()
		.and_then(|id| id.parse().ok())
		.expect("test step")
}

fn holds(bytes: &[u8], part: &[u8]) -> bool {
	bytes.windows(part.len()).any(|window| window == part)
}

#[tokio::test]
async fn a_photo_goes_to_everyone_in_the_chat() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, mut b) = (chat.player().await, chat.player().await);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;

	let (status, attachment) = chat.upload_as(&a.token, group, "", jpeg(640, 480)).await;
	assert_eq!(status, StatusCode::CREATED);
	let id = id_of(&attachment);
	let size = attachment["size_bytes"].clone();
	assert_eq!(
		attachment,
		json!({ "id": id, "kind": "photo", "size_bytes": size, "width": 640, "height": 480 })
	);

	let body = json!({ "content": "look", "attachment_id": id, "idempotency_key": Uuid::new_v4() });
	let (status, sent) = chat.send(&a, group, body.clone()).await;
	assert_eq!(status, StatusCode::CREATED);
	assert_eq!(sent["content"], "look");
	assert_eq!(sent["content_generated"], false);
	assert_eq!(sent["attachment"], attachment);
	let (status, replay) = chat.send(&a, group, body).await;
	assert_eq!(
		(status, &replay["attachment"]),
		(StatusCode::OK, &attachment)
	);
	let heard = b.heard("GroupMessageReceived");
	assert_eq!((heard.len(), &heard[0]["attachment"]), (1, &attachment));
	assert_eq!(heard[0].get("content_generated"), None);
	let history = chat.history(&b, group).await;
	assert_eq!(history["messages"][0]["attachment"], attachment);
	assert_eq!(history["attachments_enabled"], true);

	let path = format!("/v1/groups/{group}/attachments/{id}");
	let (status, headers, photo) =
		chat.fetch(&b.token, Method::GET, &path, Vec::new()).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
	assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
	assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=3600");
	assert_eq!(size, photo.len());
	assert!(!holds(&photo, SECRET), "the location is gone");
	assert!(holds(&photo, b"pix"));

	let stored = chat.stored(id).await.expect("test step");
	assert!(!holds(&stored, b"pix") && !stored.starts_with(&photo[..3]));
	let row = chat.row(id).await.expect("test step");
	assert!(row.file_key.starts_with("enc:v1:a:"));
}

#[tokio::test]
async fn an_attachment_alone_brings_its_own_text() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, mut b) = (chat.player().await, chat.player().await);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;

	let (status, attachment) = chat
		.upload_as(&a.token, group, "?waveform=0,128,255", voice(50))
		.await;
	assert_eq!(status, StatusCode::CREATED);
	let id = id_of(&attachment);
	let size = attachment["size_bytes"].clone();
	assert_eq!(
		attachment,
		json!({
			"id": id, "kind": "voice", "size_bytes": size, "length_ms": 994,
			"waveform": [0, 128, 255]
		})
	);
	let message = chat.show(&a, group, id).await;
	let heard = b.heard("GroupMessageReceived");
	assert_eq!(heard[0]["content"], "Sent a voice message");
	assert_eq!(heard[0]["content_generated"], true);
	let listed = chat.history(&b, group).await["messages"][0].clone();
	assert_eq!(listed["content"], "Sent a voice message");
	assert_eq!(listed["content_generated"], true);
	let photo = chat.upload(&a, group).await;
	chat.show(&a, group, photo).await;
	assert_eq!(
		chat.history(&b, group).await["messages"][0]["content"],
		"Sent a photo"
	);

	let path = format!("/groups/{group}/messages/{message}");
	let (status, edited) = chat
		.call(
			&a.token,
			Method::PATCH,
			&path,
			Some(json!({ "content": "listen" })),
		)
		.await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		edited["attachment"], attachment,
		"an edit keeps the attachment"
	);
	assert_eq!(edited["content_generated"], false);

	let (status, _) = chat.send(&a, group, json!({ "content": " " })).await;
	assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn only_members_can_download() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, b, outsider) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let other = chat.group(GroupKind::Group, &[&b, &outsider]).await;
	let id = chat.upload(&a, group).await;
	assert_eq!(
		chat.download(&b.token, group, id).await.0,
		StatusCode::NOT_FOUND,
		"not sent yet"
	);
	let message = chat.show(&a, group, id).await;
	assert_eq!(chat.download(&b.token, group, id).await.0, StatusCode::OK);
	assert_eq!(
		chat.download(&outsider.token, group, id).await.0,
		StatusCode::FORBIDDEN
	);
	assert_eq!(
		chat.download(&outsider.token, other, id).await.0,
		StatusCode::NOT_FOUND
	);
	assert_eq!(
		chat.upload_as(&outsider.token, group, "", png(1, 1))
			.await
			.0,
		StatusCode::FORBIDDEN
	);

	GroupMembers::delete_many()
		.filter(group_members::Column::GroupId.eq(group))
		.filter(group_members::Column::UserId.eq(b.row.id))
		.exec(&chat.state.database)
		.await
		.expect("test step");
	assert_eq!(
		chat.download(&b.token, group, id).await.0,
		StatusCode::FORBIDDEN,
		"removed from the chat"
	);

	chat.delete(message).await;
	assert_eq!(
		chat.download(&a.token, group, id).await.0,
		StatusCode::NOT_FOUND
	);
	assert_eq!(
		chat.history(&a, group).await["messages"][0]["attachment"],
		Value::Null
	);
}

#[tokio::test]
async fn an_upload_is_for_one_sender_one_chat_and_one_message() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let here = chat.group(GroupKind::Group, &[&a, &b]).await;
	let elsewhere = chat.group(GroupKind::Group, &[&a, &b]).await;
	let id = chat.upload(&a, here).await;
	let body = json!({ "content": "x", "attachment_id": id });

	for (sender, group) in [(&b, here), (&a, elsewhere)] {
		let (status, refused) = chat.send(sender, group, body.clone()).await;
		assert_eq!(
			(status, &refused["error"]),
			(StatusCode::NOT_FOUND, &json!("attachment_missing"))
		);
	}
	let late = chat.upload(&a, here).await;
	chat.age(late, Duration::minutes(61)).await;
	let (status, _) = chat.send(&a, here, json!({ "attachment_id": late })).await;
	assert_eq!(status, StatusCode::NOT_FOUND);

	let twice = tokio::join!(
		chat.send(&a, here, body.clone()),
		chat.send(&a, here, body.clone())
	);
	let mut statuses = [twice.0.0, twice.1.0];
	statuses.sort();
	assert_eq!(statuses, [StatusCode::CREATED, StatusCode::NOT_FOUND]);
	assert_eq!(chat.send(&a, here, body).await.0, StatusCode::NOT_FOUND);
	let messages = chat.history(&a, here).await["messages"].clone();
	assert_eq!(messages.as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn files_are_judged_by_their_bytes() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let a = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&a]).await;

	// The request says `image/png` for all of them.
	for (file, expected) in [
		(b"GIF89a".to_vec(), json!([415, "attachment_wrong_type"])),
		(b"<html>".to_vec(), json!([415, "attachment_wrong_type"])),
		(png(100_000, 100_000), json!([422, "attachment_dimensions"])),
		(png(4, 4)[..60].to_vec(), json!([422, "attachment_damaged"])),
		(voice(3100), json!([422, "attachment_too_long"])),
		(vec![0; 1024 * 1024 + 1], json!([413, "attachment_too_big"])),
	] {
		assert_eq!(chat.refused_upload(&a, group, file).await, expected);
	}
	for (query, file) in [("?waveform=1,300", voice(3)), ("?waveform=1", png(1, 1))] {
		let (status, body) = chat.upload_as(&a.token, group, query, file).await;
		assert_eq!(
			(status, &body["error"]),
			(StatusCode::BAD_REQUEST, &json!("attachment_waveform"))
		);
	}
	assert_eq!(attachments_of(&chat, &a).await, 0);
}

async fn attachments_of(chat: &Chat, player: &Player) -> u64 {
	GroupMessageAttachments::find()
		.filter(group_message_attachments::Column::UploaderId.eq(player.row.id))
		.count(&chat.state.database)
		.await
		.expect("test step")
}

#[tokio::test]
async fn a_file_that_cannot_be_stored_leaves_nothing_behind() {
	let Some(chat) = Chat::with_files_at("http://127.0.0.1:1").await else {
		return;
	};
	let a = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&a]).await;
	assert_eq!(
		chat.refused_upload(&a, group, png(1, 1)).await,
		json!([503, "attachment_unavailable"])
	);
	assert_eq!(attachments_of(&chat, &a).await, 0);
}

#[tokio::test]
async fn uploads_are_limited_per_player() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let a = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&a]).await;
	for _ in 0..5 {
		chat.upload(&a, group).await;
	}
	assert_eq!(
		chat.refused_upload(&a, group, png(1, 1)).await,
		json!([409, "attachment_too_many_unused"])
	);
	for _ in 0..4 {
		chat.refused_upload(&a, group, png(1, 1)).await;
	}
	assert_eq!(
		chat.refused_upload(&a, group, png(1, 1)).await,
		json!([429, "attachment_rate"])
	);

	let b = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&b]).await;
	let id = chat.upload(&b, group).await;
	let used = chat.row(id).await.expect("test step").size_bytes;
	chat.set(json!({ "max_daily_attachment_bytes": used * 2 - 1 }));
	assert_eq!(
		chat.refused_upload(&b, group, png(4, 3)).await,
		json!([429, "attachment_daily_limit"])
	);
	chat.age(id, Duration::hours(25)).await;
	chat.upload(&b, group).await;
}

#[tokio::test]
async fn the_switch_stops_everything_and_shows_in_the_history() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let a = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&a]).await;
	let sent = chat.upload(&a, group).await;
	chat.show(&a, group, sent).await;
	let unsent = chat.upload(&a, group).await;

	chat.set(json!({ "attachments_enabled": false }));
	assert_eq!(chat.history(&a, group).await["attachments_enabled"], false);
	let off = json!("attachments_off");
	assert_eq!(
		chat.refused_upload(&a, group, png(1, 1)).await,
		json!([403, off])
	);
	let (status, body) = chat
		.send(&a, group, json!({ "attachment_id": unsent }))
		.await;
	assert_eq!((status, &body["error"]), (StatusCode::FORBIDDEN, &off));
	let (status, body) = chat.download(&a.token, group, sent).await;
	let body: Value = serde_json::from_slice(&body).expect("test step");
	assert_eq!((status, &body["error"]), (StatusCode::FORBIDDEN, &off));
	chat.say(&a, group, "text still works").await;
}

#[tokio::test]
async fn uploads_follow_the_rules_for_messages() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, b, staff) = (
		chat.player().await,
		chat.player().await,
		chat.player().await,
	);
	let dm = chat.group(GroupKind::Dm, &[&a, &b]).await;
	assert_eq!(
		chat.refused_upload(&a, dm, png(1, 1)).await,
		json!([409, "not_friends"])
	);
	chat.befriend(&a, &b).await;
	chat.upload(&a, dm).await;
	let full = chat.impersonate(&a, &staff, ImpersonationMode::Full).await;
	let read_only = chat
		.impersonate(&a, &staff, ImpersonationMode::ReadOnly)
		.await;
	let status = chat.upload_as(&full, dm, "", png(1, 1)).await.0;
	assert_eq!(status, StatusCode::CREATED);
	let status = chat.upload_as(&read_only, dm, "", png(1, 1)).await.0;
	assert_eq!(status, StatusCode::FORBIDDEN);
	chat.block(&b, &a).await;
	assert_eq!(
		chat.refused_upload(&a, dm, png(1, 1)).await,
		json!([409, "unavailable"])
	);
}

#[tokio::test]
async fn a_report_keeps_its_own_copy() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let nearby = chat.upload(&a, group).await;
	chat.show(&a, group, nearby).await;
	let id = chat.upload(&a, group).await;
	let message = chat.show(&a, group, id).await;
	let (_, photo) = chat.download(&b.token, group, id).await;

	let body = json!({ "message_ids": [message], "reason": "harassment" });
	let (status, report) = chat
		.call(&b.token, Method::POST, "/v1/reports", Some(body))
		.await;
	assert_eq!(status, StatusCode::CREATED, "{report}");
	let report = report["id"].as_i64().expect("test step");

	chat.delete(message).await;
	GroupMessages::update_many()
		.col_expr(
			group_messages::Column::DeletedAt,
			Expr::value(Utc::now() - Duration::days(31)),
		)
		.filter(group_messages::Column::Id.eq(message))
		.exec(&chat.state.database)
		.await
		.expect("test step");

	let staff = chat.staff(perm::VIEW_REPORTS).await;
	let path = format!("/v1/admin/reports/{report}");
	let (_, detail) = chat.call(&staff.token, Method::GET, &path, None).await;
	let copies = detail["messages"].as_array().expect("test step");
	assert_eq!(copies.len(), 2);
	let copied = copies
		.iter()
		.map(|copy| id_of(&copy["attachment"]))
		.collect::<Vec<_>>();
	assert!(!copied.contains(&id) && !copied.contains(&nearby));
	for &copy in &copied {
		chat.age(copy, Duration::days(40)).await;
	}
	chat.sweep().await;
	assert!(chat.stored(id).await.is_none());
	assert!(chat.stored(nearby).await.is_some());

	let file = format!("{path}/attachments/{}", copied[1]);
	let (status, headers, bytes) = chat
		.fetch(&staff.token, Method::GET, &file, Vec::new())
		.await;
	assert_eq!((status, &bytes), (StatusCode::OK, &photo));
	assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
	assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
	let entries = StaffAccessLog::find()
		.filter(staff_access_log::Column::StaffId.eq(staff.row.id))
		.filter(staff_access_log::Column::MessageId.eq(message))
		.all(&chat.state.database)
		.await
		.expect("test step");
	assert_eq!(entries.len(), 1);
	assert_eq!(entries[0].report_id.map(i64::from), Some(report));

	let (status, ..) = chat.fetch(&b.token, Method::GET, &file, Vec::new()).await;
	assert!(status.is_client_error());
	let other = format!("/v1/admin/reports/{}/attachments/{}", report + 1, copied[1]);
	let (status, ..) = chat
		.fetch(&staff.token, Method::GET, &other, Vec::new())
		.await;
	assert_eq!(status, StatusCode::NOT_FOUND);
	assert_eq!(
		chat.download(&b.token, group, copied[1]).await.0,
		StatusCode::NOT_FOUND
	);
}

#[tokio::test]
async fn the_sweeper_only_takes_what_nobody_uses() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let a = chat.player().await;
	let group = chat.group(GroupKind::Group, &[&a]).await;
	let (unused, fresh, sent, deleted) = (
		chat.upload(&a, group).await,
		chat.upload(&a, group).await,
		chat.upload(&a, group).await,
		chat.upload(&a, group).await,
	);
	chat.show(&a, group, sent).await;
	let message = chat.show(&a, group, deleted).await;
	chat.delete(message).await;
	for old in [unused, sent, deleted] {
		chat.age(old, Duration::hours(2)).await;
	}
	chat.sweep().await;
	assert!(chat.stored(unused).await.is_none() && chat.row(unused).await.is_none());
	for kept in [fresh, sent, deleted] {
		assert!(chat.stored(kept).await.is_some() && chat.row(kept).await.is_some());
	}
}

#[tokio::test]
async fn erasing_a_player_removes_their_files() {
	let Some(chat) = Chat::with_files().await else {
		return;
	};
	let (a, b) = (chat.player().await, chat.player().await);
	let group = chat.group(GroupKind::Group, &[&a, &b]).await;
	let id = chat.upload(&a, group).await;
	chat.show(&a, group, id).await;
	let kept = chat.upload(&b, group).await;

	let admin = chat.staff(perm::ADMINISTRATOR).await;
	let path = format!("/v1/admin/players/{}/erase", a.uuid());
	let (status, body) = chat
		.call(
			&admin.token,
			Method::POST,
			&path,
			Some(json!({ "confirm": a.uuid() })),
		)
		.await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		chat.download(&b.token, group, id).await.0,
		StatusCode::NOT_FOUND
	);
	let message = chat.history(&b, group).await["messages"][0].clone();
	assert_eq!(message["content"], "Sent a photo");
	assert_eq!(message["attachment"], Value::Null);

	chat.age(id, Duration::hours(2)).await;
	chat.sweep().await;
	assert!(chat.stored(id).await.is_none() && chat.row(id).await.is_none());
	assert!(chat.stored(kept).await.is_some());
}
