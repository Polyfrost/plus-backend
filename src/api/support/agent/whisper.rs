//! One turn in which the agent answers a staff whisper on a ticket it doesn't
//! own. The answer is an internal note, and nothing else about the ticket
//! changes.

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportTicketStatus},
	support_agent_turns,
	support_contacts,
	support_messages,
	support_tickets
};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DatabaseConnection,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Select,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::perm,
		settings::Settings,
		support::{
			SupportError,
			SupportResult,
			agent::{
				filing::{self, NO_LIVE_TURN, lock_cutoff},
				pacing::{self, Pick},
				require_on,
				tickets::author_has,
				turns::{
					TurnBudget,
					TurnStarted,
					category_needs_person,
					expire,
					hourly_refused,
					keeps_agent_off,
					live,
					lock_ticket,
					may_act,
					not_actionable,
					running
				}
			},
			contacts,
			copy,
			messages,
			persona,
			screening::{self, OnFlag},
			settings::SupportAgentSettings,
			tickets
		}
	},
	utils::encryption::MessageCipher
};

/// The stream event and the work list reason. Agents that don't know it must
/// not start an ordinary turn for it, so it isn't a `wake`.
pub(super) const EVENT: &str = "answer_whisper";
/// The first turn and two retries.
const MAX_TURNS: usize = 3;
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(2);
/// However long a stop lasts, staff hear within this that no answer came.
const MAX_WAIT: TimeDelta = TimeDelta::hours(1);
const WAITED: &str = "GREATEST(support_tickets.whispered_at, (SELECT MAX(a.ended_at) \
                      FROM support_agent_turns a WHERE a.ticket_id = \
                      support_tickets.id)) < $1";

pub(super) fn offered(ticket: &support_tickets::Model) -> bool {
	ticket.whispered_at.is_some()
		&& ticket.status != SupportTicketStatus::Closed
		&& ticket.assignment != Some(SupportAssignment::Agent)
}

pub(super) fn whisper_only() -> SupportError {
	SupportError::conflict(
		"whisper_only",
		"Someone else has this ticket. This turn can only look things up and answer the \
		 whisper with a note"
	)
}

/// Asks for an answer to a whisper that was just sent. On the agent's own
/// tickets its next turn reads the whisper anyway.
pub(in crate::api::support) async fn sent(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	whisper: &support_messages::Model
) -> SupportResult<support_tickets::Model> {
	if !whisper.to_agent
		|| ticket.status == SupportTicketStatus::Closed
		|| ticket.assignment == Some(SupportAssignment::Agent)
		|| ticket.whispered_at.is_some()
		|| !author_has(db, whisper, perm::MANAGE_SUPPORT).await?
	{
		return Ok(ticket);
	}
	Ok(wait_from(db, ticket, Some(whisper.created_at)).await?)
}

async fn wait_from(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	at: Option<DateTime<FixedOffset>>
) -> Result<support_tickets::Model, DbErr> {
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.whispered_at = Set(at);
	active.update(db).await
}

/// The staff whispers nobody answered yet, oldest first.
async fn unanswered(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> SupportResult<Vec<support_messages::Model>> {
	let Some(since) = ticket.whispered_at else {
		return Ok(Vec::new());
	};
	let whispers = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(support_messages::Column::ToAgent.eq(true))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::CreatedAt.gte(since))
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?;
	let mut from_staff = Vec::new();
	for whisper in whispers {
		if author_has(db, &whisper, perm::MANAGE_SUPPORT).await? {
			from_staff.push(whisper);
		}
	}
	Ok(from_staff)
}

/// Records `note` as the turn's answer. Whispers sent after the turn started
/// keep waiting for a turn of their own.
pub(super) async fn answered(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	turn: support_agent_turns::Model,
	note: &support_messages::Model
) -> SupportResult<support_tickets::Model> {
	let later = unanswered(db, &ticket)
		.await?
		.into_iter()
		.map(|whisper| whisper.created_at)
		.find(|at| *at > turn.started_at);
	let mut active: support_agent_turns::ActiveModel = turn.into();
	active.answer_id = Set(Some(note.id));
	active.update(db).await?;
	Ok(wait_from(db, ticket, later).await?)
}

/// What a whisper turn shows the agent: the whispers to answer and its answers
/// to earlier ones.
pub(super) struct Exchange {
	pub(super) asked: Vec<i64>,
	pub(super) answers: Vec<support_messages::Model>
}

