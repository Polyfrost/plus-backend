use std::collections::{HashMap, HashSet};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	asset,
	cosmetic,
	cosmetic_group,
	ownership_grant,
	player_owned_cosmetic,
	prelude::*,
	sea_orm_active_enums::{
		CosmeticType,
		OwnershipEventKind,
		SupportTicketStatus,
		TransactionProvider
	},
	support_gifts,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DatabaseTransaction,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::{Caller, OUTRANKED, Require, RequirePlayer, outranks_all, perm},
		support::{
			SupportError,
			SupportResult,
			contacts,
			events,
			staff::{
				TicketPath,
				access::{ManageGate, Need, StaffGate, SupportStaff},
				escalation,
				views::{StaffRef, user_names}
			},
			tickets
		},
		v0::{
			cosmetics::{
				CachedAssetInfo,
				grant::{GrantError, expand_groups, notify, record_grant, split_emotes},
				is_giftable,
				is_link_unlock
			},
			websocket::unequip_revoked
		}
	},
	database::record_ownership_events,
	store::{
		ownership::{self, Settled},
		product_settings::{self, Key, Settings}
	},
	utils::pagination::{NumberedPage, PageQuery, fetch_page}
};

/// How many gifts one player can hold at once, across all their tickets.
const MAX_GIFTS: usize = 3;
const MAX_REASON_CHARS: usize = 500;
const GIFT_EVENT: &str = "gift";

