//! The ways to pay for Premium, each sold on PayNow as a subscription product.

use aide::{
	OperationIo,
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
	response::IntoResponse,
};
use entities::{prelude::*, subscription, subscription_plan};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
	QueryOrder, Set, TransactionTrait, prelude::DateTimeWithTimeZone,
};
use serde::{Deserialize, Serialize};

use crate::{
	api::{
		ApiState, admin_error_response,
		buyer::BuyerRegion,
		permissions::{Require, perm},
		v1::{discounts::enabled_by_default, events::EventError},
	},
	paynow::{
		PayNowError,
		catalog::{self, DescriptionLength, check_description, storefront_description},
		models::{ProductTrial, UpsertProduct},
	},
	store::{
		pricing::RegionalPrices,
		product_settings::{self, Key, SettingsInfo},
		storefront::push_regional_prices_or_warn,
	},
	utils::money::to_cents,
};

const MAX_INTERVAL_MONTHS: i32 = 24;
const MAX_TRIAL_DAYS: i32 = 90;

#[derive(thiserror::Error, Debug, OperationIo)]
pub(super) enum PlanError {
	#[error("No such plan")]
	NotFound,
	#[error("{0}")]
	Invalid(&'static str),
	#[error("Members are on this plan; disable it instead")]
	InUse,
	#[error(transparent)]
	Description(#[from] DescriptionLength),
	#[error("PayNow error: {0}")]
	PayNow(#[from] PayNowError),
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for PlanError {
	fn into_response(self) -> axum::response::Response {
		let status = match self {
			Self::NotFound => StatusCode::NOT_FOUND,
			Self::Invalid(_) | Self::Description(_) => StatusCode::BAD_REQUEST,
			Self::InUse => StatusCode::CONFLICT,
			Self::PayNow(_) => StatusCode::BAD_GATEWAY,
			Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
		};
		admin_error_response(status, self)
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PlanBody {
	name: String,
	#[serde(default)]
	description: Option<String>,
	/// Billed every this many months.
	interval_months: i32,
	/// Days free before the first charge, once per customer. PayNow decides
	/// who is eligible.
	#[serde(default)]
	trial_days: Option<i32>,
	/// In USD major units, e.g. `4.99`. Regional prices follow from it.
	base_price: f32,
	/// False hides it from the store; members on it keep renewing.
	#[serde(default = "enabled_by_default")]
	enabled: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlanView {
	id: i32,
	name: String,
	description: Option<String>,
	interval_months: i32,
	trial_days: Option<i32>,
	base_price: Option<f32>,
	store_product_id: Option<String>,
	enabled: bool,
	created_at: DateTimeWithTimeZone,
}

impl From<subscription_plan::Model> for PlanView {
	fn from(plan: subscription_plan::Model) -> Self {
		Self {
			id: plan.id,
			name: plan.name,
			description: plan.description,
			interval_months: plan.interval_months,
			trial_days: plan.trial_days,
			base_price: plan.base_price,
			store_product_id: plan.store_product_id,
			enabled: plan.enabled,
			created_at: plan.created_at,
		}
	}
}

/// A plan as a buyer sees it.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PlanInfo {
	id: i32,
	name: String,
	description: Option<String>,
	interval_months: i32,
	trial_days: Option<i32>,
	/// What to check out.
	store_product_id: Option<String>,
	/// In the buyer's region, in USD.
	price: Option<f32>,
	/// When it can be bought. Absent when nothing restricts it.
	#[serde(skip_serializing_if = "Option::is_none")]
	settings: Option<SettingsInfo>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlansResponse {
	plans: Vec<PlanInfo>,
	region: Option<String>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/premium/plans",
			get_with(self::list, self::list_doc)
				.post_with(self::create, self::create_doc),
		)
		.api_route(
			"/admin/premium/plans/{id}",
			post_with(self::update, self::update_doc)
				.delete_with(self::remove, self::remove_doc),
		)
		.api_route("/premium/plans", get_with(self::public, self::public_doc))
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPremiumPlans")
		.summary("List Premium plans")
		.description("Every plan, enabled or not. Requires `MANAGE_STORE`.")
		.tag("premium")
}

fn create_doc(op: TransformOperation) -> TransformOperation {
	op.id("createPremiumPlan")
		.summary("Create a Premium plan")
		.description(
			"Creates a way to pay for Premium and its PayNow subscription product. Set \
			 regional prices and listing rules as for any product, with kind `plans`. \
			 Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn update_doc(op: TransformOperation) -> TransformOperation {
	op.id("updatePremiumPlan")
		.summary("Replace a Premium plan")
		.description(
			"Replaces a plan's settings and pushes them to PayNow. A new price or \
			 interval applies from each member's next renewal, as PayNow bills it. \
			 Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn remove_doc(op: TransformOperation) -> TransformOperation {
	op.id("deletePremiumPlan")
		.summary("Delete a Premium plan")
		.description(
			"Deletes a plan nobody ever subscribed to, and its PayNow product. Disable \
			 one members are on instead. Requires `MANAGE_STORE`.",
		)
		.tag("premium")
}

fn public_doc(op: TransformOperation) -> TransformOperation {
	op.id("listPremiumPlansForSale")
		.summary("List the ways to buy Premium")
		.description("Enabled plans on sale, priced for the caller's region.")
		.tag("premium")
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
) -> Result<Json<Vec<PlanView>>, PlanError> {
	Ok(Json(
		SubscriptionPlan::find()
			.order_by_asc(subscription_plan::Column::IntervalMonths)
			.all(&state.database)
			.await?
			.into_iter()
			.map(PlanView::from)
			.collect(),
	))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn create(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Json(body): Json<PlanBody>,
) -> Result<Json<PlanView>, PlanError> {
	validate(&body)?;
	let client = &state.paynow.client;
	// Rolled back if PayNow refuses, so no plan is left without a product.
	let txn = state.database.begin().await?;
	let plan = subscription_plan::ActiveModel {
		name: Set(body.name.trim().to_owned()),
		description: Set(description_of(&body)),
		interval_months: Set(body.interval_months),
		trial_days: Set(body.trial_days),
		base_price: Set(Some(body.base_price)),
		enabled: Set(body.enabled),
		..Default::default()
	}
	.insert(&txn)
	.await?;

	let product_id = client
		.create_product(
			&catalog::plan_slug(plan.id),
			&plan.name,
			plan.description.as_deref(),
			to_cents(body.base_price),
			!plan.enabled,
		)
		.await?;
	client.update_product(&product_id, &terms(&plan)).await?;

	let mut active: subscription_plan::ActiveModel = plan.into();
	active.store_product_id = Set(Some(product_id));
	let plan = active.update(&txn).await?;
	txn.commit().await?;

	push_regional_prices_or_warn(&state.database, client, Key::from(&plan)).await;
	Ok(Json(plan.into()))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn update(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(id): Path<i32>,
	Json(body): Json<PlanBody>,
) -> Result<Json<PlanView>, PlanError> {
	validate(&body)?;
	let txn = state.database.begin().await?;
	let stored = SubscriptionPlan::find_by_id(id)
		.one(&txn)
		.await?
		.ok_or(PlanError::NotFound)?;
	let repriced = stored.base_price != Some(body.base_price);

	let mut active: subscription_plan::ActiveModel = stored.into();
	active.name = Set(body.name.trim().to_owned());
	active.description = Set(description_of(&body));
	active.interval_months = Set(body.interval_months);
	active.trial_days = Set(body.trial_days);
	active.base_price = Set(Some(body.base_price));
	active.enabled = Set(body.enabled);
	let plan = active.update(&txn).await?;

	let client = &state.paynow.client;
	if let Some(product_id) = &plan.store_product_id {
		let description = storefront_description(&plan.name, plan.description.as_deref());
		client
			.update_product(product_id, &UpsertProduct {
				name: Some(&plan.name),
				description: Some(&description),
				price: Some(to_cents(body.base_price)),
				is_hidden: Some(!plan.enabled),
				..terms(&plan)
			})
			.await?;
	}
	txn.commit().await?;

	if repriced {
		push_regional_prices_or_warn(&state.database, client, Key::from(&plan)).await;
	}
	Ok(Json(plan.into()))
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn remove(
	State(state): State<ApiState>,
	_auth: Require<{ perm::MANAGE_STORE }>,
	Path(id): Path<i32>,
) -> Result<StatusCode, PlanError> {
	let txn = state.database.begin().await?;
	let plan = SubscriptionPlan::find_by_id(id)
		.one(&txn)
		.await?
		.ok_or(PlanError::NotFound)?;
	let members = Subscription::find()
		.filter(subscription::Column::PlanId.eq(id))
		.count(&txn)
		.await?;
	if members > 0 {
		return Err(PlanError::InUse);
	}
	SubscriptionPlan::delete_by_id(id).exec(&txn).await?;
	if let Some(product_id) = &plan.store_product_id {
		state.paynow.client.delete_product(product_id).await?;
	}
	txn.commit().await?;
	Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(level = "debug", skip(state))]
async fn public(
	State(state): State<ApiState>,
	buyer: BuyerRegion,
) -> Result<Json<PlansResponse>, EventError> {
	let db = &state.database;
	let plans = SubscriptionPlan::find()
		.filter(subscription_plan::Column::Enabled.eq(true))
		.filter(subscription_plan::Column::StoreProductId.is_not_null())
		.order_by_asc(subscription_plan::Column::IntervalMonths)
		.all(db)
		.await?;
	let keys: Vec<Key> = plans.iter().map(Key::from).collect();
	let mut settings = product_settings::infos(db, &keys).await?;
	let prices = RegionalPrices::load(db, buyer.region, &keys).await?;

	Ok(Json(PlansResponse {
		plans: plans
			.into_iter()
			.filter_map(|plan| {
				let key = Key::from(&plan);
				let settings = settings.remove(&key);
				if settings.as_ref().is_some_and(|settings| !settings.for_sale) {
					return None;
				}
				Some(PlanInfo {
					price: prices.list_price(key, plan.base_price),
					id: plan.id,
					name: plan.name,
					description: plan.description,
					interval_months: plan.interval_months,
					trial_days: plan.trial_days,
					store_product_id: plan.store_product_id,
					settings,
				})
			})
			.collect(),
		region: prices.region_name(),
	}))
}

/// What makes the PayNow product a Premium subscription.
fn terms(plan: &subscription_plan::Model) -> UpsertProduct<'static> {
	UpsertProduct {
		allow_one_time_purchase: Some(false),
		allow_subscription: Some(true),
		subscription_interval_value: Some(plan.interval_months),
		subscription_interval_scale: Some("month"),
		is_gifting_disabled: Some(true),
		trial: Some(ProductTrial {
			enabled: plan.trial_days.is_some(),
			period_value: plan.trial_days,
			period_scale: plan.trial_days.map(|_| "day"),
			allow_repeat_trials: false,
			revoke_immediately_when_canceled: true,
		}),
		..Default::default()
	}
}

fn description_of(body: &PlanBody) -> Option<String> {
	body.description
		.as_deref()
		.map(str::trim)
		.filter(|description| !description.is_empty())
		.map(str::to_owned)
}

fn validate(body: &PlanBody) -> Result<(), PlanError> {
	if body.name.trim().is_empty() {
		return Err(PlanError::Invalid("Name must not be empty"));
	}
	check_description(description_of(body).as_deref())?;
	if !(1..=MAX_INTERVAL_MONTHS).contains(&body.interval_months) {
		return Err(PlanError::Invalid("A plan bills every 1 to 24 months"));
	}
	if body
		.trial_days
		.is_some_and(|days| !(1..=MAX_TRIAL_DAYS).contains(&days))
	{
		return Err(PlanError::Invalid("A trial lasts 1 to 90 days"));
	}
	if !body.base_price.is_finite() || body.base_price <= 0.0 {
		return Err(PlanError::Invalid("A plan needs a positive price"));
	}
	Ok(())
}
