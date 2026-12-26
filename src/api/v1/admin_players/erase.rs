use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{
	blocks, call_members, calls, chat_games, cosmetic_ownership_event, daily_login, daily_playtime, discount_redemption,
	deletion_request, dm_delegates, event_claim, event_roll, friend_referral, friend_settings,
	game_sessions, gift_code_attempt, gift_code_group_claim, gift_code_redemption,
	group_members, group_message_attachments, group_message_reactions, group_message_reads, groups, linked_account,
	monthly_active_login,
	oauth_grants, oauth_requests, oneclient_share_collaborator, oneclient_sync_garbage,
	oneclient_sync_record, oneclient_sync_upload, ownership_grant, paddle_matches, paddle_ratings, parties, party_invites,
	party_members, perf_player_day, perf_profile, perf_report, play_session,
	player_address, player_bias, player_client_daily, player_client_info, player_device, player_cosmetic_colors, player_cosmetic_height,
	player_custom_status,
	player_encounters, player_equipped_cosmetic, player_geo, player_last_seen, player_mod,
	player_outfit, player_owned_cosmetic, player_pet_preferences, player_profiles,
	player_set_discovery, player_skin, prelude::*, premium_reward_grant, relationship_requests, relationships,
	sea_orm_active_enums::{DeletionRequestStatus, GroupKind, LinkProvider},
	session_invites, social_settings, special_chat_cooldowns, subscription, subscription_trial,
	support_push_subscriptions, support_read_state, support_staff_status, support_watchers,
	transaction, user, user_role,
};
use std::time::Duration;

use chrono::Utc;
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr,
	EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Set,
	TransactionTrait,
	sea_query::{Expr, IntoCondition},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{AdminPlayerError, find_player};
use crate::{
	api::{
		ApiState,
		permissions::{RequirePlayer, perm},
		support::{
			SupportDeleted, SupportRemoved, SupportSubject, finish_support_erasure,
			remove_support_data,
		},
		v0::{
			account::deletion_request::ERASE_AFTER,
			groups::{calls::leave_calls, paddle::leave_matches},
			social::presence::{forget_friends, load_friends},
		},
	},
	store::subscriptions::ACTIVE,
};

pub(super) type Administrator = RequirePlayer<{ perm::ADMINISTRATOR }>;

pub(super) const RENEWING: &str =
	"Cancel the player's PayNow subscription first, or it keeps billing them";
const NOT_PENDING: &str = "The deletion request is no longer pending";
const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Checkout metadata in PayNow orders carries the buyer's and recipient's UUIDs.
const CHECKOUT_METADATA: &str = "checkout_metadata";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct EraseRequest {
	/// The player's UUID or Minecraft name, typed again.
	confirm: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Erased {
	/// The anonymous row kept so orders and subscriptions still add up.
	tombstone_id: i32,
	/// Null when support is switched off, or when its stored files or GitHub edits
	/// are left for the background retries.
	support: Option<SupportDeleted>,
}

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminErasePlayer")
		.summary("Erase a player (GDPR)")
		.description(
			"`ADMINISTRATOR` only, and only from a dashboard session. Permanently deletes \
			 the player's personal data: social graph, profile, custom status, encounters, \
			 last seen, friend and social settings, group and party memberships, message reactions, photos and voice messages, chat games, call history, cosmetics, outfits, skins, linked accounts, OAuth grants, play time, client, geo and performance data, \
			 OneClient sync records and their stored files, and all support data. Orders, \
			 order lines, gift code redemptions and subscriptions are kept for accounting, \
			 pointing at an anonymous row with a new random UUID and no name; billing \
			 details and checkout metadata are cleared from orders. Their chat messages \
			 and DM and Special Chat memberships stay, so other people's conversations \
			 stay whole, and show them as the nil UUID, which resolves to `Deleted User`. \
			 Live sockets are \
			 closed. `confirm` must repeat the player's UUID or name. Refused with `409` \
			 while a PayNow subscription still renews.",
		)
		.tag("players")
		.response_with::<{ StatusCode::BAD_REQUEST.as_u16() }, String, _>(|res| {
			res.description("`confirm` doesn't match the player")
		})
		.response_with::<{ StatusCode::CONFLICT.as_u16() }, String, _>(|res| {
			res.description("The player has a renewing PayNow subscription")
		})
}