/// One thing to give: a cosmetic, or a whole group of variants.
struct Giftable {
	key: Key,
	variants: Vec<cosmetic::Model>,
	name: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftableView {
	/// Any variant stands for its whole group.
	id: i32,
	name: String,
	r#type: CosmeticType,
	variants: usize,
	cover_url: Option<String>,
	preview_url: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftOptions {
	/// How many gifts one player can hold at once.
	limit: usize,
	/// How many more this player can get.
	left: usize,
	cosmetics: Vec<GiftableView>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GiveGifts {
	cosmetic_ids: Vec<i32>,
	reason: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftsGiven {
	gifts: Vec<GivenGift>,
	left: usize
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GivenGift {
	id: Uuid,
	cosmetic_id: Option<i32>,
	name: String
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftPlayer {
	uuid: Uuid,
	username: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftView {
	id: Uuid,
	player: GiftPlayer,
	/// Null once the cosmetic is deleted.
	cosmetic_id: Option<i32>,
	cosmetic_name: String,
	/// Null once the ticket is deleted.
	ticket_id: Option<Uuid>,
	ticket_number: Option<i64>,
	given_by: Option<StaffRef>,
	reason: String,
	created_at: DateTime<FixedOffset>,
	revoked_at: Option<DateTime<FixedOffset>>,
	revoked_by: Option<StaffRef>
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GiftPath {
	id: Uuid
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GiftRevoked {
	/// Every cosmetic id the player no longer owns. Empty when they also got it
	/// another way, such as by buying it.
	removed: Vec<i32>
}

struct Given {
	ticket: support_tickets::Model,
	player: Uuid,
	cosmetics: Vec<cosmetic::Model>,
	gifts: Vec<support_gifts::Model>,
	left: usize
}

struct Revoked {
	ticket: Option<support_tickets::Model>,
	player: Uuid,
	removed: Vec<i32>
}

fn no_player() -> SupportError {
	SupportError::conflict(
		"no_player",
		"This ticket has no linked Minecraft account to give a cosmetic to"
	)
}

/// A gift skips the store, so products the store itself restricts stay out.
fn unrestricted(settings: Option<&Settings>, now: DateTime<FixedOffset>) -> bool {
	settings.is_none_or(|settings| {
		settings.is_available(now)
			&& !settings.model.gifting_disabled
			&& settings.model.stock_limit.is_none()
			&& settings.requirements.is_empty()
	})
}

async fn giftable(db: &impl ConnectionTrait) -> Result<Vec<Giftable>, DbErr> {
	// Giving a group gives every variant, so one link reward rules the group out.
	let link_groups: HashSet<i32> = Cosmetic::find()
		.select_only()
		.column(cosmetic::Column::GroupId)
		.filter(cosmetic::Column::GroupId.is_not_null())
		.filter(is_link_unlock())
		.into_tuple()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let mut units: HashMap<Key, Vec<cosmetic::Model>> = HashMap::new();
	for found in Cosmetic::find()
		.filter(is_giftable())
		.order_by_asc(cosmetic::Column::VariantOrder)
		.order_by_asc(cosmetic::Column::Id)
		.all(db)
		.await?
	{
		if found
			.group_id
			.is_none_or(|group| !link_groups.contains(&group))
		{
			units
				.entry(Key::of_cosmetic(&found))
				.or_default()
				.push(found);
		}
	}
	let keys: Vec<Key> = units.keys().copied().collect();
	let settings = product_settings::load(db, &keys).await?;
	let now = Utc::now().fixed_offset();
	units.retain(|key, _| unrestricted(settings.get(key), now));

	let groups = units.values().filter_map(|variants| variants[0].group_id);
	let names: HashMap<i32, String> = CosmeticGroup::find()
		.filter(cosmetic_group::Column::Id.is_in(groups))
		.all(db)
		.await?
		.into_iter()
		.map(|group| (group.id, group.name))
		.collect();
	let mut found: Vec<Giftable> = units
		.into_iter()
		.map(|(key, variants)| {
			let first = &variants[0];
			let name = first
				.group_id
				.and_then(|group| names.get(&group).cloned())
				.or_else(|| first.name.clone())
				.unwrap_or_else(|| format!("Cosmetic {}", first.id));
			Giftable {
				key,
				variants,
				name
			}
		})
		.collect();
	found.sort_by(|a, b| (&a.name, a.variants[0].id).cmp(&(&b.name, b.variants[0].id)));
	Ok(found)
}

async fn gifts_left(db: &impl ConnectionTrait, player_id: i32) -> Result<usize, DbErr> {
	let held = SupportGifts::find()
		.filter(support_gifts::Column::PlayerId.eq(player_id))
		.filter(support_gifts::Column::RevokedAt.is_null())
		.count(db)
		.await?;
	Ok(MAX_GIFTS.saturating_sub(usize::try_from(held).unwrap_or(usize::MAX)))
}

async fn ticket_player(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> SupportResult<user::Model> {
	let user_id = contacts::by_id(db, ticket.contact_id)
		.await?
		.and_then(|contact| contact.user_id)
		.ok_or_else(no_player)?;
	User::find_by_id(user_id)
		.one(db)
		.await?
		.ok_or_else(no_player)
}

fn checked_reason(reason: &str) -> SupportResult<&str> {
	let reason = reason.trim();
	if reason.is_empty() {
		return Err(SupportError::invalid("Say why you're giving this"));
	}
	if reason.chars().count() > MAX_REASON_CHARS {
		return Err(SupportError::invalid(format!(
			"The reason can be at most {MAX_REASON_CHARS} characters"
		)));
	}
	Ok(reason)
}

async fn give(
	txn: &DatabaseTransaction,
	staff: &SupportStaff,
	ticket_id: Uuid,
	cosmetic_ids: &[i32],
	reason: &str
) -> SupportResult<Given> {
	let reason = checked_reason(reason)?;
	let ticket = escalation::locked(txn, ticket_id).await?;
	staff.require(txn, &ticket, Need::Manage).await?;
	if ticket.status == SupportTicketStatus::Closed {
		return Err(SupportError::conflict("closed", "This ticket is closed"));
	}
	let player = ticket_player(txn, &ticket).await?;
	if player.id == staff.user.id {
		return Err(SupportError::Forbidden(
			"You can't give yourself a cosmetic"
		));
	}
	let caller = Caller::Player(staff.user.clone());
	if !outranks_all(txn, &caller, &[player.id]).await? {
		return Err(SupportError::Forbidden(OUTRANKED));
	}

	let mut units: HashMap<Key, Giftable> = giftable(txn)
		.await?
		.into_iter()
		.map(|unit| (unit.key, unit))
		.collect();
	let by_id: HashMap<i32, Key> = units
		.values()
		.flat_map(|unit| unit.variants.iter().map(|variant| (variant.id, unit.key)))
		.collect();
	let mut chosen = Vec::new();
	for id in cosmetic_ids {
		let key = by_id.get(id).ok_or_else(|| {
			SupportError::unprocessable(
				"not_giftable",
				format!("Cosmetic {id} can't be given. Only cosmetics on sale can.")
			)
		})?;
		chosen.extend(units.remove(key));
	}
	if chosen.is_empty() {
		return Err(SupportError::invalid("Pick at least one cosmetic"));
	}

	// Gifts on the player's other tickets wait here, so the count below holds.
	ownership::lock_players(txn, [player.id]).await?;
	let left = gifts_left(txn, player.id).await?;
	if chosen.len() > left {
		return Err(SupportError::conflict(
			"gift_limit",
			format!(
				"A player can have {MAX_GIFTS} gifts in total, and this one can get \
				 {left} more"
			)
		));
	}
	let owned = owned_of(txn, player.id, &chosen).await?;
	if let Some(unit) = chosen.iter().find(|unit| {
		unit.variants
			.iter()
			.all(|variant| owned.contains(&variant.id))
	}) {
		return Err(SupportError::conflict(
			"already_owned",
			format!("The player already has {}", unit.name)
		));
	}

	let mut gifts = Vec::with_capacity(chosen.len());
	let mut cosmetics = Vec::new();
	for unit in chosen {
		let cosmetic_id = unit.variants[0].id;
		let all =
			expand_groups(txn, &[cosmetic_id])
				.await
				.map_err(|error| match error {
					GrantError::Database(error) => error.into(),
					other => SupportError::internal(other.to_string())
				})?;
		let ids: Vec<i32> = all.iter().map(|cosmetic| cosmetic.id).collect();
		let id = Uuid::now_v7();
		// One transaction each, so taking a gift back ends only its own grants.
		let transaction_id = record_grant(
			txn,
			player.id,
			&ids,
			TransactionProvider::AdminGrant,
			json!({ "reason": "support_gift", "gift_id": id, "ticket_id": ticket.id })
		)
		.await?;
		gifts.push(
			support_gifts::ActiveModel {
				id: Set(id),
				player_id: Set(player.id),
				cosmetic_id: Set(Some(cosmetic_id)),
				cosmetic_name: Set(unit.name),
				ticket_id: Set(Some(ticket.id)),
				transaction_id: Set(Some(transaction_id)),
				given_by: Set(Some(staff.user.id)),
				reason: Set(reason.to_owned()),
				created_at: Set(Utc::now().fixed_offset()),
				revoked_at: Set(None),
				revoked_by: Set(None)
			}
			.insert(txn)
			.await?
		);
		cosmetics.extend(all);
	}
	let names: Vec<&str> = gifts
		.iter()
		.map(|gift| gift.cosmetic_name.as_str())
		.collect();
	events::write(
		txn,
		ticket.id,
		Some(staff.user.id),
		GIFT_EVENT,
		json!({ "action": "given", "cosmetics": names, "reason": reason })
	)
	.await?;
	Ok(Given {
		ticket,
		player: player.minecraft_uuid,
		cosmetics,
		left: left - gifts.len(),
		gifts
	})
}

async fn owned_of(
	db: &impl ConnectionTrait,
	player_id: i32,
	units: &[Giftable]
) -> Result<HashSet<i32>, DbErr> {
	let ids = units
		.iter()
		.flat_map(|unit| unit.variants.iter().map(|variant| variant.id));
	Ok(PlayerOwnedCosmetic::find()
		.select_only()
		.column(player_owned_cosmetic::Column::CosmeticId)
		.filter(player_owned_cosmetic::Column::PlayerId.eq(player_id))
		.filter(player_owned_cosmetic::Column::CosmeticId.is_in(ids))
		.filter(
			Condition::any()
				.add(player_owned_cosmetic::Column::ExpiresAt.is_null())
				.add(
					player_owned_cosmetic::Column::ExpiresAt
						.gt(Utc::now().fixed_offset())
				)
		)
		.into_tuple::<i32>()
		.all(db)
		.await?
		.into_iter()
		.collect())
}

async fn take_back(
	txn: &DatabaseTransaction,
	staff: &user::Model,
	gift_id: Uuid
) -> SupportResult<Revoked> {
	let player_id = SupportGifts::find_by_id(gift_id)
		.one(txn)
		.await?
		.ok_or(SupportError::NotFound)?
		.player_id;
	if !outranks_all(txn, &Caller::Player(staff.clone()), &[player_id]).await? {
		return Err(SupportError::Forbidden(OUTRANKED));
	}
	ownership::lock_players(txn, [player_id]).await?;
	let gift = SupportGifts::find_by_id(gift_id)
		.one(txn)
		.await?
		.ok_or(SupportError::NotFound)?;
	if gift.revoked_at.is_some() {
		return Err(SupportError::conflict(
			"already_revoked",
			"This gift was already taken back"
		));
	}
	let player = User::find_by_id(player_id)
		.one(txn)
		.await?
		.ok_or(SupportError::NotFound)?;

	let mut removed = Vec::new();
	if let Some(transaction_id) = gift.transaction_id {
		// By transaction, which also covers variants added to the group since.
		let ended: Vec<i32> = OwnershipGrant::update_many()
			.col_expr(ownership_grant::Column::Active, Expr::value(false))
			.filter(ownership_grant::Column::PlayerId.eq(player_id))
			.filter(ownership_grant::Column::TransactionId.eq(transaction_id))
			.filter(ownership_grant::Column::Active.eq(true))
			.exec_with_returning(txn)
			.await?
			.into_iter()
			.map(|grant| grant.cosmetic_id)
			.collect();
		removed = ownership::settle(txn, player_id, &ended)
			.await?
			.into_iter()
			.filter(|(_, settled)| *settled == Settled::Removed)
			.map(|(id, _)| id)
			.collect();
		removed.sort_unstable();
		record_ownership_events(
			txn,
			player_id,
			&removed,
			OwnershipEventKind::Revoked,
			TransactionProvider::AdminGrant,
			Some(transaction_id),
			None,
			None
		)
		.await?;
	}

	let ticket = match gift.ticket_id {
		Some(id) => tickets::by_id(txn, id).await?,
		None => None
	};
	if let Some(ticket) = &ticket {
		events::write(
			txn,
			ticket.id,
			Some(staff.id),
			GIFT_EVENT,
			json!({
				"action": "taken_back",
				"cosmetics": [&gift.cosmetic_name],
				"kept": removed.is_empty()
			})
		)
		.await?;
	}
	let mut gift: support_gifts::ActiveModel = gift.into();
	gift.revoked_at = Set(Some(Utc::now().fixed_offset()));
	gift.revoked_by = Set(Some(staff.id));
	gift.update(txn).await?;
	Ok(Revoked {
		ticket,
		player: player.minecraft_uuid,
		removed
	})
}

pub(super) fn options_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportTicketGiftOptions")
		.summary("What a ticket's player can be given")
		.description(
			"The cosmetics support can give away, and how many more gifts the ticket's \
			 linked player can get (`left` of `limit`, across all their tickets). Only \
			 enabled cosmetics on sale without a stock limit, a purchase requirement or \
			 gifting switched off are listed, so staff, event and link rewards aren't. \
			 `409 no_player` without a linked Minecraft account. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn options(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>
) -> SupportResult<Json<GiftOptions>> {
	let db = &state.database;
	let ticket = tickets::by_id(db, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Manage).await?;
	let player = ticket_player(db, &ticket).await?;
	let units = giftable(db).await?;
	let asset_ids = units.iter().flat_map(|unit| {
		let first = &unit.variants[0];
		[first.cover_asset_id, first.preview_asset_id]
			.into_iter()
			.flatten()
	});
	let assets: HashMap<i32, asset::Model> = Asset::find()
		.filter(asset::Column::Id.is_in(asset_ids))
		.all(db)
		.await?
		.into_iter()
		.map(|asset| (asset.id, asset))
		.collect();
	let url = |id: Option<i32>| {
		CachedAssetInfo::asset_url(
			id.and_then(|id| assets.get(&id)),
			&state.s3_public_url
		)
	};
	Ok(Json(GiftOptions {
		limit: MAX_GIFTS,
		left: gifts_left(db, player.id).await?,
		cosmetics: units
			.into_iter()
			.map(|unit| {
				let first = &unit.variants[0];
				GiftableView {
					id: first.id,
					r#type: first.r#type.clone(),
					variants: unit.variants.len(),
					cover_url: url(first.cover_asset_id),
					preview_url: url(first.preview_asset_id),
					name: unit.name
				}
			})
			.collect()
	}))
}

pub(super) fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("giveSupportTicketGifts")
		.summary("Give a ticket's player cosmetics")
		.description(
			"Gives the ticket's linked player cosmetics for good and logs who gave them \
			 and why. A player can hold 3 gifts at once across all their tickets; a \
			 cosmetic with variants gives every variant and counts as one, and a gift \
			 taken back frees its place. `409 gift_limit` over that, `409 \
			 already_owned` for a cosmetic they have, `422 not_giftable` for one that \
			 isn't in the options, `409 no_player` without a linked Minecraft account, \
			 `409 closed` on a closed ticket. Nothing is given unless all of it can be. \
			 The player must be someone else, ranked below the caller. Requires \
			 `MANAGE_SUPPORT`."
		)
		.tag("support")
}

pub(super) async fn create(
	State(state): State<ApiState>,
	StaffGate(staff): ManageGate,
	Path(path): Path<TicketPath>,
	Json(body): Json<GiveGifts>
) -> SupportResult<Json<GiftsGiven>> {
	let txn = state.database.begin().await?;
	let given = give(&txn, &staff, path.id, &body.cosmetic_ids, &body.reason).await?;
	txn.commit().await?;

	let (cosmetics, emotes) = split_emotes(given.cosmetics.iter());
	notify(&state, given.player, &cosmetics, &emotes, false).await;
	state
		.support_runtime
		.staff_events()
		.ticket_updated(&given.ticket);
	Ok(Json(GiftsGiven {
		left: given.left,
		gifts: given
			.gifts
			.into_iter()
			.map(|gift| GivenGift {
				id: gift.id,
				cosmetic_id: gift.cosmetic_id,
				name: gift.cosmetic_name
			})
			.collect()
	}))
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportGifts")
		.summary("Cosmetics support has given away")
		.description(
			"Every gift from a ticket, newest first, the ones taken back included. \
			 Requires `MANAGE_PLAYERS`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_PLAYERS }>,
	Query(page): Query<PageQuery>
) -> SupportResult<Json<NumberedPage<GiftView>>> {
	let db = &state.database;
	let page = fetch_page(
		SupportGifts::find().order_by_desc(support_gifts::Column::Id),
		db,
		page
	)
	.await?;
	let players: HashMap<i32, user::Model> = User::find()
		.filter(user::Column::Id.is_in(page.items.iter().map(|gift| gift.player_id)))
		.all(db)
		.await?
		.into_iter()
		.map(|player| (player.id, player))
		.collect();
	let numbers: HashMap<Uuid, i64> = SupportTickets::find()
		.select_only()
		.column(support_tickets::Column::Id)
		.column(support_tickets::Column::Number)
		.filter(
			support_tickets::Column::Id
				.is_in(page.items.iter().filter_map(|gift| gift.ticket_id))
		)
		.into_tuple::<(Uuid, i64)>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let staff_ids: Vec<i32> = page
		.items
		.iter()
		.flat_map(|gift| [gift.given_by, gift.revoked_by])
		.flatten()
		.collect();
	let names = user_names(db, staff_ids).await?;
	let staff = |id: Option<i32>| {
		id.map(|id| StaffRef {
			id,
			name: names.get(&id).cloned()
		})
	};
	Ok(Json(page.map(|gift| {
		let player = players.get(&gift.player_id);
		GiftView {
			id: gift.id,
			player: GiftPlayer {
				uuid: player.map_or_else(Uuid::nil, |player| player.minecraft_uuid),
				username: player.and_then(|player| player.username.clone())
			},
			cosmetic_id: gift.cosmetic_id,
			cosmetic_name: gift.cosmetic_name,
			ticket_id: gift.ticket_id,
			ticket_number: gift.ticket_id.and_then(|id| numbers.get(&id).copied()),
			given_by: staff(gift.given_by),
			reason: gift.reason,
			created_at: gift.created_at,
			revoked_at: gift.revoked_at,
			revoked_by: staff(gift.revoked_by)
		}
	})))
}

pub(super) fn revoke_doc(op: TransformOperation) -> TransformOperation {
	op.id("revokeSupportGift")
		.summary("Take back a gift")
		.description(
			"Ends only what this gift granted. A player who also got the cosmetic \
			 another way, such as by buying it, keeps it, and `removed` is then empty. \
			 Otherwise it's unequipped. The player can get another gift in its place. \
			 `409 already_revoked` the second time. The player must be ranked below the \
			 caller. Requires `MANAGE_PLAYERS`."
		)
		.tag("support")
}

pub(super) async fn revoke(
	State(state): State<ApiState>,
	RequirePlayer(staff): RequirePlayer<{ perm::MANAGE_PLAYERS }>,
	Path(path): Path<GiftPath>
) -> SupportResult<Json<GiftRevoked>> {
	let txn = state.database.begin().await?;
	let revoked = take_back(&txn, &staff, path.id).await?;
	txn.commit().await?;

	if !revoked.removed.is_empty() {
		let gone = Cosmetic::find()
			.filter(cosmetic::Column::Id.is_in(revoked.removed.iter().copied()))
			.all(&state.database)
			.await?;
		let (cosmetics, emotes) = split_emotes(gone.iter());
		unequip_revoked(
			&state,
			&HashMap::from([(revoked.player, cosmetics.clone())])
		)
		.await;
		notify(&state, revoked.player, &cosmetics, &emotes, true).await;
	}
	if let Some(ticket) = &revoked.ticket {
		state.support_runtime.staff_events().ticket_updated(ticket);
	}
	Ok(Json(GiftRevoked {
		removed: revoked.removed
	}))
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use aide::{axum::ApiRouter, openapi::OpenApi};
	use migrations::{Migrator, MigratorTrait};
	use sea_orm::{Database, DatabaseConnection, DbBackend, Statement};

	use super::*;
	use crate::api::support::{self, staff::events::tests::staff};

	struct World {
		db: DatabaseConnection,
		staff: SupportStaff,
		player: i32,
		tickets: [Uuid; 2],
		cosmetics: Vec<i32>
	}

	async fn id_of(db: &DatabaseConnection, sql: String) -> i32 {
		db.query_one(Statement::from_string(DbBackend::Postgres, sql))
			.await
			.expect("test step")
			.expect("test step")
			.try_get("", "id")
			.expect("test step")
	}

	/// An admin, a player with two tickets, and five cosmetics on sale.
	async fn world() -> Option<World> {
		let url = std::env::var("SUPPORT_TEST_DATABASE_URL").ok()?;
		let db = Database::connect(url).await.expect("test step");
		Migrator::up(&db, None).await.expect("test step");
		let mut users = Vec::new();
		for _ in 0..2 {
			let uuid = Uuid::new_v4();
			users.push(
				id_of(
					&db,
					format!(
						"INSERT INTO \"user\" (minecraft_uuid) VALUES ('{uuid}') \
						 RETURNING id"
					)
				)
				.await
			);
		}
		let (giver, player) = (users[0], users[1]);
		let [contact, first, second] = [(); 3].map(|()| Uuid::new_v4());
		db.execute_unprepared(&format!(
			"INSERT INTO user_role (user_id, role_id) SELECT {giver}, id FROM role \
			 WHERE name = 'Admin'; INSERT INTO support_contacts (id, discord_user_id, \
			 user_id) VALUES ('{contact}', '{contact}', {player}); INSERT INTO \
			 support_tickets (id, contact_id, source, status) VALUES ('{first}', \
			 '{contact}', 'discord', 'open'), ('{second}', '{contact}', 'discord', \
			 'open')"
		))
		.await
		.expect("test step");
		let mut cosmetics = Vec::new();
		for _ in 0..5 {
			let product = Uuid::new_v4();
			cosmetics.push(
				id_of(
					&db,
					format!(
						"INSERT INTO cosmetic (type, name, enabled, store_product_id) \
						 VALUES ('cape', 'Gift test', true, '{product}') RETURNING id"
					)
				)
				.await
			);
		}
		let mut staff = staff(perm::MANAGE_SUPPORT);
		staff.user.id = giver;
		Some(World {
			db,
			staff,
			player,
			tickets: [first, second],
			cosmetics
		})
	}

	impl World {
		async fn clear(self) {
			let (player, giver) = (self.player, self.staff.user.id);
			let cosmetics: Vec<String> =
				self.cosmetics.iter().map(ToString::to_string).collect();
			self.db
				.execute_unprepared(&format!(
					"DELETE FROM support_contacts WHERE user_id = {player}; DELETE FROM \
					 \"user\" WHERE id IN ({player}, {giver}); DELETE FROM cosmetic \
					 WHERE id IN ({})",
					cosmetics.join(", ")
				))
				.await
				.expect("test step");
		}

		async fn owns(&self, db: &impl ConnectionTrait, cosmetic: i32) -> bool {
			PlayerOwnedCosmetic::find()
				.filter(player_owned_cosmetic::Column::PlayerId.eq(self.player))
				.filter(player_owned_cosmetic::Column::CosmeticId.eq(cosmetic))
				.one(db)
				.await
				.expect("test step")
				.is_some()
		}
	}

	fn code<T>(result: SupportResult<T>) -> &'static str {
		match result {
			Err(
				SupportError::Conflict { code, .. }
				| SupportError::Unprocessable { code, .. }
			) => code,
			Err(SupportError::Forbidden(_)) => "forbidden",
			Err(error) => panic!("{error}"),
			Ok(_) => "ok"
		}
	}

	#[tokio::test]
	async fn a_player_never_holds_more_than_three_gifts() {
		let Some(world) = world().await else {
			return;
		};
		let [first, second] = world.tickets;
		let c = &world.cosmetics;
		let txn = world.db.begin().await.expect("test step");
		let over = give(&txn, &world.staff, first, &c[..4], "Leaving").await;
		assert_eq!(code(over), "gift_limit");
		give(&txn, &world.staff, first, &c[..2], "Leaving")
			.await
			.expect("test step");
		let again = give(&txn, &world.staff, first, &c[..1], "Leaving").await;
		assert_eq!(code(again), "already_owned");
		txn.commit().await.expect("test step");

		let one = world.db.begin().await.expect("test step");
		let other = world.db.begin().await.expect("test step");
		let third = give(&one, &world.staff, first, &c[2..3], "Leaving")
			.await
			.expect("test step");
		let (parallel, ()) = tokio::join!(
			give(&other, &world.staff, second, &c[3..4], "Leaving"),
			async {
				tokio::time::sleep(Duration::from_millis(300)).await;
				one.commit().await.expect("test step");
			}
		);
		assert_eq!(code(parallel), "gift_limit");
		other.rollback().await.expect("test step");

		let txn = world.db.begin().await.expect("test step");
		take_back(&txn, &world.staff.user, third.gifts[0].id)
			.await
			.expect("test step");
		let freed = give(&txn, &world.staff, second, &c[3..4], "Leaving").await;
		assert_eq!(code(freed), "ok");
		txn.rollback().await.expect("test step");
		world.clear().await;
	}

	#[tokio::test]
	async fn taking_a_gift_back_keeps_a_bought_copy() {
		let Some(world) = world().await else {
			return;
		};
		let (kept, gone) = (world.cosmetics[0], world.cosmetics[1]);
		let txn = world.db.begin().await.expect("test step");
		let given = give(
			&txn,
			&world.staff,
			world.tickets[0],
			&[kept, gone],
			"Leaving"
		)
		.await
		.expect("test step");
		record_grant(
			&txn,
			world.player,
			&[kept],
			TransactionProvider::Paynow,
			json!({})
		)
		.await
		.expect("test step");

		let mut removed = Vec::new();
		for gift in &given.gifts {
			removed.extend(
				take_back(&txn, &world.staff.user, gift.id)
					.await
					.expect("test step")
					.removed
			);
		}
		assert_eq!(removed, [gone]);
		assert!(world.owns(&txn, kept).await);
		assert!(!world.owns(&txn, gone).await);
		let again = take_back(&txn, &world.staff.user, given.gifts[0].id).await;
		assert_eq!(code(again), "already_revoked");
		txn.rollback().await.expect("test step");
		world.clear().await;
	}

	#[tokio::test]
	async fn only_support_managers_give_and_only_what_is_on_sale() {
		let Some(mut world) = world().await else {
			return;
		};
		let (ticket, cosmetic) = (world.tickets[0], world.cosmetics[0]);
		world
			.db
			.execute_unprepared(&format!(
				"UPDATE cosmetic SET store_product_id = NULL WHERE id = {}",
				world.cosmetics[1]
			))
			.await
			.expect("test step");
		let txn = world.db.begin().await.expect("test step");
		let unsold = world.cosmetics[1];
		let result = give(&txn, &world.staff, ticket, &[unsold], "Leaving").await;
		assert_eq!(code(result), "not_giftable");

		world.staff.bits = perm::VIEW_SUPPORT;
		let result = give(&txn, &world.staff, ticket, &[cosmetic], "Leaving").await;
		assert_eq!(code(result), "forbidden");

		world.staff.bits = perm::MANAGE_SUPPORT;
		let giver = std::mem::replace(&mut world.staff.user.id, world.player);
		let result = give(&txn, &world.staff, ticket, &[cosmetic], "Leaving").await;
		assert_eq!(code(result), "forbidden");
		world.staff.user.id = giver;
		txn.rollback().await.expect("test step");
		world.clear().await;
	}

	#[test]
	fn support_gives_and_only_player_managers_list_or_take_back() {
		let mut docs = OpenApi::default();
		let _: axum::Router<ApiState> = ApiRouter::new()
			.merge(support::router())
			.finish_api(&mut docs);
		let docs = serde_json::to_value(&docs).expect("test step");
		let gate = |path: &str, method: &str, key: &str| {
			docs["paths"][path][method][key]
				.as_str()
				.and_then(|bits| bits.parse::<u64>().ok())
		};
		for method in ["get", "post"] {
			assert_eq!(
				gate(
					"/admin/support/tickets/{id}/gifts",
					method,
					"x-required-any-permission"
				),
				Some(perm::MANAGE_SUPPORT)
			);
		}
		for (path, method) in [
			("/admin/support/gifts", "get"),
			("/admin/support/gifts/{id}/revoke", "post")
		] {
			assert_eq!(
				gate(path, method, "x-required-permission"),
				Some(perm::MANAGE_PLAYERS)
			);
		}
	}
}
