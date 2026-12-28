//! Scheduled key work, identity-provider mappings, runtime single sign-on, command-line sign-in and
//! the models teams bring themselves.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Actor, ApiKey, CliLogin, Customer, GroupBinding, JwtKeyMapping, KEY_COLUMNS, Page, Paged, PriceAdjustment,
    PriceOverride, Result, SsoProvider, Store, StoreError, Team, TeamModel, paged, snapshot,
};

/// A provider added at runtime. The caller has already encrypted the secret.
#[derive(Debug, Clone)]
pub struct NewSsoProvider {
    pub id: String,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Vec<u8>,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub identity: Value,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SsoPatch {
    pub issuer: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<Vec<u8>>,
    pub redirect_uri: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub identity: Option<Value>,
    pub enabled: Option<bool>,
}

/// A provider with its encrypted secret, for this gateway to use.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredSso {
    pub id: String,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Vec<u8>,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub identity: Value,
}

/// What kind of row a stored secret belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewrapKind {
    TeamModel,
    SsoProvider,
    CacheSettings,
    LogDestination,
    Credential,
    StoredModel,
    Guardrail,
    GuardrailSubmission,
    AlertRule,
}

/// A login started by a command-line tool.
#[derive(Debug, Clone)]
pub struct NewCliLogin {
    pub device_hash: Vec<u8>,
    pub user_code: String,
    pub expires_at: DateTime<Utc>,
}

/// A team's model. The caller has already encrypted the credentials, under `id`.
#[derive(Debug, Clone)]
pub struct NewTeamModel {
    pub id: Uuid,
    pub team_id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
    pub secrets: Vec<u8>,
    pub has_api_key: bool,
    pub credential_names: Vec<String>,
    pub weight: i32,
    pub order_index: i32,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub max_parallel: Option<i32>,
    pub timeout_ms: Option<i64>,
    pub stream_timeout_ms: Option<i64>,
    pub max_input_tokens: Option<i64>,
    pub mode: String,
}

/// `None` leaves a field as it is; settings that can be cleared are replaced together by the caller.
#[derive(Debug, Clone, Default)]
pub struct TeamModelPatch {
    pub model: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
    pub secrets: Option<(Vec<u8>, bool, Vec<String>)>,
    pub weight: Option<i32>,
    pub order_index: Option<i32>,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub max_parallel: Option<i32>,
    pub timeout_ms: Option<i64>,
    pub stream_timeout_ms: Option<i64>,
    pub max_input_tokens: Option<i64>,
}

/// A team's model with its encrypted credentials, for routing.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredTeamModel {
    #[sqlx(flatten)]
    pub model: TeamModel,
    pub secrets: Vec<u8>,
}

const SSO_COLUMNS: &str = "id, issuer, client_id, redirect_uri, scopes, identity, enabled, created_at, updated_at";

const TEAM_MODEL_COLUMNS: &str = "id, team_id, organization_id, name, provider, model, api_base, api_version, region, has_api_key, \
     credential_names, weight, order_index, rpm, tpm, max_parallel, timeout_ms, stream_timeout_ms, max_input_tokens, mode, \
     created_by, created_at, updated_at";

impl Store {
    // -----------------------------------------------------------------------------------------
    // Scheduled key work
    // -----------------------------------------------------------------------------------------

