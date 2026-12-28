//! Files uploaded through `/v1/files` and the batches made from them, bound to their owner like
//! stored responses: the database refuses another owner's rows even if a check above were wrong.

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::{Result, Store, StoreError};

/// Who a file or batch belongs to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Owner {
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ManagedFile {
    pub id: String,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub purpose: String,
    pub filename: String,
    pub bytes: i64,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ManagedBatch {
    pub id: String,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub endpoint: String,
    pub completion_window: String,
    pub model_group: String,
    pub deployment_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub input_file_id: String,
    pub provider_batch_id: String,
    pub provider_input_file_id: String,
    pub status: String,
    pub request_counts: Value,
    pub metadata: Option<Value>,
    pub errors: Option<Value>,
    pub output_file_id: Option<String>,
    pub error_file_id: Option<String>,
    pub usage: Option<Value>,
    pub settled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewManagedBatch {
    pub id: String,
    pub owner: Owner,
    pub endpoint: String,
    pub completion_window: String,
    pub model_group: String,
    pub deployment_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub input_file_id: String,
    pub provider_batch_id: String,
    pub provider_input_file_id: String,
    pub status: String,
    pub request_counts: Value,
    pub metadata: Option<Value>,
    pub expires_at: DateTime<Utc>,
}

/// How a batch stands, as its provider last said.
#[derive(Debug, Clone, Default)]
pub struct BatchProgress {
    pub status: String,
    pub request_counts: Value,
    pub errors: Option<Value>,
    pub output_file_id: Option<String>,
    pub error_file_id: Option<String>,
}

const FILE_FIELDS: &str =
    "id, key_id, user_id, team_id, project_id, organization_id, purpose, filename, bytes, created_at, expires_at";

/// Batches that have ended, as OpenAI names those states.
pub const BATCH_ENDED: [&str; 4] = ["completed", "failed", "expired", "cancelled"];

impl Store {
    pub async fn create_file(
        &self,
        id: &str,
        owner: &Owner,
        purpose: &str,
        filename: &str,
        content: &[u8],
        expires_at: DateTime<Utc>,
    ) -> Result<ManagedFile> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!(
            "INSERT INTO managed_files (id, key_id, user_id, team_id, project_id, organization_id, purpose, filename, bytes, content, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {FILE_FIELDS}"
        ))
        .bind(id)
        .bind(owner.key_id)
        .bind(owner.user_id)
        .bind(owner.team_id)
        .bind(owner.project_id)
        .bind(owner.organization_id)
        .bind(purpose)
        .bind(filename)
        .bind(content.len() as i64)
        .bind(content)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_file(&self, id: &str) -> Result<ManagedFile> {
        let mut tx = self.begin().await?;
        let row =
            sqlx::query_as(&format!("SELECT {FILE_FIELDS} FROM managed_files WHERE id = $1 AND expires_at > now()"))
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        row.ok_or(StoreError::NotFound)
    }

    pub async fn file_content(&self, id: &str) -> Result<Vec<u8>> {
        let mut tx = self.begin().await?;
        let row: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT content FROM managed_files WHERE id = $1 AND expires_at > now()")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        row.ok_or(StoreError::NotFound)
    }

    /// Newest first, `limit` at most, after the one named, of one purpose if asked. Answers whether
    /// there are more.
    pub async fn list_files(
        &self,
        purpose: Option<&str>,
        after: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<ManagedFile>, bool)> {
        let mut tx = self.begin().await?;
        let mut rows: Vec<ManagedFile> = sqlx::query_as(&format!(
            "SELECT {FILE_FIELDS} FROM managed_files WHERE expires_at > now() AND ($1::text IS NULL OR purpose = $1) \
             AND ($2::text IS NULL OR (created_at, id) < (SELECT created_at, id FROM managed_files WHERE id = $2)) \
             ORDER BY created_at DESC, id DESC LIMIT $3"
        ))
        .bind(purpose)
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    pub async fn delete_file(&self, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM managed_files WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Removes expired files and batches. Answers how many files went.
    pub async fn sweep_files(&self) -> Result<u64> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM managed_files WHERE expires_at < now()").execute(&mut *tx).await?;
        sqlx::query("DELETE FROM managed_batches WHERE expires_at < now() AND settled").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(n.rows_affected())
    }

    pub async fn create_batch(&self, b: &NewManagedBatch) -> Result<ManagedBatch> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(
            "INSERT INTO managed_batches (id, key_id, user_id, team_id, project_id, organization_id, endpoint, completion_window, \
                 model_group, deployment_id, provider, upstream_model, input_file_id, provider_batch_id, provider_input_file_id, \
                 status, request_counts, metadata, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19) RETURNING *",
        )
        .bind(&b.id)
        .bind(b.owner.key_id)
        .bind(b.owner.user_id)
        .bind(b.owner.team_id)
        .bind(b.owner.project_id)
        .bind(b.owner.organization_id)
        .bind(&b.endpoint)
        .bind(&b.completion_window)
        .bind(&b.model_group)
        .bind(&b.deployment_id)
        .bind(&b.provider)
        .bind(&b.upstream_model)
        .bind(&b.input_file_id)
        .bind(&b.provider_batch_id)
        .bind(&b.provider_input_file_id)
        .bind(&b.status)
        .bind(&b.request_counts)
        .bind(&b.metadata)
        .bind(b.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_batch(&self, id: &str) -> Result<ManagedBatch> {
        let mut tx = self.begin().await?;
        let row =
            sqlx::query_as("SELECT * FROM managed_batches WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        row.ok_or(StoreError::NotFound)
    }

    pub async fn list_batches(&self, after: Option<&str>, limit: i64) -> Result<(Vec<ManagedBatch>, bool)> {
        let mut tx = self.begin().await?;
        let mut rows: Vec<ManagedBatch> = sqlx::query_as(
            "SELECT * FROM managed_batches \
             WHERE ($1::text IS NULL OR (created_at, id) < (SELECT created_at, id FROM managed_batches WHERE id = $1)) \
             ORDER BY created_at DESC, id DESC LIMIT $2",
        )
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    /// Claims up to `limit` batches due a look, so that instances share the polling without two
    /// looking at the same batch at once: the next look is put off by `poll_secs`.
    pub async fn claim_due_batches(&self, limit: i64, poll_secs: f64) -> Result<Vec<ManagedBatch>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(
            "UPDATE managed_batches SET next_poll_at = now() + make_interval(secs => $2) WHERE id IN ( \
                 SELECT id FROM managed_batches WHERE NOT settled AND next_poll_at <= now() \
                 ORDER BY next_poll_at LIMIT $1 FOR UPDATE SKIP LOCKED) RETURNING *",
        )
        .bind(limit)
        .bind(poll_secs)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Records how a batch stands, unless it has already been settled.
    pub async fn update_batch(&self, id: &str, p: &BatchProgress) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE managed_batches SET status = $2, request_counts = $3, errors = coalesce($4, errors), \
                 output_file_id = coalesce($5, output_file_id), error_file_id = coalesce($6, error_file_id), updated_at = now() \
             WHERE id = $1 AND NOT settled",
        )
        .bind(id)
        .bind(&p.status)
        .bind(&p.request_counts)
        .bind(&p.errors)
        .bind(&p.output_file_id)
        .bind(&p.error_file_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks an ended batch settled with what it used. Answers whether this caller settled it, so
    /// that its spend is counted once.
    pub async fn settle_batch(&self, id: &str, usage: &Value) -> Result<bool> {
        let mut tx = self.begin().await?;
        let done: Option<bool> = sqlx::query_scalar(
            "UPDATE managed_batches SET settled = true, usage = $2, updated_at = now() WHERE id = $1 AND NOT settled RETURNING true",
        )
        .bind(id)
        .bind(usage)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.unwrap_or(false))
    }

    /// Asks for the next look at a batch now, such as after a cancellation.
    pub async fn poll_batch_soon(&self, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE managed_batches SET next_poll_at = now() WHERE id = $1 AND NOT settled")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
