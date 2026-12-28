//! How requests are routed: the strategy, retries, cooldowns, fallbacks and default timeouts. The
//! configuration file sets them; instance administrators may replace them while running, on every
//! instance at once, and go back to the file's.

use std::{collections::BTreeMap, sync::Arc};

use axum::{Json, extract::State};
use lv_config::RoutingConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ApiResult, Principal, Problem, Res, no_content, ok};
use crate::AppState;

type St = State<Arc<AppState>>;

/// How a deployment is chosen among a model group's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(rename = "RoutingStrategy")]
pub(crate) enum StrategyName {
    /// At random, in proportion to each deployment's weight.
    SimpleShuffle,
    RoundRobin,
    /// The one with the fewest requests in flight.
    LeastBusy,
    /// Among the quickest, by recent latency (time to first token for streams).
    LatencyBased,
    /// The one with the most of its requests and tokens per minute left.
    UsageBased,
    /// The cheapest by its price per token; those without a known price only when none has one.
    CostBased,
}

/// The routing settings that may change while running. Health checks and the random seed are set
/// when the gateway starts, in the configuration file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RoutingSettings")]
pub(crate) struct RouterSettings {
    pub(crate) strategy: StrategyName,
    /// Extra tries after the first, within a model group.
    pub(crate) num_retries: u32,
    /// Retries per error code (`rate_limited`, `timeout`, ...), in place of `num_retries`.
    #[serde(default)]
    pub(crate) retry_policy: BTreeMap<String, u32>,
    /// The first wait before a retry; each later one doubles, with jitter.
    pub(crate) retry_backoff_ms: u64,
    pub(crate) max_backoff_ms: u64,
    /// How long a call may take, for deployments without a timeout of their own.
    pub(crate) timeout_ms: u64,
    /// How long a stream may go quiet, for deployments without a timeout of their own.
    pub(crate) stream_timeout_ms: u64,
    /// Failures a deployment may have in a minute before it cools down.
    pub(crate) allowed_fails: u32,
    /// `allowed_fails` per error code.
    #[serde(default)]
    pub(crate) allowed_fails_policy: BTreeMap<String, u32>,
    pub(crate) cooldown_secs: f64,
    /// Cooldowns double after each failed recovery probe, up to this.
    pub(crate) max_cooldown_secs: f64,
    /// Requests let through to probe a deployment once its cooldown ends.
    pub(crate) half_open_probes: u32,
    /// The model groups each group falls back to, in order.
    #[serde(default)]
    pub(crate) fallbacks: BTreeMap<String, Vec<String>>,
    /// For requests too long for the group, in place of `fallbacks`.
    #[serde(default)]
    pub(crate) context_window_fallbacks: BTreeMap<String, Vec<String>>,
    /// For requests a provider refused on content grounds, in place of `fallbacks`.
    #[serde(default)]
    pub(crate) content_policy_fallbacks: BTreeMap<String, Vec<String>>,
    /// For any group without its own list.
    #[serde(default)]
    pub(crate) default_fallbacks: Vec<String>,
    /// The most fallback groups one request tries.
    pub(crate) max_fallbacks: usize,
    /// Latency-based routing chooses among deployments within this fraction of the quickest.
    pub(crate) latency_buffer: f64,
    /// Route by request tags to deployments with the same tags.
    pub(crate) enable_tag_filtering: bool,
    /// How long a request may wait for capacity when every deployment is at its limit.
    pub(crate) queue_timeout_ms: u64,
    /// How long a request may take in all, retries and fallbacks included; 0 sets no limit.
    #[serde(default)]
    pub(crate) total_timeout_ms: u64,
    /// Other names for model groups: each the group's name, or `{model, hidden}` to leave it out of
    /// model lists.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, Value>")]
    pub(crate) model_group_alias: BTreeMap<String, lv_config::ModelAlias>,
}

