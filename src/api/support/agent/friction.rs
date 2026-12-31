//! Notices what annoys players about the agent and files a bug issue for it.
//! Everything here comes from message and event metadata. No message text is
//! read, and only counts leave this module.

use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{prelude::*, support_alerts, support_friction_issues};
use sea_orm::{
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
	sea_query::{Expr, OnConflict}
};
use serde_json::json;
use tokio::time::{MissedTickBehavior, interval, sleep};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		agent::{
			pacing::{self, midnight},
			quality::share
		},
		alerts,
		github::{CreatedIssue, GitHubError, IssueLookup},
		guardrails::safety_reason,
		settings::AgentFriction
	}
};

type Time = DateTime<FixedOffset>;

const START_DELAY: Duration = Duration::from_secs(10 * 60);
const RUN_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const WEEK: TimeDelta = TimeDelta::days(7);
const MAX_TICKETS: i64 = 5000;
const MAX_PAST: u64 = 500;
const FIRST_REPLY: TimeDelta = TimeDelta::minutes(10);
const NEXT_REPLY: TimeDelta = TimeDelta::minutes(30);
const STAFF_REPLY: TimeDelta = TimeDelta::hours(6);
const FILING_GRACE: TimeDelta = TimeDelta::hours(1);
const SOON_MESSAGES: usize = 3;
/// A ticket's first message is stored just before the agent takes the ticket.
const INTAKE: TimeDelta = TimeDelta::minutes(1);
/// A row still without a number after this long was left by a crash.
const FILING_STUCK: TimeDelta = TimeDelta::hours(1);

// Naming every status lets this use the (status, updated_at) index.
const TICKETS_SQL: &str = "SELECT id, category FROM support_tickets WHERE status IN \
                           ('open', 'pending', 'on_hold', 'resolved', 'closed') AND \
                           updated_at >= $1 ORDER BY updated_at DESC LIMIT $2";
const MESSAGES_SQL: &str =
	"SELECT ticket_id, created_at AS at, author_kind::text AS author FROM \
	 support_messages WHERE ticket_id = ANY($1) AND author_kind <> 'system' AND NOT \
	 internal AND NOT awaiting_choice AND deleted_at IS NULL AND delivery = 'sent' AND \
	 (draft_state IS NULL OR draft_state = 'sent') ORDER BY created_at, id";
const EVENTS_SQL: &str =
	"SELECT ticket_id, created_at AS at, kind, data->>'from' AS \"from\", data->>'to' \
	 AS \"to\", data->>'reason' AS reason, data->>'action' AS action, data->>'kind' AS \
	 file, data->>'agent_run_id' IS NOT NULL AS by_agent, CASE WHEN kind = 'pause' THEN \
	 (data->>'until')::timestamptz END AS until FROM support_events WHERE ticket_id = \
	 ANY($1) AND kind IN ('claim', 'release', 'auto_release', 'away_release', 'assign', \
	 'takeover', 'handoff', 'hand_back', 'status', 'request', 'pause', 'resume') ORDER \
	 BY created_at, id";
const ISSUES_SQL: &str = "SELECT ticket_id, min(created_at) AS at FROM \
                          support_ticket_issues WHERE ticket_id = ANY($1) GROUP BY \
                          ticket_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Pattern {
	PersonBeforeReply,
	PersonAfterFileRequest,
	PersonAfterAnswer,
	FirstReplySlow,
	Unanswered,
	BugNotFiled,
	StaffSlow,
	SameFileTwice,
	Reopened
}

struct Text {
	title: &'static str,
	players: &'static str,
	measured: &'static str,
	look: &'static str
}

impl Pattern {
	const ALL: [Self; 9] = [
		Self::PersonBeforeReply,
		Self::PersonAfterFileRequest,
		Self::PersonAfterAnswer,
		Self::FirstReplySlow,
		Self::Unanswered,
		Self::BugNotFiled,
		Self::StaffSlow,
		Self::SameFileTwice,
		Self::Reopened
	];