#[tracing::instrument(level = "debug", skip(state, actor))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	RequirePlayer(actor): Administrator,
	Path(uuid): Path<Uuid>,
	Json(body): Json<EraseRequest>,
) -> Result<Json<Erased>, AdminPlayerError> {
	let player = find_player(&state.database, uuid).await?;
	if !confirms(&body.confirm, &player) {
		return Err(AdminPlayerError::Invalid("confirm must repeat the player's UUID or name"));
	}
	let erased = erase_player(&state, &player, None).await?;
	tracing::info!(admin = actor.id, tombstone = erased.tombstone_id, "player erased on request");
	Ok(Json(erased))
}

fn confirms(typed: &str, player: &user::Model) -> bool {
	let typed = typed.trim();
	typed.parse::<Uuid>().is_ok_and(|uuid| uuid == player.minecraft_uuid)
		|| player.username.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(typed))
}

/// Deletes the player's personal data and anonymises what accounting keeps.
/// Support data goes first through its own deletion job, which also purges its files;
/// the rest is one transaction, so a failed run can simply be retried. A `request`
/// stays locked throughout, so it can't be cancelled or rejected halfway.
pub(super) async fn erase_player(
	state: &ApiState,
	player: &user::Model,
	request: Option<i32>,
) -> Result<Erased, AdminPlayerError> {
	let db = &state.database;
	if renewing_subscription(db, player.id).await? {
		return Err(AdminPlayerError::Conflict(RENEWING));
	}

	leave_calls(state, player.id).await?;
	leave_matches(state, player.id).await?;
	let txn = db.begin().await?;
	if let Some(id) = request {
		let pending = DeletionRequest::find_by_id(id)
			.lock_exclusive()
			.one(&txn)
			.await?
			.is_some_and(|request| request.status == DeletionRequestStatus::Pending);
		if !pending {
			return Err(AdminPlayerError::Conflict(NOT_PENDING));
		}
	}
	let support = remove_support(state, player.id).await?;
	// Serialises the staff endpoint and the sweeper on the same player.
	let locked = User::find_by_id(player.id).lock_exclusive().one(&txn).await?;
	if locked.is_none_or(|row| row.erased_at.is_some()) {
		return Err(AdminPlayerError::Conflict("The player was already erased"));
	}
	let mut presence_stale: Vec<Uuid> =
		load_friends(&txn, player.minecraft_uuid).await?.into_iter().collect();
	presence_stale.push(player.minecraft_uuid);
	queue_files(&txn, player.id).await?;
	delete_rows(&txn, player.id).await?;
	anonymise_orders(&txn, player.id).await?;
	GiftCodeRedemption::update_many()
		.col_expr(gift_code_redemption::Column::IpHash, Expr::value(Option::<String>::None))
		.col_expr(gift_code_redemption::Column::Country, Expr::value(Option::<String>::None))
		.col_expr(gift_code_redemption::Column::ClientVersion, Expr::value(Option::<String>::None))
		.filter(gift_code_redemption::Column::UserId.eq(player.id))
		.exec(&txn)
		.await?;
	Groups::update_many()
		.col_expr(groups::Column::OwnerId, Expr::value(Option::<i32>::None))
		.filter(groups::Column::OwnerId.eq(player.id))
		.exec(&txn)
		.await?;
	Calls::update_many()
		.col_expr(calls::Column::StarterId, Expr::value(Option::<i32>::None))
		.filter(calls::Column::StarterId.eq(player.id))
		.exec(&txn)
		.await?;
	OneclientSyncUpload::update_many()
		.col_expr(oneclient_sync_upload::Column::UploaderId, Expr::value(Option::<i32>::None))
		.filter(oneclient_sync_upload::Column::UploaderId.eq(player.id))
		.exec(&txn)
		.await?;

	let now = Utc::now().fixed_offset();
	DeletionRequest::update_many()
		.col_expr(deletion_request::Column::Status, DeletionRequestStatus::Completed.as_enum())
		.col_expr(deletion_request::Column::ResolvedAt, Expr::value(now))
		.filter(deletion_request::Column::UserId.eq(player.id))
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.exec(&txn)
		.await?;
	DeletionRequest::update_many()
		.col_expr(deletion_request::Column::Reason, Expr::value(Option::<String>::None))
		.filter(deletion_request::Column::UserId.eq(player.id))
		.exec(&txn)
		.await?;

	let mut tombstone = player.clone().into_active_model();
	// v7, so it can't be mistaken for (or collide with) a Mojang v4 UUID.
	tombstone.minecraft_uuid = Set(Uuid::now_v7());
	tombstone.username = Set(None);
	tombstone.eos_product_user_id = Set(None);
	tombstone.eos_product_user_id_verified_at = Set(None);
	tombstone.paynow_customer_id = Set(None);
	tombstone.particle_color = Set(None);
	tombstone.active_outfit_id = Set(None);
	tombstone.status_override = Set(None);
	tombstone.invite_code = Set(None);
	tombstone.invite_adjustment = Set(0);
	tombstone.first_login_at = Set(None);
	tombstone.erased_at = Set(Some(now));
	tombstone.update(&txn).await?;
	txn.commit().await?;

	retire_sockets(state, player.minecraft_uuid).await;
	forget_friends(state, &presence_stale);
	let support = match support {
		Some(removed) => finish_support_erasure(state, removed)
			.await
			.inspect_err(|error| {
				tracing::warn!(%error, tombstone = player.id, "support clean-up left to retry")
			})
			.ok(),
		None => None,
	};
	Ok(Erased { tombstone_id: player.id, support })
}

