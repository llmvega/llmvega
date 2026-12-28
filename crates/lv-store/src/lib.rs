//! PostgreSQL persistence (ARCHITECTURE.md §7).
//!
//! Every mutation runs in a transaction that also writes its audit-log row, so a change and its
//! audit record commit or roll back together. Authorization happens in the caller; list queries
//! take a [`Visibility`] so callers can only ever see rows inside the principal's scopes.

mod alerts;
mod branding;
mod budgets;
mod cache;
mod files;
mod focus;
mod group_settings;
mod guardrails;
mod instances;
pub mod keys;
mod log_destinations;
mod mcp;
pub mod models;
mod policies;
mod prompts;
mod rate_limits;
mod reporting;
mod search_tools;
mod settings;
mod stored_models;
pub mod testing;
mod usage;
mod vector_stores;
mod videos;

use std::{collections::HashMap, sync::Arc};

pub use alerts::{AlertNotification, AlertRule, DayReport, GroupHealth, NewAlertNotification, NewAlertRule, Spender};
pub use branding::StoredBranding;
pub use budgets::{
    ActiveBudget, Budget, BudgetAssignment, BudgetPatch, BudgetPeriod, NewBudget, budget_applies, customer_entity,
    entities_of, next_reset, parse_budget_period,
};
pub use cache::{CachePolicy, CachePolicyValues, CacheStats, GuardrailStats, StoredCacheSettings};
use chrono::{DateTime, Utc};
pub use files::{BATCH_ENDED, BatchProgress, ManagedBatch, ManagedFile, NewManagedBatch, Owner as FileOwner};
pub use focus::FocusRow;
pub use group_settings::{ModelGroupSettings, ModelGroupSettingsValues};
pub use guardrails::{
    GuardrailAttachment, GuardrailSubmission, NewGuardrailAttachment, NewGuardrailSubmission, StoredGuardrail,
};
pub use instances::{HealthCheckRow, Heartbeat, InstanceRow, NewHealthCheck};
pub use log_destinations::{NewLogDestination, StoredLogDestination};
pub use mcp::{McpServer, McpServerValues, NewObjectPermission, ObjectPermission, Subjects};
pub use models::*;
pub use policies::{
    NewPolicyAttachment, Policy, PolicyAttachment, PolicyConditions, PolicyImpact, PolicyReach, PolicyVersion,
    PolicyVersionValues, StoredRouterSettings, like_pattern,
};
pub use prompts::{NewPrompt, Prompt, PromptMessage, PromptVersion, PromptVersionValues};
pub use rate_limits::{RateLimit, RateLimitValues};
pub use reporting::{
    Erased, ErrorSummary, Export, ModelMetrics, RequestCursor, RequestFilter, RequestLog, SessionSummary, Tag,
    USAGE_METRICS, USAGE_ROW_LIMIT, UsageFilters, UsageQuery, UsageReport, csv_rows,
};
pub use search_tools::{SearchTool, SearchToolValues};
use serde_json::{Value, json};
pub use settings::{
    NewCliLogin, NewSsoProvider, NewTeamModel, RewrapKind, SsoPatch, StoredSso, StoredTeamModel, TeamModelPatch,
};
use sqlx::{
    PgPool, Postgres, Transaction,
    postgres::PgListener,
    postgres::{PgConnectOptions, PgDatabaseError, PgPoolOptions},
};
pub use stored_models::{
    Credential, CredentialPatch, ModelSecrets, NewCredential, NewStoredModel, RoutableModel, StoredModel,
    StoredModelPatch,
};
pub use usage::UsageEvent;
use uuid::Uuid;
pub use vector_stores::{AttributeFilter, ChunkHit, NewChunk, NewVectorStore, VectorStore, VectorStoreFile};
pub use videos::{NewVideo, VIDEO_ENDED, Video, VideoProgress};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("the resource has changed since it was read")]
    Stale,
    #[error("database error: {0}")]
    Db(sqlx::Error),
}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        if let Some(db) = e.as_database_error().and_then(|d| d.try_downcast_ref::<PgDatabaseError>()) {
            match db.code() {
                "23505" => {
                    return StoreError::Conflict(format!("already exists ({})", db.constraint().unwrap_or("unique")));
                }
                "23503" => {
                    return StoreError::Invalid(format!(
                        "a referenced record does not exist, or the record is still referenced ({})",
                        db.constraint().unwrap_or("foreign key")
                    ));
                }
                _ => {}
            }
        }
        if matches!(e, sqlx::Error::RowNotFound) {
            return StoreError::NotFound;
        }
        StoreError::Db(e)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Who made a change, for the audit log.
#[derive(Debug, Clone)]
pub struct Actor {
    /// `master_key` or `user`.
    pub kind: &'static str,
    pub id: String,
    pub request_id: Option<String>,
    /// Versions (`updated_at` in microseconds) the caller requires the row to be at.
    pub if_match: Option<Vec<i64>>,
}

impl Actor {
    /// Rejects the change if the caller named versions (`If-Match`) and the row is at none of them.
    /// Called under the row lock, so two writers cannot both pass.
    fn check_version(&self, current: DateTime<Utc>) -> Result<()> {
        match &self.if_match {
            Some(versions) if !versions.contains(&current.timestamp_micros()) => Err(StoreError::Stale),
            _ => Ok(()),
        }
    }
}

/// The fewest days of audit entries [`Store::purge_audit`] leaves.
pub const FEWEST_AUDIT_DAYS: i64 = 30;

/// Rows a principal may see. `all` is the instance-wide view; otherwise rows must fall inside
/// one of the listed scopes (or belong to `user_id`, where that applies).
#[derive(Debug, Clone, Default)]
pub struct Visibility {
    pub all: bool,
    pub org_ids: Vec<Uuid>,
    pub team_ids: Vec<Uuid>,
    pub project_ids: Vec<Uuid>,
    pub user_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub after: Option<Uuid>,
    pub limit: i64,
}

impl Page {
    pub fn new(after: Option<Uuid>, limit: Option<i64>) -> Self {
        Self { after, limit: limit.unwrap_or(50).clamp(1, 200) }
    }
}

/// A page of results with the cursor for the next one.
#[derive(Debug, Clone)]
pub struct Paged<T> {
    pub data: Vec<T>,
    pub next_cursor: Option<Uuid>,
}

fn paged<T>(mut rows: Vec<T>, page: Page, id: impl Fn(&T) -> Uuid) -> Paged<T> {
    let more = rows.len() as i64 > page.limit;
    rows.truncate(page.limit as usize);
    let next_cursor = if more { rows.last().map(&id) } else { None };
    Paged { data: rows, next_cursor }
}

fn snapshot<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Optional-field patch for organizations, teams and projects.
#[derive(Debug, Clone, Default)]
pub struct ScopePatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub models: Option<Vec<String>>,
    pub blocked: Option<bool>,
    pub metadata: Option<Value>,
    /// Customers only.
    pub allowed_regions: Option<Vec<String>>,
    /// Teams only.
    pub self_join: Option<bool>,
    /// Teams only: `default`, `on` or `off`.
    pub store_bodies: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UserPatch {
    pub name: Option<String>,
    pub blocked: Option<bool>,
    pub metadata: Option<Value>,
    pub models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct KeyPatch {
    pub name: Option<String>,
    pub models: Option<Vec<String>>,
    pub allowed_ips: Option<Vec<String>>,
    pub enforced_params: Option<Vec<String>>,
    pub allowed_cache_controls: Option<Vec<String>>,
    /// `default`, `on` or `off`.
    pub store_bodies: Option<String>,
    pub metadata: Option<Value>,
    pub blocked: Option<bool>,
    /// `Some(None)` clears the expiry.
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub aliases: Option<Value>,
    /// `Some(None)` stops scheduled rotation.
    pub rotation: Option<Option<KeyRotation>>,
}

/// A key's rotation schedule.
#[derive(Debug, Clone, Copy)]
pub struct KeyRotation {
    pub interval_secs: i64,
    pub grace_secs: i64,
}

/// Fields for a new key; the plaintext never reaches the store.
#[derive(Debug, Clone)]
pub struct NewKeyRow {
    pub key_hash: Vec<u8>,
    pub key_prefix: String,
    pub key_last4: String,
    pub name: Option<String>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub models: Vec<String>,
    pub scopes: Vec<String>,
    pub allowed_ips: Vec<String>,
    pub enforced_params: Vec<String>,
    pub allowed_cache_controls: Option<Vec<String>>,
    /// `default` unless given.
    pub store_bodies: Option<String>,
    pub aliases: Value,
    pub metadata: Value,
    pub expires_at: Option<DateTime<Utc>>,
    pub rotation: Option<KeyRotation>,
}

/// The outcome of [`Store::claim_idempotency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyClaim {
    Claimed,
    /// The same key is in use by a request that has not finished.
    InProgress,
    /// The key was used for a different request.
    Mismatch,
    Done {
        status: u16,
        response: Vec<u8>,
    },
}

/// A finished response to store.
#[derive(Debug, Clone)]
pub struct NewStoredResponse {
    pub id: String,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub previous_id: Option<String>,
    pub model: String,
    pub status: String,
    pub input: Value,
    pub response: Value,
    pub expires_at: DateTime<Utc>,
}

/// The longest chain that will be replayed.
const MAX_CHAIN: i32 = 1000;

/// What an invitation grants.
#[derive(Debug, Clone, Default)]
pub struct NewInvitation {
    pub token_hash: Vec<u8>,
    pub email: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub role_id: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// How long an idle session lasts, and how long any session can last.
#[derive(Debug, Clone, Copy)]
pub struct SessionLimits {
    pub idle_secs: i64,
    pub absolute_secs: i64,
}

#[derive(Debug, Clone, Default)]
pub struct KeyFilter {
    pub team_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    /// Exact, ignoring case.
    pub name: Option<String>,
    /// Part of the name, ignoring case.
    pub name_contains: Option<String>,
    /// The display prefix, as shown beside a key.
    pub prefix: Option<String>,
    pub include_deleted: bool,
    pub sort: KeySort,
    pub descending: bool,
}

/// `text` as a literal inside a `LIKE` pattern whose escape character is `\`.
fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What a list of keys is sorted by. Each page continues from its cursor key's place in the order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeySort {
    #[default]
    Id,
    CreatedAt,
    Name,
    LastUsedAt,
    ExpiresAt,
}

