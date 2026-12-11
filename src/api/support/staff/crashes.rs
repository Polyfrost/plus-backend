use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIssueState,
	support_crash_fingerprints,
	support_issues
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	Set,
	Statement
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		issue_sync::issue_gone,
		staff::access::{
			NoteGate,
			ReadGate,
			StaffGate,
			SupportStaff,
			maintained_projects
		}
	}
};

const PAGE: i64 = 50;
const RETURN_AFTER: i64 = 5;
const CRASHES_SQL: &str = concat!(
	"SELECT f.fingerprint, f.project_id, f.exception, f.frames, f.first_seen_at, ",
	"f.last_seen_at, f.versions, f.issue_id, f.ignored_at, ",
	"count(t.id) FILTER (WHERE t.created_at >= $1) AS tickets_7d, ",
	"count(t.id) FILTER (WHERE t.created_at >= $2) AS tickets_30d, ",
	"count(DISTINCT t.contact_id) FILTER (WHERE t.created_at >= $2) AS players, ",
	"(array_agg(t.id ORDER BY t.created_at DESC) FILTER (WHERE t.id IS NOT NULL))[1] ",
	"AS newest_ticket_id ",
	"FROM support_crash_fingerprints f ",
	"LEFT JOIN support_tickets t ON t.log_summary ->> 'fingerprint' = f.fingerprint ",
	"WHERE ($3 OR f.project_id = ANY($4::uuid[])) ",
	"AND ($5::text IS NULL OR ($5 = 'none' AND f.issue_id IS NULL) ",
	"OR ($5 = 'linked' AND f.issue_id IS NOT NULL)) ",
	"GROUP BY f.fingerprint ",
	"HAVING f.ignored_at IS NULL OR count(t.id) FILTER ",
	"(WHERE t.created_at > f.ignored_at AND t.created_at >= $1) >= $6 ",
	"ORDER BY tickets_7d DESC, f.last_seen_at DESC, f.fingerprint ",
	"LIMIT $7 OFFSET $8"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum IssueFilter {
	None,
	Linked
}

impl IssueFilter {
	fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Linked => "linked"
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CrashQuery {
	project: Option<Uuid>,
	issue: Option<IssueFilter>,
	cursor: Option<String>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CrashPath {
	fingerprint: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LinkBody {
	issue_id: Uuid
}

#[derive(Debug, FromQueryResult)]
struct CrashRow {
	fingerprint: String,
	project_id: Option<Uuid>,
	exception: String,
	frames: Vec<String>,
	first_seen_at: DateTime<FixedOffset>,
	last_seen_at: DateTime<FixedOffset>,
	versions: Value,
	issue_id: Option<Uuid>,
	ignored_at: Option<DateTime<FixedOffset>>,
	tickets_7d: i64,
	tickets_30d: i64,
	players: i64,
	newest_ticket_id: Option<Uuid>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct CrashIssue {
	id: Uuid,
	repo: String,
	number: Option<i32>,
	title: String,
	state: SupportIssueState,
	url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CrashItem {
	fingerprint: String,
	project_id: Option<Uuid>,
	exception: String,
	top_frame: Option<String>,
	frames: Vec<String>,
	tickets_7d: i64,
	tickets_30d: i64,
	players: i64,
	versions: Value,
	first_seen_at: DateTime<FixedOffset>,
	last_seen_at: DateTime<FixedOffset>,
	issue: Option<CrashIssue>,
	ignored_at: Option<DateTime<FixedOffset>>,
	newest_ticket_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CrashPage {
	items: Vec<CrashItem>,
	next_cursor: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Linked {
	fingerprint: String,
	issue_id: Uuid
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportCrashes")
		.summary("Crash fingerprints ranked by tickets")
		.description(
			"Each fingerprint with its exception, normalised frames (`top_frame` is the \
			 first), tickets over the last 7 and 30 days, players over 30 days, the \
			 project and Minecraft versions seen with counts, the linked issue, and the \
			 newest ticket for **File issue**. Sorted by tickets in 7 days. \
			 `issue=none` lists fingerprints with no issue, `issue=linked` the rest. An \
			 ignored fingerprint is left out until it gets 5 new tickets in 7 days. \
			 `cursor` is the `next_cursor` of the previous page. `VIEW_SUPPORT` sees \
			 every project, a `SUPPORT_DEV` maintainer only their projects."
		)
		.tag("support")
}

pub(super) fn link_doc(op: TransformOperation) -> TransformOperation {
	op.id("linkSupportCrash")
		.summary("Link to issue: tie a fingerprint to an existing issue")
		.description(
			"Sets the fingerprint's issue, replacing any earlier one, so one diagnosis \
			 per issue catches the next ticket with it. `409 issue_gone` when the issue \
			 was deleted on GitHub or moved out. `MANAGE_SUPPORT`, or a `SUPPORT_DEV` \
			 maintainer of the fingerprint's project."
		)
		.tag("support")
}

pub(super) fn ignore_doc(op: TransformOperation) -> TransformOperation {
	op.id("ignoreSupportCrash")
		.summary("Ignore a fingerprint that isn't ours")
		.description(
			"Hides the fingerprint from the list until it gets 5 new tickets in 7 days. \
			 `MANAGE_SUPPORT`, or a `SUPPORT_DEV` maintainer of the fingerprint's \
			 project."
		)
		.tag("support")
}

pub(super) fn unignore_doc(op: TransformOperation) -> TransformOperation {
	op.id("unignoreSupportCrash")
		.summary("Show an ignored fingerprint again")
		.description(
			"`MANAGE_SUPPORT`, or a `SUPPORT_DEV` maintainer of the fingerprint's \
			 project."
		)
		.tag("support")
}

fn offset_of(cursor: Option<&str>) -> SupportResult<i64> {
	match cursor {
		Some(cursor) => cursor
			.parse::<i64>()
			.ok()
			.filter(|offset| *offset >= 0)
			.ok_or_else(|| SupportError::invalid("cursor is not valid")),
		None => Ok(0)
	}
}

async fn issues_by_id(
	db: &impl ConnectionTrait,
	ids: Vec<Uuid>
) -> SupportResult<HashMap<Uuid, CrashIssue>> {
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SupportIssues::find()
		.filter(support_issues::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|issue| {
			(issue.id, CrashIssue {
				id: issue.id,
				repo: issue.repo,
				number: issue.number,
				title: issue.title,
				state: issue.state,
				url: issue.url
			})
		})
		.collect())
}

pub(super) async fn list(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Query(query): Query<CrashQuery>
) -> SupportResult<Json<CrashPage>> {
	let db = &state.database;
	let offset = offset_of(query.cursor.as_deref())?;
	let (all, projects) = if staff.full_view() {
		(query.project.is_none(), query.project.into_iter().collect())
	} else {
		let mut mine = maintained_projects(db, staff.user.id).await?;
		if let Some(project) = query.project {
			mine.retain(|id| *id == project);
		}
		(false, mine)
	};
	if !all && projects.is_empty() {
		return Ok(Json(CrashPage {
			items: Vec::new(),
			next_cursor: None
		}));
	}
	let now = Utc::now();
	let rows = CrashRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		CRASHES_SQL,
		[
			(now - TimeDelta::days(7)).fixed_offset().into(),
			(now - TimeDelta::days(30)).fixed_offset().into(),
			all.into(),
			projects.into(),
			query.issue.map(|issue| issue.as_str().to_owned()).into(),
			RETURN_AFTER.into(),
			PAGE.into(),
			offset.into()
		]
	))
	.all(db)
	.await?;
	let issue_ids = rows.iter().filter_map(|row| row.issue_id).collect();
	let issues = issues_by_id(db, issue_ids).await?;
	let next_cursor = (rows.len() as i64 == PAGE).then(|| (offset + PAGE).to_string());
	let items = rows
		.into_iter()
		.map(|row| CrashItem {
			top_frame: row.frames.first().cloned(),
			issue: row.issue_id.and_then(|id| issues.get(&id).cloned()),
			fingerprint: row.fingerprint,
			project_id: row.project_id,
			exception: row.exception,
			frames: row.frames,
			tickets_7d: row.tickets_7d,
			tickets_30d: row.tickets_30d,
			players: row.players,
			versions: row.versions,
			first_seen_at: row.first_seen_at,
			last_seen_at: row.last_seen_at,
			ignored_at: row.ignored_at,
			newest_ticket_id: row.newest_ticket_id
		})
		.collect();
	Ok(Json(CrashPage { items, next_cursor }))
}

async fn writable(
	db: &impl ConnectionTrait,
	staff: &SupportStaff,
	fingerprint: &str
) -> SupportResult<support_crash_fingerprints::Model> {
	let row = SupportCrashFingerprints::find_by_id(fingerprint.to_owned())
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if staff.holds(perm::MANAGE_SUPPORT) {
		return Ok(row);
	}
	let maintainer = match row.project_id {
		Some(project_id) if staff.holds(perm::SUPPORT_DEV) =>
			maintained_projects(db, staff.user.id)
				.await?
				.contains(&project_id),
		_ => false
	};
	if maintainer {
		Ok(row)
	} else {
		Err(SupportError::Forbidden(
			"Only support staff or the project's maintainers can change this crash"
		))
	}
}

pub(super) async fn link(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>,
	Json(body): Json<LinkBody>
) -> SupportResult<Json<Linked>> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let issue = SupportIssues::find_by_id(body.issue_id)
		.one(db)
		.await?
		.ok_or_else(|| SupportError::invalid("Unknown issue"))?;
	if issue.gone_at.is_some() {
		return Err(issue_gone());
	}
	let fingerprint = row.fingerprint.clone();
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.issue_id = Set(Some(issue.id));
	active.update(db).await?;
	Ok(Json(Linked {
		fingerprint,
		issue_id: issue.id
	}))
}

pub(super) async fn ignore(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.ignored_at = Set(Some(Utc::now().fixed_offset()));
	active.ignored_by = Set(Some(staff.user.id));
	active.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn unignore(
	State(state): State<ApiState>,
	StaffGate(staff): NoteGate,
	Path(path): Path<CrashPath>
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let row = writable(db, &staff, &path.fingerprint).await?;
	let mut active: support_crash_fingerprints::ActiveModel = row.into();
	active.ignored_at = Set(None);
	active.ignored_by = Set(None);
	active.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}
