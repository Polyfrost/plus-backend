use chrono::{DateTime, FixedOffset};
use entities::{group_message_reads, prelude::*, user};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Statement};
use serde::Serialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	v0::{
		groups::messages::{notify_loaded, open_chat_members},
		social::settings::load_social_settings_for,
		websocket::{send_to_owner, structs::ClientBoundPacket},
	},
};

#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(super) struct ReadPosition {
	pub(super) player: Uuid,
	/// The newest message they have read.
	pub(super) message_id: i64,
	pub(super) read_at: DateTime<FixedOffset>,
}

/// The other members `player_id` trades read receipts with, or `None` when they
/// don't take part: the setting is off, or they couldn't send a message here.
async fn peers(
	state: &ApiState,
	group_id: i32,
	player_id: i32,
) -> Result<Option<Vec<user::Model>>, DbErr> {
	let Some(mut members) = open_chat_members(state, group_id, player_id).await? else {
		return Ok(None);
	};
	let settings =
		load_social_settings_for(&state.database, members.iter().map(|member| member.id))
			.await?;
	members.retain(|member| {
		settings
			.get(&member.id)
			.is_none_or(|settings| settings.read_receipts)
	});
	let joined = members.len();
	members.retain(|member| member.id != player_id);
	Ok((members.len() < joined).then_some(members))
}

/// Tells the other members how far `player` has read. The position is stored apart
/// from the unread marker, which delegates move too and which keeps moving while
/// read receipts are off.
pub(super) async fn send_receipt(
	state: &ApiState,
	group_id: i32,
	player: &user::Model,
	message_id: i64,
) -> Result<(), DbErr> {
	let Some(peers) = peers(state, group_id, player.id).await? else {
		return Ok(());
	};
	let moved = state
		.database
		.query_one(Statement::from_sql_and_values(
			state.database.get_database_backend(),
			"UPDATE group_message_reads SET receipt_message_id = $3, receipt_at = now() WHERE \
			 group_id = $1 AND user_id = $2 AND COALESCE(receipt_message_id, 0) < $3 \
			 RETURNING receipt_at",
			[group_id.into(), player.id.into(), message_id.into()],
		))
		.await?;
	if let Some(moved) = moved {
		let read_at = moved.try_get::<DateTime<FixedOffset>>("", "receipt_at")?;
		for peer in peers {
			send_to_owner(state, peer.minecraft_uuid, || {
				ClientBoundPacket::GroupReadChanged {
					group_id,
					player: player.minecraft_uuid,
					message_id,
					read_at,
				}
			})
			.await;
		}
	}
	Ok(())
}

pub(super) async fn load_reads(
	state: &ApiState,
	group_id: i32,
	player_id: i32,
) -> Result<Vec<ReadPosition>, DbErr> {
	let peers = peers(state, group_id, player_id).await?.unwrap_or_default();
	if peers.is_empty() {
		return Ok(Vec::new());
	}
	let rows = GroupMessageReads::find()
		.filter(group_message_reads::Column::GroupId.eq(group_id))
		.filter(group_message_reads::Column::ReceiptMessageId.is_not_null())
		.all(&state.database)
		.await?;
	Ok(rows
		.into_iter()
		.filter_map(|row| {
			Some(ReadPosition {
				player: peers
					.iter()
					.find(|peer| peer.id == row.user_id)?
					.minecraft_uuid,
				message_id: row.receipt_message_id?,
				read_at: row.receipt_at?,
			})
		})
		.collect())
}

/// Passes on that `player` is typing. Does nothing where they couldn't send a
/// message, or when they say so too often.
pub(crate) async fn announce_typing(
	state: &ApiState,
	group_id: i32,
	player: &user::Model,
) -> Result<(), DbErr> {
	if state.typing_limit.check(player.id).await.is_some() {
		return Ok(());
	}
	let Some(members) = open_chat_members(state, group_id, player.id).await? else {
		return Ok(());
	};
	notify_loaded(state, &members, Some(player.id), || {
		ClientBoundPacket::GroupTyping {
			group_id,
			player: player.minecraft_uuid,
		}
	})
	.await
}
