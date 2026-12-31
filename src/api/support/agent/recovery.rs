use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportAssignment,
	support_settings_history,
	support_tickets
};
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
	Statement,
	TransactionTrait
};
use serde_json::{Map, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			agent::{
				assign::{self, PAUSE_EVENT, SWITCHED_ON_VIA},
				fanout::{self, BREAKER_REASON, ENABLED_KEY},
				pacing,
				triage,
				turns::{OWNERSHIP_EVENTS, lock_ticket}
			},
			alerts,
			history,
			settings::{AgentMode, SupportAgentSettings}
		}
	},
	utils::encryption::MessageCipher
};

/// How long each trip in a row keeps the agent off. After the last one it stays
/// off until a person turns it on.
const RETRY_MINUTES: [i64; 3] = [15, 60, 240];
const TRIP_WINDOW: TimeDelta = TimeDelta::hours(24);
const HISTORY_ROWS: u64 = 10;
const PER_SWEEP: usize = 100;
/// The watchdog hands a ticket to a person when the agent doesn't get to it in time.
const WAKES_PER_SWEEP: usize = 10;
const WAKE: &str = "hand_back";
const RETRY_REASON: &str = "circuit_breaker_retry";

/// Open tickets nobody has owned since the agent was released from them while it
/// was switched off, and ones that came in during that time. Other tickets count
/// once the player writes again and opens them.
const LOST_SQL: &str =
	"SELECT t.id, t.category, t.project_ids, l.kind IS NOT NULL AS released FROM \
	 support_tickets t LEFT JOIN LATERAL (SELECT e.kind, e.data->>'reason' AS reason, \
	 e.created_at FROM support_events e WHERE e.ticket_id = t.id AND e.kind = ANY($1) \
	 ORDER BY e.id DESC LIMIT 1) l ON true WHERE t.assignment IS NULL AND t.status = \
	 'open' AND (t.escalated_at IS NULL OR t.escalated_at < l.created_at) AND \
	 t.info_gathering_since IS NULL AND ($2::uuid IS NULL OR t.id = $2) AND (l.kind IS \
	 NULL OR (l.kind = 'release' AND l.reason IN ('circuit_breaker', 'mode_off'))) AND \
	 (SELECT h.after FROM support_settings_history h WHERE h.key = \
	 'support_agent.enabled' AND h.created_at <= COALESCE(l.created_at, t.created_at) \
	 ORDER BY h.id DESC LIMIT 1) = 'false'::jsonb ORDER BY t.updated_at DESC";

#[derive(Debug, FromQueryResult)]
struct Lost {
	id: Uuid,
	category: Option<String>,
	project_ids: Vec<Uuid>,
	released: bool
}

async fn lost(db: &impl ConnectionTrait, id: Option<Uuid>) -> Result<Vec<Lost>, DbErr> {
	let kinds: Vec<String> = OWNERSHIP_EVENTS
		.into_iter()
		.chain([PAUSE_EVENT])
		.map(str::to_owned)
		.collect();
	Lost::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		LOST_SQL,
		[kinds.into(), id.into()]
	))
	.all(db)
	.await
}

fn retry_after(rows: &[support_settings_history::Model]) -> Option<DateTime<FixedOffset>> {
	let because = |row: &support_settings_history::Model, reason: &str| {
		row.actor_user_id.is_none()
			&& row.data.as_ref().is_some_and(|data| data["reason"] == reason)
	};
	let last = rows.first()?;
	if !because(last, BREAKER_REASON) {
		return None;
	}
	let earlier = rows[1..]
		.iter()
		.take_while(|row| {
			row.created_at > last.created_at - TRIP_WINDOW
				&& (because(row, BREAKER_REASON) || because(row, RETRY_REASON))
		})
		.filter(|row| because(row, BREAKER_REASON))
		.count();
	let minutes = RETRY_MINUTES.get(earlier)?;
	Some(last.created_at + TimeDelta::minutes(*minutes))
}

pub(super) async fn next_retry(
	db: &impl ConnectionTrait
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	let rows = SupportSettingsHistory::find()
		.filter(support_settings_history::Column::Key.eq(ENABLED_KEY))
		.order_by_desc(support_settings_history::Column::Id)
		.limit(HISTORY_ROWS)
		.all(db)
		.await?;
	Ok(retry_after(&rows))
}