impl RouterSettings {
    pub(crate) fn of(r: &RoutingConfig) -> Self {
        Self {
            strategy: match r.strategy {
                lv_config::Strategy::SimpleShuffle => StrategyName::SimpleShuffle,
                lv_config::Strategy::RoundRobin => StrategyName::RoundRobin,
                lv_config::Strategy::LeastBusy => StrategyName::LeastBusy,
                lv_config::Strategy::LatencyBased => StrategyName::LatencyBased,
                lv_config::Strategy::UsageBased => StrategyName::UsageBased,
                lv_config::Strategy::CostBased => StrategyName::CostBased,
            },
            num_retries: r.num_retries,
            retry_policy: r.retry_policy.clone(),
            retry_backoff_ms: r.retry_backoff_ms,
            max_backoff_ms: r.max_backoff_ms,
            timeout_ms: r.timeout_ms,
            stream_timeout_ms: r.stream_timeout_ms,
            allowed_fails: r.allowed_fails,
            allowed_fails_policy: r.allowed_fails_policy.clone(),
            cooldown_secs: r.cooldown_secs,
            max_cooldown_secs: r.max_cooldown_secs,
            half_open_probes: r.half_open_probes,
            fallbacks: r.fallbacks.clone(),
            context_window_fallbacks: r.context_window_fallbacks.clone(),
            content_policy_fallbacks: r.content_policy_fallbacks.clone(),
            default_fallbacks: r.default_fallbacks.clone(),
            max_fallbacks: r.max_fallbacks,
            latency_buffer: r.latency_buffer,
            enable_tag_filtering: r.enable_tag_filtering,
            queue_timeout_ms: r.queue_timeout_ms,
            total_timeout_ms: r.total_timeout_ms,
            model_group_alias: r.model_group_alias.clone(),
        }
    }

    /// These settings over the file's, which keep its health checks and seed.
    pub(crate) fn over(&self, file: &RoutingConfig) -> RoutingConfig {
        RoutingConfig {
            strategy: match self.strategy {
                StrategyName::SimpleShuffle => lv_config::Strategy::SimpleShuffle,
                StrategyName::RoundRobin => lv_config::Strategy::RoundRobin,
                StrategyName::LeastBusy => lv_config::Strategy::LeastBusy,
                StrategyName::LatencyBased => lv_config::Strategy::LatencyBased,
                StrategyName::UsageBased => lv_config::Strategy::UsageBased,
                StrategyName::CostBased => lv_config::Strategy::CostBased,
            },
            num_retries: self.num_retries,
            retry_backoff_ms: self.retry_backoff_ms,
            max_backoff_ms: self.max_backoff_ms,
            timeout_ms: self.timeout_ms,
            stream_timeout_ms: self.stream_timeout_ms,
            allowed_fails: self.allowed_fails,
            cooldown_secs: self.cooldown_secs,
            fallbacks: self.fallbacks.clone(),
            context_window_fallbacks: self.context_window_fallbacks.clone(),
            content_policy_fallbacks: self.content_policy_fallbacks.clone(),
            default_fallbacks: self.default_fallbacks.clone(),
            max_fallbacks: self.max_fallbacks,
            latency_buffer: self.latency_buffer,
            retry_policy: self.retry_policy.clone(),
            allowed_fails_policy: self.allowed_fails_policy.clone(),
            max_cooldown_secs: self.max_cooldown_secs,
            half_open_probes: self.half_open_probes,
            enable_tag_filtering: self.enable_tag_filtering,
            queue_timeout_ms: self.queue_timeout_ms,
            total_timeout_ms: self.total_timeout_ms,
            model_group_alias: self.model_group_alias.clone(),
            seed: file.seed,
            health_check: file.health_check.clone(),
        }
    }
}

/// Error codes a retry or cooldown count can be set for: failures put down to the deployment.
pub(crate) const DEPLOYMENT_ERRORS: [&str; 8] = [
    "rate_limited",
    "timeout",
    "api_connection_error",
    "service_unavailable",
    "internal_server_error",
    "authentication_failed",
    "permission_denied",
    "not_found",
];

#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "RoutingSettingsView")]
pub(crate) struct RouterSettingsView {
    /// The settings in use.
    pub(crate) settings: RouterSettings,
    /// `file`, or `runtime` when saved while running.
    pub(crate) source: String,
    /// The configuration file's, which `DELETE` goes back to.
    pub(crate) file: RouterSettings,
    pub(crate) updated_by: Option<String>,
    pub(crate) updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The model groups there are, for fallbacks.
    pub(crate) groups: Vec<String>,
    /// The error codes `retry_policy` and `allowed_fails_policy` take.
    pub(crate) error_codes: Vec<String>,
    /// Whether deployments whose last health check failed are skipped (set in the file).
    pub(crate) exclude_unhealthy: bool,
}

