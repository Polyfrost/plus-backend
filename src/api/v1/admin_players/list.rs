use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
};
use chrono::{TimeDelta, Utc};
use entities::{
	linked_account, player_client_info, player_geo, player_last_seen, prelude::*,
	sea_orm_active_enums::LinkProvider, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, FromQueryResult, IntoSimpleExpr, JoinType, Order, QueryFilter,
	QueryOrder, QuerySelect, QueryTrait, RelationTrait, Select,
	prelude::DateTimeWithTimeZone,
	sea_query::{
		Expr, Func, NullOrdering, SimpleExpr,
		extension::postgres::{PgExpr as _, PgFunc},
	},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{AdminPlayerError, ViewPlayers};
use crate::{
	api::{ApiState, v1::discounts::escape_like},
	utils::pagination::{NumberedPage, PageQuery, fetch_page},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminListPlayers")
		.summary("List players")
		.description(
			"Every known player, paged by `nb` per 1-indexed `page` and narrowed by any \
			 of the query fields. Newest sign-ups come first by default. Includes \
			 players who never signed in, such as gift recipients and accounts seen in \
			 lobbies; those have no `first_login_at` and sort last by date. Requires \
			 `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("A query field is invalid")
		})
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(super) struct ListFilter {
	/// Part of the username, ignoring case, or a whole UUID.
	search: Option<String>,
	status: Option<Status>,
	/// Signed in for the first time within this many days.
	joined_within_days: Option<u16>,
	/// Whether they linked a Discord account.
	discord_linked: Option<bool>,
	#[serde(default)]
	sort: Sort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Status {
	/// Connected to the realtime socket right now.
	Online,
	SignedIn,
	NeverSignedIn,
	Blacklisted,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Sort {
	/// Latest first sign-in first.
	#[default]
	Newest,
	Oldest,
	LastSeen,
	Username,
}

#[derive(Debug, FromQueryResult)]
struct Row {
	minecraft_uuid: Uuid,
	username: Option<String>,
	first_login_at: Option<DateTimeWithTimeZone>,
	last_seen_at: Option<DateTimeWithTimeZone>,
	blacklisted: bool,
	country: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ListedPlayer {
	uuid: Uuid,
	username: Option<String>,
	first_login_at: Option<DateTimeWithTimeZone>,
	/// The later of their last client report and last disconnect.
	last_seen_at: Option<DateTimeWithTimeZone>,
	blacklisted: bool,
	country: Option<String>,
	online: bool,
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Query(filter): Query<ListFilter>,
	Query(page): Query<PageQuery>,
) -> Result<Json<NumberedPage<ListedPlayer>>, AdminPlayerError> {
	let mut query = filtered(&filter, Utc::now().fixed_offset());
	if filter.status == Some(Status::Online) {
		let online = state
			.realtime
			.player_runtime
			.read()
			.await
			.iter()
			.filter(|(_, runtime)| runtime.live)
			.map(|(uuid, _)| *uuid)
			.collect::<Vec<_>>();
		query = query.filter(user::Column::MinecraftUuid.into_expr().eq(PgFunc::any(online)));
	}
	let rows = fetch_page(query.into_model::<Row>(), &state.database, page).await?;

	let runtimes = state.realtime.player_runtime.read().await;
	Ok(Json(rows.map(|row| ListedPlayer {
		online: runtimes.get(&row.minecraft_uuid).is_some_and(|runtime| runtime.live),
		uuid: row.minecraft_uuid,
		username: row.username,
		first_login_at: row.first_login_at,
		last_seen_at: row.last_seen_at,
		blacklisted: row.blacklisted,
		country: row.country,
	})))
}

/// Everything but `Status::Online`, which only the realtime state knows.
fn filtered(filter: &ListFilter, now: DateTimeWithTimeZone) -> Select<User> {
	let last_seen = SimpleExpr::from(Func::greatest([
		Expr::col((PlayerClientInfo, player_client_info::Column::LastSeenAt)).into(),
		Expr::col((PlayerLastSeen, player_last_seen::Column::LastSeenAt)).into(),
	]));
	let mut query = User::find()
		.filter(user::Column::ErasedAt.is_null())
		.select_only()
		.columns([
			user::Column::MinecraftUuid,
			user::Column::Username,
			user::Column::FirstLoginAt,
			user::Column::Blacklisted,
		])
		.column(player_geo::Column::Country)
		.column_as(last_seen.clone(), "last_seen_at")
		.join_rev(JoinType::LeftJoin, player_geo::Relation::User.def())
		.join_rev(JoinType::LeftJoin, player_client_info::Relation::User.def())
		.join_rev(
			JoinType::LeftJoin,
			PlayerLastSeen::belongs_to(User)
				.from(player_last_seen::Column::UserId)
				.to(user::Column::Id)
				.into(),
		);

	if let Some(search) = filter.search.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
		query = match Uuid::parse_str(search) {
			Ok(uuid) => query.filter(user::Column::MinecraftUuid.eq(uuid)),
			Err(_) => query.filter(
				Expr::col((User, user::Column::Username))
					.ilike(format!("%{}%", escape_like(search))),
			),
		};
	}
	query = match filter.status {
		Some(Status::SignedIn) => query.filter(user::Column::FirstLoginAt.is_not_null()),
		Some(Status::NeverSignedIn) => query.filter(user::Column::FirstLoginAt.is_null()),
		Some(Status::Blacklisted) => query.filter(user::Column::Blacklisted.eq(true)),
		Some(Status::Online) | None => query,
	};
	if let Some(days) = filter.joined_within_days {
		query = query.filter(user::Column::FirstLoginAt.gte(now - TimeDelta::days(days.into())));
	}
	if let Some(linked) = filter.discord_linked {
		let discord = LinkedAccount::find()
			.select_only()
			.column(linked_account::Column::UserId)
			.filter(linked_account::Column::Provider.eq(LinkProvider::Discord))
			.into_query();
		query = query.filter(if linked {
			user::Column::Id.in_subquery(discord)
		} else {
			user::Column::Id.not_in_subquery(discord)
		});
	}

	let (by, order) = match filter.sort {
		Sort::Newest => (user::Column::FirstLoginAt.into_simple_expr(), Order::Desc),
		Sort::Oldest => (user::Column::FirstLoginAt.into_simple_expr(), Order::Asc),
		Sort::LastSeen => (last_seen, Order::Desc),
		Sort::Username => (
			Func::lower(Expr::col((User, user::Column::Username))).into(),
			Order::Asc,
		),
	};
	query
		.order_by_with_nulls(by, order, NullOrdering::Last)
		.order_by_desc(user::Column::Id)
}

#[cfg(test)]
mod tests {
	use axum::{extract::Query, http::Uri};
	use chrono::Utc;
	use sea_orm::{DbBackend, QueryTrait};

	use super::{ListFilter, PageQuery, filtered};

	fn sql(query: &str) -> String {
		let uri: Uri = format!("/admin/players?{query}").parse().expect("the uri is valid");
		let Query(filter) = Query::<ListFilter>::try_from_uri(&uri).expect("the filter is valid");
		Query::<PageQuery>::try_from_uri(&uri).expect("the page is valid");
		filtered(&filter, Utc::now().fixed_offset())
			.build(DbBackend::Postgres)
			.to_string()
	}

	#[test]
	fn new_players_come_first_by_default() {
		let sql = sql("page=2&nb=10");
		assert!(sql.contains(r#"WHERE "user"."erased_at" IS NULL ORDER"#), "{sql}");
		assert!(
			sql.ends_with(r#"ORDER BY "user"."first_login_at" DESC NULLS LAST, "user"."id" DESC"#),
			"{sql}"
		);
	}

	#[test]
	fn search_takes_part_of_a_name_or_a_whole_uuid() {
		assert!(sql("search=%20a_b%20").contains(r#""user"."username" ILIKE E'%a\\_b%'"#));
		let by_uuid = sql("search=f7c77d999f154a66a87dc4a51ef30d19");
		assert!(by_uuid.contains(r#""minecraft_uuid" = 'f7c77d99-9f15-4a66-a87d-c4a51ef30d19'"#));
		assert!(!by_uuid.contains("ILIKE"));
		assert!(!sql("search=%20").contains("ILIKE"));
	}

	#[test]
	fn filters_combine() {
		let sql = sql("status=never_signed_in&joined_within_days=7&discord_linked=false&sort=last_seen");
		assert!(sql.contains(r#""user"."first_login_at" IS NULL"#), "{sql}");
		assert!(sql.contains(r#""user"."first_login_at" >= "#), "{sql}");
		assert!(sql.contains(r#""user"."id" NOT IN (SELECT"#), "{sql}");
		assert!(sql.contains("ORDER BY GREATEST("), "{sql}");
	}
}
