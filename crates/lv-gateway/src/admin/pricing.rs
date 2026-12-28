//! Prices: where they come from, what a model costs, and overrides between releases.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Query, State},
};
use lv_core::{Catalog, CostBreakdown, CostContext};
use lv_pricing::parse_price;
use lv_types::Usage;
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiResult, Principal, Problem, Res, no_content, ok};
use crate::{AppState, runtime};

type St = State<Arc<AppState>>;

#[derive(Serialize, JsonSchema)]
pub(crate) struct PricingSummary {
    /// How many models the catalog in this release prices.
    catalog_entries: usize,
    /// The upstream revision it was taken from. It changes only with a release.
    catalog_commit: String,
    catalog_retrieved: String,
    /// Deployments with no known price, whose requests cost nothing here.
    unpriced_deployments: Vec<String>,
    blocks_unpriced: bool,
}

pub(crate) async fn summary(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let catalog = Catalog::builtin();
    let unpriced = st.engine.priced_deployments().into_iter().filter(|(_, priced)| !priced).map(|(id, _)| id).collect();
    ok(PricingSummary {
        catalog_entries: catalog.len(),
        catalog_commit: catalog.source().upstream_commit.clone(),
        catalog_retrieved: catalog.source().retrieved.clone(),
        unpriced_deployments: unpriced,
        blocks_unpriced: st.engine.blocks_unpriced(),
    })
}

#[derive(Deserialize)]
pub(crate) struct ModelQuery {
    provider: String,
    model: String,
}

pub(crate) async fn lookup(State(st): St, p: Principal, Query(q): Query<ModelQuery>) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    match st.engine.price_of(&q.provider, &q.model) {
        Some(entry) => ok(json!({"provider": q.provider, "model": q.model, "price": entry})),
        None => Err(Problem::not_found()),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Calculate {
    provider: String,
    model: String,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    cache_write_tokens: u64,
    #[serde(default)]
    cache_write_1h_tokens: u64,
    #[serde(default)]
    reasoning_tokens: u64,
    /// Audio among `prompt_tokens` (cached or not) and among `cache_read_tokens`, images among
    /// `prompt_tokens` (not cached), and audio among `completion_tokens`.
    #[serde(default)]
    audio_input_tokens: u64,
    #[serde(default)]
    cache_read_audio_tokens: u64,
    #[serde(default)]
    image_input_tokens: u64,
    #[serde(default)]
    audio_output_tokens: u64,
    service_tier: Option<String>,
    #[serde(default)]
    images: u64,
    image_size: Option<String>,
    /// Decimal seconds, as a string.
    seconds: Option<String>,
    #[serde(default)]
    characters: u64,
    #[serde(default)]
    queries: u64,
    #[serde(default)]
    web_searches: u64,
    search_context: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Calculated {
    #[schemars(with = "Value")]
    cost: CostBreakdown,
}

/// What a usage would cost at a model's list price, before discounts and margins.
pub(crate) async fn calculate(State(st): St, p: Principal, Json(b): Json<Calculate>) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let entry = st.engine.price_of(&b.provider, &b.model).ok_or_else(Problem::not_found)?;
    let seconds = match &b.seconds {
        Some(text) => parse_price(text).ok_or_else(|| Problem::invalid("`seconds` is not a number"))?,
        None => Decimal::ZERO,
    };
    let usage = Usage {
        prompt_tokens: b.prompt_tokens,
        completion_tokens: b.completion_tokens,
        total_tokens: b.prompt_tokens.saturating_add(b.completion_tokens),
        cache_read_tokens: b.cache_read_tokens,
        cache_write_tokens: b.cache_write_tokens,
        cache_write_1h_tokens: b.cache_write_1h_tokens,
        reasoning_tokens: b.reasoning_tokens,
        estimated: false,
        audio_input_tokens: b.audio_input_tokens,
        cache_read_audio_tokens: b.cache_read_audio_tokens,
        image_input_tokens: b.image_input_tokens,
        audio_output_tokens: b.audio_output_tokens,
    };
    let ctx = CostContext {
        service_tier: b.service_tier.as_deref(),
        images: b.images,
        image_size: b.image_size.as_deref(),
        seconds,
        characters: b.characters,
        queries: b.queries,
        search_context: b.search_context.as_deref(),
        web_searches: b.web_searches,
        pages: 0,
    };
    ok(Calculated { cost: entry.cost(&usage, &ctx).normalized() })
}

pub(crate) async fn list_overrides(p: Principal, State(st): St) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    // Readable by anyone with the permission at instance level, through the system view: prices are
    // configuration, not any tenant's data.
    let store = st.store.as_ref().ok_or_else(Problem::internal)?;
    ok(json!({"data": store.list_price_overrides().await?}))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OverrideBody {
    provider: String,
    model: String,
    /// Field name to decimal string, such as `input_cost_per_token`: `"0.0000025"`. Replaces any
    /// earlier override for this model; fields not listed keep the catalog's price.
    prices: BTreeMap<String, String>,
}

/// Whether a name could be a price at all. A misspelling of a real one still gets through, so the
/// response shows the prices saved, and `/pricing/calculate` shows their effect.
pub(crate) fn known_price_field(field: &str) -> bool {
    field.contains("cost") && field.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.')
}

/// Changes what every tenant is charged, so this needs instance permission.
pub(crate) async fn set_override(State(st): St, p: Principal, Json(b): Json<OverrideBody>) -> ApiResult {
    p.require("models:write", "models:read", Res::Instance)?;
    if b.provider.is_empty() || b.model.is_empty() {
        return Err(Problem::invalid("`provider` and `model` are required"));
    }
    if st.engine.provider_default_is_public(&b.provider).is_none() {
        return Err(Problem::invalid(format!("unknown provider `{}`", b.provider)));
    }
    if b.prices.is_empty() {
        return Err(Problem::invalid("`prices` must name at least one price; to remove an override, DELETE it"));
    }
    for (field, price) in &b.prices {
        if !known_price_field(field) {
            return Err(Problem::invalid(format!("`{field}` is not a price field")));
        }
        if parse_price(price).is_none() {
            return Err(Problem::invalid(format!("`{field}` must be a non-negative decimal string")));
        }
    }
    let saved = p.db()?.set_price_override(&p.actor(), &b.provider, &b.model, &json!(b.prices)).await?;
    runtime::refresh(&st).await;
    ok(saved)
}

pub(crate) async fn delete_override(State(st): St, p: Principal, Query(q): Query<ModelQuery>) -> ApiResult {
    p.require("models:write", "models:read", Res::Instance)?;
    p.db()?.delete_price_override(&p.actor(), &q.provider, &q.model).await?;
    runtime::refresh(&st).await;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Discounts and margins set while running
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, JsonSchema)]
pub(crate) struct Adjustments {
    /// Those set while running. Each takes the place of the configuration file's for its provider.
    data: Vec<lv_store::PriceAdjustment>,
    /// The configuration file's, by provider or `*`, as fractions in decimal strings.
    configured_discounts: BTreeMap<String, String>,
    configured_margins: BTreeMap<String, String>,
}