pub(in crate::api) async fn sweep(state: &ApiState) -> SupportResult<()> {
	let db = &state.database;
	if !state.settings.get().support_agent.enabled {
		if next_retry(db).await?.is_none_or(|at| at > Utc::now()) {
			return Ok(());
		}
		tracing::info!("Turning the support agent back on after the circuit breaker");
		history::system_change(
			state,
			json!({ "support_agent": { "enabled": true } }),
			RETRY_REASON,
			Map::new()
		)
		.await?;
	}
	pacing::settle(state, alerts::AGENT_CIRCUIT_BREAKER).await?;
	pacing::settle(state, alerts::AGENT_KILL_SWITCH).await?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	if pacing::new_ticket_pause(db, agent, None).await?.is_some()
		|| pacing::turns_last_hour(db, Utc::now()).await?
			>= agent.caps.linked_first_turns()
	{
		return Ok(());
	}
	let rows = lost(db, None).await?;
	let back = rows
		.into_iter()
		.filter(|row| {
			agent.effective_mode(row.category.as_deref(), &row.project_ids)
				!= AgentMode::Off && !pacing::paces(row.category.as_deref())
		})
		.take(PER_SWEEP);
	let mut woken = 0;
	for row in back {
		match give_back(state, row.id).await {
			Ok(wakes) => woken += usize::from(wakes),
			Err(error) => {
				tracing::warn!(id = %row.id, %error, "couldn't give a ticket back to the agent");
			}
		}
		if woken >= WAKES_PER_SWEEP {
			break;
		}
	}
	Ok(())
}

async fn give_back(state: &ApiState, id: Uuid) -> SupportResult<bool> {
	let cipher = state.support_runtime.cipher()?;
	let txn = state.database.begin().await?;
	let settings = state.settings.get();
	let Some((ticket, wakes)) =
		take_back(&txn, cipher, &settings.support_agent, id).await?
	else {
		return Ok(false);
	};
	txn.commit().await?;
	// A switch-off during the transaction can miss this ticket when it releases the
	// agent's tickets.
	let settings = state.settings.get();
	if settings
		.support_agent
		.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
		== AgentMode::Off
	{
		fanout::release_if_off(state, id).await;
		return Ok(false);
	}
	let runtime = &state.support_runtime;
	runtime.staff_events().ticket_updated(&ticket);
	if wakes {
		runtime.agent_events().wake(&ticket, WAKE);
	}
	Ok(wakes)
}

async fn take_back(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	agent: &SupportAgentSettings,
	id: Uuid
) -> SupportResult<Option<(support_tickets::Model, bool)>> {
	let ticket = lock_ticket(db, id).await?;
	let Some(row) = lost(db, Some(id)).await?.pop() else {
		return Ok(None);
	};
	if agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
		== AgentMode::Off
	{
		return Ok(None);
	}
	let wakes = triage::waiting(db, cipher, id, true).await?.needs_turn;
	// Without the wake, the watchdog counts the time the agent was off as its own
	// and hands the ticket to a person.
	let wake = wakes.then_some(WAKE);
	let ticket = if row.released {
		assign::assign_agent(db, ticket, SWITCHED_ON_VIA, wake).await?
	} else {
		assign::take(db, agent, ticket, SWITCHED_ON_VIA, wake).await?
	};
	let wakes = wakes && ticket.assignment == Some(SupportAssignment::Agent);
	Ok(Some((ticket, wakes)))
}

#[cfg(test)]
mod tests {
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::Database;

	use super::*;
	use crate::api::support::agent::turns::asks_for_person;

	fn row(
		minutes_ago: i64,
		after: bool,
		actor_user_id: Option<i32>,
		reason: &str
	) -> support_settings_history::Model {
		support_settings_history::Model {
			id: 0,
			key: ENABLED_KEY.to_owned(),
			before: Some(json!(!after)),
			after: Some(json!(after)),
			actor_user_id,
			data: Some(json!({ "reason": reason })),
			created_at: DateTime::UNIX_EPOCH.fixed_offset()
				- TimeDelta::minutes(minutes_ago)
		}
	}

	#[test]
	fn only_the_breaker_turns_itself_back_on_and_it_waits_longer_each_time() {
		let wait = |rows: &[support_settings_history::Model]| {
			retry_after(rows).map(|at| (at - rows[0].created_at).num_minutes())
		};
		let trip = |ago| row(ago, false, None, BREAKER_REASON);
		let retried = |ago| row(ago, true, None, RETRY_REASON);
		let person = |ago, on| row(ago, on, Some(1), "why");
		assert_eq!(wait(&[]), None);
		assert_eq!(wait(&[person(0, false)]), None);
		assert_eq!(wait(&[person(0, false), trip(5)]), None);
		assert_eq!(wait(&[trip(0)]), Some(15));
		assert_eq!(wait(&[trip(0), retried(5), trip(20)]), Some(60));
		assert_eq!(
			wait(&[trip(0), retried(5), trip(65), retried(70), trip(85)]),
			Some(240)
		);
		assert_eq!(
			wait(&[
				trip(0),
				retried(5),
				trip(245),
				retried(250),
				trip(310),
				retried(315),
				trip(330)
			]),
			None
		);
		assert_eq!(wait(&[trip(0), person(5, true), trip(20)]), Some(15));
		let api_key = |ago, on| row(ago, on, None, "why");
		assert_eq!(wait(&[api_key(0, false), trip(5)]), None);
		assert_eq!(
			wait(&[trip(0), api_key(5, true), api_key(10, false)]),
			Some(15)
		);
		assert_eq!(wait(&[trip(0), retried(1500), trip(1515)]), Some(15));
	}

