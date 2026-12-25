use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use chrono::Utc;
use entities::{
	friend_referral, group_members, groups,
	prelude::*,
	relationship_requests,
	sea_orm_active_enums::{GroupKind, GroupMemberRole, RelationshipRequestStatus},
	transaction,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, SqlErr,
	TransactionTrait, TryIntoModel, sea_query::OnConflict,
};
use serde::Deserialize;
use uuid::Uuid;

use super::{
	AdminPlayerError, ManagePlayers, check_rank, find_managed, find_managed_pair, purchases_of,
};
use crate::{
	api::{
		ApiState,
		permissions::{Caller, Require, has, perm},
		v0::{
			groups::{
				GroupError, hand_over, is_special, member_cap, member_ids, unread::push_for_group,
			},
			social::{
				SocialError, are_friends, check_friend_caps, is_blocked_either_way,
				lock_friend_lists, make_friends, presence::forget_friends,
			},
			websocket::{send_to_owner, structs::ClientBoundPacket},
		},
	},
	store::pricing::normalise_code,
};

pub(super) fn befriend_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminAddPlayerFriend")
		.summary("Make two players friends")
		.description(
			"Makes the two players friends and tells both, accepting any pending \
			 request between them. Skips their request settings, but not blocks or \
			 the friend limit. Both must be ranked below the caller. Requires \
			 `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn befriend(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, other)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let (player, other) = find_managed_pair(db, &caller, uuid, other).await?;
	check_can_connect(&state, player.id, other.id).await?;

	let txn = db.begin().await?;
	lock_friend_lists(&txn, player.id, other.id).await?;
	check_friend_caps(&state, &txn, player.id, other.id)
		.await
		.map_err(|error| match error {
			SocialError::Database(error) => error.into(),
			_ => AdminPlayerError::Conflict("One of them is at the friend limit"),
		})?;
	let pair = [player.id, other.id];
	let pending = RelationshipRequests::find()
		.filter(relationship_requests::Column::Status.eq(RelationshipRequestStatus::Pending))
		.filter(relationship_requests::Column::SenderId.is_in(pair))
		.filter(relationship_requests::Column::RecipientId.is_in(pair))
		.one(&txn)
		.await?;
	// Without a pending request one is recorded, as clients learn of new friends by request id.
	let mut request = match pending {
		Some(pending) => pending.into(),
		None => relationship_requests::ActiveModel {
			sender_id: Set(player.id),
			recipient_id: Set(other.id),
			..Default::default()
		},
	};
	request.status = Set(RelationshipRequestStatus::Accepted);
	request.responded_at = Set(Some(Utc::now().fixed_offset()));
	let request = request.save(&txn).await?.try_into_model()?;
	make_friends(&txn, player.id, other.id).await?;
	txn.commit().await?;

	let sides = [player.minecraft_uuid, other.minecraft_uuid];
	forget_friends(&state, &sides);
	for side in sides {
		send_to_owner(&state, side, || ClientBoundPacket::FriendRequestUpdated {
			request_id: request.id,
			status: "accepted".to_owned(),
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

async fn check_can_connect(state: &ApiState, a: i32, b: i32) -> Result<(), AdminPlayerError> {
	if is_blocked_either_way(state, a, b).await? {
		return Err(AdminPlayerError::Conflict("One of them blocked the other. Lift the block first"));
	}
	if are_friends(state, a, b).await? {
		return Err(AdminPlayerError::Conflict("They are already friends"));
	}
	Ok(())
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RequestDirection {
	/// `player` asks the player in the path.
	Incoming,
	/// The player in the path asks `player`.
	Outgoing,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct FriendRequestRequest {
	/// The Minecraft UUID of the other side.
	player: Uuid,
	direction: RequestDirection,
}

pub(super) fn request_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminCreateFriendRequest")
		.summary("Create a friend request")
		.description(
			"Creates a pending friend request to or from the player and tells the \
			 recipient. Skips the recipient's request settings, but not blocks. Both \
			 must be ranked below the caller. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn request(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path(uuid): Path<Uuid>,
	Json(body): Json<FriendRequestRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let (player, other) = find_managed_pair(db, &caller, uuid, body.player).await?;
	check_can_connect(&state, player.id, other.id).await?;
	let (sender, recipient) = match body.direction {
		RequestDirection::Incoming => (other, player),
		RequestDirection::Outgoing => (player, other),
	};
	let request = relationship_requests::ActiveModel {
		sender_id: Set(sender.id),
		recipient_id: Set(recipient.id),
		status: Set(RelationshipRequestStatus::Pending),
		..Default::default()
	}
	.insert(db)
	.await
	.map_err(|error| match error.sql_err() {
		Some(SqlErr::UniqueConstraintViolation(_)) => {
			AdminPlayerError::Conflict("There is already a pending request between them")
		}
		_ => error.into(),
	})?;
	send_to_owner(&state, recipient.minecraft_uuid, || {
		ClientBoundPacket::FriendRequestReceived {
			request_id: request.id,
			sender: sender.minecraft_uuid,
		}
	})
	.await;
	Ok(StatusCode::NO_CONTENT)
}

/// The group, once the caller is known to outrank its owner.
async fn find_managed_group(
	db: &impl ConnectionTrait,
	caller: &Caller,
	group_id: i32,
) -> Result<groups::Model, AdminPlayerError> {
	let group = Groups::find_by_id(group_id)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such group"))?;
	if group.kind != GroupKind::Group || is_special(&group) {
		return Err(AdminPlayerError::Conflict("Only group chats can be changed this way"));
	}
	if let Some(owner_id) = group.owner_id {
		check_rank(db, caller, &[owner_id]).await?;
	}
	Ok(group)
}

pub(super) fn join_group_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminAddPlayerToGroup")
		.summary("Add a player to a group chat")
		.description(
			"Adds the player to a group chat, whatever their group add setting. Not \
			 for DMs, party chats or Special Chat. The player and the group's owner \
			 must be ranked below the caller, and only administrators can add \
			 themselves. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn join_group(
	State(state): State<ApiState>,
	Require(caller, granted): ManagePlayers,
	Path((uuid, group_id)): Path<(Uuid, i32)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_managed(db, &caller, uuid).await?;
	if let Caller::Player(actor) = &caller
		&& actor.id == player.id
		&& !has(granted, perm::ADMINISTRATOR)
	{
		return Err(AdminPlayerError::Forbidden("You can't add yourself to a player's group"));
	}
	let group = find_managed_group(db, &caller, group_id).await?;
	let members = member_ids(&state, group_id).await?;
	if members.contains(&player.id) {
		return Err(AdminPlayerError::Conflict("The player is already in that group"));
	}
	if members.len() >= member_cap(&group.kind) {
		return Err(AdminPlayerError::Conflict("That group is full"));
	}
	GroupMembers::insert(group_members::ActiveModel {
		group_id: Set(group_id),
		user_id: Set(player.id),
		role: Set(GroupMemberRole::Member),
		..Default::default()
	})
	.exec_without_returning(db)
	.await?;
	push_for_group(&state, group_id);
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn own_group_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminSetPlayerGroupOwner")
		.summary("Make a player the owner of a group chat")
		.description(
			"Hands the group to the player, who must already be in it. The previous \
			 owner stays as a member. The player and the previous owner must be \
			 ranked below the caller. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn own_group(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, group_id)): Path<(Uuid, i32)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_managed(db, &caller, uuid).await?;
	let group = find_managed_group(db, &caller, group_id).await?;
	if group.owner_id == Some(player.id) {
		return Err(AdminPlayerError::Conflict("The player already owns that group"));
	}
	if player.blacklisted {
		return Err(AdminPlayerError::Conflict("A blacklisted player can't own a group"));
	}
	let previous = match group.owner_id {
		Some(owner_id) => User::find_by_id(owner_id).one(db).await?,
		None => None,
	};
	hand_over(&state, group_id, previous.as_ref(), &player)
		.await
		.map_err(|error| match error {
			GroupError::Database(error) => error.into(),
			GroupError::TargetNotMember => {
				AdminPlayerError::Missing("The player is not in that group")
			}
			_ => AdminPlayerError::Conflict("The group's owner just changed. Try again"),
		})?;
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReferrerRequest {
	/// The Minecraft UUID of who brought the player in.
	player: Uuid,
}

pub(super) fn set_referrer_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminSetPlayerReferrer")
		.summary("Set who referred a player")
		.description(
			"Sets or replaces who brought the player in, moving the invite to them. \
			 Doesn't make the two friends. Everyone involved, a replaced referrer \
			 included, must be ranked below the caller. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn set_referrer(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path(uuid): Path<Uuid>,
	Json(body): Json<ReferrerRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let (player, referrer) = find_managed_pair(db, &caller, uuid, body.player).await?;
	if let Some(current) = FriendReferral::find_by_id(player.id).one(db).await? {
		check_rank(db, &caller, &[current.referrer_id]).await?;
	}
	FriendReferral::insert(friend_referral::ActiveModel {
		referred_id: Set(player.id),
		referrer_id: Set(referrer.id),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(friend_referral::Column::ReferredId)
			.update_column(friend_referral::Column::ReferrerId)
			.to_owned(),
	)
	.exec_without_returning(db)
	.await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn clear_referrer_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRemovePlayerReferrer")
		.summary("Remove who referred a player")
		.description(
			"Forgets who brought the player in and takes the invite back from them. \
			 The player can use a code again while their window is open. Both must be \
			 ranked below the caller. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn clear_referrer(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path(uuid): Path<Uuid>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let player = find_managed(db, &caller, uuid).await?;
	let current = FriendReferral::find_by_id(player.id)
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("Nobody referred the player"))?;
	check_rank(db, &caller, &[current.referrer_id]).await?;
	FriendReferral::delete_by_id(player.id).exec(db).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// An order of the player's, once the caller is known to outrank everyone on it.
async fn find_managed_order(
	db: &impl ConnectionTrait,
	caller: &Caller,
	uuid: Uuid,
	transaction_id: i32,
) -> Result<transaction::Model, AdminPlayerError> {
	let player = find_managed(db, caller, uuid).await?;
	let order = Transaction::find_by_id(transaction_id)
		.filter(purchases_of(player.id))
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("The player has no order with that number"))?;
	let sides: Vec<i32> = order.buyer.into_iter().chain([order.player_id]).collect();
	check_rank(db, caller, &sides).await?;
	Ok(order)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreatorCodeRequest {
	/// An existing creator code, matched regardless of case.
	code: String,
}

pub(super) fn set_creator_code_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminSetOrderCreatorCode")
		.summary("Set the creator code on a player's order")
		.description(
			"Credits one of the player's orders to a creator code, replacing any code \
			 on it. Moves the order and its revenue in the creator's stats, and never \
			 changes what was charged. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn set_creator_code(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, transaction_id)): Path<(Uuid, i32)>,
	Json(body): Json<CreatorCodeRequest>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let order = find_managed_order(db, &caller, uuid, transaction_id).await?;
	let creator = Referral::find_by_id(normalise_code(&body.code))
		.one(db)
		.await?
		.ok_or(AdminPlayerError::Missing("No such creator code"))?;
	let mut order: transaction::ActiveModel = order.into();
	order.referral_code = Set(Some(creator.code));
	order.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn clear_creator_code_doc(op: TransformOperation) -> TransformOperation {
	op.id("adminRemoveOrderCreatorCode")
		.summary("Remove the creator code from a player's order")
		.description(
			"Stops crediting one of the player's orders to a creator code. Never \
			 changes what was charged. Requires `MANAGE_PLAYERS`.",
		)
		.tag("players")
}

#[tracing::instrument(level = "debug", skip(state, caller))]
pub(super) async fn clear_creator_code(
	State(state): State<ApiState>,
	Require(caller, _): ManagePlayers,
	Path((uuid, transaction_id)): Path<(Uuid, i32)>,
) -> Result<StatusCode, AdminPlayerError> {
	let db = &state.database;
	let mut order: transaction::ActiveModel =
		find_managed_order(db, &caller, uuid, transaction_id).await?.into();
	order.referral_code = Set(None);
	order.update(db).await?;
	Ok(StatusCode::NO_CONTENT)
}
