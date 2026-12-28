//! How this instance and its deployments are doing, for the people who run it.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ApiResult, Principal, Problem, Res, ok};
use crate::AppState;

type St = State<Arc<AppState>>;

/// The longest a service is given to answer before it counts as down.
const SERVICE_WAIT: Duration = Duration::from_secs(2);

/// The result of a deployment's latest health check.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HealthCheck {
    pub healthy: bool,
    /// When it ran, in milliseconds since the Unix epoch.
    pub checked_at_ms: u64,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// How one deployment is doing, as this instance's router sees it.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DeploymentHealth {
    pub id: String,
    pub model_group: String,
    pub provider: String,
    pub model: String,
    /// `closed` while it takes requests; `open` while it cools down after failing; `half_open`
    /// while a few requests try it again.
    pub breaker: String,
    pub cooldown_remaining_ms: Option<u64>,
    pub in_flight: u32,
    /// A moving average over recent requests that succeeded.
    pub latency_ms: Option<f64>,
    /// Time to first token, of recent streams.
    pub ttft_ms: Option<f64>,
    pub recent_failures: u32,
    pub requests_this_minute: u64,
    pub tokens_this_minute: u64,
    /// `null` until it has been checked.
    pub health: Option<HealthCheck>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DeploymentHealthList {
    pub data: Vec<DeploymentHealth>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn breaker_name(b: lv_router::BreakerState) -> &'static str {
    match b {
        lv_router::BreakerState::Closed => "closed",
        lv_router::BreakerState::Open => "open",
        lv_router::BreakerState::HalfOpen => "half_open",
    }
}

async fn deployments(st: &AppState) -> DeploymentHealthList {
    let now = now_ms();
    let data = st
        .engine
        .deployments()
        .await
        .into_iter()
        .map(|d| {
            let s = &d.status;
            DeploymentHealth {
                breaker: breaker_name(s.breaker).into(),
                cooldown_remaining_ms: s.cooldown_remaining(now).map(|r| r.as_millis() as u64),
                in_flight: s.in_flight,
                latency_ms: s.latency_ms,
                ttft_ms: s.ttft_ms,
                recent_failures: s.recent_failures,
                requests_this_minute: s.minute_requests,
                tokens_this_minute: s.minute_tokens,
                health: s.health.as_ref().map(|h| HealthCheck {
                    healthy: h.healthy,
                    checked_at_ms: h.checked_at_ms,
                    latency_ms: h.latency_ms,
                    error: h.error.clone(),
                }),
                id: d.id,
                model_group: d.group,
                provider: d.provider,
                model: d.model,
            }
        })
        .collect();
    DeploymentHealthList { data }
}

/// `GET /admin/v1/deployments/health`: routing state and the latest health check per deployment.
pub(crate) async fn deployments_health(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    ok(deployments(&st).await)
}

/// `POST /admin/v1/deployments/health:check`: probes every deployment now.
pub(crate) async fn run_health_checks(State(st): St, p: Principal) -> ApiResult {
    p.require("deployments:write", "models:read", Res::Instance)?;
    let reports = st.engine.run_health_checks().await;
    crate::instances::record(&st, &reports).await;
    ok(deployments(&st).await)
}

/// Whether one service this instance depends on answered.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ServiceCheck {
    /// `database`, `routing_state` or `rate_limit_counters`.
    pub name: String,
    pub up: bool,
    pub took_ms: f64,
    pub error: Option<String>,
}

/// What became of the records of what requests did, since this instance started.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct UsageRecords {
    pub emitted: u64,
    pub written: u64,
    /// Kept on this instance's disk while the database could not take them, to be written later.
    pub kept_on_disk: u64,
    /// Neither written nor kept: these requests are missing from usage and the request log.
    pub lost: u64,
    /// Waiting in memory to be written.
    pub queued: usize,
    /// Files on disk still to be written.
    pub waiting_files: usize,
}