    /// Claims keys due for rotation, moving their next attempt `lease_secs` away, so other instances
    /// leave them alone and a failed delivery tries again later.
    pub async fn claim_due_rotations(&self, limit: i64, lease_secs: f64) -> Result<Vec<ApiKey>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!(
            "UPDATE api_keys SET next_rotation_at = now() + make_interval(secs => $2) WHERE id IN ( \
               SELECT id FROM api_keys WHERE next_rotation_at <= now() AND deleted_at IS NULL AND NOT blocked \
               AND (expires_at IS NULL OR expires_at > now()) ORDER BY next_rotation_at LIMIT $1 FOR UPDATE SKIP LOCKED \
             ) RETURNING {KEY_COLUMNS}"
        ))
        .bind(limit)
        .bind(lease_secs)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Claims keys expiring within `within_secs` that have not been warned about, with the address
    /// of each one's owner. At most once: a key claimed here is not offered again unless released.
    pub async fn claim_expiring_keys(&self, within_secs: f64, limit: i64) -> Result<Vec<(ApiKey, Option<String>)>> {
        let mut tx = self.begin().await?;
        let keys: Vec<ApiKey> = sqlx::query_as(&format!(
            "UPDATE api_keys SET expiry_alert_sent_at = now() WHERE id IN ( \
               SELECT id FROM api_keys WHERE expires_at > now() AND expires_at <= now() + make_interval(secs => $1) \
               AND expiry_alert_sent_at IS NULL AND deleted_at IS NULL AND NOT blocked \
               ORDER BY expires_at LIMIT $2 FOR UPDATE SKIP LOCKED \
             ) RETURNING {KEY_COLUMNS}"
        ))
        .bind(within_secs)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let email: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
                .bind(key.user_id)
                .fetch_optional(&mut *tx)
                .await?;
            out.push((key, email));
        }
        tx.commit().await?;
        Ok(out)
    }

    /// Lets an alert that could not be delivered be claimed again.
    pub async fn release_expiry_alert(&self, key: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE api_keys SET expiry_alert_sent_at = NULL WHERE id = $1")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Customers seen for the first time
    // -----------------------------------------------------------------------------------------

    /// Records a customer on first sight. The action skips the invalidation notice: nothing cached
    /// depends on a customer that did not exist, and a busy gateway would otherwise empty every
    /// cache once per new end user.
    pub async fn ensure_customer(
        &self,
        org: Option<Uuid>,
        external_id: &str,
        models: &[String],
        allowed_regions: &[String],
    ) -> Result<Customer> {
        let mut tx = self.begin().await?;
        let inserted: Option<Customer> = sqlx::query_as(
            "INSERT INTO customers (id, organization_id, external_id, models, allowed_regions) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (coalesce(organization_id, '00000000-0000-0000-0000-000000000000'), external_id) DO NOTHING RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(org)
        .bind(external_id)
        .bind(models)
        .bind(allowed_regions)
        .fetch_optional(&mut *tx)
        .await?;
        let customer = match inserted {
            Some(c) => {
                let actor = Actor { kind: "gateway", id: "auto-create".into(), request_id: None, if_match: None };
                Self::audit(
                    &mut tx,
                    &actor,
                    "auth.customer_created",
                    ("customer", c.id.to_string()),
                    (org, None),
                    None,
                    Some(snapshot(&c)),
                )
                .await?;
                c
            }
            None => {
                sqlx::query_as(
                    "SELECT * FROM customers WHERE organization_id IS NOT DISTINCT FROM $1 AND external_id = $2",
                )
                .bind(org)
                .bind(external_id)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        tx.commit().await?;
        Ok(customer)
    }

    // -----------------------------------------------------------------------------------------
    // Teams people join themselves
    // -----------------------------------------------------------------------------------------

    /// Teams a user may join: open ones outside any organization, or in an organization they belong to.
    pub async fn available_teams(&self, user: Uuid) -> Result<Vec<Team>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT t.* FROM teams t WHERE t.self_join AND NOT t.blocked \
             AND NOT EXISTS (SELECT 1 FROM team_members m WHERE m.team_id = t.id AND m.user_id = $1) \
             AND (t.organization_id IS NULL OR EXISTS ( \
                 SELECT 1 FROM organization_members m WHERE m.organization_id = t.organization_id AND m.user_id = $1)) \
             ORDER BY t.name LIMIT 500",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Joins an open team, re-checking under the row lock that it is still open to this user.
    pub async fn join_team(&self, actor: &Actor, team: Uuid, user: Uuid) -> Result<Team> {
        let mut tx = self.begin().await?;
        let t: Team = sqlx::query_as(
            "SELECT t.* FROM teams t WHERE t.id = $1 AND t.self_join AND NOT t.blocked \
             AND (t.organization_id IS NULL OR EXISTS ( \
                 SELECT 1 FROM organization_members m WHERE m.organization_id = t.organization_id AND m.user_id = $2)) \
             FOR UPDATE OF t",
        )
        .bind(team)
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO team_members (team_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(team)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.members.join",
            ("team", team.to_string()),
            (t.organization_id, Some(team)),
            None,
            Some(json!({"user_id": user})),
        )
        .await?;
        tx.commit().await?;
        Ok(t)
    }

    // -----------------------------------------------------------------------------------------
    // What a provider's groups mean here
    // -----------------------------------------------------------------------------------------

    /// Adds `grants` for a new user, from the deployment's defaults.
    pub async fn apply_user_defaults(
        &self,
        actor: &Actor,
        user: Uuid,
        models: &[String],
        organizations: &[Uuid],
        teams: &[Uuid],
        grants: &[(String, String, Option<Uuid>)],
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE users SET models = $2 WHERE id = $1 AND models = '{}'")
            .bind(user)
            .bind(models)
            .execute(&mut *tx)
            .await?;
        for org in organizations {
            sqlx::query(
                "INSERT INTO organization_members (organization_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(org)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        }
        for team in teams {
            sqlx::query("INSERT INTO team_members (team_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(team)
                .bind(user)
                .execute(&mut *tx)
                .await?;
        }
        for (role, scope_type, scope_id) in grants {
            sqlx::query(
                "INSERT INTO role_bindings (id, user_id, role_id, scope_type, scope_id) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(user)
            .bind(role)
            .bind(scope_type)
            .bind(scope_id)
            .execute(&mut *tx)
            .await?;
        }
        Self::audit(
            &mut tx,
            actor,
            "users.defaults",
            ("user", user.to_string()),
            (None, None),
            None,
            Some(json!({"models": models, "organizations": organizations, "teams": teams})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn create_group_binding(
        &self,
        actor: &Actor,
        b: &GroupBinding,
        scope: (Option<Uuid>, Option<Uuid>),
    ) -> Result<GroupBinding> {
        let mut tx = self.begin().await?;
        let out: GroupBinding = sqlx::query_as(
            "INSERT INTO group_bindings (id, provider, group_name, role_id, scope_type, scope_id, team_member) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(b.id)
        .bind(&b.provider)
        .bind(&b.group_name)
        .bind(&b.role_id)
        .bind(&b.scope_type)
        .bind(b.scope_id)
        .bind(b.team_member)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "group_bindings.create",
            ("group_binding", out.id.to_string()),
            scope,
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_group_binding(&self, id: Uuid) -> Result<GroupBinding> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM group_bindings WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_group_bindings(&self, page: Page) -> Result<Paged<GroupBinding>> {
        let mut tx = self.begin().await?;
        let rows: Vec<GroupBinding> =
            sqlx::query_as("SELECT * FROM group_bindings WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2")
                .bind(page.after)
                .bind(page.limit + 1)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |b| b.id))
    }

    pub async fn delete_group_binding(
        &self,
        actor: &Actor,
        id: Uuid,
        scope: (Option<Uuid>, Option<Uuid>),
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: GroupBinding =
            sqlx::query_as("DELETE FROM group_bindings WHERE id = $1 RETURNING *").bind(id).fetch_one(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "group_bindings.delete",
            ("group_binding", id.to_string()),
            scope,
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The bindings that apply to these groups from this provider.
    pub async fn bindings_for_groups(&self, provider: &str, groups: &[String]) -> Result<Vec<GroupBinding>> {
        if groups.is_empty() {
            return Ok(vec![]);
        }
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM group_bindings WHERE group_name = ANY($1) AND (provider IS NULL OR provider = $2)",
        )
        .bind(groups)
        .bind(provider)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Makes a user's memberships from one provider exactly `teams`. Memberships from elsewhere stay.
    /// Writes only when something differs, because a write empties the caches on every instance.
    pub async fn sync_provider_teams(&self, actor: &Actor, provider: &str, user: Uuid, teams: &[Uuid]) -> Result<bool> {
        let source = format!("idp:{provider}");
        let mut tx = self.begin().await?;
        let current: Vec<Uuid> =
            sqlx::query_scalar("SELECT team_id FROM team_members WHERE user_id = $1 AND source = $2")
                .bind(user)
                .bind(&source)
                .fetch_all(&mut *tx)
                .await?;
        let existing: Vec<Uuid> = sqlx::query_scalar("SELECT team_id FROM team_members WHERE user_id = $1")
            .bind(user)
            .fetch_all(&mut *tx)
            .await?;
        let to_add: Vec<Uuid> = teams.iter().filter(|t| !existing.contains(t)).copied().collect();
        let to_remove: Vec<Uuid> = current.iter().filter(|t| !teams.contains(t)).copied().collect();
        if to_add.is_empty() && to_remove.is_empty() {
            return Ok(false);
        }
        for team in &to_add {
            let org: Option<Uuid> = sqlx::query_scalar("SELECT organization_id FROM teams WHERE id = $1")
                .bind(team)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            if let Some(org) = org {
                // A member of a team belongs to its organization, as everywhere else.
                sqlx::query(
                    "INSERT INTO organization_members (organization_id, user_id, source) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(org)
                .bind(user)
                .bind(&source)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO team_members (team_id, user_id, source) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(team)
            .bind(user)
            .bind(&source)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DELETE FROM team_members WHERE user_id = $1 AND source = $2 AND team_id = ANY($3)")
            .bind(user)
            .bind(&source)
            .bind(&to_remove)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.members.sync",
            ("user", user.to_string()),
            (None, None),
            None,
            Some(json!({"provider": provider, "added": to_add, "removed": to_remove})),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The team of this name in `org`, created if `create` allows it.
    pub async fn team_by_name(
        &self,
        actor: &Actor,
        org: Option<Uuid>,
        name: &str,
        create: bool,
    ) -> Result<Option<Team>> {
        let mut tx = self.begin().await?;
        let found: Option<Team> = sqlx::query_as(
            "SELECT * FROM teams WHERE organization_id IS NOT DISTINCT FROM $1 AND lower(name) = lower($2)",
        )
        .bind(org)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        if found.is_some() || !create {
            return Ok(found);
        }
        match self.create_team(actor, org, name, vec![], json!({})).await {
            Ok(team) => Ok(Some(team)),
            // Another request for the same new team got there first.
            Err(StoreError::Conflict(_)) => {
                let mut tx = self.begin().await?;
                let team = sqlx::query_as(
                    "SELECT * FROM teams WHERE organization_id IS NOT DISTINCT FROM $1 AND lower(name) = lower($2)",
                )
                .bind(org)
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(team)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether the user belongs to the organization.
    pub async fn is_org_member(&self, org: Uuid, user: Uuid) -> Result<bool> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization_members WHERE organization_id = $1 AND user_id = $2)",
        )
        .bind(org)
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The teams a user belongs to, as a sign-in page offers them.
    pub async fn teams_of_user(&self, user: Uuid) -> Result<Vec<Team>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT t.* FROM teams t JOIN team_members m ON m.team_id = t.id WHERE m.user_id = $1 AND NOT t.blocked ORDER BY t.name",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Tokens that act as a key
    // -----------------------------------------------------------------------------------------

    pub async fn create_jwt_mapping(
        &self,
        actor: &Actor,
        issuer: &str,
        subject: &str,
        key: &ApiKey,
    ) -> Result<JwtKeyMapping> {
        let mut tx = self.begin().await?;
        let out: JwtKeyMapping = sqlx::query_as(
            "INSERT INTO jwt_key_mappings (id, issuer, subject, key_id, created_by) VALUES ($1, $2, $3, $4, $5) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(issuer)
        .bind(subject)
        .bind(key.id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "jwt_key_mappings.create",
            ("jwt_key_mapping", out.id.to_string()),
            (key.organization_id, key.team_id),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_jwt_mapping(&self, id: Uuid) -> Result<JwtKeyMapping> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM jwt_key_mappings WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_jwt_mappings(&self, page: Page) -> Result<Paged<JwtKeyMapping>> {
        let mut tx = self.begin().await?;
        let rows: Vec<JwtKeyMapping> =
            sqlx::query_as("SELECT * FROM jwt_key_mappings WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2")
                .bind(page.after)
                .bind(page.limit + 1)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |m| m.id))
    }

    pub async fn delete_jwt_mapping(&self, actor: &Actor, id: Uuid, key: &ApiKey) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: JwtKeyMapping = sqlx::query_as("DELETE FROM jwt_key_mappings WHERE id = $1 RETURNING *")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "jwt_key_mappings.delete",
            ("jwt_key_mapping", id.to_string()),
            (key.organization_id, key.team_id),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Single sign-on providers configured at runtime
    // -----------------------------------------------------------------------------------------

    pub async fn create_sso_provider(&self, actor: &Actor, p: NewSsoProvider) -> Result<SsoProvider> {
        let mut tx = self.begin().await?;
        let out: SsoProvider = sqlx::query_as(&format!(
            "INSERT INTO sso_providers (id, issuer, client_id, client_secret, redirect_uri, scopes, identity, enabled) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {SSO_COLUMNS}"
        ))
        .bind(&p.id)
        .bind(&p.issuer)
        .bind(&p.client_id)
        .bind(&p.client_secret)
        .bind(&p.redirect_uri)
        .bind(&p.scopes)
        .bind(&p.identity)
        .bind(p.enabled)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "sso_providers.create",
            ("sso_provider", out.id.clone()),
            (None, None),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_sso_provider(&self, id: &str) -> Result<SsoProvider> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {SSO_COLUMNS} FROM sso_providers WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_sso_providers(&self) -> Result<Vec<SsoProvider>> {
        let mut tx = self.begin().await?;
        let out =
            sqlx::query_as(&format!("SELECT {SSO_COLUMNS} FROM sso_providers ORDER BY id")).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn update_sso_provider(&self, actor: &Actor, id: &str, p: SsoPatch) -> Result<SsoProvider> {
        let mut tx = self.begin().await?;
        let before: SsoProvider =
            sqlx::query_as(&format!("SELECT {SSO_COLUMNS} FROM sso_providers WHERE id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let after: SsoProvider = sqlx::query_as(&format!(
            "UPDATE sso_providers SET issuer = coalesce($2, issuer), client_id = coalesce($3, client_id), \
             client_secret = coalesce($4, client_secret), redirect_uri = coalesce($5, redirect_uri), scopes = coalesce($6, scopes), \
             identity = coalesce($7, identity), enabled = coalesce($8, enabled), updated_at = now() \
             WHERE id = $1 RETURNING {SSO_COLUMNS}"
        ))
        .bind(id)
        .bind(p.issuer)
        .bind(p.client_id)
        .bind(p.client_secret)
        .bind(p.redirect_uri)
        .bind(p.scopes)
        .bind(p.identity)
        .bind(p.enabled)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "sso_providers.update",
            ("sso_provider", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_sso_provider(&self, actor: &Actor, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: SsoProvider =
            sqlx::query_as(&format!("DELETE FROM sso_providers WHERE id = $1 RETURNING {SSO_COLUMNS}"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        Self::audit(
            &mut tx,
            actor,
            "sso_providers.delete",
            ("sso_provider", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Enabled providers with their encrypted secrets, for this gateway to use.
    pub async fn enabled_sso_providers(&self) -> Result<Vec<StoredSso>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT id, issuer, client_id, client_secret, redirect_uri, scopes, identity FROM sso_providers WHERE enabled",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Command-line sign-in
    // -----------------------------------------------------------------------------------------

    pub async fn create_cli_login(&self, l: NewCliLogin) -> Result<()> {
        sqlx::query("INSERT INTO cli_logins (device_hash, user_code, expires_at) VALUES ($1, $2, $3)")
            .bind(&l.device_hash)
            .bind(&l.user_code)
            .bind(l.expires_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// A login awaiting approval, by the code the person typed.
    pub async fn pending_cli_login(&self, user_code: &str) -> Result<Option<CliLogin>> {
        Ok(sqlx::query_as(
            "SELECT user_code, user_id, team_id, approved_at, consumed_at, last_poll_at, expires_at FROM cli_logins \
             WHERE user_code = $1 AND approved_at IS NULL AND expires_at > now()",
        )
        .bind(user_code)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Approves a login once. Answers `NotFound` if it is gone or already approved.
    pub async fn approve_cli_login(
        &self,
        actor: &Actor,
        user_code: &str,
        user: Uuid,
        team: Option<Uuid>,
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "UPDATE cli_logins SET approved_at = now(), user_id = $2, team_id = $3 \
             WHERE user_code = $1 AND approved_at IS NULL AND expires_at > now() RETURNING user_code",
        )
        .bind(user_code)
        .bind(user)
        .bind(team)
        .fetch_one(&mut *tx)
        .await
        .map(|_: sqlx::postgres::PgRow| ())?;
        Self::audit(
            &mut tx,
            actor,
            "auth.cli_login_approved",
            ("user", user.to_string()),
            (None, team),
            None,
            Some(json!({"team_id": team})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A poll by the tool. An approved login is handed over exactly once.
    pub async fn poll_cli_login(&self, device_hash: &[u8]) -> Result<Option<(CliLogin, bool)>> {
        let mut tx = self.pool.begin().await?;
        let found: Option<CliLogin> = sqlx::query_as(
            "SELECT user_code, user_id, team_id, approved_at, consumed_at, last_poll_at, expires_at FROM cli_logins \
             WHERE device_hash = $1 AND expires_at > now() AND consumed_at IS NULL FOR UPDATE",
        )
        .bind(device_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(login) = found else {
            return Ok(None);
        };
        let claim = login.approved_at.is_some();
        sqlx::query(
            "UPDATE cli_logins SET last_poll_at = now(), consumed_at = CASE WHEN $2 THEN now() ELSE NULL END WHERE device_hash = $1",
        )
        .bind(device_hash)
        .bind(claim)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some((login, claim)))
    }

    // -----------------------------------------------------------------------------------------
    // Models a team brings itself
    // -----------------------------------------------------------------------------------------

    pub async fn create_team_model(&self, actor: &Actor, m: NewTeamModel) -> Result<TeamModel> {
        let mut tx = self.begin().await?;
        let out: TeamModel = sqlx::query_as(&format!(
            "INSERT INTO team_models (id, team_id, organization_id, name, provider, model, api_base, api_version, region, secrets, \
             has_api_key, credential_names, weight, order_index, rpm, tpm, max_parallel, timeout_ms, stream_timeout_ms, \
             max_input_tokens, mode, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22) \
             RETURNING {TEAM_MODEL_COLUMNS}"
        ))
        .bind(m.id)
        .bind(m.team_id)
        .bind(m.organization_id)
        .bind(&m.name)
        .bind(&m.provider)
        .bind(&m.model)
        .bind(&m.api_base)
        .bind(&m.api_version)
        .bind(&m.region)
        .bind(&m.secrets)
        .bind(m.has_api_key)
        .bind(&m.credential_names)
        .bind(m.weight)
        .bind(m.order_index)
        .bind(m.rpm)
        .bind(m.tpm)
        .bind(m.max_parallel)
        .bind(m.timeout_ms)
        .bind(m.stream_timeout_ms)
        .bind(m.max_input_tokens)
        .bind(&m.mode)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "team_models.create",
            ("team_model", out.id.to_string()),
            (out.organization_id, Some(out.team_id)),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_team_model(&self, id: Uuid) -> Result<TeamModel> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {TEAM_MODEL_COLUMNS} FROM team_models WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_team_models(&self, team: Uuid, page: Page) -> Result<Paged<TeamModel>> {
        let mut tx = self.begin().await?;
        let rows: Vec<TeamModel> = sqlx::query_as(&format!(
            "SELECT {TEAM_MODEL_COLUMNS} FROM team_models WHERE team_id = $1 AND ($2::uuid IS NULL OR id > $2) ORDER BY id LIMIT $3"
        ))
        .bind(team)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |m| m.id))
    }

    pub async fn update_team_model(&self, actor: &Actor, id: Uuid, p: TeamModelPatch) -> Result<TeamModel> {
        let mut tx = self.begin().await?;
        let before: TeamModel =
            sqlx::query_as(&format!("SELECT {TEAM_MODEL_COLUMNS} FROM team_models WHERE id = $1 FOR UPDATE"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        let (secrets, has_key, names) = match p.secrets {
            Some((s, k, n)) => (Some(s), Some(k), Some(n)),
            None => (None, None, None),
        };
        let after: TeamModel = sqlx::query_as(&format!(
            "UPDATE team_models SET model = coalesce($2, model), api_version = coalesce($3, api_version), region = coalesce($4, region), \
             secrets = coalesce($5, secrets), has_api_key = coalesce($6, has_api_key), credential_names = coalesce($7, credential_names), \
             weight = coalesce($8, weight), order_index = coalesce($9, order_index), rpm = coalesce($10, rpm), tpm = coalesce($11, tpm), \
             max_parallel = coalesce($12, max_parallel), timeout_ms = coalesce($13, timeout_ms), \
             stream_timeout_ms = coalesce($14, stream_timeout_ms), max_input_tokens = coalesce($15, max_input_tokens), updated_at = now() \
             WHERE id = $1 RETURNING {TEAM_MODEL_COLUMNS}"
        ))
        .bind(id)
        .bind(p.model)
        .bind(p.api_version)
        .bind(p.region)
        .bind(secrets)
        .bind(has_key)
        .bind(names)
        .bind(p.weight)
        .bind(p.order_index)
        .bind(p.rpm)
        .bind(p.tpm)
        .bind(p.max_parallel)
        .bind(p.timeout_ms)
        .bind(p.stream_timeout_ms)
        .bind(p.max_input_tokens)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "team_models.update",
            ("team_model", id.to_string()),
            (after.organization_id, Some(after.team_id)),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_team_model(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: TeamModel =
            sqlx::query_as(&format!("DELETE FROM team_models WHERE id = $1 RETURNING {TEAM_MODEL_COLUMNS}"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        actor.check_version(before.updated_at)?;
        Self::audit(
            &mut tx,
            actor,
            "team_models.delete",
            ("team_model", id.to_string()),
            (before.organization_id, Some(before.team_id)),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every team's models with their encrypted credentials, for routing.
    pub async fn all_team_models(&self) -> Result<Vec<StoredTeamModel>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {TEAM_MODEL_COLUMNS}, secrets FROM team_models"))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The names of a team's models.
    pub async fn team_model_names(&self, team: Uuid) -> Result<Vec<String>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_scalar("SELECT DISTINCT name FROM team_models WHERE team_id = $1")
            .bind(team)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Stored secrets
    // -----------------------------------------------------------------------------------------

    /// Replaces every stored secret with what `rewrap` makes of it, in one transaction. `rewrap`
    /// answering `None` undoes everything. The rows' versions do not change: nothing about them has.
    pub async fn rewrap_secrets(
        &self,
        actor: &Actor,
        rewrap: impl Fn(RewrapKind, &str, &[u8]) -> Option<Vec<u8>>,
    ) -> Result<u64> {
        let mut tx = self.begin().await?;
        let models: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, secrets FROM team_models FOR UPDATE").fetch_all(&mut *tx).await?;
        let providers: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT id, client_secret FROM sso_providers FOR UPDATE").fetch_all(&mut *tx).await?;
        let cache: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT sealed FROM cache_settings FOR UPDATE").fetch_optional(&mut *tx).await?;
        let destinations: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, sealed FROM log_destinations FOR UPDATE").fetch_all(&mut *tx).await?;
        let credentials: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, secrets FROM credentials FOR UPDATE").fetch_all(&mut *tx).await?;
        let stored: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, secrets FROM stored_models WHERE secrets IS NOT NULL FOR UPDATE")
                .fetch_all(&mut *tx)
                .await?;
        let guardrails: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, sealed FROM guardrails FOR UPDATE").fetch_all(&mut *tx).await?;
        let submissions: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, sealed FROM guardrail_submissions WHERE sealed IS NOT NULL FOR UPDATE")
                .fetch_all(&mut *tx)
                .await?;
        let alert_rules: Vec<(Uuid, Vec<u8>)> =
            sqlx::query_as("SELECT id, webhooks FROM alert_rules WHERE webhooks IS NOT NULL FOR UPDATE")
                .fetch_all(&mut *tx)
                .await?;
        for (id, data) in &alert_rules {
            let sealed = rewrap(RewrapKind::AlertRule, &id.to_string(), data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the webhooks of alert rule {id}")))?;
            sqlx::query("UPDATE alert_rules SET webhooks = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        let total = (models.len()
            + alert_rules.len()
            + guardrails.len()
            + submissions.len()
            + providers.len()
            + usize::from(cache.is_some())
            + destinations.len()
            + credentials.len()
            + stored.len()) as u64;
        for (id, data) in guardrails {
            let sealed = rewrap(RewrapKind::Guardrail, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the settings of guardrail {id}")))?;
            sqlx::query("UPDATE guardrails SET sealed = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        for (id, data) in submissions {
            let sealed = rewrap(RewrapKind::GuardrailSubmission, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the settings of guardrail submission {id}")))?;
            sqlx::query("UPDATE guardrail_submissions SET sealed = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        for (id, data) in credentials {
            let sealed = rewrap(RewrapKind::Credential, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the secrets of credential {id}")))?;
            sqlx::query("UPDATE credentials SET secrets = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        for (id, data) in stored {
            let sealed = rewrap(RewrapKind::StoredModel, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the secrets of model {id}")))?;
            sqlx::query("UPDATE stored_models SET secrets = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        for (id, data) in destinations {
            let sealed = rewrap(RewrapKind::LogDestination, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the settings of log destination {id}")))?;
            sqlx::query("UPDATE log_destinations SET sealed = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(data) = cache {
            let sealed = rewrap(RewrapKind::CacheSettings, "instance", &data)
                .ok_or_else(|| StoreError::Invalid("cannot read the cache settings".into()))?;
            sqlx::query("UPDATE cache_settings SET sealed = $1").bind(sealed).execute(&mut *tx).await?;
        }
        for (id, data) in models {
            let sealed = rewrap(RewrapKind::TeamModel, &id.to_string(), &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the secrets of team model {id}")))?;
            sqlx::query("UPDATE team_models SET secrets = $2 WHERE id = $1")
                .bind(id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        for (id, data) in providers {
            let sealed = rewrap(RewrapKind::SsoProvider, &id, &data)
                .ok_or_else(|| StoreError::Invalid(format!("cannot read the secret of sign-on provider {id}")))?;
            sqlx::query("UPDATE sso_providers SET client_secret = $2 WHERE id = $1")
                .bind(&id)
                .bind(sealed)
                .execute(&mut *tx)
                .await?;
        }
        Self::audit(
            &mut tx,
            actor,
            "auth.secrets_rewrapped",
            ("instance", "secrets".into()),
            (None, None),
            None,
            Some(json!({"count": total})),
        )
        .await?;
        tx.commit().await?;
        Ok(total)
    }

    // -----------------------------------------------------------------------------------------
    // Prices set between releases
    // -----------------------------------------------------------------------------------------

    pub async fn list_price_overrides(&self) -> Result<Vec<PriceOverride>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM price_overrides ORDER BY provider, model").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn set_price_override(
        &self,
        actor: &Actor,
        provider: &str,
        model: &str,
        prices: &Value,
    ) -> Result<PriceOverride> {
        let mut tx = self.begin().await?;
        let before: Option<PriceOverride> =
            sqlx::query_as("SELECT * FROM price_overrides WHERE provider = $1 AND model = $2 FOR UPDATE")
                .bind(provider)
                .bind(model)
                .fetch_optional(&mut *tx)
                .await?;
        let after: PriceOverride = sqlx::query_as(
            "INSERT INTO price_overrides (provider, model, prices, created_by) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (provider, model) DO UPDATE SET prices = $3, updated_at = now() RETURNING *",
        )
        .bind(provider)
        .bind(model)
        .bind(prices)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "price_overrides.set",
            ("price_override", format!("{provider}/{model}")),
            (None, None),
            before.as_ref().map(snapshot),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn list_price_adjustments(&self) -> Result<Vec<PriceAdjustment>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM price_adjustments ORDER BY provider").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn set_price_adjustment(
        &self,
        actor: &Actor,
        provider: &str,
        discount: Option<rust_decimal::Decimal>,
        margin: Option<rust_decimal::Decimal>,
    ) -> Result<PriceAdjustment> {
        let mut tx = self.begin().await?;
        let before: Option<PriceAdjustment> =
            sqlx::query_as("SELECT * FROM price_adjustments WHERE provider = $1 FOR UPDATE")
                .bind(provider)
                .fetch_optional(&mut *tx)
                .await?;
        let after: PriceAdjustment = sqlx::query_as(
            "INSERT INTO price_adjustments (provider, discount, margin, created_by) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (provider) DO UPDATE SET discount = $2, margin = $3, updated_at = now() RETURNING *",
        )
        .bind(provider)
        .bind(discount)
        .bind(margin)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "price_adjustments.set",
            ("price_adjustment", provider.to_string()),
            (None, None),
            before.as_ref().map(snapshot),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_price_adjustment(&self, actor: &Actor, provider: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: PriceAdjustment = sqlx::query_as("DELETE FROM price_adjustments WHERE provider = $1 RETURNING *")
            .bind(provider)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "price_adjustments.delete",
            ("price_adjustment", provider.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_price_override(&self, actor: &Actor, provider: &str, model: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: PriceOverride =
            sqlx::query_as("DELETE FROM price_overrides WHERE provider = $1 AND model = $2 RETURNING *")
                .bind(provider)
                .bind(model)
                .fetch_one(&mut *tx)
                .await?;
        Self::audit(
            &mut tx,
            actor,
            "price_overrides.delete",
            ("price_override", format!("{provider}/{model}")),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
