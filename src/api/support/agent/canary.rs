use std::{sync::Arc, time::Duration};

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{prelude::*, support_eval_runs, support_settings_history};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	FromQueryResult,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Statement
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	settings::{Settings, merge},
	support::{
		SupportError,
		SupportResult,
		agent::{
			pacing,
			quality::{self, Quality}
		},
		alerts,
		history,
		persona,
		settings::{AgentCanary, SupportAgentSettings},
		staff::{access::StaffGate, views::user_names}
	}
};

const SALT: &[u8] = b"support-agent-canary";
const DEFAULT_SHARE: u32 = 10;
const MIN_RESOLVED: i64 = 30;
const PROMOTE_DAYS: i64 = 3;
const PROMOTE_RESOLVED: i64 = 100;
const MAX_DAYS: i64 = 14;
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
const PROMPT_VERSION_KEY: &str = "support_agent.canary.prompt_version";
const REGRESSION: &str = "regression";

type ReadGate = StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;
type AdminGate = StaffGate<{ perm::ADMINISTRATOR }>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Assigned {
	pub(super) canary_id: Option<Uuid>,
	pub(super) prompt_version: Option<String>,
	pub(super) model: Option<String>
}

fn in_canary(canary: &AgentCanary, contact_id: Uuid) -> bool {
	let mut salt = SALT.to_vec();
	salt.extend_from_slice(canary.id.as_bytes());
	persona::percentile(contact_id, &salt) < canary.share
}

pub(super) fn assign(agent: &SupportAgentSettings, contact_id: Uuid) -> Assigned {
	match &agent.canary {
		Some(canary) if in_canary(canary, contact_id) => Assigned {
			canary_id: Some(canary.id),
			prompt_version: Some(canary.prompt_version.clone()),
			model: canary.model.clone().or_else(|| agent.live_model.clone())
		},
		_ => Assigned {
			canary_id: None,
			prompt_version: agent.live_prompt_version.clone(),
			model: agent.live_model.clone()
		}
	}
}

#[derive(Debug, FromQueryResult)]
struct CohortRow {
	canary: bool,
	resolved: i64,
	thumbs_down: i64,
	reopens: i64,
	replies: i64,
	flags: i64,
	harmful: i64
}

impl CohortRow {
	fn quality(&self) -> Quality {
		Quality {
			category: String::new(),
			resolved: self.resolved,
			thumbs_down: self.thumbs_down,
			reopens: self.reopens,
			replies: self.replies,
			flags: self.flags,
			harmful: self.harmful,
			reopen_base: self.resolved
		}
	}
}

const COHORTS: &str = "WITH cohort AS (
		SELECT a.ticket_id, COALESCE(bool_or(a.canary_id = $2), false) AS canary
		FROM support_agent_turns a
		WHERE a.started_at >= $1
		GROUP BY a.ticket_id
	), resolved AS (
		SELECT DISTINCT ON (c.ticket_id) c.ticket_id, c.canary, t.rating,
			e.created_at AS resolved_at
		FROM cohort c
		JOIN support_tickets t ON t.id = c.ticket_id
		JOIN support_events e ON e.ticket_id = c.ticket_id
		WHERE e.kind = 'status' AND e.data->>'to' = 'resolved'
		AND e.data->>'reason' = 'agent' AND e.created_at >= $1
		ORDER BY c.ticket_id, e.created_at
	), replies AS (
		SELECT c.canary,
			EXISTS (SELECT 1 FROM support_reviews v WHERE v.message_id = m.id
				AND v.source = 'flag') AS flagged
		FROM cohort c JOIN support_messages m ON m.ticket_id = c.ticket_id
		WHERE m.author_kind = 'agent' AND NOT m.internal AND m.delivery = 'sent'
		AND m.created_at >= $1
	), harmful AS (
		SELECT c.canary
		FROM cohort c JOIN support_reviews v ON v.ticket_id = c.ticket_id
		WHERE COALESCE(v.reviewed_at, v.created_at) >= $1
		AND (v.verdict = 'harmful' OR (v.flag_kind = 'unsafe' AND v.verdict IS NULL))
	)
	SELECT k.canary,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary) AS resolved,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary AND r.rating < 0)
			AS thumbs_down,
		(SELECT count(*) FROM resolved r WHERE r.canary = k.canary AND EXISTS (
			SELECT 1 FROM support_events o WHERE o.ticket_id = r.ticket_id
			AND o.kind = 'status' AND o.data->>'from' = 'resolved'
			AND o.data->>'to' = 'open' AND o.created_at > r.resolved_at
			AND o.created_at <= r.resolved_at + interval '7 days')) AS reopens,
		(SELECT count(*) FROM replies p WHERE p.canary = k.canary) AS replies,
		(SELECT count(*) FROM replies p WHERE p.canary = k.canary AND p.flagged) AS flags,
		(SELECT count(*) FROM harmful h WHERE h.canary = k.canary) AS harmful
	FROM (VALUES (true), (false)) AS k(canary)";

