//! The hold a ticket sits on while a bug it's linked to waits for its fix.

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportResolution,
		SupportTicketStatus
	},
	support_contacts,
	support_events,
	support_messages,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	Statement,
	TransactionTrait,
	sea_query::{Expr, SimpleExpr}
};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::tracked::Reconciled,
			copy,
			discord,
			events,
			issue_sync,
			messages::{self, NewMessage},
			releases::{Delivered, deliver, deliver_any_age, lock_ticket},
			settings::SupportSettings,
			snooze,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const WAITING_FIX: &str = "waiting_fix";
const BATCH: u64 = 100;

const WAITING_SQL: &str = "(support_tickets.status = 'on_hold' AND (SELECT \
                           e.data->>'reason' FROM support_events e WHERE e.ticket_id = \
                           support_tickets.id AND e.kind = 'status' ORDER BY e.id DESC \
                           LIMIT 1) IS NOT DISTINCT FROM 'waiting_fix')";

// Marking a fix as shipped settles the question before it adds the watches, so
// a question answered a moment ago still counts. A question or a watch never
// expires by itself (the project can be archived, or the version never come
// out), so a closed bug stops counting after 30 days.
const AWAITED_SQL: &str =
	"SELECT bool_or(i.state <> 'draft') AS filed FROM support_ticket_issues l JOIN \
	 support_issues i ON i.id = l.issue_id WHERE l.ticket_id = $1 AND i.id IS DISTINCT \
	 FROM $2 AND i.gone_at IS NULL AND (i.state IN ('draft', 'open') OR (i.state IN \
	 ('closed_completed', 'closed_duplicate') AND GREATEST(i.closed_at, l.created_at) > \
	 now() - interval '30 days' AND (EXISTS (SELECT 1 FROM support_needs_you n WHERE \
	 n.issue_id = i.id AND n.kind IN ('fixed_version', 'duplicate_of') AND (n.done_at \
	 IS NULL OR n.done_at > now() - interval '5 minutes')) OR EXISTS (SELECT 1 FROM \
	 support_release_watches w WHERE w.ticket_id = l.ticket_id AND w.issue_id = i.id \
	 AND w.fired_at IS NULL))))";

pub(super) fn waiting_filter() -> SimpleExpr { Expr::cust(WAITING_SQL) }

/// Whether the ticket has a linked bug that is a draft, open, or fixed without
/// the player having been told. `Some(false)` when it only has drafts.
/// `shipped` is an issue whose fix is going out right now.
pub(super) async fn awaited(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	shipped: Option<Uuid>
) -> Result<Option<bool>, DbErr> {
	match db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			AWAITED_SQL,
			[ticket_id.into(), shipped.into()]
		))
		.await?
	{
		Some(row) => row.try_get("", "filed"),
		None => Ok(None)
	}
}

pub(super) async fn is_waiting(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	Ok(ticket.status == SupportTicketStatus::OnHold
		&& ticket.incident_id.is_none()
		&& issue_sync::held_for(db, ticket.id, WAITING_FIX).await?)
}

/// Puts the ticket on hold until the fix ships. The player hears about it the
/// first time. With only a draft (`filed` false) there is nothing to tell yet.
pub(super) async fn wait(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	contact: &support_contacts::Model,
	ticket: support_tickets::Model,
	actor: Option<i32>,
	filed: bool
) -> Result<(support_tickets::Model, Option<support_messages::Model>), DbErr> {
	if !filed {
		return Ok((issue_sync::hold(db, ticket, actor).await?, None));
	}
	if is_waiting(db, &ticket).await? {
		return Ok((ticket, None));
	}
	let told = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.eq("status"))
		.filter(Expr::cust("support_events.data->>'reason' = 'waiting_fix'"))
		.count(db)
		.await?
		> 0;
	let held = hold(db, ticket, actor).await?;
	if told {
		return Ok((held, None));
	}
	let text = copy::WAITING_FOR_FIX;
	let line = messages::system_line(db, cipher, held.id, text).await?;
	discord::line(db, cipher, contact, &held, text, json!([])).await?;
	Ok((held, Some(line)))
}

