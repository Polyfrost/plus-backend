pub(in crate::api) mod bundled;
mod deliver;
mod notes;
mod sources;

use std::{
	collections::{HashMap, HashSet},
	mem,
	time::Duration
};

use chrono::{DateTime, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportIncidentStatus,
		SupportIssueState,
		SupportResolution,
		SupportTicketStatus,
		SupportWatchSource
	},
	support_alerts,
	support_events,
	support_incidents,
	support_issues,
	support_projects,
	support_release_watches,
	support_test_builds,
	support_ticket_issues,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	Value as SqlValue,
	prelude::DateTimeWithTimeZone,
	sea_query::{Expr, LockBehavior, LockType, SimpleExpr}
};
use serde::Serialize;
use serde_json::json;
use tokio::{task::JoinHandle, time::MissedTickBehavior};
use uuid::Uuid;

pub(in crate::api) use self::deliver::{
	Delivered,
	after_deliver,
	deliver,
	deliver_any_age
};
use self::{
	bundled::BundleRefs,
	deliver::is_late,
	notes::Release,
	sources::{BundleIndex, Facts, ModrinthVersion, Sources, modrinth_out}
};
use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::tracked,
			alerts::{self, RELEASE_CHECKS_FAILING},
			contacts,
			copy,
			events,
			fix_wait,
			guardrails,
			incidents,
			issue_sync,
			settings::SupportSettings,
			snooze::{self, SnoozeRelease},
			staff::views::open_json,
			test_builds,
			tickets,
			versions::{at_least, same_version}
		}
	},
	utils::encryption::MessageCipher
};

const TICK: Duration = Duration::from_secs(60);
const CHECK_EVERY: u64 = 30;
const INCIDENT_EVERY: u64 = 15;
const MAX_VERSION_CHARS: usize = 64;
const MAX_MOD_ID_CHARS: usize = 64;
pub(in crate::api) const MAX_WATCH_MESSAGE_CHARS: usize = 1000;
pub(in crate::api) const WATCH_EVENT: &str = "release_watch";
pub(in crate::api) const LINKED_FIRST: &str = "first";
pub(in crate::api) const LINKED_AGAIN: &str = "again";

pub(in crate::api) const SOURCE_MODRINTH: &str = "modrinth";
pub(in crate::api) const SOURCE_GITHUB: &str = "github_releases";
pub(in crate::api) const SOURCE_SELF: &str = "self";
pub(in crate::api) const SOURCE_NONE: &str = "none";
pub(in crate::api) const SOURCE_BUNDLES: &str = "oneclient_bundles";
// merging moves a ticket's watches but not its events, so this looks at the
// incidents of all of the player's tickets
const HELD_BACK_SQL: &str = concat!(
	"(support_release_watches.id::text IN (SELECT e.data->>'watch_id' ",
	"FROM support_events e WHERE e.kind = 'release_watch' ",
	"AND e.data->>'action' = 'fired' AND e.data->>'delivered' = 'false' ",
	"AND coalesce(e.data->>'skipped', 'incident') = 'incident') ",
	"AND NOT EXISTS (SELECT 1 FROM support_tickets o ",
	"JOIN support_tickets t ON t.contact_id = o.contact_id ",
	"JOIN support_events f ON f.ticket_id = t.id ",
	"JOIN support_incidents n ON n.id::text = f.data->>'incident_id' ",
	"JOIN support_issues i ON rtrim(lower(i.url), '/') = ",
	"rtrim(lower(trim(n.github_issue_url)), '/') ",
	"WHERE o.id = support_release_watches.ticket_id ",
	"AND i.id = support_release_watches.issue_id AND f.kind = 'incident' ",
	"AND f.data->>'action' = 'fix_sent' AND f.data->>'delivered' = 'true'))"
);
const LINKED_SINCE_SQL: &str = concat!(
	"EXISTS (SELECT 1 FROM support_events l JOIN support_ticket_issues k ",
	"ON k.ticket_id = l.ticket_id AND k.issue_id = support_release_watches.issue_id ",
	"AND k.agent_run_id IS NULL AND k.created_at <= l.created_at ",
	"WHERE l.ticket_id = support_release_watches.ticket_id AND l.kind = 'issue' ",
	"AND l.data->>'action' = 'linked' AND l.data->>'by' IS DISTINCT FROM 'agent' ",
	"AND l.data->>'issue_id' = k.issue_id::text ",
	"AND l.created_at > support_release_watches.fired_at)"
);
const PLAYER_TICKETS_SQL: &str = "(SELECT t.id FROM support_tickets t JOIN \
                                  support_tickets o ON o.contact_id = t.contact_id \
                                  WHERE o.id = $1)";
const STATE_OK: &str = "ok";
const STATE_FAILED: &str = "failed";
const RECORD_CHECK_SQL: &str =
	"INSERT INTO support_release_checks (project_id, source, latest, error, state, \
	 failures, checked_at) VALUES ($1, $2, $3, $4, $5, CASE WHEN $5 = 'failed' THEN 1 \
	 ELSE 0 END, now()) ON CONFLICT (project_id) DO UPDATE SET source = \
	 EXCLUDED.source, latest = COALESCE(EXCLUDED.latest, support_release_checks.latest), \
	 error = EXCLUDED.error, state = EXCLUDED.state, failures = CASE WHEN \
	 EXCLUDED.state = 'failed' THEN support_release_checks.failures + 1 ELSE 0 END, \
	 checked_at = EXCLUDED.checked_at RETURNING failures";
const CHECK_STATUS_SQL: &str =
	"SELECT project_id, source, latest, error, state, failures, checked_at FROM \
	 support_release_checks WHERE project_id = ANY($1)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum CheckState {
	Ok,
	Failed
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(in crate::api) struct CheckStatus {
	pub(in crate::api) source: String,
	pub(in crate::api) latest: Option<String>,
	pub(in crate::api) error: Option<String>,
	pub(in crate::api) state: CheckState,
	pub(in crate::api) checked_at: DateTime<Utc>,
	#[serde(skip)]
	pub(in crate::api) failures: u32
}

#[derive(Debug, FromQueryResult)]
struct CheckRow {
	project_id: Uuid,
	source: String,
	latest: Option<String>,
	error: Option<String>,
	state: String,
	failures: i32,
	checked_at: DateTimeWithTimeZone
}

#[derive(Debug, FromQueryResult)]
struct FailureCount {
	failures: i32
}

pub(in crate::api) async fn check_statuses(
	db: &impl ConnectionTrait,
	project_ids: Vec<Uuid>
) -> Result<HashMap<Uuid, CheckStatus>, DbErr> {
	if project_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let rows = CheckRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		CHECK_STATUS_SQL,
		[project_ids.into()]
	))
	.all(db)
	.await?;
	Ok(rows
		.into_iter()
		.map(|row| {
			(row.project_id, CheckStatus {
				source: row.source,
				latest: row.latest,
				error: row.error,
				state: if row.state == STATE_FAILED {
					CheckState::Failed
				} else {
					CheckState::Ok
				},
				checked_at: row.checked_at.with_timezone(&Utc),
				failures: u32::try_from(row.failures).unwrap_or(0)
			})
		})
		.collect())
}

async fn record_check(
	db: &impl ConnectionTrait,
	project: &support_projects::Model,
	outcome: Result<Option<String>, &str>
) -> Result<u32, DbErr> {
	let (latest, error, state) = match outcome {
		Ok(latest) => (latest, None, STATE_OK),
		Err(error) => (None, Some(error.to_owned()), STATE_FAILED)
	};
	let row = FailureCount::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		RECORD_CHECK_SQL,
		[
			project.id.into(),
			project.release_source.clone().into(),
			latest.into(),
			error.into(),
			state.into()
		]
	))
	.one(db)
	.await?;
	Ok(row.map_or(0, |row| u32::try_from(row.failures).unwrap_or(0)))
}

