use std::{
	collections::{HashMap, HashSet},
	sync::{Mutex as StdMutex, MutexGuard, PoisonError},
	time::{Duration as StdDuration, Instant},
};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, FixedOffset, SubsecRound as _, Utc};
use entities::{
	call_members, calls, groups,
	prelude::*,
	sea_orm_active_enums::{CallMemberState, GroupKind, PlayerStatus},
	user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait,
	IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait,
	sea_query::{IntoCondition, OnConflict, extension::postgres::PgFunc},
};
use serde::{Deserialize, Serialize};
use tokio::{
	sync::Mutex,
	time::{MissedTickBehavior, interval},
};
use tracing::warn;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		state::{ClientFeature, RealtimeConnection},
		v0::{
			groups::{
				GroupError, OwnPlayer, create::blocked_among, is_special, load_group,
				load_members, require_membership,
			},
			social::friend_ids,
			websocket::{send_to_owners_with, structs::ClientBoundPacket},
		},
		v1::party::{leave_voice_room, models::VoiceProviderId},
	},
	database::author_uuid,
};

const RING_TIME: Duration = Duration::seconds(30);
/// How long someone whose last connection closed keeps their place in a call.
const RECONNECT_GRACE: StdDuration = StdDuration::from_secs(30);
const SWEEP_INTERVAL: StdDuration = StdDuration::from_secs(1);
const MAX_JOINED: usize = 8;
const RECENT_CALLS: u64 = 50;
const KEPT: Duration = Duration::days(90);
const UNANSWERED_LIMIT: i64 = 3;
const UNANSWERED_WINDOW: Duration = Duration::minutes(5);

type Time = DateTime<FixedOffset>;

#[derive(thiserror::Error, Debug)]
pub enum CallError {
	#[error("Calls are off right now.")]
	Off,
	#[error("Your account or this version of PolyPlus can't use calls.")]
	NotAllowed,
	#[error("You can't call in this chat.")]
	WrongChat,
	#[error("None of your friends in this chat can be called.")]
	Nobody,
	#[error("That call isn't available anymore.")]
	Missing,
	#[error("You're not in this call.")]
	NotJoined,
	#[error("This call is over.")]
	Over,
	#[error("This call is full.")]
	Full,
	#[error("You're calling too quickly. Try again in a minute.")]
	TooFast,
	#[error("They didn't answer. Try again in a few minutes.")]
	Unanswered,
}

impl IntoResponse for CallError {
	fn into_response(self) -> Response {
		let (status, code) = match self {
			Self::Off => (StatusCode::FORBIDDEN, "calls_off"),
			Self::NotAllowed => (StatusCode::FORBIDDEN, "calls_not_allowed"),
			Self::WrongChat => (StatusCode::CONFLICT, "call_wrong_chat"),
			Self::Nobody => (StatusCode::CONFLICT, "call_nobody"),
			Self::Missing => (StatusCode::NOT_FOUND, "call_missing"),
			Self::NotJoined => (StatusCode::FORBIDDEN, "call_not_joined"),
			Self::Over => (StatusCode::CONFLICT, "call_over"),
			Self::Full => (StatusCode::CONFLICT, "call_full"),
			Self::TooFast => (StatusCode::TOO_MANY_REQUESTS, "call_rate"),
			Self::Unanswered => (StatusCode::TOO_MANY_REQUESTS, "call_unanswered"),
		};
		let body = serde_json::json!({ "error": code, "message": self.to_string() });
		(status, Json(body)).into_response()
	}
}

#[derive(Debug, Default)]
pub(in crate::api) struct CallRuntime {
	/// Held for every change to a call, so changes and their packets happen in one order.
	/// shortcut: one lock for all calls, split it by chat and player when starts wait on it.
	changes: Mutex<()>,
	/// When each player's last connection that can hold a call closed.
	gone: StdMutex<HashMap<Uuid, Instant>>,
}

