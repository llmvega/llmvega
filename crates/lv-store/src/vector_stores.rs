//! Vector stores: files cut into chunks, each embedded and kept in PostgreSQL with pgvector, bound
//! to their owner as files are, and searched by how near a query's embedding is.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::{Result, Store, StoreError, Visibility, files::Owner};

#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow, JsonSchema)]
pub struct VectorStore {
    pub id: String,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub name: Option<String>,
    pub embedding_model: String,
    /// Set by the first embedding stored; every later one must match.
    pub dimensions: Option<i32>,
    pub metadata: Option<Value>,
    pub chunk_size: i32,
    pub chunk_overlap: i32,
    /// Days after it was last used that it expires, if it does.
    pub expires_after_days: Option<i32>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_active_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    /// Counted from its files.
    pub usage_bytes: i64,
    pub files_in_progress: i64,
    pub files_completed: i64,
    pub files_failed: i64,
    pub files_cancelled: i64,
}

#[derive(Debug, Clone)]
pub struct NewVectorStore {
    pub id: String,
    pub owner: Owner,
    pub name: Option<String>,
    pub embedding_model: String,
    pub metadata: Option<Value>,
    pub chunk_size: i32,
    pub chunk_overlap: i32,
    pub expires_after_days: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow, JsonSchema)]
pub struct VectorStoreFile {
    pub vector_store_id: String,
    pub file_id: String,
    pub filename: String,
    /// `in_progress`, `completed`, `failed` or `cancelled`.
    pub status: String,
    /// `{code, message}` when it failed.
    pub last_error: Option<Value>,
    pub attributes: Option<Value>,
    pub chunk_size: i32,
    pub chunk_overlap: i32,
    pub usage_bytes: i64,
    pub chunks: i32,
    pub created_at: DateTime<Utc>,
}

/// A chunk to store, with its embedding.
#[derive(Debug, Clone)]
pub struct NewChunk {
    pub content: String,
    pub embedding: Vec<f32>,
}

/// A chunk found by a search.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct ChunkHit {
    pub vector_store_id: String,
    pub file_id: String,
    pub filename: String,
    pub seq: i32,
    pub content: String,
    pub attributes: Option<Value>,
    /// Cosine similarity, from -1 to 1; higher is nearer.
    pub score: f64,
}

/// A filter on files' attributes, as OpenAI writes them: a comparison
/// (`{type: eq|ne|gt|gte|lt|lte, key, value}`) or a compound (`{type: and|or, filters}`).
#[derive(Debug, Clone, PartialEq)]
pub enum AttributeFilter {
    Compare { op: String, key: String, value: Value },
    Compound { all: bool, filters: Vec<AttributeFilter> },
}

impl AttributeFilter {
    /// Reads a filter; says what is wrong with one that cannot be read.
    pub fn parse(v: &Value) -> std::result::Result<Self, String> {
        let kind = v.get("type").and_then(Value::as_str).ok_or("a filter has a `type`")?;
        match kind {
            "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => {
                let key =
                    v.get("key").and_then(Value::as_str).filter(|k| !k.is_empty()).ok_or("a comparison has a `key`")?;
                let value = v.get("value").cloned().ok_or("a comparison has a `value`")?;
                let fits = match kind {
                    "eq" | "ne" => value.is_string() || value.is_number() || value.is_boolean(),
                    _ => value.is_number(),
                };
                if !fits {
                    let what = if matches!(kind, "eq" | "ne") { "text, a number or true/false" } else { "numbers" };
                    return Err(format!("`{kind}` compares {what}"));
                }
                Ok(Self::Compare { op: kind.into(), key: key.into(), value })
            }
            "and" | "or" => {
                let items = v.get("filters").and_then(Value::as_array).ok_or("a compound filter has `filters`")?;
                if items.is_empty() || items.len() > 50 {
                    return Err("a compound filter has from 1 to 50 `filters`".into());
                }
                let filters = items.iter().map(Self::parse).collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Self::Compound { all: kind == "and", filters })
            }
            other => Err(format!("`{other}` is not a filter type")),
        }
    }

    fn push(&self, q: &mut QueryBuilder<'_, Postgres>) {
        match self {
            Self::Compare { op, key, value } => {
                let sql_op = match op.as_str() {
                    "eq" => "=",
                    "ne" => "<>",
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    _ => "<=",
                };
                match value {
                    Value::Number(n) => {
                        // Only attributes that are numbers compare as numbers.
                        q.push("(jsonb_typeof(c.attributes -> ");
                        q.push_bind(key.clone());
                        q.push(") = 'number' AND (c.attributes ->> ");
                        q.push_bind(key.clone());
                        q.push(format!(")::numeric {sql_op} "));
                        q.push_bind(n.as_f64().unwrap_or_default());
                        q.push("::numeric)");
                    }
                    other => {
                        let text = match other {
                            Value::String(s) => s.clone(),
                            v => v.to_string(),
                        };
                        // `ne` also matches files without the attribute, as "not equal" reads.
                        if op == "ne" {
                            q.push("(c.attributes ->> ");
                            q.push_bind(key.clone());
                            q.push(") IS DISTINCT FROM ");
                            q.push_bind(text);
                        } else {
                            q.push("(c.attributes ->> ");
                            q.push_bind(key.clone());
                            q.push(") = ");
                            q.push_bind(text);
                        }
                    }
                }
            }
            Self::Compound { all, filters } => {
                q.push("(");
                for (i, f) in filters.iter().enumerate() {
                    if i > 0 {
                        q.push(if *all { " AND " } else { " OR " });
                    }
                    f.push(q);
                }
                q.push(")");
            }
        }
    }
}