/// Skipped while support is switched off, as it then holds nothing.
async fn remove_support(
	state: &ApiState,
	player_id: i32,
) -> Result<Option<SupportRemoved>, AdminPlayerError> {
	if state.support_runtime.cipher().is_err() {
		return Ok(None);
	}
	let discord = LinkedAccount::find()
		.filter(linked_account::Column::UserId.eq(player_id))
		.filter(linked_account::Column::Provider.eq(LinkProvider::Discord))
		.one(&state.database)
		.await?
		.map(|account| account.provider_user_id);
	remove_support_data(state, SupportSubject {
		user_id: Some(player_id),
		discord_user_id: discord,
	})
	.await
	.map(Some)
	.map_err(|error| AdminPlayerError::Database(DbErr::Custom(error.to_string())))
}

/// Whether a PayNow subscription would keep billing the player after erasure.
async fn renewing_subscription(
	db: &impl ConnectionTrait,
	player_id: i32,
) -> Result<bool, DbErr> {
	Ok(Subscription::find()
		.filter(subscription::Column::PlayerId.eq(player_id))
		.filter(renewing())
		.one(db)
		.await?
		.is_some())
}

pub(super) fn renewing() -> Condition {
	Condition::all()
		.add(subscription::Column::Status.eq(ACTIVE))
		.add(subscription::Column::CancelAtPeriodEnd.eq(false))
		.add(subscription::Column::ProviderSubscriptionId.is_not_null())
}

/// Erases players whose deletion requests have waited out their 14 days.
pub(in crate::api) fn spawn_erasure_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if let Err(error) = sweep(&state).await {
				tracing::warn!(%error, "couldn't sweep due deletion requests");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let due = DeletionRequest::find()
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.filter(deletion_request::Column::CreatedAt.lte(Utc::now() - ERASE_AFTER))
		.order_by_asc(deletion_request::Column::CreatedAt)
		.find_also_related(User)
		.all(&state.database)
		.await?;
	for (request, player) in due {
		let Some(player) = player else {
			continue;
		};
		match erase_player(state, &player, Some(request.id)).await {
			Ok(erased) => tracing::info!(request = request.id, tombstone = erased.tombstone_id, "player erased on schedule"),
			Err(error) => tracing::warn!(request = request.id, %error, "scheduled erasure failed"),
		}
	}
	Ok(())
}

