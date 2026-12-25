use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
};
use chrono::{TimeDelta, Utc};
use entities::{
	cosmetic, linked_account, player_client_info, player_geo, player_last_seen,
	player_owned_cosmetic, prelude::*,
	sea_orm_active_enums::LinkProvider, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait, EntityTrait, FromQueryResult, IntoSimpleExpr, JoinType, Order, QueryFilter,
	QueryOrder, QuerySelect, QueryTrait, RelationTrait, Select,
	SelectGetableTuple, Selector,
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
	database::owned_cosmetic_key,
	utils::pagination::{NumberedPage, PageQuery, fetch_counted_page, fetch_page},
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
	/// Owns this cosmetic, or any variant of its group.
	cosmetic_id: Option<i32>,
	#[serde(default)]
	sort: Sort,
}

impl ListFilter {
	/// The cosmetic, when nothing else narrows the list.
	fn only_cosmetic(&self) -> Option<i32> {
		match self {
			Self {
				search,
				status: None,
				joined_within_days: None,
				discord_linked: None,
				cosmetic_id,
				sort: _,
			} if search.as_deref().is_none_or(|text| text.trim().is_empty()) => *cosmetic_id,
			_ => None,
		}
	}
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
	let query = query.into_model::<Row>();
	let rows = match filter.only_cosmetic() {
		Some(id) => {
			let total = owner_count(id).one(&state.database).await?.unwrap_or_default();
			let total = total.try_into().unwrap_or_default();
			fetch_counted_page(query, &state.database, page, total).await?
		}
		None => fetch_page(query, &state.database, page).await?,
	};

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

/// The owned rows of a cosmetic and every variant of its group.
fn owned_rows(cosmetic_id: i32) -> Select<PlayerOwnedCosmetic> {
	let item = Cosmetic::find()
		.select_only()
		.column_as(owned_cosmetic_key(), "key")
		.filter(cosmetic::Column::Id.eq(cosmetic_id))
		.into_query();
	PlayerOwnedCosmetic::find()
		.inner_join(Cosmetic)
		.select_only()
		.filter(Expr::expr(owned_cosmetic_key()).in_subquery(item))
}

/// Skips the user table, as erasing a player deletes what they own.
fn owner_count(cosmetic_id: i32) -> Selector<SelectGetableTuple<i64>> {
	owned_rows(cosmetic_id)
		.expr(Func::count_distinct(Expr::col((
			PlayerOwnedCosmetic,
			player_owned_cosmetic::Column::PlayerId,
		))))
		.into_tuple()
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
	if let Some(id) = filter.cosmetic_id {
		let owners = owned_rows(id)
			.column(player_owned_cosmetic::Column::PlayerId)
			.into_query();
		query = query.filter(user::Column::Id.in_subquery(owners));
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

	#[test]
	fn only_a_lone_cosmetic_filter_is_counted_from_owned_rows() {
		let only = |query: &str| {
			let uri: Uri = format!("/admin/players?{query}").parse().expect("the uri is valid");
			let Query(filter) = Query::<ListFilter>::try_from_uri(&uri).expect("the filter is valid");
			filter.only_cosmetic()
		};
		assert_eq!(only("cosmetic_id=12&sort=username&search=%20"), Some(12));
		assert_eq!(only("sort=username"), None);
		for narrowed in ["search=a", "status=online", "joined_within_days=7", "discord_linked=true"] {
			assert_eq!(only(&format!("cosmetic_id=12&{narrowed}")), None, "{narrowed}");
		}
	}

	#[test]
	fn owners_of_any_variant_match() {
		let sql = sql("cosmetic_id=12");
		assert!(
			sql.contains(r#""user"."id" IN (SELECT "player_owned_cosmetic"."player_id""#),
			"{sql}"
		);
		assert!(
			sql.contains(r#"COALESCE("cosmetic"."group_id", "cosmetic"."id" * -1) IN (SELECT"#),
			"{sql}"
		);
		assert!(sql.contains(r#"WHERE "cosmetic"."id" = 12"#), "{sql}");
	}
}
