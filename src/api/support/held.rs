use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAssignment,
		SupportAuthorKind,
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery
	},
	support_link_approvals,
	support_messages,
	support_tickets
};
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Statement,
	sea_query::Expr
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::support::events;

pub(super) const LINK_APPROVAL: &str = "link_approval";
pub(super) const AGENT_DRAFT: &str = "agent_draft";
pub(super) const WAKE_DISCARDED: &str = "discarded";
pub(super) const REWRITE: &str = "rewrite";
const REWRITING_SQL: &str =
	"SELECT EXISTS (SELECT 1 FROM support_messages m WHERE m.ticket_id = e.ticket_id \
	 AND m.id::text = e.data->>'message_id' AND m.delivery = 'held' AND m.deleted_at IS \
	 NULL) AS held FROM support_events e WHERE e.ticket_id = $1 AND e.kind = \
	 'link_approval' AND e.data->>'action' = 'rewrite' AND NOT EXISTS (SELECT 1 FROM \
	 support_messages c WHERE c.ticket_id = e.ticket_id AND c.author_kind = 'contact' \
	 AND NOT c.internal AND NOT c.awaiting_choice AND c.deleted_at IS NULL AND \
	 c.created_at > e.created_at) ORDER BY e.id DESC LIMIT 1";

/// `Some` once the agent was asked to answer again without a refused link and
/// the player hasn't written since, with whether the first reply is still held.
pub(super) async fn rewriting(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<bool>, DbErr> {
	db.query_one(Statement::from_sql_and_values(
		DbBackend::Postgres,
		REWRITING_SQL,
		[ticket_id.into()]
	))
	.await?
	.map(|row| row.try_get("", "held"))
	.transpose()
}

async fn cancel_approvals(db: &impl ConnectionTrait, ids: &[i64]) -> Result<Vec<Uuid>, DbErr> {
	let cancelled: Vec<Uuid> = SupportLinkApprovals::find()
		.select_only()
		.column(support_link_approvals::Column::Id)
		.filter(support_link_approvals::Column::MessageId.is_in(ids.to_vec()))
		.filter(
			support_link_approvals::Column::Status.eq(SupportLinkApprovalStatus::Open)
		)
		.into_tuple()
		.all(db)
		.await?;
	if !cancelled.is_empty() {
		SupportLinkApprovals::update_many()
			.col_expr(
				support_link_approvals::Column::Status,
				Expr::cust("'cancelled'::support_link_approval_status")
			)
			.col_expr(
				support_link_approvals::Column::DecidedAt,
				Expr::value(Some(Utc::now().fixed_offset()))
			)
			.filter(support_link_approvals::Column::Id.is_in(cancelled.clone()))
			.exec(db)
			.await?;
	}
	Ok(cancelled)
}

fn waiting(message: &support_messages::Model) -> bool {
	message.author_kind == SupportAuthorKind::Agent
		&& (message.delivery == SupportMessageDelivery::Held
			|| message.draft_state == Some(SupportDraftState::Pending))
}

pub(super) async fn discard(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	message: &support_messages::Model,
	actor: Option<i32>
) -> Result<bool, DbErr> {
	if !waiting(message) {
		return Ok(false);
	}
	let held = message.delivery == SupportMessageDelivery::Held;
	let draft = message.draft_state == Some(SupportDraftState::Pending);
	let wake = (ticket.assignment == Some(SupportAssignment::Agent))
		.then_some(WAKE_DISCARDED);
	let mut update = SupportMessages::update_many().col_expr(
		support_messages::Column::DraftActions,
		Expr::value(Option::<Value>::None)
	);
	if held {
		update = update.col_expr(
			support_messages::Column::Delivery,
			Expr::cust("'dropped'::support_message_delivery")
		);
	}
	update
		.filter(support_messages::Column::Id.eq(message.id))
		.exec(db)
		.await?;
	let cancelled = cancel_approvals(db, &[message.id]).await?;
	if held {
		let mut data = json!({
			"action": "dropped",
			"reason": "discarded",
			"message_ids": [message.id],
			"approval_ids": cancelled,
		});
		if !draft && let Some(wake) = wake {
			data["wake"] = wake.into();
		}
		events::write(db, message.ticket_id, actor, LINK_APPROVAL, data).await?;
	}
	if draft {
		let mut data = json!({ "action": "discarded", "message_id": message.id });
		if let Some(wake) = wake {
			data["wake"] = wake.into();
		}
		events::write(db, message.ticket_id, actor, AGENT_DRAFT, data).await?;
	}
	Ok(true)
}

pub(super) async fn drop_held(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	reason: &str
) -> Result<Vec<i64>, DbErr> {
	let ids: Vec<i64> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::Delivery.eq(SupportMessageDelivery::Held))
		.into_tuple()
		.all(db)
		.await?;
	if ids.is_empty() {
		return Ok(ids);
	}
	SupportMessages::update_many()
		.col_expr(
			support_messages::Column::Delivery,
			Expr::cust("'dropped'::support_message_delivery")
		)
		.filter(support_messages::Column::Id.is_in(ids.clone()))
		.exec(db)
		.await?;
	let cancelled = cancel_approvals(db, &ids).await?;
	events::write(
		db,
		ticket_id,
		None,
		LINK_APPROVAL,
		json!({
			"action": "dropped",
			"reason": reason,
			"message_ids": ids,
			"approval_ids": cancelled,
		})
	)
	.await?;
	Ok(ids)
}

pub(super) async fn supersede_drafts(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Vec<i64>, DbErr> {
	let ids: Vec<i64> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::DraftState.eq(SupportDraftState::Pending))
		.into_tuple()
		.all(db)
		.await?;
	if ids.is_empty() {
		return Ok(ids);
	}
	SupportMessages::update_many()
		.col_expr(
			support_messages::Column::DraftState,
			Expr::cust("'superseded'::support_draft_state")
		)
		.col_expr(
			support_messages::Column::DraftActions,
			Expr::value(Option::<Value>::None)
		)
		.filter(support_messages::Column::Id.is_in(ids.clone()))
		.exec(db)
		.await?;
	Ok(ids)
}