/// Hands sync payloads and spark profiles to the OneClient garbage sweeper, which
/// deletes them from storage and retries failures.
async fn queue_files(txn: &DatabaseTransaction, player_id: i32) -> Result<(), DbErr> {
	let records = OneclientSyncRecord::find()
		.select_only()
		.column(oneclient_sync_record::Column::Id)
		.filter(oneclient_sync_record::Column::PlayerId.eq(player_id));
	let mut keys: Vec<String> = OneclientSyncRecord::find()
		.select_only()
		.column(oneclient_sync_record::Column::ObjectKey)
		.filter(oneclient_sync_record::Column::PlayerId.eq(player_id))
		.filter(oneclient_sync_record::Column::ObjectKey.is_not_null())
		.into_tuple::<String>()
		.all(txn)
		.await?;
	keys.extend(
		OneclientSyncUpload::find()
			.select_only()
			.column(oneclient_sync_upload::Column::StagingKey)
			.filter(oneclient_sync_upload::Column::RecordId.in_subquery(records.into_query()))
			.into_tuple::<String>()
			.all(txn)
			.await?,
	);
	keys.extend(
		PerfProfile::find()
			.select_only()
			.column(perf_profile::Column::S3Key)
			.filter(perf_profile::Column::PlayerId.eq(player_id))
			.into_tuple::<String>()
			.all(txn)
			.await?,
	);
	if keys.is_empty() {
		return Ok(());
	}
	let now = Utc::now().fixed_offset();
	OneclientSyncGarbage::insert_many(keys.into_iter().map(|key| oneclient_sync_garbage::ActiveModel {
		object_key: Set(key),
		delete_after: Set(now),
		..Default::default()
	}))
	.exec(txn)
	.await?;
	Ok(())
}