fn latest_of(availability: &Availability) -> Option<String> {
	match availability {
		Availability::Modrinth(versions) =>
			versions
				.iter()
				.fold(None, |best: Option<&str>, version| match best {
					Some(best) if !at_least(&version.version_number, best) => Some(best),
					_ => Some(version.release())
				}),
		Availability::GitHub(tags) =>
			tags.iter()
				.fold(None, |best: Option<&str>, tag| match best {
					Some(best) if !at_least(tag, best) => Some(best),
					_ => Some(tag.as_str())
				}),
		Availability::Backend(version) => version.as_deref(),
		Availability::Bundles | Availability::Never => None
	}
	.map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct Published {
	pub(in crate::api) version: String,
	pub(in crate::api) at: DateTime<Utc>
}

pub(in crate::api) async fn published(
	state: &ApiState,
	project: &support_projects::Model
) -> Result<Vec<Published>, String> {
	let sources = Sources::default();
	let dated: Vec<(String, Option<DateTime<Utc>>)> =
		match project.release_source.as_str() {
			SOURCE_MODRINTH => sources
				.modrinth(&state.client, project.release_ref.as_deref())
				.await
				.map_err(|error| error.to_string())?
				.into_iter()
				.map(|version| (version.release().to_owned(), version.date_published))
				.collect(),
			SOURCE_GITHUB => sources
				.github_dated(
					&state.client,
					state.support_runtime.github(),
					project.release_ref.as_deref()
				)
				.await
				.map_err(|error| error.to_string())?,
			_ => Vec::new()
		};
	Ok(dated
		.into_iter()
		.filter_map(|(version, at)| at.map(|at| Published { version, at }))
		.collect())
}

pub(in crate::api) struct Target {
	pub(in crate::api) project: support_projects::Model,
	pub(in crate::api) mod_id: Option<String>,
	pub(in crate::api) version: String
}

pub(in crate::api) async fn target(
	db: &impl ConnectionTrait,
	project_id: Uuid,
	mod_id: Option<String>,
	version: &str
) -> SupportResult<Target> {
	let version = version.trim();
	if version.is_empty() || version.chars().count() > MAX_VERSION_CHARS {
		return Err(SupportError::invalid(
			"version is required and can be at most 64 characters"
		));
	}
	let project = SupportProjects::find_by_id(project_id)
		.one(db)
		.await?
		.filter(|project| !project.archived)
		.ok_or_else(|| SupportError::invalid("That project doesn't exist"))?;
	let mod_id = mod_id
		.map(|id| id.trim().to_owned())
		.filter(|id| !id.is_empty());
	let bundles = project.release_source == SOURCE_BUNDLES;
	let mod_id = match (bundles, mod_id) {
		(true, None) =>
			return Err(SupportError::invalid(
				"mod_id is required for the OneClient bundles project"
			)),
		(true, Some(id)) if id.chars().count() > MAX_MOD_ID_CHARS =>
			return Err(SupportError::invalid("mod_id can be at most 64 characters")),
		(true, Some(id)) => Some(id),
		(false, _) => None
	};
	Ok(Target {
		project,
		mod_id,
		version: version.to_owned()
	})
}

pub(in crate::api) fn default_message(
	project: &support_projects::Model,
	version: &str
) -> String {
	match project.release_source.as_str() {
		SOURCE_MODRINTH | SOURCE_GITHUB if version.is_empty() =>
			copy::INCIDENT_FIXED_PLAIN.to_owned(),
		SOURCE_MODRINTH => copy::release_modrinth(&project.name, version),
		SOURCE_BUNDLES => copy::RELEASE_BUNDLES.to_owned(),
		SOURCE_GITHUB => copy::release_github(version),
		SOURCE_SELF => copy::RELEASE_SELF.to_owned(),
		_ => copy::RELEASE_NONE.to_owned()
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::api) struct WatchView {
	id: Uuid,
	ticket_id: Uuid,
	project_id: Uuid,
	mod_id: Option<String>,
	version: String,
	message: Option<String>,
	source: SupportWatchSource,
	test_build_id: Option<Uuid>,
	created_at: DateTimeWithTimeZone,
	fired_at: Option<DateTimeWithTimeZone>,
	told: bool
}

impl From<support_release_watches::Model> for WatchView {
	fn from(watch: support_release_watches::Model) -> Self {
		Self {
			id: watch.id,
			ticket_id: watch.ticket_id,
			project_id: watch.project_id,
			mod_id: watch.mod_id,
			version: watch.version,
			message: watch.message,
			source: watch.source,
			test_build_id: watch.test_build_id,
			created_at: watch.created_at,
			fired_at: watch.fired_at,
			told: false
		}
	}
}

pub(in crate::api) fn clean_message(
	message: Option<String>
) -> SupportResult<Option<String>> {
	let message = message
		.map(|message| message.trim().to_owned())
		.filter(|message| !message.is_empty());
	if message
		.as_ref()
		.is_some_and(|message| message.chars().count() > MAX_WATCH_MESSAGE_CHARS)
	{
		return Err(SupportError::unprocessable(
			"too_long",
			"message can be at most 1,000 characters"
		));
	}
	Ok(message)
}

pub(in crate::api) struct NewWatch {
	pub(in crate::api) target: Target,
	pub(in crate::api) message: Option<String>,
	pub(in crate::api) source: SupportWatchSource,
	pub(in crate::api) actor: Option<i32>,
	pub(in crate::api) agent_run_id: Option<Uuid>,
	pub(in crate::api) test_build_id: Option<Uuid>
}

pub(in crate::api) async fn add_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	watch: NewWatch
) -> Result<support_release_watches::Model, DbErr> {
	let added = support_release_watches::ActiveModel {
		id: Set(Uuid::now_v7()),
		ticket_id: Set(ticket.id),
		project_id: Set(watch.target.project.id),
		mod_id: Set(watch.target.mod_id),
		version: Set(watch.target.version),
		message: Set(watch.message),
		source: Set(watch.source),
		test_build_id: Set(watch.test_build_id),
		issue_id: Set(None),
		created_at: Set(Utc::now().fixed_offset()),
		fired_at: Set(None)
	}
	.insert(db)
	.await?;
	events::write(
		db,
		ticket.id,
		watch.actor,
		WATCH_EVENT,
		json!({
			"action": "added",
			"watch_id": added.id,
			"project_id": added.project_id,
			"mod_id": added.mod_id,
			"version": added.version,
			"source": added.source,
			"test_build_id": added.test_build_id,
			"agent_run_id": watch.agent_run_id,
		})
	)
	.await?;
	Ok(added)
}

pub(in crate::api) async fn remove_watch(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	watch_id: Uuid,
	actor: Option<i32>,
	agent_run_id: Option<Uuid>
) -> SupportResult<()> {
	let watch = SupportReleaseWatches::find_by_id(watch_id)
		.filter(support_release_watches::Column::TicketId.eq(ticket.id))
		.lock_exclusive()
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	if watch.fired_at.is_some() {
		return Err(SupportError::conflict(
			"fired",
			"This release watch has already fired"
		));
	}
	SupportReleaseWatches::delete_by_id(watch.id)
		.exec(db)
		.await?;
	events::write(
		db,
		ticket.id,
		actor,
		WATCH_EVENT,
		json!({
			"action": "removed",
			"watch_id": watch.id,
			"project_id": watch.project_id,
			"version": watch.version,
			"agent_run_id": agent_run_id,
		})
	)
	.await?;
	Ok(())
}

/// Fired watches, except those whose message was held back and didn't come from
/// an incident either. Without a record the player counts as told, so that
/// nobody gets a message twice.
pub(in crate::api) fn told_filter() -> SimpleExpr {
	support_release_watches::Column::FiredAt
		.is_not_null()
		.and(Expr::cust(HELD_BACK_SQL).not())
}

/// Watches whose message was held back, on tickets that staff linked to the
/// issue again since. They don't stand in the way of a new watch.
pub(in crate::api) fn owed_filter() -> SimpleExpr {
	Expr::cust(HELD_BACK_SQL).and(Expr::cust(LINKED_SINCE_SQL))
}

pub(in crate::api) async fn owed(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<Vec<support_release_watches::Model>, DbErr> {
	SupportReleaseWatches::find()
		.filter(support_release_watches::Column::IssueId.eq(issue_id))
		.filter(owed_filter())
		.all(db)
		.await
}

pub(in crate::api) async fn told(
	db: &impl ConnectionTrait,
	ticket_ids: Vec<Uuid>
) -> Result<HashSet<Uuid>, DbErr> {
	Ok(SupportReleaseWatches::find()
		.select_only()
		.column(support_release_watches::Column::Id)
		.filter(support_release_watches::Column::TicketId.is_in(ticket_ids))
		.filter(told_filter())
		.into_tuple::<Uuid>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}

pub(in crate::api) async fn watches_of(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<WatchView>, DbErr> {
	let told = told(db, vec![ticket_id]).await?;
	Ok(SupportReleaseWatches::find()
		.filter(support_release_watches::Column::TicketId.eq(ticket_id))
		.order_by_asc(support_release_watches::Column::CreatedAt)
		.all(db)
		.await?
		.into_iter()
		.map(|watch| WatchView {
			told: told.contains(&watch.id),
			..watch.into()
		})
		.collect())
}

#[derive(Debug, Default, Clone, Copy, Serialize, JsonSchema)]
pub(in crate::api) struct Fired {
	pub(in crate::api) watches: u32,
	pub(in crate::api) snoozes: u32,
	pub(in crate::api) incident_tickets: u32
}

struct Pending {
	watches: Vec<support_release_watches::Model>,
	snoozes: Vec<(support_tickets::Model, SnoozeRelease)>,
	tracked: Vec<(support_tickets::Model, i64, SnoozeRelease)>,
	incidents: Vec<(support_incidents::Model, Vec<support_tickets::Model>)>,
	tickets: HashMap<Uuid, support_tickets::Model>
}

pub(in crate::api) fn fix_sent_filter(incident_id: Uuid) -> SimpleExpr {
	Expr::cust_with_values(
		"NOT EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = \
		 support_tickets.id AND e.kind = 'incident' AND e.data->>'action' = 'fix_sent' \
		 AND e.data->>'incident_id' = $1)",
		[incident_id.to_string()]
	)
}

async fn pending(
	db: &impl ConnectionTrait,
	project: &support_projects::Model
) -> Result<Pending, DbErr> {
	let watches = SupportReleaseWatches::find()
		.filter(support_release_watches::Column::ProjectId.eq(project.id))
		.filter(support_release_watches::Column::FiredAt.is_null())
		.all(db)
		.await?;
	let snoozed = SupportTickets::find()
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust_with_values(
			"support_tickets.snooze_release->>'project_id' = $1",
			[project.id.to_string()]
		))
		.all(db)
		.await?;
	let snoozes = snoozed
		.into_iter()
		.filter_map(|ticket| SnoozeRelease::of(&ticket).map(|release| (ticket, release)))
		.collect();
	let waits = tracked::release_waits(db, project.id, None).await?;
	let waiting: HashMap<Uuid, support_tickets::Model> = SupportTickets::find()
		.filter(
			support_tickets::Column::Id.is_in(
				waits
					.iter()
					.map(|(_, ticket_id, _)| *ticket_id)
					.collect::<HashSet<_>>()
			)
		)
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket))
		.collect();
	let tracked = waits
		.into_iter()
		.filter_map(|(id, ticket_id, release)| {
			waiting
				.get(&ticket_id)
				.map(|ticket| (ticket.clone(), id, release))
		})
		.collect();
	let fixed = SupportIncidents::find()
		.filter(support_incidents::Column::ProjectId.eq(project.id))
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Fixed))
		.filter(support_incidents::Column::FixedInVersion.is_not_null())
		.all(db)
		.await?;
	let mut incidents = Vec::new();
	for incident in fixed {
		let attached = SupportTickets::find()
			.filter(support_tickets::Column::IncidentId.eq(incident.id))
			.filter(fix_sent_filter(incident.id))
			.all(db)
			.await?;
		if !attached.is_empty() {
			incidents.push((incident, attached));
		}
	}
	let ids: Vec<Uuid> = watches
		.iter()
		.map(|watch| watch.ticket_id)
		.collect::<HashSet<_>>()
		.into_iter()
		.collect();
	let tickets = SupportTickets::find()
		.filter(support_tickets::Column::Id.is_in(ids))
		.all(db)
		.await?
		.into_iter()
		.map(|ticket| (ticket.id, ticket))
		.collect();
	Ok(Pending {
		watches,
		snoozes,
		tracked,
		incidents,
		tickets
	})
}

enum Availability {
	Modrinth(Vec<ModrinthVersion>),
	GitHub(Vec<String>),
	Backend(Option<String>),
	Bundles,
	Never
}

struct Check<'a> {
	project: &'a support_projects::Model,
	availability: Availability,
	bundles: Option<&'a BundleIndex>,
	mod_refs: &'a HashMap<String, Vec<String>>,
	bundle_refs: &'a BundleRefs
}

impl Check<'_> {
	fn reached(&self, facts: &Facts, mod_id: Option<&str>, version: &str) -> bool {
		if bundled_ticket(self.project, facts)
			&& let Some(reference) = self.project.release_ref.as_deref()
		{
			return self
				.bundles
				.is_some_and(|index| index.has(facts, reference, version));
		}
		match &self.availability {
			Availability::Modrinth(versions) => modrinth_out(versions, facts, version),
			Availability::GitHub(tags) => tags.iter().any(|tag| at_least(tag, version)),
			Availability::Backend(current) => current
				.as_deref()
				.is_some_and(|current| at_least(current, version)),
			Availability::Bundles => match (self.bundles, mod_id) {
				(Some(index), Some(mod_id)) => {
					let key = mod_id.to_lowercase();
					// Feed builds decide once one fits the ticket; otherwise fall back
					// to the lookup by id.
					if let Some(bundled) = self.bundle_refs.get(&key)
						&& let Some(reached) =
							bundled::reached(bundled, index, facts, version)
					{
						return reached;
					}
					let mut candidates = vec![mod_id.to_owned()];
					if let Some(refs) = self.mod_refs.get(&key) {
						candidates.extend(refs.iter().cloned());
					}
					candidates
						.iter()
						.any(|candidate| index.has(facts, candidate, version))
				}
				_ => false
			},
			Availability::Never => false
		}
	}
}

fn bundled_ticket(project: &support_projects::Model, facts: &Facts) -> bool {
	project.release_source != SOURCE_BUNDLES
		&& project.in_oneclient_bundles
		&& facts.bundle
}

fn facts_of(state: &ApiState, ticket: &support_tickets::Model) -> Facts {
	let Ok(cipher) = state.support_runtime.cipher() else {
		return Facts::default();
	};
	let info = open_json(cipher, ticket.client_info.clone()).ok().flatten();
	let summary = open_json(cipher, ticket.log_summary.clone()).ok().flatten();
	Facts::of(info.as_ref(), summary.as_ref())
}

#[derive(Default)]
struct Checker {
	sources: Sources,
	bundles: Option<Result<BundleIndex, String>>,
	notes: Vec<(support_projects::Model, Vec<Release>)>,
	notes_task: Option<JoinHandle<()>>
}

pub(in crate::api) fn spawn_release_checks(state: ApiState) {
	tokio::spawn(async move {
		let mut checker = Checker::default();
		let mut interval = tokio::time::interval(TICK);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut ticks: u64 = 0;
		loop {
			interval.tick().await;
			if state.support_runtime.cipher().is_ok() {
				if let Err(error) = snooze::sweep(&state).await {
					tracing::warn!(error = %error, "the snooze sweep failed");
				}
				if ticks.is_multiple_of(INCIDENT_EVERY) {
					incidents::sweep(&state).await;
				}
				if ticks.is_multiple_of(CHECK_EVERY) {
					check_all(&state, &mut checker).await;
				}
			}
			ticks = ticks.wrapping_add(1);
		}
	});
}

