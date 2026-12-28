//! What operators can see from outside: Prometheus metrics at `/metrics`, and traces sent over OTLP.
//!
//! Neither ever carries what was said in a request. Metric labels come from configuration and not from
//! callers, so a caller cannot add series by inventing model names.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use lv_config::{MetricLabel, MetricsConfig, TracingConfig};
use lv_router::BreakerState;
use lv_store::UsageEvent;
use opentelemetry::{
    propagation::TextMapPropagator,
    trace::{TraceContextExt, TracerProvider},
};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{Resource, propagation::TraceContextPropagator, trace as sdk};
use prometheus::{
    CounterVec, Encoder, Gauge, GaugeVec, HistogramOpts, HistogramVec, IntCounterVec, IntGauge, IntGaugeVec, Opts,
    Registry, TextEncoder,
};
use tracing::{Instrument, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

use crate::{AppState, auth::constant_time_eq};

const LATENCY_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0];
const QUEUE_BUCKETS: &[f64] = &[0.001, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 30.0];
/// Upstream error codes kept as labels, past which they count as `other`: providers choose them.
const MOST_ERROR_CODES: usize = 64;
/// How long a scrape waits on anything it asks.
const SCRAPE_WAIT: Duration = Duration::from_secs(2);

fn tenant_label(label: MetricLabel) -> &'static str {
    match label {
        MetricLabel::Key => "key",
        MetricLabel::Team => "team",
        MetricLabel::Project => "project",
        MetricLabel::Organization => "organization",
    }
}

pub(crate) struct Metrics {
    registry: Registry,
    tenants: Vec<MetricLabel>,
    key_gauges: bool,
    requests: IntCounterVec,
    errors: IntCounterVec,
    duration: HistogramVec,
    first_token: HistogramVec,
    queued: HistogramVec,
    tokens: IntCounterVec,
    spend: CounterVec,
    retries: IntCounterVec,
    cache_requests: IntCounterVec,
    cache_errors: IntCounterVec,
    cache_saved_tokens: IntCounterVec,
    cache_saved_spend: CounterVec,
    fallbacks: IntCounterVec,
    auth_failures: IntCounterVec,
    key_spend: GaugeVec,
    key_limit: GaugeVec,
    deployment_state: IntGaugeVec,
    deployment_in_flight: IntGaugeVec,
    deployment_cooldown: GaugeVec,
    deployment_healthy: IntGaugeVec,
    deployment_requests_minute: IntGaugeVec,
    group_deployments: IntGaugeVec,
    group_available: IntGaugeVec,
    service_up: IntGaugeVec,
    service_seconds: GaugeVec,
    usage_events: IntGaugeVec,
    usage_queue: IntGauge,
    usage_files: IntGauge,
    exports: IntGaugeVec,
    export_backlog: IntGaugeVec,
    guardrail_checks: IntCounterVec,
    guardrail_seconds: HistogramVec,
    error_codes: Mutex<HashSet<String>>,
}

