use chrono::Utc;
use sea_orm::DbErr;
use serde_json::Value;

use super::{
	guess::{Key, record_usage, switch_key},
	haiku::CallError
};
use crate::api::{
	ApiState,
	support::agent::pacing::{self, Pick}
};

/// A Haiku call on the agent's key pool, for work that must stop before the
/// agent does.
pub(in crate::api::support) struct Asker {
	key: Key,
	model: String
}

impl Asker {
	/// `None` once the day's budget starts limiting the agent, or without a
	/// usable key.
	pub(in crate::api::support) async fn ready(
		state: &ApiState
	) -> Result<Option<Self>, DbErr> {
		let model = state.support_runtime.tracker().haiku().default_model();
		if model.is_empty() || !has_room(pacing::step(), pacing::exhausted()) {
			return Ok(None);
		}
		let settings = state.settings.get();
		let Pick::Key {
			organization,
			key_ref
		} = pacing::pick(&state.database, &settings.support_agent, None, Utc::now()).await?
		else {
			return Ok(None);
		};
		let Some(secret) = state.support_runtime.screener().key(&key_ref) else {
			tracing::warn!(
				key_ref,
				"SUPPORT_ANTHROPIC_KEYS has no key for this key_ref"
			);
			return Ok(None);
		};
		Ok(Some(Self {
			key: Key {
				organization,
				secret: secret.to_owned(),
				key_ref
			},
			model: model.to_owned()
		}))
	}

	pub(in crate::api::support) async fn ask(
		&self,
		state: &ApiState,
		by: &str,
		params: impl FnOnce(&str) -> Value
	) -> Result<Option<String>, DbErr> {
		let haiku = state.support_runtime.tracker().haiku();
		match haiku.live(&self.key.secret, &params(&self.model)).await {
			Ok(reply) => {
				record_usage(
					state,
					Some(self.key.organization.clone()),
					&self.model,
					&reply.usage,
					false
				)
				.await;
				match reply.text() {
					Ok(text) => Ok(Some(text.to_owned())),
					Err(error) => {
						tracing::warn!(%error, by, "Haiku gave no usable answer");
						Ok(None)
					}
				}
			}
			Err(CallError::OutOfCredit) => {
				switch_key(state, &self.key.key_ref, by).await?;
				Ok(None)
			}
			Err(CallError::Failed(error)) => {
				tracing::warn!(error, by, "a Haiku call failed");
				Ok(None)
			}
		}
	}
}

fn has_room(step: u8, exhausted: bool) -> bool { step == 0 && !exhausted }

#[cfg(test)]
mod tests {
	use super::has_room;

	#[test]
	fn side_work_stops_at_the_first_budget_step() {
		assert!(has_room(0, false));
		assert!(!has_room(1, false));
		assert!(!has_room(0, true));
	}
}
