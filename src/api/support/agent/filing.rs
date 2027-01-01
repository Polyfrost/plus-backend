//! One more turn after a handoff, in which the agent only files or links the
//! bug. The ticket stays with staff.

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_agent_turns,
	support_alerts,
	support_issues,
	support_ticket_issues,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Select,
	Set,
	sea_query::Expr
};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		agent::pacing,
		alerts,
		guardrails::{self, HUMAN_ONLY},
		screening::SCREENED,
		settings::SupportAgentSettings
	}
};

pub(in crate::api) const WAKE: &str = "file_bug";
/// The key in a handoff event's data that says the handoff came with a filing
/// turn.
pub(super) const OFFERED: &str = "filing";
const CATEGORIES: [&str; 2] = ["bug", "crash"];
/// The first turn and two retries.
const MAX_TURNS: u64 = 3;
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(2);
const MISSED_AFTER: TimeDelta = TimeDelta::hours(1);

const NO_ISSUE: &str = "NOT EXISTS (SELECT 1 FROM support_ticket_issues l JOIN \
                        support_issues i ON i.id = l.issue_id WHERE l.ticket_id = \
                        support_tickets.id AND i.gone_at IS NULL)";
pub(super) const NO_LIVE_TURN: &str = "NOT EXISTS (SELECT 1 FROM support_agent_turns a \
                                       WHERE a.ticket_id = support_tickets.id AND \
                                       a.ended_at IS NULL AND a.started_at > $1)";
const WAITED: &str = "GREATEST(support_tickets.filing_since, (SELECT MAX(a.ended_at) \
                      FROM support_agent_turns a WHERE a.ticket_id = \
                      support_tickets.id)) < $1";
const HANDED_BEFORE: &str = "(SELECT h.created_at FROM support_events h WHERE \
                             h.ticket_id = support_tickets.id AND h.kind = 'handoff' \
                             AND h.data->>'filing' = 'true' ORDER BY h.id DESC LIMIT 1) \
                             < $1";
const DRAFTED: &str =
	"EXISTS (SELECT 1 FROM support_ticket_issues l JOIN support_issues i ON i.id = \
	 l.issue_id JOIN support_agent_turns a ON a.ticket_id = l.ticket_id WHERE \
	 l.ticket_id = support_tickets.id AND i.id = $1 AND a.filing AND NOT a.whisper AND \
	 i.created_at BETWEEN a.started_at AND COALESCE(a.ended_at, now()))";
const NEVER_ALERTED: &str = "NOT EXISTS (SELECT 1 FROM support_alerts n WHERE n.kind = \
                             $1 AND n.data->>'ticket_id' = support_tickets.id::text)";

fn files(ticket: &support_tickets::Model) -> bool {
	ticket
		.category
		.as_deref()
		.is_some_and(|category| CATEGORIES.contains(&category))
}

pub(super) fn offered(ticket: &support_tickets::Model) -> bool {
	ticket.filing_since.is_some()
		&& files(ticket)
		&& ticket.status != SupportTicketStatus::Closed
		&& ticket.assignment != Some(SupportAssignment::Agent)
		&& ticket.solve_check.is_none()
		&& ticket.info_gathering_since.is_none()
}

pub(super) fn filing_only() -> SupportError {
	SupportError::conflict(
		"filing_only",
		"Staff have this ticket. This turn can only file or link the bug and write notes"
	)
}

pub(super) async fn has_issue(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket_id))
		.filter(support_issues::Column::GoneAt.is_null())
		.count(db)
		.await?
		> 0)
}

/// Whether a filing turn left this draft on a ticket that staff still have.
pub(in crate::api::support) async fn drafted(
	db: &impl ConnectionTrait,
	issue_id: Uuid
) -> Result<bool, DbErr> {
	Ok(SupportTickets::find()
		.filter(
			support_tickets::Column::Status
				.is_not_in([SupportTicketStatus::Resolved, SupportTicketStatus::Closed])
		)
		.filter(Expr::cust_with_values(DRAFTED, [issue_id]))
		.count(db)
		.await?
		> 0)
}

