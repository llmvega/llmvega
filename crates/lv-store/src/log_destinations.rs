//! Destinations for request logs added through the management API. Their settings are sealed by
//! the caller, so nothing here can read a destination's credentials.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredLogDestination {
    pub id: Uuid,
    /// `instance`, `organization` or `team`.
    pub owner_type: String,
    pub owner_id: Option<Uuid>,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub sealed: Vec<u8>,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

/// What a caller asks to store. `sealed` holds the whole destination, credentials and all.
#[derive(Debug, Clone)]
pub struct NewLogDestination {
    pub id: Uuid,
    pub owner_type: String,
    pub owner_id: Option<Uuid>,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub sealed: Vec<u8>,
    /// Who may see it: the owner's organization and team.
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    /// What the audit log keeps, which must hold nothing secret.
    pub summary: Value,
}

fn audit_snapshot(row: &StoredLogDestination, summary: Option<&Value>) -> Value {
    json!({
        "id": row.id, "owner_type": row.owner_type, "owner_id": row.owner_id, "name": row.name,
        "kind": row.kind, "enabled": row.enabled, "settings": summary,
    })
}

fn conflict(e: sqlx::Error) -> StoreError {
    match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            StoreError::Conflict("a destination of that owner already has that name".into())
        }
        _ => StoreError::from(e),
    }
}

impl Store {
    pub async fn create_log_destination(&self, actor: &Actor, new: &NewLogDestination) -> Result<StoredLogDestination> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let row: StoredLogDestination = sqlx::query_as(
            "INSERT INTO log_destinations (id, owner_type, owner_id, name, kind, enabled, sealed, organization_id, team_id, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10) RETURNING *",
        )
        .bind(new.id)
        .bind(&new.owner_type)
        .bind(new.owner_id)
        .bind(&new.name)
        .bind(&new.kind)
        .bind(new.enabled)
        .bind(&new.sealed)
        .bind(new.organization_id)
        .bind(new.team_id)
        .bind(&by)
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "log_destinations.create",
            ("log_destination", row.id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(audit_snapshot(&row, Some(&new.summary))),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Replaces a destination's settings, keeping its id and owner. `None` if there is none this
    /// caller may change.
    pub async fn replace_log_destination(
        &self,
        actor: &Actor,
        id: Uuid,
        new: &NewLogDestination,
    ) -> Result<Option<StoredLogDestination>> {
        let mut tx = self.begin().await?;
        let before: Option<StoredLogDestination> =
            sqlx::query_as("SELECT * FROM log_destinations WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(None);
        };
        actor.check_version(before.updated_at)?;
        let row: StoredLogDestination = sqlx::query_as(
            "UPDATE log_destinations SET name = $2, kind = $3, enabled = $4, sealed = $5, updated_by = $6, updated_at = now() \
             WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(&new.name)
        .bind(&new.kind)
        .bind(new.enabled)
        .bind(&new.sealed)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict)?;
        Self::audit(
            &mut tx,
            actor,
            "log_destinations.update",
            ("log_destination", id.to_string()),
            (row.organization_id, row.team_id),
            Some(audit_snapshot(&before, None)),
            Some(audit_snapshot(&row, Some(&new.summary))),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(row))
    }

    /// `None` where there is none, or none this caller may see.
    pub async fn log_destination(&self, id: Uuid) -> Result<Option<StoredLogDestination>> {
        let mut tx = self.begin().await?;
        let row =
            sqlx::query_as("SELECT * FROM log_destinations WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Those this caller may see, or every one for a system store.
    pub async fn list_log_destinations(&self) -> Result<Vec<StoredLogDestination>> {
        let mut tx = self.begin().await?;
        let rows =
            sqlx::query_as("SELECT * FROM log_destinations ORDER BY owner_type, owner_id NULLS FIRST, name LIMIT 1000")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Answers whether there was one to remove.
    pub async fn delete_log_destination(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<StoredLogDestination> =
            sqlx::query_as("DELETE FROM log_destinations WHERE id = $1 RETURNING *")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        actor.check_version(before.updated_at)?;
        Self::audit(
            &mut tx,
            actor,
            "log_destinations.delete",
            ("log_destination", id.to_string()),
            (before.organization_id, before.team_id),
            Some(audit_snapshot(&before, None)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Leaves a key's or a team's requests out of every export, or lets them back in. Answers whether
    /// there was such a key or team this caller may see.
    pub async fn set_not_exported(&self, actor: &Actor, kind: &str, id: Uuid, not_exported: bool) -> Result<bool> {
        let table = match kind {
            "key" => "api_keys",
            "team" => "teams",
            _ => return Err(StoreError::Invalid("a key or a team".into())),
        };
        let mut tx = self.begin().await?;
        let place: Option<(Option<Uuid>, Option<Uuid>)> = if kind == "key" {
            sqlx::query_as("UPDATE api_keys SET not_exported = $2 WHERE id = $1 RETURNING organization_id, team_id")
                .bind(id)
                .bind(not_exported)
                .fetch_optional(&mut *tx)
                .await?
        } else {
            sqlx::query_as("UPDATE teams SET not_exported = $2 WHERE id = $1 RETURNING organization_id, id")
                .bind(id)
                .bind(not_exported)
                .fetch_optional(&mut *tx)
                .await?
        };
        let Some(place) = place else {
            return Ok(false);
        };
        Self::audit(
            &mut tx,
            actor,
            "log_exclusions.put",
            (table, id.to_string()),
            place,
            None,
            Some(json!({ "not_exported": not_exported })),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The keys and the teams whose requests are exported nowhere.
    pub async fn not_exported(&self) -> Result<(Vec<Uuid>, Vec<Uuid>)> {
        let mut tx = self.begin().await?;
        let keys = sqlx::query_scalar("SELECT id FROM api_keys WHERE not_exported").fetch_all(&mut *tx).await?;
        let teams = sqlx::query_scalar("SELECT id FROM teams WHERE not_exported").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok((keys, teams))
    }
}
