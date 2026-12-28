//! Routing settings changed at run time, and policies: versioned sets of guardrails with the
//! conditions they apply under, and what they are attached to.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, Result, Store, StoreError};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct StoredRouterSettings {
    pub settings: Value,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

/// When a policy applies, besides where it is attached. Each list that is not empty must match.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyConditions {
    /// Model groups, each may end in `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Applies when the request carries any of these tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// `chat`, `completion`, `embedding`, `rerank`, `messages`, `responses`, `compaction` or `gemini`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_types: Vec<String>,
}

impl PolicyConditions {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.tags.is_empty() && self.call_types.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Policy {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// The policy whose live version this one builds on.
    pub parent_id: Option<Uuid>,
    /// The version in use; none until one is published.
    pub live_version: Option<i32>,
    /// The newest version made.
    pub latest_version: i32,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PolicyVersion {
    pub policy_id: Uuid,
    pub version: i32,
    /// Guardrails by name.
    pub guardrails: Vec<String>,
    /// Guardrails inherited from the parent that this version leaves out.
    pub exempt: Vec<String>,
    #[sqlx(json)]
    pub conditions: PolicyConditions,
    pub note: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// What a version holds.
#[derive(Debug, Clone, Default)]
pub struct PolicyVersionValues {
    pub guardrails: Vec<String>,
    pub exempt: Vec<String>,
    pub conditions: PolicyConditions,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PolicyAttachment {
    pub id: Uuid,
    pub policy_id: Uuid,
    /// `instance` (every request), `key`, `team`, `project`, `organization`, `model` or `tag`.
    pub target_type: String,
    /// An id, a model group's name or a tag; `*` for the instance.
    pub target_id: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewPolicyAttachment {
    pub policy_id: Uuid,
    pub target_type: String,
    pub target_id: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
}

/// Which past requests a policy would have reached, for estimating its effect.
#[derive(Debug, Clone, Default)]
pub struct PolicyReach {
    pub since: Option<DateTime<Utc>>,
    /// Attached to the instance: every request.
    pub everywhere: bool,
    pub keys: Vec<Uuid>,
    pub teams: Vec<Uuid>,
    pub projects: Vec<Uuid>,
    pub organizations: Vec<Uuid>,
    /// Attached to these model groups (exact names).
    pub models: Vec<String>,
    /// Attached to these tags.
    pub tags: Vec<String>,
    pub conditions: PolicyConditions,
}

/// The estimate: how many requests, from how many keys and teams, over what span.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PolicyImpact {
    pub requests: i64,
    pub keys: i64,
    pub teams: i64,
    pub first_at: Option<DateTime<Utc>>,
    pub last_at: Option<DateTime<Utc>>,
}

const POLICY_FIELDS: &str = "p.id, p.name, p.description, p.parent_id, p.live_version, \
     coalesce((SELECT max(v.version) FROM policy_versions v WHERE v.policy_id = p.id), 0) AS latest_version, \
     p.created_by, p.created_at, p.updated_by, p.updated_at";

fn conflict(what: &'static str) -> impl Fn(sqlx::Error) -> StoreError {
    move |e| match &e {
        sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("23505") | Some("23503")) => {
            StoreError::Conflict(what.into())
        }
        _ => StoreError::from(e),
    }
}

/// A model pattern as a `LIKE` pattern: `*` matches anything, everything else only itself.
pub fn like_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        match c {
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '*' => out.push('%'),
            c => out.push(c),
        }
    }
    out
}

impl Store {
    // -----------------------------------------------------------------------------------------
    // Routing settings
    // -----------------------------------------------------------------------------------------

