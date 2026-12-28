//! What rate limits apply to what.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use crate::{Actor, Page, Paged, Result, Store, paged, snapshot};

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct RateLimit {
    pub id: Uuid,
    pub entity_type: String,
    pub entity_id: String,
    pub model: String,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub tpd: Option<i64>,
    pub max_parallel: Option<i32>,
    pub max_session_requests: Option<i64>,
    pub limit_type: String,
    pub priority_weight: i32,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The values of a limit, as set or changed. `None` means no limit of that kind.
#[derive(Debug, Clone)]
pub struct RateLimitValues {
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub tpd: Option<i64>,
    pub max_parallel: Option<i32>,
    pub max_session_requests: Option<i64>,
    pub limit_type: String,
    pub priority_weight: i32,
}

impl Store {
    pub async fn create_rate_limit(
        &self,
        actor: &Actor,
        entity: (&str, &str),
        model: &str,
        values: &RateLimitValues,
        scope: (Option<Uuid>, Option<Uuid>),
    ) -> Result<RateLimit> {
        let mut tx = self.begin().await?;
        let out: RateLimit = sqlx::query_as(
            "INSERT INTO rate_limits (id, entity_type, entity_id, model, rpm, tpm, tpd, max_parallel, max_session_requests, \
             limit_type, priority_weight, organization_id, team_id, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(entity.0)
        .bind(entity.1)
        .bind(model)
        .bind(values.rpm)
        .bind(values.tpm)
        .bind(values.tpd)
        .bind(values.max_parallel)
        .bind(values.max_session_requests)
        .bind(&values.limit_type)
        .bind(values.priority_weight)
        .bind(scope.0)
        .bind(scope.1)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "rate_limits.create",
            ("rate_limit", out.id.to_string()),
            scope,
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_rate_limit(&self, id: Uuid) -> Result<RateLimit> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM rate_limits WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Rate limits by id, optionally only those on one entity (`(entity_type, entity_id)`)
    /// or only those on one kind of entity.
    pub async fn list_rate_limits(
        &self,
        entity: Option<(&str, &str)>,
        kind: Option<&str>,
        page: Page,
    ) -> Result<Paged<RateLimit>> {
        let mut tx = self.begin().await?;
        let rows: Vec<RateLimit> = sqlx::query_as(
            "SELECT * FROM rate_limits WHERE ($1::uuid IS NULL OR id > $1) \
             AND ($3::text IS NULL OR (entity_type = $3 AND entity_id = $4)) \
             AND ($5::text IS NULL OR entity_type = $5) ORDER BY id LIMIT $2",
        )
        .bind(page.after)
        .bind(page.limit + 1)
        .bind(entity.map(|e| e.0))
        .bind(entity.map(|e| e.1))
        .bind(kind)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |r| r.id))
    }

    pub async fn update_rate_limit(&self, actor: &Actor, id: Uuid, values: &RateLimitValues) -> Result<RateLimit> {
        let mut tx = self.begin().await?;
        let before: RateLimit =
            sqlx::query_as("SELECT * FROM rate_limits WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: RateLimit = sqlx::query_as(
            "UPDATE rate_limits SET rpm = $2, tpm = $3, tpd = $4, max_parallel = $5, max_session_requests = $6, limit_type = $7, \
             priority_weight = $8, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(values.rpm)
        .bind(values.tpm)
        .bind(values.tpd)
        .bind(values.max_parallel)
        .bind(values.max_session_requests)
        .bind(&values.limit_type)
        .bind(values.priority_weight)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "rate_limits.update",
            ("rate_limit", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_rate_limit(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: RateLimit =
            sqlx::query_as("SELECT * FROM rate_limits WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        sqlx::query("DELETE FROM rate_limits WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "rate_limits.delete",
            ("rate_limit", id.to_string()),
            (before.organization_id, before.team_id),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The limits on these entities, for checking requests.
    pub async fn active_rate_limits(&self, entities: &[(String, String)]) -> Result<Vec<RateLimit>> {
        if entities.is_empty() {
            return Ok(vec![]);
        }
        let types: Vec<&str> = entities.iter().map(|(t, _)| t.as_str()).collect();
        let ids: Vec<&str> = entities.iter().map(|(_, i)| i.as_str()).collect();
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT r.* FROM rate_limits r JOIN unnest($1::text[], $2::text[]) AS e(t, i) ON e.t = r.entity_type AND e.i = r.entity_id",
        )
        .bind(types)
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }
}