const QUEUE_REVIEWS: &str =
	"INSERT INTO support_reviews (id, ticket_id, source, created_at) SELECT \
	 gen_random_uuid(), t.id, 'canary', now() FROM support_tickets t WHERE EXISTS \
	 (SELECT 1 FROM support_agent_turns a WHERE a.ticket_id = t.id AND a.canary_id = \
	 $1) AND EXISTS (SELECT 1 FROM support_events e WHERE e.ticket_id = t.id AND e.kind \
	 = 'status' AND e.data->>'to' = 'resolved' AND e.created_at >= $2) AND NOT EXISTS \
	 (SELECT 1 FROM support_reviews r WHERE r.ticket_id = t.id AND r.source = 'canary' \
	 AND r.created_at >= $2)";

#[derive(Debug, Clone)]
struct Cohorts {
	canary: Quality,
	live: Quality
}

async fn cohorts(
	db: &impl ConnectionTrait,
	canary: &AgentCanary
) -> Result<Cohorts, DbErr> {
	let rows = CohortRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		COHORTS,
		[canary.started_at.fixed_offset().into(), canary.id.into()]
	))
	.all(db)
	.await?;
	let pick = |wanted: bool| {
		rows.iter()
			.find(|row| row.canary == wanted)
			.map(CohortRow::quality)
			.unwrap_or_default()
	};
	Ok(Cohorts {
		canary: pick(true),
		live: pick(false)
	})
}

fn crossed(cohorts: &Cohorts) -> Option<&'static str> {
	if cohorts.canary.harmful > 0 {
		return Some("harmful");
	}
	if cohorts.canary.resolved < MIN_RESOLVED {
		return None;
	}
	let live = &cohorts.live;
	let baseline = (live.reopen_base > 0).then(|| live.reopen_rate());
	quality::crossed(&cohorts.canary, baseline)
}

fn promotable(canary: &AgentCanary, cohorts: &Cohorts, now: DateTime<Utc>) -> bool {
	now - canary.started_at >= TimeDelta::days(PROMOTE_DAYS)
		&& cohorts.canary.resolved >= PROMOTE_RESOLVED
		&& crossed(cohorts).is_none()
}

pub(in crate::api) async fn queue_reviews(
	db: &impl ConnectionTrait,
	canary: &AgentCanary
) -> Result<(), DbErr> {
	db.execute(Statement::from_sql_and_values(
		DbBackend::Postgres,
		QUEUE_REVIEWS,
		[canary.id.into(), canary.started_at.fixed_offset().into()]
	))
	.await?;
	Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
	Start,
	Stop,
	Promote,
	Rollback,
	Expired
}

impl End {
	fn reason(self) -> &'static str {
		match self {
			Self::Start => "canary_start",
			Self::Stop => "canary_stop",
			Self::Promote => "canary_promote",
			Self::Rollback => "canary_rollback",
			Self::Expired => "canary_expired"
		}
	}
}