/// An embedding as pgvector reads it.
fn vector_text(v: &[f32]) -> String {
    let mut out = String::with_capacity(v.len() * 10 + 2);
    out.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&x.to_string());
    }
    out.push(']');
    out
}

const STORE_FIELDS: &str = "s.id, s.key_id, s.user_id, s.team_id, s.project_id, s.organization_id, s.name, \
     s.embedding_model, s.dimensions, s.metadata, s.chunk_size, s.chunk_overlap, s.expires_after_days, s.expires_at, \
     s.last_active_at, s.created_at, \
     coalesce((SELECT sum(f.usage_bytes) FROM vector_store_files f WHERE f.vector_store_id = s.id), 0)::bigint AS usage_bytes, \
     (SELECT count(*) FROM vector_store_files f WHERE f.vector_store_id = s.id AND f.status = 'in_progress') AS files_in_progress, \
     (SELECT count(*) FROM vector_store_files f WHERE f.vector_store_id = s.id AND f.status = 'completed') AS files_completed, \
     (SELECT count(*) FROM vector_store_files f WHERE f.vector_store_id = s.id AND f.status = 'failed') AS files_failed, \
     (SELECT count(*) FROM vector_store_files f WHERE f.vector_store_id = s.id AND f.status = 'cancelled') AS files_cancelled";

const LIVE: &str = "(s.expires_at IS NULL OR s.expires_at > now())";

impl Store {
    /// Whether this database can hold embeddings: pgvector is installed and its tables made.
    /// Tries to make them, which works once pgvector is installed on the server.
    pub async fn enable_vectors(&self) -> Result<bool> {
        let mut tx = self.begin().await?;
        let on: bool = sqlx::query_scalar("SELECT lv_enable_vectors()").fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(on)
    }

