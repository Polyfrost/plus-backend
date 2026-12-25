use std::time::Duration as StdDuration;

use chrono::{Days, Duration, Utc};
use entities::{event, event_roll, prelude::*};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QuerySelect,
	Statement, prelude::DateTimeWithTimeZone,
};
use serde::{Deserialize, Serialize};
use serde_json::from_value;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{info, warn};

use super::{
	kinds::{EventConfig, EventKind, Slot},
	rewards::Reward,
};
use crate::api::{ApiState, v1::discounts::enabled_by_default};

const SLOT: &str = "Lucky drop";
const SWEEP_EVERY: StdDuration = StdDuration::from_secs(60);

const ROLL: &str = "INSERT INTO event_roll (event_id, user_id, day, chance, won) \
	SELECT $1, due.player_id, due.day, due.chance, random() < due.chance FROM ( \
		SELECT p.player_id, p.day, \
			LEAST(1.0, COALESCE(b.multiplier, 1.0) / $2::float8) AS chance \
		FROM daily_playtime p \
		JOIN \"user\" u ON u.id = p.player_id AND NOT u.blacklisted \
		LEFT JOIN player_bias b ON $3::bool AND b.user_id = p.player_id \
		WHERE p.day BETWEEN $4::date AND $5::date AND p.total_seconds >= $6::int8 \
			AND NOT EXISTS ( \
				SELECT 1 FROM event_roll r WHERE r.event_id = $1 \
					AND r.user_id = p.player_id AND (r.won OR r.day = p.day) \
			) \
	) due \
	ON CONFLICT DO NOTHING \
	RETURNING user_id, won";

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct LuckyDrop {
	reward: Reward,
	one_in: u32,
	#[serde(default)]
	min_playtime_seconds: u32,
	rolls_from: DateTimeWithTimeZone,
	rolls_until: DateTimeWithTimeZone,
	claim_window_hours: u16,
	#[serde(default = "enabled_by_default")]
	biased: bool,
}

impl LuckyDrop {
	pub(super) fn slots(&self) -> Vec<Slot<'_>> {
		vec![Slot {
			key: SLOT.to_owned(),
			opens_at: self.rolls_from,
			closes_at: self.rolls_until + Duration::hours(self.claim_window_hours.into()),
			reward: &self.reward,
			requirements: &[],
		}]
	}

	pub(super) fn validate(&self) -> Result<(), &'static str> {
		if self.one_in == 0 {
			return Err("The odds must be 1 in 1 or longer");
		}
		if self.rolls_until <= self.rolls_from {
			return Err("Rolling must end after it starts");
		}
		if self.claim_window_hours == 0 {
			return Err("Winners need at least an hour to claim after rolling ends");
		}
		Ok(())
	}

	async fn roll(
		&self,
		db: &impl ConnectionTrait,
		event_id: i32,
		now: DateTimeWithTimeZone,
	) -> Result<(usize, usize), DbErr> {
		let today = now.to_utc().date_naive();
		let first = (today - Days::new(1)).max(self.rolls_from.to_utc().date_naive());
		let rows = db
			.query_all(Statement::from_sql_and_values(
				DbBackend::Postgres,
				ROLL,
				[
					event_id.into(),
					f64::from(self.one_in).into(),
					self.biased.into(),
					first.into(),
					today.into(),
					i64::from(self.min_playtime_seconds).into(),
				],
			))
			.await?;
		let mut won = 0;
		for row in &rows {
			won += usize::from(row.try_get::<bool>("", "won")?);
		}
		Ok((rows.len(), won))
	}
}

pub(super) async fn won(
	db: &impl ConnectionTrait,
	player_id: i32,
	event_ids: impl IntoIterator<Item = i32>,
) -> Result<Vec<i32>, DbErr> {
	EventRoll::find()
		.select_only()
		.column(event_roll::Column::EventId)
		.distinct()
		.filter(event_roll::Column::UserId.eq(player_id))
		.filter(event_roll::Column::EventId.is_in(event_ids))
		.filter(event_roll::Column::Won.eq(true))
		.into_tuple()
		.all(db)
		.await
}

pub(in crate::api) fn spawn_lucky_drop_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(SWEEP_EVERY);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				warn!(%error, "could not roll lucky drops");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let now = Utc::now().fixed_offset();
	let running = Event::find()
		.filter(event::Column::StartsAt.lte(now))
		.filter(event::Column::EndsAt.gt(now))
		.all(&state.database)
		.await?;
	for event in running {
		let config: EventConfig = match from_value(event.config) {
			Ok(config) => config,
			Err(error) => {
				warn!(%error, event_id = event.id, "could not read an event");
				continue;
			}
		};
		let EventKind::LuckyDrop(drop) = config.kind else {
			continue;
		};
		if now < drop.rolls_from || now >= drop.rolls_until {
			continue;
		}
		let (rolls, won) = drop.roll(&state.database, event.id, now).await?;
		if won > 0 {
			info!(event_id = event.id, rolls, won, "lucky drop winners");
		}
	}
	Ok(())
}