async fn change(
	state: &ApiState,
	actor: Option<i32>,
	patch: Value,
	why: End,
	extra: Map<String, Value>,
	guard: impl FnOnce(&SupportAgentSettings) -> SupportResult<()>
) -> SupportResult<(Arc<Settings>, Arc<Settings>)> {
	let (before, after) = state.settings.update_with(
		|value| {
			if let Some(section) = value.get_mut("support_agent") {
				merge(section, patch);
			}
		},
		|before, _| guard(&before.support_agent)
	)?;
	let mut data = extra;
	data.insert(
		"via".to_owned(),
		json!(if actor.is_some() { "panel" } else { "system" })
	);
	data.insert("reason".to_owned(), json!(why.reason()));
	history::record_or_log(state, &before, &after, actor, Value::Object(data)).await;
	Ok((before, after))
}

fn same_canary(id: Uuid) -> impl FnOnce(&SupportAgentSettings) -> SupportResult<()> {
	move |agent| match &agent.canary {
		Some(canary) if canary.id == id => Ok(()),
		_ => Err(no_canary())
	}
}

fn no_canary() -> SupportError {
	SupportError::conflict("no_canary", "No canary is running")
}

fn numbers(cohorts: &Cohorts) -> Value {
	let side = |quality: &Quality| {
		json!({
			"resolved": quality.resolved,
			"thumbs_down": quality.thumbs_down_rate(),
			"flags": quality.flag_rate(),
			"reopens": quality.reopen_rate(),
			"harmful": quality.harmful,
		})
	};
	json!({ "canary": side(&cohorts.canary), "live": side(&cohorts.live) })
}

async fn end_on_its_own(
	state: &ApiState,
	canary: &AgentCanary,
	why: End,
	limit: Option<&'static str>,
	cohorts: &Cohorts
) -> SupportResult<()> {
	let mut extra = Map::new();
	extra.insert("canary_id".to_owned(), json!(canary.id));
	extra.insert("prompt_version".to_owned(), json!(canary.prompt_version));
	extra.insert("limit".to_owned(), json!(limit));
	extra.insert("numbers".to_owned(), numbers(cohorts));
	change(
		state,
		None,
		json!({ "canary": null }),
		why,
		extra,
		same_canary(canary.id)
	)
	.await?;
	let kind = match why {
		End::Rollback => alerts::AGENT_CANARY_ROLLBACK,
		_ => alerts::AGENT_CANARY_EXPIRED
	};
	tracing::warn!(
		prompt_version = canary.prompt_version,
		model = canary.model,
		limit,
		reason = why.reason(),
		"the agent canary ended on its own"
	);
	pacing::raise(
		state,
		kind,
		json!({
			"canary_id": canary.id,
			"prompt_version": canary.prompt_version,
			"model": canary.model,
			"limit": limit,
			"numbers": numbers(cohorts),
		})
	)
	.await?;
	Ok(())
}

pub(in crate::api) async fn check(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let Some(canary) = settings.support_agent.canary.clone() else {
		return Ok(());
	};
	let db = &state.database;
	queue_reviews(db, &canary).await?;
	let cohorts = cohorts(db, &canary).await?;
	if let Some(limit) = crossed(&cohorts) {
		return end_on_its_own(state, &canary, End::Rollback, Some(limit), &cohorts)
			.await;
	}
	if Utc::now() - canary.started_at >= TimeDelta::days(MAX_DAYS) {
		return end_on_its_own(state, &canary, End::Expired, None, &cohorts).await;
	}
	Ok(())
}

pub(in crate::api) async fn check_now(state: &ApiState) {
	if state.settings.get().support_agent.canary.is_none() {
		return;
	}
	if let Err(error) = check(state).await {
		tracing::warn!(%error, "the agent canary check failed");
	}
}

