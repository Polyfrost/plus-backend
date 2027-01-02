use std::{slice, time::Duration};

use aide::{
	OperationInput,
	generate::GenContext,
	openapi::{MediaType, Operation, ReferenceOr, RequestBody, SchemaObject},
	transform::TransformOperation
};
use axum::{
	Json,
	body::Bytes,
	extract::{FromRequest, Multipart, Path, Request, State, multipart::MultipartError},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAttachmentKind, SupportAttachmentStorage},
	support_attachments,
	support_macro_images,
	support_messages,
	support_tickets,
	support_uploads
};
use s3::{Bucket, error::S3Error};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set
};
use serde::Serialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		attachments::{STAFF_UPLOADS, clean_name, remove_objects, stored_key},
		cards::CardFile,
		staff::{
			TicketPath,
			access::{Need, NoteGate, StaffGate},
			attachments::image_type
		},
		sweepers,
		tickets
	}
};

pub(super) const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
// Discord takes at most 10 files and 25 MiB in one message.
pub(super) const MAX_IMAGES: usize = 10;
const MAX_REPLY_BYTES: i64 = 24 * 1024 * 1024;
pub(super) const BODY_LIMIT: usize = MAX_IMAGE_BYTES + 256 * 1024;
const UPLOAD_TTL: Duration = Duration::from_secs(60 * 60);

pub(super) struct ImageUpload(Multipart);

impl<S: Send + Sync> FromRequest<S> for ImageUpload {
	type Rejection = SupportError;

	async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
		Multipart::from_request(req, state)
			.await
			.map(Self)
			.map_err(|_| SupportError::invalid("Send the image as multipart/form-data"))
	}
}

pub(super) struct ReceivedImage {
	pub(super) file_name: String,
	pub(super) content_type: &'static str,
	pub(super) bytes: Bytes
}

impl ImageUpload {
	pub(super) async fn read(mut self) -> SupportResult<ReceivedImage> {
		let mut file = None;
		while let Some(field) = self.0.next_field().await.map_err(bad_form)? {
			if field.name() == Some("file") {
				let name = field.file_name().map(str::to_owned);
				file = Some((name, field.bytes().await.map_err(bad_form)?));
				break;
			}
		}
		let (name, bytes) =
			file.ok_or_else(|| SupportError::invalid("Put the image in the file field"))?;
		if bytes.is_empty() {
			return Err(SupportError::invalid("The image is empty"));
		}
		if bytes.len() > MAX_IMAGE_BYTES {
			return Err(SupportError::unprocessable(
				"too_big",
				"Images can be at most 8 MB"
			));
		}
		let content_type = image_type(&bytes).ok_or_else(|| {
			SupportError::unprocessable(
				"wrong_type",
				"Only PNG, JPEG, GIF and WebP images can be sent"
			)
		})?;
		Ok(ReceivedImage {
			file_name: named(name.as_deref(), extension_for(content_type)),
			content_type,
			bytes
		})
	}
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct ImageForm {
	#[schemars(with = "String")]
	file: String
}

impl OperationInput for ImageUpload {
	fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
		operation.request_body = Some(ReferenceOr::Item(RequestBody {
			description: Some("One image in the `file` field".into()),
			content: [("multipart/form-data".into(), MediaType {
				schema: Some(SchemaObject {
					json_schema: ctx.schema.subschema_for::<ImageForm>(),
					example: None,
					external_docs: None
				}),
				..Default::default()
			})]
			.into_iter()
			.collect(),
			required: true,
			extensions: Default::default()
		}));
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct UploadedImage {
	id: Uuid,
	file_name: String,
	content_type: String,
	size_bytes: i64,
	expires_at: DateTime<FixedOffset>
}

pub(super) fn upload_doc(op: TransformOperation) -> TransformOperation {
	op.id("uploadSupportStaffImage")
		.summary("Upload an image for a team message")
		.description(
			"Send one PNG, JPEG, GIF or WebP image of up to 8 MB in the `file` field of \
			 a multipart form, then pass its `id` in `image_ids` when posting the reply, \
			 note or whisper on the same ticket within an hour (`expires_at`). The type \
			 comes from the file's bytes, and `file_name` gets the matching extension. \
			 `422 wrong_type` for anything else, `422 too_big` over 8 MB, `413` when the \
			 body is far over. Requires `MANAGE_SUPPORT`, or `SUPPORT_DEV` on the \
			 ticket."
		)
		.tag("support")
}

fn bad_form(_: MultipartError) -> SupportError {
	SupportError::invalid("The image upload didn't come through. Try again.")
}

fn extension_for(content_type: &str) -> &'static str {
	match content_type {
		"image/png" => "png",
		"image/jpeg" => "jpg",
		"image/gif" => "gif",
		_ => "webp"
	}
}

fn named(name: Option<&str>, extension: &str) -> String {
	let name = clean_name(name.unwrap_or_default());
	let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem).trim();
	let stem = if stem.is_empty() || stem == "file" {
		"image"
	} else {
		stem
	};
	format!("{stem}.{extension}")
}

