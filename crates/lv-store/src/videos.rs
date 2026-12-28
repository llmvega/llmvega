//! Videos made through `/v1/videos`, bound to their owner like files and batches, and followed up
//! until they end, when their cost is settled once.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use uuid::Uuid;

use crate::{FileOwner, Result, Store, StoreError};

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Video {
    pub id: String,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub model_group: String,
    pub deployment_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub upstream_id: String,
    pub status: String,
    pub progress: i32,
    pub seconds: Option<String>,
    pub size: Option<String>,
    pub prompt: Option<String>,
    pub remixed_from: Option<String>,
    pub error: Option<Value>,
    pub cost: Option<Decimal>,
    pub settled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewVideo {
    pub id: String,
    pub owner: FileOwner,
    pub model_group: String,
    pub deployment_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub upstream_id: String,
    pub status: String,
    pub progress: i32,
    pub seconds: Option<String>,
    pub size: Option<String>,
    pub prompt: Option<String>,
    pub remixed_from: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// How a video stands, as its provider last said.
#[derive(Debug, Clone, Default)]
pub struct VideoProgress {
    pub status: String,
    pub progress: i32,
    pub seconds: Option<String>,
    pub size: Option<String>,
    pub error: Option<Value>,
}

/// Videos that have ended, as OpenAI names those states.
pub const VIDEO_ENDED: [&str; 2] = ["completed", "failed"];

const FIELDS: &str = "id, key_id, user_id, team_id, project_id, organization_id, model_group, deployment_id, provider, \
    upstream_model, upstream_id, status, progress, seconds, size, prompt, remixed_from, error, cost, settled, created_at, \
    updated_at, completed_at, expires_at";

impl Store {
    pub async fn create_video(&self, v: &NewVideo) -> Result<Video> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!(
            "INSERT INTO videos (id, key_id, user_id, team_id, project_id, organization_id, model_group, deployment_id, \
                 provider, upstream_model, upstream_id, status, progress, seconds, size, prompt, remixed_from, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) RETURNING {FIELDS}"
        ))
        .bind(&v.id)
        .bind(v.owner.key_id)
        .bind(v.owner.user_id)
        .bind(v.owner.team_id)
        .bind(v.owner.project_id)
        .bind(v.owner.organization_id)
        .bind(&v.model_group)
        .bind(&v.deployment_id)
        .bind(&v.provider)
        .bind(&v.upstream_model)
        .bind(&v.upstream_id)
        .bind(&v.status)
        .bind(v.progress)
        .bind(&v.seconds)
        .bind(&v.size)
        .bind(&v.prompt)
        .bind(&v.remixed_from)
        .bind(v.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_video(&self, id: &str) -> Result<Video> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!("SELECT {FIELDS} FROM videos WHERE id = $1 AND expires_at > now()"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.ok_or(StoreError::NotFound)
    }

    /// Newest first, `limit` at most, after the one named. Answers whether there are more.
    pub async fn list_videos(&self, after: Option<&str>, limit: i64, oldest_first: bool) -> Result<(Vec<Video>, bool)> {
        let mut tx = self.begin().await?;
        let (cmp, dir) = if oldest_first { (">", "ASC") } else { ("<", "DESC") };
        let mut rows: Vec<Video> = sqlx::query_as(&format!(
            "SELECT {FIELDS} FROM videos WHERE expires_at > now() \
             AND ($1::text IS NULL OR (created_at, id) {cmp} (SELECT created_at, id FROM videos WHERE id = $1)) \
             ORDER BY created_at {dir}, id {dir} LIMIT $2"
        ))
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    pub async fn delete_video(&self, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM videos WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Records how a video stands, unless it has already been settled.
    pub async fn update_video(&self, id: &str, p: &VideoProgress) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE videos SET status = $2, progress = $3, seconds = coalesce($4, seconds), size = coalesce($5, size), \
                 error = coalesce($6, error), updated_at = now(), \
                 completed_at = CASE WHEN $2 = 'completed' THEN coalesce(completed_at, now()) ELSE completed_at END \
             WHERE id = $1 AND NOT settled",
        )
        .bind(id)
        .bind(&p.status)
        .bind(p.progress)
        .bind(&p.seconds)
        .bind(&p.size)
        .bind(&p.error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks an ended video settled at what it cost. Answers whether this caller settled it, so
    /// that its spend is counted once.
    pub async fn settle_video(&self, id: &str, cost: Option<Decimal>) -> Result<bool> {
        let mut tx = self.begin().await?;
        let done: Option<bool> = sqlx::query_scalar(
            "UPDATE videos SET settled = true, cost = $2, updated_at = now() WHERE id = $1 AND NOT settled RETURNING true",
        )
        .bind(id)
        .bind(cost)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.unwrap_or(false))
    }

    /// Claims up to `limit` videos due a look, shared between instances as batches are.
    pub async fn claim_due_videos(&self, limit: i64, poll_secs: f64) -> Result<Vec<Video>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(&format!(
            "UPDATE videos SET next_poll_at = now() + make_interval(secs => $2) WHERE id IN ( \
                 SELECT id FROM videos WHERE NOT settled AND next_poll_at <= now() \
                 ORDER BY next_poll_at LIMIT $1 FOR UPDATE SKIP LOCKED) RETURNING {FIELDS}"
        ))
        .bind(limit)
        .bind(poll_secs)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Removes expired videos that have been settled. Answers how many went.
    pub async fn sweep_videos(&self) -> Result<u64> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM videos WHERE expires_at < now() AND settled").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(n.rows_affected())
    }
}