impl KeySort {
    /// Never null, so rows compare; keys without a value sort as if last used never, or expiring never.
    fn expression(self) -> &'static str {
        match self {
            KeySort::Id => "id",
            KeySort::CreatedAt => "created_at",
            KeySort::Name => "coalesce(lower(name), '')",
            KeySort::LastUsedAt => "coalesce(last_used_at, '-infinity')",
            KeySort::ExpiresAt => "coalesce(expires_at, 'infinity')",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    pub object_type: Option<String>,
    pub object_id: Option<String>,
    pub actor_id: Option<String>,
    /// An action, such as `keys.create`, or the start of some, such as `keys` or `teams.members`.
    pub action: Option<String>,
    /// Entries made at or after this.
    pub from: Option<DateTime<Utc>>,
    /// Entries made before this.
    pub to: Option<DateTime<Utc>>,
    /// Entries with an id lower than this (newest first).
    pub before_id: Option<i64>,
    pub limit: i64,
}

/// The tenant boundary a transaction runs under, enforced by row-level security as a backstop to
/// the application's checks. It is deliberately coarser than a [`Visibility`]: it says which
/// tenants' rows can be touched at all, whatever the permission.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub all: bool,
    pub orgs: Vec<Uuid>,
    pub teams: Vec<Uuid>,
    pub projects: Vec<Uuid>,
    /// Ancestors of the scopes above: readable, but their other children are not.
    pub parent_orgs: Vec<Uuid>,
    pub parent_teams: Vec<Uuid>,
    pub user: Option<Uuid>,
    /// The key in use, for what belongs to a key rather than a tenant.
    pub key: Option<Uuid>,
}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    /// A read replica, for reports and request log searches; `None` reads them from `pool`.
    read_pool: Option<PgPool>,
    /// `None` sets no scope, so tenant tables show no rows: forgetting one fails closed.
    scope: Option<Arc<Scope>>,
    settings: Arc<StoreSettings>,
}

/// What the deployment's configuration says about stored data.
#[derive(Debug, Clone, Default)]
pub struct StoreSettings {
    /// Named sets of models from the config file, referenced as `group:<name>`.
    pub model_groups: HashMap<String, Vec<String>>,
    /// Further field names whose values never reach the audit log.
    pub audit_redact: Vec<String>,
}

/// Field names whose values never reach the audit log, whatever the configuration says.
const AUDIT_REDACT: [&str; 11] = [
    "password",
    "secret",
    "secrets",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "credential",
    "credentials",
    "private_key",
    "cookie",
];

/// What a stored value looks like once redacted.
const REDACTED: &str = "[redacted]";

/// Whether a field name states a listed word: `access_token` does, `max_input_tokens` does not.
fn names_word(name: &str, word: &str) -> bool {
    let word = word.to_lowercase();
    if word.contains('_') {
        return name.contains(&word);
    }
    name.split(|c: char| !c.is_alphanumeric()).any(|part| part == word)
}

/// Replaces the values of sensitive fields at any depth, matching names by whole word and ignoring
/// case. A field stating that such a thing exists (`has_api_key`, `credential_names`) tells nobody
/// anything, and stays.
fn redact(value: &mut Value, extra: &[&str]) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                let lower = name.to_lowercase();
                let harmless = lower.starts_with("has_") || lower.ends_with("_names");
                let sensitive = !harmless && AUDIT_REDACT.iter().chain(extra).any(|word| names_word(&lower, word));
                if sensitive {
                    *field = Value::String(REDACTED.into());
                } else {
                    redact(field, extra);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, extra)),
        _ => {}
    }
}

/// Blanks fields that name secrets, as the audit log does, for a request or response being stored.
pub fn redact_body(value: &mut Value, extra: &[String]) {
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    redact(value, &extra);
}

fn id_list(ids: &[Uuid]) -> String {
    ids.iter().map(Uuid::to_string).collect::<Vec<_>>().join(",")
}

/// Announces committed management changes to every instance (see [`Store::invalidation_listener`]).
const INVALIDATE_CHANNEL: &str = "lv_invalidate";

const KEY_COLUMNS: &str = "id, key_prefix, key_last4, name, user_id, team_id, project_id, organization_id, models, scopes, \
     allowed_ips, enforced_params, allowed_cache_controls, store_bodies, aliases, metadata, blocked, expires_at, rotation_interval_secs, rotation_grace_secs, next_rotation_at, last_used_at, rotation_count, previous_valid_until, created_by, created_at, updated_at, deleted_at";

const KEY_AUTH_SELECT: &str = "SELECT k.id, k.user_id, k.team_id, k.project_id, k.organization_id, k.models, k.scopes, k.blocked, k.expires_at, \
     k.allowed_ips, k.enforced_params, k.allowed_cache_controls, k.store_bodies, t.store_bodies AS team_store_bodies, k.aliases, u.blocked AS user_blocked, u.models AS user_models, \
     t.blocked AS team_blocked, t.models AS team_models, \
     (SELECT array_agg(DISTINCT tm.name) FROM team_models tm WHERE tm.team_id = k.team_id) AS team_model_names, \
     p.blocked AS project_blocked, p.models AS project_models, o.blocked AS org_blocked, o.models AS org_models,";

const KEY_AUTH_JOINS: &str = "FROM api_keys k \
     LEFT JOIN users u ON u.id = k.user_id \
     LEFT JOIN teams t ON t.id = k.team_id \
     LEFT JOIN projects p ON p.id = k.project_id \
     LEFT JOIN organizations o ON o.id = k.organization_id";