pub(crate) async fn list_adjustments(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let data = p.db()?.list_price_adjustments().await?;
    let configured = st.engine.configured_price_adjustments();
    let text = |m: &std::collections::HashMap<String, Decimal>| {
        m.iter().map(|(k, v)| (k.clone(), v.normalize().to_string())).collect()
    };
    ok(Adjustments {
        data,
        configured_discounts: text(&configured.discounts),
        configured_margins: text(&configured.margins),
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdjustmentBody {
    /// A provider id, or `*` for every provider without one of its own.
    provider: String,
    /// The fraction taken off what its requests cost, `0` to `1`, as a decimal string.
    discount: Option<String>,
    /// The fraction added after any discount (`0.2` adds 20%), at most `100`, as a decimal string.
    margin: Option<String>,
}

pub(crate) async fn set_adjustment(State(st): St, p: Principal, Json(b): Json<AdjustmentBody>) -> ApiResult {
    p.require("models:write", "models:read", Res::Instance)?;
    if b.provider != "*" && st.engine.provider_default_is_public(&b.provider).is_none() {
        return Err(Problem::invalid(format!("unknown provider `{}`", b.provider)));
    }
    let fraction = |what: &str, text: &Option<String>, most: Decimal| -> Result<Option<Decimal>, Problem> {
        match text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            None => Ok(None),
            Some(t) => match parse_price(t) {
                Some(v) if v <= most => Ok(Some(v)),
                _ => Err(Problem::invalid(format!("`{what}` must be a decimal string from 0 to {most}"))),
            },
        }
    };
    let discount = fraction("discount", &b.discount, Decimal::ONE)?;
    let margin = fraction("margin", &b.margin, Decimal::ONE_HUNDRED)?;
    if discount.is_none() && margin.is_none() {
        return Err(Problem::invalid("give a `discount`, a `margin`, or both; to remove one, DELETE it"));
    }
    let saved = p.db()?.set_price_adjustment(&p.actor(), &b.provider, discount, margin).await?;
    runtime::refresh(&st).await;
    ok(saved)
}

#[derive(Deserialize)]
pub(crate) struct ProviderQuery {
    provider: String,
}

pub(crate) async fn delete_adjustment(State(st): St, p: Principal, Query(q): Query<ProviderQuery>) -> ApiResult {
    p.require("models:write", "models:read", Res::Instance)?;
    p.db()?.delete_price_adjustment(&p.actor(), &q.provider).await?;
    runtime::refresh(&st).await;
    no_content()
}