pub(in crate::api) fn kick(state: &ApiState, project_id: Uuid) {
	let state = state.clone();
	tokio::spawn(async move {
		let mut checker = Checker::default();
		let project = match SupportProjects::find_by_id(project_id)
			.one(&state.database)
			.await
		{
			Ok(Some(project)) if project.release_source == SOURCE_SELF => project,
			Ok(_) => return,
			Err(error) => {
				tracing::warn!(error = %error, "couldn't load a project for a release check");
				return;
			}
		};
		let refs = HashMap::new();
		let bundle_refs = BundleRefs::new();
		if let Err(error) =
			check_project(&state, &mut checker, &project, &refs, &bundle_refs).await
		{
			tracing::warn!(error = %error, "a release check failed");
		}
		collect_notes(&state, &mut checker);
	});
}

fn collect_notes(state: &ApiState, checker: &mut Checker) {
	let batch = mem::take(&mut checker.notes);
	if batch.is_empty()
		|| checker
			.notes_task
			.as_ref()
			.is_some_and(|task| !task.is_finished())
	{
		return;
	}
	let state = state.clone();
	checker.notes_task = Some(tokio::spawn(async move {
		for (project, releases) in batch {
			notes::collect(&state, &project, releases).await;
		}
	}));
}

fn mod_refs(projects: &[support_projects::Model]) -> HashMap<String, Vec<String>> {
	let mut refs: HashMap<String, Vec<String>> = HashMap::new();
	for project in projects {
		let Some(reference) = project
			.release_ref
			.as_deref()
			.filter(|reference| !reference.is_empty())
		else {
			continue;
		};
		if project.release_source != SOURCE_MODRINTH && !project.in_oneclient_bundles {
			continue;
		}
		for mod_id in &project.mod_ids {
			refs.entry(mod_id.to_lowercase())
				.or_default()
				.push(reference.to_owned());
		}
	}
	refs
}

async fn check_all(state: &ApiState, checker: &mut Checker) {
	checker.bundles = None;
	let projects = match SupportProjects::find()
		.filter(support_projects::Column::Archived.eq(false))
		.all(&state.database)
		.await
	{
		Ok(projects) => projects,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't load projects for the release check");
			return;
		}
	};
	let refs = mod_refs(&projects);
	let bundle_refs = match checker.sources.bundled_mods(&state.client).await {
		Ok(feed) => {
			if let Err(error) = bundled::sync(state, &feed).await {
				tracing::warn!(error = %error, "couldn't sync the bundled mod IDs");
			}
			if let Some(packs) = bundled::Packs::of(&feed) {
				state.support_runtime.set_packs(packs);
			}
			bundled::refs(&feed)
		}
		Err(error) => {
			tracing::warn!(error = %error, "couldn't fetch the bundled mod list");
			BundleRefs::new()
		}
	};
	for project in &projects {
		if let Err(error) =
			check_project(state, checker, project, &refs, &bundle_refs).await
		{
			tracing::warn!(project = %project.slug, error = %error, "a release check failed");
		}
	}
	collect_notes(state, checker);
}

async fn bundle_index<'a>(
	state: &ApiState,
	checker: &'a mut Checker
) -> Result<&'a BundleIndex, String> {
	if checker.bundles.is_none() {
		let fetched = checker
			.sources
			.bundles(&state.client)
			.await
			.map_err(|error| error.to_string());
		checker.bundles = Some(fetched);
	}
	match &checker.bundles {
		Some(Ok(index)) => Ok(index),
		Some(Err(error)) => Err(error.clone()),
		None => Err("bundles weren't fetched".to_owned())
	}
}

async fn check_project(
	state: &ApiState,
	checker: &mut Checker,
	project: &support_projects::Model,
	refs: &HashMap<String, Vec<String>>,
	bundle_refs: &BundleRefs
) -> SupportResult<()> {
	let source = project.release_source.as_str();
	if source == SOURCE_NONE {
		return Ok(());
	}
	let pending = pending(&state.database, project).await?;
	let mut facts: HashMap<Uuid, Facts> = HashMap::new();
	for ticket in pending
		.tickets
		.values()
		.chain(pending.snoozes.iter().map(|(ticket, _)| ticket))
		.chain(pending.tracked.iter().map(|(ticket, ..)| ticket))
		.chain(pending.incidents.iter().flat_map(|(_, tickets)| tickets))
	{
		facts.insert(ticket.id, facts_of(state, ticket));
	}
	let (availability, releases) = match fetch(state, checker, project).await {
		Ok(fetched) => fetched,
		Err(error) => {
			failed(state, project, &error).await;
			return Ok(());
		}
	};
	let needs_bundles = source == SOURCE_BUNDLES
		|| (project.in_oneclient_bundles && facts.values().any(|facts| facts.bundle));
	let bundles = if needs_bundles {
		match bundle_index(state, checker).await {
			Ok(_) => true,
			Err(error) => {
				failed(state, project, &error).await;
				if source == SOURCE_BUNDLES {
					return Ok(());
				}
				false
			}
		}
	} else {
		false
	};
	if bundles || !needs_bundles {
		succeeded(state, project, latest_of(&availability)).await;
	}
	let index = if bundles {
		match &checker.bundles {
			Some(Ok(index)) => Some(index),
			_ => None
		}
	} else {
		None
	};
	let check = Check {
		project,
		availability,
		bundles: index,
		mod_refs: refs,
		bundle_refs
	};
	let none = Facts::default();
	for watch in &pending.watches {
		let ticket_facts = facts.get(&watch.ticket_id).unwrap_or(&none);
		if check.reached(ticket_facts, watch.mod_id.as_deref(), &watch.version)
			&& let Err(error) = fire_watch(state, watch.id).await
		{
			tracing::warn!(watch = %watch.id, error = %error, "a release watch failed to fire");
		}
	}
	for (ticket, release) in &pending.snoozes {
		let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
		if check.reached(ticket_facts, release.mod_id.as_deref(), &release.version)
			&& let Err(error) =
				fire_snooze(state, ticket.id, release, snooze::ENDED_BY_RELEASE).await
		{
			tracing::warn!(ticket = %ticket.id, error = %error, "a release snooze failed to end");
		}
	}
	for (ticket, id, release) in &pending.tracked {
		let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
		if check.reached(ticket_facts, release.mod_id.as_deref(), &release.version)
			&& let Err(error) =
				fire_tracked(state, ticket.id, *id, release, None, snooze::ENDED_BY_RELEASE)
					.await
		{
			tracing::warn!(ticket = %ticket.id, error = %error, "a tracked issue's release wait failed to end");
		}
	}
	for (incident, attached) in &pending.incidents {
		let Some(version) = incident.fixed_in_version.as_deref() else {
			continue;
		};
		for ticket in attached {
			let ticket_facts = facts.get(&ticket.id).unwrap_or(&none);
			if check.reached(ticket_facts, incident.fixed_mod_id.as_deref(), version)
				&& let Err(error) = send_incident_fix(state, incident, ticket.id).await
			{
				tracing::warn!(ticket = %ticket.id, error = %error, "an incident fix message failed");
			}
		}
	}
	if !releases.is_empty() {
		checker.notes.push((project.clone(), releases));
	}
	Ok(())
}

async fn fetch(
	state: &ApiState,
	checker: &Checker,
	project: &support_projects::Model
) -> Result<(Availability, Vec<Release>), String> {
	match project.release_source.as_str() {
		SOURCE_MODRINTH => {
			let versions = checker
				.sources
				.modrinth(&state.client, project.release_ref.as_deref())
				.await
				.map_err(|error| error.to_string())?;
			let releases = notes::from_modrinth(project, &versions);
			Ok((Availability::Modrinth(versions), releases))
		}
		SOURCE_GITHUB => {
			let found = checker
				.sources
				.github(
					&state.client,
					state.support_runtime.github(),
					project.release_ref.as_deref()
				)
				.await
				.map_err(|error| error.to_string())?;
			let releases = notes::from_github(&found);
			let tags = found.into_iter().map(|release| release.tag_name).collect();
			Ok((Availability::GitHub(tags), releases))
		}
		SOURCE_SELF => {
			let current = state.support_runtime.backend_version().map(str::to_owned);
			let releases = notes::from_backend(current.as_deref());
			Ok((Availability::Backend(current), releases))
		}
		SOURCE_BUNDLES => Ok((Availability::Bundles, Vec::new())),
		_ => Ok((Availability::Never, Vec::new()))
	}
}

fn alert_filter(project_id: Uuid) -> SimpleExpr {
	Expr::cust_with_values("support_alerts.data->>'project_id' = $1", [
		project_id.to_string()
	])
}

async fn failed(state: &ApiState, project: &support_projects::Model, error: &str) {
	tracing::warn!(project = %project.slug, error, "a release source couldn't be read");
	let count = match record_check(&state.database, project, Err(error)).await {
		Ok(count) => count,
		Err(error) => {
			tracing::warn!(error = %error, "couldn't record a failed release check");
			return;
		}
	};
	let threshold = state.settings.get().support.releases.failures_before_alert;
	if count != threshold {
		return;
	}
	let result = async {
		let open = SupportAlerts::find()
			.filter(support_alerts::Column::Kind.eq(RELEASE_CHECKS_FAILING))
			.filter(support_alerts::Column::ResolvedAt.is_null())
			.filter(alert_filter(project.id))
			.count(&state.database)
			.await?;
		if open > 0 {
			return Ok::<_, DbErr>(None);
		}
		alerts::raise(
			&state.database,
			RELEASE_CHECKS_FAILING,
			json!({
				"project_id": project.id,
				"slug": project.slug,
				"name": project.name,
				"release_source": project.release_source,
				"failures": threshold,
			})
		)
		.await
		.map(Some)
	}
	.await;
	match result {
		Ok(Some(alert)) => alerts::announce(&state.support_runtime, &alert),
		Ok(None) => {}
		Err(error) =>
			tracing::warn!(error = %error, "couldn't raise a release check alert"),
	}
}

async fn succeeded(
	state: &ApiState,
	project: &support_projects::Model,
	latest: Option<String>
) {
	if let Err(error) = record_check(&state.database, project, Ok(latest)).await {
		tracing::warn!(error = %error, "couldn't record a release check");
	}
	let open = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(RELEASE_CHECKS_FAILING))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.filter(alert_filter(project.id))
		.all(&state.database)
		.await;
	match open {
		Ok(open) =>
			for alert in open {
				match alerts::resolve(&state.database, alert).await {
					Ok(resolved) => alerts::announce(&state.support_runtime, &resolved),
					Err(error) =>
						tracing::warn!(error = %error, "couldn't resolve a release check alert"),
				}
			},
		Err(error) => tracing::warn!(error = %error, "couldn't load release check alerts")
	}
}

