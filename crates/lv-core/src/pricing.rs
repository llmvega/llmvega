//! What a deployment costs: the catalog, then operators' overrides, then discounts and margins.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, RwLock},
};

use lv_config::{DeploymentConfig, PricingConfig};
use lv_pricing::{Catalog, CostBreakdown, CostContext, PriceEntry, parse_price};
use lv_router::{Deployment, ExecMeta};
use lv_types::Usage;
use rust_decimal::{Decimal, prelude::ToPrimitive};

use crate::Engine;

/// The catalog's price, then a runtime override, then the deployment's own prices.
fn price_with(overrides: &PriceOverrides, provider: &str, model: &str, own: &DeploymentPricing) -> Option<PriceEntry> {
    let name = own.base_model.as_deref().unwrap_or(model);
    let listed = Catalog::builtin().find(provider, name).map(|e| (*e).clone());
    let runtime = overrides.get(&(provider.to_string(), name.to_string()));
    if listed.is_none() && runtime.is_none() && own.prices.is_empty() {
        return None;
    }
    let mut entry = listed.unwrap_or_else(|| PriceEntry { provider: provider.to_string(), ..Default::default() });
    if let Some(prices) = runtime {
        entry = entry.overridden(prices);
    }
    Some(entry.overridden(&own.prices))
}

/// Prices set at runtime, by provider and model.
pub type PriceOverrides = HashMap<(String, String), BTreeMap<String, Decimal>>;

/// A deployment's own pricing settings.
#[derive(Debug, Clone, Default)]
pub struct DeploymentPricing {
    base_model: Option<String>,
    prices: BTreeMap<String, Decimal>,
}

impl DeploymentPricing {
    /// Prices that are not non-negative decimals are left out; the gateway refuses them before.
    pub(crate) fn new(base_model: Option<String>, prices: &BTreeMap<String, String>) -> Self {
        Self { base_model, prices: prices.iter().filter_map(|(k, v)| Some((k.clone(), parse_price(v)?))).collect() }
    }

    pub(crate) fn from_config(d: &DeploymentConfig) -> Self {
        Self {
            base_model: d.base_model.clone(),
            prices: d.prices.iter().filter_map(|(k, v)| Some((k.clone(), parse_price(&v.0)?))).collect(),
        }
    }
}

/// Discounts and margins, by provider or `*` for the rest.
#[derive(Debug, Clone, Default)]
pub struct PriceAdjustments {
    pub discounts: HashMap<String, Decimal>,
    pub margins: HashMap<String, Decimal>,
}

#[derive(Default)]
pub(crate) struct PricingState {
    block_unpriced: bool,
    /// As the configuration file sets them.
    configured: PriceAdjustments,
    /// The configuration file's, with those set while running in their place.
    adjustments: RwLock<Arc<PriceAdjustments>>,
    /// Shared with the router, which prices deployments for cost-based routing.
    overrides: Arc<RwLock<Arc<PriceOverrides>>>,
}

fn fractions(map: &BTreeMap<String, lv_config::Price>) -> HashMap<String, Decimal> {
    map.iter().filter_map(|(k, v)| Some((k.clone(), parse_price(&v.0)?))).collect()
}

impl PricingState {
    pub(crate) fn from_config(cfg: &PricingConfig) -> Self {
        let configured = PriceAdjustments { discounts: fractions(&cfg.discounts), margins: fractions(&cfg.margins) };
        Self {
            block_unpriced: cfg.block_unpriced,
            adjustments: RwLock::new(Arc::new(configured.clone())),
            configured,
            overrides: Arc::default(),
        }
    }

    /// The discount and margin for a provider, its own before `*`.
    fn fractions_for(&self, provider: &str) -> (Decimal, Decimal) {
        let current = self.adjustments.read().unwrap().clone();
        (Self::fraction(&current.discounts, provider), Self::fraction(&current.margins, provider))
    }

    fn fraction(map: &HashMap<String, Decimal>, provider: &str) -> Decimal {
        map.get(provider).or_else(|| map.get("*")).copied().unwrap_or_default()
    }
}

impl Engine {
    /// Replaces the prices set at runtime.
    pub fn set_price_overrides(&self, overrides: PriceOverrides) {
        *self.pricing.overrides.write().unwrap() = Arc::new(overrides);
    }

    /// The price that applies to a provider's model, most specific source last: the catalog, then a
    /// runtime override, then the deployment's own prices.
    pub(crate) fn effective_price(&self, provider: &str, model: &str, own: &DeploymentPricing) -> Option<PriceEntry> {
        let overrides = self.pricing.overrides.read().unwrap().clone();
        price_with(&overrides, provider, model, own)
    }

    /// Lets cost-based routing rank deployments by the prices requests are charged at, runtime
    /// overrides included. A wildcard deployment counts as unpriced: its model is only known per request.
    pub(crate) fn price_deployments_for_routing(&self) {
        let overrides = self.pricing.overrides.clone();
        self.router.set_cost_fn(Arc::new(move |d: &Deployment<crate::DeploymentPayload>| {
            let target = &d.payload.target;
            if target.model == "*" {
                return None;
            }
            let current = overrides.read().unwrap().clone();
            let entry = price_with(&current, &target.provider, &target.model, &d.payload.pricing)?;
            let rate = |k: &str| entry.prices.get(k).and_then(|v| v.to_f64());
            match (rate("input_cost_per_token"), rate("output_cost_per_token")) {
                (None, None) => None,
                (i, o) => Some(i.unwrap_or(0.0) + o.unwrap_or(0.0)),
            }
        }));
    }