async fn delete_rows(txn: &DatabaseTransaction, id: i32) -> Result<(), DbErr> {
	purge::<GroupMessageReactions>(txn, group_message_reactions::Column::UserId.eq(id)).await?;
	// Cut loose, so nobody can open them and the attachment sweeper deletes the files.
	GroupMessageAttachments::update_many()
		.set(group_message_attachments::ActiveModel {
			uploader_id: Set(None),
			group_id: Set(None),
			message_id: Set(None),
			..Default::default()
		})
		.filter(group_message_attachments::Column::UploaderId.eq(id))
		.exec(txn)
		.await?;
	purge::<CallMembers>(txn, call_members::Column::PlayerId.eq(id)).await?;
	purge::<ChatGames>(txn, either(chat_games::Column::StarterId, chat_games::Column::OpponentId, id)).await?;
	purge::<PaddleMatches>(txn, either(paddle_matches::Column::ChallengerId, paddle_matches::Column::OpponentId, id)).await?;
	purge::<PaddleRatings>(txn, paddle_ratings::Column::PlayerId.eq(id)).await?;
	purge::<GroupMessageReads>(txn, group_message_reads::Column::UserId.eq(id)).await?;
	// DMs and Special Chats keep the placeholder as a member, so the other side's
	// conversation still has someone in it.
	let left = Groups::find()
		.select_only()
		.column(groups::Column::Id)
		.filter(groups::Column::Kind.is_in([GroupKind::Group, GroupKind::Party]))
		.into_query();
	purge::<GroupMembers>(
		txn,
		group_members::Column::UserId.eq(id).and(group_members::Column::GroupId.in_subquery(left)),
	)
	.await?;
	purge::<SessionInvites>(txn, either(session_invites::Column::SenderId, session_invites::Column::RecipientId, id)).await?;
	purge::<GameSessions>(txn, game_sessions::Column::HostId.eq(id)).await?;
	purge::<PartyInvites>(txn, either(party_invites::Column::SenderId, party_invites::Column::RecipientId, id)).await?;
	purge::<PartyMembers>(txn, party_members::Column::UserId.eq(id)).await?;
	purge::<Parties>(txn, parties::Column::LeaderId.eq(id)).await?;
	purge::<Relationships>(txn, either(relationships::Column::UserAId, relationships::Column::UserBId, id)).await?;
	purge::<RelationshipRequests>(txn, either(relationship_requests::Column::SenderId, relationship_requests::Column::RecipientId, id)).await?;
	purge::<Blocks>(txn, either(blocks::Column::BlockerId, blocks::Column::BlockedId, id)).await?;
	purge::<FriendReferral>(txn, either(friend_referral::Column::ReferredId, friend_referral::Column::ReferrerId, id)).await?;
	purge::<DmDelegates>(txn, either(dm_delegates::Column::OwnerId, dm_delegates::Column::DelegateId, id)).await?;
	purge::<PlayerProfiles>(txn, player_profiles::Column::UserId.eq(id)).await?;
	purge::<PlayerCustomStatus>(txn, player_custom_status::Column::UserId.eq(id)).await?;
	purge::<PlayerEncounters>(txn, either(player_encounters::Column::UserId, player_encounters::Column::OtherId, id)).await?;
	purge::<PlayerLastSeen>(txn, player_last_seen::Column::UserId.eq(id)).await?;
	purge::<FriendSettings>(txn, either(friend_settings::Column::UserId, friend_settings::Column::FriendId, id)).await?;
	purge::<SocialSettings>(txn, social_settings::Column::UserId.eq(id)).await?;
	purge::<SpecialChatCooldowns>(txn, either(special_chat_cooldowns::Column::SenderId, special_chat_cooldowns::Column::TargetId, id)).await?;
	purge::<PlayerEquippedCosmetic>(txn, player_equipped_cosmetic::Column::PlayerId.eq(id)).await?;
	purge::<PlayerCosmeticColors>(txn, player_cosmetic_colors::Column::PlayerId.eq(id)).await?;
	purge::<PlayerCosmeticHeight>(txn, player_cosmetic_height::Column::PlayerId.eq(id)).await?;
	purge::<PlayerOutfit>(txn, player_outfit::Column::PlayerId.eq(id)).await?;
	purge::<PlayerSkin>(txn, player_skin::Column::PlayerId.eq(id)).await?;
	purge::<PlayerOwnedCosmetic>(txn, player_owned_cosmetic::Column::PlayerId.eq(id)).await?;
	purge::<OwnershipGrant>(txn, ownership_grant::Column::PlayerId.eq(id)).await?;
	purge::<CosmeticOwnershipEvent>(txn, cosmetic_ownership_event::Column::PlayerId.eq(id)).await?;
	purge::<PlayerPetPreferences>(txn, player_pet_preferences::Column::PlayerId.eq(id)).await?;
	purge::<PlayerSetDiscovery>(txn, player_set_discovery::Column::PlayerId.eq(id)).await?;
	purge::<EventClaim>(txn, event_claim::Column::UserId.eq(id)).await?;
	purge::<EventRoll>(txn, event_roll::Column::UserId.eq(id)).await?;
	purge::<PlayerBias>(txn, player_bias::Column::UserId.eq(id)).await?;
	purge::<DiscountRedemption>(txn, discount_redemption::Column::PlayerId.eq(id)).await?;
	purge::<GiftCodeAttempt>(txn, gift_code_attempt::Column::UserId.eq(id)).await?;
	purge::<GiftCodeGroupClaim>(txn, gift_code_group_claim::Column::UserId.eq(id)).await?;
	purge::<LinkedAccount>(txn, linked_account::Column::UserId.eq(id)).await?;
	purge::<OauthGrants>(txn, oauth_grants::Column::UserId.eq(id)).await?;
	purge::<OauthRequests>(txn, oauth_requests::Column::UserId.eq(id)).await?;
	purge::<PremiumRewardGrant>(txn, premium_reward_grant::Column::UserId.eq(id)).await?;
	purge::<SubscriptionTrial>(txn, subscription_trial::Column::PlayerId.eq(id)).await?;
	purge::<UserRole>(txn, user_role::Column::UserId.eq(id)).await?;
	purge::<OneclientShareCollaborator>(txn, oneclient_share_collaborator::Column::PlayerId.eq(id)).await?;
	purge::<OneclientSyncRecord>(txn, oneclient_sync_record::Column::PlayerId.eq(id)).await?;
	purge::<DailyLogin>(txn, daily_login::Column::PlayerId.eq(id)).await?;
	purge::<DailyPlaytime>(txn, daily_playtime::Column::PlayerId.eq(id)).await?;
	purge::<MonthlyActiveLogin>(txn, monthly_active_login::Column::PlayerId.eq(id)).await?;
	purge::<PlaySession>(txn, play_session::Column::PlayerId.eq(id)).await?;
	purge::<PlayerClientDaily>(txn, player_client_daily::Column::PlayerId.eq(id)).await?;
	purge::<PlayerClientInfo>(txn, player_client_info::Column::PlayerId.eq(id)).await?;
	purge::<PlayerAddress>(txn, player_address::Column::PlayerId.eq(id)).await?;
	purge::<PlayerDevice>(txn, player_device::Column::PlayerId.eq(id)).await?;
	purge::<PlayerGeo>(txn, player_geo::Column::PlayerId.eq(id)).await?;
	purge::<PlayerMod>(txn, player_mod::Column::PlayerId.eq(id)).await?;
	purge::<PerfReport>(txn, perf_report::Column::PlayerId.eq(id)).await?;
	purge::<PerfPlayerDay>(txn, perf_player_day::Column::PlayerId.eq(id)).await?;
	purge::<PerfProfile>(txn, perf_profile::Column::PlayerId.eq(id)).await?;
	purge::<SupportPushSubscriptions>(txn, support_push_subscriptions::Column::UserId.eq(id)).await?;
	purge::<SupportStaffStatus>(txn, support_staff_status::Column::UserId.eq(id)).await?;
	purge::<SupportReadState>(txn, support_read_state::Column::UserId.eq(id)).await?;
	purge::<SupportWatchers>(txn, support_watchers::Column::UserId.eq(id)).await?;
	Ok(())
}

