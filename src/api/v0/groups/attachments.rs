use std::collections::HashMap;

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	body::{Body, to_bytes},
	extract::{Path, Query, State},
	http::{HeaderValue, StatusCode, header},
	response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use entities::{
	group_message_attachments::{ActiveModel, Column, Model},
	group_messages,
	prelude::*,
	sea_orm_active_enums::MessageAttachmentKind,
};
use futures::{StreamExt, TryStreamExt, stream};
use s3::error::S3Error;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ActiveValue::{NotSet, Set},
	ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
	PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Statement,
	TransactionTrait,
	sea_query::{Expr, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
	api::{
		ApiState, error_response,
		message_privacy::{open, seal},
		v0::{
			account::TokenStaff,
			groups::{
				ChatPlayer, GroupError,
				media::{MAX_UPLOAD_BYTES, MediaError, Shape, parse},
				messages::{load_live_message, note_staff, sendable_chat},
				require_membership,
			},
		},
	},
	utils::encryption::{CipherError, open_file, seal_file},
};

const UPLOAD_TTL: Duration = Duration::hours(1);
/// Keeps the sweeper away from an upload that is being sent as it runs out.
const SWEEP_GRACE: Duration = Duration::minutes(10);
const SWEEP_BATCH: u64 = 500;
const MAX_UNUSED_UPLOADS: u64 = 5;
const MAX_WAVEFORM_VALUES: usize = 64;
const PARALLEL_COPIES: usize = 8;