pub(in crate::api) fn spawn_canary_check(state: ApiState) {
	tokio::spawn(async move {
		let mut every = interval(CHECK_EVERY);
		every.set_missed_tick_behavior(MissedTickBehavior::Delay);
		every.tick().await;
		loop {
			every.tick().await;
			check_now(&state).await;
		}
	});
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CohortView {
	resolved: i64,
	thumbs_down: Option<f64>,
	flags: Option<f64>,
	reopens: Option<f64>,
	harmful: i64
}

impl CohortView {
	fn new(quality: &Quality) -> Self {
		let share =
			|part: i64, whole: i64| (whole > 0).then(|| quality::share(part, whole));
		Self {
			resolved: quality.resolved,
			thumbs_down: share(quality.thumbs_down, quality.resolved),
			flags: share(quality.flags, quality.replies),
			reopens: share(quality.reopens, quality.reopen_base),
			harmful: quality.harmful
		}
	}
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct RunningCanary {
	id: Uuid,
	prompt_version: String,
	model: Option<String>,
	share: u32,
	started_at: DateTime<Utc>,
	started_by: Option<i32>,
	started_by_name: Option<String>,
	day: i64,
	max_days: i64,
	canary: CohortView,
	live: CohortView,
	judged: bool,
	crossed: Option<&'static str>,
	promote_from: DateTime<Utc>,
	promote_resolved: i64,
	can_promote: bool,
	gate_passed: Option<bool>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EndedCanary {
	prompt_version: Option<String>,
	ended_at: DateTime<FixedOffset>,
	reason: Option<String>,
	ended_by: Option<i32>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct CanaryState {
	live_prompt_version: Option<String>,
	live_model: Option<String>,
	running: Option<RunningCanary>,
	last_ended: Option<EndedCanary>
}

async fn gate_passed(
	db: &impl ConnectionTrait,
	prompt_version: &str
) -> Result<Option<bool>, DbErr> {
	Ok(SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.filter(support_eval_runs::Column::PromptVersion.eq(prompt_version))
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id)
		.one(db)
		.await?
		.map(|run| run.passed))
}

fn ran_model(run: &support_eval_runs::Model, model: &str) -> bool {
	let tier = pacing::models_for(0).contains(&model);
	run.summary
		.get("models")
		.and_then(Value::as_array)
		.is_some_and(|models| {
			models.iter().filter_map(Value::as_str).any(|ran| {
				ran == model || (tier && ran.split('-').any(|part| part == model))
			})
		})
}

async fn gate_for(
	db: &impl ConnectionTrait,
	prompt_version: &str,
	model: Option<&str>,
	live_version: Option<&str>
) -> Result<Option<bool>, DbErr> {
	let mut select = SupportEvalRuns::find()
		.filter(support_eval_runs::Column::Kind.eq(REGRESSION))
		.filter(support_eval_runs::Column::PromptVersion.eq(prompt_version));
	if let Some(live) = live_version {
		select = select.filter(support_eval_runs::Column::BaselineVersion.eq(live));
	}
	let runs = select
		.order_by_desc(support_eval_runs::Column::CreatedAt)
		.order_by_desc(support_eval_runs::Column::Id)
		.limit(MAX_OPTIONS as u64)
		.all(db)
		.await?;
	Ok(runs
		.iter()
		.find(|run| model.is_none_or(|model| ran_model(run, model)))
		.map(|run| run.passed))
}

async fn last_ended(db: &impl ConnectionTrait) -> Result<Option<EndedCanary>, DbErr> {
	Ok(SupportSettingsHistory::find()
		.filter(support_settings_history::Column::Key.eq(PROMPT_VERSION_KEY))
		.filter(support_settings_history::Column::After.is_null())
		.order_by_desc(support_settings_history::Column::Id)
		.one(db)
		.await?
		.map(|row| EndedCanary {
			prompt_version: row
				.before
				.as_ref()
				.and_then(Value::as_str)
				.map(str::to_owned),
			ended_at: row.created_at,
			reason: row
				.data
				.as_ref()
				.and_then(|data| data.get("reason"))
				.and_then(Value::as_str)
				.map(str::to_owned),
			ended_by: row.actor_user_id
		}))
}

async fn state_of(
	state: &ApiState,
	agent: &SupportAgentSettings
) -> SupportResult<CanaryState> {
	let db = &state.database;
	let running = match &agent.canary {
		Some(canary) => {
			let cohorts = cohorts(db, canary).await?;
			let now = Utc::now();
			let names = user_names(db, canary.started_by).await?;
			Some(RunningCanary {
				id: canary.id,
				prompt_version: canary.prompt_version.clone(),
				model: canary.model.clone(),
				share: canary.share,
				started_at: canary.started_at,
				started_by: canary.started_by,
				started_by_name: canary.started_by.and_then(|id| names.get(&id)).cloned(),
				day: ((now - canary.started_at).num_days() + 1).clamp(1, MAX_DAYS),
				max_days: MAX_DAYS,
				canary: CohortView::new(&cohorts.canary),
				live: CohortView::new(&cohorts.live),
				judged: cohorts.canary.resolved >= MIN_RESOLVED,
				crossed: crossed(&cohorts),
				promote_from: canary.started_at + TimeDelta::days(PROMOTE_DAYS),
				promote_resolved: PROMOTE_RESOLVED,
				can_promote: promotable(canary, &cohorts, now),
				gate_passed: gate_passed(db, &canary.prompt_version).await?
			})
		}
		None => None
	};
	Ok(CanaryState {
		live_prompt_version: agent.live_prompt_version.clone(),
		live_model: agent.live_model.clone(),
		running,
		last_ended: last_ended(db).await?
	})
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportAgentCanary")
		.summary("The prompt or model canary")
		.description(
			"`running` is the canary in force, or `null`. Its `canary` and `live` \
			 numbers cover tickets the agent worked since it started, split by whether \
			 the contact is in the canary: agent resolutions, thumbs-downs as a share \
			 of them, flagged replies as a share of agent replies, reopens within 7 \
			 days as a share of resolutions (`null` where there's nothing to divide by) \
			 and harmful flags or verdicts. `judged` turns on at 30 canary resolutions; \
			 from then on the hourly check rolls the canary back when `crossed` names a \
			 limit (`harmful` rolls back at any count). `can_promote` needs \
			 `promote_from` passed, `promote_resolved` resolutions and no limit \
			 crossed. `gate_passed` is the latest regression run for the canary's \
			 `prompt_version` (`null` without one). `last_ended` is the most recent \
			 canary that ended, with the settings history `reason` (`canary_promote`, \
			 `canary_stop`, `canary_rollback` or `canary_expired`). \
			 `live_prompt_version` and `live_model` are what every other turn runs \
			 (`null` is the agent's own default). Requires `VIEW_SUPPORT` or \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn get(
	State(state): State<ApiState>,
	_staff: ReadGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	Ok(Json(state_of(&state, &settings.support_agent).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct StartBody {
	prompt_version: String,
	model: Option<String>,
	share: Option<u32>
}

fn label(field: &str, value: &str) -> SupportResult<String> {
	let value = value.trim();
	if value.is_empty() || value.chars().count() > AgentCanary::MAX_LABEL {
		return Err(SupportError::invalid(format!(
			"{field} needs 1 to 100 characters"
		)));
	}
	Ok(value.to_owned())
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportAgentCanary")
		.summary("Start a prompt or model canary")
		.description(
			"Runs `prompt_version`, and `model` when given, on `share` percent of \
			 contacts (default 10, at most 50), picked by a hash of the contact ID with \
			 the canary's own salt. A contact stays in or out for the whole canary. \
			 Turn starts tell the agent which version to run. Every resolved ticket a \
			 canary turn worked goes to the review queue with source `canary`. Writes \
			 `support_agent.canary` with a settings history row (`reason: \
			 canary_start`). `409 canary_running` while one runs, `409 already_live` \
			 when the version is the live one, `409 gate_failed` when the latest \
			 regression run for this prompt version and model against the live version \
			 failed, `409 gate_not_run` when there is no such run. Requires \
			 `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate,
	Json(body): Json<StartBody>
) -> SupportResult<Json<CanaryState>> {
	let prompt_version = label("prompt_version", &body.prompt_version)?;
	let model = match body.model.as_deref().map(str::trim) {
		Some("") | None => None,
		Some(model) => Some(label("model", model)?)
	};
	let share = body.share.unwrap_or(DEFAULT_SHARE);
	if !(1..=50).contains(&share) {
		return Err(SupportError::invalid("share must be between 1 and 50"));
	}
	let agent = state.settings.get().support_agent.clone();
	let gate_model = model.clone().or_else(|| agent.live_model.clone());
	match gate_for(
		&state.database,
		&prompt_version,
		gate_model.as_deref(),
		agent.live_prompt_version.as_deref()
	)
	.await?
	{
		Some(true) => {}
		Some(false) => {
			return Err(SupportError::conflict(
				"gate_failed",
				"The latest regression run for this version scored lower than the live one"
			));
		}
		None => {
			return Err(SupportError::conflict(
				"gate_not_run",
				"Run the regression set for this version and model against the live one \
				 first"
			));
		}
	}
	let canary = AgentCanary {
		id: Uuid::now_v7(),
		prompt_version: prompt_version.clone(),
		model: model.clone(),
		share,
		started_at: Utc::now(),
		started_by: Some(staff.user.id)
	};
	let patch = json!({ "canary": canary });
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		patch,
		End::Start,
		Map::new(),
		|agent| {
			if agent.canary.is_some() {
				return Err(SupportError::conflict(
					"canary_running",
					"A canary is already running. Stop or promote it first."
				));
			}
			let same_model = model.is_none() || model == agent.live_model;
			if agent.live_prompt_version.as_deref() == Some(prompt_version.as_str())
				&& same_model
			{
				return Err(SupportError::conflict(
					"already_live",
					"That version is already live"
				));
			}
			Ok(())
		}
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		model = canary.model,
		share,
		"Started an agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}

pub(super) fn delete_doc(op: TransformOperation) -> TransformOperation {
	op.id("stopSupportAgentCanary")
		.summary("Stop the canary")
		.description(
			"Ends the canary without promoting it. Every contact is back on the live \
			 version from their next turn. Writes a settings history row (`reason: \
			 canary_stop`). `409 no_canary` when none runs. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn delete(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	let canary = settings
		.support_agent
		.canary
		.clone()
		.ok_or_else(no_canary)?;
	let mut extra = Map::new();
	extra.insert("canary_id".to_owned(), json!(canary.id));
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		json!({ "canary": null }),
		End::Stop,
		extra,
		same_canary(canary.id)
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		"Stopped the agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}

pub(super) fn promote_doc(op: TransformOperation) -> TransformOperation {
	op.id("promoteSupportAgentCanary")
		.summary("Make the canary live for everyone")
		.description(
			"Once the canary has run 3 days and has 100 resolved tickets with no limit \
			 crossed, its `prompt_version` (and `model`, when it set one) becomes \
			 `live_prompt_version` (and `live_model`) and the canary ends. Writes \
			 settings history rows (`reason: canary_promote`). `409 no_canary` when \
			 none runs, `409 not_ready` before it qualifies. Requires `ADMINISTRATOR`."
		)
		.tag("support")
}

pub(super) async fn promote(
	State(state): State<ApiState>,
	StaffGate(staff): AdminGate
) -> SupportResult<Json<CanaryState>> {
	let settings = state.settings.get();
	let canary = settings
		.support_agent
		.canary
		.clone()
		.ok_or_else(no_canary)?;
	let cohorts = cohorts(&state.database, &canary).await?;
	if !promotable(&canary, &cohorts, Utc::now()) {
		return Err(SupportError::conflict(
			"not_ready",
			"A canary can be promoted after 3 days and 100 resolved tickets with no \
			 limit crossed"
		));
	}
	let mut patch = json!({
		"canary": null,
		"live_prompt_version": canary.prompt_version,
	});
	if let (Some(model), Value::Object(fields)) = (&canary.model, &mut patch) {
		fields.insert("live_model".to_owned(), json!(model));
	}
	let mut extra = Map::new();
	extra.insert("canary_id".to_owned(), json!(canary.id));
	extra.insert("numbers".to_owned(), numbers(&cohorts));
	let (_, after) = change(
		&state,
		Some(staff.user.id),
		patch,
		End::Promote,
		extra,
		same_canary(canary.id)
	)
	.await?;
	tracing::info!(
		by = staff.user.id,
		prompt_version = canary.prompt_version,
		model = canary.model,
		"Promoted the agent canary"
	);
	Ok(Json(state_of(&state, &after.support_agent).await?))
}