/// [`wait`] without telling the player.
pub(super) async fn hold(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	actor: Option<i32>
) -> Result<support_tickets::Model, DbErr> {
	if is_waiting(db, &ticket).await? {
		return Ok(ticket);
	}
	let from = ticket.status;
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::OnHold);
	active.updated_at = Set(Utc::now().fixed_offset());
	active.pending_since = Set(None);
	active.reminded_at = Set(None);
	active.greeting_hold_at = Set(None);
	active.solve_check = Set(None);
	active.info_gathering_since = Set(None);
	active.snoozed_until = Set(None);
	active.snooze_release = Set(None);
	let held = active.update(db).await?;
	events::write(
		db,
		held.id,
		actor,
		"status",
		json!({ "from": from, "to": SupportTicketStatus::OnHold, "reason": WAITING_FIX })
	)
	.await?;
	Ok(held)
}

/// Ends the hold of a ticket whose player was just asked whether the fix works.
pub(super) async fn shipped(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.status = Set(SupportTicketStatus::Pending);
	active.updated_at = Set(now);
	active.pending_since = Set(Some(now));
	active.last_reply_at = Set(Some(now));
	let asked = active.update(db).await?;
	events::write(
		db,
		asked.id,
		None,
		"status",
		json!({
			"from": SupportTicketStatus::OnHold,
			"to": SupportTicketStatus::Pending,
			"reason": "fix_shipped",
		})
	)
	.await?;
	Ok(asked)
}

async fn is_over(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	Ok(is_waiting(db, ticket).await? && awaited(db, ticket.id, None).await?.is_none())
}

/// Reopens a ticket that waits for a fix none of its bugs will bring.
pub(super) async fn end(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	reason: &str
) -> Result<Option<Reconciled>, DbErr> {
	if !is_over(db, ticket).await? {
		return Ok(None);
	}
	let kept = Reconciled::unchanged(ticket.clone());
	let ended = snooze::end_hold(db, kept, None, reason).await?;
	Ok(ended.moved.then_some(ended))
}

/// Tells the player of a ticket the agent doesn't own that the bug won't be
/// fixed, and resolves the ticket if it only waited for that.
pub(super) async fn not_planned(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	ticket: support_tickets::Model
) -> Result<Delivered, DbErr> {
	let text = copy::ISSUE_NOT_PLANNED;
	if !is_over(db, &ticket).await? {
		return deliver(db, cipher, settings, ticket, text).await;
	}
	let mut told = deliver_any_age(db, cipher, ticket, text).await?;
	let resolution = SupportResolution::WontFix;
	let reason = "issue_not_planned";
	told.ticket = match tickets::auto_resolve(
		db,
		told.ticket,
		resolution,
		None,
		None,
		reason,
		false
	)
	.await?
	{
		Ok(resolved) => resolved,
		Err(kept) => kept.ticket
	};
	Ok(told)
}

/// Reopens the tickets whose bug was unlinked, deleted, merged into a closed
/// one or closed without a fix message, since nothing else ends their hold.
pub(super) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let ids: Vec<Uuid> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.filter(waiting_filter())
		.filter(support_tickets::Column::IncidentId.is_null())
		.filter(Expr::cust(format!(
			"({}) IS NULL",
			AWAITED_SQL
				.replace("$1", "support_tickets.id")
				.replace("$2", "NULL")
		)))
		.order_by_asc(support_tickets::Column::UpdatedAt)
		.limit(BATCH)
		.into_tuple()
		.all(&state.database)
		.await?;
	for id in ids {
		if let Err(error) = sweep_one(state, id).await {
			tracing::warn!(%id, %error, "a wait for a fix couldn't end");
		}
	}
	Ok(())
}

async fn sweep_one(state: &ApiState, id: Uuid) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let Some(ticket) = lock_ticket(&txn, id).await? else {
		return Ok(());
	};
	let Some(ended) = end(&txn, &ticket, "fix_wait_over").await? else {
		return Ok(());
	};
	let ticket = &ended.ticket;
	let note = note(&txn, cipher, ticket, copy::FIX_WAIT_OVER).await?;
	txn.commit().await?;
	let staff_events = state.support_runtime.staff_events();
	staff_events.ticket_updated(ticket);
	staff_events.message(ticket, &note);
	snooze::wake_after(state, ticket, ended.wake, true).await;
	Ok(())
}

pub(super) async fn note(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	text: &str
) -> Result<support_messages::Model, DbErr> {
	messages::insert(db, cipher, NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::System),
		content: text,
		internal: true,
		to_agent: ticket.assignment == Some(SupportAssignment::Agent),
		..Default::default()
	})
	.await
}

