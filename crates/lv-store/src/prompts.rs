//! Prompts: versioned message templates, shared, an organization's or a team's, with one version
//! live.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

pub use lv_config::prompt::PromptMessage;

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Prompt {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// `null` for a shared prompt.
    pub organization_id: Option<Uuid>,
    /// Set for a team's own prompt.
    pub team_id: Option<Uuid>,
    /// The version requests get unless they ask for another.
    pub live_version: Option<i32>,
    /// The newest version made.
    pub latest_version: i32,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PromptVersion {
    pub prompt_id: Uuid,
    pub version: i32,
    #[sqlx(json)]
    pub messages: Vec<PromptMessage>,
    /// Used when a request names no model.
    pub model: Option<String>,
    /// Defaults for the request; what a request sets itself wins.
    #[sqlx(json)]
    pub parameters: Map<String, Value>,
    /// The variables the messages use, in the order they first appear.
    pub variables: Vec<String>,
    pub note: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// What a version holds.
#[derive(Debug, Clone, Default)]
pub struct PromptVersionValues {
    pub messages: Vec<PromptMessage>,
    pub model: Option<String>,
    pub parameters: Map<String, Value>,
    pub variables: Vec<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewPrompt {
    pub name: String,
    pub description: Option<String>,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
}

const PROMPT_FIELDS: &str = "p.id, p.name, p.description, p.organization_id, p.team_id, p.live_version, \
     coalesce((SELECT max(v.version) FROM prompt_versions v WHERE v.prompt_id = p.id), 0) AS latest_version, \
     p.created_by, p.created_at, p.updated_by, p.updated_at";

fn conflict(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            StoreError::Conflict("a prompt there already has that name".into())
        }
        _ => StoreError::from(e),
    }
}

fn snapshot(p: &Prompt) -> Value {
    json!({
        "id": p.id, "name": p.name, "description": p.description, "organization_id": p.organization_id,
        "team_id": p.team_id, "live_version": p.live_version,
    })
}

fn version_snapshot(v: &PromptVersion) -> Value {
    json!({
        "version": v.version, "messages": v.messages, "model": v.model, "parameters": v.parameters, "note": v.note,
    })
}

impl Store {
    async fn insert_prompt_version(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        prompt_id: Uuid,
        version: i32,
        v: &PromptVersionValues,
        by: &str,
    ) -> Result<PromptVersion> {
        Ok(sqlx::query_as(
            "INSERT INTO prompt_versions (prompt_id, version, messages, model, parameters, variables, note, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *",
        )
        .bind(prompt_id)
        .bind(version)
        .bind(sqlx::types::Json(&v.messages))
        .bind(&v.model)
        .bind(sqlx::types::Json(&v.parameters))
        .bind(&v.variables)
        .bind(&v.note)
        .bind(by)
        .fetch_one(&mut **tx)
        .await?)
    }

    /// Makes a prompt with its first version, live.
    pub async fn create_prompt(
        &self,
        actor: &Actor,
        p: &NewPrompt,
        v: &PromptVersionValues,
    ) -> Result<(Prompt, PromptVersion)> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO prompts (id, name, description, organization_id, team_id, live_version, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, 1, $6, $6)",
        )
        .bind(id)
        .bind(&p.name)
        .bind(&p.description)
        .bind(p.organization_id)
        .bind(p.team_id)
        .bind(&by)
        .execute(&mut *tx)
        .await
        .map_err(conflict)?;
        let version = Self::insert_prompt_version(&mut tx, id, 1, v, &by).await?;
        let prompt: Prompt = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let mut after = snapshot(&prompt);
        after["version"] = version_snapshot(&version);
        Self::audit(
            &mut tx,
            actor,
            "prompts.create",
            ("prompt", id.to_string()),
            (prompt.organization_id, prompt.team_id),
            None,
            Some(after),
        )
        .await?;
        tx.commit().await?;
        Ok((prompt, version))
    }

    pub async fn get_prompt(&self, id: Uuid) -> Result<Prompt> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// The prompts the caller can see, by name, then where they are.
    pub async fn list_prompts(&self) -> Result<Vec<Prompt>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(&format!(
            "SELECT {PROMPT_FIELDS} FROM prompts p ORDER BY p.name, p.organization_id NULLS FIRST, p.team_id NULLS FIRST"
        ))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Changes a prompt's description.
    pub async fn describe_prompt(&self, actor: &Actor, id: Uuid, description: Option<&str>) -> Result<Prompt> {
        let mut tx = self.begin().await?;
        let before: Prompt =
            sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1 FOR UPDATE OF p"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        sqlx::query("UPDATE prompts SET description = $2, updated_by = $3, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(description)
            .bind(format!("{}:{}", actor.kind, actor.id))
            .execute(&mut *tx)
            .await?;
        let after: Prompt = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "prompts.update",
            ("prompt", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Deletes a prompt and every version of it.
    pub async fn delete_prompt(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Prompt = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let gone = sqlx::query("DELETE FROM prompts WHERE id = $1").bind(id).execute(&mut *tx).await?;
        if gone.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Self::audit(
            &mut tx,
            actor,
            "prompts.delete",
            ("prompt", id.to_string()),
            (before.organization_id, before.team_id),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Adds the next version, made live when `live` is set.
    pub async fn create_prompt_version(
        &self,
        actor: &Actor,
        id: Uuid,
        v: &PromptVersionValues,
        live: bool,
    ) -> Result<(Prompt, PromptVersion)> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        // Locks the prompt, so two new versions are numbered one after the other.
        let before: Prompt =
            sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1 FOR UPDATE OF p"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let version = Self::insert_prompt_version(&mut tx, id, before.latest_version + 1, v, &by).await?;
        let set_live = if live { "live_version = $2," } else { "" };
        sqlx::query(&format!("UPDATE prompts SET {set_live} updated_by = $3, updated_at = now() WHERE id = $1"))
            .bind(id)
            .bind(version.version)
            .bind(&by)
            .execute(&mut *tx)
            .await?;
        let after: Prompt = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let mut shown = snapshot(&after);
        shown["version"] = version_snapshot(&version);
        Self::audit(
            &mut tx,
            actor,
            "prompts.version",
            ("prompt", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(shown),
        )
        .await?;
        tx.commit().await?;
        Ok((after, version))
    }

    /// Every version of a prompt, newest first.
    pub async fn prompt_versions(&self, id: Uuid) -> Result<Vec<PromptVersion>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM prompt_versions WHERE prompt_id = $1 ORDER BY version DESC")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn get_prompt_version(&self, id: Uuid, version: i32) -> Result<PromptVersion> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM prompt_versions WHERE prompt_id = $1 AND version = $2")
            .bind(id)
            .bind(version)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Makes a version live: a newer one to publish it, an older one to go back.
    pub async fn set_live_prompt_version(&self, actor: &Actor, id: Uuid, version: i32) -> Result<Prompt> {
        let mut tx = self.begin().await?;
        let before: Prompt =
            sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1 FOR UPDATE OF p"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let exists: Option<i32> =
            sqlx::query_scalar("SELECT version FROM prompt_versions WHERE prompt_id = $1 AND version = $2")
                .bind(id)
                .bind(version)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            return Err(StoreError::NotFound);
        }
        sqlx::query("UPDATE prompts SET live_version = $2, updated_by = $3, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(version)
            .bind(format!("{}:{}", actor.kind, actor.id))
            .execute(&mut *tx)
            .await?;
        let after: Prompt = sqlx::query_as(&format!("SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "prompts.live",
            ("prompt", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// The prompt a request names, for the data plane (an unscoped store): its team's, else its
    /// organization's, else a shared one; and the version asked for, else the live one.
    pub async fn find_prompt(
        &self,
        name: &str,
        team: Option<Uuid>,
        organization: Option<Uuid>,
        version: Option<i32>,
    ) -> Result<Option<(Prompt, PromptVersion)>> {
        let mut tx = self.begin().await?;
        let prompt: Option<Prompt> = sqlx::query_as(&format!(
            "SELECT {PROMPT_FIELDS} FROM prompts p WHERE p.name = $1 AND ( \
               (p.team_id IS NOT NULL AND p.team_id = $2) \
               OR (p.team_id IS NULL AND p.organization_id IS NOT NULL AND p.organization_id = $3) \
               OR (p.team_id IS NULL AND p.organization_id IS NULL)) \
             ORDER BY p.team_id NULLS LAST, p.organization_id NULLS LAST LIMIT 1"
        ))
        .bind(name)
        .bind(team)
        .bind(organization)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(prompt) = prompt else {
            tx.commit().await?;
            return Ok(None);
        };
        let Some(wanted) = version.or(prompt.live_version) else {
            tx.commit().await?;
            return Ok(None);
        };
        let row: Option<PromptVersion> =
            sqlx::query_as("SELECT * FROM prompt_versions WHERE prompt_id = $1 AND version = $2")
                .bind(prompt.id)
                .bind(wanted)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(row.map(|v| (prompt, v)))
    }
}