fn upload_key(ticket_id: Uuid, id: Uuid) -> String {
	format!("{STAFF_UPLOADS}{}/{}", ticket_id.simple(), id.simple())
}

fn image_missing() -> SupportError {
	SupportError::unprocessable(
		"image_missing",
		"An image expired or wasn't uploaded to this ticket. Upload it again."
	)
}

pub(super) async fn upload(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<TicketPath>,
	upload: ImageUpload
) -> SupportResult<(StatusCode, Json<UploadedImage>)> {
	let db = &state.database;
	let ticket = tickets::by_id(db, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Note).await?;
	let ReceivedImage {
		file_name,
		content_type,
		bytes
	} = upload.read().await?;
	let id = Uuid::now_v7();
	let key = upload_key(ticket.id, id);
	state
		.s3_bucket
		.put_object_with_content_type(&key, &bytes, content_type)
		.await?;
	let now = Utc::now().fixed_offset();
	let size_bytes = bytes.len() as i64;
	SupportUploads::insert(support_uploads::ActiveModel {
		id: Set(id),
		contact_id: Set(ticket.contact_id),
		kind: Set(SupportAttachmentKind::Screenshot),
		file_name: Set(file_name.clone()),
		content_type: Set(content_type.to_owned()),
		size_bytes: Set(size_bytes),
		redaction_version: Set(None),
		s3_key: Set(key),
		created_at: Set(now)
	})
	.exec_without_returning(db)
	.await?;
	Ok((
		StatusCode::CREATED,
		Json(UploadedImage {
			id,
			file_name,
			content_type: content_type.to_owned(),
			size_bytes,
			expires_at: now + TimeDelta::from_std(UPLOAD_TTL).unwrap_or_default()
		})
	))
}

pub(super) fn check_ids(ids: &[Uuid]) -> SupportResult<Vec<Uuid>> {
	let mut unique = Vec::new();
	for id in ids {
		if !unique.contains(id) {
			unique.push(*id);
		}
	}
	if unique.len() > MAX_IMAGES {
		return Err(SupportError::unprocessable(
			"too_many_images",
			format!("A message can carry at most {MAX_IMAGES} images")
		));
	}
	Ok(unique)
}

pub(super) fn fits_a_reply(sizes: impl Iterator<Item = i64>) -> bool {
	sizes.sum::<i64>() <= MAX_REPLY_BYTES
}

