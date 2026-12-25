use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with, put_with},
	},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Path, Query, State},
	http::StatusCode,
	response::IntoResponse,
};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{api_token, prelude::*, role};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, SelectTwo, Set,
	sea_query::{Expr, ExprTrait as _, extension::postgres::PgExpr as _},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
	api::{
		ApiState,
		admin_alerts,
		admin_audit::{self, HighRisk},
		api_tokens::{self, generate_token, usable_flags},
		permissions::{self, Require, RequirePlayer, perm},
		v1::{discounts::escape_like, roles::RoleInfo},
	},
	utils::pagination::{NumberedPage, PageQuery, fetch_page},
};

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum TokenError {
	#[error("A label is required")]
	InvalidLabel,
	#[error("Give the token a role or an exempt prefix; prefixes are absolute paths")]
	InvalidPrefixes,
	#[error("No such role")]
	UnknownRole,
	#[error(
		"API tokens can't have a role with Administrator, Manage roles or Manage API tokens"
	)]
	ForbiddenRole,
	#[error(
		"You can only use roles below your highest role, with permissions you have"
	)]
	Hierarchy,
	#[error("Unknown token scope `{0}`")]
	UnknownScope(String),
	#[error("Only administrators can give a token scopes")]
	ScopesNeedAdministrator,
	#[error("No such token")]
	NotFound,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::error::DbErr),
}