    /// Replaces the discounts and margins set while running. Each takes the place of the
    /// configuration file's for the same provider (or `*`); the file's others still apply.
    pub fn set_price_adjustments(&self, runtime: PriceAdjustments) {
        let mut merged = self.pricing.configured.clone();
        merged.discounts.extend(runtime.discounts);
        merged.margins.extend(runtime.margins);
        *self.pricing.adjustments.write().unwrap() = Arc::new(merged);
    }

    /// The discounts and margins the configuration file sets.
    pub fn configured_price_adjustments(&self) -> &PriceAdjustments {
        &self.pricing.configured
    }

    /// The discount and the margin applied to what a provider's requests cost.
    pub(crate) fn charge_fractions(&self, provider: &str) -> (Decimal, Decimal) {
        self.pricing.fractions_for(provider)
    }

    /// The price of a provider's model as this gateway would charge it, for showing to operators.
    pub fn price_of(&self, provider: &str, model: &str) -> Option<PriceEntry> {
        self.effective_price(provider, model, &DeploymentPricing::default())
    }

    /// What a finished request cost. `None` when the deployment has no known price.
    pub fn cost(&self, meta: &ExecMeta, usage: &Usage, ctx: &CostContext<'_>) -> Option<CostBreakdown> {
        let deployments = self.router.deployments_of(&meta.model_group);
        let dep = deployments.iter().find(|d| d.info.id == meta.deployment_id)?;
        let target = &dep.payload.target;
        let model = if target.model == "*" { meta.wildcard_capture.as_deref()? } else { target.model.as_str() };
        let entry = self.effective_price(&target.provider, model, &dep.payload.pricing)?;
        if !entry.is_priced() {
            return None;
        }
        let (discount, margin) = self.pricing.fractions_for(&target.provider);
        Some(entry.cost(usage, ctx).adjusted(discount, margin))
    }

    /// What a request passed through to a deployment's provider cost, for `model` as the request
    /// named it. The deployment's own prices apply when it is that deployment's model.
    pub fn pass_through_cost(
        &self,
        deployment_id: &str,
        model: &str,
        usage: &Usage,
        ctx: &CostContext<'_>,
    ) -> Option<CostBreakdown> {
        let dep = self.router.deployments().into_iter().find(|d| d.info.id == deployment_id)?;
        let target = &dep.payload.target;
        let none = DeploymentPricing::default();
        let own = if target.model == model { &dep.payload.pricing } else { &none };
        let entry = self.effective_price(&target.provider, model, own)?;
        if !entry.is_priced() {
            return None;
        }
        let (discount, margin) = self.pricing.fractions_for(&target.provider);
        Some(entry.cost(usage, ctx).adjusted(discount, margin))
    }

    /// How busy a group is this minute, and how many requests a minute it can take. `None` when it
    /// can't be told; a capacity of 0 means its deployments state no limit.
    pub async fn group_load(&self, group: &str) -> Option<(u64, u64)> {
        let deployments = self.router.deployments_of(group);
        if deployments.is_empty() {
            return None;
        }
        let ids: Vec<String> = deployments.iter().map(|d| d.info.id.clone()).collect();
        let snapshots = self.router.snapshots(&ids).await.ok()?;
        let busy = snapshots.iter().map(|s| s.minute_requests).sum();
        let capacity = if deployments.iter().all(|d| d.info.rpm.is_some()) {
            deployments.iter().filter_map(|d| d.info.rpm).sum()
        } else {
            0
        };
        Some((busy, capacity))
    }

    /// The provider and model that served a request.
    pub fn deployment_target(&self, meta: &ExecMeta) -> Option<(String, String)> {
        let deployments = self.router.deployments_of(&meta.model_group);
        let target = &deployments.iter().find(|d| d.info.id == meta.deployment_id)?.payload.target;
        let model = if target.model == "*" { meta.wildcard_capture.as_deref()? } else { target.model.as_str() };
        Some((target.provider.clone(), model.to_string()))
    }

    /// Whether a group's deployments can all be charged for. A wildcard group's price depends on the
    /// model asked for, so `capture` is the part the request filled in.
    pub fn is_priced(&self, group: &str) -> bool {
        let deployments = self.router.deployments_of(group);
        !deployments.is_empty()
            && deployments.iter().all(|d| {
                let target = &d.payload.target;
                let capture = group.rsplit('/').next().unwrap_or(group);
                let model = if target.model == "*" { capture } else { target.model.as_str() };
                self.effective_price(&target.provider, model, &d.payload.pricing).is_some_and(|e| e.is_priced())
            })
    }

    pub fn blocks_unpriced(&self) -> bool {
        self.pricing.block_unpriced
    }

    /// Whether each configured deployment has a known price, by deployment id.
    /// The ids of deployments this picks, given each one's id, group and provider.
    pub fn deployments_where(&self, picks: impl Fn(&str, &str, &str) -> bool) -> std::collections::HashSet<String> {
        self.router
            .grouped_deployments()
            .into_iter()
            .filter(|(group, d)| picks(&d.info.id, group, &d.payload.target.provider))
            .map(|(_, d)| d.info.id.clone())
            .collect()
    }

    /// Whether a deployment with this id exists.
    pub fn has_deployment(&self, id: &str) -> bool {
        self.router.deployments().into_iter().any(|d| d.info.id == id)
    }

    pub fn priced_deployments(&self) -> Vec<(String, bool)> {
        self.router
            .deployments()
            .into_iter()
            .map(|d| {
                let target = &d.payload.target;
                let priced = target.model == "*"
                    || self
                        .effective_price(&target.provider, &target.model, &d.payload.pricing)
                        .is_some_and(|e| e.is_priced());
                (d.info.id.clone(), priced)
            })
            .collect()
    }
}
