use std::{sync::LazyLock, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{analytics_mod_daily, prelude::*};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait, FromQueryResult,
	QueryFilter as _, QueryOrder as _, QuerySelect as _,
	sea_query::{Alias, Expr},
};
use serde::Serialize;

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, resolve_series_bounds,
};
use crate::api::ApiState;

static MODS: LazyLock<Cache<(NaiveDate, NaiveDate), ModsResponse>> =
	LazyLock::new(|| {
		Cache::builder()
			.max_capacity(64)
			.time_to_live(Duration::from_secs(60 * 60))
			.build()
	});

const TOP_MODS: usize = 500;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct ModsResponse {
	start: NaiveDate,
	end: NaiveDate,
	/// Players whose latest mod report falls in the period.
	reporting_players: i64,
	/// Distinct mods reported in the period, including those past `mods`.
	total_mods: usize,
	/// The 500 most used mods.
	mods: Vec<ModUsage>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ModUsage {
	mod_id: String,
	players: i64,
}

pub(super) fn mods_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsMods")
		.summary("Get installed mod usage")
		.description(
			"How many players have each of the 500 most used mods installed, most used \
			 first.\n\nClients report their top-level mods once per launch and each \
			 report replaces the last, so a player counts in the period holding their \
			 latest report. \
			 Counts are refreshed once a day.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn mods_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<ModsResponse>, AnalyticsError> {
	let (start, end) =
		resolve_series_bounds(period.validate()?, Utc::now().date_naive())?;

	Ok(Json(
		MODS.try_get_with((start, end), load(&state.database, start, end))
			.await?,
	))
}

async fn load(
	database: &DatabaseConnection,
	start: NaiveDate,
	end: NaiveDate,
) -> Result<ModsResponse, DbErr> {
	let players = || {
		Expr::col(analytics_mod_daily::Column::Players)
			.sum()
			.cast_as(Alias::new("bigint"))
	};

	let mut mods = AnalyticsModDaily::find()
		.filter(analytics_mod_daily::Column::Day.between(start, end))
		.select_only()
		.column(analytics_mod_daily::Column::ModId)
		.column_as(players(), "players")
		.group_by(analytics_mod_daily::Column::ModId)
		.order_by_desc(players())
		.order_by_asc(analytics_mod_daily::Column::ModId)
		.into_model::<ModUsage>()
		.all(database)
		.await?;

	let reporting_players = mods
		.iter()
		.position(|usage| usage.mod_id.is_empty())
		.map_or(0, |index| mods.remove(index).players);
	let total_mods = mods.len();
	mods.truncate(TOP_MODS);

	Ok(ModsResponse {
		start,
		end,
		reporting_players,
		total_mods,
		mods,
	})
}
