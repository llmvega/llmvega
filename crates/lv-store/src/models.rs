//! Rows as the rest of the system sees them. Secrets (key hashes) never leave the store.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Organization {
    pub id: Uuid,
    pub name: String,
    pub models: Vec<String>,
    pub blocked: bool,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Team {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    pub models: Vec<String>,
    pub blocked: bool,
    /// Members of the organization may join this team themselves.
    pub self_join: bool,
    /// Whether its requests keep what was asked and answered: `default`, `on` or `off`.
    pub store_bodies: String,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Project {
    pub id: Uuid,
    pub team_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub models: Vec<String>,
    pub blocked: bool,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub name: Option<String>,
    /// The models this user's keys may reach; empty means no restriction.
    pub models: Vec<String>,
    pub blocked: bool,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An end user of a tenant's application, named by the tenant's own id.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Customer {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub external_id: String,
    pub name: Option<String>,
    pub models: Vec<String>,
    /// Regions this customer's requests may be served from; empty means any. Entries may end in `*`.
    pub allowed_regions: Vec<String>,
    pub blocked: bool,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Every permission a role can hold (`*` in the built-in owner role covers them all).
pub const PERMISSIONS: [&str; 49] = [
    "access_groups:read",
    "access_groups:write",
    "alerts:read",
    "alerts:write",
    "audit:read",
    "budgets:read",
    "budgets:write",
    "cache:read",
    "cache:write",
    "customers:read",
    "customers:write",
    "deployments:write",
    "guardrails:read",
    "guardrails:write",
    "invitations:write",
    "keys:read",
    "keys:write",
    "logs:read",
    "logs:write",
    "mcp_servers:read",
    "mcp_servers:write",
    "models:read",
    "models:write",
    "organizations.members:write",
    "organizations:read",
    "organizations:write",
    "projects:read",
    "projects:write",
    "prompts:read",
    "prompts:write",
    "rate_limits:read",
    "rate_limits:write",
    "requests.bodies:read",
    "requests:delete",
    "requests:read",
    "roles:read",
    "roles:write",
    "search_tools:read",
    "search_tools:write",
    "tags:read",
    "tags:write",
    "teams.members:write",
    "teams:read",
    "teams:write",
    "usage:read",
    "users:read",
    "users:write",
    "vector_stores:read",
    "vector_stores:write",
];

/// A named set of models, referenced from any allow-list as `group:<id>`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct AccessGroup {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub models: Vec<String>,
    /// MCP servers, by name, that a grant of `group:<id>` reaches.
    pub mcp_servers: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An offer to join, redeemed once with its token (which is never stored or returned again).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Invitation {
    pub id: Uuid,
    pub email: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub role_id: Option<String>,
    pub created_by: String,
    pub expires_at: DateTime<Utc>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub accepted_by: Option<Uuid>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A stored Responses API response.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredResponse {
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
}

/// A role an external provider's group mapped to, held for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
pub struct MappedGrant {
    pub role_id: String,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
}

/// A live dashboard session.
#[derive(Debug, Clone)]
pub struct Session {
    pub user_id: Uuid,
    pub user_blocked: bool,
    pub provider: String,
    pub grants: Vec<MappedGrant>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Role {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub permissions: Vec<String>,
    pub builtin: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct RoleBinding {
    pub id: Uuid,
    pub user_id: Uuid,
    pub role_id: String,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// A role binding joined with its role's permissions.
#[derive(Debug, Serialize, Clone, sqlx::FromRow, JsonSchema)]
pub struct Grant {
    pub role_id: String,
    pub permissions: Vec<String>,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct ApiKey {
    pub id: Uuid,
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
    /// Which cache controls this key's requests may use. `null` allows them all.
    pub allowed_cache_controls: Option<Vec<String>>,
    /// Whether its requests keep what was asked and answered: `default`, `on` or `off`.
    pub store_bodies: String,
    /// Model a client names, and the model it gets.
    #[schemars(with = "std::collections::BTreeMap<String, String>")]
    pub aliases: Value,
    pub metadata: Value,
    pub blocked: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub rotation_interval_secs: Option<i64>,
    pub rotation_grace_secs: Option<i64>,
    pub next_rotation_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub rotation_count: i32,
    pub previous_valid_until: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Everything authentication needs about a key, in one row.
#[derive(Debug, Clone, Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct KeyAuthRow {
    pub id: Uuid,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub models: Vec<String>,
    pub scopes: Vec<String>,
    pub allowed_ips: Vec<String>,
    pub enforced_params: Vec<String>,
    #[serde(default)]
    pub allowed_cache_controls: Option<Vec<String>>,
    /// The key's and its team's `store_bodies`.
    #[serde(default)]
    pub store_bodies: Option<String>,
    #[serde(default)]
    pub team_store_bodies: Option<String>,
    pub aliases: Value,
    pub user_models: Option<Vec<String>>,
    /// Names of the models the key's team brought itself.
    pub team_model_names: Option<Vec<String>>,
    /// Set when the presented secret is the previous one, still valid during a rotation grace period.
    pub grace_until: Option<DateTime<Utc>>,
    pub blocked: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub user_blocked: Option<bool>,
    pub team_blocked: Option<bool>,
    pub team_models: Option<Vec<String>>,
    pub project_blocked: Option<bool>,
    pub project_models: Option<Vec<String>>,
    pub org_blocked: Option<bool>,
    pub org_models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct AuditEntry {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub actor_type: String,
    pub actor_id: String,
    pub action: String,
    pub object_type: String,
    pub object_id: String,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub request_id: Option<String>,
}

/// Members of a provider's group hold a role at a scope, and may belong to the scope's team.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct GroupBinding {
    pub id: Uuid,
    /// The issuer the group comes from; `null` for any configured provider.
    pub provider: Option<String>,
    pub group_name: String,
    pub role_id: Option<String>,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub team_member: bool,
    pub created_at: DateTime<Utc>,
}

/// A verified token from `issuer` with this `subject` acts as the key.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct JwtKeyMapping {
    pub id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub key_id: Uuid,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// A single sign-on provider configured at runtime. The client secret never leaves the store.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct SsoProvider {
    pub id: String,
    pub issuer: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub identity: Value,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A command-line sign-in as the browser sees it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CliLogin {
    pub user_code: String,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub approved_at: Option<DateTime<Utc>>,
    pub consumed_at: Option<DateTime<Utc>>,
    pub last_poll_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
}

/// A model a team brings with its own credentials. The credentials never leave the store in the clear.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct TeamModel {
    pub id: Uuid,
    pub team_id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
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
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A discount or margin an operator set while running, for a provider or `*` (every other one).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct PriceAdjustment {
    pub provider: String,
    /// The fraction taken off, 0 to 1.
    #[schemars(with = "Option<String>")]
    pub discount: Option<rust_decimal::Decimal>,
    /// The fraction added after any discount.
    #[schemars(with = "Option<String>")]
    pub margin: Option<rust_decimal::Decimal>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Prices an operator set for a provider's model, between releases.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct PriceOverride {
    pub provider: String,
    pub model: String,
    /// Field name to price, as decimal strings.
    pub prices: Value,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