/// How a log destination's deliveries from this instance have gone.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DestinationStatus {
    pub id: String,
    pub name: String,
    /// `instance`, `organization` or `team`.
    pub owner: String,
    pub owner_id: Option<uuid::Uuid>,
    pub kind: String,
    pub delivered: u64,
    /// Given up on after every retry.
    pub dead_lettered: u64,
    pub failed_attempts: u64,
    /// Dropped because too many were waiting.
    pub dropped: u64,
    /// Waiting to be delivered, across every instance.
    pub waiting: u64,
}

/// How the instance that answered is doing.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct InstanceStatus {
    pub version: String,
    pub started_at: DateTime<Utc>,
    /// False while it drains before shutting down, when it takes no new requests.
    pub ready: bool,
    pub services: Vec<ServiceCheck>,
    /// `null` without a database, when nothing is recorded.
    pub usage_records: Option<UsageRecords>,
    /// Present for those who may read log destinations on the whole instance.
    pub log_destinations: Option<Vec<DestinationStatus>>,
}

async fn check<F>(name: &str, call: F) -> ServiceCheck
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let started = Instant::now();
    let outcome = tokio::time::timeout(SERVICE_WAIT, call).await;
    let took_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (up, error) = match outcome {
        Ok(Ok(())) => (true, None),
        Ok(Err(e)) => (false, Some(e)),
        Err(_) => (false, Some(format!("no answer within {} seconds", SERVICE_WAIT.as_secs()))),
    };
    ServiceCheck { name: name.into(), up, took_ms, error }
}

/// `GET /admin/v1/status`.
pub(crate) async fn instance_status(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let mut services = vec![];
    if let Some(store) = &st.store {
        services.push(
            check("database", async {
                store.ping().await.map_err(|e| {
                    tracing::warn!(error = %e, "the database did not answer a status check");
                    "cannot reach the database".to_string()
                })
            })
            .await,
        );
    }
    services.push(check("routing_state", st.engine.state_ok()).await);
    if let Some(limits) = &st.rate_limits
        && let Some(outcome) = limits.shared_counters().await
    {
        services.push(check("rate_limit_counters", async { outcome }).await);
    }
    let usage_records = st.usage.as_ref().map(|u| {
        let s = u.stats();
        UsageRecords {
            emitted: s.emitted,
            written: s.written,
            kept_on_disk: s.kept_on_disk,
            lost: s.lost,
            queued: s.queued,
            waiting_files: s.waiting_files,
        }
    });
    let log_destinations = match &st.exports {
        Some(hub) if p.has("logs:read", Res::Instance) => {
            let waiting = tokio::time::timeout(SERVICE_WAIT, hub.backlog()).await.unwrap_or_default();
            let mut out: Vec<DestinationStatus> = hub
                .stats()
                .into_iter()
                .map(|s| {
                    let (owner, owner_id) = match s.owner {
                        lv_observability::Owner::Instance => ("instance", None),
                        lv_observability::Owner::Organization(o) => ("organization", Some(o)),
                        lv_observability::Owner::Team(t) => ("team", Some(t)),
                    };
                    DestinationStatus {
                        waiting: waiting.get(&s.id).copied().unwrap_or(0),
                        id: s.id,
                        name: s.name,
                        owner: owner.into(),
                        owner_id,
                        kind: s.kind.into(),
                        delivered: s.delivered,
                        dead_lettered: s.dead_lettered,
                        failed_attempts: s.failed_attempts,
                        dropped: s.dropped,
                    }
                })
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Some(out)
        }
        _ => None,
    };
    ok(InstanceStatus {
        version: env!("CARGO_PKG_VERSION").into(),
        started_at: st.started_at,
        ready: crate::instances::is_ready(&st),
        services,
        usage_records,
        log_destinations,
    })
}