	#[tokio::test]
	async fn the_agent_takes_back_only_what_it_lost_by_being_off() {
		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		// Rolled back at the end: the settings history is shared with other tests.
		let txn = db.begin().await.expect("test step");
		txn.execute_unprepared(
			"INSERT INTO support_settings_history (key, before, after, created_at) VALUES \
			 ('support_agent.enabled', 'true', 'false', now() - interval '3 hours'), \
			 ('support_agent.enabled', 'false', 'true', now() - interval '1 hour')"
		)
		.await
		.expect("test step");
		let cipher = MessageCipher::from_config(
			"a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"a"
		)
		.expect("test step")
		.expect("test step");
		let agent = SupportAgentSettings {
			mode: AgentMode::Send,
			..Default::default()
		};
		let breaker = ("release", "circuit_breaker", 2);
		let switched_off = ("release", "mode_off", 2);
		let category_off = ("release", "mode_off", 4);
		let by_staff = ("release", "", 2);
		let claim = ("claim", "", 2);
		let note = ("tag", "", 2);
		for (name, hours_ago, status, events, asks, expected) in [
			("breaker", 5, "open", vec![breaker], true, Some(true)),
			("switch", 5, "open", vec![switched_off], true, Some(true)),
			("asks for a person", 5, "open", vec![breaker], true, Some(true)),
			("category switch", 5, "open", vec![category_off], true, None),
			("quiet", 5, "open", vec![breaker, note], false, Some(false)),
			("pending", 5, "pending", vec![breaker], true, None),
			("on hold", 5, "on_hold", vec![breaker], true, None),
			("resolved", 5, "resolved", vec![breaker], true, None),
			("escalated before", 5, "open", vec![breaker], true, Some(true)),
			("escalated since", 5, "open", vec![breaker], true, None),
			("closed", 5, "closed", vec![breaker], true, None),
			("claimed since", 5, "open", vec![breaker, claim, by_staff], true, None),
			("staff let go", 5, "open", vec![by_staff], true, None),
			("came in while off", 2, "open", vec![], true, Some(true)),
			("came in before", 5, "open", vec![], true, None),
			("came in after", 0, "open", vec![], true, None)
		] {
			let id = Uuid::new_v4();
			let mut sql = format!(
				"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{id}', \
				 '{id}'); INSERT INTO support_tickets (id, contact_id, source, status, \
				 created_at) VALUES ('{id}', '{id}', 'discord', '{status}', now() - \
				 interval '{hours_ago} hours');"
			);
			let escalated = match name {
				"escalated before" => Some(3),
				"escalated since" => Some(1),
				_ => None
			};
			if let Some(hours_ago) = escalated {
				sql.push_str(&format!(
					"UPDATE support_tickets SET escalated_at = now() - interval \
					 '{hours_ago} hours' WHERE id = '{id}';"
				));
			}
			for (kind, reason, hours_ago) in events {
				sql.push_str(&format!(
					"INSERT INTO support_events (ticket_id, kind, data, created_at) \
					 VALUES ('{id}', '{kind}', '{{\"reason\": \"{reason}\"}}', now() - \
					 interval '{hours_ago} hours');"
				));
			}
			if asks {
				let text = cipher.encrypt(if name == "asks for a person" {
					&agent.human_keywords[0]
				} else {
					"it crashes when I join"
				});
				sql.push_str(&format!(
					"INSERT INTO support_messages (ticket_id, channel, author_kind, \
					 content) VALUES ('{id}', 'discord', 'contact', '{text}');"
				));
			}
			txn.execute_unprepared(&sql).await.expect("test step");
			let taken = take_back(&txn, &cipher, &agent, id)
				.await
				.expect("test step");
			assert_eq!(taken.as_ref().map(|(_, wakes)| *wakes), expected, "{name}");
			if let Some((ticket, _)) = taken {
				assert_eq!(ticket.assignment, Some(SupportAssignment::Agent), "{name}");
				let person = asks_for_person(&txn, &cipher, &agent, &ticket)
					.await
					.expect("test step");
				assert_eq!(person.is_some(), name == "asks for a person", "{name}");
				let again = take_back(&txn, &cipher, &agent, id)
					.await
					.expect("test step");
				assert!(again.is_none(), "{name}");
			}
		}
		txn.rollback().await.expect("test step");
	}
}
