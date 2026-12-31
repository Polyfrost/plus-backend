//! Closes the GitHub issues the support agent filed once support settled every
//! ticket linked to them.

use std::time::Duration;

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIssueState,
	support_issues,
	support_tickets
};
use sea_orm::{
	ActiveEnum,
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbBackend,
	DbErr,
	EntityTrait,
	QueryFilter,
	Set,
	Statement,
	TransactionTrait,
	Value,
	sea_query::Expr
};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		agent::update::WORKAROUND,
		copy,
		github::{IssueLookup, RemoteIssue},
		issue_sync::{attach_row, lock_issue, state_events}
	}
};

const TIMEOUT: Duration = Duration::from_secs(30);

// A ticket counts as settled when staff resolved it as fixed or as something
// that isn't our bug, or when the agent put it down to the player's own setup.
// The player pressing Solved also records `fixed`, often for a workaround, so
// that alone doesn't count, and neither does a ticket tagged as one. The
// resolution says nothing about a single bug when the ticket is about several.
// The agent may track the bug without linking the issue to it, so its only
// tracked problem still counts when it ended as `bug_filed`.
// The day gives the player time to disagree, and the week keeps a GitHub outage
// from closing issues long after the fact. An issue that was reopened once is
// left to people.
const SETTLED_SQL: &str =
	"SELECT i.id, bool_or(t.resolution = 'fixed') AS fixed FROM support_issues i JOIN \
	 support_ticket_issues l ON l.issue_id = i.id JOIN support_tickets t ON t.id = \
	 l.ticket_id LEFT JOIN LATERAL (SELECT e.data->>'reason' = 'staff' AS by_staff FROM \
	 support_events e WHERE e.ticket_id = t.id AND e.kind = 'status' AND e.data->>'to' \
	 IN ('resolved', 'closed') AND NOT EXISTS (SELECT 1 FROM support_events o WHERE \
	 o.ticket_id = t.id AND o.kind = 'status' AND o.data->>'to' NOT IN ('resolved', \
	 'closed') AND o.id > e.id) ORDER BY e.id LIMIT 1) ended ON true WHERE i.state = \
	 'open' AND i.agent_run_id IS NOT NULL AND i.filed_at IS NOT NULL AND i.number IS \
	 NOT NULL AND i.gone_at IS NULL AND i.pr_url IS NULL AND NOT EXISTS (SELECT 1 FROM \
	 github_issues g JOIN github_issue_prs p ON p.issue_id = g.id WHERE \
	 g.support_issue_id = i.id) AND ($1::uuid IS NULL OR i.id = $1) GROUP BY i.id \
	 HAVING bool_and(COALESCE(t.status IN ('resolved', 'closed') AND t.resolved_at <= \
	 now() - interval '1 day' AND (t.resolution IN ('user_error', 'player_setup') OR \
	 (ended.by_staff AND t.resolution IN ('fixed', 'third_party_mod', 'not_support', \
	 'spam'))) AND NOT $2 = ANY(t.tags) AND NOT EXISTS (SELECT 1 FROM \
	 support_ticket_issues x WHERE x.ticket_id = t.id AND x.issue_id <> i.id) AND \
	 (SELECT count(*) FROM support_tracked_issues k WHERE k.ticket_id = t.id) <= 1 AND \
	 NOT EXISTS (SELECT 1 FROM support_tracked_issues k WHERE k.ticket_id = t.id AND \
	 k.issue_id IS DISTINCT FROM i.id AND NOT (k.issue_id IS NULL AND k.resolution IS \
	 NOT DISTINCT FROM 'bug_filed')) AND NOT EXISTS (SELECT 1 FROM support_events r \
	 WHERE r.ticket_id = t.id AND r.kind = 'issue' AND r.data->>'action' = 'state' AND \
	 r.data->>'issue_id' = i.id::text AND r.data->>'to' = 'open'), false)) AND \
	 max(t.resolved_at) > now() - interval '7 days' ORDER BY max(t.resolved_at)";

struct Settled {
	issue_id: Uuid,
	fixed: bool
}

impl Settled {
	fn state(&self) -> SupportIssueState {
		if self.fixed {
			SupportIssueState::ClosedCompleted
		} else {
			SupportIssueState::ClosedNotPlanned
		}
	}

	fn reason(&self) -> &'static str {
		if self.fixed {
			"completed"
		} else {
			"not_planned"
		}
	}

	fn comment(&self) -> &'static str {
		if self.fixed {
			copy::ISSUE_CLOSED_FIXED
		} else {
			copy::ISSUE_CLOSED_NOT_A_BUG
		}
	}
}