/// `None` unless a whisper turn is running on the ticket.
pub(super) async fn exchange(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> SupportResult<Option<Exchange>> {
	let now = Utc::now().fixed_offset();
	let Some(turn) = running(db, ticket.id)
		.await?
		.filter(|turn| turn.whisper && live(turn, now, agent))
	else {
		return Ok(None);
	};
	let asked = unanswered(db, ticket)
		.await?
		.into_iter()
		.filter(|whisper| whisper.created_at <= turn.started_at)
		.map(|whisper| whisper.id)
		.collect();
	let ids: Vec<i64> = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::AnswerId.is_not_null())
		.all(db)
		.await?
		.into_iter()
		.filter_map(|turn| turn.answer_id)
		.collect();
	let answers = SupportMessages::find()
		.filter(support_messages::Column::Id.is_in(ids))
		.filter(support_messages::Column::DeletedAt.is_null())
		.order_by_asc(support_messages::Column::Id)
		.all(db)
		.await?;
	Ok(Some(Exchange { asked, answers }))
}

/// Tickets with a whisper to answer that no turn is running on, oldest first.
pub(super) fn pending(agent: &SupportAgentSettings) -> Select<SupportTickets> {
	SupportTickets::find()
		.filter(support_tickets::Column::WhisperedAt.is_not_null())
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(Expr::cust(
			"support_tickets.assignment IS DISTINCT FROM 'agent'"
		))
		.filter(Expr::cust_with_values(NO_LIVE_TURN, [lock_cutoff(agent)]))
		.order_by_asc(support_tickets::Column::WhisperedAt)
}

/// What a flag may do on a ticket the agent reads. A whisper is no reason to
/// act against the player.
pub(super) async fn on_flag(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<OnFlag, DbErr> {
	let now = Utc::now().fixed_offset();
	let for_staff = match running(db, ticket.id)
		.await?
		.filter(|turn| live(turn, now, agent))
	{
		Some(turn) => turn.whisper,
		None => !may_act(ticket, now) && !filing::offered(ticket)
	};
	Ok(if for_staff {
		OnFlag::Withhold
	} else {
		OnFlag::Act
	})
}

/// Gives up on whispers that waited too long, whatever held them up.
async fn end_late(
	db: &DatabaseConnection,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings
) -> SupportResult<Vec<(support_tickets::Model, support_messages::Model)>> {
	let late = (Utc::now() - MAX_WAIT).fixed_offset();
	let found = pending(agent)
		.filter(support_tickets::Column::WhisperedAt.lt(late))
		.all(db)
		.await?;
	let mut told = Vec::new();
	for waiting in found {
		let id = waiting.id;
		match end_wait(db, cipher, agent, waiting).await {
			Ok(ended) => told.extend(ended),
			Err(error) => {
				tracing::warn!(%error, ticket_id = %id, "couldn't end the wait for a whisper answer");
			}
		}
	}
	Ok(told)
}

async fn end_wait(
	db: &DatabaseConnection,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	waiting: support_tickets::Model
) -> SupportResult<Option<(support_tickets::Model, support_messages::Model)>> {
	let txn = db.begin().await?;
	let ticket = lock_ticket(&txn, waiting.id).await?;
	let taken = running(&txn, ticket.id)
		.await?
		.is_some_and(|turn| live(&turn, Utc::now().fixed_offset(), agent));
	if taken || !offered(&ticket) || ticket.whispered_at != waiting.whispered_at {
		return Ok(None);
	}
	let mut told = None;
	if unanswered(&txn, &ticket).await?.is_empty() {
		wait_from(&txn, ticket, None).await?;
	} else if let Begun::Refused {
		note: Some(note), ..
	} = give_up(&txn, cipher, ticket.clone(), copy::whisper_unanswered).await?
	{
		told = Some((ticket, *note));
	}
	txn.commit().await?;
	Ok(told)
}

/// Offers the turn again for whispers whose turn failed or that the agent never
/// heard of.
pub(in crate::api) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let settings = state.settings.get();
	let cipher = state.support_runtime.cipher()?;
	for (ticket, note) in
		end_late(&state.database, cipher, &settings.support_agent).await?
	{
		state.support_runtime.staff_events().message(&ticket, &note);
	}
	if pacing::step() >= 3 || pacing::exhausted() {
		return Ok(());
	}
	let waited =
		Expr::cust_with_values(WAITED, [(Utc::now() - RETRY_AFTER).fixed_offset()]);
	let tickets = pending(&settings.support_agent)
		.filter(waited)
		.all(&state.database)
		.await?;
	for ticket in &tickets {
		state.support_runtime.agent_events().answer_whisper(ticket);
	}
	Ok(())
}

