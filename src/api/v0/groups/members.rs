use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, patch_with, post_with, put_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use entities::{
	group_members, groups,
	prelude::*,
	sea_orm_active_enums::{GroupKind, GroupMemberRole},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveEnum, ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, QueryFilter, Set,
	TransactionTrait, sea_query::Expr,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::groups::{
		GroupError, OwnPlayer, RefusedAdd, announce_member_left, check_group_name,
		find_user_by_uuid, is_special, load_group, member_cap, member_ids,
		messages::{notify_members, notify_other_members},
		require_membership, unread::push_for_group,
	},
	v0::social::{group_adds_refused, is_blocked_either_way},
	v0::websocket::structs::ClientBoundPacket,
};

const MAX_GROUP_NAME_LENGTH: usize = 64;

#[derive(Debug, Deserialize, JsonSchema)]
struct RenameGroupRequest {
	name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OwnerRequest {
	player: Uuid,
}

fn rename_doc(op: TransformOperation) -> TransformOperation {
	op.id("renameGroup")
		.summary("Rename a group chat")
		.description(
			"Only the group owner may rename the group. Not applicable to DMs or the \
			 Special Chat group. Other members receive a `GroupRenamed` event.",
		)
		.tag("groups")
}

fn add_doc(op: TransformOperation) -> TransformOperation {
	op.id("addGroupMember")
		.summary("Add a member to a group chat")
		.description(
			"Only the group owner may add members. Not applicable to DMs. Returns 403 \
			 `group_adds_closed` when the player's `group_adds_from` setting doesn't \
			 allow the owner to add them. Every member, the added player included, gets \
			 `GroupUnreadChanged` for the group.",
		)
		.tag("groups")
}

fn owner_doc(op: TransformOperation) -> TransformOperation {
	op.id("setGroupOwner")
		.summary("Make another member the group owner")
		.description(
			"Owner only, group chats only. The caller stays in the group as a member. \
			 Returns 409 `not_member` when the player is no longer in the group, and 409 \
			 `account_unavailable` when their account is banned. Members get \
			 `GroupOwnerChanged`.",
		)
		.tag("groups")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("removeGroupMember")
		.summary("Remove a member from a group chat, or leave it")
		.description(
			"The group owner may remove any member; any member may remove \
			 themself (leave). Not applicable to DMs. When the owner leaves or is \
			 removed, the member who joined first becomes the owner and members get \
			 `GroupOwnerChanged`. When anyone else leaves or is removed, members get \
			 `GroupMemberLeft`, with `removed_by` set when the owner removed them. The \
			 player who left or was removed always gets `GroupMemberLeft` on their own \
			 connections.",
		)
		.tag("groups")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}/members/{player}", post_with(self::add, self::add_doc))
		.api_route(
			"/{id}/members/{player}",
			delete_with(self::remove, self::remove_doc),
		)
}