impl CallRuntime {
	pub(super) fn gone(&self) -> MutexGuard<'_, HashMap<Uuid, Instant>> {
		self.gone.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Call {
	id: Uuid,
	group_id: i32,
	starter: Uuid,
	members: Vec<CallMember>,
	/// Only true for a call in a DM.
	video_allowed: bool,
	/// The provider to get credentials from, for the room `call:<id>`.
	voice_provider: VoiceProviderId,
	created_at: Time,
	/// When a second person joined. Null until then.
	started_at: Option<Time>,
	/// Null while the call is live.
	ended_at: Option<Time>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
struct CallMember {
	player: Uuid,
	/// `missed` also covers people who were offline or Busy.
	state: CallMemberState,
	joined_at: Option<Time>,
	left_at: Option<Time>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RecentCalls {
	/// Whether calls work right now. Without it, don't show a call button.
	calls_enabled: bool,
	/// Newest first, up to 50.
	calls: Vec<RecentCall>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct RecentCall {
	#[serde(flatten)]
	call: Call,
	/// Whether the caller of this route didn't answer it.
	missed: bool,
	/// From the second person joining to the end. Null when that didn't happen (yet).
	duration_secs: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CallPeer {
	player: Uuid,
	eos_product_user_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StartRequest {
	group_id: i32,
}

fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startCall")
		.summary("Call the people in a chat")
		.description(
			"A DM is a 1-to-1 call, a group chat a group call. Rings the caller's friends in \
			 the chat for 30 seconds (`CallRinging`) and returns 201. A chat has one live \
			 call: when there already is one, this joins it and returns 200. Leaves the call \
			 the player was in. Nothing tells the caller whether someone is offline, Busy or \
			 not answering. Needs an open websocket with the `calls` feature. Errors: 403 \
			 `calls_off`, 403 `calls_not_allowed` without that websocket, 409 `unavailable` \
			 in a DM without a friend to call, 409 `call_wrong_chat` in party, support and \
			 Special Chats, 409 `call_nobody` in a group without a friend to call, 409 \
			 `call_full` with 8 people in it, 429 `call_rate` over 6 per minute, 429 \
			 `call_unanswered` in a DM after 3 unanswered calls in 5 minutes.",
		)
		.tag("calls")
}

fn accept_doc(op: TransformOperation) -> TransformOperation {
	op.id("acceptCall")
		.summary("Join a call")
		.description(
			"Works for everyone who was rung or left, as long as the call is live. Leaves \
			 the call the player was in. Everyone in the call hears it as `CallUpdated`, \
			 which also stops the ringing on the player's other devices. Errors: 409 \
			 `call_over`, `call_full`, or `unavailable` with someone in the call who \
			 blocked the player or is blocked by them, 404 `call_missing`, 403 `calls_off`, \
			 403 `calls_not_allowed`.",
		)
		.tag("calls")
}

fn decline_doc(op: TransformOperation) -> TransformOperation {
	op.id("declineCall")
		.summary("Decline a call")
		.description(
			"Stops the ringing on every device. Changes nothing when the player isn't being \
			 rung anymore. Errors: 404 `call_missing`.",
		)
		.tag("calls")
}

fn leave_doc(op: TransformOperation) -> TransformOperation {
	op.id("leaveCall")
		.summary("Leave a call")
		.description(
			"The call ends when fewer than two people are in it and nobody is being rung, \
			 or when nobody is in it. Changes nothing when the player isn't in it anymore. \
			 Errors: 404 `call_missing`.",
		)
		.tag("calls")
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getCall")
		.summary("Get a call")
		.description(
			"For everyone who was rung or in it, also after it ended. 404 `call_missing` \
			 for everyone else.",
		)
		.tag("calls")
}

fn recent_doc(op: TransformOperation) -> TransformOperation {
	op.id("listRecentCalls")
		.summary("List your recent calls")
		.description(
			"The newest 50 the player was rung for or in, also the live one. Calls are kept \
			 for 90 days. `calls_enabled` tells whether calls work now \
			 (`chat.calls_enabled`).",
		)
		.tag("calls")
}

fn peers_doc(op: TransformOperation) -> TransformOperation {
	op.id("listCallPeers")
		.summary("List the EOS product user ids in a call")
		.description(
			"For checking who a peer-to-peer connection comes from. Only for people who are \
			 `joined`, and only while the call is live. Lists the joined people whose \
			 id Epic confirmed. Errors: 403 `call_not_joined`, 409 `call_over`, 404 \
			 `call_missing`, 403 `calls_off`.",
		)
		.tag("calls")
}

pub(crate) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/", post_with(self::start, self::start_doc))
		.api_route("/recent", get_with(self::recent, self::recent_doc))
		.api_route("/{id}", get_with(self::view, self::view_doc))
		.api_route("/{id}/accept", post_with(self::accept, self::accept_doc))
		.api_route("/{id}/decline", post_with(self::decline, self::decline_doc))
		.api_route("/{id}/leave", post_with(self::leave, self::leave_doc))
		.api_route("/{id}/peers", get_with(self::peers, self::peers_doc))
}

/// A call with everyone who was rung for it or in it.
#[derive(Debug, Clone, PartialEq)]
struct Rows {
	call: calls::Model,
	members: Vec<call_members::Model>,
}

/// What Postgres can store, so a packet and a later read show the same time.
pub(super) fn now() -> Time {
	Utc::now().trunc_subsecs(6).fixed_offset()
}

fn is_present(state: CallMemberState) -> bool {
	matches!(state, CallMemberState::Ringing | CallMemberState::Joined)
}

impl Rows {
	fn state_of(&self, player: i32) -> Option<CallMemberState> {
		self.members
			.iter()
			.find(|member| member.player_id == player)
			.map(|member| member.state)
	}

	fn ids(&self, state: CallMemberState) -> impl Iterator<Item = i32> {
		self.members
			.iter()
			.filter(move |member| member.state == state)
			.map(|member| member.player_id)
	}

	fn is_live(&self) -> bool {
		self.call.ended_at.is_none()
	}

	fn join(&mut self, player: i32, now: Time) {
		let joined = call_members::Model {
			call_id: self.call.id,
			player_id: player,
			state: CallMemberState::Joined,
			joined_at: Some(now),
			left_at: None,
		};
		match self
			.members
			.iter_mut()
			.find(|member| member.player_id == player)
		{
			Some(member) => *member = joined,
			None => self.members.push(joined),
		}
		if self.ids(CallMemberState::Joined).count() >= 2 {
			self.call.started_at.get_or_insert(now);
		}
	}

	fn drop_out(&mut self, player: i32, now: Time) {
		for member in &mut self.members {
			if member.player_id == player {
				drop_member(member, now);
			}
		}
		self.settle(now);
	}

	fn decline(&mut self, player: i32, now: Time) {
		for member in &mut self.members {
			if member.player_id == player && member.state == CallMemberState::Ringing {
				member.state = CallMemberState::Declined;
			}
		}
		self.settle(now);
	}

	fn end(&mut self, at: Time) {
		for member in &mut self.members {
			drop_member(member, at);
		}
		self.call.ended_at = Some(at);
	}

	/// Brings the call up to `now`: ringing that ran out, and whether it's over.
	fn settle(&mut self, now: Time) {
		if !self.is_live() {
			return;
		}
		let ring_end = self.call.created_at + RING_TIME;
		let mut over_since = now;
		if now >= ring_end && self.ids(CallMemberState::Ringing).next().is_some() {
			for member in &mut self.members {
				if member.state == CallMemberState::Ringing {
					member.state = CallMemberState::Missed;
				}
			}
			over_since = ring_end;
		}
		let ringing = self.ids(CallMemberState::Ringing).next().is_some();
		match self.ids(CallMemberState::Joined).count() {
			0 => self.end(over_since),
			1 if !ringing => self.end(over_since),
			_ => {}
		}
	}

	fn settled(mut self, now: Time) -> Self {
		self.settle(now);
		self
	}
}

fn drop_member(member: &mut call_members::Model, at: Time) {
	match member.state {
		CallMemberState::Ringing => member.state = CallMemberState::Missed,
		CallMemberState::Joined => {
			member.state = CallMemberState::Left;
			member.left_at = Some(at);
		}
		CallMemberState::Declined | CallMemberState::Missed | CallMemberState::Left => {}
	}
}

/// Newest first.
async fn load(
	db: &impl ConnectionTrait,
	which: impl IntoCondition,
) -> Result<Vec<Rows>, DbErr> {
	Ok(Calls::find()
		.filter(which)
		.order_by_desc(calls::Column::Id)
		.order_by_asc(call_members::Column::PlayerId)
		.find_with_related(CallMembers)
		.all(db)
		.await?
		.into_iter()
		.map(|(call, members)| Rows { call, members })
		.collect())
}

/// The call, for someone who has a part in it.
async fn load_own(state: &ApiState, id: Uuid, player: i32) -> Result<Rows, GroupError> {
	Ok(load(&state.database, calls::Column::Id.eq(id))
		.await?
		.pop()
		.filter(|rows| rows.state_of(player).is_some())
		.ok_or(CallError::Missing)?)
}

/// The live calls this player is in or being rung for.
async fn load_present(state: &ApiState, player: i32) -> Result<Vec<Rows>, DbErr> {
	let ids = CallMembers::find()
		.select_only()
		.column(call_members::Column::CallId)
		.filter(call_members::Column::PlayerId.eq(player))
		.filter(
			call_members::Column::State
				.is_in([CallMemberState::Ringing, CallMemberState::Joined]),
		)
		.into_tuple::<Uuid>()
		.all(&state.database)
		.await?;
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	load(
		&state.database,
		Condition::all()
			.add(calls::Column::Id.into_expr().eq(PgFunc::any(ids)))
			.add(calls::Column::EndedAt.is_null()),
	)
	.await
}

async fn load_users(
	db: &impl ConnectionTrait,
	calls: &[Rows],
) -> Result<HashMap<i32, user::Model>, DbErr> {
	let ids = calls
		.iter()
		.flat_map(|rows| {
			let members = rows.members.iter().map(|member| member.player_id);
			members.chain(rows.call.starter_id)
		})
		.collect::<Vec<_>>();
	Ok(User::find()
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(ids)))
		.all(db)
		.await?
		.into_iter()
		.map(|user| (user.id, user))
		.collect())
}

async fn load_dms(
	db: &impl ConnectionTrait,
	calls: &[Rows],
) -> Result<HashSet<i32>, DbErr> {
	let ids = calls
		.iter()
		.map(|rows| rows.call.group_id)
		.collect::<Vec<_>>();
	Ok(Groups::find()
		.filter(groups::Column::Id.into_expr().eq(PgFunc::any(ids)))
		.filter(groups::Column::Kind.eq(GroupKind::Dm))
		.all(db)
		.await?
		.into_iter()
		.map(|group| group.id)
		.collect())
}

fn show(
	state: &ApiState,
	rows: &Rows,
	users: &HashMap<i32, user::Model>,
	dms: &HashSet<i32>,
) -> Call {
	let uuid = |id: i32| users.get(&id).map(author_uuid).unwrap_or_default();
	Call {
		id: rows.call.id,
		group_id: rows.call.group_id,
		starter: rows.call.starter_id.map(uuid).unwrap_or_default(),
		members: rows
			.members
			.iter()
			.map(|member| CallMember {
				player: uuid(member.player_id),
				state: member.state,
				joined_at: member.joined_at,
				left_at: member.left_at,
			})
			.collect(),
		video_allowed: dms.contains(&rows.call.group_id),
		voice_provider: voice_provider(state),
		created_at: rows.call.created_at,
		started_at: rows.call.started_at,
		ended_at: rows.call.ended_at,
	}
}

async fn show_all(state: &ApiState, calls: &[Rows]) -> Result<Vec<Call>, DbErr> {
	if calls.is_empty() {
		return Ok(Vec::new());
	}
	let users = load_users(&state.database, calls).await?;
	let dms = load_dms(&state.database, calls).await?;
	Ok(calls
		.iter()
		.map(|rows| show(state, rows, &users, &dms))
		.collect())
}

async fn show_one(state: &ApiState, rows: Rows) -> Result<Json<Call>, GroupError> {
	let call = show_all(state, &[rows]).await?.pop();
	Ok(Json(call.ok_or(CallError::Missing)?))
}

pub(in crate::api) fn voice_provider(state: &ApiState) -> VoiceProviderId {
	if state.eos.is_some() {
		VoiceProviderId::EosRtc
	} else {
		VoiceProviderId::EosP2p
	}
}

pub(in crate::api) fn room_name(call: Uuid) -> String {
	format!("c{}", call.simple())
}

fn require_enabled(state: &ApiState) -> Result<(), CallError> {
	if state.settings.get().chat.calls_enabled {
		Ok(())
	} else {
		Err(CallError::Off)
	}
}

/// Whether one of the player's own clients can hold a call. The server can't see
/// Minecraft's parental controls, so a client whose account may not chat leaves out the
/// `calls` feature.
async fn can_hold_calls(state: &ApiState, player: Uuid) -> bool {
	has_client(state, player, ClientFeature::Calls).await
}

pub(super) async fn has_client(
	state: &ApiState,
	player: Uuid,
	feature: ClientFeature,
) -> bool {
	let connections_by_owner = state.realtime.connections_by_owner.read().await;
	let connections = state.realtime.connections.read().await;
	connections_by_owner
		.get(&player)
		.into_iter()
		.flatten()
		.filter_map(|id| connections.get(id))
		.any(|connection| connection.supports(feature))
}

async fn require_allowed(
	state: &ApiState,
	player: &user::Model,
) -> Result<(), CallError> {
	require_enabled(state)?;
	if can_hold_calls(state, player.minecraft_uuid).await {
		Ok(())
	} else {
		Err(CallError::NotAllowed)
	}
}

struct Change {
	/// None for a new call.
	before: Option<Rows>,
	after: Rows,
}

impl Change {
	fn state_before(&self, player: i32) -> Option<CallMemberState> {
		self.before.as_ref().and_then(|rows| rows.state_of(player))
	}

	async fn save(&self, db: &impl ConnectionTrait) -> Result<(), DbErr> {
		let call = self.after.call.clone().into_active_model().reset_all();
		match &self.before {
			None => {
				call.insert(db).await?;
			}
			Some(before) if before.call != self.after.call => {
				call.update(db).await?;
			}
			Some(_) => {}
		}
		let saved = self
			.before
			.as_ref()
			.map_or(&[][..], |before| &before.members);
		for member in &self.after.members {
			if saved.contains(member) {
				continue;
			}
			CallMembers::insert(member.clone().into_active_model().reset_all())
				.on_conflict(
					OnConflict::columns([
						call_members::Column::CallId,
						call_members::Column::PlayerId,
					])
					.update_columns([
						call_members::Column::State,
						call_members::Column::JoinedAt,
						call_members::Column::LeftAt,
					])
					.to_owned(),
				)
				.exec_without_returning(db)
				.await?;
		}
		Ok(())
	}

	/// Tells everyone who is in the call, was asked to join or just stopped being so. People
	/// a new call rings hear `CallRinging` instead.
	async fn announce(
		&self,
		state: &ApiState,
		call: &Call,
		users: &HashMap<i32, user::Model>,
	) {
		let mut listeners = Vec::new();
		for member in &self.after.members {
			let Some(user) = users.get(&member.player_id) else {
				continue;
			};
			let before = self.state_before(member.player_id);
			let present = is_present(member.state) || before.is_some_and(is_present);
			let rung = self.before.is_none() && member.state == CallMemberState::Ringing;
			if present && !rung {
				listeners.push(user.minecraft_uuid);
			}
			if before == Some(CallMemberState::Joined)
				&& member.state != CallMemberState::Joined
			{
				leave_voice_room(state, room_name(call.id), user);
			}
		}
		send_to_owners_with(state, &listeners, ClientFeature::Calls, || {
			ClientBoundPacket::CallUpdated { call: call.clone() }
		})
		.await;
	}
}

/// Saves the changes together, then tells the people in those calls. Needs the lock.
async fn commit(state: &ApiState, changes: &[Change]) -> Result<Vec<Call>, DbErr> {
	let after = changes
		.iter()
		.map(|change| change.after.clone())
		.collect::<Vec<_>>();
	let users = load_users(&state.database, &after).await?;
	let dms = load_dms(&state.database, &after).await?;

	let txn = state.database.begin().await?;
	for change in changes {
		change.save(&txn).await?;
	}
	txn.commit().await?;

	let mut calls = Vec::new();
	for change in changes {
		let call = show(state, &change.after, &users, &dms);
		change.announce(state, &call, &users).await;
		calls.push(call);
	}
	Ok(calls)
}

/// Changes one call. Needs the lock.
async fn change(
	state: &ApiState,
	before: Rows,
	apply: impl FnOnce(&mut Rows),
) -> Result<Rows, DbErr> {
	let mut after = before.clone();
	apply(&mut after);
	if after != before {
		let changes = [Change {
			before: Some(before),
			after: after.clone(),
		}];
		commit(state, &changes).await?;
	}
	Ok(after)
}

/// Brings a call up to date. Needs the lock.
async fn catch_up(state: &ApiState, rows: Rows) -> Result<Rows, DbErr> {
	change(state, rows, |rows| rows.settle(now())).await
}

/// Puts the player in the call, out of the one they were in. Needs the lock.
async fn enter(
	state: &ApiState,
	player: &user::Model,
	rows: Rows,
) -> Result<Rows, GroupError> {
	if rows.state_of(player.id) == Some(CallMemberState::Joined) {
		return Ok(rows);
	}
	let joined = rows.ids(CallMemberState::Joined).collect::<Vec<_>>();
	if joined.len() >= MAX_JOINED {
		return Err(CallError::Full.into());
	}
	if !blocked_among(&state.database, player.id, joined)
		.await?
		.is_empty()
	{
		return Err(GroupError::Blocked);
	}
	let mut after = rows.clone();
	after.join(player.id, now());
	let entered = after.clone();
	switch(
		state,
		player,
		Change {
			before: Some(rows),
			after,
		},
	)
	.await?;
	Ok(entered)
}

/// Saves a change that puts the player in a call, and takes them out of any other one.
async fn switch(
	state: &ApiState,
	player: &user::Model,
	entered: Change,
) -> Result<Option<Call>, DbErr> {
	let mut changes = Vec::new();
	for before in load_present(state, player.id).await? {
		if before.state_of(player.id) != Some(CallMemberState::Joined) {
			continue;
		}
		let mut after = before.clone();
		after.drop_out(player.id, now());
		changes.push(Change {
			before: Some(before),
			after,
		});
	}
	changes.push(entered);
	Ok(commit(state, &changes).await?.pop())
}

/// The members this player may call.
async fn callable(
	state: &ApiState,
	player: &user::Model,
	members: Vec<user::Model>,
) -> Result<Vec<user::Model>, DbErr> {
	let friends = friend_ids(&state.database, player.id).await?;
	let ids = members.iter().map(|member| member.id).collect();
	let blocked = blocked_among(&state.database, player.id, ids).await?;
	Ok(members
		.into_iter()
		.filter(|member| friends.contains(&member.id) && !blocked.contains(&member.id))
		.filter(|member| !member.blacklisted && member.erased_at.is_none())
		.collect())
}

/// The players who didn't pick up any of the last few calls from this one.
async fn unanswered_by(state: &ApiState, starter: i32) -> Result<HashSet<i32>, DbErr> {
	state
		.database
		.query_all(Statement::from_sql_and_values(
			state.database.get_database_backend(),
			"SELECT player_id FROM (
				SELECT member.player_id, member.joined_at, row_number() OVER (
					PARTITION BY member.player_id ORDER BY member.call_id DESC
				) AS nth
				FROM call_members member JOIN calls call ON call.id = member.call_id
				WHERE call.starter_id = $1 AND call.created_at > $2
			) latest
			WHERE nth <= $3
			GROUP BY player_id HAVING count(*) = $3 AND count(joined_at) = 0",
			[
				starter.into(),
				(now() - UNANSWERED_WINDOW).into(),
				UNANSWERED_LIMIT.into(),
			],
		))
		.await?
		.into_iter()
		.map(|row| row.try_get("", "player_id"))
		.collect()
}

pub(super) async fn is_busy(state: &ApiState, player: Uuid) -> bool {
	state
		.realtime
		.player_runtime
		.read()
		.await
		.get(&player)
		.is_some_and(|runtime| runtime.status_override == Some(PlayerStatus::Busy))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn start(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Json(body): Json<StartRequest>,
) -> Result<(StatusCode, Json<Call>), GroupError> {
	require_allowed(&state, &player).await?;
	if state.call_start_limit.check(player.id).await.is_some() {
		return Err(CallError::TooFast.into());
	}

	let _changes = state.calls.changes.lock().await;
	let group = load_group(&state, body.group_id).await?;
	require_membership(&state, group.id, player.id).await?;
	let is_dm = group.kind == GroupKind::Dm;
	if !is_dm && (group.kind != GroupKind::Group || is_special(&group)) {
		return Err(CallError::WrongChat.into());
	}
	let members = load_members(&state.database, group.id).await?;
	let callable = callable(&state, &player, members).await?;
	if is_dm && callable.is_empty() {
		return Err(GroupError::Blocked);
	}

	let live = Condition::all()
		.add(calls::Column::GroupId.eq(group.id))
		.add(calls::Column::EndedAt.is_null());
	if let Some(rows) = load(&state.database, live).await?.pop() {
		let rows = catch_up(&state, rows).await?;
		if rows.is_live() {
			let rows = enter(&state, &player, rows).await?;
			return Ok((StatusCode::OK, show_one(&state, rows).await?));
		}
	}

	if callable.is_empty() {
		return Err(CallError::Nobody.into());
	}
	let unanswered = unanswered_by(&state, player.id).await?;
	if is_dm
		&& callable
			.iter()
			.any(|member| unanswered.contains(&member.id))
	{
		return Err(CallError::Unanswered.into());
	}

	let now = now();
	let id = Uuid::now_v7();
	let mut rows = Rows {
		call: calls::Model {
			id,
			group_id: group.id,
			starter_id: Some(player.id),
			created_at: now,
			started_at: None,
			ended_at: None,
		},
		members: callable
			.iter()
			.map(|member| call_members::Model {
				call_id: id,
				player_id: member.id,
				state: CallMemberState::Ringing,
				joined_at: None,
				left_at: None,
			})
			.collect(),
	};
	rows.join(player.id, now);
	let call = switch(
		&state,
		&player,
		Change {
			before: None,
			after: rows,
		},
	)
	.await?
	.ok_or(CallError::Missing)?;

	let mut rung = Vec::new();
	for member in &callable {
		if !unanswered.contains(&member.id)
			&& !is_busy(&state, member.minecraft_uuid).await
		{
			rung.push(member.minecraft_uuid);
		}
	}
	send_to_owners_with(&state, &rung, ClientFeature::Calls, || {
		ClientBoundPacket::CallRinging { call: call.clone() }
	})
	.await;
	Ok((StatusCode::CREATED, Json(call)))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn accept(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Call>, GroupError> {
	require_allowed(&state, &player).await?;
	let _changes = state.calls.changes.lock().await;
	let rows = load_own(&state, id, player.id).await?;
	let rows = catch_up(&state, rows).await?;
	if !rows.is_live() {
		return Err(CallError::Over.into());
	}
	require_membership(&state, rows.call.group_id, player.id).await?;
	let rows = enter(&state, &player, rows).await?;
	show_one(&state, rows).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn decline(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Call>, GroupError> {
	let _changes = state.calls.changes.lock().await;
	let rows = load_own(&state, id, player.id).await?;
	let rows = catch_up(&state, rows).await?;
	let rows = change(&state, rows, |rows| rows.decline(player.id, now())).await?;
	show_one(&state, rows).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn leave(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Call>, GroupError> {
	let _changes = state.calls.changes.lock().await;
	let rows = load_own(&state, id, player.id).await?;
	let rows = catch_up(&state, rows).await?;
	let is_in_it = rows.state_of(player.id) == Some(CallMemberState::Joined);
	let rows = if is_in_it {
		change(&state, rows, |rows| rows.drop_out(player.id, now())).await?
	} else {
		rows
	};
	show_one(&state, rows).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Call>, GroupError> {
	let rows = load_own(&state, id, player.id).await?;
	show_one(&state, rows.settled(now())).await
}

#[tracing::instrument(level = "debug", skip(state))]
async fn recent(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
) -> Result<Json<RecentCalls>, GroupError> {
	let ids = CallMembers::find()
		.select_only()
		.column(call_members::Column::CallId)
		.filter(call_members::Column::PlayerId.eq(player.id))
		.order_by_desc(call_members::Column::CallId)
		.limit(RECENT_CALLS)
		.into_tuple::<Uuid>()
		.all(&state.database)
		.await?;
	let now = now();
	let rows = load(
		&state.database,
		calls::Column::Id.into_expr().eq(PgFunc::any(ids)),
	)
	.await?
	.into_iter()
	.map(|rows| rows.settled(now))
	.collect::<Vec<_>>();
	let calls = show_all(&state, &rows)
		.await?
		.into_iter()
		.zip(&rows)
		.map(|(call, rows)| RecentCall {
			missed: rows.state_of(player.id) == Some(CallMemberState::Missed),
			duration_secs: call
				.started_at
				.zip(call.ended_at)
				.map(|(started, ended)| (ended - started).num_seconds()),
			call,
		})
		.collect();
	Ok(Json(RecentCalls {
		calls_enabled: state.settings.get().chat.calls_enabled,
		calls,
	}))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn peers(
	State(state): State<ApiState>,
	OwnPlayer(player): OwnPlayer,
	Path(id): Path<Uuid>,
) -> Result<Json<Vec<CallPeer>>, GroupError> {
	require_enabled(&state)?;
	let rows = load_own(&state, id, player.id).await?.settled(now());
	if !rows.is_live() {
		return Err(CallError::Over.into());
	}
	if rows.state_of(player.id) != Some(CallMemberState::Joined) {
		return Err(CallError::NotJoined.into());
	}
	let joined = rows.ids(CallMemberState::Joined).collect::<Vec<_>>();
	let peers = User::find()
		.filter(user::Column::Id.into_expr().eq(PgFunc::any(joined)))
		.filter(user::Column::EosProductUserIdVerifiedAt.is_not_null())
		.all(&state.database)
		.await?
		.into_iter()
		.filter_map(|user| {
			Some(CallPeer {
				player: user.minecraft_uuid,
				eos_product_user_id: user.eos_product_user_id?,
			})
		})
		.collect();
	Ok(Json(peers))
}

/// Whether the player may be in this call's voice room right now.
pub(in crate::api) async fn is_joined(
	state: &ApiState,
	call: Uuid,
	player: i32,
) -> Result<bool, DbErr> {
	if require_enabled(state).is_err() {
		return Ok(false);
	}
	let now = now();
	Ok(load(&state.database, calls::Column::Id.eq(call))
		.await?
		.into_iter()
		.map(|rows| rows.settled(now))
		.any(|rows| rows.state_of(player) == Some(CallMemberState::Joined)))
}

/// Ends the call in the DM of two players who aren't friends anymore.
pub(crate) async fn end_dm_call(state: &ApiState, a: i32, b: i32) -> Result<(), DbErr> {
	let _changes = state.calls.changes.lock().await;
	let calls = load_present(state, a).await?;
	let dms = load_dms(&state.database, &calls).await?;
	for rows in calls {
		if dms.contains(&rows.call.group_id) && rows.state_of(b).is_some() {
			change(state, rows, |rows| rows.end(now())).await?;
		}
	}
	Ok(())
}

/// Takes someone who left a chat, or was removed from it, out of its call.
pub(super) async fn left_chat(
	state: &ApiState,
	group_id: i32,
	player: Uuid,
) -> Result<(), DbErr> {
	let Some(player) = User::find()
		.filter(user::Column::MinecraftUuid.eq(player))
		.one(&state.database)
		.await?
	else {
		return Ok(());
	};
	let _changes = state.calls.changes.lock().await;
	for rows in load_present(state, player.id).await? {
		if rows.call.group_id == group_id {
			change(state, rows, |rows| rows.drop_out(player.id, now())).await?;
		}
	}
	Ok(())
}

/// Takes the player out of every live call.
pub(crate) async fn leave_calls(state: &ApiState, player: i32) -> Result<(), DbErr> {
	let _changes = state.calls.changes.lock().await;
	for rows in load_present(state, player).await? {
		change(state, rows, |rows| rows.drop_out(player, now())).await?;
	}
	Ok(())
}

pub(crate) async fn connection_closed(state: &ApiState, connection: &RealtimeConnection) {
	if connection.supports(ClientFeature::Calls)
		&& !can_hold_calls(state, connection.owner).await
	{
		state.calls.gone().insert(connection.owner, Instant::now());
	}
}

/// After a restart nobody is connected, so everyone in a call has to come back.
pub(super) async fn expect_back(state: &ApiState) -> Result<(), DbErr> {
	let players = CallMembers::find()
		.inner_join(User)
		.select_only()
		.column(user::Column::MinecraftUuid)
		.filter(call_members::Column::State.eq(CallMemberState::Joined))
		.into_tuple::<Uuid>()
		.all(&state.database)
		.await?;
	let now = Instant::now();
	let mut gone = state.calls.gone();
	for player in players {
		gone.entry(player).or_insert(now);
	}
	Ok(())
}

async fn drop_gone(state: &ApiState) -> Result<(), DbErr> {
	let due = state
		.calls
		.gone()
		.iter()
		.filter(|(_, since)| since.elapsed() >= RECONNECT_GRACE)
		.map(|(player, since)| (*player, *since))
		.collect::<HashMap<_, _>>();
	if due.is_empty() {
		return Ok(());
	}
	let joined = CallMembers::find()
		.find_also_related(User)
		.filter(call_members::Column::State.eq(CallMemberState::Joined))
		.filter(
			user::Column::MinecraftUuid
				.into_expr()
				.eq(PgFunc::any(due.keys().copied().collect::<Vec<_>>())),
		)
		.all(&state.database)
		.await?;
	for player in joined.into_iter().filter_map(|(_, player)| player) {
		if !can_hold_calls(state, player.minecraft_uuid).await {
			leave_calls(state, player.id).await?;
		}
	}
	state
		.calls
		.gone()
		.retain(|player, since| due.get(player) != Some(since));
	Ok(())
}

pub(super) async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	drop_gone(state).await?;
	let enabled = state.settings.get().chat.calls_enabled;
	let bring_up_to_date = |rows: &mut Rows| {
		if enabled {
			rows.settle(now());
		} else if rows.is_live() {
			rows.end(now());
		}
	};
	for rows in load(&state.database, calls::Column::EndedAt.is_null()).await? {
		let mut due = rows.clone();
		bring_up_to_date(&mut due);
		if due == rows {
			continue;
		}
		let _changes = state.calls.changes.lock().await;
		if let Some(rows) = load(&state.database, calls::Column::Id.eq(rows.call.id))
			.await?
			.pop()
		{
			change(state, rows, bring_up_to_date).await?;
		}
	}
	Ok(())
}

/// Ends what no request ends: ringing nobody answers, people whose game crashed, and
/// every call once the setting is off.
pub(crate) fn spawn_call_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = interval(SWEEP_INTERVAL);
		interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut expected = false;
		loop {
			interval.tick().await;
			if !expected {
				match expect_back(&state).await {
					Ok(()) => expected = true,
					Err(error) => warn!("Unable to load who is in a call: {error}"),
				}
			}
			if let Err(error) = sweep(&state).await {
				warn!("Unable to sweep calls: {error}");
			}
		}
	});
}

pub(super) async fn prune(state: &ApiState) -> Result<(), DbErr> {
	Calls::delete_many()
		.filter(calls::Column::EndedAt.lt(now() - KEPT))
		.exec(&state.database)
		.await?;
	Ok(())
}