/// One instance of the gateway, as it last said it was doing.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct InstanceView {
    #[serde(flatten)]
    pub instance: lv_store::InstanceRow,
    /// `up`; `draining` before it shuts down or when asked to; `silent` when it has not said it is
    /// alive lately.
    pub state: String,
    /// The instance that answered this request.
    pub this: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct InstanceList {
    /// Instances heard from in the last day, most recently heard first.
    pub data: Vec<InstanceView>,
    /// Seconds between the times each says it is alive.
    pub heartbeat_secs: u64,
}

/// `GET /admin/v1/instances`: every instance heard from in the last day.
pub(crate) async fn list_instances(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let store = p.db()?;
    // Said now, so the answer is current about this one at least.
    crate::instances::heartbeat(&st).await;
    let now = Utc::now();
    let silent = chrono::Duration::from_std(crate::instances::SILENT_AFTER).unwrap_or_default();
    let data = store
        .list_instances(24)
        .await?
        .into_iter()
        .map(|i| {
            let state = if now - i.last_seen_at > silent {
                "silent"
            } else if i.ready {
                "up"
            } else {
                "draining"
            };
            InstanceView { state: state.into(), this: i.id == st.instance_id, instance: i }
        })
        .collect();
    ok(InstanceList { data, heartbeat_secs: crate::instances::HEARTBEAT.as_secs() })
}

/// `POST /admin/v1/instances/{id}:drain` and `:resume`. A drained instance keeps answering what
/// reaches it, and finishes what it has, but `/readyz` says it is not ready, so a load balancer
/// sends it nothing new. It stays drained until resumed, even across a restart of its process,
/// while it keeps its id; a new process has a new id and starts ready.
pub(crate) async fn instance_action(State(st): St, p: Principal, Path(raw): Path<String>, _body: Bytes) -> ApiResult {
    let (id, action) = raw.split_once(':').ok_or_else(|| {
        Problem::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "use `:drain` or `:resume`")
    })?;
    let drain = match action {
        "drain" => true,
        "resume" => false,
        _ => return Err(Problem::new(StatusCode::NOT_FOUND, "not_found", "use `:drain` or `:resume`")),
    };
    let id: uuid::Uuid = id.parse().map_err(|_| Problem::not_found())?;
    p.require("deployments:write", "models:read", Res::Instance)?;
    let row = p.db()?.request_drain(&p.actor(), id, drain).await?;
    if id == st.instance_id {
        crate::instances::heartbeat(&st).await;
    }
    let row = p.db()?.list_instances(24).await?.into_iter().find(|i| i.id == id).unwrap_or(row);
    let silent = chrono::Duration::from_std(crate::instances::SILENT_AFTER).unwrap_or_default();
    let state = if Utc::now() - row.last_seen_at > silent {
        "silent"
    } else if row.ready {
        "up"
    } else {
        "draining"
    };
    ok(InstanceView { state: state.into(), this: id == st.instance_id, instance: row })
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryQuery {
    deployment: String,
    /// 1 to 168; 24 by default.
    hours: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HealthHistory {
    /// Newest first, at most 1,000.
    pub data: Vec<lv_store::HealthCheckRow>,
    pub hours: i32,
    pub checks: usize,
    pub failures: usize,
}

/// `GET /admin/v1/deployments/health/history?deployment=`: a deployment's checks, kept a week.
pub(crate) async fn health_history(p: Principal, Query(q): Query<HistoryQuery>) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let hours = q.hours.unwrap_or(24);
    if !(1..=168).contains(&hours) {
        return Err(Problem::invalid("`hours` is from 1 to 168"));
    }
    if q.deployment.is_empty() {
        return Err(Problem::invalid("name the `deployment`"));
    }
    let data = p.db()?.health_history(&q.deployment, hours, 1000).await?;
    let failures = data.iter().filter(|c| !c.healthy).count();
    ok(HealthHistory { checks: data.len(), failures, hours, data })
}