enum Begun {
	Started {
		turn_id: Uuid,
		key_ref: Option<String>,
		tokens: u64
	},
	Refused {
		error: SupportError,
		note: Option<Box<support_messages::Model>>
	}
}

impl Begun {
	fn refused(error: SupportError) -> Self { Self::Refused { error, note: None } }
}

/// Stops asking for an answer and tells staff why.
async fn give_up(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	reason: fn(&str) -> String
) -> SupportResult<Begun> {
	let text = reason(persona::name(&ticket));
	let note = messages::system_note(db, cipher, ticket.id, &text).await?;
	let ticket = wait_from(db, ticket, None).await?;
	Ok(Begun::Refused {
		error: not_actionable(&ticket, Utc::now().fixed_offset()),
		note: Some(Box::new(note))
	})
}

/// Whether only people may work on the ticket.
async fn kept_off(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model
) -> SupportResult<bool> {
	let now = Utc::now().fixed_offset();
	Ok(contact.agent_cutoff_until.is_some_and(|until| until > now)
		|| category_needs_person(db, cipher, agent, ticket).await?
		|| keeps_agent_off(db, cipher, agent, ticket).await?)
}

/// Takes the turn lock, or says why not. It never hands the ticket off,
/// resolves it or tells the player anything, unlike the start of an ordinary
/// turn.
async fn begin(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	settings: &Settings,
	ticket: support_tickets::Model,
	contact: &support_contacts::Model,
	run_id: Uuid,
	unscreened: bool
) -> SupportResult<Begun> {
	let agent = &settings.support_agent;
	let now = Utc::now();
	let at = now.fixed_offset();
	if let Some(open) = running(db, ticket.id).await? {
		if live(&open, at, agent) {
			return Ok(Begun::refused(SupportError::conflict(
				"turn_running",
				"Another turn holds this ticket"
			)));
		}
		let failed = open.filing && !open.whisper;
		let ended = expire(db, open, at).await?;
		if failed {
			filing::turn_ended(db, ticket.clone(), &ended).await?;
		}
	}
	let Some(since) = unanswered(db, &ticket)
		.await?
		.first()
		.map(|whisper| whisper.created_at)
	else {
		let ticket = wait_from(db, ticket, None).await?;
		return Ok(Begun::refused(not_actionable(&ticket, at)));
	};
	if kept_off(db, cipher, agent, &ticket, contact).await? {
		return give_up(db, cipher, ticket, copy::whisper_kept_off).await;
	}
	let tries = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket.id))
		.filter(support_agent_turns::Column::Whisper.eq(true))
		.filter(support_agent_turns::Column::StartedAt.gte(since))
		.all(db)
		.await?;
	// The retries share one turn's budget, so a whisper never costs more than one.
	let used = tries
		.iter()
		.map(|turn| u64::try_from(turn.tokens_in).unwrap_or(0))
		.sum();
	let tokens = agent
		.budget
		.turn_input_tokens
		.min(agent.budget.ticket_input_tokens)
		.saturating_sub(used);
	if tries.len() >= MAX_TURNS || tokens == 0 {
		return give_up(db, cipher, ticket, copy::whisper_unanswered).await;
	}
	if unscreened {
		return Ok(Begun::refused(SupportError::ScreeningUnavailable));
	}
	let pick = pacing::pick(db, agent, Some(&ticket), now).await?;
	if pacing::step() >= 3 || matches!(pick, Pick::Exhausted) {
		return Ok(Begun::refused(SupportError::AgentPaused));
	}
	let hourly = pacing::turns_last_hour(db, now).await?
		+ filing::turns_last_hour(db, now).await?;
	if hourly >= agent.caps.linked_first_turns() {
		return Ok(Begun::refused(hourly_refused()));
	}
	let turn_id = Uuid::now_v7();
	let key_ref = pick.key_ref();
	SupportAgentTurns::insert(support_agent_turns::ActiveModel {
		id: Set(turn_id),
		ticket_id: Set(ticket.id),
		run_id: Set(run_id),
		started_at: Set(at),
		key_ref: Set(key_ref.clone()),
		// Whatever leaves filing turns out of the player's turns leaves this out too.
		filing: Set(true),
		whisper: Set(true),
		..Default::default()
	})
	.exec_without_returning(db)
	.await?;
	Ok(Begun::Started {
		turn_id,
		key_ref,
		tokens
	})
}

