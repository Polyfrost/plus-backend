use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportAssignment,
	support_events,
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
	Set
};
use serde_json::json;

use crate::api::support::{
	agent::pacing,
	contacts,
	events,
	guardrails,
	settings::{AgentMode, SupportAgentSettings}
};

pub(in crate::api) const PAUSE_EVENT: &str = "agent_pause";
pub(super) const INTAKE_VIA: &str = "intake";
pub(super) const CATEGORY_PICK_VIA: &str = "category_pick";
pub(super) const SWITCHED_ON_VIA: &str = "switched_on";

const NO_RETAKE: [&str; 4] = ["handoff", "release", "assign", PAUSE_EVENT];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intake {
	Take,
	Pause(&'static str),
	Leave
}

#[derive(Debug, Clone, Copy)]
pub(in crate::api) struct Plan {
	pub(in crate::api) welcome: AgentMode,
	intake: Intake
}

pub(in crate::api) async fn plan_new(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model,
	content: &str
) -> Result<Plan, DbErr> {
	let leave = |welcome| Plan {
		welcome,
		intake: Intake::Leave
	};
	let mode = agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids);
	match ticket.assignment {
		Some(SupportAssignment::Agent) => return Ok(leave(mode)),
		Some(_) => return Ok(leave(AgentMode::Off)),
		None => {}
	}
	if mode == AgentMode::Off {
		return Ok(leave(AgentMode::Off));
	}
	// `sweep_self_harm` hands it to a person with crisis help, even with no agent
	// running.
	let paused = if guardrails::has_phrase(content, &agent.self_harm_keywords) {
		None
	} else {
		pause_reason(db, agent, ticket).await?
	};
	Ok(match paused {
		Some(reason) => Plan {
			welcome: AgentMode::Off,
			intake: Intake::Pause(reason)
		},
		None => Plan {
			welcome: mode,
			intake: Intake::Take
		}
	})
}

pub(in crate::api) fn kept_owner_mode(
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> AgentMode {
	if ticket.assignment == Some(SupportAssignment::Agent) {
		agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
	} else {
		AgentMode::Off
	}
}

pub(in crate::api) async fn take_new(
	db: &impl ConnectionTrait,
	plan: Plan,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	match plan.intake {
		Intake::Take => assign_agent(db, ticket, INTAKE_VIA, None).await,
		Intake::Pause(reason) => {
			events::write(
				db,
				ticket.id,
				None,
				PAUSE_EVENT,
				json!({ "reason": reason })
			)
			.await?;
			pacing::count_paused(db, reason).await?;
			Ok(ticket)
		}
		Intake::Leave => Ok(ticket)
	}
}

pub(in crate::api) async fn on_category_pick(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model
) -> Result<support_tickets::Model, DbErr> {
	if ticket.assignment.is_some() {
		return Ok(ticket);
	}
	let earlier = SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket.id))
		.filter(support_events::Column::Kind.is_in(NO_RETAKE))
		.count(db)
		.await?;
	if earlier > 0 {
		return Ok(ticket);
	}
	take(db, agent, ticket, CATEGORY_PICK_VIA, None).await
}

async fn pause_reason(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<Option<&'static str>, DbErr> {
	let now = Utc::now().fixed_offset();
	let cut_off = contacts::by_id(db, ticket.contact_id)
		.await?
		.and_then(|contact| contact.agent_cutoff_until)
		.is_some_and(|until| until > now);
	if cut_off {
		return Ok(Some("screened"));
	}
	pacing::new_ticket_pause(db, agent, ticket.category.as_deref()).await
}

pub(super) async fn take(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: support_tickets::Model,
	via: &str,
	wake: Option<&str>
) -> Result<support_tickets::Model, DbErr> {
	if !agent.enabled
		|| ticket.assignment.is_some()
		|| agent.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
			== AgentMode::Off
	{
		return Ok(ticket);
	}
	if let Some(reason) = pause_reason(db, agent, &ticket).await? {
		events::write(
			db,
			ticket.id,
			None,
			PAUSE_EVENT,
			json!({ "reason": reason })
		)
		.await?;
		pacing::count_paused(db, reason).await?;
		return Ok(ticket);
	}
	assign_agent(db, ticket, via, wake).await
}

pub(super) async fn assign_agent(
	db: &impl ConnectionTrait,
	ticket: support_tickets::Model,
	via: &str,
	wake: Option<&str>
) -> Result<support_tickets::Model, DbErr> {
	let now = Utc::now().fixed_offset();
	let mut active: support_tickets::ActiveModel = ticket.into();
	active.assignment = Set(Some(SupportAssignment::Agent));
	active.owned_at = Set(Some(now));
	active.up_for_grabs_since = Set(None);
	active.updated_at = Set(now);
	let ticket = active.update(db).await?;
	let mut data = json!({ "to": "agent", "via": via });
	if let Some(wake) = wake {
		data["wake"] = wake.into();
	}
	events::write(db, ticket.id, None, "assign", data).await?;
	Ok(ticket)
}

#[cfg(test)]
mod tests {
	use entities::{prelude::*, support_tickets};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{ConnectionTrait, Database, EntityTrait};
	use uuid::Uuid;

	use super::plan_new;
	use crate::api::support::settings::{AgentMode, SupportAgentSettings};

	#[tokio::test]
	async fn a_new_ticket_without_a_category_says_the_agent_answers() {
		let Ok(url) = std::env::var("SUPPORT_TEST_DATABASE_URL") else {
			return;
		};
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let (contact, id) = (Uuid::new_v4(), Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO support_contacts (id, discord_user_id) VALUES ('{contact}', \
			 '{contact}'); INSERT INTO support_tickets (id, contact_id, source, status) \
			 VALUES ('{id}', '{contact}', 'discord', 'open')"
		))
		.await
		.expect("test step");
		let ticket: support_tickets::Model = SupportTickets::find_by_id(id)
			.one(&db)
			.await
			.expect("test step")
			.expect("test step");
		let mut agent = SupportAgentSettings {
			mode: AgentMode::Off,
			..Default::default()
		};
		let plan = plan_new(&db, &agent, &ticket, "it crashed")
			.await
			.expect("test step");
		assert_eq!(plan.welcome, AgentMode::Off);
		agent
			.category_modes
			.insert("crash".to_owned(), AgentMode::Send);
		let plan = plan_new(&db, &agent, &ticket, "it crashed")
			.await
			.expect("test step");
		assert_eq!(plan.welcome, AgentMode::Send);
	}
}