pub(super) async fn attach(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	ticket: &support_tickets::Model,
	message: &support_messages::Model,
	ids: &[Uuid]
) -> SupportResult<Vec<support_attachments::Model>> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	let expired = Utc::now() - TimeDelta::from_std(UPLOAD_TTL).unwrap_or_default();
	let mut uploads = Vec::new();
	for id in ids {
		let upload = SupportUploads::find_by_id(*id)
			.filter(support_uploads::Column::ContactId.eq(ticket.contact_id))
			.filter(support_uploads::Column::S3Key.eq(upload_key(ticket.id, *id)))
			.filter(support_uploads::Column::CreatedAt.gt(expired))
			.one(db)
			.await?
			.ok_or_else(image_missing)?;
		uploads.push(upload);
	}
	if !message.internal && !fits_a_reply(uploads.iter().map(|upload| upload.size_bytes)) {
		return Err(SupportError::unprocessable(
			"images_too_big",
			"The images in one reply can be at most 24 MB together"
		));
	}
	let mut written = Vec::new();
	let mut rows = Vec::new();
	for upload in uploads {
		match attach_one(db, bucket, message, upload, &mut written).await {
			Ok(row) => rows.push(row),
			Err(error) => {
				remove_objects(bucket, &written).await;
				return Err(error);
			}
		}
	}
	Ok(rows)
}

async fn attach_one(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	message: &support_messages::Model,
	upload: support_uploads::Model,
	written: &mut Vec<String>
) -> SupportResult<support_attachments::Model> {
	if SupportUploads::delete_by_id(upload.id)
		.exec(db)
		.await?
		.rows_affected
		== 0
	{
		return Err(image_missing());
	}
	sweepers::queue_purges(db, slice::from_ref(&upload.s3_key)).await?;
	let bytes = match bucket.get_object(&upload.s3_key).await {
		Ok(response) if response.status_code() == 200 => response.to_vec(),
		Ok(_) | Err(S3Error::HttpFailWithBody(404, _)) => return Err(image_missing()),
		Err(error) => return Err(error.into())
	};
	let content_type = image_type(&bytes).ok_or_else(image_missing)?;
	store(
		db,
		bucket,
		message,
		upload.file_name,
		content_type,
		&bytes,
		written
	)
	.await
}

async fn store(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	message: &support_messages::Model,
	file_name: String,
	content_type: &str,
	bytes: &[u8],
	written: &mut Vec<String>
) -> SupportResult<support_attachments::Model> {
	let attachment_id = Uuid::now_v7();
	let key = stored_key(message.ticket_id, attachment_id);
	bucket
		.put_object_with_content_type(&key, bytes, content_type)
		.await?;
	written.push(key.clone());
	Ok(SupportAttachments::insert(support_attachments::ActiveModel {
		id: Set(attachment_id),
		message_id: Set(message.id),
		kind: Set(SupportAttachmentKind::Screenshot),
		storage: Set(SupportAttachmentStorage::Stored),
		s3_key: Set(Some(key)),
		file_name: Set(file_name),
		content_type: Set(content_type.to_owned()),
		size_bytes: Set(bytes.len() as i64),
		redacted: Set(false),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	})
	.exec_with_returning(db)
	.await?)
}

pub(in crate::api::support) async fn macro_images(
	db: &impl ConnectionTrait,
	macro_ids: impl IntoIterator<Item = Uuid>
) -> Result<Vec<support_macro_images::Model>, DbErr> {
	SupportMacroImages::find()
		.filter(support_macro_images::Column::MacroId.is_in(macro_ids))
		.order_by_asc(support_macro_images::Column::CreatedAt)
		.order_by_asc(support_macro_images::Column::Id)
		.all(db)
		.await
}

/// Copies a macro's images onto a message. An image storage can't give us is
/// left out, so the text still goes. `written` gets the keys to remove if the
/// transaction doesn't commit.
pub(in crate::api::support) async fn attach_macro(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	message: &support_messages::Model,
	macro_id: Uuid,
	written: &mut Vec<String>
) -> SupportResult<Vec<support_attachments::Model>> {
	let mut rows = Vec::new();
	for image in macro_images(db, [macro_id]).await? {
		let image_id = image.id;
		match copy_macro_image(db, bucket, message, image, written).await {
			Ok(row) => rows.push(row),
			Err(SupportError::Storage(error)) => {
				tracing::warn!(%macro_id, %image_id, %error, "couldn't send a macro's image");
			}
			Err(error) => return Err(error)
		}
	}
	Ok(rows)
}