impl Store {
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect(url)
            .await?;
        Ok(Self::from_pool(pool))
    }

    /// Connects as `database` says: its pool settings, its read replica, and the passwords given in
    /// place of the URLs' own (IAM tokens, one for each server).
    pub async fn connect_configured(
        db: &lv_config::DatabaseConfig,
        password: Option<&str>,
        read_password: Option<&str>,
    ) -> Result<Self> {
        let secs = |s: u64| (s > 0).then(|| std::time::Duration::from_secs(s));
        let pool_options = || {
            PgPoolOptions::new()
                .max_connections(db.max_connections)
                .min_connections(db.min_connections)
                .acquire_timeout(std::time::Duration::from_secs(db.acquire_timeout_secs.max(1)))
                .idle_timeout(secs(db.idle_timeout_secs))
                .max_lifetime(secs(db.max_lifetime_secs))
        };
        let options = |url: &str, password: Option<&str>| -> Result<PgConnectOptions> {
            let options: PgConnectOptions = url.parse()?;
            Ok(match password {
                Some(p) => options.password(p),
                None => options,
            })
        };
        let pool = pool_options().connect_with(options(&db.url, password)?).await?;
        let read_pool = match &db.read_url {
            Some(url) => Some(pool_options().connect_with(options(url, read_password)?).await?),
            None => None,
        };
        Ok(Self { pool, read_pool, scope: None, settings: Arc::default() })
    }

    /// Signs new connections in with these passwords from now on, as when IAM tokens are renewed:
    /// `read` for the replica. Connections already open stay as they are.
    pub fn set_passwords(&self, primary: &str, read: Option<&str>) {
        let set = |pool: &PgPool, password: &str| {
            pool.set_connect_options((*pool.connect_options()).clone().password(password));
        };
        set(&self.pool, primary);
        if let (Some(pool), Some(password)) = (&self.read_pool, read) {
            set(pool, password);
        }
    }

    /// Whether reports are read from a replica.
    pub fn has_read_replica(&self) -> bool {
        self.read_pool.is_some()
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool, read_pool: None, scope: None, settings: Arc::default() }
    }

    /// This store, under the deployment's configuration.
    pub fn with_settings(&self, settings: StoreSettings) -> Self {
        Self { settings: Arc::new(settings), ..self.clone() }
    }

    /// The named sets of models from the config file.
    pub fn model_groups(&self) -> &HashMap<String, Vec<String>> {
        &self.settings.model_groups
    }

    /// Whole-instance access: authentication, background work, and the master key.
    pub fn system(&self) -> Self {
        Self { scope: Some(Arc::new(Scope { all: true, ..Default::default() })), ..self.clone() }
    }

    /// Access limited to one principal's tenants.
    pub fn scoped(&self, scope: Scope) -> Self {
        Self { scope: Some(Arc::new(scope)), ..self.clone() }
    }

    /// The tenant boundary implied by a user's grants, ancestors included.
    pub async fn scope_for(&self, user: Uuid, grants: &[Grant]) -> Result<Scope> {
        let mut scope = Scope { user: Some(user), ..Default::default() };
        for g in grants {
            match (g.scope_type.as_str(), g.scope_id) {
                ("instance", _) => scope.all = true,
                ("organization", Some(id)) => scope.orgs.push(id),
                ("team", Some(id)) => scope.teams.push(id),
                ("project", Some(id)) => scope.projects.push(id),
                _ => {}
            }
        }
        if !scope.all && !(scope.teams.is_empty() && scope.projects.is_empty()) {
            let mut tx = self.system().begin().await?;
            scope.parent_teams = sqlx::query_scalar("SELECT team_id FROM projects WHERE id = ANY($1)")
                .bind(&scope.projects)
                .fetch_all(&mut *tx)
                .await?;
            let teams: Vec<Uuid> = scope.teams.iter().chain(&scope.parent_teams).copied().collect();
            scope.parent_orgs = sqlx::query_scalar(
                "SELECT organization_id FROM teams WHERE id = ANY($1) AND organization_id IS NOT NULL",
            )
            .bind(&teams)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        Ok(scope)
    }

    /// A transaction running under this store's scope.
    async fn begin(&self) -> Result<Transaction<'static, Postgres>> {
        self.begin_on(&self.pool).await
    }

    /// As [`Store::begin`], on the read replica when there is one: for reports, which may lag.
    async fn begin_read(&self) -> Result<Transaction<'static, Postgres>> {
        self.begin_on(self.read_pool.as_ref().unwrap_or(&self.pool)).await
    }

    async fn begin_on(&self, pool: &PgPool) -> Result<Transaction<'static, Postgres>> {
        let mut tx = pool.begin().await?;
        if let Some(scope) = &self.scope {
            sqlx::query(
                "SELECT set_config('lv.scope_all', $1, true), set_config('lv.scope_orgs', $2, true), \
                 set_config('lv.scope_teams', $3, true), set_config('lv.scope_projects', $4, true), \
                 set_config('lv.scope_parent_orgs', $5, true), set_config('lv.scope_parent_teams', $6, true), \
                 set_config('lv.scope_user', $7, true), set_config('lv.scope_key', $8, true), \
                 set_config('lv.audit_redact', $9, true)",
            )
            .bind(if scope.all { "on" } else { "off" })
            .bind(id_list(&scope.orgs))
            .bind(id_list(&scope.teams))
            .bind(id_list(&scope.projects))
            .bind(id_list(&scope.parent_orgs))
            .bind(id_list(&scope.parent_teams))
            .bind(scope.user.map(|u| u.to_string()).unwrap_or_default())
            .bind(scope.key.map(|k| k.to_string()).unwrap_or_default())
            .bind(self.settings.audit_redact.join(","))
            .execute(&mut *tx)
            .await?;
        }
        Ok(tx)
    }

    /// Whether row-level security binds this connection (superusers and BYPASSRLS roles skip it).
    pub async fn rls_enforced(&self) -> Result<bool> {
        Ok(sqlx::query_scalar("SELECT NOT (rolsuper OR rolbypassrls) FROM pg_roles WHERE rolname = current_user")
            .fetch_one(&self.pool)
            .await?)
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// How many of this release's migrations the database has not had yet, without applying them.
    pub async fn pending_migrations(&self) -> Result<usize> {
        let tracked: bool =
            sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL").fetch_one(&self.pool).await?;
        let applied: Vec<i64> = if tracked {
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success").fetch_all(&self.pool).await?
        } else {
            Vec::new()
        };
        Ok(MIGRATOR.iter().filter(|m| !m.migration_type.is_down_migration() && !applied.contains(&m.version)).count())
    }

    /// Applies pending migrations. Concurrent callers are serialised by sqlx's advisory lock.
    pub async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await.map_err(|e| StoreError::Db(e.into()))
    }

    /// Removes audit entries older than this, and records having done so. The audit log is append-only
    /// to the gateway's own role, so this needs a role that row-level security does not apply to, which
    /// `llmvega purge-audit` connects as. At least [`FEWEST_AUDIT_DAYS`] are always kept, so that a slip
    /// cannot empty it. Answers how many went.
    pub async fn purge_audit(&self, days: i64) -> Result<u64> {
        if days < FEWEST_AUDIT_DAYS {
            return Err(StoreError::Invalid(format!("audit entries are kept for at least {FEWEST_AUDIT_DAYS} days")));
        }
        if self.rls_enforced().await? {
            return Err(StoreError::Invalid(
                "this role cannot remove audit entries: connect as a superuser or a role with BYPASSRLS".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let gone = sqlx::query("DELETE FROM audit_log WHERE at < now() - make_interval(days => $1::int)")
            .bind(days as i32)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query(
            "INSERT INTO audit_log (actor_type, actor_id, action, object_type, object_id, after) \
             VALUES ('system', 'purge-audit', 'audit.purge', 'audit_log', '', $1)",
        )
        .bind(json!({"older_than_days": days, "removed": gone}))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(gone)
    }

    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    async fn audit(
        tx: &mut Transaction<'_, Postgres>,
        actor: &Actor,
        action: &str,
        object: (&str, String),
        scope: (Option<Uuid>, Option<Uuid>),
        mut before: Option<Value>,
        mut after: Option<Value>,
    ) -> Result<()> {
        // Read here because this runs under every mutation's transaction, wherever it was begun.
        let extra: Option<String> =
            sqlx::query_scalar("SELECT current_setting('lv.audit_redact', true)").fetch_one(&mut **tx).await?;
        let extra: Vec<&str> = extra.as_deref().unwrap_or_default().split(',').filter(|f| !f.is_empty()).collect();
        for snapshot in [&mut before, &mut after].into_iter().flatten() {
            redact(snapshot, &extra);
        }
        sqlx::query(
            "INSERT INTO audit_log (actor_type, actor_id, action, object_type, object_id, organization_id, team_id, before, after, request_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(actor.kind)
        .bind(&actor.id)
        .bind(action)
        .bind(object.0)
        .bind(object.1)
        .bind(scope.0)
        .bind(scope.1)
        .bind(before)
        .bind(after)
        .bind(&actor.request_id)
        .execute(&mut **tx)
        .await?;
        // Delivered only if the transaction commits, so instances never act on a rolled-back change.
        // Sign-ins change nothing the caches hold, and must not empty them on every login.
        if !action.starts_with("auth.") {
            sqlx::query("SELECT pg_notify($1, $2)").bind(INVALIDATE_CHANNEL).bind(action).execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// A listener on the channel that announces every committed management change.
    pub async fn invalidation_listener(&self) -> Result<PgListener> {
        let mut listener = PgListener::connect_with(&self.pool).await?;
        listener.listen(INVALIDATE_CHANNEL).await?;
        Ok(listener)
    }

    // -----------------------------------------------------------------------------------------
    // Organizations
    // -----------------------------------------------------------------------------------------

    pub async fn create_org(
        &self,
        actor: &Actor,
        name: &str,
        models: Vec<String>,
        metadata: Value,
    ) -> Result<Organization> {
        let mut tx = self.begin().await?;
        let org: Organization = sqlx::query_as(
            "INSERT INTO organizations (id, name, models, metadata) VALUES ($1, $2, $3, $4) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(&models)
        .bind(&metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "organizations.create",
            ("organization", org.id.to_string()),
            (Some(org.id), None),
            None,
            Some(snapshot(&org)),
        )
        .await?;
        tx.commit().await?;
        Ok(org)
    }

    pub async fn get_org(&self, id: Uuid) -> Result<Organization> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM organizations WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_orgs(&self, vis: &Visibility, page: Page) -> Result<Paged<Organization>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Organization> = sqlx::query_as(
            "SELECT * FROM organizations WHERE ($1 OR id = ANY($2)) AND ($3::uuid IS NULL OR id > $3) ORDER BY id LIMIT $4",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |o| o.id))
    }

    pub async fn update_org(&self, actor: &Actor, id: Uuid, p: ScopePatch) -> Result<Organization> {
        let mut tx = self.begin().await?;
        let before: Organization =
            sqlx::query_as("SELECT * FROM organizations WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Organization = sqlx::query_as(
            "UPDATE organizations SET name = coalesce($2, name), models = coalesce($3, models), blocked = coalesce($4, blocked), \
             metadata = coalesce($5, metadata), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name)
        .bind(p.models)
        .bind(p.blocked)
        .bind(p.metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "organizations.update",
            ("organization", id.to_string()),
            (Some(id), None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_org(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Organization =
            sqlx::query_as("SELECT * FROM organizations WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let teams: i64 = sqlx::query_scalar("SELECT count(*) FROM teams WHERE organization_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if teams > 0 {
            return Err(StoreError::Conflict(format!(
                "organization still has {teams} team(s); delete or move them first"
            )));
        }
        let customers: i64 = sqlx::query_scalar("SELECT count(*) FROM customers WHERE organization_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if customers > 0 {
            return Err(StoreError::Conflict(format!(
                "organization still has {customers} customer(s); delete them first"
            )));
        }
        sqlx::query("DELETE FROM role_bindings WHERE scope_type = 'organization' AND scope_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM organizations WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "organizations.delete",
            ("organization", id.to_string()),
            (Some(id), None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Teams
    // -----------------------------------------------------------------------------------------

    pub async fn create_team(
        &self,
        actor: &Actor,
        org: Option<Uuid>,
        name: &str,
        models: Vec<String>,
        metadata: Value,
    ) -> Result<Team> {
        let mut tx = self.begin().await?;
        let team: Team = sqlx::query_as(
            "INSERT INTO teams (id, organization_id, name, models, metadata) VALUES ($1, $2, $3, $4, $5) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(org)
        .bind(name)
        .bind(&models)
        .bind(&metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.create",
            ("team", team.id.to_string()),
            (org, Some(team.id)),
            None,
            Some(snapshot(&team)),
        )
        .await?;
        tx.commit().await?;
        Ok(team)
    }

    pub async fn get_team(&self, id: Uuid) -> Result<Team> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM teams WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_teams(&self, vis: &Visibility, org: Option<Uuid>, page: Page) -> Result<Paged<Team>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Team> = sqlx::query_as(
            "SELECT * FROM teams WHERE ($1 OR organization_id = ANY($2) OR id = ANY($3)) \
             AND ($4::uuid IS NULL OR organization_id = $4) AND ($5::uuid IS NULL OR id > $5) ORDER BY id LIMIT $6",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(org)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |t| t.id))
    }

    pub async fn update_team(&self, actor: &Actor, id: Uuid, p: ScopePatch) -> Result<Team> {
        let mut tx = self.begin().await?;
        let before: Team =
            sqlx::query_as("SELECT * FROM teams WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Team = sqlx::query_as(
            "UPDATE teams SET self_join = coalesce($6, self_join), name = coalesce($2, name), models = coalesce($3, models), blocked = coalesce($4, blocked), \
             metadata = coalesce($5, metadata), store_bodies = coalesce($7, store_bodies), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name)
        .bind(p.models)
        .bind(p.blocked)
        .bind(p.metadata)
        .bind(p.self_join)
        .bind(p.store_bodies)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.update",
            ("team", id.to_string()),
            (after.organization_id, Some(id)),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_team(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Team =
            sqlx::query_as("SELECT * FROM teams WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM api_keys WHERE team_id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let projects: i64 =
            sqlx::query_scalar("SELECT count(*) FROM projects WHERE team_id = $1").bind(id).fetch_one(&mut *tx).await?;
        if keys > 0 || projects > 0 {
            return Err(StoreError::Conflict(format!(
                "team still has {keys} key(s) and {projects} project(s); delete them first"
            )));
        }
        sqlx::query("DELETE FROM role_bindings WHERE scope_type = 'team' AND scope_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Deleted keys keep their history but must not block the team's removal.
        sqlx::query("UPDATE api_keys SET team_id = NULL WHERE team_id = $1 AND deleted_at IS NOT NULL")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM teams WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.delete",
            ("team", id.to_string()),
            (before.organization_id, Some(id)),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Memberships
    // -----------------------------------------------------------------------------------------

    pub async fn add_team_member(&self, actor: &Actor, team: &Team, user: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("INSERT INTO team_members (team_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(team.id)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.members.add",
            ("team", team.id.to_string()),
            (team.organization_id, Some(team.id)),
            None,
            Some(json!({"user_id": user})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_team_member(&self, actor: &Actor, team: &Team, user: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
            .bind(team.id)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        sqlx::query("DELETE FROM role_bindings WHERE user_id = $1 AND scope_type = 'team' AND scope_id = $2")
            .bind(user)
            .bind(team.id)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "teams.members.remove",
            ("team", team.id.to_string()),
            (team.organization_id, Some(team.id)),
            Some(json!({"user_id": user})),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn team_members(&self, team: Uuid) -> Result<Vec<User>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT u.* FROM users u JOIN team_members m ON m.user_id = u.id WHERE m.team_id = $1 ORDER BY u.id",
        )
        .bind(team)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn add_org_member(&self, actor: &Actor, org: Uuid, user: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO organization_members (organization_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(org)
        .bind(user)
        .execute(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "organizations.members.add",
            ("organization", org.to_string()),
            (Some(org), None),
            None,
            Some(json!({"user_id": user})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn remove_org_member(&self, actor: &Actor, org: Uuid, user: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM organization_members WHERE organization_id = $1 AND user_id = $2")
            .bind(org)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        sqlx::query("DELETE FROM role_bindings WHERE user_id = $1 AND scope_type = 'organization' AND scope_id = $2")
            .bind(user)
            .bind(org)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "organizations.members.remove",
            ("organization", org.to_string()),
            (Some(org), None),
            Some(json!({"user_id": user})),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn org_members(&self, org: Uuid) -> Result<Vec<User>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT u.* FROM users u JOIN organization_members m ON m.user_id = u.id WHERE m.organization_id = $1 ORDER BY u.id")
            .bind(org)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The organizations and teams `user` belongs to, by name. Callers filter by what may be read.
    pub async fn user_memberships(&self, user: Uuid) -> Result<(Vec<Organization>, Vec<Team>)> {
        let mut tx = self.begin().await?;
        let orgs = sqlx::query_as(
            "SELECT o.* FROM organizations o JOIN organization_members m ON m.organization_id = o.id \
             WHERE m.user_id = $1 ORDER BY o.name, o.id",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        let teams = sqlx::query_as(
            "SELECT t.* FROM teams t JOIN team_members m ON m.team_id = t.id WHERE m.user_id = $1 ORDER BY t.name, t.id",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((orgs, teams))
    }

    // -----------------------------------------------------------------------------------------
    // Projects
    // -----------------------------------------------------------------------------------------

    pub async fn create_project(
        &self,
        actor: &Actor,
        team: &Team,
        name: &str,
        description: Option<String>,
        models: Vec<String>,
        metadata: Value,
    ) -> Result<Project> {
        let mut tx = self.begin().await?;
        let p: Project = sqlx::query_as(
            "INSERT INTO projects (id, team_id, name, description, models, metadata) VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(team.id)
        .bind(name)
        .bind(description)
        .bind(&models)
        .bind(&metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "projects.create",
            ("project", p.id.to_string()),
            (team.organization_id, Some(team.id)),
            None,
            Some(snapshot(&p)),
        )
        .await?;
        tx.commit().await?;
        Ok(p)
    }

    pub async fn get_project(&self, id: Uuid) -> Result<Project> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM projects WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_projects(&self, vis: &Visibility, team: Option<Uuid>, page: Page) -> Result<Paged<Project>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Project> = sqlx::query_as(
            "SELECT p.* FROM projects p JOIN teams t ON t.id = p.team_id \
             WHERE ($1 OR t.organization_id = ANY($2) OR p.team_id = ANY($3) OR p.id = ANY($4)) \
             AND ($5::uuid IS NULL OR p.team_id = $5) AND ($6::uuid IS NULL OR p.id > $6) ORDER BY p.id LIMIT $7",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(team)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |p| p.id))
    }

    pub async fn update_project(&self, actor: &Actor, id: Uuid, org: Option<Uuid>, p: ScopePatch) -> Result<Project> {
        let mut tx = self.begin().await?;
        let before: Project =
            sqlx::query_as("SELECT * FROM projects WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Project = sqlx::query_as(
            "UPDATE projects SET name = coalesce($2, name), description = coalesce($3, description), models = coalesce($4, models), \
             blocked = coalesce($5, blocked), metadata = coalesce($6, metadata), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name)
        .bind(p.description)
        .bind(p.models)
        .bind(p.blocked)
        .bind(p.metadata)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "projects.update",
            ("project", id.to_string()),
            (org, Some(after.team_id)),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_project(&self, actor: &Actor, id: Uuid, org: Option<Uuid>) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Project =
            sqlx::query_as("SELECT * FROM projects WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let keys: i64 =
            sqlx::query_scalar("SELECT count(*) FROM api_keys WHERE project_id = $1 AND deleted_at IS NULL")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if keys > 0 {
            return Err(StoreError::Conflict(format!("project still has {keys} key(s); delete them first")));
        }
        sqlx::query("UPDATE api_keys SET project_id = NULL WHERE project_id = $1").bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM role_bindings WHERE scope_type = 'project' AND scope_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM projects WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "projects.delete",
            ("project", id.to_string()),
            (org, Some(before.team_id)),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Users
    // -----------------------------------------------------------------------------------------

    pub async fn create_user(&self, actor: &Actor, email: &str, name: Option<String>, metadata: Value) -> Result<User> {
        self.create_user_in(actor, email, name, metadata, None).await
    }

    /// Creates a user and, in the same transaction, makes them a member of `org`.
    pub async fn create_user_in(
        &self,
        actor: &Actor,
        email: &str,
        name: Option<String>,
        metadata: Value,
        org: Option<Uuid>,
    ) -> Result<User> {
        let mut tx = self.begin().await?;
        let u: User =
            sqlx::query_as("INSERT INTO users (id, email, name, metadata) VALUES ($1, $2, $3, $4) RETURNING *")
                .bind(Uuid::now_v7())
                .bind(email)
                .bind(name)
                .bind(&metadata)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(org) = org {
            sqlx::query("INSERT INTO organization_members (organization_id, user_id) VALUES ($1, $2)")
                .bind(org)
                .bind(u.id)
                .execute(&mut *tx)
                .await?;
        }
        Self::audit(&mut tx, actor, "users.create", ("user", u.id.to_string()), (org, None), None, Some(snapshot(&u)))
            .await?;
        tx.commit().await?;
        Ok(u)
    }

    pub async fn get_user(&self, id: Uuid) -> Result<User> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM users WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Users visible to a principal: everyone (instance view), or members of visible
    /// organizations and teams, plus the principal itself.
    pub async fn list_users(&self, vis: &Visibility, search: Option<&str>, page: Page) -> Result<Paged<User>> {
        let mut tx = self.begin().await?;
        let rows: Vec<User> = sqlx::query_as(
            "SELECT u.* FROM users u WHERE ($1 OR u.id = $2 \
               OR EXISTS (SELECT 1 FROM organization_members m WHERE m.user_id = u.id AND m.organization_id = ANY($3)) \
               OR EXISTS (SELECT 1 FROM team_members m WHERE m.user_id = u.id AND m.team_id = ANY($4))) \
             AND ($5::uuid IS NULL OR u.id > $5) \
             AND ($7::text IS NULL OR strpos(lower(u.email), lower($7)) > 0 OR strpos(lower(coalesce(u.name, '')), lower($7)) > 0) \
             ORDER BY u.id LIMIT $6",
        )
        .bind(vis.all)
        .bind(vis.user_id)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(page.after)
        .bind(page.limit + 1)
        .bind(search)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |u| u.id))
    }

    /// Whether `user` is visible under `vis` (same rule as [`Store::list_users`]).
    pub async fn user_visible(&self, vis: &Visibility, user: Uuid) -> Result<bool> {
        if vis.all || vis.user_id == Some(user) {
            return Ok(true);
        }
        let mut tx = self.begin().await?;
        let out = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM organization_members WHERE user_id = $1 AND organization_id = ANY($2)) \
                 OR EXISTS (SELECT 1 FROM team_members WHERE user_id = $1 AND team_id = ANY($3))",
        )
        .bind(user)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn update_user(&self, actor: &Actor, id: Uuid, p: UserPatch) -> Result<User> {
        let mut tx = self.begin().await?;
        let before: User =
            sqlx::query_as("SELECT * FROM users WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: User = sqlx::query_as(
            "UPDATE users SET name = coalesce($2, name), blocked = coalesce($3, blocked), metadata = coalesce($4, metadata), \
             models = coalesce($5, models), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name)
        .bind(p.blocked)
        .bind(p.metadata)
        .bind(p.models)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "users.update",
            ("user", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_user(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: User =
            sqlx::query_as("SELECT * FROM users WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let keys: i64 = sqlx::query_scalar("SELECT count(*) FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if keys > 0 {
            return Err(StoreError::Conflict(format!("user still owns {keys} key(s); delete them first")));
        }
        sqlx::query("UPDATE api_keys SET user_id = NULL WHERE user_id = $1").bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM users WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "users.delete",
            ("user", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn find_user_by_email(&self, email: &str) -> Result<Option<User>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM users WHERE lower(email) = lower($1)")
            .bind(email)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Roles and bindings
    // -----------------------------------------------------------------------------------------

    pub async fn list_roles(&self) -> Result<Vec<Role>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM roles ORDER BY id").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_role(&self, id: &str) -> Result<Role> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM roles WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn create_role(
        &self,
        actor: &Actor,
        id: &str,
        name: &str,
        description: Option<String>,
        permissions: &[String],
    ) -> Result<Role> {
        let mut tx = self.begin().await?;
        let role: Role = sqlx::query_as(
            "INSERT INTO roles (id, name, description, permissions, builtin) VALUES ($1, $2, $3, $4, false) RETURNING *",
        )
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(permissions)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "roles.create",
            ("role", id.to_string()),
            (None, None),
            None,
            Some(snapshot(&role)),
        )
        .await?;
        tx.commit().await?;
        Ok(role)
    }

    /// Changes a custom role; built-in roles are fixed.
    pub async fn update_role(
        &self,
        actor: &Actor,
        id: &str,
        name: Option<String>,
        description: Option<String>,
        permissions: Option<Vec<String>>,
    ) -> Result<Role> {
        let mut tx = self.begin().await?;
        let before: Role =
            sqlx::query_as("SELECT * FROM roles WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        if before.builtin {
            return Err(StoreError::Conflict("built-in roles cannot be changed".into()));
        }
        let after: Role = sqlx::query_as(
            "UPDATE roles SET name = coalesce($2, name), description = coalesce($3, description), \
             permissions = coalesce($4, permissions), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(permissions)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "roles.update",
            ("role", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_role(&self, actor: &Actor, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Role =
            sqlx::query_as("SELECT * FROM roles WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        if before.builtin {
            return Err(StoreError::Conflict("built-in roles cannot be deleted".into()));
        }
        let bound: i64 = sqlx::query_scalar("SELECT count(*) FROM role_bindings WHERE role_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if bound > 0 {
            return Err(StoreError::Conflict(format!(
                "role is still bound {bound} time(s); remove the bindings first"
            )));
        }
        sqlx::query("DELETE FROM roles WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "roles.delete",
            ("role", id.to_string()),
            (None, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn grants_for_user(&self, user: Uuid) -> Result<Vec<Grant>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT b.role_id, r.permissions, b.scope_type, b.scope_id FROM role_bindings b JOIN roles r ON r.id = b.role_id WHERE b.user_id = $1",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_bindings(&self, user: Option<Uuid>, scope: Option<(&str, Uuid)>) -> Result<Vec<RoleBinding>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM role_bindings WHERE ($1::uuid IS NULL OR user_id = $1) \
             AND ($2::text IS NULL OR (scope_type = $2 AND scope_id = $3)) ORDER BY id",
        )
        .bind(user)
        .bind(scope.map(|s| s.0))
        .bind(scope.map(|s| s.1))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_binding(&self, id: Uuid) -> Result<RoleBinding> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM role_bindings WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn create_binding(
        &self,
        actor: &Actor,
        user: Uuid,
        role: &str,
        scope_type: &str,
        scope_id: Option<Uuid>,
        audit_scope: (Option<Uuid>, Option<Uuid>),
    ) -> Result<RoleBinding> {
        let mut tx = self.begin().await?;
        let b: RoleBinding = sqlx::query_as(
            "INSERT INTO role_bindings (id, user_id, role_id, scope_type, scope_id) VALUES ($1, $2, $3, $4, $5) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(user)
        .bind(role)
        .bind(scope_type)
        .bind(scope_id)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "role_bindings.create",
            ("role_binding", b.id.to_string()),
            audit_scope,
            None,
            Some(snapshot(&b)),
        )
        .await?;
        tx.commit().await?;
        Ok(b)
    }

    pub async fn delete_binding(
        &self,
        actor: &Actor,
        id: Uuid,
        audit_scope: (Option<Uuid>, Option<Uuid>),
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: RoleBinding =
            sqlx::query_as("DELETE FROM role_bindings WHERE id = $1 RETURNING *").bind(id).fetch_one(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "role_bindings.delete",
            ("role_binding", id.to_string()),
            audit_scope,
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Customers
    // -----------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_customer(
        &self,
        actor: &Actor,
        org: Option<Uuid>,
        external_id: &str,
        name: Option<String>,
        models: Vec<String>,
        allowed_regions: Vec<String>,
        metadata: Value,
    ) -> Result<Customer> {
        let mut tx = self.begin().await?;
        let c: Customer = sqlx::query_as(
            "INSERT INTO customers (id, organization_id, external_id, name, models, metadata, allowed_regions) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(org)
        .bind(external_id)
        .bind(name)
        .bind(&models)
        .bind(&metadata)
        .bind(&allowed_regions)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "customers.create",
            ("customer", c.id.to_string()),
            (org, None),
            None,
            Some(snapshot(&c)),
        )
        .await?;
        tx.commit().await?;
        Ok(c)
    }

    pub async fn get_customer(&self, id: Uuid) -> Result<Customer> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM customers WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_customers(&self, vis: &Visibility, org: Option<Uuid>, page: Page) -> Result<Paged<Customer>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Customer> = sqlx::query_as(
            "SELECT * FROM customers WHERE ($1 OR organization_id = ANY($2)) \
             AND ($3::uuid IS NULL OR organization_id = $3) AND ($4::uuid IS NULL OR id > $4) ORDER BY id LIMIT $5",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(org)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |c| c.id))
    }

    /// The customer a request names, within the calling key's organization.
    pub async fn find_customer(&self, org: Option<Uuid>, external_id: &str) -> Result<Option<Customer>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM customers WHERE organization_id IS NOT DISTINCT FROM $1 AND external_id = $2",
        )
        .bind(org)
        .bind(external_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn update_customer(&self, actor: &Actor, id: Uuid, p: ScopePatch) -> Result<Customer> {
        let mut tx = self.begin().await?;
        let before: Customer =
            sqlx::query_as("SELECT * FROM customers WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Customer = sqlx::query_as(
            "UPDATE customers SET allowed_regions = coalesce($6, allowed_regions), name = coalesce($2, name), models = coalesce($3, models), blocked = coalesce($4, blocked), \
             metadata = coalesce($5, metadata), updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name)
        .bind(p.models)
        .bind(p.blocked)
        .bind(p.metadata)
        .bind(p.allowed_regions)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "customers.update",
            ("customer", id.to_string()),
            (after.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_customer(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Customer =
            sqlx::query_as("DELETE FROM customers WHERE id = $1 RETURNING *").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        Self::audit(
            &mut tx,
            actor,
            "customers.delete",
            ("customer", id.to_string()),
            (before.organization_id, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // API keys
    // -----------------------------------------------------------------------------------------

    pub async fn create_key(&self, actor: &Actor, k: NewKeyRow) -> Result<ApiKey> {
        let mut tx = self.begin().await?;
        let key: ApiKey = sqlx::query_as(&format!(
            "INSERT INTO api_keys (id, key_hash, key_prefix, key_last4, name, user_id, team_id, project_id, organization_id, models, \
             scopes, metadata, expires_at, created_by, allowed_ips, enforced_params, aliases, rotation_interval_secs, rotation_grace_secs, \
             next_rotation_at, allowed_cache_controls, store_bodies) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, \
             now() + make_interval(secs => $18), $20, coalesce($21, 'default')) RETURNING {KEY_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&k.key_hash)
        .bind(&k.key_prefix)
        .bind(&k.key_last4)
        .bind(&k.name)
        .bind(k.user_id)
        .bind(k.team_id)
        .bind(k.project_id)
        .bind(k.organization_id)
        .bind(&k.models)
        .bind(&k.scopes)
        .bind(&k.metadata)
        .bind(k.expires_at)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .bind(&k.allowed_ips)
        .bind(&k.enforced_params)
        .bind(&k.aliases)
        .bind(k.rotation.map(|r| r.interval_secs))
        .bind(k.rotation.map(|r| r.grace_secs))
        .bind(&k.allowed_cache_controls)
        .bind(&k.store_bodies)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "keys.create",
            ("key", key.id.to_string()),
            (key.organization_id, key.team_id),
            None,
            Some(snapshot(&key)),
        )
        .await?;
        tx.commit().await?;
        Ok(key)
    }

    pub async fn get_key(&self, id: Uuid) -> Result<ApiKey> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_keys(&self, vis: &Visibility, f: &KeyFilter, page: Page) -> Result<Paged<ApiKey>> {
        let mut tx = self.begin().await?;
        // Both come from fixed lists, never from the request.
        let order = f.sort.expression();
        let (direction, compare) = if f.descending { ("DESC", "<") } else { ("ASC", ">") };
        let rows: Vec<ApiKey> = sqlx::query_as(&format!(
            "SELECT {KEY_COLUMNS} FROM api_keys WHERE ($1 OR organization_id = ANY($2) OR team_id = ANY($3) OR project_id = ANY($4) \
               OR ($5::uuid IS NOT NULL AND user_id = $5)) \
             AND ($6 OR deleted_at IS NULL) AND ($7::uuid IS NULL OR team_id = $7) AND ($8::uuid IS NULL OR user_id = $8) \
             AND ($9::uuid IS NULL OR project_id = $9) \
             AND ($10::uuid IS NULL OR ({order}, id) {compare} (SELECT {order}, id FROM api_keys WHERE id = $10)) \
             AND ($12::uuid IS NULL OR organization_id = $12) AND ($13::text IS NULL OR lower(name) = lower($13)) \
             AND ($14::text IS NULL OR key_prefix = $14) \
             AND ($15::text IS NULL OR name ILIKE '%' || $15 || '%' ESCAPE '\\') \
             ORDER BY {order} {direction}, id {direction} LIMIT $11"
        ))
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(f.include_deleted)
        .bind(f.team_id)
        .bind(f.user_id)
        .bind(f.project_id)
        .bind(page.after)
        .bind(page.limit + 1)
        .bind(f.organization_id)
        .bind(&f.name)
        .bind(&f.prefix)
        .bind(f.name_contains.as_deref().map(escape_like))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |k| k.id))
    }

    /// The distinct names of keys a principal can see, for choosing one.
    pub async fn list_key_names(&self, vis: &Visibility, limit: i64) -> Result<Vec<String>> {
        let mut tx = self.begin().await?;
        let names = sqlx::query_scalar(
            "SELECT DISTINCT name FROM api_keys WHERE name IS NOT NULL AND deleted_at IS NULL \
             AND ($1 OR organization_id = ANY($2) OR team_id = ANY($3) OR project_id = ANY($4) \
               OR ($5::uuid IS NOT NULL AND user_id = $5)) ORDER BY name LIMIT $6",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&vis.project_ids)
        .bind(vis.user_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(names)
    }

    pub async fn update_key(&self, actor: &Actor, id: Uuid, p: KeyPatch) -> Result<ApiKey> {
        let mut tx = self.begin().await?;
        let before: ApiKey = sqlx::query_as(&format!(
            "SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        actor.check_version(before.updated_at)?;
        let (set_expiry, expiry) = match p.expires_at {
            Some(v) => (true, v),
            None => (false, None),
        };
        let (set_rotation, rotation) = match p.rotation {
            Some(v) => (true, v),
            None => (false, None),
        };
        let after: ApiKey = sqlx::query_as(&format!(
            "UPDATE api_keys SET name = coalesce($2, name), models = coalesce($3, models), metadata = coalesce($4, metadata), \
             blocked = coalesce($5, blocked), expires_at = CASE WHEN $6 THEN $7 ELSE expires_at END, \
             allowed_ips = coalesce($8, allowed_ips), enforced_params = coalesce($9, enforced_params), \
             aliases = coalesce($10, aliases), allowed_cache_controls = coalesce($14, allowed_cache_controls), \
             store_bodies = coalesce($15, store_bodies), \
             expiry_alert_sent_at = CASE WHEN $6 THEN NULL ELSE expiry_alert_sent_at END, \
             rotation_interval_secs = CASE WHEN $11 THEN $12 ELSE rotation_interval_secs END, \
             rotation_grace_secs = CASE WHEN $11 THEN $13 ELSE rotation_grace_secs END, \
             next_rotation_at = CASE WHEN $11 THEN now() + make_interval(secs => $12) ELSE next_rotation_at END, \
             updated_at = now() \
             WHERE id = $1 RETURNING {KEY_COLUMNS}"
        ))
        .bind(id)
        .bind(p.name)
        .bind(p.models)
        .bind(p.metadata)
        .bind(p.blocked)
        .bind(set_expiry)
        .bind(expiry)
        .bind(p.allowed_ips)
        .bind(p.enforced_params)
        .bind(p.aliases)
        .bind(set_rotation)
        .bind(rotation.map(|r| r.interval_secs))
        .bind(rotation.map(|r| r.grace_secs))
        .bind(p.allowed_cache_controls)
        .bind(p.store_bodies)
        .fetch_one(&mut *tx)
        .await?;
        let action = match (before.blocked, after.blocked) {
            (false, true) => "keys.block",
            (true, false) => "keys.unblock",
            _ => "keys.update",
        };
        Self::audit(
            &mut tx,
            actor,
            action,
            ("key", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    pub async fn delete_key(&self, actor: &Actor, id: Uuid) -> Result<ApiKey> {
        let mut tx = self.begin().await?;
        let before: ApiKey = sqlx::query_as(&format!(
            "SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        actor.check_version(before.updated_at)?;
        let key: ApiKey = sqlx::query_as(&format!(
            "UPDATE api_keys SET deleted_at = now(), updated_at = now(), previous_key_hash = NULL, previous_valid_until = NULL \
             WHERE id = $1 AND deleted_at IS NULL RETURNING {KEY_COLUMNS}"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "keys.delete",
            ("key", id.to_string()),
            (key.organization_id, key.team_id),
            Some(snapshot(&key)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(key)
    }

    /// Replaces the key's secret. The old secret keeps working until `grace_until`, if given.
    pub async fn rotate_key(
        &self,
        actor: &Actor,
        id: Uuid,
        new_hash: &[u8],
        prefix: &str,
        last4: &str,
        grace_until: Option<DateTime<Utc>>,
    ) -> Result<ApiKey> {
        let mut tx = self.begin().await?;
        let before: ApiKey = sqlx::query_as(&format!(
            "SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        actor.check_version(before.updated_at)?;
        let after: ApiKey = sqlx::query_as(&format!(
            "UPDATE api_keys SET previous_key_hash = CASE WHEN $5::timestamptz IS NULL THEN NULL ELSE key_hash END, \
             previous_valid_until = $5, key_hash = $2, key_prefix = $3, key_last4 = $4, rotation_count = rotation_count + 1, \
             next_rotation_at = now() + make_interval(secs => rotation_interval_secs), updated_at = now() WHERE id = $1 RETURNING {KEY_COLUMNS}"
        ))
        .bind(id)
        .bind(new_hash)
        .bind(prefix)
        .bind(last4)
        .bind(grace_until)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "keys.rotate",
            ("key", id.to_string()),
            (after.organization_id, after.team_id),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Looks a key up by hash (current, or previous within its rotation grace period).
    pub async fn find_key_for_auth(&self, hash: &[u8]) -> Result<Option<KeyAuthRow>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!(
            "{KEY_AUTH_SELECT} CASE WHEN k.key_hash = $1 THEN NULL ELSE k.previous_valid_until END AS grace_until {KEY_AUTH_JOINS} \
             WHERE k.deleted_at IS NULL AND (k.key_hash = $1 OR (k.previous_key_hash = $1 AND k.previous_valid_until > now()))"
        ))
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// A key by its id, as authentication reads it: for a plugin that says which key a credential is.
    pub async fn find_key_for_auth_by_id(&self, id: Uuid) -> Result<Option<KeyAuthRow>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!(
            "{KEY_AUTH_SELECT} NULL::timestamptz AS grace_until {KEY_AUTH_JOINS} WHERE k.deleted_at IS NULL AND k.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// The key a verified token from `issuer` with this subject acts as, if one is mapped.
    pub async fn find_mapped_key(&self, issuer: &str, subject: &str) -> Result<Option<KeyAuthRow>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!(
            "{KEY_AUTH_SELECT} NULL::timestamptz AS grace_until {KEY_AUTH_JOINS} \
             JOIN jwt_key_mappings m ON m.key_id = k.id \
             WHERE k.deleted_at IS NULL AND m.issuer = $1 AND m.subject = $2"
        ))
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Best-effort `last_used_at` update (at most once a minute per key).
    pub async fn touch_key(&self, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Audit
    // -----------------------------------------------------------------------------------------

    pub async fn get_audit(&self, id: i64) -> Result<AuditEntry> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM audit_log WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_audit(&self, vis: &Visibility, f: &AuditFilter) -> Result<Vec<AuditEntry>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM audit_log WHERE ($1 OR organization_id = ANY($2) OR team_id = ANY($3)) \
             AND ($4::text IS NULL OR object_type = $4) AND ($5::text IS NULL OR object_id = $5) \
             AND ($6::text IS NULL OR actor_id = $6) AND ($7::bigint IS NULL OR id < $7) \
             AND ($9::text IS NULL OR action = $9 OR starts_with(action, $9 || '.')) \
             AND ($10::timestamptz IS NULL OR at >= $10) AND ($11::timestamptz IS NULL OR at < $11) \
             ORDER BY id DESC LIMIT $8",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(&f.object_type)
        .bind(&f.object_id)
        .bind(&f.actor_id)
        .bind(f.before_id)
        .bind(f.limit.clamp(1, 500))
        .bind(&f.action)
        .bind(f.from)
        .bind(f.to)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Idempotent requests
    // -----------------------------------------------------------------------------------------

    /// Claims a key for a request, or reports what an earlier request with it did. Expired keys,
    /// and claims abandoned for a minute by an instance that died, can be claimed again.
    pub async fn claim_idempotency(&self, key_hash: &[u8], fingerprint: &[u8]) -> Result<IdempotencyClaim> {
        let claimed: Option<i32> = sqlx::query_scalar(
            "INSERT INTO idempotency_keys (key_hash, fingerprint) VALUES ($1, $2) \
             ON CONFLICT (key_hash) DO UPDATE SET fingerprint = EXCLUDED.fingerprint, status = NULL, response = NULL, created_at = now() \
             WHERE idempotency_keys.created_at < now() - interval '24 hours' \
                OR (idempotency_keys.status IS NULL AND idempotency_keys.created_at < now() - interval '60 seconds') \
             RETURNING 1",
        )
        .bind(key_hash)
        .bind(fingerprint)
        .fetch_optional(&self.pool)
        .await?;
        if claimed.is_some() {
            return Ok(IdempotencyClaim::Claimed);
        }
        let (stored, status, response): (Vec<u8>, Option<i32>, Option<Vec<u8>>) =
            sqlx::query_as("SELECT fingerprint, status, response FROM idempotency_keys WHERE key_hash = $1")
                .bind(key_hash)
                .fetch_one(&self.pool)
                .await?;
        Ok(match (stored == fingerprint, status, response) {
            (false, _, _) => IdempotencyClaim::Mismatch,
            (true, Some(status), Some(response)) => IdempotencyClaim::Done { status: status as u16, response },
            _ => IdempotencyClaim::InProgress,
        })
    }

    pub async fn finish_idempotency(&self, key_hash: &[u8], status: u16, response: &[u8]) -> Result<()> {
        sqlx::query("UPDATE idempotency_keys SET status = $2, response = $3 WHERE key_hash = $1")
            .bind(key_hash)
            .bind(i32::from(status))
            .bind(response)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Gives a key back after a request that changed nothing, so it can be retried.
    pub async fn release_idempotency(&self, key_hash: &[u8]) -> Result<()> {
        sqlx::query("DELETE FROM idempotency_keys WHERE key_hash = $1").bind(key_hash).execute(&self.pool).await?;
        Ok(())
    }

    /// Deletes expired responses, including any secrets encrypted in them.
    pub async fn sweep_idempotency(&self) -> Result<u64> {
        let done = sqlx::query("DELETE FROM idempotency_keys WHERE created_at < now() - interval '24 hours'")
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    // -----------------------------------------------------------------------------------------
    // Passwords and identities
    // -----------------------------------------------------------------------------------------

    /// The user with this email and their password hash, if any.
    pub async fn credentials(&self, email: &str) -> Result<Option<(User, Option<String>)>> {
        let Some(user) = self.find_user_by_email(email).await? else {
            return Ok(None);
        };
        let hash: Option<String> = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&self.pool)
            .await?;
        Ok(Some((user, hash)))
    }

    pub async fn password_hash(&self, user: Uuid) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1").bind(user).fetch_one(&self.pool).await?)
    }

    /// Sets a password and ends the user's other sessions, in case the old one was compromised.
    pub async fn set_password(&self, actor: &Actor, user: Uuid, hash: &str, keep_session: Option<&[u8]>) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("UPDATE users SET password_hash = $2, updated_at = now() WHERE id = $1")
            .bind(user)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND ($2::bytea IS NULL OR token_hash <> $2)")
            .bind(user)
            .bind(keep_session)
            .execute(&mut *tx)
            .await?;
        Self::audit(&mut tx, actor, "auth.password_change", ("user", user.to_string()), (None, None), None, None)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn find_identity(&self, provider: &str, subject: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as(
            "SELECT u.* FROM users u JOIN user_identities i ON i.user_id = u.id WHERE i.provider = $1 AND i.subject = $2",
        )
        .bind(provider)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn link_identity(&self, actor: &Actor, provider: &str, subject: &str, user: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("INSERT INTO user_identities (provider, subject, user_id) VALUES ($1, $2, $3)")
            .bind(provider)
            .bind(subject)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "auth.identity_link",
            ("user", user.to_string()),
            (None, None),
            None,
            Some(json!({"provider": provider, "subject": subject})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether the user belongs to the team, and the team's standing, for a token naming it.
    pub async fn team_for_member(&self, team: Uuid, user: Uuid) -> Result<Option<(Team, Option<Organization>)>> {
        let mut tx = self.begin().await?;
        let member: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM team_members WHERE team_id = $1 AND user_id = $2)")
                .bind(team)
                .bind(user)
                .fetch_one(&mut *tx)
                .await?;
        if !member {
            return Ok(None);
        }
        let team: Team = sqlx::query_as("SELECT * FROM teams WHERE id = $1").bind(team).fetch_one(&mut *tx).await?;
        let org: Option<Organization> = sqlx::query_as("SELECT * FROM organizations WHERE id = $1")
            .bind(team.organization_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((team, org)))
    }

    // -----------------------------------------------------------------------------------------
    // Sessions
    // -----------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        actor: &Actor,
        token_hash: &[u8],
        user: Uuid,
        provider: &str,
        grants: &[MappedGrant],
        ip: Option<String>,
        user_agent: Option<String>,
        limits: SessionLimits,
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, provider, grants, ip, user_agent, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7))",
        )
        .bind(token_hash)
        .bind(user)
        .bind(provider)
        .bind(serde_json::to_value(grants).unwrap_or_else(|_| json!([])))
        .bind(&ip)
        .bind(&user_agent)
        .bind(limits.idle_secs.min(limits.absolute_secs) as f64)
        .execute(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "auth.login",
            ("user", user.to_string()),
            (None, None),
            None,
            Some(json!({"provider": provider, "ip": ip})),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The live session for a token, extending its idle time up to the absolute limit.
    pub async fn use_session(&self, token_hash: &[u8], limits: SessionLimits) -> Result<Option<Session>> {
        let row: Option<(Uuid, bool, String, Value, DateTime<Utc>)> = sqlx::query_as(
            "UPDATE sessions s SET last_seen_at = now(), \
                 expires_at = least(now() + make_interval(secs => $2), s.created_at + make_interval(secs => $3)) \
             FROM users u WHERE u.id = s.user_id AND s.token_hash = $1 AND s.expires_at > now() \
             RETURNING s.user_id, u.blocked, s.provider, s.grants, s.expires_at",
        )
        .bind(token_hash)
        .bind(limits.idle_secs as f64)
        .bind(limits.absolute_secs as f64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(user_id, user_blocked, provider, grants, expires_at)| Session {
            user_id,
            user_blocked,
            provider,
            grants: serde_json::from_value(grants).unwrap_or_default(),
            expires_at,
        }))
    }

    pub async fn end_session(&self, token_hash: &[u8]) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1").bind(token_hash).execute(&self.pool).await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Login throttling
    // -----------------------------------------------------------------------------------------

    /// When the first of these keys unlocks, if any is locked.
    pub async fn login_locked_until(&self, keys: &[String]) -> Result<Option<DateTime<Utc>>> {
        Ok(sqlx::query_scalar(
            "SELECT max(locked_until) FROM login_attempts WHERE key = ANY($1) AND locked_until > now()",
        )
        .bind(keys)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Counts an attempt, unless the key is locked, and answers whether it may go ahead. After `free`
    /// attempts the key locks, for 30 seconds doubling up to 15 minutes. Attempts are forgotten after
    /// an hour of quiet.
    ///
    /// Counting and deciding are one statement, and the attempt is counted before the work it guards.
    /// Otherwise a burst of requests all get past the check before any of them is counted.
    pub async fn claim_attempt(&self, key: &str, free: i32) -> Result<bool> {
        let claimed: Option<i32> = sqlx::query_scalar(
            "WITH lock_for AS (SELECT $2::int AS free) \
             INSERT INTO login_attempts AS a (key, failures, locked_until) \
             SELECT $1, 1, CASE WHEN 1 >= free THEN now() + interval '30 seconds' END FROM lock_for \
             ON CONFLICT (key) DO UPDATE SET \
                 failures = CASE WHEN a.updated_at < now() - interval '1 hour' THEN 1 ELSE a.failures + 1 END, \
                 locked_until = CASE \
                     WHEN (CASE WHEN a.updated_at < now() - interval '1 hour' THEN 1 ELSE a.failures + 1 END) >= $2 \
                     THEN now() + least(interval '15 minutes', interval '30 seconds' * power(2, least( \
                         (CASE WHEN a.updated_at < now() - interval '1 hour' THEN 1 ELSE a.failures + 1 END) - $2, 10))) \
                 END, \
                 updated_at = now() \
             WHERE a.locked_until IS NULL OR a.locked_until <= now() \
             RETURNING 1",
        )
        .bind(key)
        .bind(free)
        .fetch_optional(&self.pool)
        .await?;
        Ok(claimed.is_some())
    }

    /// Claims every key, in order, or none of them. Put the wider key first: a request refused by it
    /// then costs the narrower one nothing, so nobody can use up someone else's attempts that way.
    pub async fn claim_attempts(&self, keys: &[(&str, i32)]) -> Result<bool> {
        for (n, (key, free)) in keys.iter().enumerate() {
            if !self.claim_attempt(key, *free).await? {
                for (earlier, free) in &keys[..n] {
                    self.release_attempt(earlier, *free).await?;
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Gives back a claimed attempt that turned out not to be one to count, such as a sign-in that
    /// succeeded, along with any lock it brought on.
    pub async fn release_attempt(&self, key: &str, free: i32) -> Result<()> {
        sqlx::query(
            "UPDATE login_attempts SET failures = greatest(failures - 1, 0), \
                 locked_until = CASE WHEN failures - 1 < $2 THEN NULL ELSE locked_until END \
             WHERE key = $1",
        )
        .bind(key)
        .bind(free)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_login_failures(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM login_attempts WHERE key = $1").bind(key).execute(&self.pool).await?;
        Ok(())
    }

    /// Removes what has expired: sessions, resets, stale throttle counters.
    pub async fn sweep_auth(&self) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE expires_at < now()").execute(&self.pool).await?;
        sqlx::query("DELETE FROM password_resets WHERE expires_at < now()").execute(&self.pool).await?;
        sqlx::query("DELETE FROM cli_logins WHERE expires_at < now()").execute(&self.pool).await?;
        sqlx::query("DELETE FROM login_attempts WHERE updated_at < now() - interval '1 day'")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Password resets
    // -----------------------------------------------------------------------------------------

    pub async fn create_password_reset(
        &self,
        actor: &Actor,
        user: Uuid,
        token_hash: &[u8],
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("DELETE FROM password_resets WHERE user_id = $1").bind(user).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO password_resets (token_hash, user_id, created_by, expires_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(token_hash)
        .bind(user)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        Self::audit(&mut tx, actor, "auth.password_reset_issue", ("user", user.to_string()), (None, None), None, None)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The email a live reset token is for, so the new password can be checked against it.
    pub async fn reset_target_email(&self, token_hash: &[u8]) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT u.email FROM password_resets r JOIN users u ON u.id = r.user_id \
             WHERE r.token_hash = $1 AND r.used_at IS NULL AND r.expires_at > now()",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Spends a reset token on a new password; a token works once.
    pub async fn redeem_password_reset(&self, actor: &Actor, token_hash: &[u8], password_hash: &str) -> Result<Uuid> {
        let mut tx = self.begin().await?;
        let user: Uuid = sqlx::query_scalar(
            "UPDATE password_resets SET used_at = now() WHERE token_hash = $1 AND used_at IS NULL AND expires_at > now() RETURNING user_id",
        )
        .bind(token_hash)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE users SET password_hash = $2, updated_at = now() WHERE id = $1")
            .bind(user)
            .bind(password_hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE user_id = $1").bind(user).execute(&mut *tx).await?;
        Self::audit(&mut tx, actor, "auth.password_reset", ("user", user.to_string()), (None, None), None, None)
            .await?;
        tx.commit().await?;
        Ok(user)
    }

    // -----------------------------------------------------------------------------------------
    // Invitations
    // -----------------------------------------------------------------------------------------

    pub async fn create_invitation(&self, actor: &Actor, inv: NewInvitation) -> Result<Invitation> {
        let mut tx = self.begin().await?;
        let row: Invitation = sqlx::query_as(
            "INSERT INTO invitations (id, token_hash, email, organization_id, team_id, role_id, created_by, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(&inv.token_hash)
        .bind(&inv.email)
        .bind(inv.organization_id)
        .bind(inv.team_id)
        .bind(&inv.role_id)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .bind(inv.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "invitations.create",
            ("invitation", row.id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Whether anyone holds the owner role over the whole instance, so it can be run without the
    /// master key.
    pub async fn instance_owner_exists(&self) -> Result<bool> {
        let mut tx = self.begin().await?;
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM role_bindings b JOIN users u ON u.id = b.user_id \
             WHERE b.role_id = 'owner' AND b.scope_type = 'instance' AND NOT u.blocked)",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(found)
    }

    pub async fn get_invitation(&self, id: Uuid) -> Result<Invitation> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM invitations WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_invitations(&self, vis: &Visibility, page: Page) -> Result<Paged<Invitation>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Invitation> = sqlx::query_as(
            "SELECT * FROM invitations WHERE ($1 OR organization_id = ANY($2) OR team_id = ANY($3)) \
             AND ($4::uuid IS NULL OR id > $4) ORDER BY id LIMIT $5",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(&vis.team_ids)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |i| i.id))
    }

    pub async fn revoke_invitation(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let row: Invitation = sqlx::query_as(
            "UPDATE invitations SET revoked_at = now(), updated_at = now() WHERE id = $1 AND accepted_at IS NULL AND revoked_at IS NULL RETURNING *",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "invitations.revoke",
            ("invitation", id.to_string()),
            (row.organization_id, row.team_id),
            None,
            Some(snapshot(&row)),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// An invitation that can still be accepted.
    pub async fn open_invitation(&self, token_hash: &[u8]) -> Result<Invitation> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM invitations WHERE token_hash = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()",
        )
        .bind(token_hash)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Redeems an invitation, once. `existing` joins a signed-in user whose email matches;
    /// otherwise a new user is created with `password_hash`. Everything commits together.
    pub async fn accept_invitation(
        &self,
        actor: &Actor,
        token_hash: &[u8],
        existing: Option<Uuid>,
        name: Option<String>,
        password_hash: Option<&str>,
    ) -> Result<(User, Invitation)> {
        let mut tx = self.begin().await?;
        let inv: Invitation = sqlx::query_as(
            "SELECT * FROM invitations WHERE token_hash = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now() FOR UPDATE",
        )
        .bind(token_hash)
        .fetch_one(&mut *tx)
        .await?;
        let found: Option<User> = sqlx::query_as("SELECT * FROM users WHERE lower(email) = lower($1)")
            .bind(&inv.email)
            .fetch_optional(&mut *tx)
            .await?;
        let user: User = match (found, existing) {
            (Some(u), Some(me)) if u.id == me => u,
            (Some(_), _) => {
                // Accepting must never be a way into somebody else's account.
                return Err(StoreError::Conflict("an account with this email exists; sign in to it to accept".into()));
            }
            (None, Some(_)) => {
                return Err(StoreError::Conflict("this invitation is for a different email address".into()));
            }
            (None, None) => {
                sqlx::query_as("INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, $3, $4) RETURNING *")
                    .bind(Uuid::now_v7())
                    .bind(&inv.email)
                    .bind(name)
                    .bind(password_hash)
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        let team: Option<Team> =
            sqlx::query_as("SELECT * FROM teams WHERE id = $1").bind(inv.team_id).fetch_optional(&mut *tx).await?;
        let org = inv.organization_id.or(team.as_ref().and_then(|t| t.organization_id));
        if let Some(org) = org {
            sqlx::query(
                "INSERT INTO organization_members (organization_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(org)
            .bind(user.id)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(team) = &team {
            sqlx::query("INSERT INTO team_members (team_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(team.id)
                .bind(user.id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(role) = &inv.role_id {
            let (scope_type, scope_id) = match (inv.team_id, org) {
                (Some(t), _) => ("team", Some(t)),
                (None, Some(o)) => ("organization", Some(o)),
                (None, None) => ("instance", None),
            };
            sqlx::query(
                "INSERT INTO role_bindings (id, user_id, role_id, scope_type, scope_id) VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::now_v7())
            .bind(user.id)
            .bind(role)
            .bind(scope_type)
            .bind(scope_id)
            .execute(&mut *tx)
            .await?;
        }
        let accepted: Invitation = sqlx::query_as(
            "UPDATE invitations SET accepted_at = now(), accepted_by = $2, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(inv.id)
        .bind(user.id)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "invitations.accept",
            ("invitation", inv.id.to_string()),
            (org, inv.team_id),
            None,
            Some(json!({"user_id": user.id, "role": inv.role_id})),
        )
        .await?;
        tx.commit().await?;
        Ok((user, accepted))
    }

    // -----------------------------------------------------------------------------------------
    // Access groups
    // -----------------------------------------------------------------------------------------

    pub async fn create_access_group(
        &self,
        actor: &Actor,
        org: Option<Uuid>,
        name: &str,
        description: Option<String>,
        models: &[String],
        mcp_servers: &[String],
    ) -> Result<AccessGroup> {
        let mut tx = self.begin().await?;
        let g: AccessGroup = sqlx::query_as(
            "INSERT INTO access_groups (id, organization_id, name, description, models, mcp_servers) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(org)
        .bind(name)
        .bind(description)
        .bind(models)
        .bind(mcp_servers)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "access_groups.create",
            ("access_group", g.id.to_string()),
            (org, None),
            None,
            Some(snapshot(&g)),
        )
        .await?;
        tx.commit().await?;
        Ok(g)
    }

    pub async fn get_access_group(&self, id: Uuid) -> Result<AccessGroup> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM access_groups WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_access_groups(
        &self,
        vis: &Visibility,
        org: Option<Uuid>,
        page: Page,
    ) -> Result<Paged<AccessGroup>> {
        let mut tx = self.begin().await?;
        let rows: Vec<AccessGroup> = sqlx::query_as(
            "SELECT * FROM access_groups WHERE ($1 OR organization_id IS NULL OR organization_id = ANY($2)) \
             AND ($3::uuid IS NULL OR organization_id = $3) AND ($4::uuid IS NULL OR id > $4) ORDER BY id LIMIT $5",
        )
        .bind(vis.all)
        .bind(&vis.org_ids)
        .bind(org)
        .bind(page.after)
        .bind(page.limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |g| g.id))
    }

    pub async fn update_access_group(
        &self,
        actor: &Actor,
        id: Uuid,
        name: Option<String>,
        description: Option<String>,
        models: Option<Vec<String>>,
        mcp_servers: Option<Vec<String>>,
    ) -> Result<AccessGroup> {
        let mut tx = self.begin().await?;
        let before: AccessGroup =
            sqlx::query_as("SELECT * FROM access_groups WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: AccessGroup = sqlx::query_as(
            "UPDATE access_groups SET name = coalesce($2, name), description = coalesce($3, description), \
             models = coalesce($4, models), mcp_servers = coalesce($5, mcp_servers), updated_at = now() \
             WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(models)
        .bind(mcp_servers)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "access_groups.update",
            ("access_group", id.to_string()),
            (after.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Refused while any allow-list or grant still names the group.
    pub async fn delete_access_group(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: AccessGroup =
            sqlx::query_as("SELECT * FROM access_groups WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let reference = vec![format!("group:{id}")];
        let used: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM api_keys WHERE models @> $1 AND deleted_at IS NULL) \
                  + (SELECT count(*) FROM teams WHERE models @> $1) + (SELECT count(*) FROM projects WHERE models @> $1) \
                  + (SELECT count(*) FROM organizations WHERE models @> $1) + (SELECT count(*) FROM customers WHERE models @> $1)",
        )
        .bind(&reference)
        .fetch_one(&mut *tx)
        .await?;
        if used > 0 {
            return Err(StoreError::Conflict(format!(
                "the group is still named by {used} allow-list(s); remove it from them first"
            )));
        }
        let granted: i64 = sqlx::query_scalar("SELECT count(*) FROM object_permissions WHERE object_id = $1")
            .bind(&reference[0])
            .fetch_one(&mut *tx)
            .await?;
        if granted > 0 {
            return Err(StoreError::Conflict(format!(
                "the group's MCP servers are still granted by {granted} grant(s); take them back first"
            )));
        }
        sqlx::query("DELETE FROM access_groups WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "access_groups.delete",
            ("access_group", id.to_string()),
            (before.organization_id, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replaces `group:<id>` entries with the group's models, and `group:<name>` with those of a
    /// group in the config file. The reference itself stays in the list: it matches no real model,
    /// but keeps a list made only of empty or deleted groups non-empty, because an empty allow-list
    /// means "no restriction".
    pub async fn expand_model_list(&self, list: &[String]) -> Result<Vec<String>> {
        let references: Vec<&str> = list.iter().filter_map(|m| m.strip_prefix("group:")).collect();
        if references.is_empty() {
            return Ok(list.to_vec());
        }
        let mut out = list.to_vec();
        let ids: Vec<Uuid> = references.iter().filter_map(|r| r.parse().ok()).collect();
        for reference in &references {
            if let Some(models) = self.settings.model_groups.get(*reference) {
                out.extend(models.iter().cloned());
            }
        }
        if !ids.is_empty() {
            let mut tx = self.begin().await?;
            let groups: Vec<Vec<String>> = sqlx::query_scalar("SELECT models FROM access_groups WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            out.extend(groups.into_iter().flatten());
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------------------------
    // Stored responses
    // -----------------------------------------------------------------------------------------

    pub async fn create_stored_response(&self, r: NewStoredResponse) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO stored_responses (id, key_id, user_id, team_id, project_id, organization_id, previous_id, model, \
             status, input, response, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(&r.id)
        .bind(r.key_id)
        .bind(r.user_id)
        .bind(r.team_id)
        .bind(r.project_id)
        .bind(r.organization_id)
        .bind(&r.previous_id)
        .bind(&r.model)
        .bind(&r.status)
        .bind(&r.input)
        .bind(&r.response)
        .bind(r.expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_stored_response(&self, id: &str) -> Result<StoredResponse> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as(
            "SELECT id, key_id, user_id, team_id, project_id, organization_id, previous_id, model, status, input, response \
             FROM stored_responses WHERE id = $1 AND expires_at > now()",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// A response and everything before it, oldest first. `NotFound` if the response itself cannot
    /// be seen; `Invalid` if an earlier link is missing (deleted, expired, or another owner's), so
    /// nobody continues half a conversation believing it whole.
    pub async fn response_chain(&self, id: &str) -> Result<Vec<StoredResponse>> {
        let mut tx = self.begin().await?;
        let rows: Vec<StoredResponse> = sqlx::query_as(
            "WITH RECURSIVE chain AS ( \
                 SELECT r.*, 1 AS depth FROM stored_responses r WHERE r.id = $1 AND r.expires_at > now() \
                 UNION ALL \
                 SELECT r.*, c.depth + 1 FROM stored_responses r JOIN chain c ON r.id = c.previous_id \
                 WHERE c.depth < $2 AND r.expires_at > now() \
             ) \
             SELECT id, key_id, user_id, team_id, project_id, organization_id, previous_id, model, status, input, response \
             FROM chain ORDER BY depth DESC",
        )
        .bind(id)
        .bind(MAX_CHAIN)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(oldest) = rows.first() else {
            return Err(StoreError::NotFound);
        };
        if let Some(missing) = &oldest.previous_id {
            return Err(StoreError::Invalid(format!(
                "this conversation cannot be continued: an earlier response (`{missing}`) has been deleted or has expired, or the chain is longer than {MAX_CHAIN}"
            )));
        }
        Ok(rows)
    }

    pub async fn delete_stored_response(&self, id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM stored_responses WHERE id = $1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        if n.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Stores a background response as it starts, holding its lease for `lease_secs`.
    pub async fn start_background_response(&self, r: NewStoredResponse, lease_secs: f64) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO stored_responses (id, key_id, user_id, team_id, project_id, organization_id, previous_id, model, \
             status, input, response, expires_at, background, lease_until) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, true, now() + make_interval(secs => $13))",
        )
        .bind(&r.id)
        .bind(r.key_id)
        .bind(r.user_id)
        .bind(r.team_id)
        .bind(r.project_id)
        .bind(r.organization_id)
        .bind(&r.previous_id)
        .bind(&r.model)
        .bind(&r.status)
        .bind(&r.input)
        .bind(&r.response)
        .bind(r.expires_at)
        .bind(lease_secs)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Renews a running background response's lease, marking it in progress. Answers its status,
    /// which is `cancelled` once someone has cancelled it; `None` if it is gone.
    pub async fn renew_background_response(&self, id: &str, lease_secs: f64) -> Result<Option<String>> {
        let mut tx = self.begin().await?;
        let status: Option<String> = sqlx::query_scalar(
            "UPDATE stored_responses SET \
                 status = CASE WHEN status = 'queued' THEN 'in_progress' ELSE status END, \
                 response = CASE WHEN status = 'queued' THEN jsonb_set(response, '{status}', '\"in_progress\"') ELSE response END, \
                 lease_until = CASE WHEN status IN ('queued', 'in_progress') THEN now() + make_interval(secs => $2) ELSE NULL END \
             WHERE id = $1 AND background RETURNING status",
        )
        .bind(id)
        .bind(lease_secs)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(status)
    }

    /// Records how a background response ended, unless it was cancelled or given up on meanwhile.
    /// Answers whether it was recorded.
    pub async fn finish_background_response(&self, id: &str, status: &str, response: &Value) -> Result<bool> {
        let mut tx = self.begin().await?;
        let done: Option<bool> = sqlx::query_scalar(
            "UPDATE stored_responses SET status = $2, response = $3, lease_until = NULL \
             WHERE id = $1 AND background AND status IN ('queued', 'in_progress') RETURNING true",
        )
        .bind(id)
        .bind(status)
        .bind(response)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.unwrap_or(false))
    }

    /// Cancels a background response still queued or running. Answers the response as it now
    /// stands; `Invalid` if it is not a background response, `NotFound` if this caller cannot see it.
    pub async fn cancel_background_response(&self, id: &str) -> Result<Value> {
        let mut tx = self.begin().await?;
        let row: Option<(bool, Value)> = sqlx::query_as(
            "SELECT background, response FROM stored_responses WHERE id = $1 AND expires_at > now() FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((background, response)) = row else {
            return Err(StoreError::NotFound);
        };
        if !background {
            return Err(StoreError::Invalid("only a background response can be cancelled".into()));
        }
        let cancelled: Option<Value> = sqlx::query_scalar(
            "UPDATE stored_responses SET status = 'cancelled', response = jsonb_set(response, '{status}', '\"cancelled\"'), \
                 lease_until = NULL \
             WHERE id = $1 AND status IN ('queued', 'in_progress') RETURNING response",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(cancelled.unwrap_or(response))
    }

    /// Marks background responses whose instance stopped working on them as failed. Answers how many.
    pub async fn reap_background_responses(&self) -> Result<u64> {
        let mut tx = self.begin().await?;
        let n = sqlx::query(
            "UPDATE stored_responses SET status = 'failed', lease_until = NULL, response = response || \
                 jsonb_build_object('status', 'failed', 'error', jsonb_build_object('code', 'interrupted', \
                     'message', 'the gateway instance running this response stopped before it finished')) \
             WHERE background AND status IN ('queued', 'in_progress') AND lease_until < now()",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(n.rows_affected())
    }

    /// Removes expired responses and returns how many went.
    pub async fn sweep_responses(&self) -> Result<u64> {
        let mut tx = self.begin().await?;
        let n = sqlx::query("DELETE FROM stored_responses WHERE expires_at < now()").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(n.rows_affected())
    }
}