pub(in crate::api) async fn lock_ticket(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> SupportResult<Option<support_tickets::Model>> {
	let Some(peek) = tickets::by_id(db, ticket_id).await? else {
		return Ok(None);
	};
	contacts::lock(db, peek.contact_id).await?;
	Ok(SupportTickets::find_by_id(ticket_id)
		.filter(support_tickets::Column::ContactId.eq(peek.contact_id))
		.lock_exclusive()
		.one(db)
		.await?)
}

fn watch_text(
	state: &ApiState,
	watch: &support_release_watches::Model,
	project: &support_projects::Model,
	facts: &Facts
) -> String {
	let custom = watch
		.message
		.as_deref()
		.map(str::trim)
		.filter(|message| !message.is_empty())
		.filter(|message| {
			watch.source != SupportWatchSource::Agent
				|| guardrails::check_agent_text(
					message,
					&state.settings.get().support_agent
				)
				.is_ok()
		});
	let text = custom.map_or_else(
		|| {
			if bundled_ticket(project, facts) && project.release_ref.is_some() {
				copy::RELEASE_BUNDLES.to_owned()
			} else {
				default_message(project, &watch.version)
			}
		},
		str::to_owned
	);
	if watch.test_build_id.is_some() {
		format!("{text}\n\n{}", copy::RELEASE_TEST_BUILD)
	} else {
		text
	}
}

async fn told_same_fix(
	db: &impl ConnectionTrait,
	watch: &support_release_watches::Model,
	by_link: bool
) -> Result<bool, DbErr> {
	// a player with several tickets gets the message in each of them, but not
	// once more because staff linked one of them
	let ticket_filter = Expr::cust_with_values(
		format!(
			"(support_release_watches.ticket_id = $1 OR \
			 (support_release_watches.ticket_id IN {PLAYER_TICKETS_SQL} AND ($2 OR \
			 EXISTS (SELECT 1 FROM support_events e WHERE e.kind = 'release_watch' AND \
			 e.created_at >= support_release_watches.created_at AND e.data->>'watch_id' \
			 = support_release_watches.id::text AND e.data->>'by_link' = 'true' AND \
			 e.data->>'delivered' = 'true'))))"
		),
		[SqlValue::from(watch.ticket_id), by_link.into()]
	);
	let mod_filter = match &watch.mod_id {
		Some(mod_id) =>
			Expr::cust_with_values("lower(support_release_watches.mod_id) = lower($1)", [
				mod_id.clone()
			]),
		None => support_release_watches::Column::ModId.is_null()
	};
	let told = SupportReleaseWatches::find()
		.select_only()
		.column(support_release_watches::Column::Version)
		.column(support_release_watches::Column::IssueId)
		.filter(support_release_watches::Column::Id.ne(watch.id))
		.filter(ticket_filter)
		.filter(support_release_watches::Column::ProjectId.eq(watch.project_id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(mod_filter)
		.filter(told_filter())
		.into_tuple::<(String, Option<Uuid>)>()
		.all(db)
		.await?;
	Ok(told.iter().any(|(version, issue_id)| {
		// without a version nothing says that two issues share a fix
		same_version(version, &watch.version)
			&& (!watch.version.is_empty() || *issue_id == watch.issue_id)
	}))
}

/// Ordinary watches ignore what incidents sent on their own, but don't repeat
/// what an incident only sent because staff linked a ticket.
async fn told_by_incident(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue_id: Option<Uuid>,
	version: &str,
	linked: bool
) -> Result<bool, DbErr> {
	let fixed: Vec<Option<String>> = SupportIncidents::find()
		.select_only()
		.column(support_incidents::Column::FixedInVersion)
		.filter(Expr::cust_with_values(
			format!(
				"EXISTS (SELECT 1 FROM support_events f WHERE f.ticket_id IN \
				 {PLAYER_TICKETS_SQL} AND f.kind = 'incident' AND f.data->>'action' = \
				 'fix_sent' AND f.data->>'delivered' = 'true' AND \
				 f.data->>'incident_id' = support_incidents.id::text AND ($2 OR \
				 f.data->>'by_link' = 'true'))"
			),
			[SqlValue::from(ticket_id), linked.into()]
		))
		.filter(Expr::cust_with_values(
			"rtrim(lower(trim(support_incidents.github_issue_url)), '/') = (SELECT \
			 rtrim(lower(i.url), '/') FROM support_issues i WHERE i.id = $1)",
			[issue_id]
		))
		.into_tuple()
		.all(db)
		.await?;
	Ok(fixed
		.iter()
		.any(|fixed| same_fix(fixed.as_deref(), version)))
}

fn same_fix(incident: Option<&str>, version: &str) -> bool {
	incident.is_none_or(|fixed| version.is_empty() || same_version(fixed, version))
}

/// When staff linked the ticket or the issue was last closed, whichever is
/// later. None if the support agent made the link or the issue isn't fixed. A
/// link moved from a duplicate is newer than anything staff did for it.
async fn staff_link_since(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	issue_id: Uuid
) -> Result<Option<DateTimeWithTimeZone>, DbErr> {
	Ok(SupportTicketIssues::find_by_id((ticket_id, issue_id))
		.find_also_related(SupportIssues)
		.filter(support_ticket_issues::Column::AgentRunId.is_null())
		.filter(support_issues::Column::State.eq(SupportIssueState::ClosedCompleted))
		.one(db)
		.await?
		.map(|(link, issue)| {
			issue
				.and_then(|issue| issue.closed_at)
				.map_or(link.created_at, |closed_at| closed_at.max(link.created_at))
		}))
}

async fn fire_locked(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	watch: &support_release_watches::Model,
	ticket: &support_tickets::Model,
	text: &str
) -> Result<Option<Delivered>, DbErr> {
	let now = Utc::now().fixed_offset();
	let since = match watch.issue_id {
		Some(issue_id) => staff_link_since(db, ticket.id, issue_id).await?,
		None => None
	};
	let links: Vec<String> = match since {
		Some(since) => SupportEvents::find()
			.filter(support_events::Column::Kind.eq(WATCH_EVENT))
			.filter(support_events::Column::CreatedAt.gte(since))
			.filter(Expr::cust_with_values(
				"support_events.data->>'watch_id' = $1",
				[watch.id.to_string()]
			))
			.all(db)
			.await?
			.into_iter()
			.filter_map(|event| event.data["linked"].as_str().map(str::to_owned))
			.collect(),
		None => Vec::new()
	};
	// whether the player only gets the message because staff linked the ticket
	let by_link = links.iter().any(|link| link == LINKED_AGAIN)
		|| !links.is_empty() && is_late(db, settings, ticket.id).await?;
	let skipped = if watch.source != SupportWatchSource::Issue {
		None
	} else if incidents::covers_issue(db, ticket, watch.issue_id).await? {
		Some("incident")
	} else if told_same_fix(db, watch, by_link).await?
		|| told_by_incident(
			db,
			ticket.id,
			watch.issue_id,
			&watch.version,
			!links.is_empty()
		)
		.await?
	{
		Some("duplicate")
	} else {
		None
	};
	let waiting = watch.source == SupportWatchSource::Issue
		&& fix_wait::is_waiting(db, ticket).await?;
	let over = waiting
		&& fix_wait::awaited(db, ticket.id, watch.issue_id)
			.await?
			.is_none();
	let mut delivered = if over {
		// a skipped message still leaves the question to ask
		let text = match skipped {
			Some(_) => copy::FIX_SHIPPED_ASK.to_owned(),
			None => format!("{text}\n\n{}", copy::FIX_SHIPPED_ASK)
		};
		Some(deliver_any_age(db, cipher, ticket.clone(), &text).await?)
	} else if skipped.is_some() {
		None
	} else if waiting {
		// the player was promised to hear about this fix, however long it took
		Some(deliver_any_age(db, cipher, ticket.clone(), text).await?)
	} else {
		// late messages are held back so that nobody gets one about a forgotten
		// ticket out of the blue, but linking it is a deliberate choice
		Some(
			if links.is_empty() {
				deliver(db, cipher, settings, ticket.clone(), text).await?
			} else {
				deliver_any_age(db, cipher, ticket.clone(), text).await?
			}
		)
	};
	if let Some(build_id) = watch.test_build_id {
		SupportTestBuilds::update_many()
			.col_expr(support_test_builds::Column::ReleasedAt, Expr::value(now))
			.col_expr(
				support_test_builds::Column::ExpiresAt,
				Expr::cust_with_values("LEAST(expires_at, $1)", [now])
			)
			.filter(support_test_builds::Column::Id.eq(build_id))
			.filter(support_test_builds::Column::ReleasedAt.is_null())
			.exec(db)
			.await?;
	}
	let mut active: support_release_watches::ActiveModel = watch.clone().into();
	active.fired_at = Set(Some(now));
	active.update(db).await?;
	if over && let Some(delivered) = &mut delivered {
		delivered.ticket = fix_wait::shipped(db, delivered.ticket.clone()).await?;
	}
	events::write(
		db,
		ticket.id,
		None,
		WATCH_EVENT,
		json!({
			"action": "fired",
			"watch_id": watch.id,
			"project_id": watch.project_id,
			"mod_id": watch.mod_id,
			"version": watch.version,
			"source": watch.source,
			"delivered": skipped.is_none()
				&& delivered.as_ref().is_some_and(|delivered| delivered.message.is_some()),
			"skipped": skipped,
			"by_link": by_link,
		})
	)
	.await?;
	Ok(delivered)
}

pub(in crate::api) async fn fire_watch(
	state: &ApiState,
	watch_id: Uuid
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let Some(peek) = SupportReleaseWatches::find_by_id(watch_id)
		.one(&state.database)
		.await?
		.filter(|watch| watch.fired_at.is_none())
	else {
		return Ok(false);
	};
	let project = SupportProjects::find_by_id(peek.project_id)
		.one(&state.database)
		.await?
		.ok_or(SupportError::NotFound)?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, peek.ticket_id).await? else {
		return Ok(false);
	};
	let Some(watch) = SupportReleaseWatches::find_by_id(watch_id)
		.filter(support_release_watches::Column::FiredAt.is_null())
		.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
		.one(&txn)
		.await?
	else {
		return Ok(false);
	};
	let text = watch_text(state, &watch, &project, &facts_of(state, &ticket));
	let delivered =
		fire_locked(&txn, cipher, &settings.support, &watch, &ticket, &text).await?;
	txn.commit().await?;
	if let Some(delivered) = &delivered {
		after_deliver(state, delivered).await;
	} else {
		state.support_runtime.staff_events().ticket_updated(&ticket);
	}
	if let Some(build_id) = watch.test_build_id {
		test_builds::announce_updated(state, build_id).await;
	}
	Ok(true)
}

async fn fire_snooze(
	state: &ApiState,
	ticket_id: Uuid,
	expected: &SnoozeRelease,
	reason: &'static str
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	if SnoozeRelease::of(&ticket).as_ref() != Some(expected) {
		return Ok(false);
	}
	let ended = snooze::end(&txn, cipher, ticket, reason).await?;
	txn.commit().await?;
	snooze::after_end(state, &ended).await;
	Ok(true)
}

async fn fire_tracked(
	state: &ApiState,
	ticket_id: Uuid,
	id: i64,
	expected: &SnoozeRelease,
	issue_id: Option<Uuid>,
	reason: &'static str
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	let Some((key, release)) =
		tracked::reopen_on_release(&txn, id, ticket.id, expected, issue_id).await?
	else {
		return Ok(false);
	};
	let ended =
		snooze::end_tracked(&txn, cipher, ticket, &key, &release.version, reason).await?;
	txn.commit().await?;
	snooze::after_end(state, &ended).await;
	Ok(true)
}

pub(in crate::api) fn fix_text(
	incident: &support_incidents::Model,
	project: Option<&support_projects::Model>
) -> String {
	if let Some(message) = incident
		.fix_message
		.as_deref()
		.map(str::trim)
		.filter(|message| !message.is_empty())
	{
		return message.to_owned();
	}
	match (project, incident.fixed_in_version.as_deref()) {
		(Some(project), Some(version)) => copy::incident_fixed(&project.name, version),
		_ => copy::INCIDENT_FIXED_PLAIN.to_owned()
	}
}

pub(in crate::api) async fn send_incident_fix(
	state: &ApiState,
	incident: &support_incidents::Model,
	ticket_id: Uuid
) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let project = match incident.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(&state.database).await?,
		None => None
	};
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(false);
	};
	let Some(sent) = fix_ticket(
		&txn,
		cipher,
		&settings.support,
		incident,
		project.as_ref(),
		ticket
	)
	.await?
	else {
		return Ok(false);
	};
	txn.commit().await?;
	let ticket = &sent.delivered.ticket;
	after_deliver(state, &sent.delivered).await;
	state.support_runtime.agent_events().incident_updated(
		ticket,
		incident.id,
		"fix_sent"
	);
	snooze::wake_after(state, ticket, sent.wake, sent.moved).await;
	Ok(true)
}

