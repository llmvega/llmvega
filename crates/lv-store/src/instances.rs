//! The gateway's instances, as each says it is alive, and the history of deployment health checks.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use serde_json::json;

use crate::{Actor, Result, Store, StoreError};

/// One instance of the gateway, as it last said it was doing.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct InstanceRow {
    pub id: Uuid,
    /// Its host's name, or `LLMVEGA_INSTANCE_NAME`.
    pub name: String,
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    /// False while it drains, before shutting down or when asked to.
    pub ready: bool,
    /// Asked to drain (`:drain`) and not yet asked to take requests again (`:resume`).
    pub drain_requested: bool,
}

/// What an instance says about itself, every few seconds.
#[derive(Debug, Clone)]
pub struct Heartbeat<'a> {
    pub id: Uuid,
    pub name: &'a str,
    pub version: &'a str,
    pub started_at: DateTime<Utc>,
    pub ready: bool,
}

/// One health check of one deployment.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct HealthCheckRow {
    pub deployment_id: String,
    pub model_group: String,
    pub provider: String,
    pub instance_id: Option<Uuid>,
    pub checked_at: DateTime<Utc>,
    pub healthy: bool,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// A check to keep.
#[derive(Debug, Clone)]
pub struct NewHealthCheck {
    pub deployment_id: String,
    pub model_group: String,
    pub provider: String,
    pub healthy: bool,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

impl Store {
    /// Says an instance is alive. Answers whether it has been asked to drain.
    pub async fn heartbeat(&self, h: &Heartbeat<'_>) -> Result<bool> {
        let mut tx = self.begin().await?;
        let drain: bool = sqlx::query_scalar(
            "INSERT INTO instances (id, name, version, started_at, ready) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (id) DO UPDATE SET name = $2, version = $3, last_seen_at = now(), ready = $5 \
             RETURNING drain_requested",
        )
        .bind(h.id)
        .bind(h.name)
        .bind(h.version)
        .bind(h.started_at)
        .bind(h.ready)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(drain)
    }

    /// Asks an instance to drain (`true`) or to take requests again (`false`). It acts on this when it
    /// next says it is alive, or at once if it hears of the change first.
    pub async fn request_drain(&self, actor: &Actor, id: Uuid, drain: bool) -> Result<InstanceRow> {
        let mut tx = self.begin().await?;
        let before: InstanceRow = sqlx::query_as("SELECT * FROM instances WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        let after: InstanceRow = sqlx::query_as("UPDATE instances SET drain_requested = $2 WHERE id = $1 RETURNING *")
            .bind(id)
            .bind(drain)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            if drain { "instances.drain" } else { "instances.resume" },
            ("instance", id.to_string()),
            (None, None),
            Some(json!({"name": before.name, "drain_requested": before.drain_requested})),
            Some(json!({"name": after.name, "drain_requested": after.drain_requested})),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Instances heard from in the last `hours`, most recently heard first.
    pub async fn list_instances(&self, hours: i32) -> Result<Vec<InstanceRow>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM instances WHERE last_seen_at > now() - make_interval(hours => $1) \
             ORDER BY last_seen_at DESC, name",
        )
        .bind(hours)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn record_health_checks(&self, instance: Uuid, checks: &[NewHealthCheck]) -> Result<()> {
        if checks.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO health_checks (deployment_id, model_group, provider, instance_id, healthy, latency_ms, error) \
             SELECT d, g, p, $4, h, l, e FROM UNNEST($1::text[], $2::text[], $3::text[], $5::bool[], $6::float8[], $7::text[]) \
             AS t(d, g, p, h, l, e)",
        )
        .bind(checks.iter().map(|c| c.deployment_id.clone()).collect::<Vec<_>>())
        .bind(checks.iter().map(|c| c.model_group.clone()).collect::<Vec<_>>())
        .bind(checks.iter().map(|c| c.provider.clone()).collect::<Vec<_>>())
        .bind(instance)
        .bind(checks.iter().map(|c| c.healthy).collect::<Vec<_>>())
        .bind(checks.iter().map(|c| c.latency_ms).collect::<Vec<_>>())
        .bind(checks.iter().map(|c| c.error.clone()).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A deployment's checks in the last `hours`, newest first, at most `limit`.
    pub async fn health_history(&self, deployment: &str, hours: i32, limit: i64) -> Result<Vec<HealthCheckRow>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT deployment_id, model_group, provider, instance_id, checked_at, healthy, latency_ms, error \
             FROM health_checks WHERE deployment_id = $1 AND checked_at > now() - make_interval(hours => $2) \
             ORDER BY checked_at DESC, id DESC LIMIT $3",
        )
        .bind(deployment)
        .bind(hours)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Forgets checks older than a week and instances not heard from in a day.
    pub async fn sweep_health(&self) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("DELETE FROM health_checks WHERE checked_at < now() - interval '7 days'").execute(&mut *tx).await?;
        sqlx::query("DELETE FROM instances WHERE last_seen_at < now() - interval '1 day'").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