pub(super) async fn start(
	state: &ApiState,
	run_id: Uuid,
	ticket_id: Uuid
) -> SupportResult<TurnStarted> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let usable = |ticket: &support_tickets::Model| {
		require_on(&settings, ticket)?;
		if !offered(ticket) {
			return Err(not_actionable(ticket, Utc::now().fixed_offset()));
		}
		Ok(())
	};
	let peek = tickets::by_id(&state.database, ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	usable(&peek)?;
	let contact = contacts::by_id(&state.database, peek.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	// The classifier never gets to see a ticket that only people may read.
	let unscreened = kept_off(&state.database, cipher, agent, &peek, &contact).await?
		|| screening::catch_up(state, ticket_id, OnFlag::Withhold)
			.await?
			.pending > 0;
	let txn = state.database.begin().await?;
	let ticket = lock_ticket(&txn, ticket_id).await?;
	usable(&ticket)?;
	let contact = contacts::by_id(&txn, ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let begun = begin(
		&txn,
		cipher,
		&settings,
		ticket.clone(),
		&contact,
		run_id,
		unscreened
	)
	.await?;
	txn.commit().await?;
	let staff = state.support_runtime.staff_events();
	match begun {
		Begun::Started {
			turn_id,
			key_ref,
			tokens
		} => {
			staff.ticket_updated(&ticket);
			let step = pacing::step();
			Ok(TurnStarted {
				turn_id,
				key_ref,
				models: pacing::models_for(step),
				pacing_step: step,
				budget: TurnBudget {
					tokens,
					log_bytes: agent.budget.turn_log_bytes
				},
				link_approval_timeout_secs: agent.link_approval_timeout_secs,
				prompt_version: agent.live_prompt_version.clone(),
				model: agent.live_model.clone(),
				canary: false
			})
		}
		Begun::Refused { error, note } => {
			if let Some(note) = note {
				staff.message(&ticket, &note);
			}
			Err(error)
		}
	}
}

#[cfg(test)]
mod tests {
	use sea_orm::PaginatorTrait;
	use serde_json::json;

	use super::*;
	use crate::api::support::{
		agent::turns::{
			hold_any,
			hold_filing,
			hold_turn,
			tests::{finish_turn, scratch_ticket, test_cipher}
		},
		ownership::{self, Owner},
		settings::AgentMode
	};

	async fn run(db: &DatabaseConnection, sql: &str) {
		db.execute_unprepared(sql).await.expect("test step");
	}

	async fn fresh(db: &DatabaseConnection, id: Uuid) -> support_tickets::Model {
		SupportTickets::find_by_id(id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step")
	}

	async fn claimed() -> Option<(DatabaseConnection, support_tickets::Model)> {
		let (db, ticket) = scratch_ticket().await?;
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET assignment = 'claimed' WHERE id = '{}'",
				ticket.id
			)
		)
		.await;
		let ticket = fresh(&db, ticket.id).await;
		Some((db, ticket))
	}

	async fn whisper(
		db: &DatabaseConnection,
		id: Uuid,
		bits: u64
	) -> support_tickets::Model {
		let name = Uuid::new_v4();
		run(
			db,
			&format!(
				"WITH author AS (INSERT INTO \"user\" (minecraft_uuid) VALUES \
				 ('{name}') RETURNING id), granted AS (INSERT INTO role (name, \
				 position, permissions) VALUES ('{name}', 1, {bits}) RETURNING id), \
				 said AS (INSERT INTO support_messages (ticket_id, author_kind, \
				 author_user_id, channel, content, internal, to_agent, created_at) \
				 SELECT '{id}', 'staff', id, 'panel', '', true, true, clock_timestamp() \
				 FROM author) INSERT INTO user_role (user_id, role_id) SELECT \
				 author.id, granted.id FROM author, granted"
			)
		)
		.await;
		let message = SupportMessages::find()
			.filter(support_messages::Column::TicketId.eq(id))
			.order_by_desc(support_messages::Column::Id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step");
		sent(db, fresh(db, id).await, &message)
			.await
			.expect("test step")
	}

	fn settings() -> Settings {
		let mut settings = Settings::default();
		settings.support_agent.mode = AgentMode::Send;
		settings.support_agent.caps.turns_per_hour = u32::MAX;
		settings
	}

	async fn start(db: &DatabaseConnection, id: Uuid) -> Begun {
		let ticket = fresh(db, id).await;
		let contact = contacts::by_id(db, ticket.contact_id)
			.await
			.expect("test step")
			.expect("test step");
		begin(
			db,
			&test_cipher(),
			&settings(),
			ticket,
			&contact,
			Uuid::new_v4(),
			false
		)
		.await
		.expect("test step")
	}

	async fn started(
		db: &DatabaseConnection,
		id: Uuid
	) -> (support_agent_turns::Model, u64) {
		let Begun::Started {
			turn_id, tokens, ..
		} = start(db, id).await
		else {
			panic!("no turn started");
		};
		let turn = SupportAgentTurns::find_by_id(turn_id)
			.one(db)
			.await
			.expect("test step")
			.expect("test step");
		(turn, tokens)
	}

	fn code<T>(result: SupportResult<T>) -> &'static str {
		match result {
			Ok(_) => "ok",
			Err(SupportError::Conflict { code, .. }) => code,
			Err(_) => "other"
		}
	}

	async fn is_pending(db: &DatabaseConnection, id: Uuid) -> bool {
		pending(&SupportAgentSettings::default())
			.all(db)
			.await
			.expect("test step")
			.iter()
			.any(|ticket| ticket.id == id)
	}

	#[tokio::test]
	async fn only_a_staff_whisper_on_someone_elses_open_ticket_asks_for_an_answer() {
		for (owner, status, bits, expected) in [
			("'claimed'", "open", perm::MANAGE_SUPPORT, true),
			("NULL", "resolved", perm::MANAGE_SUPPORT, true),
			("'claimed'", "open", perm::SUPPORT_DEV, false),
			(
				"'claimed'",
				"open",
				perm::SUPPORT_DEV | perm::VIEW_SUPPORT,
				false
			),
			("'agent'", "open", perm::MANAGE_SUPPORT, false),
			("'claimed'", "closed", perm::MANAGE_SUPPORT, false)
		] {
			let Some((db, ticket)) = scratch_ticket().await else {
				return;
			};
			let id = ticket.id;
			run(
				&db,
				&format!(
					"UPDATE support_tickets SET assignment = {owner}, status = \
					 '{status}' WHERE id = '{id}'"
				)
			)
			.await;
			let ticket = whisper(&db, id, bits).await;
			let name = format!("{owner} {status} {bits}");
			assert_eq!(offered(&ticket), expected, "{name}");
			assert_eq!(is_pending(&db, id).await, expected, "{name}");
			if expected {
				assert!(!may_act(&ticket, Utc::now().fixed_offset()), "{name}");
			}
		}
	}

	#[tokio::test]
	async fn a_whisper_turn_posts_one_answer_and_refuses_everything_else() {
		let Some((db, ticket)) = claimed().await else {
			return;
		};
		let id = ticket.id;
		whisper(&db, id, perm::MANAGE_SUPPORT).await;
		let (turn, _) = started(&db, id).await;
		let settings = settings();
		let codes = async || {
			(
				code(hold_any(&db, &settings, id, turn.id).await),
				code(hold_filing(&db, &settings, id, turn.id).await),
				code(hold_turn(&db, &settings, id, turn.id).await)
			)
		};
		assert_eq!(codes().await, ("ok", "whisper_only", "whisper_only"));
		assert!(!is_pending(&db, id).await);

		whisper(&db, id, perm::MANAGE_SUPPORT).await;
		let note = messages::system_note(&db, &test_cipher(), id, "Answer")
			.await
			.expect("test step");
		let shown = exchange(&db, &settings.support_agent, &fresh(&db, id).await)
			.await
			.expect("test step")
			.expect("test step");
		assert_eq!(shown.asked.len(), 1);
		let after = answered(&db, fresh(&db, id).await, turn.clone(), &note)
			.await
			.expect("test step");
		assert_eq!(codes().await, ("turn_stale", "turn_stale", "turn_stale"));
		assert_eq!(
			support_tickets::Model {
				whispered_at: None,
				..after.clone()
			},
			ticket
		);
		finish_turn(&db, &turn, true).await;
		assert!(is_pending(&db, id).await);

		let (turn, _) = started(&db, id).await;
		answered(&db, after, turn.clone(), &note)
			.await
			.expect("test step");
		finish_turn(&db, &turn, false).await;
		assert!(!is_pending(&db, id).await);
	}

	#[tokio::test]
	async fn retries_share_one_budget_and_end_in_a_note_to_staff() {
		let Some((db, ticket)) = claimed().await else {
			return;
		};
		let id = ticket.id;
		whisper(&db, id, perm::MANAGE_SUPPORT).await;
		let mut budgets = Vec::new();
		for _ in 0..MAX_TURNS {
			let (turn, tokens) = started(&db, id).await;
			budgets.push(tokens);
			run(
				&db,
				&format!(
					"UPDATE support_agent_turns SET tokens_in = 1000 WHERE id = '{}'",
					turn.id
				)
			)
			.await;
			finish_turn(&db, &turn, true).await;
			assert!(is_pending(&db, id).await);
		}
		assert_eq!(budgets[2] + 2_000, budgets[0]);
		let Begun::Refused {
			note: Some(note), ..
		} = start(&db, id).await
		else {
			panic!("a fourth turn started");
		};
		assert!(note.internal);
		assert!(!is_pending(&db, id).await);
	}

	#[tokio::test]
	async fn a_whisper_nobody_could_answer_ends_in_a_note_after_an_hour() {
		let Some((db, ticket)) = claimed().await else {
			return;
		};
		let id = ticket.id;
		let told = async || {
			end_late(&db, &test_cipher(), &SupportAgentSettings::default())
				.await
				.expect("test step")
				.into_iter()
				.find(|(ticket, _)| ticket.id == id)
		};
		whisper(&db, id, perm::MANAGE_SUPPORT).await;
		assert!(told().await.is_none());
		assert!(is_pending(&db, id).await);
		run(
			&db,
			&format!(
				"UPDATE support_tickets SET whispered_at = whispered_at - interval '2 \
				 hours' WHERE id = '{id}'"
			)
		)
		.await;
		let (_, note) = told().await.expect("a note to staff");
		assert!(note.internal);
		assert!(!is_pending(&db, id).await);
	}

	#[tokio::test]
	async fn a_cut_off_player_or_a_deleted_whisper_ends_the_wait() {
		for (sql, notes) in [
			(
				"UPDATE support_contacts SET agent_cutoff_until = now() + interval '1 \
				 hour' WHERE id = (SELECT contact_id FROM support_tickets WHERE id = \
				 '{id}')",
				1
			),
			(
				"UPDATE support_messages SET deleted_at = now() WHERE ticket_id = '{id}'",
				0
			)
		] {
			let Some((db, ticket)) = claimed().await else {
				return;
			};
			let id = ticket.id;
			whisper(&db, id, perm::MANAGE_SUPPORT).await;
			run(&db, &sql.replace("{id}", &id.to_string())).await;
			assert!(
				matches!(start(&db, id).await, Begun::Refused { .. }),
				"{sql}"
			);
			assert!(!is_pending(&db, id).await, "{sql}");
			let told = SupportMessages::find()
				.filter(support_messages::Column::TicketId.eq(id))
				.filter(support_messages::Column::ToAgent.eq(false))
				.count(&db)
				.await
				.expect("test step");
			assert_eq!(told, notes, "{sql}");
		}
	}

	#[tokio::test]
	async fn handing_the_ticket_to_the_agent_ends_the_whisper_turn() {
		let Some((db, ticket)) = claimed().await else {
			return;
		};
		let id = ticket.id;
		let ticket = whisper(&db, id, perm::MANAGE_SUPPORT).await;
		let (turn, _) = started(&db, id).await;
		let back =
			ownership::set_owner(&db, ticket, Owner::Agent, None, "handback", json!({}))
				.await
				.expect("test step");
		assert_eq!(back.whispered_at, None);
		assert_eq!(
			code(hold_any(&db, &settings(), id, turn.id).await),
			"turn_stale"
		);
	}
}