/// The model groups requests can name, the file's and those added while running.
fn groups(st: &AppState) -> Vec<String> {
    let mut names = st.engine.models();
    names.sort();
    names.dedup();
    names
}

async fn view(st: &AppState) -> Result<RouterSettingsView, Problem> {
    let saved = match &st.store {
        Some(store) => store.router_settings().await?,
        None => None,
    };
    let settings = match saved.as_ref().and_then(|s| serde_json::from_value::<RouterSettings>(s.settings.clone()).ok())
    {
        Some(s) => s,
        None => RouterSettings::of(&st.routing_config),
    };
    Ok(RouterSettingsView {
        settings,
        source: if saved.is_some() { "runtime" } else { "file" }.into(),
        file: RouterSettings::of(&st.routing_config),
        updated_by: saved.as_ref().map(|s| s.updated_by.clone()),
        updated_at: saved.as_ref().map(|s| s.updated_at),
        groups: groups(st),
        error_codes: DEPLOYMENT_ERRORS.iter().map(|c| c.to_string()).collect(),
        exclude_unhealthy: st.engine.routing().exclude_unhealthy,
    })
}

pub(crate) async fn settings(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    ok(view(&st).await?)
}

/// Replaces the routing settings on every instance, once checked as the file's are.
pub(crate) async fn put_settings(State(st): St, p: Principal, Json(body): Json<Value>) -> ApiResult {
    p.require("deployments:write", "models:read", Res::Instance)?;
    let s = p.db()?;
    let settings: RouterSettings =
        serde_json::from_value(body).map_err(|e| Problem::invalid(format!("not routing settings: {e}")))?;
    let routing = settings.over(&st.routing_config);
    let known = groups(&st);
    let mut problems = routing.problems(&|name| known.iter().any(|g| g == name));
    for (field, map) in
        [("retry_policy", &settings.retry_policy), ("allowed_fails_policy", &settings.allowed_fails_policy)]
    {
        for code in map.keys().filter(|c| !DEPLOYMENT_ERRORS.contains(&c.as_str())) {
            if lv_types::ErrorKind::from_code(code).is_some() {
                problems.push(format!(
                    "routing.{field}: `{code}` is the request's fault, so it is never retried or counted"
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let before = view(&st).await?.settings;
    let value = serde_json::to_value(&settings).map_err(|_| Problem::invalid("cannot save these settings"))?;
    let before = serde_json::to_value(&before).unwrap_or(Value::Null);
    s.put_router_settings(&p.actor(), &value, &before).await?;
    apply(&st, Some(value));
    ok(view(&st).await?)
}

/// Goes back to the configuration file's routing settings, on every instance.
pub(crate) async fn delete_settings(State(st): St, p: Principal) -> ApiResult {
    p.require("deployments:write", "models:read", Res::Instance)?;
    if !p.db()?.delete_router_settings(&p.actor()).await? {
        return Err(Problem::not_found());
    }
    apply(&st, None);
    no_content()
}

/// Puts these saved settings in use, or the file's for `None`, unless they already are.
fn apply(st: &AppState, saved: Option<Value>) {
    let mut applied = st.routing_applied.lock().unwrap();
    if *applied == saved {
        return;
    }
    let routing = match &saved {
        None => st.routing_config.clone(),
        Some(value) => match serde_json::from_value::<RouterSettings>(value.clone()) {
            Ok(settings) => settings.over(&st.routing_config),
            Err(e) => {
                tracing::error!(error = %e, "cannot read the routing settings saved at run time; those in use stay");
                return;
            }
        },
    };
    st.engine.set_routing(&routing);
    *applied = saved;
}

/// Puts the routing settings saved at run time in use, or the file's once they are removed. On a
/// failure to read the database, those in use stay.
pub(crate) async fn refresh(st: &AppState) {
    let Some(store) = &st.store else { return };
    match store.router_settings().await {
        Ok(saved) => apply(st, saved.map(|s| s.settings)),
        Err(e) => tracing::warn!(error = %e, "cannot load the routing settings; those in use stay"),
    }
}