pub(super) const PLAYER_CACHE: &str = "private, max-age=3600";
pub(crate) const STAFF_CACHE: &str = "private, no-store";

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum AttachmentError {
	#[error("Photos and voice messages are turned off right now.")]
	Off,
	#[error("Photos can be up to 1 MB and voice messages up to 512 KB.")]
	TooBig,
	#[error("You can only send JPEG or PNG photos and Ogg Opus voice messages.")]
	WrongType,
	#[error("That file is damaged.")]
	Damaged,
	#[error("Photos can be up to 1920 pixels wide and high.")]
	Dimensions,
	#[error("Voice messages can be up to 60 seconds long.")]
	TooLong,
	#[error("`waveform` must be up to 64 values from 0 to 255, for voice messages only")]
	Waveform,
	#[error("You're sending files too quickly. Try again in a minute.")]
	TooFast,
	#[error("You've sent too many files today. Try again tomorrow.")]
	DailyLimit,
	#[error("Send the files you already added first.")]
	TooManyUnused,
	#[error("That file isn't available anymore.")]
	Missing,
	#[error("Unable to reach file storage: {0}")]
	Storage(#[from] S3Error),
	#[error("Unable to open a stored file: {0}")]
	Sealed(#[from] CipherError),
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl From<MediaError> for AttachmentError {
	fn from(error: MediaError) -> Self {
		match error {
			MediaError::WrongType => Self::WrongType,
			MediaError::TooBig => Self::TooBig,
			MediaError::Damaged => Self::Damaged,
			MediaError::TooLarge => Self::Dimensions,
			MediaError::TooLong => Self::TooLong,
		}
	}
}

impl IntoResponse for AttachmentError {
	fn into_response(self) -> Response {
		let (status, code) = match &self {
			Self::Off => (StatusCode::FORBIDDEN, "attachments_off"),
			Self::TooBig => (StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_big"),
			Self::WrongType => {
				(StatusCode::UNSUPPORTED_MEDIA_TYPE, "attachment_wrong_type")
			}
			Self::Damaged => (StatusCode::UNPROCESSABLE_ENTITY, "attachment_damaged"),
			Self::Dimensions => {
				(StatusCode::UNPROCESSABLE_ENTITY, "attachment_dimensions")
			}
			Self::TooLong => (StatusCode::UNPROCESSABLE_ENTITY, "attachment_too_long"),
			Self::Waveform => (StatusCode::BAD_REQUEST, "attachment_waveform"),
			Self::TooFast => (StatusCode::TOO_MANY_REQUESTS, "attachment_rate"),
			Self::DailyLimit => (StatusCode::TOO_MANY_REQUESTS, "attachment_daily_limit"),
			Self::TooManyUnused => (StatusCode::CONFLICT, "attachment_too_many_unused"),
			Self::Missing => (StatusCode::NOT_FOUND, "attachment_missing"),
			Self::Storage(_) | Self::Sealed(_) => {
				(StatusCode::SERVICE_UNAVAILABLE, "attachment_unavailable")
			}
			Self::Database(_) => {
				return error_response(StatusCode::INTERNAL_SERVER_ERROR, self);
			}
		};
		let message = if status == StatusCode::SERVICE_UNAVAILABLE {
			error!("chat attachment request failed: {self}");
			"Files aren't available right now. Try again later.".to_owned()
		} else {
			self.to_string()
		};
		let body = serde_json::json!({ "error": code, "message": message });
		(status, Json(body)).into_response()
	}
}

/// A photo or voice message sent with a chat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct MessageAttachment {
	id: Uuid,
	kind: MessageAttachmentKind,
	size_bytes: i32,
	/// Pixels, for photos.
	#[serde(skip_serializing_if = "Option::is_none")]
	width: Option<i32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	height: Option<i32>,
	/// For voice messages.
	#[serde(skip_serializing_if = "Option::is_none")]
	length_ms: Option<i32>,
	/// Up to 64 loudness values from 0 to 255, for voice messages sent with one.
	#[serde(skip_serializing_if = "Option::is_none")]
	waveform: Option<Vec<u8>>,
}

impl MessageAttachment {
	/// What stands in for the text of a message that is only an attachment.
	pub(super) fn generated_text(&self) -> &'static str {
		match self.kind {
			MessageAttachmentKind::Photo => "Sent a photo",
			MessageAttachmentKind::Voice => "Sent a voice message",
		}
	}
}

impl From<Model> for MessageAttachment {
	fn from(row: Model) -> Self {
		Self {
			id: row.id,
			kind: row.kind,
			size_bytes: row.size_bytes,
			width: row.width,
			height: row.height,
			length_ms: row.length_ms,
			waveform: row.waveform,
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UploadQuery {
	/// Voice messages only: up to 64 loudness values from 0 to 255, split by commas.
	waveform: Option<String>,
}

fn upload_doc(op: TransformOperation) -> TransformOperation {
	op.id("uploadGroupAttachment")
		.summary("Upload a photo or voice message for a chat")
		.description(
			"The body is the file itself: a JPEG or PNG photo (1 MB, 1920 pixels a side) \
			 or an Ogg Opus voice message (512 KB, 60 seconds). The type is read from the \
			 file, not from `Content-Type`. Photos lose their metadata, location and \
			 rotation included, so turn the pixels before uploading. Pass the returned \
			 `id` as `attachment_id` when sending a message to the same chat within an \
			 hour. Errors are JSON with an `error` code: `attachments_off`, \
			 `attachment_too_big`, `attachment_wrong_type`, `attachment_damaged`, \
			 `attachment_dimensions`, `attachment_too_long`, `attachment_waveform`, \
			 `attachment_rate`, `attachment_daily_limit`, `attachment_too_many_unused` or \
			 `attachment_unavailable`.",
		)
		.tag("groups")
}

fn download_doc(op: TransformOperation) -> TransformOperation {
	op.id("getGroupAttachment")
		.summary("Download a photo or voice message from a chat")
		.description(
			"Only for members of the chat, and only while the message exists; otherwise \
			 404 `attachment_missing`. Returns 403 `attachments_off` while attachments \
			 are turned off.",
		)
		.tag("groups")
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/{id}/attachments",
			post_with(self::upload, self::upload_doc),
		)
		.api_route(
			"/{id}/attachments/{attachment_id}",
			get_with(self::download, self::download_doc),
		)
}

fn storage_key(id: Uuid) -> String {
	format!("chat/attachments/{}", id.simple())
}

fn require_enabled(state: &ApiState) -> Result<(), AttachmentError> {
	if state.settings.get().chat.attachments_enabled {
		Ok(())
	} else {
		Err(AttachmentError::Off)
	}
}

fn parse_waveform(values: &str) -> Result<Vec<u8>, AttachmentError> {
	let values = values
		.split(',')
		.take(MAX_WAVEFORM_VALUES + 1)
		.map(str::parse)
		.collect::<Result<Vec<u8>, _>>()
		.map_err(|_| AttachmentError::Waveform)?;
	if values.len() > MAX_WAVEFORM_VALUES {
		return Err(AttachmentError::Waveform);
	}
	Ok(values)
}

#[tracing::instrument(level = "debug", skip(state, query, body))]
async fn upload(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	TokenStaff(staff): TokenStaff,
	Path(id): Path<i32>,
	Query(query): Query<UploadQuery>,
	body: Body,
) -> Result<(StatusCode, Json<MessageAttachment>), GroupError> {
	require_enabled(&state)?;
	note_staff(staff);
	sendable_chat(&state, id, player.id).await?;
	if state.attachment_limit.check(player.id).await.is_some() {
		return Err(AttachmentError::TooFast.into());
	}

	let body = to_bytes(body, MAX_UPLOAD_BYTES)
		.await
		.map_err(|_| AttachmentError::TooBig)?;
	let media = parse(&body).map_err(AttachmentError::from)?;
	let waveform = query.waveform.as_deref().map(parse_waveform).transpose()?;
	let (kind, width, height, length_ms) = match media.shape {
		Shape::Photo { .. } if waveform.is_some() => {
			return Err(AttachmentError::Waveform.into());
		}
		Shape::Photo { width, height } => (
			MessageAttachmentKind::Photo,
			Some(width.into()),
			Some(height.into()),
			None,
		),
		Shape::Voice { length_ms } => (
			MessageAttachmentKind::Voice,
			None,
			None,
			Some(length_ms.into()),
		),
	};
	let size_bytes =
		i32::try_from(media.bytes.len()).map_err(|_| AttachmentError::TooBig)?;
	let (file_key, sealed) = seal_file(&media.bytes);

	let txn = state.database.begin().await?;
	require_room(&state, &txn, player.id, size_bytes).await?;
	let attachment = GroupMessageAttachments::insert(ActiveModel {
		id: Set(Uuid::new_v4()),
		group_id: Set(Some(id)),
		uploader_id: Set(Some(player.id)),
		message_id: Set(None),
		report_message_id: Set(None),
		kind: Set(kind),
		content_type: Set(media.content_type.to_owned()),
		size_bytes: Set(size_bytes),
		width: Set(width),
		height: Set(height),
		length_ms: Set(length_ms),
		waveform: Set(waveform),
		file_key: Set(seal(&state, &file_key)),
		created_at: NotSet,
	})
	.exec_with_returning(&txn)
	.await?;
	txn.commit().await?;

	// The row comes first, so the sweeper knows of every file that made it to storage.
	if let Err(error) = state
		.s3_bucket
		.put_object_with_content_type(
			storage_key(attachment.id),
			&sealed,
			"application/octet-stream",
		)
		.await
	{
		GroupMessageAttachments::delete_by_id(attachment.id)
			.exec(&state.database)
			.await?;
		return Err(AttachmentError::from(error).into());
	}
	Ok((StatusCode::CREATED, Json(attachment.into())))
}

async fn require_room(
	state: &ApiState,
	txn: &DatabaseTransaction,
	player_id: i32,
	size_bytes: i32,
) -> Result<(), AttachmentError> {
	// Counts stay right when one player uploads several files at once.
	txn.execute(Statement::from_sql_and_values(
		txn.get_database_backend(),
		"SELECT pg_advisory_xact_lock(hashtext('group_message_attachments'), $1)",
		[player_id.into()],
	))
	.await?;
	let mine = GroupMessageAttachments::find().filter(Column::UploaderId.eq(player_id));
	let unused = mine
		.clone()
		.filter(Column::MessageId.is_null())
		.filter(Column::CreatedAt.gt(Utc::now() - UPLOAD_TTL))
		.count(txn)
		.await?;
	if unused >= MAX_UNUSED_UPLOADS {
		return Err(AttachmentError::TooManyUnused);
	}
	let today = mine
		.filter(Column::CreatedAt.gt(Utc::now() - Duration::days(1)))
		.select_only()
		.column_as(Column::SizeBytes.sum(), "bytes")
		.into_tuple::<Option<i64>>()
		.one(txn)
		.await?
		.flatten()
		.unwrap_or_default();
	if today + i64::from(size_bytes)
		> state.settings.get().chat.max_daily_attachment_bytes
	{
		return Err(AttachmentError::DailyLimit);
	}
	Ok(())
}

/// What `player_id` may still send to this chat.
fn sendable(attachment_id: Uuid, group_id: i32, player_id: i32) -> Condition {
	Condition::all()
		.add(Column::Id.eq(attachment_id))
		.add(Column::GroupId.eq(group_id))
		.add(Column::UploaderId.eq(player_id))
		.add(Column::MessageId.is_null())
		.add(Column::CreatedAt.gt(Utc::now() - UPLOAD_TTL))
}

pub(super) async fn find_sendable(
	state: &ApiState,
	attachment_id: Uuid,
	group_id: i32,
	player_id: i32,
) -> Result<MessageAttachment, AttachmentError> {
	require_enabled(state)?;
	GroupMessageAttachments::find()
		.filter(sendable(attachment_id, group_id, player_id))
		.one(&state.database)
		.await?
		.map(MessageAttachment::from)
		.ok_or(AttachmentError::Missing)
}

/// Ties the attachment to its message, unless another send got to it first.
pub(super) async fn attach(
	txn: &DatabaseTransaction,
	attachment: &MessageAttachment,
	message: &group_messages::Model,
) -> Result<(), AttachmentError> {
	let attached = GroupMessageAttachments::update_many()
		.col_expr(Column::MessageId, Expr::value(message.id))
		.filter(sendable(attachment.id, message.group_id, message.sender_id))
		.exec(txn)
		.await?;
	if attached.rows_affected == 0 {
		return Err(AttachmentError::Missing);
	}
	Ok(())
}

/// Attachments by what `owner` points at: a message or a reported message.
async fn load_by(
	db: &impl ConnectionTrait,
	owner: Column,
	ids: Vec<i64>,
) -> Result<HashMap<i64, MessageAttachment>, DbErr> {
	Ok(GroupMessageAttachments::find()
		.filter(owner.into_expr().eq(PgFunc::any(ids)))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.message_id.or(row.report_message_id)?, row.into())))
		.collect())
}

pub(super) async fn load_attachments(
	db: &impl ConnectionTrait,
	message_ids: Vec<i64>,
) -> Result<HashMap<i64, MessageAttachment>, DbErr> {
	load_by(db, Column::MessageId, message_ids).await
}

pub(crate) async fn load_report_attachments(
	db: &impl ConnectionTrait,
	report_message_ids: Vec<i64>,
) -> Result<HashMap<i64, MessageAttachment>, DbErr> {
	load_by(db, Column::ReportMessageId, report_message_ids).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn download(
	State(state): State<ApiState>,
	ChatPlayer { player, .. }: ChatPlayer,
	Path((id, attachment_id)): Path<(i32, Uuid)>,
) -> Result<Response, GroupError> {
	require_enabled(&state)?;
	require_membership(&state, id, player.id).await?;
	let attachment = GroupMessageAttachments::find_by_id(attachment_id)
		.one(&state.database)
		.await?
		.ok_or(AttachmentError::Missing)?;
	let message_id = attachment.message_id.ok_or(AttachmentError::Missing)?;
	match load_live_message(&state, id, message_id).await {
		Err(GroupError::MessageMissing) => return Err(AttachmentError::Missing.into()),
		checked => checked?,
	};
	Ok(serve(&state, attachment, PLAYER_CACHE).await?)
}

pub(crate) async fn serve(
	state: &ApiState,
	attachment: Model,
	cache: &'static str,
) -> Result<Response, AttachmentError> {
	let stored = match state.s3_bucket.get_object(storage_key(attachment.id)).await {
		Err(S3Error::HttpFailWithBody(404, _)) => return Err(AttachmentError::Missing),
		stored => stored?,
	};
	let bytes = open_file(&open(state, &attachment.file_key), stored.as_slice())?;
	let content_type = HeaderValue::from_str(&attachment.content_type)
		.map_err(|_| AttachmentError::WrongType)?;
	let mut response = bytes.into_response();
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_TYPE, content_type);
	headers.insert(
		header::X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static("nosniff"),
	);
	headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
	headers.insert(
		header::CONTENT_SECURITY_POLICY,
		HeaderValue::from_static("default-src 'none'; sandbox"),
	);
	Ok(response)
}

/// Copies the files of these messages and returns each copy's id by message. A copy belongs to
/// nothing, and gets swept, until [`keep_for_report`].
pub(crate) async fn copy_for_report(
	state: &ApiState,
	message_ids: Vec<i64>,
) -> Result<HashMap<i64, Uuid>, AttachmentError> {
	let copies = GroupMessageAttachments::find()
		.filter(Column::MessageId.into_expr().eq(PgFunc::any(message_ids)))
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.message_id?, Uuid::new_v4(), row)))
		.collect::<Vec<_>>();
	if copies.is_empty() {
		return Ok(HashMap::new());
	}
	GroupMessageAttachments::insert_many(copies.iter().cloned().map(|(_, id, row)| {
		ActiveModel {
			id: Set(id),
			group_id: Set(None),
			uploader_id: Set(None),
			message_id: Set(None),
			report_message_id: Set(None),
			created_at: NotSet,
			..row.into()
		}
		.reset_all()
	}))
	.exec_without_returning(&state.database)
	.await?;
	stream::iter(copies)
		.map(async |(message_id, copy, row)| {
			let copied = state
				.s3_bucket
				.copy_object_internal(storage_key(row.id), storage_key(copy))
				.await;
			match copied {
				Ok(_) => Ok(Some((message_id, copy))),
				Err(S3Error::HttpFailWithBody(404, _)) => Ok(None),
				Err(error) => Err(error.into()),
			}
		})
		.buffer_unordered(PARALLEL_COPIES)
		.try_filter_map(async |copied| Ok(copied))
		.try_collect()
		.await
}