async fn purge<E: EntityTrait>(
	txn: &DatabaseTransaction,
	condition: impl IntoCondition,
) -> Result<(), DbErr> {
	E::delete_many().filter(condition).exec(txn).await?;
	Ok(())
}

fn either(a: impl ColumnTrait, b: impl ColumnTrait, id: i32) -> Condition {
	Condition::any().add(a.eq(id)).add(b.eq(id))
}

/// Clears billing details and checkout metadata from orders the player bought or
/// received. Amounts, tax, country and provider ids stay for the books.
async fn anonymise_orders(txn: &DatabaseTransaction, id: i32) -> Result<(), DbErr> {
	let orders = Transaction::find()
		.filter(either(transaction::Column::PlayerId, transaction::Column::Buyer, id))
		.all(txn)
		.await?;
	for order in orders {
		let paid_by_player = order.buyer == Some(id) || (order.player_id == id && order.buyer.is_none());
		let mut metadata = order.raw_metadata.clone();
		if let Value::Object(fields) = &mut metadata {
			fields.remove(CHECKOUT_METADATA);
		}
		let mut active = order.into_active_model();
		active.raw_metadata = Set(metadata);
		if paid_by_player {
			active.billing_email = Set(None);
			active.billing_name = Set(None);
		}
		if active.is_changed() {
			active.update(txn).await?;
		}
	}
	Ok(())
}

async fn retire_sockets(state: &ApiState, owner: Uuid) {
	let connections = state.realtime.connections_by_owner.read().await;
	for connection_id in connections.get(&owner).into_iter().flatten() {
		state.realtime.socket_retirements.retire(*connection_id);
	}
}

#[cfg(test)]
mod tests {
	use std::fs::{read_dir, read_to_string};