    pub async fn create_vector_store(&self, v: &NewVectorStore) -> Result<VectorStore> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO vector_stores (id, key_id, user_id, team_id, project_id, organization_id, name, embedding_model, \
             metadata, chunk_size, chunk_overlap, expires_after_days, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now() + make_interval(days => $12))",
        )
        .bind(&v.id)
        .bind(v.owner.key_id)
        .bind(v.owner.user_id)
        .bind(v.owner.team_id)
        .bind(v.owner.project_id)
        .bind(v.owner.organization_id)
        .bind(&v.name)
        .bind(&v.embedding_model)
        .bind(&v.metadata)
        .bind(v.chunk_size)
        .bind(v.chunk_overlap)
        .bind(v.expires_after_days)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as(&format!("SELECT {STORE_FIELDS} FROM vector_stores s WHERE s.id = $1"))
            .bind(&v.id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_vector_store(&self, id: &str) -> Result<VectorStore> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!("SELECT {STORE_FIELDS} FROM vector_stores s WHERE s.id = $1 AND {LIVE}"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// The caller's stores, newest first, after `after` (an id) when given; and whether there are more.
    pub async fn list_vector_stores(
        &self,
        after: Option<&str>,
        limit: i64,
        newest_first: bool,
    ) -> Result<(Vec<VectorStore>, bool)> {
        let mut tx = self.begin().await?;
        let (cmp, order) = if newest_first { ("<", "DESC") } else { (">", "ASC") };
        let mut rows: Vec<VectorStore> = sqlx::query_as(&format!(
            "SELECT {STORE_FIELDS} FROM vector_stores s WHERE {LIVE} \
             AND ($1::text IS NULL OR (s.created_at, s.id) {cmp} (SELECT a.created_at, a.id FROM vector_stores a WHERE a.id = $1)) \
             ORDER BY s.created_at {order}, s.id {order} LIMIT $2"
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

    /// Every store an administrator may see, whoever made it, newest first: those in `vis`, narrowed
    /// to one owner when given. After `after` (an id) when given; and whether there are more.
    pub async fn admin_vector_stores(
        &self,
        vis: &Visibility,
        owner: &Owner,
        after: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<VectorStore>, bool)> {
        let mut tx = self.begin().await?;
        let mut rows: Vec<VectorStore> = sqlx::query_as(&format!(
            "SELECT {STORE_FIELDS} FROM vector_stores s WHERE {LIVE} \
             AND ($1 OR s.organization_id = ANY($2) OR s.team_id = ANY($3) OR s.project_id = ANY($4) OR s.user_id = $5) \
             AND ($6::uuid IS NULL OR s.organization_id = $6) AND ($7::uuid IS NULL OR s.team_id = $7) \
             AND ($8::uuid IS NULL OR s.project_id = $8) AND ($9::uuid IS NULL OR s.user_id = $9) \
             AND ($10::uuid IS NULL OR s.key_id = $10) \
             AND ($11::text IS NULL OR (s.created_at, s.id) < (SELECT a.created_at, a.id FROM vector_stores a WHERE a.id = $11)) \
             ORDER BY s.created_at DESC, s.id DESC LIMIT $12"
        ))
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(owner.organization_id)
        .bind(owner.team_id)
        .bind(owner.project_id)
        .bind(owner.user_id)
        .bind(owner.key_id)
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    /// Changes a store's name, metadata or expiry; `None` leaves each as it is.
    pub async fn update_vector_store(
        &self,
        id: &str,
        name: Option<Option<String>>,
        metadata: Option<Option<Value>>,
        expires_after_days: Option<Option<i32>>,
    ) -> Result<VectorStore> {
        let mut tx = self.begin().await?;
        let done = sqlx::query(&format!(
            "UPDATE vector_stores s SET \
               name = CASE WHEN $2 THEN $3 ELSE name END, \
               metadata = CASE WHEN $4 THEN $5 ELSE metadata END, \
               expires_after_days = CASE WHEN $6 THEN $7 ELSE expires_after_days END, \
               expires_at = CASE WHEN $6 THEN now() + make_interval(days => $7) ELSE expires_at END \
             WHERE s.id = $1 AND {LIVE}"
        ))
        .bind(id)
        .bind(name.is_some())
        .bind(name.flatten())
        .bind(metadata.is_some())
        .bind(metadata.flatten())
        .bind(expires_after_days.is_some())
        .bind(expires_after_days.flatten())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        let row = sqlx::query_as(&format!("SELECT {STORE_FIELDS} FROM vector_stores s WHERE s.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Deletes a store with its files' chunks. Answers whether there was one.
    pub async fn delete_vector_store(&self, id: &str) -> Result<bool> {
        let mut tx = self.begin().await?;
        let done = sqlx::query("DELETE FROM vector_stores WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Marks a store used now, which moves an expiry counted from its last use.
    pub async fn touch_vector_store(&self, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE vector_stores SET last_active_at = now(), \
             expires_at = CASE WHEN expires_after_days IS NULL THEN NULL ELSE now() + make_interval(days => expires_after_days) END \
             WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Adds a file, in progress. A file added again starts over.
    pub async fn add_vector_store_file(
        &self,
        store_id: &str,
        file_id: &str,
        filename: &str,
        attributes: Option<&Value>,
        chunk_size: i32,
        chunk_overlap: i32,
    ) -> Result<VectorStoreFile> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(
            "INSERT INTO vector_store_files (vector_store_id, file_id, filename, status, attributes, chunk_size, chunk_overlap) \
             VALUES ($1, $2, $3, 'in_progress', $4, $5, $6) \
             ON CONFLICT (vector_store_id, file_id) DO UPDATE SET status = 'in_progress', last_error = NULL, \
               attributes = EXCLUDED.attributes, chunk_size = EXCLUDED.chunk_size, chunk_overlap = EXCLUDED.chunk_overlap, \
               usage_bytes = 0, chunks = 0, created_at = now() \
             RETURNING *",
        )
        .bind(store_id)
        .bind(file_id)
        .bind(filename)
        .bind(attributes)
        .bind(chunk_size)
        .bind(chunk_overlap)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_vector_store_file(&self, store_id: &str, file_id: &str) -> Result<VectorStoreFile> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM vector_store_files WHERE vector_store_id = $1 AND file_id = $2")
            .bind(store_id)
            .bind(file_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// A store's files, newest first, those with `status` when given.
    pub async fn list_vector_store_files(
        &self,
        store_id: &str,
        status: Option<&str>,
        after: Option<&str>,
        limit: i64,
    ) -> Result<(Vec<VectorStoreFile>, bool)> {
        let mut tx = self.begin().await?;
        let mut rows: Vec<VectorStoreFile> = sqlx::query_as(
            "SELECT * FROM vector_store_files f WHERE f.vector_store_id = $1 AND ($2::text IS NULL OR f.status = $2) \
             AND ($3::text IS NULL OR (f.created_at, f.file_id) < (SELECT a.created_at, a.file_id FROM vector_store_files a \
                  WHERE a.vector_store_id = $1 AND a.file_id = $3)) \
             ORDER BY f.created_at DESC, f.file_id DESC LIMIT $4",
        )
        .bind(store_id)
        .bind(status)
        .bind(after)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    /// Removes a file and its chunks from a store. Answers whether it was there.
    pub async fn remove_vector_store_file(&self, store_id: &str, file_id: &str) -> Result<bool> {
        let mut tx = self.begin().await?;
        let done = sqlx::query("DELETE FROM vector_store_files WHERE vector_store_id = $1 AND file_id = $2")
            .bind(store_id)
            .bind(file_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Stores a file's chunks and marks it completed, if it is still in progress (it may have been
    /// removed meanwhile). Fixes the store's dimensions on its first embeddings; fails if they differ.
    pub async fn complete_vector_store_file(
        &self,
        store_id: &str,
        file_id: &str,
        chunks: &[NewChunk],
        usage_bytes: i64,
    ) -> Result<bool> {
        let mut tx = self.begin().await?;
        let attributes: Option<Option<Value>> = sqlx::query_scalar(
            "SELECT attributes FROM vector_store_files WHERE vector_store_id = $1 AND file_id = $2 AND status = 'in_progress' FOR UPDATE",
        )
        .bind(store_id)
        .bind(file_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(attributes) = attributes else {
            tx.commit().await?;
            return Ok(false);
        };
        if let Some(dims) = chunks.first().map(|c| c.embedding.len() as i32) {
            if chunks.iter().any(|c| c.embedding.len() as i32 != dims) {
                return Err(StoreError::Conflict("the embeddings are not all the same size".into()));
            }
            let fixed: Option<i32> = sqlx::query_scalar(
                "UPDATE vector_stores SET dimensions = coalesce(dimensions, $2) WHERE id = $1 RETURNING dimensions",
            )
            .bind(store_id)
            .bind(dims)
            .fetch_one(&mut *tx)
            .await?;
            if fixed != Some(dims) {
                return Err(StoreError::Conflict(format!(
                    "the store's embeddings have {} dimensions and these have {dims}",
                    fixed.unwrap_or_default()
                )));
            }
        }
        sqlx::query("DELETE FROM vector_store_chunks WHERE vector_store_id = $1 AND file_id = $2")
            .bind(store_id)
            .bind(file_id)
            .execute(&mut *tx)
            .await?;
        for (seq, c) in chunks.iter().enumerate() {
            sqlx::query(
                "INSERT INTO vector_store_chunks (vector_store_id, file_id, seq, content, attributes, embedding) \
                 VALUES ($1, $2, $3, $4, $5, $6::text::vector)",
            )
            .bind(store_id)
            .bind(file_id)
            .bind(seq as i32)
            .bind(&c.content)
            .bind(&attributes)
            .bind(vector_text(&c.embedding))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE vector_store_files SET status = 'completed', usage_bytes = $3, chunks = $4 \
             WHERE vector_store_id = $1 AND file_id = $2",
        )
        .bind(store_id)
        .bind(file_id)
        .bind(usage_bytes)
        .bind(chunks.len() as i32)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Marks a file failed, if it is still in progress.
    pub async fn fail_vector_store_file(&self, store_id: &str, file_id: &str, code: &str, message: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE vector_store_files SET status = 'failed', last_error = jsonb_build_object('code', $3::text, 'message', $4::text) \
             WHERE vector_store_id = $1 AND file_id = $2 AND status = 'in_progress'",
        )
        .bind(store_id)
        .bind(file_id)
        .bind(code)
        .bind(message)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A file's chunks in order.
    pub async fn vector_store_file_chunks(&self, store_id: &str, file_id: &str) -> Result<Vec<String>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_scalar(
            "SELECT c.content FROM vector_store_chunks c WHERE c.vector_store_id = $1 AND c.file_id = $2 \
             AND EXISTS (SELECT 1 FROM vector_stores s WHERE s.id = c.vector_store_id) ORDER BY c.seq",
        )
        .bind(store_id)
        .bind(file_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// The chunks nearest an embedding across some stores, nearest first, those whose files'
    /// attributes match `filter`.
    pub async fn search_vector_stores(
        &self,
        store_ids: &[String],
        embedding: &[f32],
        filter: Option<&AttributeFilter>,
        limit: i64,
    ) -> Result<Vec<ChunkHit>> {
        let mut tx = self.begin().await?;
        let vector = vector_text(embedding);
        let mut q: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT c.vector_store_id, c.file_id, f.filename, c.seq, c.content, c.attributes, \
             (1 - (c.embedding <=> ",
        );
        q.push_bind(vector.clone());
        q.push(
            "::text::vector))::float8 AS score FROM vector_store_chunks c \
                JOIN vector_store_files f ON f.vector_store_id = c.vector_store_id AND f.file_id = c.file_id \
                JOIN vector_stores s ON s.id = c.vector_store_id \
                WHERE f.status = 'completed' AND ",
        );
        q.push(LIVE);
        q.push(" AND c.vector_store_id = ANY(");
        q.push_bind(store_ids.to_vec());
        q.push(") AND s.dimensions = ");
        q.push_bind(embedding.len() as i32);
        if let Some(f) = filter {
            q.push(" AND ");
            f.push(&mut q);
        }
        q.push(" ORDER BY c.embedding <=> ");
        q.push_bind(vector);
        q.push("::text::vector LIMIT ");
        q.push_bind(limit);
        let rows = q.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Deletes stores past their expiry.
    pub async fn sweep_vector_stores(&self) -> Result<u64> {
        let mut tx = self.begin().await?;
        let done = sqlx::query("DELETE FROM vector_stores WHERE expires_at <= now()").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_are_read_and_checked() {
        let f = AttributeFilter::parse(&json!({"type": "and", "filters": [
            {"type": "eq", "key": "lang", "value": "en"},
            {"type": "gte", "key": "year", "value": 2020},
        ]}))
        .unwrap();
        let AttributeFilter::Compound { all, filters } = f else { panic!() };
        assert!(all && filters.len() == 2);
        for bad in [
            json!({"type": "gt", "key": "a", "value": "x"}),
            json!({"type": "eq", "value": 1}),
            json!({"type": "or", "filters": []}),
            json!({"type": "near", "key": "a", "value": 1}),
            json!({"type": "eq", "key": "a", "value": [1]}),
        ] {
            assert!(AttributeFilter::parse(&bad).is_err(), "{bad}");
        }
        assert_eq!(vector_text(&[1.0, -0.5]), "[1,-0.5]");
    }
}