pub(in crate::api) struct FixSent {
	pub(in crate::api) delivered: Delivered,
	pub(in crate::api) moved: bool,
	pub(in crate::api) wake: Option<&'static str>
}

/// Sends the incident's fix to the locked `ticket` once and resolves it. A
/// ticket with unfinished tracked issues leaves the incident unresolved
/// instead, so whoever works them still can.
pub(in crate::api) async fn fix_ticket(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	incident: &support_incidents::Model,
	project: Option<&support_projects::Model>,
	ticket: support_tickets::Model
) -> SupportResult<Option<FixSent>> {
	if ticket.incident_id != Some(incident.id) {
		return Ok(None);
	}
	let sent = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq(incidents::EVENT_KIND))
		.filter(Expr::cust_with_values(
			"support_events.data->>'action' = 'fix_sent' AND \
			 support_events.data->>'incident_id' = $1",
			[incident.id.to_string()]
		))
		.count(db)
		.await?;
	if sent > 0 {
		return Ok(None);
	}
	let text = fix_text(incident, project);
	let mut delivered = deliver(db, cipher, settings, ticket, &text).await?;
	let live = !matches!(
		delivered.ticket.status,
		SupportTicketStatus::Resolved | SupportTicketStatus::Closed
	);
	let mut moved = false;
	let mut wake = None;
	if live {
		let resolved = tickets::auto_resolve(
			db,
			delivered.ticket.clone(),
			SupportResolution::KnownIssue,
			None,
			None,
			"incident_fix",
			false
		)
		.await?;
		delivered.ticket = match resolved {
			Ok(resolved) => resolved,
			Err(kept) => {
				let left = incidents::leave(db, kept.ticket, None, "fix").await?;
				moved = left.moved;
				wake = left.wake;
				left.ticket
			}
		};
	}
	events::write(
		db,
		delivered.ticket.id,
		None,
		incidents::EVENT_KIND,
		json!({
			"action": "fix_sent",
			"incident_id": incident.id,
			"delivered": delivered.message.is_some(),
		})
	)
	.await?;
	Ok(Some(FixSent {
		delivered,
		moved,
		wake
	}))
}

/// Sends an incident's fix message to a ticket that is still in the incident
/// and was just linked to its issue, if the message was held back before.
async fn resend_held_fix(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	issue: &support_issues::Model,
	ticket: &support_tickets::Model
) -> Result<Option<Delivered>, DbErr> {
	let Some(incident_id) = ticket.incident_id else {
		return Ok(None);
	};
	if staff_link_since(db, ticket.id, issue.id).await?.is_none()
		|| issue_sync::fix_outdated(db, issue).await?
		|| !incidents::covers_issue(db, ticket, Some(issue.id)).await?
	{
		return Ok(None);
	}
	let Some(incident) = SupportIncidents::find_by_id(incident_id).one(db).await? else {
		return Ok(None);
	};
	let fixed = incident.fixed_in_version.as_deref();
	// the issue can have been closed again for a newer fix than the incident's
	let since = match &issue.fixed_in_version {
		Some(version) if !same_fix(fixed, version) => return Ok(None),
		Some(_) if fixed.is_some() => None,
		_ => issue.closed_at
	};
	let sent = SupportEvents::find()
		.filter(support_events::Column::Kind.eq(incidents::EVENT_KIND))
		.filter(Expr::cust_with_values(
			format!(
				"support_events.ticket_id IN {PLAYER_TICKETS_SQL} AND \
				 support_events.data->>'action' = 'fix_sent' AND \
				 support_events.data->>'incident_id' = $2"
			),
			[SqlValue::from(ticket.id), incident_id.to_string().into()]
		))
		.all(db)
		.await?;
	// without an attempt the incident still sends the message itself
	if !sent.iter().any(|event| {
		event.ticket_id == ticket.id
			&& since.is_none_or(|since| event.created_at >= since)
	}) || sent.iter().any(|event| event.data["delivered"] == true)
	{
		return Ok(None);
	}
	let told: Vec<String> = SupportReleaseWatches::find()
		.select_only()
		.column(support_release_watches::Column::Version)
		.filter(support_release_watches::Column::IssueId.eq(issue.id))
		.filter(Expr::cust_with_values(
			format!("support_release_watches.ticket_id IN {PLAYER_TICKETS_SQL}"),
			[ticket.id]
		))
		.filter(told_filter())
		.into_tuple()
		.all(db)
		.await?;
	let version = fixed.unwrap_or_default();
	if told.iter().any(|version| same_fix(fixed, version))
		|| told_by_incident(db, ticket.id, Some(issue.id), version, true).await?
	{
		return Ok(None);
	}
	let project = match incident.project_id {
		Some(id) => SupportProjects::find_by_id(id).one(db).await?,
		None => None
	};
	let text = fix_text(&incident, project.as_ref());
	let delivered = deliver_any_age(db, cipher, ticket.clone(), &text).await?;
	if delivered.message.is_none() {
		return Ok(None);
	}
	events::write(
		db,
		ticket.id,
		None,
		incidents::EVENT_KIND,
		json!({
			"action": "fix_sent",
			"incident_id": incident_id,
			"delivered": true,
			"by_link": true,
		})
	)
	.await?;
	Ok(Some(delivered))
}

pub(in crate::api) async fn after_staff_link(
	state: &ApiState,
	issue: &support_issues::Model,
	ticket_id: Uuid
) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, ticket_id).await? else {
		return Ok(());
	};
	let Some(delivered) = resend_held_fix(&txn, cipher, issue, &ticket).await? else {
		return Ok(());
	};
	txn.commit().await?;
	after_deliver(state, &delivered).await;
	Ok(())
}

fn shipped_match(
	bundles: bool,
	shipped_version: &str,
	shipped_mod: Option<&str>,
	version: &str,
	mod_id: Option<&str>
) -> bool {
	if bundles
		&& !mod_id
			.zip(shipped_mod)
			.is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
	{
		return false;
	}
	at_least(shipped_version, version)
}

pub(in crate::api) async fn shipped(
	state: &ApiState,
	project: &support_projects::Model,
	version: &str,
	mod_id: Option<&str>
) -> SupportResult<Fired> {
	let pending = pending(&state.database, project).await?;
	let bundles = project.release_source == SOURCE_BUNDLES;
	let mut fired = Fired::default();
	for watch in &pending.watches {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&watch.version,
			watch.mod_id.as_deref()
		) && fire_watch(state, watch.id).await?
		{
			fired.watches += 1;
		}
	}
	for (ticket, release) in &pending.snoozes {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&release.version,
			release.mod_id.as_deref()
		) && fire_snooze(state, ticket.id, release, snooze::ENDED_BY_SHIPPED).await?
		{
			fired.snoozes += 1;
		}
	}
	for (ticket, id, release) in &pending.tracked {
		if shipped_match(
			bundles,
			version,
			mod_id,
			&release.version,
			release.mod_id.as_deref()
		) && fire_tracked(state, ticket.id, *id, release, None, snooze::ENDED_BY_SHIPPED)
			.await?
		{
			fired.snoozes += 1;
		}
	}
	for (incident, attached) in &pending.incidents {
		let Some(fixed) = incident.fixed_in_version.as_deref() else {
			continue;
		};
		if !shipped_match(
			bundles,
			version,
			mod_id,
			fixed,
			incident.fixed_mod_id.as_deref()
		) {
			continue;
		}
		for ticket in attached {
			if send_incident_fix(state, incident, ticket.id).await? {
				fired.incident_tickets += 1;
			}
		}
	}
	Ok(fired)
}

/// The version that shipped can differ from the one the waiting watches name.
pub(in crate::api) async fn retarget_watches(
	db: &impl ConnectionTrait,
	issue: &support_issues::Model
) -> Result<(), DbErr> {
	SupportReleaseWatches::update_many()
		.col_expr(
			support_release_watches::Column::Version,
			Expr::value(issue.fixed_in_version.clone().unwrap_or_default())
		)
		.col_expr(
			support_release_watches::Column::ModId,
			Expr::value(issue.fixed_mod_id.clone())
		)
		.filter(support_release_watches::Column::IssueId.eq(issue.id))
		.filter(support_release_watches::Column::ProjectId.eq(issue.project_id))
		.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
		.filter(support_release_watches::Column::FiredAt.is_null())
		.exec(db)
		.await?;
	Ok(())
}

pub(in crate::api) async fn issue_shipped(
	state: &ApiState,
	project: &support_projects::Model,
	issue: &support_issues::Model,
	actor: i32
) -> SupportResult<Fired> {
	let project_id = project.id;
	issue_sync::settle(&state.database, issue.id, &[issue_sync::FIXED_VERSION]).await?;
	retarget_watches(&state.database, issue).await?;
	let linked: Vec<Uuid> = SupportTicketIssues::find()
		.filter(support_ticket_issues::Column::IssueId.eq(issue.id))
		.all(&state.database)
		.await?
		.into_iter()
		.map(|link| link.ticket_id)
		.collect();
	let owed: HashSet<Uuid> = owed(&state.database, issue.id)
		.await?
		.into_iter()
		.map(|watch| watch.id)
		.collect();
	let mut fired = Fired::default();
	for ticket_id in linked {
		let Some(ticket) = tickets::by_id(&state.database, ticket_id).await? else {
			continue;
		};
		if incidents::covers_issue(&state.database, &ticket, Some(issue.id)).await? {
			continue;
		}
		let (owed, watches): (Vec<_>, Vec<_>) = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::TicketId.eq(ticket.id))
			.filter(support_release_watches::Column::ProjectId.eq(project_id))
			.filter(support_release_watches::Column::Source.eq(SupportWatchSource::Issue))
			.filter(support_release_watches::Column::IssueId.eq(issue.id))
			.all(&state.database)
			.await?
			.into_iter()
			.partition(|watch| owed.contains(&watch.id));
		let mut open: Vec<Uuid> = watches
			.iter()
			.filter(|watch| watch.fired_at.is_none())
			.map(|watch| watch.id)
			.collect();
		if watches.is_empty() {
			let txn = state.database.begin().await?;
			let watch = support_release_watches::ActiveModel {
				id: Set(Uuid::now_v7()),
				ticket_id: Set(ticket.id),
				project_id: Set(project_id),
				mod_id: Set(issue.fixed_mod_id.clone()),
				version: Set(issue.fixed_in_version.clone().unwrap_or_default()),
				message: Set(None),
				source: Set(SupportWatchSource::Issue),
				test_build_id: Set(None),
				issue_id: Set(Some(issue.id)),
				created_at: Set(Utc::now().fixed_offset()),
				fired_at: Set(None)
			}
			.insert(&txn)
			.await?;
			events::write(
				&txn,
				ticket.id,
				Some(actor),
				WATCH_EVENT,
				json!({
					"action": "added",
					"watch_id": watch.id,
					"project_id": project_id,
					"version": watch.version,
					"source": SupportWatchSource::Issue,
					"issue_id": issue.id,
					"linked": (!owed.is_empty()).then_some(LINKED_AGAIN),
				})
			)
			.await?;
			txn.commit().await?;
			open.push(watch.id);
		}
		for watch_id in open {
			if fire_watch(state, watch_id).await? {
				fired.watches += 1;
			}
		}
	}
	for (id, ticket_id, release) in
		tracked::release_waits(&state.database, project_id, Some(issue.id)).await?
	{
		// Without a fixed version, staff's word that the fix is out is all there is.
		let reached = issue.fixed_in_version.as_deref().is_none_or(|version| {
			shipped_match(
				project.release_source == SOURCE_BUNDLES,
				version,
				issue.fixed_mod_id.as_deref(),
				&release.version,
				release.mod_id.as_deref()
			)
		});
		if reached
			&& fire_tracked(
				state,
				ticket_id,
				id,
				&release,
				Some(issue.id),
				snooze::ENDED_BY_SHIPPED
			)
			.await?
		{
			fired.snoozes += 1;
		}
	}
	Ok(fired)
}

