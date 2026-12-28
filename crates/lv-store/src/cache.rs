//! What caching a team's or a project's requests should do, and what caching has done.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use crate::{Actor, Result, Store, snapshot};

#[derive(Debug, Clone, Serialize, serde::Deserialize, sqlx::FromRow, JsonSchema)]
pub struct CachePolicy {
    /// `team` or `project`.
    pub scope_type: String,
    pub scope_id: Uuid,
    pub enabled: Option<bool>,
    /// `default_on`, or `default_off` to cache only what asks with `use-cache`.
    pub mode: Option<String>,
    pub ttl_secs: Option<i64>,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The values of a policy, as set. `None` leaves what applies from further out.
#[derive(Debug, Clone, Default)]
pub struct CachePolicyValues {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
    pub ttl_secs: Option<i64>,
}

/// What the cache has done for one model group.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct CacheStats {
    pub model_group: Option<String>,
    pub requests: i64,
    /// Answered without calling a provider.
    pub hits: i64,
    pub hit_rate: f64,
    pub saved_tokens: i64,
    #[schemars(with = "Option<String>")]
    pub saved_cost: Option<Decimal>,
}

/// What one guardrail did over a window, from the request log.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct GuardrailStats {
    pub guardrail: Option<String>,
    pub checks: i64,
    pub allowed: i64,
    pub blocked: i64,
    pub masked: i64,
    /// Failed to answer; `on_error` decided whether the request went on.
    pub failed: i64,
    /// Not asked, its breaker being open.
    pub skipped: i64,
    /// Answered from a verdict kept from an earlier check.
    pub cached: i64,
    pub avg_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub last_at: Option<DateTime<Utc>>,
}

impl Store {
    pub async fn put_cache_policy(
        &self,
        actor: &Actor,
        scope: (&str, Uuid),
        values: &CachePolicyValues,
        place: (Option<Uuid>, Option<Uuid>),
    ) -> Result<CachePolicy> {
        let mut tx = self.begin().await?;
        let before: Option<CachePolicy> =
            sqlx::query_as("SELECT * FROM cache_policies WHERE scope_type = $1 AND scope_id = $2 FOR UPDATE")
                .bind(scope.0)
                .bind(scope.1)
                .fetch_optional(&mut *tx)
                .await?;
        let out: CachePolicy = sqlx::query_as(
            "INSERT INTO cache_policies (scope_type, scope_id, enabled, mode, ttl_secs, organization_id, team_id, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (scope_type, scope_id) DO UPDATE SET enabled = $3, mode = $4, ttl_secs = $5, updated_at = now() \
             RETURNING *",
        )
        .bind(scope.0)
        .bind(scope.1)
        .bind(values.enabled)
        .bind(&values.mode)
        .bind(values.ttl_secs)
        .bind(place.0)
        .bind(place.1)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "cache_policies.put",
            ("cache_policy", format!("{}:{}", scope.0, scope.1)),
            place,
            before.as_ref().map(snapshot),
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// `None` where no policy is set, or none this caller may see.
    pub async fn cache_policy(&self, scope_type: &str, scope_id: Uuid) -> Result<Option<CachePolicy>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM cache_policies WHERE scope_type = $1 AND scope_id = $2")
            .bind(scope_type)
            .bind(scope_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_cache_policies(&self) -> Result<Vec<CachePolicy>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM cache_policies ORDER BY scope_type, scope_id LIMIT 1000")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Answers whether there was one.
    pub async fn delete_cache_policy(
        &self,
        actor: &Actor,
        scope: (&str, Uuid),
        place: (Option<Uuid>, Option<Uuid>),
    ) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<CachePolicy> =
            sqlx::query_as("DELETE FROM cache_policies WHERE scope_type = $1 AND scope_id = $2 RETURNING *")
                .bind(scope.0)
                .bind(scope.1)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        Self::audit(
            &mut tx,
            actor,
            "cache_policies.delete",
            ("cache_policy", format!("{}:{}", scope.0, scope.1)),
            place,
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

/// The cache settings saved at run time, sealed by the gateway.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredCacheSettings {
    pub sealed: Vec<u8>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

impl Store {
    /// Saves settings that replace the configuration file's. `summary` is what the audit log keeps,
    /// which must say nothing secret.
    pub async fn put_cache_settings(&self, actor: &Actor, sealed: &[u8], summary: serde_json::Value) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO cache_settings (id, sealed, updated_by) VALUES (1, $1, $2) \
             ON CONFLICT (id) DO UPDATE SET sealed = EXCLUDED.sealed, updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(sealed)
        .bind(&actor.id)
        .execute(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "cache_settings.put",
            ("cache_settings", "instance".into()),
            (None, None),
            None,
            Some(summary),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn cache_settings(&self) -> Result<Option<StoredCacheSettings>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT sealed, updated_by, updated_at FROM cache_settings WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Goes back to the configuration file's settings. Answers whether there were any to remove.
    pub async fn delete_cache_settings(&self, actor: &Actor) -> Result<bool> {
        let mut tx = self.begin().await?;
        let gone = sqlx::query("DELETE FROM cache_settings WHERE id = 1").execute(&mut *tx).await?.rows_affected() > 0;
        if gone {
            Self::audit(
                &mut tx,
                actor,
                "cache_settings.delete",
                ("cache_settings", "instance".into()),
                (None, None),
                None,
                None,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }
}

impl Store {
    /// Keeps a record of cached answers being thrown away, which changes what callers get and what they pay.
    pub async fn record_cache_removal(
        &self,
        actor: &Actor,
        what: &str,
        removed: u64,
        place: (Option<Uuid>, Option<Uuid>),
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        Self::audit(
            &mut tx,
            actor,
            "cache.delete",
            ("cache", what.to_string()),
            place,
            None,
            Some(serde_json::json!({"removed": removed})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