pub(super) fn v1_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/{id}", patch_with(self::rename, self::rename_doc))
		.api_route("/{id}/owner", put_with(self::set_owner, self::owner_doc))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn rename(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<i32>,
	Json(body): Json<RenameGroupRequest>,
) -> Result<StatusCode, GroupError> {
	let name = body.name.trim();
	if name.is_empty() || name.chars().count() > MAX_GROUP_NAME_LENGTH {
		return Err(GroupError::InvalidName);
	}
	check_group_name(&state, name)?;

	require_membership(&state, id, player.id).await?;
	let group = load_group(&state, id).await?;
	if group.kind == GroupKind::Dm {
		return Err(GroupError::DmImmutable);
	}
	if is_special(&group) {
		return Err(GroupError::SpecialChatImmutable);
	}
	if group.owner_id != Some(player.id) {
		return Err(GroupError::NotOwner);
	}

	let mut active: groups::ActiveModel = group.into();
	active.name = Set(Some(name.to_string()));
	active.update(&state.database).await?;

	notify_other_members(&state, id, player.id, || ClientBoundPacket::GroupRenamed {
		group_id: id,
		name: name.to_string(),
	})
	.await?;

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn add(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path((id, target)): Path<(i32, Uuid)>,
) -> Result<StatusCode, GroupError> {
	let group = load_group(&state, id).await?;
	if group.kind == GroupKind::Dm {
		return Err(GroupError::DmImmutable);
	}
	if group.kind == GroupKind::Party {
		return Err(GroupError::PartyManaged);
	}
	if group.owner_id != Some(player.id) {
		return Err(GroupError::NotOwner);
	}

	let target = find_user_by_uuid(&state, target).await?;
	if is_blocked_either_way(&state, player.id, target.id).await? {
		return Err(GroupError::Blocked);
	}

	let existing_members = member_ids(&state, id).await?;
	if existing_members.contains(&target.id) {
		return Err(GroupError::AlreadyMember);
	}
	if existing_members.len() >= member_cap(&group.kind) {
		return Err(GroupError::GroupFull);
	}
	if let Some(setting) = group_adds_refused(&state, player.id, target.id).await? {
		return Err(GroupError::GroupAddsClosed(RefusedAdd::new(&target, setting)));
	}

	GroupMembers::insert(group_members::ActiveModel {
		group_id: Set(id),
		user_id: Set(target.id),
		role: Set(GroupMemberRole::Member),
		joined_at: ActiveValue::NotSet,
		added_by: Set(Some(player.id)),
		muted_until: ActiveValue::NotSet,
	})
	.exec_without_returning(&state.database)
	.await?;
	push_for_group(&state, id);

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn remove(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path((id, target)): Path<(i32, Uuid)>,
) -> Result<StatusCode, GroupError> {
	let group = load_group(&state, id).await?;
	if group.kind == GroupKind::Dm {
		return Err(GroupError::DmImmutable);
	}
	if group.kind == GroupKind::Party {
		return Err(GroupError::PartyManaged);
	}
	if is_special(&group) {
		return Err(GroupError::SpecialChatImmutable);
	}

	let target = find_user_by_uuid(&state, target).await?;
	let is_self = target.id == player.id;
	if !is_self && group.owner_id != Some(player.id) {
		return Err(GroupError::NotOwner);
	}
	if !is_self {
		require_membership(&state, id, player.id).await?;
	}

	let result = GroupMembers::delete_many()
		.filter(group_members::Column::GroupId.eq(id))
		.filter(group_members::Column::UserId.eq(target.id))
		.exec(&state.database)
		.await?;

	if result.rows_affected == 0 {
		return Err(GroupError::NotAMember);
	}
	let removed_by = (!is_self).then_some(player.minecraft_uuid);
	let was_owner = group.owner_id == Some(target.id);
	announce_member_left(&state, id, target.minecraft_uuid, removed_by, was_owner).await?;

	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn set_owner(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<i32>,
	Json(body): Json<OwnerRequest>,
) -> Result<StatusCode, GroupError> {
	if state.group_change_limit.check(player.id).await.is_some() {
		return Err(GroupError::TooManyChanges);
	}
	let group = load_group(&state, id).await?;
	if group.kind == GroupKind::Dm {
		return Err(GroupError::DmImmutable);
	}
	if group.kind == GroupKind::Party {
		return Err(GroupError::PartyManaged);
	}
	if group.kind != GroupKind::Group || group.owner_id != Some(player.id) {
		return Err(GroupError::NotOwner);
	}
	let target = find_user_by_uuid(&state, body.player).await?;
	if target.id == player.id {
		return Err(GroupError::SelfTarget);
	}
	if target.blacklisted {
		return Err(GroupError::OwnerUnavailable);
	}

	hand_over(&state, id, Some(&player), &target).await?;

	Ok(StatusCode::NO_CONTENT)
}

/// Fails with `NotOwner` when `previous` no longer owns the group.
pub(crate) async fn hand_over(
	state: &ApiState,
	group_id: i32,
	previous: Option<&user::Model>,
	target: &user::Model,
) -> Result<(), GroupError> {
	let txn = state.database.begin().await?;
	let changed = Groups::update_many()
		.col_expr(groups::Column::OwnerId, Expr::value(target.id))
		.filter(groups::Column::Id.eq(group_id))
		.filter(match previous {
			Some(previous) => groups::Column::OwnerId.eq(previous.id),
			None => groups::Column::OwnerId.is_null(),
		})
		.exec(&txn)
		.await?;
	if changed.rows_affected == 0 {
		return Err(GroupError::NotOwner);
	}
	let promoted = GroupMembers::update_many()
		.col_expr(group_members::Column::Role, GroupMemberRole::Owner.as_enum())
		.filter(group_members::Column::GroupId.eq(group_id))
		.filter(group_members::Column::UserId.eq(target.id))
		.exec(&txn)
		.await?;
	if promoted.rows_affected == 0 {
		return Err(GroupError::TargetNotMember);
	}
	if let Some(previous) = previous {
		GroupMembers::update_many()
			.col_expr(group_members::Column::Role, GroupMemberRole::Member.as_enum())
			.filter(group_members::Column::GroupId.eq(group_id))
			.filter(group_members::Column::UserId.eq(previous.id))
			.exec(&txn)
			.await?;
	}
	txn.commit().await?;

	notify_members(state, group_id, None, || ClientBoundPacket::GroupOwnerChanged {
		group_id,
		owner: target.minecraft_uuid,
		previous: previous.map(|previous| previous.minecraft_uuid),
	})
	.await?;
	Ok(())
}
