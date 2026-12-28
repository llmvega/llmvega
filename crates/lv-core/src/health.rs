//! Deployment health checks: a minimal real request per deployment, recorded in the shared
//! routing state so every instance can route around failing deployments.

use std::time::Instant;

use futures::future::join_all;
use lv_config::DeploymentMode;
use lv_providers::exec;
use lv_router::{HealthStatus, now_ms};
use lv_types::{Conversation, EmbeddingInput, EmbeddingRequest, RerankRequest, Turn};

use crate::Engine;

/// Outcome of probing one deployment.
#[derive(Debug, Clone)]
pub struct HealthReport {
    pub id: String,
    pub group: String,
    pub provider: String,
    pub model: String,
    pub healthy: bool,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// One minimal real request to a deployment, of the kind its mode serves.
pub(crate) async fn probe(
    client: &reqwest::Client,
    payload: &crate::DeploymentPayload,
    group: &str,
    timeout: std::time::Duration,
) -> Result<(), lv_types::LvError> {
    let client = payload.client_or(client);
    let mut target = payload.target.clone();
    target.timeout = Some(timeout);
    target.stream_timeout = Some(timeout);
    let adapter = payload.adapter.as_ref();
    match payload.mode {
        DeploymentMode::Chat => {
            let mut conv =
                Conversation { model: group.to_string(), turns: vec![Turn::user_text("ping")], ..Default::default() };
            conv.generation.max_tokens = Some(5);
            exec::chat(client, adapter, &conv, &target).await.map(|_| ())
        }
        DeploymentMode::Embedding => {
            let req = EmbeddingRequest {
                model: group.to_string(),
                inputs: vec![EmbeddingInput::Text("ping".into())],
                ..Default::default()
            };
            exec::embed(client, adapter, &req, &target).await.map(|_| ())
        }
        DeploymentMode::Rerank => {
            let req = RerankRequest {
                model: group.to_string(),
                query: "ping".into(),
                documents: vec!["ping".into()],
                ..Default::default()
            };
            exec::rerank(client, adapter, &req, &target).await.map(|_| ())
        }
    }
}

impl Engine {
    /// Probes every deployment once (concurrently) and records the results. Wildcard
    /// deployments are skipped: they have no fixed model to probe.
    pub async fn run_health_checks(&self) -> Vec<HealthReport> {
        let client = &self.client;
        let timeout = self.health_timeout;
        let probes =
            self.router.deployments().into_iter().filter(|d| d.payload.target.model != "*").map(|d| async move {
                let started = Instant::now();
                let result = probe(client, &d.payload, &d.group, timeout).await;
                let latency = started.elapsed().as_secs_f64() * 1000.0;
                let (healthy, error) = match result {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(e.to_string())),
                };
                let status = HealthStatus {
                    healthy,
                    checked_at_ms: now_ms(),
                    latency_ms: healthy.then_some(latency),
                    error: error.clone(),
                };
                self.router.set_health(&d.info.id, status).await;
                HealthReport {
                    id: d.info.id.clone(),
                    group: d.group.clone(),
                    provider: d.payload.target.provider.clone(),
                    model: d.payload.target.model.clone(),
                    healthy,
                    latency_ms: healthy.then_some(latency),
                    error,
                }
            });
        join_all(probes).await
    }
}