#[cfg(test)]
mod tests {
	use std::slice;

	use chrono::Utc;
	use entities::{
		sea_orm_active_enums::SupportTicketStatus,
		support_issues,
		support_messages,
		support_release_watches,
		support_tickets
	};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{
		ColumnTrait,
		ConnectionTrait,
		Database,
		DatabaseConnection,
		DbBackend,
		EntityTrait,
		QueryFilter,
		QueryOrder,
		Statement
	};
	use serde_json::{from_value, json};
	use uuid::Uuid;

	use super::{
		Availability,
		SupportIssues,
		SupportMessages,
		SupportReleaseWatches,
		SupportSettings,
		SupportTickets,
		events,
		fire_locked,
		incidents,
		latest_of,
		resend_held_fix,
		retarget_watches,
		shipped_match,
		told_same_fix
	};
	use crate::{
		api::support::{copy, issue_sync, tickets},
		utils::encryption::MessageCipher
	};

	#[test]
	fn the_latest_modrinth_version_is_the_release() {
		let versions = json!([
			{
				"version_number": "1.3.9+1.8.9-ornithe",
				"game_versions": ["1.8.9"],
				"loaders": ["ornithe"]
			},
			{ "version_number": "v1.3.8" }
		]);
		assert_eq!(
			latest_of(&Availability::Modrinth(from_value(versions).unwrap())).as_deref(),
			Some("1.3.9")
		);
	}