/// Whether handing `ticket` over for `reason` leaves a bug to file. A safety
/// reason, human-only work and a screening flag keep the agent off the ticket.
pub(super) async fn due(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	reason: &str
) -> Result<bool, DbErr> {
	Ok(!guardrails::safety_reason(reason)
		&& reason != HUMAN_ONLY
		&& reason != SCREENED
		&& files(ticket)
		&& !has_issue(db, ticket.id).await?)
}

pub(super) async fn offer(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.filing_since = Set(Some(Utc::now().fixed_offset()));
	active.update(db).await
}

pub(super) async fn cancel(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.filing_since = Set(None);
	active.update(db).await
}

/// Ends the offer once a filing turn finished, or once its retries are used up.
pub(super) async fn turn_ended(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	turn: &support_agent_turns::Model
) -> Result<support_tickets::Model, DbErr> {
	let Some(since) = ticket
		.filing_since
		.filter(|since| turn.started_at >= *since)
	else {
		return Ok(ticket);
	};
	if turn.failed {
		let turns = SupportAgentTurns::find()
			.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
			.filter(support_agent_turns::Column::Filing.eq(true))
			.filter(support_agent_turns::Column::Whisper.eq(false))
			.filter(support_agent_turns::Column::StartedAt.gte(since))
			.count(db)
			.await?;
		if turns < MAX_TURNS {
			return Ok(ticket);
		}
	}
	cancel(db, ticket).await
}

/// Counted apart from the agent's other turns, so filing and answering whispers
/// never use up the hourly cap of a ticket whose player is waiting.
pub(super) async fn turns_last_hour(
	db: &impl ConnectionTrait,
	now: DateTime<Utc>
) -> Result<u64, DbErr> {
	SupportAgentTurns::find()
		.filter(support_agent_turns::Column::Filing.eq(true))
		.filter(
			support_agent_turns::Column::StartedAt
				.gt((now - TimeDelta::hours(1)).fixed_offset())
		)
		.count(db)
		.await
}

pub(super) fn lock_cutoff(agent: &SupportAgentSettings) -> DateTime<FixedOffset> {
	let lock = i64::try_from(agent.turn_lock_secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.unwrap_or(TimeDelta::minutes(5));
	(Utc::now() - lock).fixed_offset()
}

fn unfiled(agent: &SupportAgentSettings) -> Select<SupportTickets> {
	SupportTickets::find()
		.filter(support_tickets::Column::Category.is_in(CATEGORIES))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust(
			"support_tickets.assignment IS DISTINCT FROM 'agent'"
		))
		.filter(Expr::cust(NO_ISSUE))
		.filter(Expr::cust_with_values(NO_LIVE_TURN, [lock_cutoff(agent)]))
}

/// Tickets with a filing turn left that no turn is running on, oldest first.
pub(super) fn pending(agent: &SupportAgentSettings) -> Select<SupportTickets> {
	unfiled(agent)
		.filter(support_tickets::Column::FilingSince.is_not_null())
		.filter(support_tickets::Column::SolveCheck.is_null())
		.filter(support_tickets::Column::InfoGatheringSince.is_null())
		.order_by_asc(support_tickets::Column::FilingSince)
}

async fn retryable(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings
) -> Result<Vec<support_tickets::Model>, DbErr> {
	pending(agent)
		.filter(Expr::cust_with_values(WAITED, [
			(Utc::now() - RETRY_AFTER).fixed_offset()
		]))
		.all(db)
		.await
}

async fn missed(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings
) -> Result<Vec<support_tickets::Model>, DbErr> {
	unfiled(agent)
		.filter(Expr::cust_with_values(HANDED_BEFORE, [(Utc::now()
			- MISSED_AFTER)
			.fixed_offset()]))
		.filter(Expr::cust_with_values(NEVER_ALERTED, [
			alerts::BUG_NOT_FILED
		]))
		.all(db)
		.await
}

async fn settled(
	db: &impl ConnectionTrait,
	alert: &support_alerts::Model
) -> SupportResult<bool> {
	let id = alert.data["ticket_id"]
		.as_str()
		.and_then(|id| Uuid::parse_str(id).ok());
	let ticket = match id {
		Some(id) => SupportTickets::find_by_id(id).one(db).await?,
		None => None
	};
	Ok(match ticket {
		Some(ticket) =>
			ticket.status == SupportTicketStatus::Closed
				|| has_issue(db, ticket.id).await?,
		None => true
	})
}