pub(crate) async fn keep_for_report(
	txn: &DatabaseTransaction,
	copy: Uuid,
	report_message_id: i64,
) -> Result<(), DbErr> {
	GroupMessageAttachments::update_many()
		.col_expr(Column::ReportMessageId, Expr::value(report_message_id))
		.filter(Column::Id.eq(copy))
		.exec(txn)
		.await?;
	Ok(())
}

/// Deletes the files nothing uses anymore, and those of messages deleted before `cutoff`. A row
/// stays until its file is gone, so a failed delete is tried again on the next run.
pub(super) async fn sweep(
	state: &ApiState,
	cutoff: DateTime<FixedOffset>,
) -> Result<(), DbErr> {
	let deleted = GroupMessages::find()
		.select_only()
		.column(group_messages::Column::Id)
		.filter(group_messages::Column::DeletedAt.lt(cutoff))
		.into_query();
	let expired = GroupMessageAttachments::find()
		.select_only()
		.column(Column::Id)
		.filter(
			Condition::any()
				.add(
					Column::MessageId
						.is_null()
						.and(Column::ReportMessageId.is_null())
						.and(Column::CreatedAt.lt(Utc::now() - UPLOAD_TTL - SWEEP_GRACE)),
				)
				.add(Column::MessageId.in_subquery(deleted)),
		)
		.order_by_asc(Column::Id)
		.limit(SWEEP_BATCH);
	let mut after = Uuid::nil();
	loop {
		let ids = expired
			.clone()
			.filter(Column::Id.gt(after))
			.into_tuple::<Uuid>()
			.all(&state.database)
			.await?;
		let Some(&last) = ids.last() else {
			return Ok(());
		};
		after = last;
		let mut gone = Vec::with_capacity(ids.len());
		for id in ids {
			match state.s3_bucket.delete_object(storage_key(id)).await {
				Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => gone.push(id),
				Err(error) => warn!(%id, "Unable to delete a chat attachment: {error}"),
			}
		}
		GroupMessageAttachments::delete_many()
			.filter(Column::Id.into_expr().eq(PgFunc::any(gone)))
			.exec(&state.database)
			.await?;
	}
}

#[cfg(test)]
mod tests {
	use super::parse_waveform;

	#[test]
	fn waveforms_are_short_lists_of_bytes() {
		assert_eq!(parse_waveform("0,40,255").ok(), Some(vec![0, 40, 255]));
		assert!(parse_waveform(&["1"; 64].join(",")).is_ok());
		for refused in ["", "256", "-1", "1,,2", "x", &["1"; 65].join(",")] {
			assert!(parse_waveform(refused).is_err(), "{refused}");
		}
	}
}