    pub async fn router_settings(&self) -> Result<Option<StoredRouterSettings>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT settings, updated_by, updated_at FROM router_settings WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Replaces the routing settings in use on every instance. The audit log keeps them whole, before
    /// and after, since nothing in them is secret.
    pub async fn put_router_settings(&self, actor: &Actor, settings: &Value, before: &Value) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO router_settings (id, settings, updated_by) VALUES (1, $1, $2) \
             ON CONFLICT (id) DO UPDATE SET settings = EXCLUDED.settings, updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(settings)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .execute(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "router_settings.put",
            ("router_settings", "instance".into()),
            (None, None),
            Some(before.clone()),
            Some(settings.clone()),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Goes back to the configuration file's settings. Answers whether there were any to remove.
    pub async fn delete_router_settings(&self, actor: &Actor) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<(Value,)> = sqlx::query_as("DELETE FROM router_settings WHERE id = 1 RETURNING settings")
            .fetch_optional(&mut *tx)
            .await?;
        let gone = before.is_some();
        if let Some((before,)) = before {
            Self::audit(
                &mut tx,
                actor,
                "router_settings.delete",
                ("router_settings", "instance".into()),
                (None, None),
                Some(before),
                None,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }

    // -----------------------------------------------------------------------------------------
    // Policies
    // -----------------------------------------------------------------------------------------

    /// Makes a policy with its first version, which is live at once.
    pub async fn create_policy(
        &self,
        actor: &Actor,
        name: &str,
        description: Option<&str>,
        parent_id: Option<Uuid>,
        first: &PolicyVersionValues,
    ) -> Result<Policy> {
        let mut tx = self.begin().await?;
        let id = Uuid::now_v7();
        let by = format!("{}:{}", actor.kind, actor.id);
        sqlx::query(
            "INSERT INTO policies (id, name, description, parent_id, live_version, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, 1, $5, $5)",
        )
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(parent_id)
        .bind(&by)
        .execute(&mut *tx)
        .await
        .map_err(conflict("a policy already has that name"))?;
        let version = Self::insert_version(&mut tx, id, 1, first, &by).await?;
        let policy: Policy = sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "policies.create",
            ("policy", id.to_string()),
            (None, None),
            None,
            Some(json!({"name": name, "description": description, "parent_id": parent_id, "version": version})),
        )
        .await?;
        tx.commit().await?;
        Ok(policy)
    }

    async fn insert_version(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
        version: i32,
        v: &PolicyVersionValues,
        by: &str,
    ) -> Result<PolicyVersion> {
        let row = sqlx::query_as(
            "INSERT INTO policy_versions (policy_id, version, guardrails, exempt, conditions, note, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(id)
        .bind(version)
        .bind(&v.guardrails)
        .bind(&v.exempt)
        .bind(sqlx::types::Json(&v.conditions))
        .bind(&v.note)
        .bind(by)
        .fetch_one(&mut **tx)
        .await?;
        Ok(row)
    }

    pub async fn list_policies(&self) -> Result<Vec<Policy>> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p ORDER BY p.name LIMIT 10000"))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn policy(&self, id: Uuid) -> Result<Option<Policy>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p WHERE p.id = $1"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Newest first.
    pub async fn policy_versions(&self, id: Uuid) -> Result<Vec<PolicyVersion>> {
        let mut tx = self.begin().await?;
        let rows =
            sqlx::query_as("SELECT * FROM policy_versions WHERE policy_id = $1 ORDER BY version DESC LIMIT 1000")
                .bind(id)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn policy_version(&self, id: Uuid, version: i32) -> Result<Option<PolicyVersion>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT * FROM policy_versions WHERE policy_id = $1 AND version = $2")
            .bind(id)
            .bind(version)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Every policy with its live version, for working out which guardrails apply.
    pub async fn live_policies(&self) -> Result<Vec<(Policy, PolicyVersion)>> {
        let policies = self.list_policies().await?;
        let mut tx = self.begin().await?;
        let versions: Vec<PolicyVersion> = sqlx::query_as(
            "SELECT v.* FROM policy_versions v JOIN policies p ON p.id = v.policy_id AND p.live_version = v.version",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut by_id: std::collections::HashMap<Uuid, PolicyVersion> =
            versions.into_iter().map(|v| (v.policy_id, v)).collect();
        Ok(policies.into_iter().filter_map(|p| by_id.remove(&p.id).map(|v| (p, v))).collect())
    }

    /// Adds a version after the newest, live at once when `publish`.
    pub async fn add_policy_version(
        &self,
        actor: &Actor,
        id: Uuid,
        values: &PolicyVersionValues,
        publish: bool,
    ) -> Result<Option<PolicyVersion>> {
        let mut tx = self.begin().await?;
        // Locks the policy so two saves cannot take the same number.
        let found: Option<(Option<i32>,)> =
            sqlx::query_as("SELECT live_version FROM policies WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((live,)) = found else {
            return Ok(None);
        };
        let (next,): (i32,) =
            sqlx::query_as("SELECT coalesce(max(version), 0) + 1 FROM policy_versions WHERE policy_id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let by = format!("{}:{}", actor.kind, actor.id);
        let version = Self::insert_version(&mut tx, id, next, values, &by).await?;
        if publish {
            sqlx::query("UPDATE policies SET live_version = $2, updated_by = $3, updated_at = now() WHERE id = $1")
                .bind(id)
                .bind(next)
                .bind(&by)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("UPDATE policies SET updated_by = $2, updated_at = now() WHERE id = $1")
                .bind(id)
                .bind(&by)
                .execute(&mut *tx)
                .await?;
        }
        Self::audit(
            &mut tx,
            actor,
            "policies.version",
            ("policy", id.to_string()),
            (None, None),
            Some(json!({"live_version": live})),
            Some(json!({"version": version, "live_version": if publish { Some(next) } else { live }})),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    /// Changes what a policy says about itself: its description and what it builds on.
    pub async fn update_policy(
        &self,
        actor: &Actor,
        id: Uuid,
        description: Option<Option<&str>>,
        parent_id: Option<Option<Uuid>>,
    ) -> Result<Option<Policy>> {
        let mut tx = self.begin().await?;
        let before: Option<Policy> =
            sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p WHERE p.id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE policies SET description = CASE WHEN $2 THEN $3 ELSE description END, \
             parent_id = CASE WHEN $4 THEN $5 ELSE parent_id END, updated_by = $6, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(description.is_some())
        .bind(description.flatten())
        .bind(parent_id.is_some())
        .bind(parent_id.flatten())
        .bind(format!("{}:{}", actor.kind, actor.id))
        .execute(&mut *tx)
        .await
        .map_err(conflict("there is no policy with that id to build on"))?;
        let after: Policy = sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "policies.update",
            ("policy", id.to_string()),
            (None, None),
            Some(json!({"description": before.description, "parent_id": before.parent_id})),
            Some(json!({"description": after.description, "parent_id": after.parent_id})),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(after))
    }

    /// Makes another version live: publishing a newer one, or rolling back to an older one. `None`
    /// when there is no such policy or version.
    pub async fn set_live_policy_version(&self, actor: &Actor, id: Uuid, version: i32) -> Result<Option<Policy>> {
        let mut tx = self.begin().await?;
        let before: Option<(Option<i32>,)> = sqlx::query_as(
            "SELECT p.live_version FROM policies p WHERE p.id = $1 \
             AND EXISTS (SELECT 1 FROM policy_versions v WHERE v.policy_id = p.id AND v.version = $2) FOR UPDATE",
        )
        .bind(id)
        .bind(version)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((live,)) = before else {
            return Ok(None);
        };
        sqlx::query("UPDATE policies SET live_version = $2, updated_by = $3, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(version)
            .bind(format!("{}:{}", actor.kind, actor.id))
            .execute(&mut *tx)
            .await?;
        let after: Policy = sqlx::query_as(&format!("SELECT {POLICY_FIELDS} FROM policies p WHERE p.id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "policies.publish",
            ("policy", id.to_string()),
            (None, None),
            Some(json!({"live_version": live})),
            Some(json!({"live_version": version})),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(after))
    }

    /// Removes a policy, its versions and attachments. A policy others build on stays (a conflict).
    pub async fn delete_policy(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<(String,)> = sqlx::query_as("DELETE FROM policies WHERE id = $1 RETURNING name")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(conflict("other policies build on this one; change them first"))?;
        let Some((name,)) = before else {
            return Ok(false);
        };
        Self::audit(
            &mut tx,
            actor,
            "policies.delete",
            ("policy", id.to_string()),
            (None, None),
            Some(json!({"name": name})),
            None,
        )
        .await?;
        tx.commit().await.map_err(conflict("other policies build on this one; change them first"))?;
        Ok(true)
    }

    // -----------------------------------------------------------------------------------------
    // Attachments
    // -----------------------------------------------------------------------------------------

    pub async fn attach_policy(&self, actor: &Actor, new: &NewPolicyAttachment) -> Result<PolicyAttachment> {
        let mut tx = self.begin().await?;
        let row: PolicyAttachment = sqlx::query_as(
            "INSERT INTO policy_attachments (id, policy_id, target_type, target_id, organization_id, team_id, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(new.policy_id)
        .bind(&new.target_type)
        .bind(&new.target_id)
        .bind(new.organization_id)
        .bind(new.team_id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await
        .map_err(conflict("that policy is already attached there"))?;
        Self::audit(
            &mut tx,
            actor,
            "policy_attachments.create",
            ("policy_attachment", row.id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(json!({"policy_id": row.policy_id, "target_type": row.target_type, "target_id": row.target_id})),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Those this caller may see, or every one for a system store.
    pub async fn list_policy_attachments(&self) -> Result<Vec<PolicyAttachment>> {
        let mut tx = self.begin().await?;
        let rows =
            sqlx::query_as("SELECT * FROM policy_attachments ORDER BY policy_id, target_type, target_id LIMIT 10000")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn policy_attachment(&self, id: Uuid) -> Result<Option<PolicyAttachment>> {
        let mut tx = self.begin().await?;
        let row =
            sqlx::query_as("SELECT * FROM policy_attachments WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Answers whether there was one this caller could see to remove.
    pub async fn detach_policy(&self, actor: &Actor, id: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let before: Option<PolicyAttachment> =
            sqlx::query_as("DELETE FROM policy_attachments WHERE id = $1 RETURNING *")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(before) = before else {
            return Ok(false);
        };
        Self::audit(
            &mut tx,
            actor,
            "policy_attachments.delete",
            ("policy_attachment", id.to_string()),
            (before.organization_id, before.team_id),
            Some(json!({"policy_id": before.policy_id, "target_type": before.target_type, "target_id": before.target_id})),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// How many recorded requests a policy would have reached: those through its attachments that
    /// meet its conditions. Models are matched as requests named them, as guardrails match them,
    /// which also counts requests stopped before reaching one. For instance administrators, who see every request.
    pub async fn policy_impact(&self, reach: &PolicyReach) -> Result<PolicyImpact> {
        let models: Vec<String> = reach.conditions.models.iter().map(|m| like_pattern(m)).collect();
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(
            "SELECT count(*) AS requests, count(DISTINCT api_key_id) AS keys, count(DISTINCT team_id) AS teams, \
             min(started_at) AS first_at, max(started_at) AS last_at FROM request_logs \
             WHERE ($1::timestamptz IS NULL OR started_at >= $1) \
             AND ($2 OR api_key_id = ANY ($3) OR team_id = ANY ($4) OR project_id = ANY ($5) \
                  OR organization_id = ANY ($6) OR coalesce(requested_model, model_group) = ANY ($7) OR tags && $8) \
             AND (cardinality($9::text[]) = 0 OR coalesce(requested_model, model_group) LIKE ANY ($9)) \
             AND (cardinality($10::text[]) = 0 OR tags && $10) \
             AND (cardinality($11::text[]) = 0 OR call_type = ANY ($11))",
        )
        .bind(reach.since)
        .bind(reach.everywhere)
        .bind(&reach.keys)
        .bind(&reach.teams)
        .bind(&reach.projects)
        .bind(&reach.organizations)
        .bind(&reach.models)
        .bind(&reach.tags)
        .bind(&models)
        .bind(&reach.conditions.tags)
        .bind(&reach.conditions.call_types)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_patterns_match_only_what_they_say() {
        assert_eq!(like_pattern("gpt-4*"), "gpt-4%");
        assert_eq!(like_pattern("a_b%c"), "a\\_b\\%c");
        assert_eq!(like_pattern("exact"), "exact");
    }
}
