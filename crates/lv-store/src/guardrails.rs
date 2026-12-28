//! Guardrails added through the management API, sealed by the caller, and what they are attached
//! to.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredGuardrail {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub sealed: Vec<u8>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct GuardrailAttachment {
    pub id: Uuid,
    /// The guardrail's name.
    pub guardrail: String,
    /// `key`, `team`, `project`, `organization`, `model` or `tag`.
    pub target_type: String,
    pub target_id: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewGuardrailAttachment {
    pub guardrail: String,
    pub target_type: String,
    pub target_id: String,
    /// Who may see it: the target's organization and team.
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
}

fn named_twice(what: &'static str) -> impl Fn(sqlx::Error) -> StoreError {
    move |e| match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => StoreError::Conflict(what.into()),
        _ => StoreError::from(e),
    }
}

impl Store {
    /// `summary` is what the audit log keeps, which must hold nothing secret.
    pub async fn create_guardrail(
        &self,
        actor: &Actor,
        id: Uuid,
        name: &str,
        enabled: bool,
        sealed: &[u8],
        summary: &Value,
    ) -> Result<StoredGuardrail> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let row: StoredGuardrail = sqlx::query_as(
            "INSERT INTO guardrails (id, name, enabled, sealed, created_by, updated_by) VALUES ($1, $2, $3, $4, $5, $5) RETURNING *",
        )
        .bind(id)
        .bind(name)
        .bind(enabled)
        .bind(sealed)
        .bind(&by)
        .fetch_one(&mut *tx)
        .await
        .map_err(named_twice("a guardrail already has that name"))?;
        Self::audit(
            &mut tx,
            actor,
            "guardrails.create",
            ("guardrail", id.to_string()),
            (None, None),
            None,
            Some(summary.clone()),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `None` if there is none. Its name stays what it was, so that attachments keep pointing at it.
    pub async fn replace_guardrail(
        &self,
        actor: &Actor,
        id: Uuid,
        enabled: bool,
        sealed: &[u8],
        summary: &Value,
    ) -> Result<Option<StoredGuardrail>> {
        let mut tx = self.begin().await?;
        let before: Option<StoredGuardrail> = sqlx::query_as("SELECT * FROM guardrails WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(before) = before else {
            return Ok(None);
        };
        actor.check_version(before.updated_at)?;
        let row: StoredGuardrail = sqlx::query_as(
            "UPDATE guardrails SET enabled = $2, sealed = $3, updated_by = $4, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(enabled)
        .bind(sealed)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrails.update",
            ("guardrail", id.to_string()),
            (None, None),
            Some(json!({"name": before.name, "enabled": before.enabled})),
            Some(summary.clone()),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(row))
    }

    pub async fn guardrail(&self, id: Uuid) -> Result<Option<StoredGuardrail>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM guardrails WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn list_guardrails(&self) -> Result<Vec<StoredGuardrail>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as("SELECT * FROM guardrails ORDER BY name LIMIT 1000").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Answers whether there was one to remove. Its attachments go with it.
    pub async fn delete_guardrail(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<StoredGuardrail> = sqlx::query_as("DELETE FROM guardrails WHERE id = $1 RETURNING *")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        actor.check_version(before.updated_at)?;
        sqlx::query("DELETE FROM guardrail_attachments WHERE guardrail = $1")
            .bind(&before.name)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrails.delete",
            ("guardrail", id.to_string()),
            (None, None),
            Some(json!({"name": before.name})),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn attach_guardrail(&self, actor: &Actor, new: &NewGuardrailAttachment) -> Result<GuardrailAttachment> {
        let mut tx = self.begin().await?;
        let row: GuardrailAttachment = sqlx::query_as(
            "INSERT INTO guardrail_attachments (id, guardrail, target_type, target_id, organization_id, team_id, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(&new.guardrail)
        .bind(&new.target_type)
        .bind(&new.target_id)
        .bind(new.organization_id)
        .bind(new.team_id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(named_twice("that guardrail is already attached there"))?;
        Self::audit(
            &mut tx,
            actor,
            "guardrail_attachments.create",
            ("guardrail_attachment", row.id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(json!({"guardrail": row.guardrail, "target_type": row.target_type, "target_id": row.target_id})),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Those this caller may see, or every one for a system store.
    pub async fn list_guardrail_attachments(&self) -> Result<Vec<GuardrailAttachment>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(
            "SELECT * FROM guardrail_attachments ORDER BY guardrail, target_type, target_id LIMIT 10000",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn guardrail_attachment(&self, id: Uuid) -> Result<Option<GuardrailAttachment>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM guardrail_attachments WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Answers whether there was one this caller could see to remove.
    pub async fn detach_guardrail(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<GuardrailAttachment> =
            sqlx::query_as("DELETE FROM guardrail_attachments WHERE id = $1 RETURNING *")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        Self::audit(
            &mut tx,
            actor,
            "guardrail_attachments.delete",
            ("guardrail_attachment", id.to_string()),
            (before.organization_id, before.team_id),
            Some(json!({"guardrail": before.guardrail, "target_type": before.target_type, "target_id": before.target_id})),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

/// A team's request for a guardrail of its own, as it may be shown: its settings sealed elsewhere.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct GuardrailSubmission {
    pub id: Uuid,
    pub name: String,
    pub team_id: Uuid,
    pub organization_id: Option<Uuid>,
    /// The settings with every credential hidden.
    pub summary: Value,
    /// Why the team wants it.
    pub note: Option<String>,
    /// `pending`, `approved`, `declined` or `withdrawn`.
    pub status: String,
    pub decision_note: Option<String>,
    /// The guardrail it became, once approved.
    pub guardrail_id: Option<Uuid>,
    pub submitted_by: String,
    pub submitted_at: DateTime<Utc>,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
}

const SUBMISSION_FIELDS: &str = "id, name, team_id, organization_id, summary, note, status, decision_note, guardrail_id, \
     submitted_by, submitted_at, decided_by, decided_at";

/// A team's request for a guardrail, as made.
#[derive(Debug, Clone)]
pub struct NewGuardrailSubmission<'a> {
    pub id: Uuid,
    pub name: &'a str,
    pub organization_id: Option<Uuid>,
    pub team_id: Uuid,
    /// Its settings, sealed by the caller.
    pub sealed: &'a [u8],
    /// Its settings with every credential hidden.
    pub summary: &'a Value,
    pub note: Option<&'a str>,
}

impl Store {
    pub async fn submit_guardrail(
        &self,
        actor: &Actor,
        new: &NewGuardrailSubmission<'_>,
    ) -> Result<GuardrailSubmission> {
        let NewGuardrailSubmission { id, name, organization_id, team_id, sealed, summary, note } = *new;
        let place = (organization_id, team_id);
        let mut tx = self.begin().await?;
        let row: GuardrailSubmission = sqlx::query_as(&format!(
            "INSERT INTO guardrail_submissions (id, name, team_id, organization_id, sealed, summary, note, submitted_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {SUBMISSION_FIELDS}"
        ))
        .bind(id)
        .bind(name)
        .bind(place.1)
        .bind(place.0)
        .bind(sealed)
        .bind(summary)
        .bind(note)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrail_submissions.create",
            ("guardrail_submission", id.to_string()),
            (place.0, Some(place.1)),
            None,
            Some(json!({"name": name, "team_id": place.1, "note": note, "settings": summary})),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Those this caller may see, newest first; only those waiting when `pending`.
    pub async fn list_guardrail_submissions(&self, pending: bool) -> Result<Vec<GuardrailSubmission>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(&format!(
            "SELECT {SUBMISSION_FIELDS} FROM guardrail_submissions WHERE (NOT $1 OR status = 'pending') \
             ORDER BY submitted_at DESC LIMIT 1000"
        ))
        .bind(pending)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn guardrail_submission(&self, id: Uuid) -> Result<Option<GuardrailSubmission>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!("SELECT {SUBMISSION_FIELDS} FROM guardrail_submissions WHERE id = $1"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// A waiting submission's sealed settings, for approving it.
    pub async fn guardrail_submission_sealed(&self, id: Uuid) -> Result<Option<Vec<u8>>> {
        let mut tx = self.begin().await?;
        let row: Option<(Option<Vec<u8>>,)> =
            sqlx::query_as("SELECT sealed FROM guardrail_submissions WHERE id = $1 AND status = 'pending'")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(row.and_then(|(s,)| s))
    }

    /// Adds the guardrail a waiting submission asks for, attached to its team, all at once.
    /// `sealed` is its settings sealed for the guardrail. `None` when it is no longer waiting.
    pub async fn approve_guardrail_submission(
        &self,
        actor: &Actor,
        id: Uuid,
        guardrail_id: Uuid,
        sealed: &[u8],
        decision_note: Option<&str>,
    ) -> Result<Option<GuardrailSubmission>> {
        let mut tx = self.begin().await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let waiting: Option<(String, Uuid, Option<Uuid>, Value)> = sqlx::query_as(
            "SELECT name, team_id, organization_id, summary FROM guardrail_submissions WHERE id = $1 AND status = 'pending' FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((name, team, org, summary)) = waiting else {
            return Ok(None);
        };
        sqlx::query(
            "INSERT INTO guardrails (id, name, enabled, sealed, created_by, updated_by) VALUES ($1, $2, true, $3, $4, $4)",
        )
        .bind(guardrail_id)
        .bind(&name)
        .bind(sealed)
        .bind(&by)
        .execute(&mut *tx)
        .await
        .map_err(named_twice("a guardrail already has that name"))?;
        let attachment = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO guardrail_attachments (id, guardrail, target_type, target_id, organization_id, team_id, created_by) \
             VALUES ($1, $2, 'team', $3, $4, $5, $6)",
        )
        .bind(attachment)
        .bind(&name)
        .bind(team.to_string())
        .bind(org)
        .bind(team)
        .bind(&by)
        .execute(&mut *tx)
        .await?;
        let row: GuardrailSubmission = sqlx::query_as(&format!(
            "UPDATE guardrail_submissions SET status = 'approved', sealed = NULL, guardrail_id = $2, decision_note = $3, \
             decided_by = $4, decided_at = now() WHERE id = $1 RETURNING {SUBMISSION_FIELDS}"
        ))
        .bind(id)
        .bind(guardrail_id)
        .bind(decision_note)
        .bind(&by)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrails.create",
            ("guardrail", guardrail_id.to_string()),
            (None, None),
            None,
            Some(summary),
        )
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrail_attachments.create",
            ("guardrail_attachment", attachment.to_string()),
            (org, Some(team)),
            None,
            Some(json!({"guardrail": name, "target_type": "team", "target_id": team})),
        )
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "guardrail_submissions.approve",
            ("guardrail_submission", id.to_string()),
            (org, Some(team)),
            Some(json!({"status": "pending"})),
            Some(json!({"status": "approved", "guardrail_id": guardrail_id, "decision_note": decision_note})),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(row))
    }

    /// Declines a waiting submission, or withdraws one, dropping its settings. `None` when it is
    /// no longer waiting, or this caller cannot see it.
    pub async fn close_guardrail_submission(
        &self,
        actor: &Actor,
        id: Uuid,
        status: &str,
        decision_note: Option<&str>,
    ) -> Result<Option<GuardrailSubmission>> {
        let mut tx = self.begin().await?;
        let row: Option<GuardrailSubmission> = sqlx::query_as(&format!(
            "UPDATE guardrail_submissions SET status = $2, sealed = NULL, decision_note = $3, decided_by = $4, decided_at = now() \
             WHERE id = $1 AND status = 'pending' RETURNING {SUBMISSION_FIELDS}"
        ))
        .bind(id)
        .bind(status)
        .bind(decision_note)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Self::audit(
            &mut tx,
            actor,
            if status == "declined" { "guardrail_submissions.decline" } else { "guardrail_submissions.withdraw" },
            ("guardrail_submission", id.to_string()),
            (row.organization_id, Some(row.team_id)),
            Some(json!({"status": "pending"})),
            Some(json!({"status": status, "decision_note": decision_note})),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(row))
    }
}
