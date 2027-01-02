use std::{collections::HashMap, slice};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::Response
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportResolution, SupportRuleMode},
	support_macro_images,
	support_macros,
	support_rules,
	support_tickets
};
use s3::{Bucket, error::S3Error};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	prelude::DateTimeWithTimeZone,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		support::{
			SupportError,
			SupportResult,
			attachments::remove_objects,
			contacts,
			macros::{self, MacroActions, STALE_DAYS},
			settings::SupportSettings,
			staff::{
				access::{ManageGate, Need, StaffGate, SupportStaff},
				attachments::{file_response, image_type},
				images::{
					ImageUpload,
					MAX_IMAGES,
					ReceivedImage,
					fits_a_reply,
					macro_images
				},
				rules::may_auto,
				views::{open_json, user_names}
			},
			sweepers
		}
	},
	utils::encryption::MessageCipher
};

pub(in crate::api) type LibraryGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;

const MAX_NAME_CHARS: usize = 100;
const MAX_URL_CHARS: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct IdPath {
	pub(super) id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ImagePath {
	id: Uuid,
	image_id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MacroImage {
	id: Uuid,
	file_name: String,
	content_type: String,
	size_bytes: i64
}

impl From<support_macro_images::Model> for MacroImage {
	fn from(row: support_macro_images::Model) -> Self {
		Self {
			id: row.id,
			file_name: row.file_name,
			content_type: row.content_type,
			size_bytes: row.size_bytes
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MacroView {
	id: Uuid,
	name: String,
	body: String,
	category: Option<String>,
	actions: MacroActions,
	resolves: bool,
	resolves_as: Option<SupportResolution>,
	triage: bool,
	kb_url: Option<String>,
	owner_id: Option<i32>,
	owner_name: Option<String>,
	reviewed_at: Option<DateTimeWithTimeZone>,
	reviewed_by: Option<i32>,
	reviewed_by_name: Option<String>,
	stale: bool,
	created_by: Option<i32>,
	updated_at: DateTimeWithTimeZone,
	uses: i32,
	images: Vec<MacroImage>
}

async fn views(
	db: &impl ConnectionTrait,
	rows: Vec<support_macros::Model>
) -> Result<Vec<MacroView>, DbErr> {
	let people: Vec<i32> = rows
		.iter()
		.flat_map(|row| [row.owner_id, row.reviewed_by])
		.flatten()
		.collect();
	let names = user_names(db, people).await?;
	let mut images: HashMap<Uuid, Vec<MacroImage>> = HashMap::new();
	for image in macro_images(db, rows.iter().map(|row| row.id)).await? {
		images.entry(image.macro_id).or_default().push(image.into());
	}
	Ok(rows
		.into_iter()
		.map(|row| {
			let images = images.remove(&row.id).unwrap_or_default();
			view(row, &names, images)
		})
		.collect())
}

async fn one_view(
	db: &impl ConnectionTrait,
	found: support_macros::Model
) -> Result<MacroView, DbErr> {
	let names = user_names(
		db,
		[found.owner_id, found.reviewed_by].into_iter().flatten()
	)
	.await?;
	let images = macro_images(db, [found.id]).await?;
	Ok(view(
		found,
		&names,
		images.into_iter().map(MacroImage::from).collect()
	))
}

fn view(
	found: support_macros::Model,
	names: &HashMap<i32, String>,
	images: Vec<MacroImage>
) -> MacroView {
	let stale_before = Utc::now() - TimeDelta::days(STALE_DAYS);
	let actions = MacroActions::read(&found.actions);
	MacroView {
		resolves: actions.resolution.is_some(),
		resolves_as: actions.resolution,
		owner_name: found.owner_id.and_then(|id| names.get(&id).cloned()),
		reviewed_by_name: found.reviewed_by.and_then(|id| names.get(&id).cloned()),
		stale: found
			.reviewed_at
			.is_none_or(|reviewed| reviewed.with_timezone(&Utc) < stale_before),
		actions,
		id: found.id,
		name: found.name,
		body: found.body,
		category: found.category,
		triage: found.triage,
		kb_url: found.kb_url,
		owner_id: found.owner_id,
		reviewed_at: found.reviewed_at,
		reviewed_by: found.reviewed_by,
		created_by: found.created_by,
		updated_at: found.updated_at,
		uses: found.uses,
		images
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacroListQuery {
	q: Option<String>,
	category: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct NewMacro {
	name: String,
	body: String,
	category: Option<String>,
	#[serde(default)]
	actions: MacroActions,
	#[serde(default)]
	triage: bool,
	kb_url: Option<String>,
	owner_id: Option<i32>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MacroUpdate {
	name: Option<String>,
	body: Option<String>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	category: Option<Option<String>>,
	actions: Option<MacroActions>,
	triage: Option<bool>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	kb_url: Option<Option<String>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	owner_id: Option<Option<i32>>,
	#[serde(default)]
	reviewed: bool
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RenderQuery {
	ticket_id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Rendered {
	content: String
}

fn check_name(name: &str) -> SupportResult<String> {
	let name = name.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
		return Err(SupportError::invalid(format!(
			"name must be 1 to {MAX_NAME_CHARS} characters"
		)));
	}
	Ok(name.to_owned())
}

fn check_body(body: &str, settings: &SupportSettings) -> SupportResult<()> {
	let max = settings.limits.max_message_chars;
	if body.trim().is_empty() || body.chars().count() > max {
		return Err(SupportError::invalid(format!(
			"body must be 1 to {max} characters"
		)));
	}
	macros::check_template(body).map_err(SupportError::invalid)
}

fn check_category(
	category: Option<String>,
	settings: &SupportSettings
) -> SupportResult<Option<String>> {
	match category.map(|category| category.trim().to_owned()) {
		Some(category) if category.is_empty() => Ok(None),
		Some(category) if !settings.has_category(&category) => Err(
			SupportError::invalid(format!("Unknown category {category}"))
		),
		other => Ok(other)
	}
}

fn check_link(link: Option<String>) -> SupportResult<Option<String>> {
	match link.map(|link| link.trim().to_owned()) {
		Some(link) if link.is_empty() => Ok(None),
		Some(link)
			if !link.starts_with("https://") || link.chars().count() > MAX_URL_CHARS =>
			Err(SupportError::invalid("kb_url must be an https link")),
		other => Ok(other)
	}
}

async fn check_owner(db: &impl ConnectionTrait, owner: Option<i32>) -> SupportResult<()> {
	if let Some(id) = owner
		&& User::find_by_id(id).one(db).await?.is_none()
	{
		return Err(SupportError::invalid("owner_id isn't a known user"));
	}
	Ok(())
}

async fn guard_auto_rules(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	macro_id: Uuid
) -> SupportResult<()> {
	if may_auto(staff) {
		return Ok(());
	}
	let sending = SupportRules::find()
		.filter(support_rules::Column::MacroId.eq(macro_id))
		.filter(support_rules::Column::Mode.eq(SupportRuleMode::AutoReply))
		.count(db)
		.await?;
	if sending > 0 {
		return Err(SupportError::Forbidden(
			"An automatic rule sends this macro, so changing it needs \
			 MANAGE_SUPPORT_RULES"
		));
	}
	Ok(())
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportMacros")
		.summary("Macros, for the picker and the editor")
		.description(
			"`q` searches names, `category` keeps one category (macros with no category \
			 always show). `stale` marks macros not reviewed in 90 days. `resolves` is \
			 true when sending the macro with its actions resolves the ticket, and \
			 `resolves_as` names the resolution. An `auto_reply` rule that sends the \
			 macro uses its own `set` instead of these actions. Requires \
			 `VIEW_SUPPORT`. An `auto_reply` rule sends the macro's `images` with the \
			 text, in this order. To send them in a staff reply, upload them to the \
			 ticket."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Query(query): Query<MacroListQuery>
) -> SupportResult<Json<Vec<MacroView>>> {
	let mut select = SupportMacros::find().order_by_asc(support_macros::Column::Name);
	if let Some(text) = query
		.q
		.map(|text| text.trim().to_lowercase())
		.filter(|text| !text.is_empty())
	{
		select = select.filter(Expr::cust_with_values(
			"lower(support_macros.name) LIKE $1",
			[format!("%{}%", text.replace(['%', '_'], ""))]
		));
	}
	if let Some(category) = query.category.filter(|category| !category.is_empty()) {
		select = select.filter(
			support_macros::Column::Category
				.eq(category)
				.or(support_macros::Column::Category.is_null())
		);
	}
	let rows = select.all(&state.database).await?;
	Ok(Json(views(&state.database, rows).await?))
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportMacro")
		.summary("One macro")
		.description(
			"`resolves` and `resolves_as` say whether sending the macro with its \
			 actions resolves the ticket and as what. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Path(path): Path<IdPath>
) -> SupportResult<Json<MacroView>> {
	let found = SupportMacros::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	Ok(Json(one_view(&state.database, found).await?))
}

pub(super) fn post_doc(op: TransformOperation) -> TransformOperation {
	op.id("createSupportMacro")
		.summary("Add a macro")
		.description(
			"`body` takes `{{player}}`, `{{ticket}}` and `{{os}}` blocks. An `{{os}}` \
			 block holds variants headed `{{windows}}`, `{{macos}}`, `{{linux}}`, \
			 `{{oneclient}}`, `{{vanilla}}` or a pair such as `{{windows oneclient}}`, \
			 and ends with `{{/os}}`. `actions` takes `status`, `resolution`, \
			 `resolution_detail`, `tags` and `requests`; a resolution resolves the \
			 ticket when the macro is sent. Requires `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn post(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Json(body): Json<NewMacro>
) -> SupportResult<(StatusCode, Json<MacroView>)> {
	let settings = state.settings.get();
	let name = check_name(&body.name)?;
	check_body(&body.body, &settings.support)?;
	let category = check_category(body.category, &settings.support)?;
	let kb_url = check_link(body.kb_url)?;
	body.actions.check().map_err(SupportError::invalid)?;
	check_owner(&state.database, body.owner_id).await?;
	let now = Utc::now().fixed_offset();
	let created = SupportMacros::insert(support_macros::ActiveModel {
		id: Set(Uuid::now_v7()),
		name: Set(name),
		body: Set(body.body),
		category: Set(category),
		actions: Set(json!(body.actions)),
		triage: Set(body.triage),
		kb_url: Set(kb_url),
		owner_id: Set(body.owner_id),
		reviewed_at: Set(Some(now)),
		reviewed_by: Set(Some(staff.user.id)),
		created_by: Set(Some(staff.user.id)),
		updated_at: Set(now),
		uses: Set(0)
	})
	.exec_with_returning(&state.database)
	.await?;
	Ok((
		StatusCode::CREATED,
		Json(one_view(&state.database, created).await?)
	))
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("updateSupportMacro")
		.summary("Change a macro")
		.description(
			"Send only the fields that change. `category`, `kb_url` and `owner_id` take \
			 null to clear. `reviewed: true` marks the macro as reviewed now, which \
			 clears `stale`. Requires `MANAGE_SUPPORT`, and `MANAGE_SUPPORT_RULES` when \
			 an `auto_reply` rule sends the macro."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	Json(body): Json<MacroUpdate>
) -> SupportResult<Json<MacroView>> {
	let settings = state.settings.get();
	let found = SupportMacros::find_by_id(path.id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	guard_auto_rules(&state.database, &staff, found.id).await?;
	let now = Utc::now().fixed_offset();
	let mut active: support_macros::ActiveModel = found.into();
	if let Some(name) = &body.name {
		active.name = Set(check_name(name)?);
	}
	if let Some(text) = body.body {
		check_body(&text, &settings.support)?;
		active.body = Set(text);
	}
	if let Some(category) = body.category {
		active.category = Set(check_category(category, &settings.support)?);
	}
	if let Some(actions) = body.actions {
		actions.check().map_err(SupportError::invalid)?;
		active.actions = Set(json!(actions));
	}
	if let Some(triage) = body.triage {
		active.triage = Set(triage);
	}
	if let Some(link) = body.kb_url {
		active.kb_url = Set(check_link(link)?);
	}
	if let Some(owner) = body.owner_id {
		check_owner(&state.database, owner).await?;
		active.owner_id = Set(owner);
	}
	if body.reviewed {
		active.reviewed_at = Set(Some(now));
		active.reviewed_by = Set(Some(staff.user.id));
	}
	active.updated_at = Set(now);
	let updated = active.update(&state.database).await?;
	Ok(Json(one_view(&state.database, updated).await?))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportMacro")
		.summary("Delete a macro")
		.description(
			"Its images go with it. Rules that sent it keep working and only set their \
			 fields. Requires `MANAGE_SUPPORT`, and `MANAGE_SUPPORT_RULES` when an \
			 `auto_reply` rule sends the macro."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>
) -> SupportResult<StatusCode> {
	guard_auto_rules(&state.database, &staff, path.id).await?;
	remove_macro(&state.database, path.id).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn locked(
	db: &impl ConnectionTrait,
	macro_id: Uuid
) -> SupportResult<support_macros::Model> {
	SupportMacros::find_by_id(macro_id)
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

async fn touch(
	db: &impl ConnectionTrait,
	found: support_macros::Model
) -> Result<(), DbErr> {
	let mut active: support_macros::ActiveModel = found.into();
	active.updated_at = Set(Utc::now().fixed_offset());
	active.update(db).await?;
	Ok(())
}

async fn remove_macro(db: &DatabaseConnection, macro_id: Uuid) -> SupportResult<()> {
	let txn = db.begin().await?;
	let found = locked(&txn, macro_id).await?;
	let keys: Vec<String> = macro_images(&txn, [found.id])
		.await?
		.into_iter()
		.map(|image| image.s3_key)
		.collect();
	sweepers::queue_purges(&txn, &keys).await?;
	SupportMacros::delete_by_id(found.id).exec(&txn).await?;
	txn.commit().await?;
	Ok(())
}

pub(super) fn add_image_doc(op: TransformOperation) -> TransformOperation {
	op.id("addSupportMacroImage")
		.summary("Add an image to a macro")
		.description(
			"Send one PNG, JPEG, GIF or WebP image of up to 8 MB in the `file` field of \
			 a multipart form. It goes after the macro's other images. A macro holds up \
			 to 10 images (`422 too_many_images`) and 24 MB together (`422 \
			 images_too_big`). `422 wrong_type` for anything else, `422 too_big` over 8 \
			 MB, `413` when the body is far over. Requires `MANAGE_SUPPORT`, and \
			 `MANAGE_SUPPORT_RULES` when an `auto_reply` rule sends the macro."
		)
		.tag("support")
}

pub(super) async fn add_image(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<IdPath>,
	upload: ImageUpload
) -> SupportResult<(StatusCode, Json<MacroImage>)> {
	let db = &state.database;
	if SupportMacros::find_by_id(path.id).one(db).await?.is_none() {
		return Err(SupportError::NotFound);
	}
	guard_auto_rules(db, &staff, path.id).await?;
	let image = upload.read().await?;
	let added = store_image(db, &state.s3_bucket, path.id, image).await?;
	Ok((StatusCode::CREATED, Json(added.into())))
}

async fn store_image(
	db: &DatabaseConnection,
	bucket: &Bucket,
	macro_id: Uuid,
	image: ReceivedImage
) -> SupportResult<support_macro_images::Model> {
	let id = Uuid::now_v7();
	let key = format!("support/macro-images/{}/{}", macro_id.simple(), id.simple());
	bucket
		.put_object_with_content_type(&key, &image.bytes, image.content_type)
		.await?;
	let added = insert_image(db, macro_id, support_macro_images::ActiveModel {
		id: Set(id),
		macro_id: Set(macro_id),
		file_name: Set(image.file_name),
		content_type: Set(image.content_type.to_owned()),
		size_bytes: Set(image.bytes.len() as i64),
		s3_key: Set(key.clone()),
		created_at: Set(Utc::now().fixed_offset())
	})
	.await;
	if added.is_err() {
		remove_objects(bucket, slice::from_ref(&key)).await;
	}
	added
}

async fn insert_image(
	db: &DatabaseConnection,
	macro_id: Uuid,
	image: support_macro_images::ActiveModel
) -> SupportResult<support_macro_images::Model> {
	let txn = db.begin().await?;
	let found = locked(&txn, macro_id).await?;
	let added = SupportMacroImages::insert(image)
		.exec_with_returning(&txn)
		.await?;
	let images = macro_images(&txn, [macro_id]).await?;
	if images.len() > MAX_IMAGES {
		return Err(SupportError::unprocessable(
			"too_many_images",
			format!("A macro can hold at most {MAX_IMAGES} images")
		));
	}
	if !fits_a_reply(images.iter().map(|image| image.size_bytes)) {
		return Err(SupportError::unprocessable(
			"images_too_big",
			"A macro's images can be at most 24 MB together"
		));
	}
	touch(&txn, found).await?;
	txn.commit().await?;
	Ok(added)
}

pub(super) fn delete_image_doc(op: TransformOperation) -> TransformOperation {
	op.id("deleteSupportMacroImage")
		.summary("Remove an image from a macro")
		.description(
			"Messages that already carried it keep their copy. Requires \
			 `MANAGE_SUPPORT`, and `MANAGE_SUPPORT_RULES` when an `auto_reply` rule \
			 sends the macro."
		)
		.tag("support")
}

pub(super) async fn delete_image(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<ImagePath>
) -> SupportResult<StatusCode> {
	guard_auto_rules(&state.database, &staff, path.id).await?;
	remove_image(&state.database, path.id, path.image_id).await?;
	Ok(StatusCode::NO_CONTENT)
}

async fn image_of(
	db: &impl ConnectionTrait,
	macro_id: Uuid,
	image_id: Uuid
) -> SupportResult<support_macro_images::Model> {
	SupportMacroImages::find_by_id(image_id)
		.filter(support_macro_images::Column::MacroId.eq(macro_id))
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)
}

async fn remove_image(
	db: &DatabaseConnection,
	macro_id: Uuid,
	image_id: Uuid
) -> SupportResult<()> {
	let txn = db.begin().await?;
	let found = locked(&txn, macro_id).await?;
	let image = image_of(&txn, macro_id, image_id).await?;
	sweepers::queue_purges(&txn, slice::from_ref(&image.s3_key)).await?;
	SupportMacroImages::delete_by_id(image.id)
		.exec(&txn)
		.await?;
	touch(&txn, found).await?;
	txn.commit().await?;
	Ok(())
}

pub(super) fn image_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportMacroImage")
		.summary("A macro's image")
		.description(
			"Serves the PNG, JPEG, GIF or WebP bytes. `410 gone` when the file is \
			 missing from storage. Requires `VIEW_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn image(
	State(state): State<ApiState>,
	_staff: LibraryGate,
	Path(path): Path<ImagePath>
) -> SupportResult<Response> {
	let image = image_of(&state.database, path.id, path.image_id).await?;
	let gone = || SupportError::gone("gone", "This image is no longer available");
	let bytes = match state.s3_bucket.get_object(&image.s3_key).await {
		Ok(object) => object.to_vec(),
		Err(S3Error::HttpFailWithBody(404, _)) => return Err(gone()),
		Err(error) => return Err(error.into())
	};
	let content_type = image_type(&bytes).ok_or_else(gone)?;
	Ok(file_response(
		bytes,
		content_type,
		&image.file_name,
		"inline"
	))
}

pub(super) fn render_doc(op: TransformOperation) -> TransformOperation {
	op.id("renderSupportMacro")
		.summary("A macro filled in for a ticket")
		.description(
			"Fills `{{player}}` and `{{ticket}}`, and picks the `{{os}}` variants from \
			 the ticket's log summary, `client_info` and source. Requires \
			 `VIEW_SUPPORT` and access to the ticket."
		)
		.tag("support")
}

pub(in crate::api) async fn rendered_for(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	found: &support_macros::Model,
	ticket: &support_tickets::Model
) -> SupportResult<String> {
	let contact = contacts::by_id(db, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let summary = open_json(cipher, ticket.log_summary.clone())?;
	let info = open_json(cipher, ticket.client_info.clone())?;
	Ok(macros::render(
		&found.body,
		&macros::placeholders(&contact, ticket, summary.as_ref(), info.as_ref())
	))
}

pub(super) async fn render(
	State(state): State<ApiState>,
	StaffGate(staff): LibraryGate,
	Path(path): Path<IdPath>,
	Query(query): Query<RenderQuery>
) -> SupportResult<Json<Rendered>> {
	let cipher = state.support_runtime.cipher()?;
	let db = &state.database;
	let found = SupportMacros::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let ticket = SupportTickets::find_by_id(query.ticket_id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	Ok(Json(Rendered {
		content: rendered_for(db, cipher, &found, &ticket).await?
	}))
}

#[cfg(test)]
pub(in crate::api::support) mod tests {
	use sea_orm::{DbBackend, Statement};

	use super::*;
	use crate::api::support::{
		fix_wait::tests::Scratch,
		staff::images::{MAX_IMAGE_BYTES, tests::Storage}
	};

	pub(in crate::api::support) async fn add_macro(scratch: &Scratch) -> Uuid {
		let id = Uuid::new_v4();
		scratch
			.run(format!(
				"INSERT INTO support_macros (id, name, body) VALUES ('{id}', '{id}', \
				 'Hi')"
			))
			.await;
		id
	}

	pub(in crate::api::support) async fn add_png(
		scratch: &Scratch,
		storage: &Storage,
		macro_id: Uuid,
		size: usize
	) -> SupportResult<support_macro_images::Model> {
		let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
		bytes.resize(size, 0);
		store_image(&scratch.db, &storage.bucket, macro_id, ReceivedImage {
			file_name: "steps.png".to_owned(),
			content_type: "image/png",
			bytes: bytes.into()
		})
		.await
	}

	async fn queued(scratch: &Scratch, key: &str) -> bool {
		scratch
			.db
			.query_one(Statement::from_sql_and_values(
				DbBackend::Postgres,
				"SELECT 1 FROM support_storage_purges WHERE s3_key = $1",
				[key.into()]
			))
			.await
			.expect("test step")
			.is_some()
	}

	#[tokio::test]
	async fn uploads_at_once_cant_push_a_macro_past_its_limits() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let storage = Storage::open().await;
		let many = add_macro(&scratch).await;
		for _ in 1..MAX_IMAGES {
			add_png(&scratch, &storage, many, 10).await.expect("fits");
		}
		let heavy = add_macro(&scratch).await;
		for _ in 0..2 {
			add_png(&scratch, &storage, heavy, MAX_IMAGE_BYTES)
				.await
				.expect("fits");
		}
		for (id, size) in [(many, 10), (heavy, MAX_IMAGE_BYTES)] {
			let (first, second) = tokio::join!(
				add_png(&scratch, &storage, id, size),
				add_png(&scratch, &storage, id, size)
			);
			assert!(first.is_ok() != second.is_ok(), "only one fits");
		}
		assert_eq!(
			storage.keys().len(),
			MAX_IMAGES + 3,
			"a refused image leaves no file behind"
		);
	}

	#[tokio::test]
	async fn removed_images_leave_storage() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let storage = Storage::open().await;
		let id = add_macro(&scratch).await;
		let first = add_png(&scratch, &storage, id, 10).await.expect("fits");
		let second = add_png(&scratch, &storage, id, 10).await.expect("fits");

		let other = add_macro(&scratch).await;
		assert!(remove_image(&scratch.db, other, first.id).await.is_err());
		remove_image(&scratch.db, id, first.id)
			.await
			.expect("test step");
		assert!(queued(&scratch, &first.s3_key).await);
		assert!(!queued(&scratch, &second.s3_key).await);

		remove_macro(&scratch.db, id).await.expect("test step");
		assert!(queued(&scratch, &second.s3_key).await);
	}
}