impl IntoResponse for TokenError {
	fn into_response(self) -> axum::response::Response {
		crate::api::admin_error_response(
			match self {
				Self::InvalidLabel
				| Self::InvalidPrefixes
				| Self::ForbiddenRole
				| Self::UnknownScope(_) => StatusCode::BAD_REQUEST,
				Self::Hierarchy | Self::ScopesNeedAdministrator => StatusCode::FORBIDDEN,
				Self::NotFound | Self::UnknownRole => StatusCode::NOT_FOUND,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateRequest {
	/// What this token is for, so a stale one can be recognised later.
	label: String,
	/// Request path prefixes this token lifts the rate limit on. `/` exempts
	/// every endpoint.
	#[serde(default)]
	exempt_prefixes: Vec<String>,
	/// The role the service gets its permissions and rank from. It must be
	/// below the creator's highest, with only flags they hold, and without
	/// ADMINISTRATOR, MANAGE_ROLES or MANAGE_API_TOKENS.
	role_id: Option<i32>,
	#[serde(default)]
	scopes: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TokenRoleRequest {
	/// Null leaves the token without permissions.
	role_id: Option<i32>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus {
	Active,
	Revoked,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListFilter {
	/// Part of the label, ignoring case.
	search: Option<String>,
	status: Option<TokenStatus>,
	/// u64 permission flags; keeps tokens whose role has all of them.
	permissions: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TokenInfo {
	id: i32,
	label: String,
	exempt_prefixes: Vec<String>,
	role: Option<RoleInfo>,
	/// The u64 flags the token can use from its role, as a decimal string.
	permissions: String,
	scopes: Vec<String>,
	created_at: DateTime<FixedOffset>,
	revoked_at: Option<DateTime<FixedOffset>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CreatedToken {
	#[serde(flatten)]
	info: TokenInfo,
	/// The secret to send in the `X-Api-Token` header. Only ever returned
	/// here: the API stores nothing but its hash.
	token: String,
}

impl From<(api_token::Model, Option<role::Model>)> for TokenInfo {
	fn from((value, role): (api_token::Model, Option<role::Model>)) -> Self {
		TokenInfo {
			permissions: role
				.as_ref()
				.map_or(0, |role| usable_flags(&value, role))
				.to_string(),
			role: role.map(RoleInfo::from),
			id: value.id,
			label: value.label,
			exempt_prefixes: value.exempt_prefixes,
			scopes: value.scopes,
			created_at: value.created_at,
			revoked_at: value.revoked_at,
		}
	}
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createApiToken")
		.summary("Create an API token")
		.description(
			"Issues a token for an external service, sent as `X-Api-Token`. It \
			 lifts the per-address rate limit on the given path prefixes, and \
			 with `role_id` lets the service call endpoints guarded by that role's \
			 flags (it never acts as a player). The secret is returned once, in this \
			 response, and only its hash is stored - a lost token has to be \
			 revoked and replaced. Requires `MANAGE_API_TOKENS`.",
		)
		.tag("tokens")
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listApiTokens")
		.summary("List API tokens")
		.description(
			"Lists tokens oldest first, without their secrets, paged by `nb` per \
			 1-indexed `page`. Revoked ones are included unless `status` says \
			 otherwise. Requires `MANAGE_API_TOKENS`.",
		)
		.tag("tokens")
}

fn set_role_doc(op: TransformOperation) -> TransformOperation {
	op.id("setApiTokenRole")
		.summary("Change an API token's role")
		.description(
			"Moves a live token to another role, or to none, keeping its secret. \
			 Both roles must be below the caller's highest, with only flags they \
			 hold. Immediate on the replica that serves this request, and takes \
			 effect on the others within a minute. Requires `MANAGE_API_TOKENS`.",
		)
		.tag("tokens")
}

fn revoke_doc(op: TransformOperation) -> TransformOperation {
	op.id("revokeApiToken")
		.summary("Revoke an API token")
		.description(
			"Stops a token exempting anything. The row is kept so the audit \
			 trail survives. Revoking is immediate on the replica that serves \
			 this request, and takes effect on the others within a minute. \
			 Requires `MANAGE_API_TOKENS`.",
		)
		.tag("tokens")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/tokens", post_with(self::create, self::create_doc))
		.api_route("/tokens", get_with(self::list, self::list_doc))
		.api_route("/tokens/{id}", delete_with(self::revoke, self::revoke_doc))
		.api_route("/tokens/{id}/role", put_with(self::set_role, self::set_role_doc))
}

/// Prefixes have to be absolute, so that a token scoped to `/asset/` cannot be
/// tricked into matching by a path that merely contains it. A token with
/// neither prefixes nor another use would do nothing.
fn validate_prefixes(prefixes: &[String], has_other_use: bool) -> bool {
	(!prefixes.is_empty() || has_other_use)
		&& prefixes.iter().all(|prefix| prefix.starts_with('/'))
}

/// Whether someone holding `actor` may give a token `role`.
fn validate_role(actor: &[role::Model], role: &role::Model) -> Result<(), TokenError> {
	if permissions::flags(role) & permissions::KEY_FORBIDDEN != 0 {
		return Err(TokenError::ForbiddenRole);
	}
	if !permissions::may_manage(actor, role.position, permissions::flags(role)) {
		return Err(TokenError::Hierarchy);
	}
	Ok(())
}

async fn find_role(
	state: &ApiState,
	actor: &[role::Model],
	id: Option<i32>,
) -> Result<Option<role::Model>, TokenError> {
	let Some(id) = id else {
		return Ok(None);
	};
	let role = Role::find_by_id(id)
		.one(&state.database)
		.await?
		.ok_or(TokenError::UnknownRole)?;
	validate_role(actor, &role)?;
	Ok(Some(role))
}

fn note_if_wide(state: &ApiState, token: &api_token::Model, role: Option<&role::Model>) {
	let flags = role.map_or(0, |role| usable_flags(token, role));
	if admin_alerts::wide_token(&state.settings.get().admin.alerts, flags) {
		admin_audit::note_alert(HighRisk {
			action: admin_alerts::API_TOKEN,
			object: format!("token:{}", token.id),
			details: json!({
				"token_id": token.id,
				"label": token.label,
				"permissions": flags.to_string(),
			}),
		});
	}
}

#[tracing::instrument(level = "debug", skip(state))]
async fn create(
	State(state): State<ApiState>,
	RequirePlayer(creator): RequirePlayer<{ perm::MANAGE_API_TOKENS }>,
	Json(body): Json<CreateRequest>,
) -> Result<(StatusCode, Json<CreatedToken>), TokenError> {
	let label = body.label.trim();
	if label.is_empty() {
		return Err(TokenError::InvalidLabel);
	}
	if let Some(unknown) =
		body.scopes.iter().find(|scope| !api_tokens::SCOPES.contains(&scope.as_str()))
	{
		return Err(TokenError::UnknownScope(unknown.clone()));
	}
	let has_other_use = body.role_id.is_some() || !body.scopes.is_empty();
	if !validate_prefixes(&body.exempt_prefixes, has_other_use) {
		return Err(TokenError::InvalidPrefixes);
	}
	let creator_roles = permissions::roles_of(&state.database, creator.id).await?;
	let role = find_role(&state, &creator_roles, body.role_id).await?;
	if !body.scopes.is_empty()
		&& !permissions::has(permissions::union(&creator_roles), perm::ADMINISTRATOR)
	{
		return Err(TokenError::ScopesNeedAdministrator);
	}
	let mut scopes = body.scopes;
	scopes.sort();
	scopes.dedup();

	let generated = generate_token();

	let created = ApiToken::insert(api_token::ActiveModel {
		label: Set(label.to_owned()),
		token_hash: Set(generated.hash),
		exempt_prefixes: Set(body.exempt_prefixes),
		role_id: Set(body.role_id),
		scopes: Set(scopes),
		..Default::default()
	})
	.exec_with_returning(&state.database)
	.await?;
	admin_audit::note_target("token_id", created.id);

	tracing::info!(
		id = created.id,
		label = %created.label,
		role = body.role_id,
		by = %creator.minecraft_uuid,
		"Issued an api token"
	);
	note_if_wide(&state, &created, role.as_ref());

	Ok((
		StatusCode::CREATED,
		Json(CreatedToken {
			info: (created, role).into(),
			token: generated.token,
		}),
	))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_API_TOKENS }>,
	Query(filter): Query<ListFilter>,
	Query(page): Query<PageQuery>,
) -> Result<Json<NumberedPage<TokenInfo>>, TokenError> {
	Ok(Json(
		fetch_page(filtered(&filter), &state.database, page)
			.await?
			.map(TokenInfo::from),
	))
}

fn filtered(filter: &ListFilter) -> SelectTwo<ApiToken, Role> {
	let mut query = ApiToken::find().find_also_related(Role).order_by_asc(api_token::Column::Id);
	if let Some(search) = filter.search.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
		let pattern = format!("%{}%", escape_like(search));
		query = query.filter(Expr::col((ApiToken, api_token::Column::Label)).ilike(pattern));
	}
	query = match filter.status {
		Some(TokenStatus::Active) => query.filter(api_token::Column::RevokedAt.is_null()),
		Some(TokenStatus::Revoked) => query.filter(api_token::Column::RevokedAt.is_not_null()),
		None => query,
	};
	if let Some(flags) = filter.permissions {
		let flags = flags as i64;
		query = query.filter(
			Expr::col((Role, role::Column::Permissions)).bit_and(flags).eq(flags),
		);
	}
	query
}

#[tracing::instrument(level = "debug", skip(state))]
async fn set_role(
	State(state): State<ApiState>,
	RequirePlayer(actor): RequirePlayer<{ perm::MANAGE_API_TOKENS }>,
	Path(id): Path<i32>,
	Json(body): Json<TokenRoleRequest>,
) -> Result<Json<TokenInfo>, TokenError> {
	let (token, current) = ApiToken::find_by_id(id)
		.find_also_related(Role)
		.filter(api_token::Column::RevokedAt.is_null())
		.one(&state.database)
		.await?
		.ok_or(TokenError::NotFound)?;
	let actor_roles = permissions::roles_of(&state.database, actor.id).await?;
	if current.is_some_and(|role| {
		!permissions::may_manage(&actor_roles, role.position, permissions::flags(&role))
	}) {
		return Err(TokenError::Hierarchy);
	}
	let role = find_role(&state, &actor_roles, body.role_id).await?;

	let mut active: api_token::ActiveModel = token.into();
	active.role_id = Set(body.role_id);
	let updated = active.update(&state.database).await?;

	state.api_tokens.resolved.invalidate(&updated.token_hash).await;
	tracing::info!(id, role = body.role_id, by = %actor.minecraft_uuid, "Changed an api token's role");
	note_if_wide(&state, &updated, role.as_ref());

	Ok(Json((updated, role).into()))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn revoke(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_API_TOKENS }>,
	Path(id): Path<i32>,
) -> Result<Json<TokenInfo>, TokenError> {
	let (token, role) = ApiToken::find_by_id(id)
		.find_also_related(Role)
		.one(&state.database)
		.await?
		.ok_or(TokenError::NotFound)?;
	if token.revoked_at.is_some() {
		return Ok(Json((token, role).into()));
	}

	let mut active: api_token::ActiveModel = token.into();
	active.revoked_at = Set(Some(Utc::now().into()));
	let revoked = active.update(&state.database).await?;

	// Immediate on this replica; the others catch up within the cache ttl.
	state.api_tokens.resolved.invalidate(&revoked.token_hash).await;
	tracing::info!(id = revoked.id, label = %revoked.label, "Revoked an api token");

	Ok(Json((revoked, role).into()))
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::{api_token, role};
	use sea_orm::{DbBackend, QueryTrait as _};

	use super::{
		ListFilter, TokenError, TokenStatus, filtered, usable_flags, validate_prefixes,
		validate_role,
	};
	use crate::api::{
		api_tokens::SCOPE_SUPPORT_AGENT,
		permissions::{KEY_FORBIDDEN, perm},
	};

	#[test]
	fn filters_combine() {
		let sql = |filter: &ListFilter| filtered(filter).build(DbBackend::Postgres).to_string();
		assert!(!sql(&ListFilter::default()).contains("WHERE"));

		let sql = sql(&ListFilter {
			search: Some(" render ".to_owned()),
			status: Some(TokenStatus::Active),
			permissions: Some(perm::VIEW_ANALYTICS),
		});
		assert!(sql.contains(r#""label" ILIKE '%render%'"#), "{sql}");
		assert!(sql.contains(r#""revoked_at" IS NULL"#), "{sql}");
		assert!(sql.contains(r#"("role"."permissions" & 4) = 4"#), "{sql}");
	}

	#[test]
	fn a_token_needs_a_prefix_or_another_use() {
		assert!(validate_prefixes(&["/asset/".to_owned()], false));
		assert!(validate_prefixes(&[], true));
		assert!(!validate_prefixes(&[], false), "would do nothing");
		assert!(!validate_prefixes(&["asset/".to_owned()], true), "relative prefix");
	}

	fn role(position: i32, permissions: u64) -> role::Model {
		role::Model {
			id: position,
			name: format!("r{position}"),
			color: None,
			position,
			permissions: permissions.cast_signed(),
			badge_asset_id: None,
			created_at: Utc::now().fixed_offset(),
		}
	}

	#[test]
	fn tokens_only_get_safe_roles_below_their_creator() {
		let creator = [role(5, perm::MANAGE_API_TOKENS | perm::VIEW_ANALYTICS)];
		let admin = [role(9, perm::ADMINISTRATOR)];

		assert!(validate_role(&creator, &role(4, perm::VIEW_ANALYTICS)).is_ok());
		for refused in [role(5, perm::VIEW_ANALYTICS), role(4, perm::MANAGE_STORE)] {
			assert!(matches!(validate_role(&creator, &refused), Err(TokenError::Hierarchy)));
		}
		for forbidden in [perm::ADMINISTRATOR, perm::MANAGE_ROLES, perm::MANAGE_API_TOKENS] {
			assert!(matches!(
				validate_role(&admin, &role(1, forbidden)),
				Err(TokenError::ForbiddenRole)
			));
		}
	}

	#[test]
	fn a_token_never_uses_flags_its_role_gained_later() {
		let token = |scopes: &[&str]| api_token::Model {
			id: 1,
			label: String::new(),
			token_hash: String::new(),
			exempt_prefixes: Vec::new(),
			created_at: Utc::now().fixed_offset(),
			revoked_at: None,
			scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
			role_id: Some(1),
		};
		let everything = role(1, u64::MAX);
		assert_eq!(usable_flags(&token(&[]), &everything), !KEY_FORBIDDEN);
		assert_eq!(
			usable_flags(&token(&[SCOPE_SUPPORT_AGENT]), &everything),
			perm::SUPPORT_AGENT
		);
	}
}