impl Metrics {
    pub(crate) fn new(config: &MetricsConfig) -> Result<Self, String> {
        let registry = Registry::new();
        let bad = |e: prometheus::Error| e.to_string();
        let tenants = config.labels.clone();
        let with_tenants = |base: &[&'static str]| -> Vec<&'static str> {
            base.iter().copied().chain(tenants.iter().map(|l| tenant_label(*l))).collect()
        };
        macro_rules! counter {
            ($name:literal, $help:literal, $labels:expr) => {{
                let m = IntCounterVec::new(Opts::new($name, $help), $labels).map_err(bad)?;
                registry.register(Box::new(m.clone())).map_err(bad)?;
                m
            }};
        }
        macro_rules! float_gauge {
            ($name:literal, $help:literal, $labels:expr) => {{
                let m = GaugeVec::new(Opts::new($name, $help), $labels).map_err(bad)?;
                registry.register(Box::new(m.clone())).map_err(bad)?;
                m
            }};
        }
        macro_rules! gauge {
            ($name:literal, $help:literal, $labels:expr) => {{
                let m = IntGaugeVec::new(Opts::new($name, $help), $labels).map_err(bad)?;
                registry.register(Box::new(m.clone())).map_err(bad)?;
                m
            }};
        }
        macro_rules! histogram {
            ($name:literal, $help:literal, $labels:expr, $buckets:expr) => {{
                let opts = HistogramOpts::new($name, $help).buckets($buckets.to_vec());
                let m = HistogramVec::new(opts, $labels).map_err(bad)?;
                registry.register(Box::new(m.clone())).map_err(bad)?;
                m
            }};
        }
        let requests = counter!(
            "llmvega_requests_total",
            "Model calls finished, by how they ended",
            &with_tenants(&["call_type", "model", "provider", "status", "http_status"])
        );
        let errors = counter!(
            "llmvega_request_errors_total",
            "Failed model calls, by error code",
            &["call_type", "model", "provider", "error_code"]
        );
        let duration = histogram!(
            "llmvega_request_duration_seconds",
            "Time from receiving a model call to finishing it",
            &["call_type", "model", "provider", "stream"],
            LATENCY_BUCKETS
        );
        let first_token = histogram!(
            "llmvega_time_to_first_token_seconds",
            "Time from receiving a streaming call to its first text",
            &["call_type", "model", "provider"],
            LATENCY_BUCKETS
        );
        let queued = histogram!(
            "llmvega_queue_wait_seconds",
            "Time spent waiting for a deployment with capacity",
            &["model"],
            QUEUE_BUCKETS
        );
        let tokens = counter!(
            "llmvega_tokens_total",
            "Tokens by kind. `estimated` is true where a provider never said",
            &with_tenants(&["model", "provider", "kind", "estimated"])
        );
        let spend = {
            let labels = with_tenants(&["model", "provider"]);
            let m = CounterVec::new(
                Opts::new(
                    "llmvega_spend_total",
                    "Cost of model calls, for graphs. Budgets use exact decimals, kept elsewhere",
                ),
                &labels,
            )
            .map_err(bad)?;
            registry.register(Box::new(m.clone())).map_err(bad)?;
            m
        };
        let retries = counter!("llmvega_retries_total", "Attempts past a call's first", &["model"]);
        let cache_requests =
            counter!("llmvega_cache_requests_total", "Cache lookups: hit, partial, miss or bypass", &["result"]);
        let cache_errors = counter!("llmvega_cache_errors_total", "What went wrong with the response cache", &["kind"]);
        let cache_saved_tokens =
            counter!("llmvega_cache_saved_tokens_total", "Tokens the response cache spared", &["model"]);
        let cache_saved_spend = {
            let m = CounterVec::new(
                Opts::new("llmvega_cache_saved_spend_total", "Cost the response cache spared, for graphs"),
                &["model"],
            )
            .map_err(bad)?;
            registry.register(Box::new(m.clone())).map_err(bad)?;
            m
        };
        let fallbacks = counter!("llmvega_fallbacks_total", "Moves to a fallback group, by the one moved to", &["to"]);
        let auth_failures =
            counter!("llmvega_auth_failures_total", "Requests refused before knowing who sent them", &["reason"]);
        let key_spend = float_gauge!("llmvega_key_budget_spend", "Spent of a key's own budget", &["key"]);
        let key_limit = float_gauge!("llmvega_key_budget_limit", "The limit of a key's own budget", &["key"]);
        let deployment_labels = &["deployment", "model", "provider"];
        let deployment_state = gauge!(
            "llmvega_deployment_state",
            "1 for the state a deployment's breaker is in",
            &["deployment", "model", "provider", "state"]
        );
        let deployment_in_flight =
            gauge!("llmvega_deployment_in_flight", "Calls open on a deployment", deployment_labels);
        let deployment_cooldown =
            float_gauge!("llmvega_deployment_cooldown_seconds", "Time left cooling down", deployment_labels);
        let deployment_healthy =
            gauge!("llmvega_deployment_healthy", "Result of the last health check, where they run", deployment_labels);
        let deployment_requests_minute =
            gauge!("llmvega_deployment_requests_this_minute", "Requests counted this minute", deployment_labels);
        let group_deployments = gauge!("llmvega_model_deployments", "Deployments a model group has", &["model"]);
        let group_available =
            gauge!("llmvega_model_deployments_available", "Deployments of a group not cooling down", &["model"]);
        let service_up = gauge!("llmvega_service_up", "1 if a service answered the last scrape", &["service"]);
        let service_seconds = float_gauge!(
            "llmvega_service_check_seconds",
            "How long a service took to answer the last scrape",
            &["service"]
        );
        let usage_events = gauge!(
            "llmvega_usage_events",
            "Usage events since this process started, by what became of them",
            &["outcome"]
        );
        let usage_queue = IntGauge::new("llmvega_usage_queue_depth", "Usage events waiting in memory").map_err(bad)?;
        registry.register(Box::new(usage_queue.clone())).map_err(bad)?;
        let usage_files =
            IntGauge::new("llmvega_usage_wal_files", "Local files of usage events waiting to be sent").map_err(bad)?;
        registry.register(Box::new(usage_files.clone())).map_err(bad)?;
        let exports = gauge!(
            "llmvega_export_events",
            "Request logs sent on by this process since it started, by destination and what became of them",
            &["destination", "outcome"]
        );
        let export_backlog = gauge!(
            "llmvega_export_backlog",
            "Request logs a destination has yet to be sent, across instances",
            &["destination"]
        );
        let up_since = Gauge::new("llmvega_start_time_seconds", "When this process started").map_err(bad)?;
        registry.register(Box::new(up_since.clone())).map_err(bad)?;
        up_since.set(chrono::Utc::now().timestamp() as f64);
        let build =
            IntGaugeVec::new(Opts::new("llmvega_build_info", "The running version"), &["version"]).map_err(bad)?;
        registry.register(Box::new(build.clone())).map_err(bad)?;
        build.with_label_values(&[env!("CARGO_PKG_VERSION")]).set(1);
        let guardrail_checks = counter!(
            "llmvega_guardrail_checks_total",
            "Looks by guardrails, by what came of them: allowed, blocked, masked, skipped or failed",
            &["guardrail", "phase", "result"]
        );
        let guardrail_seconds = histogram!(
            "llmvega_guardrail_seconds",
            "How long each guardrail took to answer",
            &["guardrail", "phase"],
            [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5]
        );
        Ok(Self {
            guardrail_checks,
            guardrail_seconds,
            registry,
            tenants,
            key_gauges: config.key_budget_gauges,
            requests,
            errors,
            duration,
            first_token,
            queued,
            tokens,
            spend,
            retries,
            cache_requests,
            cache_errors,
            cache_saved_tokens,
            cache_saved_spend,
            fallbacks,
            auth_failures,
            key_spend,
            key_limit,
            deployment_state,
            deployment_in_flight,
            deployment_cooldown,
            deployment_healthy,
            deployment_requests_minute,
            group_deployments,
            group_available,
            service_up,
            service_seconds,
            usage_events,
            usage_queue,
            usage_files,
            exports,
            export_backlog,
            error_codes: Mutex::default(),
        })
    }

    fn tenant_values(&self, event: &UsageEvent) -> Vec<String> {
        let text = |id: Option<Uuid>| id.map_or_else(|| "none".to_string(), |id| id.to_string());
        self.tenants
            .iter()
            .map(|label| match label {
                MetricLabel::Key => text(event.api_key_id),
                MetricLabel::Team => text(event.team_id),
                MetricLabel::Project => text(event.project_id),
                MetricLabel::Organization => text(event.organization_id),
            })
            .collect()
    }

    /// A provider's error code, as far as it can be trusted to be one of a few.
    fn error_code(&self, code: &str) -> String {
        let valid = code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
        if !valid {
            return "other".into();
        }
        let mut known = self.error_codes.lock().unwrap();
        if known.contains(code) || known.len() < MOST_ERROR_CODES {
            known.insert(code.to_string());
            code.to_string()
        } else {
            "other".into()
        }
    }

    /// Counts one finished request. Called once for each.
    pub(crate) fn observe(&self, event: &UsageEvent, queued: Duration) {
        let model = event.model_group.as_deref().unwrap_or("none");
        let provider = event.provider.as_deref().unwrap_or("none");
        let call = event.call_type.as_str();
        let tenants = self.tenant_values(event);
        let tenant_refs = tenants.iter().map(String::as_str);
        let status = event.http_status.to_string();
        let labels: Vec<&str> = [call, model, provider, event.status.as_str(), status.as_str()]
            .into_iter()
            .chain(tenant_refs.clone())
            .collect();
        self.requests.with_label_values(&labels).inc();
        if event.status == "error" {
            let code = self.error_code(event.error_code.as_deref().unwrap_or("unknown"));
            self.errors.with_label_values(&[call, model, provider, code.as_str()]).inc();
        }
        let seconds = |from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>| {
            (to - from).as_seconds_f64().max(0.0)
        };
        self.duration
            .with_label_values(&[call, model, provider, if event.stream { "true" } else { "false" }])
            .observe(seconds(event.started_at, event.ended_at));
        if let Some(first) = event.first_token_at {
            self.first_token.with_label_values(&[call, model, provider]).observe(seconds(event.started_at, first));
        }
        if !queued.is_zero() {
            self.queued.with_label_values(&[model]).observe(queued.as_secs_f64());
        }
        let estimated = if event.usage_estimated { "true" } else { "false" };
        for (kind, count) in [
            ("prompt", event.prompt_tokens),
            ("completion", event.completion_tokens),
            ("cache_read", event.cache_read_tokens),
            ("cache_write", event.cache_write_tokens),
            ("reasoning", event.reasoning_tokens),
        ] {
            if count > 0 {
                let labels: Vec<&str> =
                    [model, provider, kind, estimated].into_iter().chain(tenant_refs.clone()).collect();
                self.tokens.with_label_values(&labels).inc_by(count);
            }
        }
        if let Some(cost) = event.cost.and_then(|c| f64::try_from(c).ok()).filter(|c| *c > 0.0) {
            let labels: Vec<&str> = [model, provider].into_iter().chain(tenant_refs).collect();
            self.spend.with_label_values(&labels).inc_by(cost);
        }
        if event.saved_tokens > 0 {
            self.cache_saved_tokens.with_label_values(&[model]).inc_by(event.saved_tokens);
        }
        if let Some(saved) = event.saved_cost.and_then(|c| f64::try_from(c).ok()).filter(|c| *c > 0.0) {
            self.cache_saved_spend.with_label_values(&[model]).inc_by(saved);
        }
        if event.attempts > 1 {
            self.retries.with_label_values(&[model]).inc_by(u64::from(event.attempts - 1));
        }
        for to in &event.fallbacks {
            self.fallbacks.with_label_values(&[to.as_str()]).inc();
        }
    }

    /// States where a key stands against its own budget, in the budget's currency.
    pub(crate) fn cache_result(&self, result: &str) {
        self.cache_requests.with_label_values(&[result]).inc();
    }

    pub(crate) fn guardrail(&self, guardrail: &str, phase: &str, result: &str, ms: u64) {
        self.guardrail_checks.with_label_values(&[guardrail, phase, result]).inc();
        self.guardrail_seconds.with_label_values(&[guardrail, phase]).observe(ms as f64 / 1000.0);
    }

    pub(crate) fn cache_error(&self, kind: &str) {
        self.cache_errors.with_label_values(&[kind]).inc();
    }

    pub(crate) fn observe_key_budget(&self, key: Option<Uuid>, spent: f64, limit: Option<f64>) {
        let Some(key) = key.filter(|_| self.key_gauges) else {
            return;
        };
        let key = key.to_string();
        self.key_spend.with_label_values(&[key.as_str()]).set(spent);
        if let Some(limit) = limit {
            self.key_limit.with_label_values(&[key.as_str()]).set(limit);
        }
    }

    pub(crate) fn auth_failed(&self, reason: &str) {
        self.auth_failures.with_label_values(&[reason]).inc();
    }

    async fn refresh_deployments(&self, state: &AppState) {
        let Ok(views) = tokio::time::timeout(SCRAPE_WAIT, state.engine.deployments()).await else {
            return;
        };
        for gauge in [
            &self.deployment_state,
            &self.deployment_in_flight,
            &self.deployment_healthy,
            &self.deployment_requests_minute,
            &self.group_deployments,
            &self.group_available,
        ] {
            gauge.reset();
        }
        self.deployment_cooldown.reset();
        let now = lv_router::now_ms();
        let mut groups: HashMap<&str, (i64, i64)> = HashMap::new();
        for view in &views {
            let labels = [view.id.as_str(), view.group.as_str(), view.provider.as_str()];
            let status = &view.status;
            for (state, is) in [
                ("closed", status.breaker == BreakerState::Closed),
                ("open", status.breaker == BreakerState::Open),
                ("half_open", status.breaker == BreakerState::HalfOpen),
            ] {
                self.deployment_state.with_label_values(&[labels[0], labels[1], labels[2], state]).set(i64::from(is));
            }
            self.deployment_in_flight.with_label_values(&labels).set(i64::from(status.in_flight));
            let cooling = status.cooldown_remaining(now);
            self.deployment_cooldown.with_label_values(&labels).set(cooling.map_or(0.0, |left| left.as_secs_f64()));
            if let Some(health) = &status.health {
                self.deployment_healthy.with_label_values(&labels).set(i64::from(health.healthy));
            }
            self.deployment_requests_minute.with_label_values(&labels).set(status.minute_requests as i64);
            let entry = groups.entry(view.group.as_str()).or_default();
            entry.0 += 1;
            entry.1 += i64::from(cooling.is_none());
        }
        for (group, (total, available)) in groups {
            self.group_deployments.with_label_values(&[group]).set(total);
            self.group_available.with_label_values(&[group]).set(available);
        }
    }

    fn set_service(&self, name: &str, up: bool, took: Duration) {
        self.service_up.with_label_values(&[name]).set(i64::from(up));
        self.service_seconds.with_label_values(&[name]).set(took.as_secs_f64());
    }

    async fn refresh_services(&self, state: &AppState) {
        if let Some(store) = &state.store {
            let started = Instant::now();
            let up = matches!(tokio::time::timeout(SCRAPE_WAIT, store.ping()).await, Ok(Ok(())));
            self.set_service("database", up, started.elapsed());
        }
        let started = Instant::now();
        let up = matches!(tokio::time::timeout(SCRAPE_WAIT, state.engine.state_ok()).await, Ok(Ok(())));
        self.set_service("routing_state", up, started.elapsed());
    }

    fn refresh_usage(&self, state: &AppState) {
        let Some(usage) = &state.usage else {
            return;
        };
        let stats = usage.stats();
        for (outcome, count) in [
            ("emitted", stats.emitted),
            ("written", stats.written),
            ("kept_on_disk", stats.kept_on_disk),
            ("lost", stats.lost),
        ] {
            self.usage_events.with_label_values(&[outcome]).set(count as i64);
        }
        self.usage_queue.set(stats.queued as i64);
        self.usage_files.set(stats.waiting_files as i64);
    }

    /// Destinations from the configuration or set up for every request are labelled by name; an
    /// organization's or a team's, whose names their owners choose, are counted together as
    /// `organization` or `team`, so that labels come only from the configuration.
    async fn refresh_exports(&self, state: &AppState) {
        let Some(hub) = &state.exports else {
            return;
        };
        let label = |owner: lv_observability::Owner, name: &str| match owner {
            lv_observability::Owner::Instance => name.to_string(),
            lv_observability::Owner::Organization(_) => "organization".to_string(),
            lv_observability::Owner::Team(_) => "team".to_string(),
        };
        let stats = hub.stats();
        let mut totals: std::collections::BTreeMap<(String, &str), u64> = Default::default();
        let mut labels_of = std::collections::HashMap::new();
        for s in &stats {
            let name = label(s.owner, &s.name);
            labels_of.insert(s.id.clone(), name.clone());
            for (outcome, count) in [
                ("delivered", s.delivered),
                ("dead_lettered", s.dead_lettered),
                ("failed_attempts", s.failed_attempts),
                ("dropped", s.dropped),
            ] {
                *totals.entry((name.clone(), outcome)).or_default() += count;
            }
        }
        self.exports.reset();
        for ((name, outcome), count) in totals {
            self.exports.with_label_values(&[name.as_str(), outcome]).set(count as i64);
        }
        let backlog = tokio::time::timeout(SCRAPE_WAIT, hub.backlog()).await.unwrap_or_default();
        let mut waiting: std::collections::BTreeMap<String, u64> = Default::default();
        for (id, count) in backlog {
            if let Some(name) = labels_of.get(&id) {
                *waiting.entry(name.clone()).or_default() += count;
            }
        }
        self.export_backlog.reset();
        for (name, count) in waiting {
            self.export_backlog.with_label_values(&[name.as_str()]).set(count as i64);
        }
    }

    fn encode(&self) -> Result<String, String> {
        let mut out = Vec::new();
        TextEncoder::new().encode(&self.registry.gather(), &mut out).map_err(|e| e.to_string())?;
        String::from_utf8(out).map_err(|e| e.to_string())
    }
}

/// `GET /metrics`.
pub(crate) async fn scrape(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(metrics) = &state.metrics else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(expected) = &state.metrics_token {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default();
        if !constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    tokio::join!(
        metrics.refresh_deployments(&state),
        metrics.refresh_services(&state),
        metrics.refresh_exports(&state)
    );
    metrics.refresh_usage(&state);
    match metrics.encode() {
        Ok(text) => ([(header::CONTENT_TYPE, TextEncoder::new().format_type().to_string())], text).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "cannot write metrics");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Traces
// ---------------------------------------------------------------------------------------------

struct HeaderReader<'a>(&'a HeaderMap);

impl opentelemetry::propagation::Extractor for HeaderReader<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

/// Runs a request inside a span that carries on any trace the caller started, and says which it is.
pub(crate) async fn trace_request(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    if !state.tracing_enabled {
        return next.run(request).await;
    }
    let route = request.extensions().get::<MatchedPath>().map_or("", |p| p.as_str()).to_string();
    let span = tracing::info_span!(
        "request",
        otel.kind = "server",
        otel.name = %format!("{} {route}", request.method()),
        http.request.method = %request.method(),
        http.route = %route,
        http.response.status_code = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let parent = TraceContextPropagator::new().extract(&HeaderReader(request.headers()));
    if parent.span().span_context().is_valid() {
        let _ = span.set_parent(parent);
    }
    let trace_id = span_trace_id(&span);
    let mut response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "error");
    }
    if let Some(value) = trace_id.and_then(|id| HeaderValue::from_str(&id).ok()) {
        response.headers_mut().insert("x-llmvega-trace-id", value);
    }
    response
}

fn span_trace_id(span: &Span) -> Option<String> {
    let context = span.context();
    let reference = context.span();
    let span_context = reference.span_context();
    span_context.is_valid().then(|| span_context.trace_id().to_string())
}

/// The current trace, if this request is in one.
pub(crate) fn current_trace_id() -> Option<String> {
    span_trace_id(&Span::current())
}

/// The value of `traceparent` for a call being made now.
fn current_traceparent() -> Option<String> {
    let mut headers = HashMap::new();
    TraceContextPropagator::new().inject_context(&Span::current().context(), &mut headers);
    headers.remove("traceparent")
}

/// A layer that sends spans of this program to `provider`. Spans at info level hold no request
/// content; their events are logs, which hold no message from a provider at that level either.
pub fn trace_layer<S>(
    provider: &sdk::SdkTracerProvider,
    service_name: &str,
) -> impl tracing_subscriber::Layer<S> + use<S>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    use tracing_subscriber::Layer as _;
    let targets = tracing_subscriber::filter::Targets::new()
        .with_target("lv_gateway", tracing::Level::INFO)
        .with_target("lv_router", tracing::Level::INFO)
        .with_target("lv_core", tracing::Level::INFO);
    tracing_opentelemetry::layer().with_tracer(provider.tracer(service_name.to_string())).with_filter(targets)
}