async fn settled(
	db: &impl ConnectionTrait,
	only: Option<Uuid>
) -> Result<Vec<Settled>, DbErr> {
	db.query_all(Statement::from_sql_and_values(
		DbBackend::Postgres,
		SETTLED_SQL,
		[Value::from(only), WORKAROUND.into()]
	))
	.await?
	.iter()
	.map(|row| {
		Ok(Settled {
			issue_id: row.try_get("", "id")?,
			fixed: row.try_get("", "fixed")?
		})
	})
	.collect()
}

/// Whether nobody but the bot has commented on, reacted to, planned or taken the
/// issue on GitHub. The bot leaves at most its comment with the ticket count.
fn untouched(remote: &RemoteIssue, row: &support_issues::Model) -> bool {
	remote.state == "open"
		&& remote.assignees.is_empty()
		&& remote.milestone.is_none()
		&& remote.reactions.total_count == 0
		&& remote.comments <= u64::from(row.count_comment_id.is_some())
}

pub(super) async fn sweep(state: &ApiState) -> SupportResult<()> {
	if !state.support_runtime.github().configured() {
		return Ok(());
	}
	for found in settled(&state.database, None).await? {
		let id = found.issue_id;
		if let Err(error) = close(state, id).await {
			tracing::warn!(%id, %error, "couldn't close the issue of resolved tickets");
		}
	}
	Ok(())
}

struct Recorded {
	row: support_issues::Model,
	tickets: Vec<support_tickets::Model>,
	found: Settled
}

/// Records the close before GitHub hears about it, so the webhook it causes
/// changes nothing and no player is told about it.
async fn record(db: &DatabaseConnection, id: Uuid) -> SupportResult<Option<Recorded>> {
	let txn = db.begin().await?;
	let Some((row, tickets)) = lock_issue(&txn, id).await? else {
		return Ok(None);
	};
	let Some(found) = settled(&txn, Some(id)).await?.pop() else {
		return Ok(None);
	};
	let mut active: support_issues::ActiveModel = row.into();
	active.state = Set(found.state());
	active.closed_at = Set(Some(Utc::now().fixed_offset()));
	let row = active.update(&txn).await?;
	txn.commit().await?;
	Ok(Some(Recorded { row, tickets, found }))
}

async fn undo(
	db: &impl ConnectionTrait,
	row: &support_issues::Model
) -> Result<(), DbErr> {
	SupportIssues::update_many()
		.col_expr(
			support_issues::Column::State,
			SupportIssueState::Open.as_enum()
		)
		.col_expr(
			support_issues::Column::ClosedAt,
			Expr::value(Option::<chrono::DateTime<chrono::FixedOffset>>::None)
		)
		.filter(support_issues::Column::Id.eq(row.id))
		.filter(support_issues::Column::State.eq(row.state))
		.filter(support_issues::Column::ClosedAt.eq(row.closed_at))
		.exec(db)
		.await?;
	Ok(())
}