/// Raises an alert for each bug that is still not filed an hour after its
/// handoff, and resolves the ones that no longer need anyone. Returns what
/// changed.
async fn check_missed(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings
) -> SupportResult<Vec<support_alerts::Model>> {
	let mut changed = Vec::new();
	let open = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(alerts::BUG_NOT_FILED))
		.filter(support_alerts::Column::ResolvedAt.is_null())
		.all(db)
		.await?;
	for alert in open {
		if settled(db, &alert).await? {
			changed.push(alerts::resolve(db, alert).await?);
		}
	}
	for ticket in missed(db, agent).await? {
		changed.push(
			alerts::raise(
				db,
				alerts::BUG_NOT_FILED,
				json!({ "ticket_id": ticket.id, "number": ticket.number })
			)
			.await?
		);
	}
	Ok(changed)
}

/// Wakes the agent again for filing turns that failed or that it never heard
/// of, and keeps the alerts for bugs nobody filed.
pub(in crate::api) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let db = &state.database;
	for alert in check_missed(db, agent).await? {
		alerts::announce(&state.support_runtime, &alert);
	}
	if pacing::step() >= 3 || pacing::exhausted() {
		return Ok(());
	}
	for ticket in retryable(db, agent).await? {
		state.support_runtime.agent_events().file_bug(&ticket);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use sea_orm::DatabaseConnection;

	use super::*;
	use crate::api::{
		settings::Settings,
		support::{
			agent::{
				handoff::{Handoff, Outcome, hand_off},
				turns::{
					hold_filing,
					hold_turn,
					tests::{begin_turn, finish_turn, scratch_ticket, test_cipher}
				}
			},
			guardrails::{HUMAN, SELF_HARM},
			ownership::{self, Owner},
			settings::AgentMode,
			tickets
		}
	};

	async fn run(db: &DatabaseConnection, sql: String) {
		db.execute_unprepared(&sql).await.expect("test step");
	}

	async fn fresh(db: &DatabaseConnection, id: Uuid) -> support_tickets::Model {
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn ticket_of(
		category: &str
	) -> Option<(DatabaseConnection, support_tickets::Model)> {
		let (db, ticket) = scratch_ticket().await?;
		run(
			&db,
			format!(
				"UPDATE support_tickets SET category = '{category}' WHERE id = '{}'",
				ticket.id
			)
		)
		.await;
		let ticket = fresh(&db, ticket.id).await;
		Some((db, ticket))
	}

	async fn link_issue(db: &DatabaseConnection, ticket_id: Uuid, state: &str) {
		let id = Uuid::new_v4();
		run(
			db,
			format!(
				"INSERT INTO support_issues (id, repo, title, state) VALUES ('{id}', \
				 'example/mod', 'Crash on join', '{state}'); INSERT INTO \
				 support_ticket_issues (ticket_id, issue_id) VALUES ('{ticket_id}', \
				 '{id}')"
			)
		)
		.await;
	}

	async fn hand(
		db: &DatabaseConnection,
		ticket: support_tickets::Model,
		reason: &str
	) -> support_tickets::Model {
		let agent = SupportAgentSettings::default();
		let outcome = hand_off(db, &test_cipher(), &agent, ticket, Handoff {
			reason,
			note: None,
			run_id: None,
			turn_id: None,
			extra: json!({ "by": "backend" })
		})
		.await
		.expect("test step");
		match outcome {
			Outcome::Handed { ticket, .. } => ticket,
			_ => panic!("the ticket was not handed over")
		}
	}

	fn settings() -> Settings {
		let mut settings = Settings::default();
		settings.support_agent.mode = AgentMode::Send;
		settings
	}

	async fn is_pending(db: &DatabaseConnection, id: Uuid) -> bool {
		pending(&SupportAgentSettings::default())
			.all(db)
			.await
			.expect("test step")
			.iter()
			.any(|ticket| ticket.id == id)
	}

	fn code<T>(result: SupportResult<T>) -> &'static str {
		match result {
			Ok(_) => "ok",
			Err(SupportError::Conflict { code, .. }) => code,
			Err(_) => "other"
		}
	}

	#[tokio::test]
	async fn only_an_unfiled_bug_without_a_safety_reason_gets_a_filing_turn() {
		for (category, reason, issue, expected) in [
			("bug", HUMAN, None, true),
			("crash", "budget", None, true),
			("crash", "agent_error", Some("draft"), false),
			("bug", HUMAN, Some("open"), false),
			("question", HUMAN, None, false),
			("bug", SELF_HARM, None, false),
			("bug", HUMAN_ONLY, None, false),
			("bug", SCREENED, None, false)
		] {
			let Some((db, ticket)) = ticket_of(category).await else {
				return;
			};
			if let Some(state) = issue {
				link_issue(&db, ticket.id, state).await;
			}
			let ticket = hand(&db, ticket, reason).await;
			let name = format!("{category} {reason} {issue:?}");
			assert_eq!(ticket.assignment, None, "{name}");
			assert_eq!(offered(&ticket), expected, "{name}");
			assert_eq!(is_pending(&db, ticket.id).await, expected, "{name}");
		}
	}

	#[tokio::test]
	async fn a_filing_turn_refuses_every_other_write_and_outlives_a_claim() {
		let Some((db, ticket)) = ticket_of("bug").await else {
			return;
		};
		let settings = settings();
		let id = ticket.id;
		let old = begin_turn(&db, &ticket, false).await;
		let ticket = hand(&db, ticket, HUMAN).await;
		assert_eq!(
			code(hold_filing(&db, &settings, id, old.id).await),
			"turn_stale"
		);
		finish_turn(&db, &old, false).await;

		let turn = begin_turn(&db, &ticket, true).await;
		let codes = async || {
			(
				code(hold_filing(&db, &settings, id, turn.id).await),
				code(hold_turn(&db, &settings, id, turn.id).await)
			)
		};
		let allowed = ("ok", "filing_only");
		let stale = ("turn_stale", "turn_stale");
		assert_eq!(codes().await, allowed);

		run(
			&db,
			format!(
				"UPDATE support_tickets SET assignment = 'claimed' WHERE id = '{id}'; \
				 INSERT INTO support_events (ticket_id, kind, created_at) VALUES \
				 ('{id}', 'claim', clock_timestamp())"
			)
		)
		.await;
		assert_eq!(codes().await, allowed);

		for (category, expected) in [("account", stale), ("bug", allowed)] {
			run(
				&db,
				format!(
					"UPDATE support_tickets SET category = '{category}' WHERE id = \
					 '{id}'"
				)
			)
			.await;
			assert_eq!(codes().await, expected, "{category}");
		}

		let back = ownership::set_owner(
			&db,
			fresh(&db, id).await,
			Owner::Agent,
			None,
			"handback",
			json!({})
		)
		.await
		.expect("test step");
		assert_eq!(back.filing_since, None);
		assert_eq!(codes().await, stale);
	}

	#[tokio::test]
	async fn only_a_draft_from_a_filing_turn_is_filed_for_staff() {
		for (filing, close, expected) in [
			(true, false, true),
			(false, false, false),
			(true, true, false)
		] {
			let Some((db, ticket)) = ticket_of("bug").await else {
				return;
			};
			let id = ticket.id;
			let turn = begin_turn(&db, &ticket, filing).await;
			link_issue(&db, id, "draft").await;
			finish_turn(&db, &turn, true).await;
			let ticket = hand(&db, ticket, HUMAN).await;
			if close {
				tickets::close(&db, ticket, None, None, "staff")
					.await
					.expect("test step");
			}
			let issue = SupportTicketIssues::find()
				.filter(support_ticket_issues::Column::TicketId.eq(id))
				.one(&db)
				.await
				.expect("test step")
				.expect("test step");
			assert_eq!(
				drafted(&db, issue.issue_id).await.expect("test step"),
				expected,
				"{filing} {close}"
			);
		}
	}

	#[tokio::test]
	async fn closing_the_ticket_ends_the_filing_turn() {
		let Some((db, ticket)) = ticket_of("bug").await else {
			return;
		};
		let ticket = hand(&db, ticket, HUMAN).await;
		let turn = begin_turn(&db, &ticket, true).await;
		let (ticket, _) = tickets::close(&db, ticket, None, None, "staff")
			.await
			.expect("test step");
		assert_eq!(ticket.filing_since, None);
		assert_eq!(
			code(hold_filing(&db, &settings(), ticket.id, turn.id).await),
			"turn_stale"
		);
		assert!(!is_pending(&db, ticket.id).await);
	}

	#[tokio::test]
	async fn a_filing_turn_runs_once_and_a_failed_one_twice_more() {
		for (failures, left) in [(0, false), (1, true), (2, true), (3, false)] {
			let Some((db, ticket)) = ticket_of("crash").await else {
				return;
			};
			let mut ticket = hand(&db, ticket, HUMAN).await;
			for _ in 0..failures {
				let turn = begin_turn(&db, &ticket, true).await;
				assert!(!is_pending(&db, ticket.id).await);
				let ended = finish_turn(&db, &turn, true).await;
				ticket = turn_ended(&db, ticket, &ended).await.expect("test step");
			}
			if failures == 0 {
				let turn = begin_turn(&db, &ticket, true).await;
				let ended = finish_turn(&db, &turn, false).await;
				ticket = turn_ended(&db, ticket, &ended).await.expect("test step");
			}
			assert_eq!(offered(&ticket), left, "{failures}");
			assert_eq!(is_pending(&db, ticket.id).await, left, "{failures}");
		}
	}

	#[tokio::test]
	async fn a_failed_filing_turn_waits_before_the_next_wake() {
		let Some((db, ticket)) = ticket_of("bug").await else {
			return;
		};
		let ticket = hand(&db, ticket, HUMAN).await;
		let id = ticket.id;
		let waking = async || {
			retryable(&db, &SupportAgentSettings::default())
				.await
				.expect("test step")
				.iter()
				.any(|ticket| ticket.id == id)
		};
		assert!(!waking().await);
		run(
			&db,
			format!(
				"UPDATE support_tickets SET filing_since = now() - interval '3 minutes' \
				 WHERE id = '{id}'"
			)
		)
		.await;
		assert!(waking().await);
		let turn = begin_turn(&db, &ticket, true).await;
		assert!(!waking().await);
		finish_turn(&db, &turn, true).await;
		assert!(!waking().await);
	}

	#[tokio::test]
	async fn a_bug_nobody_filed_alerts_once_until_it_is_linked_or_closed() {
		let agent = SupportAgentSettings::default();
		for settle in ["link", "close"] {
			let Some((db, ticket)) = ticket_of("bug").await else {
				return;
			};
			let id = ticket.id;
			let ticket = hand(&db, ticket, HUMAN).await;
			let alerts = async || {
				check_missed(&db, &agent).await.expect("test step");
				SupportAlerts::find()
					.filter(support_alerts::Column::Kind.eq(alerts::BUG_NOT_FILED))
					.all(&db)
					.await
					.expect("test step")
					.into_iter()
					.filter(|alert| alert.data["ticket_id"] == json!(id))
					.map(|alert| alert.resolved_at.is_some())
					.collect::<Vec<_>>()
			};
			assert!(alerts().await.is_empty(), "{settle}");
			run(
				&db,
				format!(
					"UPDATE support_events SET created_at = now() - interval '61 \
					 minutes' WHERE ticket_id = '{id}' AND kind = 'handoff'"
				)
			)
			.await;
			assert_eq!(alerts().await, [false], "{settle}");
			assert_eq!(alerts().await, [false], "{settle}");
			if settle == "link" {
				link_issue(&db, id, "open").await;
			} else {
				tickets::close(&db, ticket, None, None, "staff")
					.await
					.expect("test step");
			}
			assert_eq!(alerts().await, [true], "{settle}");
			run(
				&db,
				format!("DELETE FROM support_ticket_issues WHERE ticket_id = '{id}'")
			)
			.await;
			assert_eq!(alerts().await, [true], "{settle}");
		}
	}
}