/// Sets up sending spans to the configured collector. The answer is to be shut down on the way out,
/// which sends what is still waiting.
pub fn tracer_provider(config: &TracingConfig) -> Result<sdk::SdkTracerProvider, String> {
    let endpoint = config.otlp_endpoint.clone().ok_or("tracing needs `otlp_endpoint`")?;
    let headers = config.otlp_headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // Spans leave from a thread of their own, with a blocking client, which panics if it is made inside
    // an async runtime as this may be.
    let exporter = std::thread::spawn(move || {
        opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .with_headers(headers)
            .with_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("cannot set up sending traces: {e}"))
    })
    .join()
    .map_err(|_| "cannot set up sending traces".to_string())??;
    Ok(tracer_provider_with(exporter, config))
}

/// The same, sending spans to `exporter`.
pub fn tracer_provider_with(
    exporter: impl sdk::SpanExporter + 'static,
    config: &TracingConfig,
) -> sdk::SdkTracerProvider {
    sdk::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_sampler(sdk::Sampler::ParentBased(Box::new(sdk::Sampler::TraceIdRatioBased(config.sample_ratio))))
        .with_resource(Resource::builder().with_service_name(config.service_name.clone()).build())
        .build()
}

/// Has provider calls carry `traceparent`, for `tracing.propagate_upstream`.
pub fn send_trace_context_upstream() {
    lv_core::send_trace_header_from(current_traceparent);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_cannot_add_error_codes_without_end() {
        let metrics = Metrics::new(&MetricsConfig::default()).unwrap();
        assert_eq!(metrics.error_code("rate_limit_exceeded"), "rate_limit_exceeded");
        assert_eq!(metrics.error_code("has a space"), "other");
        assert_eq!(metrics.error_code(&"x".repeat(65)), "other");
        for i in 0..(MOST_ERROR_CODES * 2) {
            metrics.error_code(&format!("code_{i}"));
        }
        assert_eq!(metrics.error_codes.lock().unwrap().len(), MOST_ERROR_CODES);
        assert_eq!(metrics.error_code("yet_another"), "other");
        assert_eq!(metrics.error_code("rate_limit_exceeded"), "rate_limit_exceeded", "those known stay");
    }
}
