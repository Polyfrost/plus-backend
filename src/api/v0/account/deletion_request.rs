use aide::{
	OperationIo,
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::State,
	http::StatusCode,
	response::{IntoResponse, NoContent, Response},
};
use chrono::{TimeDelta, Utc};
use entities::{
	deletion_request, prelude::*, sea_orm_active_enums::DeletionRequestStatus, user,
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
	SqlErr, prelude::DateTimeWithTimeZone, sea_query::Expr,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{ApiState, error_response, v0::account::AuthenticationExtractor};

const MAX_REASON_CHARS: usize = 2000;
/// How long a pending request waits, cancellable by the player, before it is carried out.
pub(in crate::api) const ERASE_AFTER: TimeDelta = TimeDelta::days(14);

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum DeletionRequestError {
	#[error("You are sending deletion requests too quickly, please slow down")]
	RateLimited,
	#[error("This account has no data with us")]
	NoAccount,
	#[error("There is no pending deletion request")]
	NotPending,
	#[error("The reason can be at most {MAX_REASON_CHARS} characters")]
	ReasonTooLong,
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for DeletionRequestError {
	fn into_response(self) -> Response {
		error_response(
			match self {
				Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
				Self::NoAccount | Self::NotPending => StatusCode::NOT_FOUND,
				Self::ReasonTooLong => StatusCode::BAD_REQUEST,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateBody {
	/// Optional note from the player to staff.
	reason: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct DeletionRequestInfo {
	id: i32,
	status: DeletionRequestStatus,
	reason: Option<String>,
	created_at: DateTimeWithTimeZone,
	/// When the erasure runs if the request is still pending.
	scheduled_for: DateTimeWithTimeZone,
	resolved_at: Option<DateTimeWithTimeZone>,
}

impl From<deletion_request::Model> for DeletionRequestInfo {
	fn from(request: deletion_request::Model) -> Self {
		Self {
			id: request.id,
			status: request.status,
			reason: request.reason,
			created_at: request.created_at,
			scheduled_for: request.created_at + ERASE_AFTER,
			resolved_at: request.resolved_at,
		}
	}
}

fn view_doc(op: TransformOperation) -> TransformOperation {
	op.id("getDeletionRequest")
		.summary("Get the player's data deletion request")
		.description("Returns the player's latest deletion request, or null if they never filed one.")
		.tag("account")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createDeletionRequest")
		.summary("Request deletion of the player's data")
		.description(
			"Files a GDPR erasure request for the authorized player. Returns `201` with \
			 the new request, or `200` with the one already pending. The player's data \
			 is erased at `scheduled_for`, 14 days after filing, unless they cancel \
			 first; staff may carry it out or reject it sooner.",
		)
		.tag("account")
}

fn cancel_doc(op: TransformOperation) -> TransformOperation {
	op.id("cancelDeletionRequest")
		.summary("Cancel the player's pending deletion request")
		.description("Stops a pending erasure any time before its `scheduled_for`.")
		.tag("account")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/deletion-request",
		get_with(self::view, self::view_doc)
			.post_with(self::create, self::create_doc)
			.delete_with(self::cancel, self::cancel_doc),
	)
}

/// Not `AuthenticatedPlayer`: blacklisted players may still ask for erasure,
/// and a caller without an account should not get one made for them.
async fn account(
	db: &impl ConnectionTrait,
	uuid: Uuid,
) -> Result<user::Model, DeletionRequestError> {
	User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(db)
		.await?
		.ok_or(DeletionRequestError::NoAccount)
}

async fn pending(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<Option<deletion_request::Model>, DbErr> {
	DeletionRequest::find()
		.filter(deletion_request::Column::UserId.eq(user_id))
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.one(db)
		.await
}

fn clean_reason(reason: Option<String>) -> Result<Option<String>, DeletionRequestError> {
	let Some(reason) = reason.map(|reason| reason.trim().to_owned()) else {
		return Ok(None);
	};
	if reason.chars().count() > MAX_REASON_CHARS {
		return Err(DeletionRequestError::ReasonTooLong);
	}
	Ok((!reason.is_empty()).then_some(reason))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn view(
	State(state): State<ApiState>,
	AuthenticationExtractor(uuid): AuthenticationExtractor,
) -> Result<Json<Option<DeletionRequestInfo>>, DeletionRequestError> {
	let player = account(&state.database, uuid).await?;
	let latest = DeletionRequest::find()
		.filter(deletion_request::Column::UserId.eq(player.id))
		.order_by_desc(deletion_request::Column::Id)
		.one(&state.database)
		.await?;

	Ok(Json(latest.map(Into::into)))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn create(
	State(state): State<ApiState>,
	AuthenticationExtractor(uuid): AuthenticationExtractor,
	Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<DeletionRequestInfo>), DeletionRequestError> {
	let db = &state.database;
	let player = account(db, uuid).await?;
	if state.deletion_request_limit.check(player.id).await.is_some() {
		return Err(DeletionRequestError::RateLimited);
	}
	let reason = clean_reason(body.reason)?;

	let inserted = DeletionRequest::insert(deletion_request::ActiveModel {
		user_id: Set(Some(player.id)),
		status: Set(DeletionRequestStatus::Pending),
		reason: Set(reason),
		..Default::default()
	})
	.exec_with_returning(db)
	.await;

	match inserted {
		Ok(created) => Ok((StatusCode::CREATED, Json(created.into()))),
		// One is already pending.
		Err(error) if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
			let existing = pending(db, player.id).await?.ok_or(error)?;
			Ok((StatusCode::OK, Json(existing.into())))
		}
		Err(error) => Err(error.into()),
	}
}

#[tracing::instrument(level = "debug", skip(state))]
async fn cancel(
	State(state): State<ApiState>,
	AuthenticationExtractor(uuid): AuthenticationExtractor,
) -> Result<NoContent, DeletionRequestError> {
	let player = account(&state.database, uuid).await?;
	let result = DeletionRequest::update_many()
		.col_expr(
			deletion_request::Column::Status,
			Expr::value(DeletionRequestStatus::Cancelled),
		)
		.col_expr(deletion_request::Column::ResolvedAt, Expr::value(Utc::now()))
		.filter(deletion_request::Column::UserId.eq(player.id))
		.filter(deletion_request::Column::Status.eq(DeletionRequestStatus::Pending))
		.exec(&state.database)
		.await?;

	if result.rows_affected == 0 {
		return Err(DeletionRequestError::NotPending);
	}
	Ok(NoContent)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reason_is_trimmed_and_capped() {
		assert_eq!(clean_reason(None).unwrap(), None);
		assert_eq!(clean_reason(Some("  ".into())).unwrap(), None);
		assert_eq!(clean_reason(Some(" bye ".into())).unwrap(), Some("bye".into()));
		assert!(clean_reason(Some("é".repeat(MAX_REASON_CHARS))).is_ok());
		assert!(matches!(
			clean_reason(Some("x".repeat(MAX_REASON_CHARS + 1))),
			Err(DeletionRequestError::ReasonTooLong)
		));
	}
}