#[cfg(test)]
pub(super) mod tests {
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{Database, DatabaseConnection};
	use tokio::sync::OnceCell;

	use super::*;
	use crate::api::support::{contacts, incidents, staff::issues::resolve_filed};

	pub(in crate::api::support) struct Scratch {
		pub(in crate::api::support) db: DatabaseConnection,
		pub(in crate::api::support) cipher: MessageCipher
	}

	impl Scratch {
		// Runs against a scratch database when SUPPORT_TEST_DATABASE_URL is set.
		pub(in crate::api::support) async fn open() -> Option<Self> {
			let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
			static MIGRATED: OnceCell<()> = OnceCell::const_new();
			let db = Database::connect(url).await.expect("test step");
			MIGRATED
				.get_or_init(|| async {
					Migrator::up(&db, None).await.expect("test step");
				})
				.await;
			let cipher = MessageCipher::from_config(
				"a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
				"a"
			)
			.expect("valid config")
			.expect("keys set");
			Some(Self { db, cipher })
		}

		pub(in crate::api::support) async fn run(&self, sql: String) {
			self.db.execute_unprepared(&sql).await.expect("test step");
		}

		pub(in crate::api::support) async fn ticket(
			&self,
			assignment: &str
		) -> support_tickets::Model {
			let id = Uuid::new_v4();
			self.run(format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
				 assignment) VALUES ('{id}', '{id}', 'discord', 'pending', {assignment})"
			))
			.await;
			self.load(id).await
		}

		pub(in crate::api::support) async fn staff(&self) -> i32 {
			self.db
				.query_one(Statement::from_string(
					DbBackend::Postgres,
					format!(
						"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{}') RETURNING \
						 id",
						Uuid::new_v4()
					)
				))
				.await
				.expect("test step")
				.expect("test step")
				.try_get_by_index(0)
				.expect("test step")
		}

		pub(in crate::api::support) async fn load(
			&self,
			id: Uuid
		) -> support_tickets::Model {
			tickets::by_id(&self.db, id)
				.await
				.expect("test step")
				.expect("test step")
		}

		pub(in crate::api::support) async fn contact(
			&self,
			ticket: &support_tickets::Model
		) -> support_contacts::Model {
			contacts::by_id(&self.db, ticket.contact_id)
				.await
				.expect("test step")
				.expect("test step")
		}

		pub(in crate::api::support) async fn issue(
			&self,
			ticket: &support_tickets::Model,
			state: &str
		) -> Uuid {
			let id = Uuid::new_v4();
			self.run(format!(
				"INSERT INTO support_issues (id, repo, number, title, state) VALUES \
				 ('{id}', 'test/{id}', 1, 'Crash', '{state}'); INSERT INTO \
				 support_ticket_issues (ticket_id, issue_id) VALUES ('{}', '{id}')",
				ticket.id
			))
			.await;
			id
		}

		pub(in crate::api::support) async fn says(
			&self,
			ticket: &support_tickets::Model,
			author: SupportAuthorKind,
			content: &str
		) {
			messages::insert(&self.db, &self.cipher, NewMessage {
				ticket_id: ticket.id,
				author_kind: Some(author),
				content,
				..Default::default()
			})
			.await
			.expect("test step");
		}

		pub(in crate::api::support) async fn filed(
			&self,
			assignment: &str
		) -> (support_tickets::Model, Uuid) {
			let ticket = self.ticket(assignment).await;
			let issue = self.issue(&ticket, "open").await;
			let contact = self.contact(&ticket).await;
			let (held, lines, _) =
				resolve_filed(&self.db, &self.cipher, None, &contact, ticket)
					.await
					.expect("test step");
			assert_eq!(held.status, SupportTicketStatus::OnHold);
			assert_eq!(held.resolution, None);
			assert_eq!(lines.len(), 1);
			let text = self.cipher.decrypt(&lines[0].content).expect("test step");
			assert_eq!(text, copy::WAITING_FOR_FIX);
			(held, issue)
		}
	}

	#[tokio::test]
	async fn a_filed_bug_holds_the_ticket_without_using_up_the_players_limit() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let (held, _) = scratch.filed("NULL").await;
		let db = &scratch.db;
		let used = async || {
			let listed = tickets::unsolved_of(db, held.contact_id).await;
			let counted = tickets::count_unsolved(db, held.contact_id).await;
			(
				listed.expect("test step").len(),
				counted.expect("test step")
			)
		};
		assert_eq!(used().await, (0, 0));

		let open = tickets::touch(db, held.clone(), Some(SupportTicketStatus::Open))
			.await
			.expect("test step");
		assert_eq!(used().await, (1, 1));

		let contact = scratch.contact(&open).await;
		let (again, line) = wait(db, &scratch.cipher, &contact, open, None, true)
			.await
			.expect("test step");
		assert_eq!(again.status, SupportTicketStatus::OnHold);
		assert!(line.is_none());
	}

	#[tokio::test]
	async fn a_bug_that_wont_be_fixed_ends_the_wait() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = &scratch.db;
		let settings = SupportSettings::default();
		let close = async |issue: Uuid| {
			scratch
				.run(format!(
					"UPDATE support_issues SET state = 'closed_not_planned' WHERE id = \
					 '{issue}'"
				))
				.await;
		};

		let (held, issue) = scratch.filed("NULL").await;
		let other = scratch.issue(&held, "open").await;
		close(issue).await;
		let told = not_planned(db, &scratch.cipher, &settings, held)
			.await
			.expect("test step");
		assert_eq!(told.ticket.status, SupportTicketStatus::OnHold);
		close(other).await;
		let told = not_planned(db, &scratch.cipher, &settings, told.ticket)
			.await
			.expect("test step");
		assert!(told.message.is_some());
		assert_eq!(told.ticket.status, SupportTicketStatus::Resolved);
		assert_eq!(told.ticket.resolution, Some(SupportResolution::WontFix));

		let (held, issue) = scratch.filed("'agent'").await;
		assert!(end(db, &held, "test").await.expect("test step").is_none());
		close(issue).await;
		let ended = end(db, &held, "test").await.expect("test step");
		let ended = ended.expect("the wait is over");
		assert_eq!(ended.ticket.status, SupportTicketStatus::Open);
		assert!(ended.wake.is_some());
	}

	#[tokio::test]
	async fn a_closed_bug_is_awaited_until_its_fix_message_went_out_or_is_overdue() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = &scratch.db;
		let (held, issue) = scratch.filed("'agent'").await;
		scratch
			.run(format!(
				"UPDATE support_issues SET state = 'closed_completed' WHERE id = \
				 '{issue}'; INSERT INTO support_needs_you (id, kind, issue_id) VALUES \
				 ('{issue}', 'fixed_version', '{issue}')"
			))
			.await;
		let found = async || awaited(db, held.id, None).await.expect("test step");
		assert_eq!(found().await, Some(true));
		scratch
			.run(format!(
				"UPDATE support_issues SET closed_at = now() - interval '31 days' WHERE \
				 id = '{issue}'"
			))
			.await;
		assert_eq!(found().await, Some(true));
		let age_link = async |days: u32| {
			scratch
				.run(format!(
					"UPDATE support_ticket_issues SET created_at = now() - interval \
					 '{days} days' WHERE issue_id = '{issue}'"
				))
				.await;
		};
		age_link(31).await;
		assert_eq!(found().await, None);
		age_link(0).await;
		scratch
			.run(format!(
				"UPDATE support_needs_you SET done_at = now() - interval '1 hour' WHERE \
				 id = '{issue}'"
			))
			.await;
		assert_eq!(found().await, None);
	}

	#[tokio::test]
	async fn leaving_an_incident_keeps_the_wait_for_a_filed_bug() {
		let Some(scratch) = Scratch::open().await else {
			return;
		};
		let db = &scratch.db;
		for (state, status) in [
			("open", SupportTicketStatus::OnHold),
			("closed_not_planned", SupportTicketStatus::Open)
		] {
			let ticket = scratch.ticket("'agent'").await;
			scratch.issue(&ticket, state).await;
			scratch
				.run(format!(
					"INSERT INTO support_incidents (id, title, status, public_message) \
					 VALUES ('{0}', 'Crash', 'fixed', 'Crash'); UPDATE support_tickets \
					 SET status = 'on_hold', incident_id = '{0}' WHERE id = '{0}'",
					ticket.id
				))
				.await;
			let left = incidents::leave(db, scratch.load(ticket.id).await, None, "staff")
				.await
				.expect("test step");
			assert_eq!(left.ticket.status, status);
			let waiting = is_waiting(db, &left.ticket).await.expect("test step");
			assert_eq!(waiting, status == SupportTicketStatus::OnHold);
			assert_eq!(left.wake.is_none(), waiting);
		}
	}
}