async fn close(state: &ApiState, id: Uuid) -> SupportResult<()> {
	let db = &state.database;
	let github = state.support_runtime.github();
	let Some(row) = SupportIssues::find_by_id(id).one(db).await? else {
		return Ok(());
	};
	let Some(number) = row.number else {
		return Ok(());
	};
	match tokio::time::timeout(TIMEOUT, github.issue(&state.client, &row.repo, number))
		.await
	{
		Ok(Ok(IssueLookup::Found(remote))) if untouched(&remote, &row) => {}
		Ok(Ok(_)) => return Ok(()),
		Ok(Err(error)) => {
			tracing::warn!(%error, repo = row.repo, number, "couldn't read an issue to close");
			return Ok(());
		}
		Err(_) => return Ok(())
	}
	let Some(Recorded { row, tickets, found }) = record(db, id).await? else {
		return Ok(());
	};
	let closing = github.close_issue(&state.client, &row.repo, number, found.reason());
	match tokio::time::timeout(TIMEOUT, closing).await {
		Ok(Ok(())) => {}
		Ok(Err(error)) => {
			tracing::warn!(%error, repo = row.repo, number, "couldn't close a GitHub issue");
			// Otherwise GitHub may have closed it, and the hourly check settles that.
			if error.safe_to_retry() {
				undo(db, &row).await?;
			}
			return Ok(());
		}
		Err(_) => {
			tracing::warn!(repo = row.repo, number, "GitHub took too long to close an issue");
			return Ok(());
		}
	}
	if let Err(error) = state_events(db, &row, &tickets, SupportIssueState::Open).await {
		tracing::warn!(%error, repo = row.repo, number, "couldn't note a closed issue");
	}
	attach_row(&row);
	let comment =
		github.create_issue_comment(&state.client, &row.repo, number, found.comment());
	if let Ok(Err(error)) = tokio::time::timeout(TIMEOUT, comment).await {
		tracing::warn!(%error, repo = row.repo, number, "couldn't say why an issue was closed");
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::api::support::fix_wait::tests::Scratch;

	async fn filed(scratch: &Scratch) -> (Uuid, Uuid) {
		let ticket = scratch.ticket("'agent'").await;
		let issue = scratch.issue(&ticket, "open").await;
		scratch
			.run(format!(
				"UPDATE support_issues SET agent_run_id = id, filed_at = now() WHERE id \
				 = '{issue}'"
			))
			.await;
		(ticket.id, issue)
	}

	async fn resolved(
		scratch: &Scratch,
		ticket: Uuid,
		how: &str,
		reason: &str,
		ago: &str
	) {
		scratch
			.run(format!(
				"UPDATE support_tickets SET status = 'resolved', resolution = '{how}', \
				 resolved_at = now() - interval '{ago}' WHERE id = '{ticket}'; INSERT \
				 INTO support_events (ticket_id, kind, data, created_at) VALUES \
				 ('{ticket}', 'status', '{{\"to\": \"resolved\", \"reason\": \
				 \"{reason}\"}}', now())"
			))
			.await;
	}

	async fn closes(scratch: &Scratch, issue: Uuid) -> Option<bool> {
		settled(&scratch.db, Some(issue))
			.await
			.expect("test step")
			.pop()
			.map(|found| found.fixed)
	}

	#[tokio::test]
	async fn only_a_settled_ticket_closes_its_issue() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		for (how, reason, ago, expected) in [
			("fixed", "staff", "2 days", Some(true)),
			("third_party_mod", "staff", "2 days", Some(false)),
			("user_error", "agent", "2 days", Some(false)),
			("fixed", "agent", "2 days", None),
			("known_issue", "staff", "2 days", None),
			("no_reply", "no_reply", "2 days", None),
			("fixed", "staff", "1 hour", None),
			("fixed", "staff", "8 days", None)
		] {
			let (ticket, issue) = filed(&scratch).await;
			assert_eq!(closes(&scratch, issue).await, None);
			resolved(&scratch, ticket, how, reason, ago).await;
			assert_eq!(
				closes(&scratch, issue).await,
				expected,
				"{how} {reason} {ago}"
			);
		}
	}

	#[tokio::test]
	async fn anything_unsettled_or_somebody_elses_keeps_the_issue() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let (ticket, issue) = filed(&scratch).await;
		resolved(&scratch, ticket, "fixed", "staff", "2 days").await;
		let other = scratch.ticket("NULL").await.id;
		scratch
			.run(format!(
				"INSERT INTO support_ticket_issues (ticket_id, issue_id) VALUES \
				 ('{other}', '{issue}')"
			))
			.await;
		assert_eq!(closes(&scratch, issue).await, None);
		resolved(&scratch, other, "user_error", "agent", "2 days").await;
		assert_eq!(closes(&scratch, issue).await, Some(true));

		for more in [
			"UPDATE support_tickets SET tags = '{workaround}' WHERE id = '$t'",
			"INSERT INTO support_tracked_issues (ticket_id, key, issue_id) VALUES ('$t', \
			 'crash', '$i'), ('$t', 'settings', NULL)",
			"INSERT INTO support_events (ticket_id, kind, data) VALUES ('$t', 'issue', \
			 '{\"action\": \"state\", \"issue_id\": \"$i\", \"to\": \"open\"}')",
			"INSERT INTO github_repos (id, github_id, node_id, owner, name, full_name, \
			 installation_id) VALUES ('$i', hashtextextended('$i', 0), '$i', 'test', \
			 '$i', 'test/$i', 1); INSERT INTO github_issues (id, repo_id, github_id, \
			 node_id, number, title, state, support_issue_id, github_created_at, \
			 github_updated_at, last_activity_at) VALUES ('$i', '$i', \
			 hashtextextended('$i', 0), '$i', 1, 'Crash', 'open', '$i', now(), now(), \
			 now()); INSERT INTO github_issue_prs (issue_id, pr_github_id, pr_repo_id, \
			 pr_number, title, state, url, pr_updated_at) VALUES ('$i', 1, '$i', 2, \
			 'Fix', 'draft', 'https://example.com/2', now())"
		] {
			let (ticket, issue) = filed(&scratch).await;
			resolved(&scratch, ticket, "fixed", "staff", "2 days").await;
			assert_eq!(closes(&scratch, issue).await, Some(true));
			let sql = more
				.replace("$t", &ticket.to_string())
				.replace("$i", &issue.to_string());
			scratch.run(sql).await;
			assert_eq!(closes(&scratch, issue).await, None, "{more}");
		}

		for (linked, how, expected) in [
			(true, "bug_filed", Some(true)),
			(false, "bug_filed", Some(true)),
			(false, "user_error", None)
		] {
			let (ticket, issue) = filed(&scratch).await;
			resolved(&scratch, ticket, "fixed", "staff", "2 days").await;
			let link = if linked {
				format!("'{issue}'")
			} else {
				"NULL".to_owned()
			};
			scratch
				.run(format!(
					"INSERT INTO support_tracked_issues (ticket_id, key, issue_id, \
					 state, resolution, done_at) VALUES ('{ticket}', 'crash', {link}, \
					 'done', '{how}', now())"
				))
				.await;
			assert_eq!(closes(&scratch, issue).await, expected, "{linked} {how}");
		}

		let (ticket, issue) = filed(&scratch).await;
		resolved(&scratch, ticket, "user_error", "agent", "2 days").await;
		let loaded = scratch.load(ticket).await;
		scratch.issue(&loaded, "open").await;
		assert_eq!(closes(&scratch, issue).await, None);

		for change in [
			"pr_url = 'https://github.com/a/b/pull/1'",
			"agent_run_id = NULL"
		] {
			let (ticket, issue) = filed(&scratch).await;
			resolved(&scratch, ticket, "fixed", "staff", "2 days").await;
			scratch
				.run(format!(
					"UPDATE support_issues SET {change} WHERE id = '{issue}'"
				))
				.await;
			assert_eq!(closes(&scratch, issue).await, None, "{change}");
		}
	}

	#[tokio::test]
	async fn a_recorded_close_asks_nobody_and_can_be_undone() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = &scratch.db;
		let (ticket, issue) = filed(&scratch).await;
		resolved(&scratch, ticket, "fixed", "staff", "2 days").await;
		let Recorded { row, .. } = record(db, issue)
			.await
			.expect("test step")
			.expect("it is settled");
		assert_eq!(row.state, SupportIssueState::ClosedCompleted);
		assert!(record(db, issue).await.expect("test step").is_none());
		let asked = SupportNeedsYou::find()
			.filter(entities::support_needs_you::Column::IssueId.eq(issue))
			.one(db)
			.await
			.expect("test step");
		assert!(asked.is_none());

		undo(db, &row).await.expect("test step");
		assert_eq!(closes(&scratch, issue).await, Some(true));
	}

	#[tokio::test]
	async fn an_issue_a_person_touched_stays_open() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let (_, issue) = filed(&scratch).await;
		let mut row = SupportIssues::find_by_id(issue)
			.one(&scratch.db)
			.await
			.expect("test step")
			.expect("test step");
		let remote = |comments: u64, assignees: serde_json::Value| -> RemoteIssue {
			serde_json::from_value(json!({
				"number": 1,
				"html_url": "https://github.com/a/b/issues/1",
				"title": "Crash",
				"state": "open",
				"comments": comments,
				"assignees": assignees,
				"repository_url": "https://api.github.com/repos/a/b"
			}))
			.expect("test step")
		};
		assert!(untouched(&remote(0, json!([])), &row));
		assert!(!untouched(&remote(1, json!([])), &row));
		row.count_comment_id = Some(1);
		assert!(untouched(&remote(1, json!([])), &row));
		assert!(!untouched(&remote(2, json!([])), &row));
		assert!(!untouched(&remote(1, json!([{ "login": "dev" }])), &row));
		let mut planned = remote(1, json!([]));
		planned.milestone = Some(json!({ "number": 1 }));
		assert!(!untouched(&planned, &row));
		let mut liked = remote(1, json!([]));
		liked.reactions.total_count = 1;
		assert!(!untouched(&liked, &row));
	}
}