async fn copy_macro_image(
	db: &impl ConnectionTrait,
	bucket: &Bucket,
	message: &support_messages::Model,
	image: support_macro_images::Model,
	written: &mut Vec<String>
) -> SupportResult<support_attachments::Model> {
	let object = bucket.get_object(&image.s3_key).await?;
	store(
		db,
		bucket,
		message,
		image.file_name,
		&image.content_type,
		object.as_slice(),
		written
	)
	.await
}

pub(in crate::api::support) fn card_files(
	rows: &[support_attachments::Model]
) -> Vec<CardFile> {
	rows.iter()
		.enumerate()
		.map(|(index, row)| CardFile {
			id: row.id,
			name: format!("image-{}.{}", index + 1, extension_for(&row.content_type))
		})
		.collect()
}

#[cfg(test)]
pub(in crate::api::support) mod tests {
	use std::{
		collections::HashMap,
		sync::{Arc, Mutex}
	};

	use axum::{
		Router,
		body::Bytes,
		extract::{DefaultBodyLimit, State},
		http::{Method, StatusCode, Uri}
	};
	use s3::{Bucket, Region, creds::Credentials};
	use tokio::net::TcpListener;
	use uuid::Uuid;

	use super::{MAX_IMAGE_BYTES, check_ids, fits_a_reply};

	type Objects = Arc<Mutex<HashMap<String, Bytes>>>;

	pub(in crate::api::support) struct Storage {
		pub(in crate::api::support) bucket: Box<Bucket>,
		objects: Objects
	}

	impl Storage {
		pub(in crate::api::support) async fn open() -> Self {
			let objects = Objects::default();
			let app = Router::new()
				.fallback(answer)
				.layer(DefaultBodyLimit::disable())
				.with_state(objects.clone());
			let listener = TcpListener::bind("127.0.0.1:0").await.expect("test step");
			let address = listener.local_addr().expect("test step");
			tokio::spawn(async move { axum::serve(listener, app).await });
			let bucket = Bucket::new(
				"test",
				Region::Custom {
					region: "test".to_owned(),
					endpoint: format!("http://{address}")
				},
				Credentials::anonymous().expect("test step")
			)
			.expect("test step")
			.with_path_style();
			Self { bucket, objects }
		}

		pub(in crate::api::support) fn keys(&self) -> Vec<String> {
			let objects = self.objects.lock().expect("test step");
			objects
				.keys()
				.map(|path| path.trim_start_matches("/test/").to_owned())
				.collect()
		}
	}

	async fn answer(
		State(objects): State<Objects>,
		method: Method,
		uri: Uri,
		body: Bytes
	) -> (StatusCode, Bytes) {
		let mut objects = objects.lock().expect("test step");
		let key = uri.path().to_owned();
		if method == Method::PUT {
			objects.insert(key, body);
		} else if method == Method::DELETE {
			objects.remove(&key);
		} else {
			return objects
				.get(&key)
				.map_or((StatusCode::NOT_FOUND, Bytes::new()), |found| {
					(StatusCode::OK, found.clone())
				});
		}
		(StatusCode::OK, Bytes::new())
	}

	#[test]
	fn a_message_takes_as_many_images_as_discord() {
		let ids: Vec<Uuid> = (0..11).map(|_| Uuid::new_v4()).collect();
		assert_eq!(check_ids(&ids[..10]).expect("10 fit"), ids[..10]);
		assert!(check_ids(&ids).is_err());
	}

	#[test]
	fn a_reply_stays_under_what_discord_takes() {
		let largest = MAX_IMAGE_BYTES as i64;
		assert!(fits_a_reply([largest; 3].into_iter()));
		assert!(!fits_a_reply([largest, largest, largest, 1].into_iter()));
	}
}
