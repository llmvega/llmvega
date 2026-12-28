//! Settings for model groups added while running: what a group is for and
//! how the response cache treats it. The configuration file's groups keep theirs in the file.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;

use crate::{Actor, Result, Store, snapshot};

/// One group's settings.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct ModelGroupSettings {
    /// The group, as callers name it; it may hold one `*`.
    pub name: String,
    pub description: Option<String>,
    /// Whether its answers are cached; absent leaves it to the gateway's settings.
    pub cache_enabled: Option<bool>,
    /// `default_on`, or `default_off` to cache only what asks with `use-cache`.
    pub cache_mode: Option<String>,
    pub cache_ttl_secs: Option<i64>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What can be set.
#[derive(Debug, Clone, Default)]
pub struct ModelGroupSettingsValues {
    pub description: Option<String>,
    pub cache_enabled: Option<bool>,
    pub cache_mode: Option<String>,
    pub cache_ttl_secs: Option<i64>,
}

impl Store {
    pub async fn list_model_group_settings(&self) -> Result<Vec<ModelGroupSettings>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM model_group_settings ORDER BY name").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Sets every value at once: what is absent is cleared.
    pub async fn set_model_group_settings(
        &self,
        actor: &Actor,
        name: &str,
        v: ModelGroupSettingsValues,
    ) -> Result<ModelGroupSettings> {
        let mut tx = self.begin().await?;
        let before: Option<ModelGroupSettings> =
            sqlx::query_as("SELECT * FROM model_group_settings WHERE name = $1 FOR UPDATE")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?;
        let after: ModelGroupSettings = sqlx::query_as(
            "INSERT INTO model_group_settings (name, description, cache_enabled, cache_mode, cache_ttl_secs, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (name) DO UPDATE SET description = $2, cache_enabled = $3, \
             cache_mode = $4, cache_ttl_secs = $5, updated_at = now() RETURNING *",
        )
        .bind(name)
        .bind(v.description)
        .bind(v.cache_enabled)
        .bind(v.cache_mode)
        .bind(v.cache_ttl_secs)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "model_group_settings.set",
            ("model_group", name.to_string()),
            (None, None),
            before.as_ref().map(snapshot),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_model_group_settings(&self, actor: &Actor, name: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: ModelGroupSettings = sqlx::query_as("DELETE FROM model_group_settings WHERE name = $1 RETURNING *")
            .bind(name)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "model_group_settings.delete",
            ("model_group", name.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
