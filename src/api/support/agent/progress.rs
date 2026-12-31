use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::Utc;
use schemars::JsonSchema;
use sea_orm::TransactionTrait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		agent::{AgentCaller, AgentTicketPath, turns::hold_filing},
		redaction
	}
};

const MAX_TEXT_CHARS: usize = 4_000;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProgressKind {
	Thinking,
	Text,
	Tool
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct Progress {
	turn_id: Uuid,
	kind: ProgressKind,
	text: String
}

pub(super) fn progress_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentProgress")
		.summary("Show staff what the running turn is doing")
		.description(
			"Sends one step of the turn to staff watching the ticket as an \
			 `agent_progress` event. It isn't stored and players never see it. `text` \
			 is redacted and cut to 4,000 characters. `409 turn_stale` when the turn no \
			 longer holds the ticket."
		)
		.tag("support-agent")
}

fn shown(text: &str) -> String {
	// Redacts first, since a secret cut in half wouldn't be recognised.
	redaction::redact(text.trim())
		.chars()
		.take(MAX_TEXT_CHARS)
		.collect()
}

pub(super) async fn progress(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<Progress>
) -> SupportResult<StatusCode> {
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let ticket = hold_filing(&txn, &settings, path.id, body.turn_id)
		.await?
		.ticket;
	txn.commit().await?;
	state.support_runtime.staff_events().agent_progress(
		&ticket,
		json!({
			"ticket_id": ticket.id,
			"turn_id": body.turn_id,
			"kind": body.kind,
			"text": shown(&body.text),
			"at": Utc::now()
		})
	);
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use super::{MAX_TEXT_CHARS, shown};

	#[test]
	fn a_secret_across_the_cut_is_redacted() {
		let text = format!("{} someone@example.com", "a".repeat(MAX_TEXT_CHARS - 8));
		let shown = shown(&text);
		assert!(!shown.contains("someone"), "{}", &shown[shown.len() - 20..]);
		assert!(shown.chars().count() <= MAX_TEXT_CHARS);
	}
}