	/// Every column that points at a player, by table. Erased rows are deleted, or
	/// anonymised and kept; staff attribution columns keep pointing at the tombstone.
	const HANDLED: &[(&str, &str)] = &[
		// Deleted.
		("blocks", "BlockerId"),
		("blocks", "BlockedId"),
		("call_members", "PlayerId"),
		("chat_games", "NextPlayerId"),
		("chat_games", "OpponentId"),
		("chat_games", "StarterId"),
		("chat_games", "WinnerId"),
		("paddle_matches", "ChallengerId"),
		("paddle_matches", "OpponentId"),
		("paddle_matches", "WinnerId"),
		("paddle_ratings", "PlayerId"),
		("cosmetic_ownership_event", "PlayerId"),
		("daily_login", "PlayerId"),
		("daily_playtime", "PlayerId"),
		("discount_redemption", "PlayerId"),
		("dm_delegates", "DelegateId"),
		("dm_delegates", "OwnerId"),
		("event_claim", "UserId"),
		("event_roll", "UserId"),
		("friend_referral", "ReferredId"),
		("friend_referral", "ReferrerId"),
		("friend_settings", "FriendId"),
		("friend_settings", "UserId"),
		("game_sessions", "HostId"),
		("gift_code_attempt", "UserId"),
		("gift_code_group_claim", "UserId"),
		("group_members", "UserId"),
		("group_message_attachments", "UploaderId"),
		("group_message_reactions", "UserId"),
		("group_message_reads", "UserId"),
		("linked_account", "UserId"),
		("monthly_active_login", "PlayerId"),
		("oauth_grants", "UserId"),
		("oauth_requests", "UserId"),
		("oneclient_share_collaborator", "PlayerId"),
		("oneclient_sync_record", "PlayerId"),
		("ownership_grant", "PlayerId"),
		("parties", "LeaderId"),
		("party_invites", "SenderId"),
		("party_invites", "RecipientId"),
		("party_members", "UserId"),
		("perf_player_day", "PlayerId"),
		("perf_profile", "PlayerId"),
		("perf_report", "PlayerId"),
		("play_session", "PlayerId"),
		("player_address", "PlayerId"),
		("player_bias", "UserId"),
		("player_client_daily", "PlayerId"),
		("player_client_info", "PlayerId"),
		("player_cosmetic_colors", "PlayerId"),
		("player_cosmetic_height", "PlayerId"),
		("player_custom_status", "UserId"),
		("player_device", "PlayerId"),
		("player_encounters", "OtherId"),
		("player_encounters", "UserId"),
		("player_equipped_cosmetic", "PlayerId"),
		("player_geo", "PlayerId"),
		("player_last_seen", "UserId"),
		("player_mod", "PlayerId"),
		("player_outfit", "PlayerId"),
		("player_owned_cosmetic", "PlayerId"),
		("player_pet_preferences", "PlayerId"),
		("player_profiles", "UserId"),
		("player_set_discovery", "PlayerId"),
		("player_skin", "PlayerId"),
		("premium_reward_grant", "UserId"),
		("relationship_requests", "SenderId"),
		("relationship_requests", "RecipientId"),
		("relationships", "UserAId"),
		("relationships", "UserBId"),
		("session_invites", "SenderId"),
		("session_invites", "RecipientId"),
		("social_settings", "UserId"),
		("subscription_trial", "PlayerId"),
		("support_push_subscriptions", "UserId"),
		("support_read_state", "UserId"),
		("support_staff_status", "UserId"),
		("support_watchers", "UserId"),
		("user_role", "UserId"),
		// Deleted by the support deletion job.
		("support_contacts", "UserId"),
		("support_test_build_installs", "UserId"),
		// Kept as other people's conversation history, shown as Deleted User.
		("global_chat_messages", "SenderId"),
		("group_members", "AddedBy"),
		("group_messages", "SenderId"),
		// Moderation and access records, kept pointing at the tombstone.
		("report_messages", "SenderId"),
		("reports", "ReporterId"),
		("reports", "TargetId"),
		("staff_access_log", "TargetId"),
		("staff_impersonations", "TargetUserId"),
		// The erasure record: marked completed, reason cleared.
		("deletion_request", "UserId"),
		// Anonymised and kept for accounting.
		("transaction", "PlayerId"),
		("transaction", "Buyer"),
		("transaction_line", "RecipientId"),
		("gift_code_redemption", "UserId"),
		("subscription", "PlayerId"),
		// Cleared.
		("calls", "StarterId"),
		("groups", "OwnerId"),
		// Staff attribution, left on the tombstone.
		("admin_audit_events", "ActorUserId"),
		("analytics_note", "CreatedBy"),
		("gift_code_export", "UserId"),
		("gift_code_group", "CreatedBy"),
		("gift_code_redemption", "RevokedBy"),
		("group_messages", "SentById"),
		("issue_events", "ActorUserId"),
		("issue_fingerprints", "AddedBy"),
		("issue_fingerprints", "RemovedBy"),
		("issue_overrides", "HasReproBy"),
		("issue_overrides", "ManualBandBy"),
		("issue_overrides", "PinnedBy"),
		("issue_overrides", "RegressionBy"),
		("issue_overrides", "SeverityBy"),
		("issue_saved_views", "OwnerId"),
		("issue_ticket_sends", "SentBy"),
		("issue_workarounds", "ApprovedBy"),
		("issue_workarounds", "SentBy"),
		("issue_workarounds", "WrittenBy"),
		("staff_access_log", "StaffId"),
		("staff_github_links", "UserId"),
		("staff_impersonations", "EndedBy"),
		("staff_impersonations", "StaffUserId"),
		("support_crash_fingerprints", "IgnoredBy"),
		("support_data_exports", "DownloadedBy"),
		("support_data_exports", "RequestedBy"),
		("support_events", "ActorUserId"),
		("support_incidents", "CreatedBy"),
		("support_issues", "CreatedBy"),
		("support_kb_articles", "ConfirmedBy"),
		("support_link_approvals", "DecidedBy"),
		("support_macros", "CreatedBy"),
		("support_macros", "OwnerId"),
		("support_macros", "ReviewedBy"),
		("support_messages", "AuthorUserId"),
		("support_pointer_examples", "CreatedBy"),
		("support_read_log", "ActorUserId"),
		("support_regression_cases", "CreatedBy"),
		("support_requests", "RequestedBy"),
		("support_reviews", "CreatedBy"),
		("support_reviews", "ReviewedBy"),
		("support_rules", "UpdatedBy"),
		("support_screenings", "ClearedBy"),
		("support_settings_history", "ActorUserId"),
		("support_test_builds", "UploadedBy"),
		("support_ticket_issues", "LinkedBy"),
		("support_tickets", "AgentPausedBy"),
		("support_tickets", "AssignedById"),
		("support_tickets", "AssigneeId"),
	];

