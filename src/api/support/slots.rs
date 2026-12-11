use std::collections::BTreeMap;

use chrono::Utc;
use entities::{prelude::*, sea_orm_active_enums::SupportTicketStatus, support_tickets};
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	Set
};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::support::{contacts, discord, events},
	utils::encryption::MessageCipher
};

pub(super) const SLOTS: [i16; 3] = [1, 2, 3];

pub(super) struct SlotPick {
	pub(super) slot: Option<i16>,
	pub(super) displaced: Option<support_tickets::Model>
}

pub(super) async fn occupied(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<BTreeMap<i16, support_tickets::Model>, DbErr> {
	Ok(SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
		.filter(support_tickets::Column::Slot.is_not_null())
		.all(db)
		.await?
		.into_iter()
		.filter_map(|ticket| ticket.slot.map(|slot| (slot, ticket)))
		.collect())
}

pub(super) fn choose(
	occupied: &BTreeMap<i16, support_tickets::Model>,
	preferred: Option<i16>
) -> SlotPick {
	if let Some(slot) =
		preferred.filter(|slot| SLOTS.contains(slot) && !occupied.contains_key(slot))
	{
		return SlotPick {
			slot: Some(slot),
			displaced: None
		};
	}
	if let Some(&slot) = SLOTS.iter().find(|slot| !occupied.contains_key(slot)) {
		return SlotPick {
			slot: Some(slot),
			displaced: None
		};
	}
	let displaced = occupied
		.values()
		.filter(|ticket| ticket.status == SupportTicketStatus::Resolved)
		.min_by_key(|ticket| (ticket.resolved_at, ticket.created_at))
		.cloned();
	SlotPick {
		slot: displaced.as_ref().and_then(|ticket| ticket.slot),
		displaced
	}
}

pub(super) async fn pick(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	preferred: Option<i16>
) -> Result<SlotPick, DbErr> {
	Ok(choose(&occupied(db, contact_id).await?, preferred))
}

pub(super) async fn waiting_for_slot(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<Vec<support_tickets::Model>, DbErr> {
	SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.filter(support_tickets::Column::Status.is_in([
			SupportTicketStatus::Open,
			SupportTicketStatus::Pending,
			SupportTicketStatus::OnHold
		]))
		.filter(support_tickets::Column::Slot.is_null())
		.order_by_asc(support_tickets::Column::CreatedAt)
		.all(db)
		.await
}

pub(super) async fn fill_freed(
	db: &impl ConnectionTrait,
	cipher: Option<&MessageCipher>,
	contact_id: Uuid
) -> Result<Vec<support_tickets::Model>, DbErr> {
	let waiting = waiting_for_slot(db, contact_id).await?;
	if waiting.is_empty() {
		return Ok(Vec::new());
	}
	let mut occupied = occupied(db, contact_id).await?;
	let contact = match cipher {
		Some(_) => contacts::by_id(db, contact_id).await?,
		None => None
	};
	let mut filled = Vec::new();
	for ticket in waiting {
		let Some(slot) = SLOTS
			.iter()
			.copied()
			.find(|slot| !occupied.contains_key(slot))
		else {
			break;
		};
		let mut active: support_tickets::ActiveModel = ticket.into();
		active.slot = Set(Some(slot));
		active.updated_at = Set(Utc::now().fixed_offset());
		let updated = active.update(db).await?;
		events::write(
			db,
			updated.id,
			None,
			"link",
			json!({ "action": "slot", "from": Option::<i16>::None, "to": slot })
		)
		.await?;
		if let (Some(cipher), Some(contact)) = (cipher, &contact) {
			discord::slot_switch(db, cipher, contact, &updated).await?;
		}
		occupied.insert(slot, updated.clone());
		filled.push(updated);
	}
	Ok(filled)
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use chrono::{Duration, Utc};
	use entities::{
		sea_orm_active_enums::{SupportChannel, SupportTicketStatus},
		support_tickets
	};
	use uuid::Uuid;

	use super::choose;

	fn ticket(
		slot: i16,
		status: SupportTicketStatus,
		resolved_days_ago: i64
	) -> support_tickets::Model {
		let now = Utc::now().fixed_offset();
		support_tickets::Model {
			id: Uuid::now_v7(),
			number: i64::from(slot),
			contact_id: Uuid::nil(),
			slot: Some(slot),
			status,
			category: None,
			subject: String::new(),
			source: SupportChannel::Discord,
			assignee_id: None,
			assignment: None,
			agent_paused_until: None,
			agent_paused_by: None,
			rating: None,
			assigned_by_id: None,
			owned_at: None,
			owner_last_reply_at: None,
			up_for_grabs_since: None,
			priority: 0,
			language: None,
			tags: Vec::new(),
			previous_ticket_id: None,
			client_info: None,
			project_ids: Vec::new(),
			resolution: None,
			resolution_detail: None,
			incident_id: None,
			snoozed_until: None,
			snooze_release: None,
			escalated_at: None,
			suggested_resolution: None,
			ai_disclosed: false,
			log_summary: None,
			agent_notes: None,
			agent_notes_updated_at: None,
			persona: None,
			solve_check: None,
			info_gathering_since: None,
			idempotency_key: None,
			pending_since: None,
			reminded_at: None,
			last_reply_at: None,
			greeting_hold_at: None,
			unreachable_at: None,
			says_solved_at: None,
			created_at: now,
			updated_at: now,
			first_response_at: None,
			resolved_at: (status == SupportTicketStatus::Resolved)
				.then(|| now - Duration::days(resolved_days_ago)),
			closed_at: None
		}
	}

	#[test]
	fn takes_the_preferred_then_the_lowest_free_slot() {
		let mut occupied = BTreeMap::new();
		occupied.insert(1, ticket(1, SupportTicketStatus::Open, 0));
		assert_eq!(choose(&occupied, Some(3)).slot, Some(3));
		assert_eq!(choose(&occupied, Some(1)).slot, Some(2));
		assert_eq!(choose(&occupied, None).slot, Some(2));
	}

	#[test]
	fn a_full_contact_gives_up_the_oldest_solved_slot() {
		let mut occupied = BTreeMap::new();
		occupied.insert(1, ticket(1, SupportTicketStatus::Resolved, 1));
		occupied.insert(2, ticket(2, SupportTicketStatus::Resolved, 5));
		occupied.insert(3, ticket(3, SupportTicketStatus::Open, 0));
		let pick = choose(&occupied, None);
		assert_eq!(pick.slot, Some(2));
		assert!(pick.displaced.is_some());
	}

	#[test]
	fn three_unsolved_tickets_leave_no_slot() {
		let mut occupied = BTreeMap::new();
		for slot in 1..=3 {
			occupied.insert(slot, ticket(slot, SupportTicketStatus::Pending, 0));
		}
		let pick = choose(&occupied, None);
		assert!(pick.slot.is_none());
		assert!(pick.displaced.is_none());
	}
}
