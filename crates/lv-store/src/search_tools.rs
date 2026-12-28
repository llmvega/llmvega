//! Search tools added while running: a web search service (its provider, address and sealed key)
//! that callers granted it reach through `/v1/search`.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

/// A search tool added through the API. Its key is sealed and never shown.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct SearchTool {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub provider: String,
    pub api_base: Option<String>,
    /// Google's programmable search engine id (`cx`).
    pub engine_id: Option<String>,
    /// `null` for a shared tool.
    pub organization_id: Option<Uuid>,
    #[serde(skip)]
    #[schemars(skip)]
    pub sealed: Option<Vec<u8>>,
    /// Dollars a search costs.
    #[schemars(with = "Option<String>")]
    pub cost_per_query: Option<Decimal>,
    pub available_to_all: bool,
    pub enabled: bool,
    pub timeout_ms: i32,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

/// What a caller asks to store; `sealed` holds the key.
#[derive(Debug, Clone)]
pub struct SearchToolValues {
    /// Used for a new tool, whose sealed key is bound to it; ignored on a replacement.
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub provider: String,
    pub api_base: Option<String>,
    pub engine_id: Option<String>,
    pub organization_id: Option<Uuid>,
    /// `None` keeps the stored key on a replacement; empty removes it.
    pub sealed: Option<Vec<u8>>,
    pub cost_per_query: Option<Decimal>,
    pub available_to_all: bool,
    pub enabled: bool,
    pub timeout_ms: i32,
}

fn snapshot(s: &SearchTool) -> Value {
    json!({
        "id": s.id, "name": s.name, "description": s.description, "provider": s.provider,
        "api_base": s.api_base, "engine_id": s.engine_id, "organization_id": s.organization_id,
        "has_api_key": s.sealed.is_some(), "cost_per_query": s.cost_per_query,
        "available_to_all": s.available_to_all, "enabled": s.enabled, "timeout_ms": s.timeout_ms,
    })
}

fn conflict(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            StoreError::Conflict("a search tool already has that name".into())
        }
        _ => StoreError::from(e),
    }
}

impl Store {
    pub async fn create_search_tool(&self, actor: &Actor, v: &SearchToolValues) -> Result<SearchTool> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let row: SearchTool = sqlx::query_as(
            "INSERT INTO search_tools (id, name, description, provider, api_base, engine_id, organization_id, sealed, \
             cost_per_query, available_to_all, enabled, timeout_ms, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13) RETURNING *",
        )
        .bind(v.id)
        .bind(&v.name)
        .bind(&v.description)
        .bind(&v.provider)
        .bind(&v.api_base)
        .bind(&v.engine_id)
        .bind(v.organization_id)
        .bind(v.sealed.as_ref().filter(|s| !s.is_empty()))
        .bind(v.cost_per_query)
        .bind(v.available_to_all)
        .bind(v.enabled)
        .bind(v.timeout_ms)
        .bind(&by)
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "search_tools.create",
            ("search_tool", row.id.to_string()),
            (row.organization_id, None),
            None,
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn get_search_tool(&self, id: Uuid) -> Result<SearchTool> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM search_tools WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// The tools the caller can see, by name.
    pub async fn list_search_tools(&self) -> Result<Vec<SearchTool>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM search_tools ORDER BY name").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Replaces a tool's settings. `sealed` of `None` keeps its key; an empty one removes it.
    pub async fn replace_search_tool(&self, actor: &Actor, id: Uuid, v: &SearchToolValues) -> Result<SearchTool> {
        let mut tx = self.begin().await?;
        let before: SearchTool =
            sqlx::query_as("SELECT * FROM search_tools WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let sealed = match &v.sealed {
            Some(s) if s.is_empty() => None,
            Some(s) => Some(s.clone()),
            None => before.sealed.clone(),
        };
        let row: SearchTool = sqlx::query_as(
            "UPDATE search_tools SET name = $2, description = $3, provider = $4, api_base = $5, engine_id = $6, \
             sealed = $7, cost_per_query = $8, available_to_all = $9, enabled = $10, timeout_ms = $11, \
             updated_by = $12, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(&v.name)
        .bind(&v.description)
        .bind(&v.provider)
        .bind(&v.api_base)
        .bind(&v.engine_id)
        .bind(&sealed)
        .bind(v.cost_per_query)
        .bind(v.available_to_all)
        .bind(v.enabled)
        .bind(v.timeout_ms)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        // Grants name the tool; they follow it when it is renamed.
        if before.name != row.name {
            sqlx::query(
                "UPDATE object_permissions SET object_id = $2 WHERE object_type = 'search_tool' AND object_id = $1",
            )
            .bind(&before.name)
            .bind(&row.name)
            .execute(&mut *tx)
            .await?;
        }
        Self::audit(
            &mut tx,
            actor,
            "search_tools.update",
            ("search_tool", row.id.to_string()),
            (row.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Deletes a tool and every grant of it.
    pub async fn delete_search_tool(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let row: SearchTool =
            sqlx::query_as("DELETE FROM search_tools WHERE id = $1 RETURNING *").bind(id).fetch_one(&mut *tx).await?;
        sqlx::query("DELETE FROM object_permissions WHERE object_type = 'search_tool' AND object_id = $1")
            .bind(&row.name)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "search_tools.delete",
            ("search_tool", row.id.to_string()),
            (row.organization_id, None),
            Some(snapshot(&row)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every enabled tool, for the data plane (an unscoped store).
    pub async fn enabled_search_tools(&self) -> Result<Vec<SearchTool>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM search_tools WHERE enabled ORDER BY name").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }
}