	const USER_TARGET: &str = "to = \"super::user::Column::Id\"";
	const ENTITIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/database/entities/src/entities");
	const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/database/migrations/src");
	/// Raw SQL foreign keys to `user`; `issue_*` tables have no entity for the test below to read.
	const RAW_USER_REFERENCES: usize = 61;

	/// Reads the generated entities, so a new foreign key to `user` fails here until
	/// `erase_player` handles it and it is listed above.
	#[test]
	fn every_foreign_key_to_a_player_is_handled() {
		let mut missed = Vec::new();
		for entry in read_dir(ENTITIES).expect("entities directory") {
			let path = entry.expect("entity file").path();
			let table = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_owned();
			let source = read_to_string(&path).expect("entity source");
			for relation in source.split("#[sea_orm(").filter(|relation| relation.contains(USER_TARGET)) {
				let column = relation
					.split("from = \"Column::")
					.nth(1)
					.and_then(|rest| rest.split('"').next())
					.unwrap_or_default();
				if !HANDLED.contains(&(table.as_str(), column)) {
					missed.push(format!("{table}.{column}"));
				}
			}
		}
		assert!(missed.is_empty(), "erase_player doesn't handle: {missed:?}");
	}

	#[test]
	fn raw_sql_foreign_keys_to_a_player_are_counted() {
		let count: usize = read_dir(MIGRATIONS)
			.expect("migrations directory")
			.map(|entry| read_to_string(entry.expect("migration file").path()).expect("migration source"))
			.map(|source| {
				let sql = source.replace("\\\n", " ").replace("\\\"", "\"");
				sql.split_whitespace().collect::<Vec<_>>().join(" ").matches("REFERENCES \"user\"").count()
			})
			.sum();
		assert_eq!(count, RAW_USER_REFERENCES, "handle the new foreign key in erase_player, then update the count");
	}
}