	fn key(self) -> &'static str {
		match self {
			Self::PersonBeforeReply => "person_before_reply",
			Self::PersonAfterFileRequest => "person_after_file_request",
			Self::PersonAfterAnswer => "person_after_answer",
			Self::FirstReplySlow => "first_reply_slow",
			Self::Unanswered => "unanswered",
			Self::BugNotFiled => "bug_not_filed",
			Self::StaffSlow => "staff_slow",
			Self::SameFileTwice => "same_file_twice",
			Self::Reopened => "reopened"
		}
	}

	/// `None` for what code can't fix. Staff get an alert about it instead.
	fn text(self) -> Option<Text> {
		Some(match self {
			Self::PersonBeforeReply => Text {
				title: "Players ask for a person before Frost has answered",
				players: "A player describes a problem, hears nothing useful yet, and \
				          asks for a person. The ticket goes to staff without Frost \
				          having tried to help.",
				measured: "Tickets handed to staff because the player asked for a \
				           person, with no reply and no file request from Frost before \
				           that.",
				look: "In this repo: `src/scheduler.rs` (when a turn starts) and \
				       `src/turn.rs` (what happens before the first reply). In \
				       `Polyfrost/plus-backend`: `src/api/support/agent/turns.rs` and \
				       `src/api/support/guardrails.rs`, which decide when a message \
				       counts as asking for a person."
			},
			Self::PersonAfterFileRequest => Text {
				title: "Players ask for a person right after Frost asks for a file",
				players: "Frost answers a problem by asking for a log or another file, \
				          and the player asks for a person instead of sending it.",
				measured: "Tickets handed to staff because the player asked for a \
				           person, where Frost's last turn before that asked for a file.",
				look: "In this repo: the parts of `src/prompts/system.txt` about \
				       requesting files, and `request_files` in `src/tools.rs`. Check \
				       that Frost says what it already knows and why it needs the file."
			},
			Self::PersonAfterAnswer => Text {
				title: "Players ask for a person soon after an answer from Frost",
				players: "Frost answers, the answer doesn't settle the problem, and the \
				          player asks for a person.",
				measured: "Tickets handed to staff because the player asked for a \
				           person within 3 messages of an answer from Frost that didn't \
				           ask for a file.",
				look: "In this repo: the answering rules in `src/prompts/system.txt` \
				       and `src/prompts/style.txt`, and what a turn gets to work with \
				       in `src/turn.rs`."
			},
			Self::FirstReplySlow => Text {
				title: "Frost's first reply takes over 10 minutes",
				players: "A player opens a ticket and waits over 10 minutes without any \
				          answer.",
				measured: "Tickets where a player's message had no reply and no file \
				           request 10 minutes later, before anyone had answered on the \
				           ticket. Only time when Frost owned the ticket and wasn't \
				           paused counts.",
				look: "In this repo: `src/scheduler.rs` (queueing and how many turns \
				       run at once), `src/events.rs` (missed events) and `src/turn.rs` \
				       (long or failed turns). In `Polyfrost/plus-backend`: \
				       `src/api/support/agent/watchdog.rs`."
			},
			Self::Unanswered => Text {
				title: "Later player messages wait over 30 minutes for Frost",
				players: "A player writes again on a ticket that Frost owns and \
				          nobody answers for over 30 minutes.",
				measured: "Tickets where a player's message after the first answer \
				           had no reply and no file request 30 minutes later, while the ticket was open, Frost \
				           owned it and Frost wasn't paused.",
				look: "In this repo: `src/scheduler.rs` and `src/events.rs` (work that \
				       is never picked up) and turns that end without a reply in \
				       `src/turn.rs`. In `Polyfrost/plus-backend`: \
				       `src/api/support/agent/watchdog.rs`, which should have handed \
				       the ticket to staff by then."
			},
			Self::BugNotFiled => Text {
				title: "Bug and crash tickets go to staff without a filed issue",
				players: "A player reports a bug or a crash, the ticket goes to staff, \
				          and no issue exists, so nobody fixes the bug.",
				measured: "Tickets in the bug or crash category that Frost handed to \
				           staff for a reason other than safety, with no issue filed, \
				           drafted or linked within an hour.",
				look: "In this repo: the issue rules in `src/prompts/system.txt` and \
				       the filing order in `src/turn.rs`. In `Polyfrost/plus-backend`: \
				       `src/api/support/agent/issues.rs` and \
				       `src/api/support/agent/handoff.rs`. A ticket that turned out not \
				       to be our bug is counted too, so the number won't reach zero."
			},
			Self::SameFileTwice => Text {
				title: "Frost asks for the same file more than once",
				players: "Frost asks a player for a file, and later asks for the same \
				          kind of file again on the same ticket.",
				measured: "Tickets with two or more requests from Frost for the same \
				           kind of file. Files asked for only in the text of a reply \
				           aren't counted. A new log after a fix was tried is counted.",
				look: "In this repo: the parts of `src/prompts/system.txt` about \
				       requesting files, and how sent files and earlier requests reach \
				       the turn in `src/turn.rs`. In `Polyfrost/plus-backend`: \
				       `src/api/support/requests.rs`."
			},
			Self::Reopened => Text {
				title: "Tickets reopen after Frost marks them solved",
				players: "Frost marks a ticket solved, but the problem isn't gone and \
				          the player has to come back.",
				measured: "Tickets reopened within 7 days of Frost marking them solved.",
				look: "In this repo: the resolving rules in `src/prompts/system.txt`. \
				       In `Polyfrost/plus-backend`: `src/api/support/agent/update.rs` \
				       and `src/api/support/solve_check.rs`."
			},
			Self::StaffSlow => return None
		})
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Author {
	Player,
	Agent,
	Staff,
	Auto
}

#[derive(Debug, Clone, Copy)]
struct Message {
	at: Time,
	author: Author
}

#[derive(Debug, Clone, FromQueryResult)]
struct Event {
	ticket_id: Uuid,
	at: Time,
	kind: String,
	from: Option<String>,
	to: Option<String>,
	reason: Option<String>,
	action: Option<String>,
	file: Option<String>,
	by_agent: bool,
	until: Option<Time>
}

impl Event {
	fn status(&self, from: Option<&str>, to: &str) -> bool {
		self.kind == "status"
			&& self.to.as_deref() == Some(to)
			&& from.is_none_or(|from| self.from.as_deref() == Some(from))
	}

	fn asks_for_file(&self) -> bool {
		self.kind == "request"
			&& self.by_agent
			&& matches!(self.action.as_deref(), Some("added" | "reopened"))
	}
}

#[derive(Debug, FromQueryResult)]
struct TicketRow {
	id: Uuid,
	category: Option<String>
}

#[derive(Debug, FromQueryResult)]
struct MessageRow {
	ticket_id: Uuid,
	at: Time,
	author: String
}

#[derive(Debug, FromQueryResult)]
struct IssueRow {
	ticket_id: Uuid,
	at: Time
}

#[derive(Debug, Default)]
struct Ticket {
	category: Option<String>,
	messages: Vec<Message>,
	events: Vec<Event>,
	issue_at: Option<Time>
}

struct Standing {
	agent: bool,
	open: bool,
	paused: bool
}

impl Ticket {
	fn standing(&self, at: Time) -> Standing {
		let mut standing = Standing {
			agent: false,
			open: true,
			paused: false
		};
		for event in self.events.iter().filter(|event| event.at <= at) {
			match event.kind.as_str() {
				"status" => standing.open = event.to.as_deref() == Some("open"),
				"pause" => standing.paused = event.until.is_some_and(|until| until > at),
				"resume" => standing.paused = false,
				"request" => {}
				_ => {
					standing.agent = event.to.as_deref() == Some("agent");
					standing.paused = false;
				}
			}
		}
		standing
	}

	fn players(&self) -> impl DoubleEndedIterator<Item = Time> {
		self.messages
			.iter()
			.filter(|message| message.author == Author::Player)
			.map(|message| message.at)
	}

	fn handoffs(&self) -> impl Iterator<Item = &Event> {
		self.events.iter().filter(|event| event.kind == "handoff")
	}

	fn answered(&self, after: Option<Time>, until: Time) -> bool {
		let within = |at: Time| after.is_none_or(|after| at > after) && at <= until;
		self.messages
			.iter()
			.any(|message| message.author != Author::Player && within(message.at))
			|| self
				.events
				.iter()
				.any(|event| event.asks_for_file() && within(event.at))
	}

	fn asked_for_person(&self, handoff: &Event) -> Option<Pattern> {
		if handoff.reason.as_deref() != Some("human") {
			return None;
		}
		let asked = self.players().rfind(|at| *at <= handoff.at)?;
		let answer = self
			.messages
			.iter()
			.rfind(|message| message.author == Author::Agent && message.at < asked)
			.map(|message| message.at);
		// A file request and the reply that carries it belong to one turn, in either
		// order.
		let turn = answer.and_then(|answer| self.players().rfind(|at| *at < answer));
		let file = self.events.iter().any(|event| {
			event.asks_for_file()
				&& turn.is_none_or(|turn| event.at > turn)
				&& event.at <= asked
		});
		if file {
			return Some(Pattern::PersonAfterFileRequest);
		}
		let Some(answer) = answer else {
			return Some(Pattern::PersonBeforeReply);
		};
		let since = self
			.players()
			.filter(|at| *at > answer && *at <= asked)
			.count();
		(since <= SOON_MESSAGES).then_some(Pattern::PersonAfterAnswer)
	}

	/// When a player's message had gone `limit` without an answer from the
	/// agent, counted from when the agent took the ticket if that came later.
	/// A thank-you leaves a waiting ticket's status alone, so it doesn't
	/// count.
	fn overdue(&self, message: Time, limit: TimeDelta, now: Time) -> Option<Time> {
		let since = if self.standing(message).agent {
			message
		} else {
			self.events
				.iter()
				.find(|event| event.at > message && event.to.as_deref() == Some("agent"))?
				.at
		};
		let due = since + limit;
		let standing = self.standing(due);
		(due <= now
			&& standing.agent
			&& standing.open
			&& !standing.paused
			&& !self.answered(Some(message), due))
		.then_some(due)
	}

	fn hits(&self, now: Time) -> Vec<(Pattern, Time)> {
		let mut hits = Vec::new();
		for message in self.players() {
			let (pattern, limit) = if self.answered(None, message) {
				(Pattern::Unanswered, NEXT_REPLY)
			} else {
				(Pattern::FirstReplySlow, FIRST_REPLY)
			};
			if let Some(at) = self.overdue(message, limit, now) {
				hits.push((pattern, at));
			}
		}
		for handoff in self.handoffs() {
			if let Some(pattern) = self.asked_for_person(handoff) {
				hits.push((pattern, handoff.at));
			}
			let filed_by = handoff.at + FILING_GRACE;
			if matches!(self.category.as_deref(), Some("bug" | "crash"))
				&& !handoff.reason.as_deref().is_some_and(safety_reason)
				&& filed_by <= now
				&& self.issue_at.is_none_or(|at| at > filed_by)
			{
				hits.push((Pattern::BugNotFiled, filed_by));
			}
			let due = handoff.at + STAFF_REPLY;
			let standing = self.standing(due);
			let staff = self.messages.iter().any(|message| {
				message.author == Author::Staff
					&& message.at > handoff.at
					&& message.at <= due
			});
			if due <= now && standing.open && !standing.agent && !staff {
				hits.push((Pattern::StaffSlow, due));
			}
		}
		let mut asked: Vec<&str> = Vec::new();
		for event in self.events.iter().filter(|event| event.asks_for_file()) {
			let Some(file) = event.file.as_deref() else {
				continue;
			};
			if asked.contains(&file) {
				hits.push((Pattern::SameFileTwice, event.at));
			}
			asked.push(file);
		}
		let mut solved = None;
		for event in &self.events {
			if event.status(None, "resolved") {
				solved = (event.reason.as_deref() == Some("agent")).then_some(event.at);
			} else if event.status(Some("resolved"), "open")
				&& solved.is_some_and(|solved| event.at <= solved + WEEK)
			{
				hits.push((Pattern::Reopened, event.at));
			}
		}
		hits
	}

	/// When the player wrote to the agent or the agent handed the ticket over.
	fn with_agent(&self) -> impl Iterator<Item = Time> {
		self.players()
			.filter(|at| self.standing(*at + INTAKE).agent)
			.chain(self.handoffs().map(|event| event.at))
	}
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Count {
	week: i64,
	before: i64
}

impl Count {
	/// Counts a ticket once per week, however often it shows up in it.
	fn add(&mut self, times: impl Iterator<Item = Time>, now: Time) {
		let (mut week, mut before) = (false, false);
		for at in times {
			week |= at > now - WEEK && at <= now;
			before |= at > now - WEEK * 2 && at <= now - WEEK;
		}
		self.week += i64::from(week);
		self.before += i64::from(before);
	}
}

#[derive(Debug, Default)]
struct Report {
	tickets: Count,
	patterns: HashMap<Pattern, Count>
}

impl Report {
	fn new<'a>(tickets: impl Iterator<Item = &'a Ticket>, now: Time) -> Self {
		let mut report = Self::default();
		for ticket in tickets {
			report.tickets.add(ticket.with_agent(), now);
			let hits = ticket.hits(now);
			for pattern in Pattern::ALL {
				report.patterns.entry(pattern).or_default().add(
					hits.iter()
						.filter(|(hit, _)| *hit == pattern)
						.map(|(_, at)| *at),
					now
				);
			}
		}
		report
	}

	fn of(&self, pattern: Pattern) -> Count {
		self.patterns.get(&pattern).copied().unwrap_or_default()
	}

	fn common(&self, pattern: Pattern, rules: &AgentFriction) -> bool {
		let week = self.of(pattern).week;
		week >= i64::from(rules.min_tickets)
			&& share(week, self.tickets.week) * 100.0
				>= f64::from(rules.min_share_percent)
	}

	fn figures(&self, pattern: Pattern, rules: &AgentFriction) -> Figures {
		Figures {
			count: self.of(pattern),
			tickets: self.tickets,
			min_tickets: rules.min_tickets,
			min_share_percent: rules.min_share_percent
		}
	}
}

/// All that goes into a public issue besides fixed text, so it holds numbers
/// only.
#[derive(Debug, Clone, Copy)]
struct Figures {
	count: Count,
	tickets: Count,
	min_tickets: u32,
	min_share_percent: u32
}

fn body(text: &Text, figures: Figures) -> String {
	let Figures {
		count,
		tickets,
		min_tickets,
		min_share_percent
	} = figures;
	let percent = |part, whole| share(part, whole) * 100.0;
	format!(
		"Frost's own ticket numbers show this pattern. It was found by counting, so the \
		 cause isn't known yet.\n\n### What players experience\n{}\n\n### How it's \
		 measured\n{}\n\n| | Tickets | Of tickets with Frost | Share \
		 |\n|---|---|---|---|\n| Last 7 days | {} | {} | {:.1}% |\n| 7 days before | {} \
		 | {} | {:.1}% |\n\n### Where to look\n{}\n\n### When it's fixed\nThe cause is \
		 shown in the code and removed, with a test for it, and a week after the \
		 release the number is under {min_tickets} tickets or {min_share_percent}% of \
		 tickets with Frost.",
		text.players,
		text.measured,
		count.week,
		tickets.week,
		percent(count.week, tickets.week),
		count.before,
		tickets.before,
		percent(count.before, tickets.before),
		text.look
	)
}

/// Half as common again as when it was last filed, and by enough tickets to
/// matter.
fn clearly_worse(
	report: &Report,
	pattern: Pattern,
	filed: &support_friction_issues::Model,
	rules: &AgentFriction
) -> bool {
	let week = report.of(pattern).week;
	week >= filed.tickets + i64::from(rules.min_tickets)
		&& week * filed.total * 2 >= filed.tickets * report.tickets.week * 3
}

/// The patterns to file now, the most common first.
fn due(
	report: &Report,
	past: &[support_friction_issues::Model],
	rules: &AgentFriction,
	now: Time
) -> Vec<Pattern> {
	let today = midnight(now.to_utc().date_naive());
	let filed_today = past.iter().filter(|row| row.created_at >= today).count();
	let refile_at =
		|closed: Time| closed + TimeDelta::days(rules.refile_after_days.into());
	let mut due: Vec<Pattern> = Pattern::ALL
		.into_iter()
		.filter(|pattern| pattern.text().is_some() && report.common(*pattern, rules))
		.filter(|pattern| {
			past.iter()
				.filter(|row| row.pattern == pattern.key())
				.all(|row| {
					row.closed_at.is_some_and(|closed| {
						refile_at(closed) <= now
							|| clearly_worse(report, *pattern, row, rules)
					})
				})
		})
		.collect();
	due.sort_by_key(|pattern| -report.of(*pattern).week);
	due.truncate((rules.issues_per_day as usize).saturating_sub(filed_today));
	due
}

async fn load(
	db: &impl ConnectionTrait,
	since: Time
) -> Result<HashMap<Uuid, Ticket>, DbErr> {
	let query = |sql: &str, values: Vec<sea_orm::Value>| {
		Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
	};
	let mut tickets: HashMap<Uuid, Ticket> =
		TicketRow::find_by_statement(query(TICKETS_SQL, vec![
			since.into(),
			MAX_TICKETS.into(),
		]))
		.all(db)
		.await?
		.into_iter()
		.map(|row| {
			(row.id, Ticket {
				category: row.category,
				..Default::default()
			})
		})
		.collect();
	let ids: Vec<Uuid> = tickets.keys().copied().collect();
	for row in
		MessageRow::find_by_statement(query(MESSAGES_SQL, vec![ids.clone().into()]))
			.all(db)
			.await?
	{
		let author = match row.author.as_str() {
			"contact" => Author::Player,
			"agent" => Author::Agent,
			"staff" => Author::Staff,
			_ => Author::Auto
		};
		if let Some(ticket) = tickets.get_mut(&row.ticket_id) {
			ticket.messages.push(Message { at: row.at, author });
		}
	}
	for event in Event::find_by_statement(query(EVENTS_SQL, vec![ids.clone().into()]))
		.all(db)
		.await?
	{
		if let Some(ticket) = tickets.get_mut(&event.ticket_id) {
			ticket.events.push(event);
		}
	}
	for row in IssueRow::find_by_statement(query(ISSUES_SQL, vec![ids.into()]))
		.all(db)
		.await?
	{
		if let Some(ticket) = tickets.get_mut(&row.ticket_id) {
			ticket.issue_at = Some(row.at);
		}
	}
	Ok(tickets)
}

async fn mark_closed(
	db: &impl ConnectionTrait,
	id: Uuid,
	now: Time
) -> Result<(), DbErr> {
	SupportFrictionIssues::update_many()
		.col_expr(
			support_friction_issues::Column::ClosedAt,
			Expr::value(Some(now))
		)
		.filter(support_friction_issues::Column::Id.eq(id))
		.exec(db)
		.await?;
	Ok(())
}

async fn past(
	db: &impl ConnectionTrait
) -> Result<Vec<support_friction_issues::Model>, DbErr> {
	SupportFrictionIssues::find()
		.order_by_desc(support_friction_issues::Column::CreatedAt)
		.limit(MAX_PAST)
		.all(db)
		.await
}

/// Takes the pattern before anything is sent. Only one row may be open per
/// pattern, so two backends running at once can't file the same issue twice.
async fn claim(
	db: &impl ConnectionTrait,
	rules: &AgentFriction,
	report: &Report,
	pattern: Pattern,
	now: Time
) -> Result<Option<Uuid>, DbErr> {
	let id = Uuid::now_v7();
	let claimed = SupportFrictionIssues::insert(support_friction_issues::ActiveModel {
		id: Set(id),
		pattern: Set(pattern.key().to_owned()),
		repo: Set(rules.repo.clone()),
		number: Set(None),
		tickets: Set(report.of(pattern).week),
		total: Set(report.tickets.week),
		created_at: Set(now),
		closed_at: Set(None)
	})
	.on_conflict(OnConflict::new().do_nothing().to_owned())
	.exec_without_returning(db)
	.await?;
	Ok((claimed > 0).then_some(id))
}

async fn record(
	db: &impl ConnectionTrait,
	id: Uuid,
	filed: Result<CreatedIssue, GitHubError>,
	now: Time
) -> Result<(), DbErr> {
	match filed {
		Ok(issue) => {
			SupportFrictionIssues::update_many()
				.col_expr(
					support_friction_issues::Column::Number,
					Expr::value(i32::try_from(issue.number).ok())
				)
				.filter(support_friction_issues::Column::Id.eq(id))
				.exec(db)
				.await?;
			tracing::info!(
				url = issue.html_url,
				"filed an issue about a support pattern"
			);
		}
		Err(error) => {
			tracing::warn!(%error, "couldn't file an issue about a support pattern");
			if error.safe_to_retry() {
				SupportFrictionIssues::delete_by_id(id).exec(db).await?;
			} else {
				// GitHub may have it, so this waits like a closed one.
				mark_closed(db, id, now).await?;
			}
		}
	}
	Ok(())
}

fn over(found: &IssueLookup) -> bool {
	match found {
		IssueLookup::Found(issue) => issue.state != "open",
		IssueLookup::Moved(_) | IssueLookup::Gone => true
	}
}

async fn check_open(state: &ApiState, now: Time) -> Result<(), DbErr> {
	let db = &state.database;
	let rows = SupportFrictionIssues::find()
		.filter(support_friction_issues::Column::ClosedAt.is_null())
		.all(db)
		.await?;
	for row in rows {
		let closed = match row.number {
			None => row.created_at + FILING_STUCK < now,
			Some(number) => {
				let github = state.support_runtime.github();
				match github.issue(&state.client, &row.repo, number).await {
					Ok(found) => over(&found),
					Err(error) => {
						tracing::warn!(%error, repo = row.repo, number, "couldn't check an issue about a support pattern");
						false
					}
				}
			}
		};
		if closed {
			mark_closed(db, row.id, now).await?;
		}
	}
	Ok(())
}

async fn tell_staff(
	state: &ApiState,
	rules: &AgentFriction,
	report: &Report,
	now: Time
) -> Result<(), DbErr> {
	if !report.common(Pattern::StaffSlow, rules) {
		return pacing::settle(state, alerts::STAFF_REPLIES_SLOW).await;
	}
	let recent = SupportAlerts::find()
		.filter(support_alerts::Column::Kind.eq(alerts::STAFF_REPLIES_SLOW))
		.filter(support_alerts::Column::CreatedAt.gt(now - WEEK))
		.count(&state.database)
		.await?;
	if recent > 0 {
		return Ok(());
	}
	let count = report.of(Pattern::StaffSlow);
	pacing::raise_once(
		state,
		alerts::STAFF_REPLIES_SLOW,
		json!({
			"tickets": count.week,
			"tickets_before": count.before,
			"total": report.tickets.week,
			"total_before": report.tickets.before
		})
	)
	.await
}

async fn run(state: &ApiState) -> Result<(), DbErr> {
	let rules = state.settings.get().support_agent.friction.clone();
	let github = state.support_runtime.github();
	if !rules.enabled || !github.configured() {
		return Ok(());
	}
	let db = &state.database;
	let now = Utc::now().fixed_offset();
	check_open(state, now).await?;
	let tickets = load(db, now - WEEK * 2).await?;
	let report = Report::new(tickets.values(), now);
	tell_staff(state, &rules, &report, now).await?;
	for pattern in due(&report, &past(db).await?, &rules, now) {
		let Some(text) = pattern.text() else {
			continue;
		};
		let Some(id) = claim(db, &rules, &report, pattern, now).await? else {
			continue;
		};
		let body = body(&text, report.figures(pattern, &rules));
		let filed = github
			.create_issue(&state.client, &rules.repo, text.title, &body)
			.await;
		record(db, id, filed, now).await?;
	}
	Ok(())
}

pub(in crate::api) fn spawn_friction_watch(state: ApiState) {
	tokio::spawn(async move {
		sleep(START_DELAY).await;
		let mut ticks = interval(RUN_EVERY);
		ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			ticks.tick().await;
			if let Err(error) = run(&state).await {
				tracing::warn!(%error, "the support pattern check failed");
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use std::slice;

	use chrono::TimeZone;
	use reqwest::StatusCode;
	use sea_orm::TransactionTrait;

	use super::*;
	use crate::api::support::{fix_wait::tests::Scratch, github::RemoteIssue};

	fn now() -> Time {
		Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0)
			.single()
			.expect("valid time")
			.fixed_offset()
	}

	/// Minutes after a start two days before `now`.
	fn at(minutes: i64) -> Time {
		now() - TimeDelta::days(2) + TimeDelta::minutes(minutes)
	}

	fn event(minutes: i64, kind: &str) -> Event {
		Event {
			ticket_id: Uuid::nil(),
			at: at(minutes),
			kind: kind.to_owned(),
			from: None,
			to: None,
			reason: None,
			action: None,
			file: None,
			by_agent: false,
			until: None
		}
	}

	fn taken(minutes: i64) -> Event {
		Event {
			to: Some("agent".to_owned()),
			..event(minutes, "assign")
		}
	}

	fn handoff(minutes: i64, reason: &str) -> Event {
		Event {
			reason: Some(reason.to_owned()),
			..event(minutes, "handoff")
		}
	}

	fn status(minutes: i64, from: &str, to: &str, reason: &str) -> Event {
		Event {
			from: Some(from.to_owned()),
			to: Some(to.to_owned()),
			reason: Some(reason.to_owned()),
			..event(minutes, "status")
		}
	}

	fn request(minutes: i64, file: &str, by_agent: bool) -> Event {
		Event {
			action: Some("added".to_owned()),
			file: Some(file.to_owned()),
			by_agent,
			..event(minutes, "request")
		}
	}

	fn ticket(messages: &[(i64, Author)], events: Vec<Event>) -> Ticket {
		Ticket {
			messages: messages
				.iter()
				.map(|(minutes, author)| Message {
					at: at(*minutes),
					author: *author
				})
				.collect(),
			events,
			..Default::default()
		}
	}

	fn seen(ticket: &Ticket) -> Vec<Pattern> {
		let hits = ticket.hits(now());
		Pattern::ALL
			.into_iter()
			.filter(|pattern| hits.iter().any(|(hit, _)| hit == pattern))
			.collect()
	}

	use Author::{Agent, Auto, Player, Staff};

	#[test]
	fn asking_for_a_person_is_sorted_by_what_the_agent_did_before() {
		let asked = |messages: &[(i64, Author)], mut events: Vec<Event>| {
			events.insert(0, taken(0));
			let last = messages.last().expect("a message").0;
			events.push(handoff(last, "human"));
			let mut ticket = ticket(messages, events);
			ticket.messages.push(Message {
				at: at(last + 5),
				author: Staff
			});
			seen(&ticket)
		};
		assert_eq!(asked(&[(0, Player), (1, Player)], vec![]), [
			Pattern::PersonBeforeReply
		]);
		assert_eq!(
			asked(&[(0, Player), (3, Agent), (4, Player)], vec![request(
				2,
				"latest_log",
				true
			)]),
			[Pattern::PersonAfterFileRequest]
		);
		assert_eq!(
			asked(&[(0, Player), (4, Player)], vec![request(
				2,
				"latest_log",
				true
			)]),
			[Pattern::PersonAfterFileRequest]
		);
		assert_eq!(
			asked(
				&[
					(0, Player),
					(3, Agent),
					(4, Player),
					(6, Agent),
					(7, Player)
				],
				vec![request(2, "latest_log", true)]
			),
			[Pattern::PersonAfterAnswer]
		);
		let chatty = [
			(0, Player),
			(3, Agent),
			(4, Player),
			(5, Player),
			(6, Player),
			(7, Player)
		];
		assert_eq!(asked(&chatty, vec![]), []);
		assert_eq!(asked(&chatty[..5], vec![]), [Pattern::PersonAfterAnswer]);
	}

	#[test]
	fn other_handoffs_arent_requests_for_a_person() {
		let ticket = ticket(&[(0, Player), (20, Staff)], vec![
			taken(0),
			handoff(1, "agent_error"),
		]);
		assert_eq!(seen(&ticket), []);
	}

	#[test]
	fn a_slow_first_reply_counts_only_while_the_agent_could_answer() {
		let first = |messages: &[(i64, Author)], events| seen(&ticket(messages, events));
		let slow = [Pattern::FirstReplySlow];
		assert_eq!(first(&[(0, Player), (11, Agent)], vec![taken(0)]), slow);
		assert_eq!(first(&[(0, Player), (9, Agent)], vec![taken(0)]), []);
		assert_eq!(first(&[(0, Player), (90, Agent)], vec![taken(0)]), slow);
		assert_eq!(first(&[(0, Player), (9, Auto)], vec![taken(0)]), []);
		assert_eq!(first(&[(0, Player), (20, Staff)], vec![]), []);
		// The agent took it late, so the wait starts there.
		assert_eq!(first(&[(0, Player), (65, Agent)], vec![taken(60)]), []);
		assert_eq!(first(&[(0, Player), (75, Agent)], vec![taken(60)]), slow);
		assert_eq!(
			first(&[(0, Player), (20, Agent)], vec![
				taken(0),
				request(5, "latest_log", true)
			]),
			[]
		);
		// A greeting waits for the player to describe the problem.
		let greeting = || {
			vec![
				taken(0),
				status(1, "open", "pending", "greeting_only"),
				status(60, "pending", "open", "contact_reply"),
			]
		};
		assert_eq!(
			first(&[(0, Player), (60, Player), (62, Agent)], greeting()),
			[]
		);
		assert_eq!(
			first(&[(0, Player), (60, Player), (75, Agent)], greeting()),
			slow
		);
		assert_eq!(
			first(&[(0, Player), (5, Agent), (6, Player), (20, Agent)], vec![
				taken(0)
			]),
			[]
		);
	}

	#[test]
	fn an_unanswered_message_needs_an_open_ticket_the_agent_owns() {
		let later = |events: Vec<Event>, answer: i64| {
			seen(&ticket(
				&[(0, Player), (1, Agent), (10, Player), (answer, Agent)],
				[
					vec![taken(0), status(1, "open", "pending", "agent")],
					events
				]
				.concat()
			))
		};
		let back = || status(10, "pending", "open", "contact_reply");
		assert_eq!(later(vec![back()], 41), [Pattern::Unanswered]);
		assert_eq!(later(vec![back()], 39), []);
		// A thank-you leaves the ticket pending.
		assert_eq!(later(vec![], 400), []);
		let pause = Event {
			until: Some(at(100)),
			..event(5, "pause")
		};
		assert_eq!(later(vec![pause.clone(), back()], 90), []);
		assert_eq!(later(vec![pause, back(), event(12, "resume")], 90), [
			Pattern::Unanswered
		]);
		assert_eq!(later(vec![back(), event(15, "claim")], 90), []);
	}

	#[test]
	fn a_wait_that_isnt_over_yet_doesnt_count() {
		let fresh = Ticket {
			messages: vec![Message {
				at: now() - TimeDelta::minutes(9),
				author: Player
			}],
			events: vec![Event {
				at: now() - TimeDelta::minutes(9),
				..taken(0)
			}],
			..Default::default()
		};
		assert_eq!(seen(&fresh), []);
	}

	#[test]
	fn a_bug_handed_over_without_an_issue_counts_after_an_hour() {
		let bug = |category: &str, reason: &str, issue: Option<i64>| {
			let mut ticket = ticket(&[(0, Player), (1, Agent), (30, Staff)], vec![
				taken(0),
				handoff(2, reason),
			]);
			ticket.category = Some(category.to_owned());
			ticket.issue_at = issue.map(at);
			seen(&ticket)
		};
		assert_eq!(bug("bug", "agent_error", None), [Pattern::BugNotFiled]);
		assert_eq!(bug("crash", "agent_error", Some(90)), [
			Pattern::BugNotFiled
		]);
		assert_eq!(bug("crash", "agent_error", Some(50)), []);
		assert_eq!(bug("how_to", "agent_error", None), []);
		assert_eq!(bug("bug", "self_harm", None), []);
	}

	#[test]
	fn slow_staff_counts_only_open_tickets_nobody_answered() {
		let slow = |staff: i64, events: Vec<Event>| {
			seen(&ticket(
				&[(0, Player), (1, Agent), (3, Auto), (staff, Staff)],
				[vec![taken(0), handoff(2, "agent_error")], events].concat()
			))
		};
		assert_eq!(slow(363, vec![]), [Pattern::StaffSlow]);
		assert_eq!(slow(361, vec![]), []);
		assert_eq!(slow(500, vec![status(50, "open", "resolved", "staff")]), []);
		let back = Event {
			to: Some("agent".to_owned()),
			..event(50, "hand_back")
		};
		assert_eq!(slow(500, vec![back]), []);
	}

	#[test]
	fn the_same_file_counts_when_the_agent_asks_again() {
		let asks = |events: Vec<Event>| seen(&ticket(&[], events));
		assert_eq!(
			asks(vec![
				request(1, "latest_log", true),
				request(9, "latest_log", true)
			]),
			[Pattern::SameFileTwice]
		);
		assert_eq!(
			asks(vec![
				request(1, "latest_log", true),
				request(9, "mod_list", true)
			]),
			[]
		);
		assert_eq!(
			asks(vec![
				request(1, "latest_log", true),
				request(9, "latest_log", false)
			]),
			[]
		);
	}

	#[test]
	fn a_reopen_counts_only_after_the_agent_solved_it() {
		let reopened = |by: &str, days: i64| {
			let back = Event {
				at: at(0) + TimeDelta::days(days),
				..status(0, "resolved", "open", "contact_reply")
			};
			seen(&ticket(&[], vec![status(0, "open", "resolved", by), back]))
		};
		assert_eq!(reopened("agent", 1), [Pattern::Reopened]);
		assert_eq!(reopened("agent", 8), []);
		assert_eq!(reopened("staff", 1), []);
	}

	#[test]
	fn weeks_count_a_ticket_once_each() {
		let mut report = Count::default();
		let days = |days: i64| now() - TimeDelta::days(days);
		report.add([days(1), days(2), days(8)].into_iter(), now());
		report.add([days(7), days(15)].into_iter(), now());
		assert_eq!(report, Count { week: 1, before: 2 });
		let asked = ticket(&[(0, Player)], vec![taken(0), handoff(0, "human")]);
		let report = Report::new([&asked].into_iter(), now());
		assert_eq!(report.tickets.week, 1);
		assert_eq!(report.of(Pattern::PersonBeforeReply).week, 1);
		assert_eq!(report.of(Pattern::PersonAfterAnswer).week, 0);
	}

	fn report(total: i64, weeks: &[(Pattern, i64)]) -> Report {
		Report {
			tickets: Count {
				week: total,
				before: total
			},
			patterns: weeks
				.iter()
				.map(|(pattern, week)| {
					(*pattern, Count {
						week: *week,
						before: 0
					})
				})
				.collect()
		}
	}

	fn filed(
		pattern: Pattern,
		created_days: i64,
		closed_days: Option<i64>
	) -> support_friction_issues::Model {
		support_friction_issues::Model {
			id: Uuid::nil(),
			pattern: pattern.key().to_owned(),
			repo: "Polyfrost/support-agent".to_owned(),
			number: Some(1),
			tickets: 20,
			total: 400,
			created_at: now() - TimeDelta::days(created_days),
			closed_at: closed_days.map(|days| now() - TimeDelta::days(days))
		}
	}

	#[test]
	fn a_pattern_needs_enough_tickets_and_a_big_enough_share() {
		let rules = AgentFriction::default();
		let due = |total, week| {
			due(
				&report(total, &[(Pattern::Reopened, week)]),
				&[],
				&rules,
				now()
			)
		};
		assert_eq!(due(400, 5), [Pattern::Reopened]);
		assert_eq!(due(400, 4), []);
		assert_eq!(due(1000, 9), []);
		assert_eq!(due(0, 0), []);
	}

	#[test]
	fn at_most_two_a_day_and_the_most_common_first() {
		let rules = AgentFriction::default();
		let report = report(400, &[
			(Pattern::Reopened, 10),
			(Pattern::Unanswered, 30),
			(Pattern::StaffSlow, 90),
			(Pattern::PersonBeforeReply, 20)
		]);
		let due =
			|past: &[support_friction_issues::Model]| due(&report, past, &rules, now());
		assert_eq!(due(&[]), [Pattern::Unanswered, Pattern::PersonBeforeReply]);
		let today = filed(Pattern::Unanswered, 0, None);
		assert_eq!(due(slice::from_ref(&today)), [Pattern::PersonBeforeReply]);
		assert_eq!(due(&[today, filed(Pattern::PersonBeforeReply, 0, None)]), [
		]);
		assert_eq!(
			due(&[
				filed(Pattern::Unanswered, 1, None),
				filed(Pattern::PersonBeforeReply, 1, None)
			]),
			[Pattern::Reopened]
		);
	}

	#[test]
	fn an_open_issue_blocks_and_a_closed_one_rests_unless_it_got_worse() {
		let rules = AgentFriction::default();
		let due = |week, past| {
			due(
				&report(400, &[(Pattern::Reopened, week)]),
				&[past],
				&rules,
				now()
			)
		};
		let open = || filed(Pattern::Reopened, 90, None);
		let closed = |days| filed(Pattern::Reopened, 30, Some(days));
		assert_eq!(due(200, open()), []);
		assert_eq!(due(20, closed(13)), []);
		assert_eq!(due(29, closed(13)), []);
		assert_eq!(due(30, closed(13)), [Pattern::Reopened]);
		assert_eq!(due(20, closed(14)), [Pattern::Reopened]);
	}

	#[test]
	fn issues_hold_fixed_text_and_numbers_only() {
		let figures = |week, tickets| Figures {
			count: Count { week, before: 7 },
			tickets: Count {
				week: tickets,
				before: 350
			},
			min_tickets: 5,
			min_share_percent: 1
		};
		// Doesn't build once a field can carry text.
		let Figures {
			count: Count { week: _, before: _ },
			tickets: _,
			min_tickets: _,
			min_share_percent: _
		}: Figures = figures(1, 1);
		let _: fn(&Text, Figures) -> String = body;
		let words = |text: &str| text.replace(|c: char| c.is_ascii_digit(), "");
		for pattern in Pattern::ALL {
			let Some(text) = pattern.text() else {
				assert_eq!(pattern, Pattern::StaffSlow);
				continue;
			};
			let shown = body(&text, figures(18, 400));
			assert!(
				shown.contains("| Last 7 days | 18 | 400 | 4.5% |"),
				"{shown}"
			);
			assert!(
				shown.contains("| 7 days before | 7 | 350 | 2.0% |"),
				"{shown}"
			);
			assert!(
				shown.contains("under 5 tickets or 1% of tickets"),
				"{shown}"
			);
			for part in [text.players, text.measured, text.look] {
				assert!(shown.contains(part));
			}
			assert_eq!(words(&shown), words(&body(&text, figures(25, 500))));
			for banned in ["@", "://", "polyfrost.org", "localhost", "discord"] {
				assert!(!shown.to_lowercase().contains(banned), "{banned}: {shown}");
			}
			assert!(text.title.chars().count() <= 80, "{}", text.title);
		}
	}

	#[test]
	fn an_issue_is_over_once_its_closed_moved_or_deleted() {
		let found = |state: &str| {
			let issue: RemoteIssue = serde_json::from_value(json!({
				"number": 1,
				"html_url": "",
				"title": "",
				"state": state,
				"repository_url": ""
			}))
			.expect("an issue");
			IssueLookup::Found(issue)
		};
		assert!(!over(&found("open")));
		assert!(over(&found("closed")));
		assert!(over(&IssueLookup::Moved(String::new())));
		assert!(over(&IssueLookup::Gone));
	}

	#[tokio::test]
	async fn tickets_load_with_what_players_saw() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let ticket = scratch.ticket("NULL").await;
		let id = ticket.id;
		let row = |minutes: i64, author: &str, rest: &str| {
			format!(
				"INSERT INTO support_messages (ticket_id, author_kind, channel, \
				 content, internal, delivery, draft_state, created_at) VALUES ('{id}', \
				 '{author}', 'discord', '', {rest}, now() - interval '3 days' + \
				 interval '{minutes} minutes');"
			)
		};
		let event = |minutes: i64, kind: &str, data: &str| {
			format!(
				"INSERT INTO support_events (ticket_id, kind, data, created_at) VALUES \
				 ('{id}', '{kind}', '{data}', now() - interval '3 days' + interval \
				 '{minutes} minutes');"
			)
		};
		let sent = "false, 'sent', NULL";
		scratch
			.run(
				[
					format!(
						"UPDATE support_tickets SET category = 'bug', status = 'open' \
						 WHERE id = '{id}';"
					),
					row(0, "contact", sent),
					row(1, "system", sent),
					row(2, "agent", "true, 'sent', NULL"),
					row(3, "agent", "false, 'held', NULL"),
					row(4, "agent", "false, 'sent', 'pending'"),
					row(12, "agent", "false, 'sent', 'sent'"),
					row(13, "contact", sent),
					event(0, "assign", r#"{"to": "agent"}"#),
					event(
						12,
						"request",
						r#"{"action": "added", "kind": "latest_log", "agent_run_id": "x"}"#
					),
					event(12, "issue", "{}"),
					event(13, "pause", r#"{"until": "2026-01-01T00:00:00Z"}"#),
					event(
						14,
						"handoff",
						r#"{"reason": "human", "agent_run_id": null}"#
					)
				]
				.concat()
			)
			.await;
		let now = Utc::now().fixed_offset();
		let mut loaded = load(&scratch.db, now - WEEK * 2).await.expect("test step");
		let ticket = loaded.remove(&id).expect("the ticket");
		let authors: Vec<Author> = ticket
			.messages
			.iter()
			.map(|message| message.author)
			.collect();
		assert_eq!(authors, [Player, Agent, Player]);
		assert_eq!(ticket.events.len(), 4);
		assert!(ticket.issue_at.is_none());
		let hits: Vec<Pattern> =
			ticket.hits(now).into_iter().map(|(hit, _)| hit).collect();
		assert_eq!(hits, [
			Pattern::FirstReplySlow,
			Pattern::PersonAfterFileRequest,
			Pattern::BugNotFiled,
			Pattern::StaffSlow
		]);

		scratch.issue(&scratch.load(id).await, "open").await;
		let loaded = load(&scratch.db, now - WEEK * 2).await.expect("test step");
		assert!(loaded[&id].issue_at.is_some());
		scratch
			.run(format!(
				"UPDATE support_tickets SET updated_at = now() - interval '15 days' \
				 WHERE id = '{id}'"
			))
			.await;
		let loaded = load(&scratch.db, now - WEEK * 2).await.expect("test step");
		assert!(!loaded.contains_key(&id));
	}

	#[tokio::test]
	async fn filing_is_remembered_and_failures_are_kept_apart() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = scratch.db.begin().await.expect("test step");
		db.execute_unprepared("DELETE FROM support_friction_issues")
			.await
			.expect("test step");
		let rules = AgentFriction::default();
		let report = report(400, &[
			(Pattern::Reopened, 10),
			(Pattern::Unanswered, 30),
			(Pattern::PersonBeforeReply, 20)
		]);
		let day = |days| now() + TimeDelta::days(days);
		let created = || {
			Ok(CreatedIssue {
				number: 7,
				html_url: String::new()
			})
		};
		let file = async |now, answer: fn() -> Result<CreatedIssue, GitHubError>| {
			let past = past(&db).await.expect("test step");
			let mut filed = Vec::new();
			for pattern in due(&report, &past, &rules, now) {
				let id = claim(&db, &rules, &report, pattern, now)
					.await
					.expect("test step")
					.expect("nobody else has it");
				record(&db, id, answer(), now).await.expect("test step");
				filed.push(pattern);
			}
			filed
		};
		let rows = async || {
			SupportFrictionIssues::find()
				.order_by_asc(support_friction_issues::Column::Pattern)
				.all(&db)
				.await
				.expect("test step")
		};

		let both = [Pattern::Unanswered, Pattern::PersonBeforeReply];
		let refused = || {
			Err(GitHubError::Status {
				status: StatusCode::FORBIDDEN,
				body: String::new()
			})
		};
		assert_eq!(file(now(), refused).await, both);
		assert_eq!(rows().await, []);

		assert_eq!(file(now(), created).await, both);
		assert_eq!(file(now(), created).await, []);
		let kept = rows().await;
		assert_eq!(kept.len(), 2);
		assert!(kept.iter().all(|row| row.number == Some(7)
			&& row.closed_at.is_none()
			&& row.total == 400));
		let again = claim(&db, &rules, &report, Pattern::Unanswered, day(1)).await;
		assert_eq!(again.expect("test step"), None);

		let unclear = || Err(GitHubError::Shape("cut off".to_owned()));
		assert_eq!(file(day(1), unclear).await, [Pattern::Reopened]);
		assert_eq!(file(day(2), created).await, []);
		let kept = rows().await;
		assert_eq!(kept.len(), 3);
		assert_eq!(kept[1].pattern, "reopened");
		assert_eq!(kept[1].number, None);
		assert_eq!(kept[1].closed_at, Some(day(1)));
		assert_eq!(file(day(15), created).await, [Pattern::Reopened]);
		db.rollback().await.expect("test step");
	}
}