	#[test]
	fn shipped_versions_cover_older_targets_and_bundles_need_the_mod() {
		assert!(shipped_match(false, "1.4.32", None, "1.4.31", None));
		assert!(!shipped_match(false, "1.4.30", None, "1.4.31", None));
		assert!(shipped_match(
			true,
			"2.0.0",
			Some("vanillahud"),
			"2.0.0",
			Some("VanillaHUD")
		));
		assert!(!shipped_match(
			true,
			"2.0.0",
			Some("polysprint"),
			"2.0.0",
			Some("vanillahud")
		));
		assert!(!shipped_match(
			true,
			"2.0.0",
			None,
			"2.0.0",
			Some("vanillahud")
		));
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn two_issues_fixed_in_one_release_tell_the_player_once() {
		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let [
			contact,
			ticket,
			other,
			project,
			told,
			same,
			later,
			elsewhere
		] = [(); 8].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status) \
			 VALUES ('{ticket}', '{contact}', 'discord', 'open'), ('{other}', \
			 '{contact}', 'discord', 'open'); INSERT INTO support_projects (id, slug, \
			 name) VALUES ('{project}', '{project}', 'Test'); INSERT INTO \
			 support_release_watches (id, ticket_id, project_id, mod_id, version, \
			 source, fired_at) VALUES ('{told}', '{ticket}', '{project}', 'test', \
			 'v1.3.9', 'issue', now()), ('{same}', '{ticket}', '{project}', 'Test', \
			 '1.3.9+26.4-fabric', 'issue', NULL), ('{later}', '{ticket}', '{project}', \
			 'test', '1.3.10', 'issue', NULL), ('{elsewhere}', '{other}', '{project}', \
			 'test', '1.3.9', 'issue', NULL); INSERT INTO support_events (ticket_id, \
			 kind, data) VALUES ('{ticket}', 'release_watch', '{{\"action\": \"fired\", \
			 \"watch_id\": \"{told}\", \"delivered\": true}}')"
		))
		.await
		.expect("test step");
		for (id, expected) in [(same, true), (later, false), (elsewhere, false)] {
			let watch = SupportReleaseWatches::find_by_id(id)
				.one(&db)
				.await
				.expect("test step")
				.expect("test step");
			assert_eq!(
				told_same_fix(&db, &watch, false).await.expect("test step"),
				expected
			);
		}
	}

	// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
	#[tokio::test]
	async fn linking_again_sends_a_fix_message_that_was_held_back() {
		use entities::{prelude::SupportDeliveries, support_deliveries};
		use sea_orm::PaginatorTrait;

		use crate::api::support::issue_sync::{EVENT_KIND, after_fix, linked_watches};

		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let cipher = MessageCipher::from_config(
			"a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"a"
		)
		.expect("valid config")
		.expect("keys set");
		let settings = SupportSettings::default();
		let [ticket, merged, project, first, second, unversioned, held] =
			[(); 7].map(|()| Uuid::new_v4());
		let [covered, incident, held_too, again] = [(); 4].map(|()| Uuid::new_v4());
		let [shared, held_here, told_there, newer] = [(); 4].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{ticket}', \
			 '{ticket}'); INSERT INTO support_tickets (id, contact_id, source, status) \
			 VALUES ('{ticket}', '{ticket}', 'discord', 'closed'), ('{merged}', \
			 '{ticket}', 'discord', 'closed'); INSERT INTO support_messages (ticket_id, \
			 author_kind, channel, content, created_at) VALUES ('{ticket}', 'contact', \
			 'discord', '', now() - interval '100 days'); INSERT INTO support_projects \
			 (id, slug, name, release_source) VALUES ('{project}', '{project}', 'Test', \
			 'modrinth'); INSERT INTO support_issues (id, project_id, repo, number, \
			 title, state, fixed_in_version) VALUES ('{first}', '{project}', \
			 'test/{first}', 1, 'Crash', 'closed_completed', '1.3.9'), ('{second}', \
			 '{project}', 'test/{second}', 1, 'Crash', 'closed_completed', '1.3.9'), \
			 ('{unversioned}', '{project}', 'test/{unversioned}', 1, 'Crash', \
			 'closed_completed', NULL); INSERT INTO support_release_watches (id, \
			 ticket_id, project_id, version, source, issue_id, fired_at) VALUES \
			 ('{held}', '{ticket}', '{project}', '', 'issue', '{unversioned}', now()); \
			 INSERT INTO support_events (ticket_id, kind, data) VALUES ('{ticket}', \
			 'release_watch', '{{\"action\": \"fired\", \"watch_id\": \"{held}\", \
			 \"delivered\": false}}')"
		))
		.await
		.expect("test step");
		let ticket = SupportTickets::find_by_id(ticket)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let issue = |id| {
			let db = &db;
			async move {
				SupportIssues::find_by_id(id)
					.one(db)
					.await
					.expect("test step")
					.expect("test step")
			}
		};
		let (mut first, second) = (issue(first).await, issue(second).await);
		let unversioned = issue(unversioned).await;
		let link = async |issue: &support_issues::Model| {
			db.execute_unprepared(&format!(
				"DELETE FROM support_ticket_issues WHERE ticket_id = '{0}' AND issue_id \
				 = '{1}'; INSERT INTO support_ticket_issues (ticket_id, issue_id) \
				 VALUES ('{0}', '{1}')",
				ticket.id, issue.id
			))
			.await
			.expect("test step");
			let reported = after_fix(&db, issue, &ticket, false, None)
				.await
				.expect("test step")
				.is_some();
			events::write(
				&db,
				ticket.id,
				None,
				EVENT_KIND,
				json!({ "action": "linked", "issue_id": issue.id })
			)
			.await
			.expect("test step");
			reported
		};
		let fire = async |issue: &support_issues::Model| {
			linked_watches(&db, issue, &ticket, None)
				.await
				.expect("test step");
			let mut sent = Vec::new();
			for watch in SupportReleaseWatches::find()
				.filter(support_release_watches::Column::IssueId.eq(issue.id))
				.filter(support_release_watches::Column::FiredAt.is_null())
				.all(&db)
				.await
				.expect("test step")
			{
				let delivered =
					fire_locked(&db, &cipher, &settings, &watch, &ticket, "Fixed")
						.await
						.expect("test step");
				sent.push(delivered.is_some_and(|delivered| {
					delivered.message.is_some() && delivered.discord
				}));
			}
			sent
		};

		assert_eq!(
			(link(&first).await, fire(&first).await),
			(false, vec![false])
		);
		// nothing but a new link sends it
		assert!(fire(&first).await.is_empty());
		assert_eq!(
			(link(&first).await, fire(&first).await),
			(false, vec![true])
		);
		assert!(fire(&first).await.is_empty());

		assert_eq!((link(&first).await, fire(&first).await), (true, vec![]));
		first.fixed_in_version = Some("v1.3.9".to_owned());
		assert_eq!((link(&first).await, fire(&first).await), (true, vec![]));
		// another issue fixed in the same release
		assert_eq!(
			(link(&second).await, fire(&second).await),
			(false, vec![false])
		);
		assert!(fire(&second).await.is_empty());
		assert!(!link(&unversioned).await);
		let due = linked_watches(&db, &unversioned, &ticket, None)
			.await
			.expect("test step");
		assert_eq!(due.len(), 1);
		// the incident's fix goes out while the retry waits for its release
		db.execute_unprepared(&format!(
			"INSERT INTO support_issues (id, project_id, repo, number, url, title, \
			 state, fixed_in_version) VALUES ('{covered}', '{project}', \
			 'test/{covered}', 1, 'https://github.com/test/{covered}', 'Crash', \
			 'closed_completed', '1.4.0'); INSERT INTO support_incidents (id, title, \
			 public_message, github_issue_url) VALUES ('{incident}', 'Crash', 'Crash', \
			 'https://github.com/test/{covered}'); INSERT INTO support_release_watches \
			 (id, ticket_id, project_id, version, source, issue_id, fired_at) VALUES \
			 ('{held_too}', '{0}', '{project}', '1.4.0', 'issue', '{covered}', now()); \
			 INSERT INTO support_events (ticket_id, kind, data) VALUES ('{0}', \
			 'release_watch', '{{\"action\": \"fired\", \"watch_id\": \
			 \"{held_too}\", \"delivered\": false}}')",
			ticket.id
		))
		.await
		.expect("test step");
		let covered = issue(covered).await;
		assert!(!link(&covered).await);
		let due = linked_watches(&db, &covered, &ticket, None)
			.await
			.expect("test step");
		assert_eq!(due.len(), 1);
		db.execute_unprepared(&format!(
			"INSERT INTO support_events (ticket_id, kind, data) VALUES ('{}', \
			 'incident', '{{\"action\": \"fix_sent\", \"incident_id\": \
			 \"{incident}\", \"delivered\": true}}')",
			ticket.id
		))
		.await
		.expect("test step");
		let covered_sent = fire(&covered).await;
		// another ticket of the player already got the message
		db.execute_unprepared(&format!(
			"INSERT INTO support_issues (id, project_id, repo, number, title, state, \
			 fixed_in_version) VALUES ('{shared}', '{project}', 'test/{shared}', 1, \
			 'Crash', 'closed_completed', '1.5.0'); INSERT INTO support_release_watches \
			 (id, ticket_id, project_id, version, source, issue_id, fired_at) VALUES \
			 ('{held_here}', '{0}', '{project}', '1.5.0', 'issue', '{shared}', now()), \
			 ('{told_there}', '{merged}', '{project}', '1.5.0', 'issue', '{shared}', \
			 now()); INSERT INTO support_events (ticket_id, kind, data) VALUES ('{0}', \
			 'release_watch', '{{\"action\": \"fired\", \"watch_id\": \"{held_here}\", \
			 \"delivered\": false}}'), ('{merged}', 'release_watch', '{{\"action\": \
			 \"fired\", \"watch_id\": \"{told_there}\", \"delivered\": true}}')",
			ticket.id
		))
		.await
		.expect("test step");
		let shared = issue(shared).await;
		assert_eq!(
			(link(&shared).await, fire(&shared).await),
			(false, vec![false])
		);
		// the other ticket's own watch for a fix that linking again already
		// sent
		db.execute_unprepared(&format!(
			"INSERT INTO support_release_watches (id, ticket_id, project_id, version, \
			 source, issue_id) VALUES ('{newer}', '{merged}', '{project}', '1.3.9', \
			 'issue', '{}')",
			first.id
		))
		.await
		.expect("test step");
		let newer = SupportReleaseWatches::find_by_id(newer)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		assert!(told_same_fix(&db, &newer, false).await.expect("test step"));
		// a merged ticket keeps its events when its watches move
		db.execute_unprepared(&format!(
			"UPDATE support_events SET ticket_id = '{merged}' WHERE ticket_id = '{}'",
			ticket.id
		))
		.await
		.expect("test step");
		assert_eq!(fire(&unversioned).await, [true]);
		assert_eq!(
			(link(&unversioned).await, fire(&unversioned).await),
			(true, vec![])
		);
		// two overlapping requests can both add a watch
		db.execute_unprepared(&format!(
			"INSERT INTO support_release_watches (id, ticket_id, project_id, version, \
			 source, issue_id) VALUES ('{again}', '{0}', '{project}', '', 'issue', \
			 '{1}'); INSERT INTO support_events (ticket_id, kind, data) VALUES ('{0}', \
			 'release_watch', '{{\"action\": \"added\", \"watch_id\": \"{again}\", \
			 \"linked\": \"again\"}}')",
			ticket.id, unversioned.id
		))
		.await
		.expect("test step");
		assert_eq!((covered_sent, fire(&unversioned).await), (vec![false], vec![false]));
		assert_eq!((link(&second).await, fire(&second).await), (true, vec![]));
		let deliveries = SupportDeliveries::find()
			.filter(support_deliveries::Column::TicketId.eq(ticket.id))
			.count(&db)
			.await
			.expect("test step");
		assert_eq!(deliveries, 2);
	}

	#[tokio::test]
	async fn the_last_shipped_fix_ends_the_wait_and_asks_the_player() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = &scratch.db;
		let first = scratch.issue("closed_completed").await;
		let last = scratch.issue("open").await;
		let ticket = scratch.ticket(scratch.contact().await, 90, None).await;
		scratch
			.run(format!(
				"UPDATE support_tickets SET status = 'on_hold' WHERE id = '{0}'; INSERT \
				 INTO support_events (ticket_id, kind, data) VALUES ('{0}', 'status', \
				 '{{\"to\": \"on_hold\", \"reason\": \"waiting_fix\"}}'); INSERT INTO \
				 support_ticket_issues (ticket_id, issue_id) VALUES ('{0}', '{1}'), \
				 ('{0}', '{2}')",
				ticket.id, first.id, last.id
			))
			.await;
		// the second fix is in the same release, so only its question goes out
		for (issue, said, status) in [
			(&first, "Fixed", SupportTicketStatus::OnHold),
			(&last, copy::FIX_SHIPPED_ASK, SupportTicketStatus::Pending)
		] {
			scratch
				.run(format!(
					"UPDATE support_issues SET state = 'closed_completed' WHERE id = \
					 '{}'",
					issue.id
				))
				.await;
			let held = tickets::by_id(db, ticket.id)
				.await
				.expect("test step")
				.expect("test step");
			issue_sync::add_watches(db, issue, slice::from_ref(&held), None, false)
				.await
				.expect("test step");
			assert_eq!(scratch.fire(&held).await, vec![true]);
			let sent = SupportMessages::find()
				.filter(support_messages::Column::TicketId.eq(ticket.id))
				.order_by_desc(support_messages::Column::Id)
				.one(db)
				.await
				.expect("test step")
				.expect("test step");
			let text = scratch.cipher.decrypt(&sent.content).expect("test step");
			assert_eq!(text, said);
			let after = tickets::by_id(db, ticket.id)
				.await
				.expect("test step")
				.expect("test step");
			assert_eq!(after.status, status);
			assert_eq!(
				after.pending_since.is_some(),
				status == SupportTicketStatus::Pending
			);
		}
	}

	struct Scratch {
		db: DatabaseConnection,
		cipher: MessageCipher,
		project: Uuid,
		staff: i32
	}

	impl Scratch {
		// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is
		// set.
		async fn open() -> Option<Self> {
			let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
			let db = Database::connect(url).await.expect("test step");
			Migrator::up(&db, None).await.expect("test step");
			let cipher = MessageCipher::from_config(
				"a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
				"a"
			)
			.expect("valid config")
			.expect("keys set");
			let project = Uuid::new_v4();
			let staff = db
				.query_one(Statement::from_string(
					DbBackend::Postgres,
					format!(
						"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{project}') \
						 RETURNING id"
					)
				))
				.await
				.expect("test step")
				.expect("test step")
				.try_get("", "id")
				.expect("test step");
			let scratch = Self {
				db,
				cipher,
				project,
				staff
			};
			scratch
				.run(format!(
					"INSERT INTO support_projects (id, slug, name, release_source) \
					 VALUES ('{project}', '{project}', 'Test', 'modrinth')"
				))
				.await;
			Some(scratch)
		}

		async fn run(&self, sql: String) {
			self.db.execute_unprepared(&sql).await.expect("test step");
		}

		async fn contact(&self) -> Uuid {
			let id = Uuid::new_v4();
			self.run(format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}')"
			))
			.await;
			id
		}

		async fn ticket(
			&self,
			contact: Uuid,
			silent_days: u32,
			incident: Option<Uuid>
		) -> support_tickets::Model {
			let id = Uuid::new_v4();
			let incident = incident.map_or("NULL".to_owned(), |id| format!("'{id}'"));
			self.run(format!(
				"INSERT INTO support_tickets (id, contact_id, source, status, \
				 incident_id) VALUES ('{id}', '{contact}', 'discord', 'closed', \
				 {incident}); INSERT INTO support_messages (ticket_id, author_kind, \
				 channel, content, created_at) VALUES ('{id}', 'contact', 'discord', \
				 '', now() - interval '{silent_days} days')"
			))
			.await;
			SupportTickets::find_by_id(id)
				.one(&self.db)
				.await
				.expect("test step")
				.expect("test step")
		}

		async fn issue(&self, state: &str) -> support_issues::Model {
			let id = Uuid::new_v4();
			self.run(format!(
				"INSERT INTO support_issues (id, project_id, repo, number, url, title, \
				 state, fixed_in_version) VALUES ('{id}', '{}', 'test/{id}', 1, \
				 'https://github.com/test/{id}/issues/1', 'Crash', '{state}', '1.3.9')",
				self.project
			))
			.await;
			SupportIssues::find_by_id(id)
				.one(&self.db)
				.await
				.expect("test step")
				.expect("test step")
		}

		async fn incident(&self, issue: &support_issues::Model) -> Uuid {
			let id = Uuid::new_v4();
			self.run(format!(
				"INSERT INTO support_incidents (id, title, project_id, status, \
				 public_message, github_issue_url, fixed_in_version) VALUES ('{id}', \
				 'Crash', '{}', 'fixed', 'Crash', \
				 'https://github.com/test/{}/issues/1', 'v1.3.9')",
				self.project, issue.id
			))
			.await;
			id
		}

		async fn fix_sent(&self, ticket: Uuid, incident: Uuid, delivered: bool) {
			events::write(
				&self.db,
				ticket,
				None,
				incidents::EVENT_KIND,
				json!({
					"action": "fix_sent",
					"incident_id": incident,
					"delivered": delivered,
				})
			)
			.await
			.expect("test step");
		}

		/// Without an actor, the support agent links the ticket.
		async fn only_link(
			&self,
			issue: &support_issues::Model,
			ticket: &support_tickets::Model,
			actor: Option<i32>
		) {
			let mut event = json!({ "action": "linked", "issue_id": issue.id });
			let mut run = "NULL".to_owned();
			if actor.is_none() {
				event["by"] = json!("agent");
				run = format!("'{}'", Uuid::new_v4());
			}
			self.unlink(issue, ticket).await;
			self.run(format!(
				"INSERT INTO support_ticket_issues (ticket_id, issue_id, agent_run_id) \
				 VALUES ('{}', '{}', {run})",
				ticket.id, issue.id
			))
			.await;
			events::write(&self.db, ticket.id, actor, issue_sync::EVENT_KIND, event)
				.await
				.expect("test step");
			issue_sync::linked_watches(&self.db, issue, ticket, actor)
				.await
				.expect("test step");
		}

		async fn unlink(
			&self,
			issue: &support_issues::Model,
			ticket: &support_tickets::Model
		) {
			self.run(format!(
				"DELETE FROM support_ticket_issues WHERE ticket_id = '{}' AND issue_id \
				 = '{}'",
				ticket.id, issue.id
			))
			.await;
		}

		async fn close(&self, issue: &support_issues::Model) {
			self.run(format!(
				"UPDATE support_issues SET closed_at = clock_timestamp() WHERE id = '{}'",
				issue.id
			))
			.await;
		}

		async fn move_to(
			&self,
			issue: &support_issues::Model,
			ticket: &support_tickets::Model
		) {
			self.unlink(issue, ticket).await;
			self.run(format!(
				"INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES ('{}', \
				 '{}')",
				ticket.id, issue.id
			))
			.await;
		}

		async fn link(
			&self,
			issue: &support_issues::Model,
			ticket: &support_tickets::Model,
			actor: Option<i32>
		) -> Vec<bool> {
			self.only_link(issue, ticket, actor).await;
			self.fire(ticket).await
		}

		async fn fire(&self, ticket: &support_tickets::Model) -> Vec<bool> {
			let mut sent = Vec::new();
			for watch in SupportReleaseWatches::find()
				.filter(support_release_watches::Column::TicketId.eq(ticket.id))
				.filter(support_release_watches::Column::FiredAt.is_null())
				.all(&self.db)
				.await
				.expect("test step")
			{
				let delivered = fire_locked(
					&self.db,
					&self.cipher,
					&SupportSettings::default(),
					&watch,
					ticket,
					"Fixed"
				)
				.await
				.expect("test step");
				sent.push(delivered.is_some_and(|delivered| delivered.message.is_some()));
			}
			sent
		}
	}

	#[tokio::test]
	async fn a_first_link_by_staff_reaches_players_who_went_silent() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let staff = Some(scratch.staff);
		let issue = scratch.issue("closed_completed").await;
		let incident = scratch.incident(&issue).await;

		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let by_agent = [
			scratch.link(&issue, &ticket, None).await,
			scratch.link(&issue, &ticket, None).await
		];

		let contact = scratch.contact().await;
		let [ticket, other] = [
			scratch.ticket(contact, 100, None).await,
			scratch.ticket(contact, 100, None).await
		];
		let by_staff = [
			scratch.link(&issue, &ticket, staff).await,
			scratch.link(&issue, &ticket, staff).await,
			scratch.link(&issue, &other, staff).await
		];

		// each ticket of a player who still writes gets the message, as always
		let contact = scratch.contact().await;
		let [ticket, other] = [
			scratch.ticket(contact, 1, None).await,
			scratch.ticket(contact, 1, None).await
		];
		let active = [
			scratch.link(&issue, &ticket, staff).await,
			scratch.link(&issue, &other, staff).await
		];
		// a message that was skipped here doesn't count for the next ticket
		let [old, recent] = [
			scratch.ticket(contact, 100, None).await,
			scratch.ticket(contact, 1, None).await
		];
		let after_skipped = [
			scratch.link(&issue, &old, staff).await,
			scratch.link(&issue, &recent, None).await
		];

		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		scratch.fix_sent(ticket.id, incident, true).await;
		let after_incident = scratch.link(&issue, &ticket, staff).await;

		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		scratch.only_link(&issue, &ticket, staff).await;
		scratch.unlink(&issue, &ticket).await;
		let mut undone = vec![scratch.fire(&ticket).await];
		scratch.only_link(&issue, &ticket, staff).await;
		undone.push(scratch.link(&issue, &ticket, None).await);

		// closing another issue as a duplicate of this one moves its tickets
		// here
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		scratch.only_link(&issue, &ticket, staff).await;
		scratch.move_to(&issue, &ticket).await;
		undone.push(scratch.fire(&ticket).await);
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		undone.push(scratch.link(&issue, &ticket, None).await);
		scratch.only_link(&issue, &ticket, staff).await;
		scratch.move_to(&issue, &ticket).await;
		undone.push(scratch.fire(&ticket).await);

		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let reopened = scratch.issue("closed_completed").await;
		scratch.only_link(&reopened, &ticket, staff).await;
		scratch
			.run(format!(
				"UPDATE support_issues SET state = 'open' WHERE id = '{}'",
				reopened.id
			))
			.await;
		undone.push(scratch.fire(&ticket).await);

		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let fixed_twice = scratch.issue("closed_completed").await;
		scratch.only_link(&fixed_twice, &ticket, staff).await;
		scratch.close(&fixed_twice).await;
		undone.push(scratch.fire(&ticket).await);
		// linking again while the issue was open still counts for the next fix
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		undone.push(scratch.link(&fixed_twice, &ticket, None).await);
		scratch.only_link(&fixed_twice, &ticket, staff).await;
		scratch
			.run(format!(
				"DELETE FROM support_release_watches WHERE ticket_id = '{}' AND \
				 fired_at IS NULL",
				ticket.id
			))
			.await;
		scratch.close(&fixed_twice).await;
		issue_sync::add_watches(
			&scratch.db,
			&fixed_twice,
			slice::from_ref(&ticket),
			None,
			false
		)
		.await
		.expect("test step");
		assert_eq!(scratch.fire(&ticket).await, [true]);

		// closed again, but nobody said which version has the new fix yet
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let mut closed_again = scratch.issue("closed_completed").await;
		undone.push(scratch.link(&closed_again, &ticket, None).await);
		scratch.close(&closed_again).await;
		issue_sync::ask(&scratch.db, issue_sync::FIXED_VERSION, &closed_again)
			.await
			.expect("test step");
		let unanswered = scratch.link(&closed_again, &ticket, staff).await;
		issue_sync::settle(&scratch.db, closed_again.id, &[issue_sync::FIXED_VERSION])
			.await
			.expect("test step");
		closed_again.fixed_in_version = Some("1.3.10".to_owned());
		issue_sync::add_watches(
			&scratch.db,
			&closed_again,
			slice::from_ref(&ticket),
			None,
			false
		)
		.await
		.expect("test step");
		let answered = scratch.fire(&ticket).await;

		assert_eq!((unanswered, answered), (vec![], vec![true]));
		// the same for a fix that shipped without a version
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let unversioned = scratch.issue("closed_completed").await;
		undone.push(scratch.link(&unversioned, &ticket, None).await);
		scratch
			.run(format!(
				"UPDATE support_release_watches SET version = '' WHERE issue_id = \
				 '{0}'; UPDATE support_issues SET fixed_in_version = NULL WHERE id = \
				 '{0}'",
				unversioned.id
			))
			.await;
		let unversioned = support_issues::Model {
			fixed_in_version: None,
			..unversioned
		};
		let ask = async || {
			issue_sync::ask(&scratch.db, issue_sync::FIXED_VERSION, &unversioned)
				.await
				.expect("test step");
		};
		ask().await;
		issue_sync::settle(&scratch.db, unversioned.id, &[issue_sync::FIXED_VERSION])
			.await
			.expect("test step");
		scratch.close(&unversioned).await;
		ask().await;
		let not_shipped = scratch.link(&unversioned, &ticket, staff).await;

		// the fix ships in another version than planned
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let mut moved_fix = scratch.issue("closed_completed").await;
		scratch.only_link(&moved_fix, &ticket, staff).await;
		moved_fix.fixed_in_version = Some("1.3.10".to_owned());
		retarget_watches(&scratch.db, &moved_fix)
			.await
			.expect("test step");
		let versions: Vec<String> = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::IssueId.eq(moved_fix.id))
			.all(&scratch.db)
			.await
			.expect("test step")
			.into_iter()
			.map(|watch| watch.version)
			.collect();

		assert_eq!((not_shipped, versions), (vec![], vec!["1.3.10".to_owned()]));
		assert_eq!(scratch.fire(&ticket).await, [true]);
		// staff only say that the new fix shipped, not in which version
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let unnamed = scratch.issue("closed_completed").await;
		scratch.only_link(&unnamed, &ticket, staff).await;
		let kept = issue_sync::forget_outdated_fix(&scratch.db, unnamed)
			.await
			.expect("test step");
		assert_eq!(kept.fixed_in_version.as_deref(), Some("1.3.9"));
		issue_sync::ask(&scratch.db, issue_sync::FIXED_VERSION, &kept)
			.await
			.expect("test step");
		let forgotten = issue_sync::forget_outdated_fix(&scratch.db, kept)
			.await
			.expect("test step");
		retarget_watches(&scratch.db, &forgotten)
			.await
			.expect("test step");
		let waiting = SupportReleaseWatches::find()
			.filter(support_release_watches::Column::IssueId.eq(forgotten.id))
			.one(&scratch.db)
			.await
			.expect("test step")
			.expect("test step")
			.version;

		// without a release source, only the same version shows that it shipped
		scratch
			.run(format!(
				"UPDATE support_projects SET release_source = 'none' WHERE id = '{}'",
				scratch.project
			))
			.await;
		let mut by_hand = scratch.issue("closed_completed").await;
		let shipped = scratch.ticket(scratch.contact().await, 1, None).await;
		assert_eq!(scratch.link(&by_hand, &shipped, staff).await, [true]);
		let mut due = Vec::new();
		for version in ["v1.3.9", "1.3.10"] {
			by_hand.fixed_in_version = Some(version.to_owned());
			let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
			let watches =
				issue_sync::linked_watches(&scratch.db, &by_hand, &ticket, staff)
					.await
					.expect("test step");
			due.push(watches.len());
		}
		// the issue moved to another project after the message was held back
		let ticket = scratch.ticket(scratch.contact().await, 100, None).await;
		let transferred = scratch.issue("closed_completed").await;
		undone.push(scratch.link(&transferred, &ticket, None).await);
		let project = Uuid::new_v4();
		scratch
			.run(format!(
				"INSERT INTO support_projects (id, slug, name, release_source) VALUES \
				 ('{project}', '{project}', 'Test', 'none'); UPDATE support_issues SET \
				 project_id = '{project}' WHERE id = '{}'",
				transferred.id
			))
			.await;
		let transferred = support_issues::Model {
			project_id: Some(project),
			..transferred
		};
		scratch.only_link(&transferred, &ticket, staff).await;
		due.push(
			issue_sync::linked_watches(&scratch.db, &transferred, &ticket, staff)
				.await
				.expect("test step")
				.len()
		);

		assert_eq!(
			(forgotten.fixed_in_version, waiting.as_str(), due),
			(None, "", vec![1, 0, 0])
		);
		assert_eq!(undone, [[false]; 11]);
		assert_eq!(by_agent, [vec![false], vec![]]);
		assert_eq!(by_staff, [vec![true], vec![], vec![false]]);
		assert_eq!(active, [[true], [true]]);
		assert_eq!(after_skipped, [[false], [true]]);
		assert_eq!(after_incident, [false]);
	}

	#[tokio::test]
	async fn linking_sends_an_incident_fix_that_was_held_back() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let staff = Some(scratch.staff);
		let issue = scratch.issue("closed_completed").await;
		let reopened = scratch.issue("open").await;
		let incident = scratch.incident(&issue).await;
		let resend = async |issue: &support_issues::Model,
		                    ticket: &support_tickets::Model| {
			scratch.only_link(issue, ticket, staff).await;
			resend_held_fix(&scratch.db, &scratch.cipher, issue, ticket)
				.await
				.expect("test step")
				.is_some_and(|delivered| delivered.message.is_some() && delivered.discord)
		};

		let contact = scratch.contact().await;
		let recent = scratch.ticket(contact, 1, None).await;
		scratch.only_link(&issue, &recent, None).await;
		let held = scratch.ticket(contact, 100, Some(incident)).await;
		scratch.fix_sent(held.id, incident, false).await;
		let other = scratch.ticket(contact, 100, Some(incident)).await;
		scratch.fix_sent(other.id, incident, false).await;
		// the incident still covers the issue, so linking adds no watch
		assert!(scratch.link(&issue, &held, staff).await.is_empty());
		let same_fix = scratch.incident(&issue).await;
		let in_same_fix = scratch.ticket(contact, 100, Some(same_fix)).await;
		scratch.fix_sent(in_same_fix.id, same_fix, false).await;
		let sent = [
			resend(&issue, &held).await,
			resend(&issue, &held).await,
			resend(&issue, &other).await,
			resend(&issue, &in_same_fix).await
		];

		let contact = scratch.contact().await;
		let unlinked = scratch.ticket(contact, 100, Some(incident)).await;
		scratch.fix_sent(unlinked.id, incident, false).await;
		let unlinked = resend_held_fix(&scratch.db, &scratch.cipher, &issue, &unlinked)
			.await
			.expect("test step");

		let waiting = scratch
			.ticket(scratch.contact().await, 100, Some(incident))
			.await;
		let delivered = scratch
			.ticket(scratch.contact().await, 100, Some(incident))
			.await;
		scratch.fix_sent(delivered.id, incident, true).await;
		let contact = scratch.contact().await;
		let told = scratch.ticket(contact, 1, None).await;
		assert_eq!(scratch.link(&issue, &told, staff).await, [true]);
		let told_elsewhere = scratch.ticket(contact, 100, Some(incident)).await;
		scratch.fix_sent(told_elsewhere.id, incident, false).await;
		let incident = scratch.incident(&reopened).await;
		let unfixed = scratch
			.ticket(scratch.contact().await, 100, Some(incident))
			.await;
		scratch.fix_sent(unfixed.id, incident, false).await;
		let mut closed_again = scratch.issue("closed_completed").await;
		let incident = scratch.incident(&closed_again).await;
		let outdated = scratch
			.ticket(scratch.contact().await, 100, Some(incident))
			.await;
		scratch.fix_sent(outdated.id, incident, false).await;
		issue_sync::ask(&scratch.db, issue_sync::FIXED_VERSION, &closed_again)
			.await
			.expect("test step");
		let unanswered = resend(&closed_again, &outdated).await;
		issue_sync::settle(&scratch.db, closed_again.id, &[issue_sync::FIXED_VERSION])
			.await
			.expect("test step");
		closed_again.fixed_in_version = Some("1.3.10".to_owned());
		// the new fix shipped without a version
		let unnamed = support_issues::Model {
			fixed_in_version: None,
			closed_at: Some(Utc::now().fixed_offset()),
			..closed_again.clone()
		};
		let not_sent = [
			resend(&issue, &waiting).await,
			resend(&issue, &delivered).await,
			resend(&issue, &told_elsewhere).await,
			resend(&reopened, &unfixed).await,
			unanswered,
			resend(&closed_again, &outdated).await,
			resend(&unnamed, &outdated).await
		];
		scratch.fix_sent(outdated.id, incident, false).await;
		assert!(resend(&unnamed, &outdated).await);
		let outage = scratch.incident(&closed_again).await;
		scratch
			.run(format!(
				"UPDATE support_incidents SET fixed_in_version = NULL WHERE id = \
				 '{outage}'"
			))
			.await;
		let after_outage = scratch
			.ticket(scratch.contact().await, 100, Some(outage))
			.await;
		scratch.fix_sent(after_outage.id, outage, false).await;
		closed_again.closed_at = Some(Utc::now().fixed_offset());
		assert!(!resend(&closed_again, &after_outage).await);

		assert!(unlinked.is_none());
		assert_eq!(sent, [true, false, false, false]);
		assert_eq!(scratch.fire(&recent).await, [false]);
		assert_eq!(not_sent, [false; 7]);
	}
}
