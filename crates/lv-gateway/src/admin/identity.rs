//! What identity providers mean here: roles and teams from their groups, tokens that act as a key,
//! and single sign-on providers added at runtime.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_config::{IdentityConfig, is_secure_url};
use lv_store::{GroupBinding, NewSsoProvider, SsoPatch};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, audit_scope, created, created_tagged, keys, no_content, ok, tagged,
    tenancy::scope_res,
};
use crate::{
    AppState,
    runtime::{self, sso_context},
};

type St = State<Arc<AppState>>;

// ---------------------------------------------------------------------------------------------
// Group bindings
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupBindingBody {
    /// The group's name in the provider's token.
    group: String,
    /// The provider's issuer. Omit for any configured provider.
    provider: Option<String>,
    /// Held for as long as the provider says the person is in the group.
    role: Option<String>,
    scope_type: String,
    scope_id: Option<Uuid>,
    /// With a team scope: members of the group belong to the team, for as long as the provider says.
    #[serde(default)]
    team_member: bool,
}

/// Issuers people can sign in from. A binding for any other would silently never apply.
fn known_providers(st: &AppState) -> Vec<String> {
    let mut known: Vec<String> = st.oidc.iter().map(|o| o.cfg.issuer.clone()).collect();
    known.extend(st.runtime_oidc.read().unwrap().values().map(|o| o.cfg.issuer.clone()));
    known.extend(st.jwt.iter().map(|j| j.issuer.clone()));
    known.extend(st.introspection.iter().map(|i| i.url.clone()));
    if st.trusted_header.is_some() {
        known.push("trusted-header".into());
    }
    known
}

pub(crate) async fn create_group_binding(State(st): St, p: Principal, Json(b): Json<GroupBindingBody>) -> ApiResult {
    let s = p.db()?;
    let res = scope_res(s, &b.scope_type, b.scope_id).await?;
    p.require("roles:write", "roles:read", res)?;
    let group = b.group.trim();
    if group.is_empty() || group.len() > 512 {
        return Err(Problem::invalid("`group` must be 1 to 512 bytes"));
    }
    if let Some(provider) = &b.provider
        && !known_providers(&st).contains(provider)
    {
        return Err(Problem::invalid(format!("`{provider}` is not a provider this gateway is configured for")));
    }
    if b.role.is_none() && !b.team_member {
        return Err(Problem::invalid("pass `role`, `team_member`, or both"));
    }
    if b.team_member && b.scope_type != "team" {
        return Err(Problem::invalid("`team_member` needs a team scope"));
    }
    if let Some(role) = &b.role {
        s.get_role(role).await.map_err(|_| Problem::invalid(format!("unknown role `{role}`")))?;
    }
    let binding = GroupBinding {
        id: Uuid::now_v7(),
        provider: b.provider,
        group_name: group.to_string(),
        role_id: b.role,
        scope_type: b.scope_type,
        scope_id: b.scope_id,
        team_member: b.team_member,
        created_at: chrono::Utc::now(),
    };
    let out = s.create_group_binding(&p.actor(), &binding, audit_scope(res)).await?;
    st.auth_cache.clear();
    created(out)
}

pub(crate) async fn list_group_bindings(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    let s = p.db()?;
    let page = s.list_group_bindings(q.page()).await?;
    let mut data = Vec::with_capacity(page.data.len());
    for binding in page.data {
        if p.is_root() || p.has("roles:read", scope_res(s, &binding.scope_type, binding.scope_id).await?) {
            data.push(binding);
        }
    }
    ok(json!({"data": data, "next_cursor": page.next_cursor, "has_more": page.next_cursor.is_some()}))
}

pub(crate) async fn delete_group_binding(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let binding = s.get_group_binding(id).await?;
    let res = scope_res(s, &binding.scope_type, binding.scope_id).await?;
    p.require("roles:write", "roles:read", res)?;
    s.delete_group_binding(&p.actor(), id, audit_scope(res)).await?;
    st.auth_cache.clear();
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Tokens that act as a key
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct JwtMappingBody {
    /// The token's subject (`auth.jwt.subject_claim`).
    subject: String,
    key_id: Uuid,
}

pub(crate) async fn create_jwt_mapping(State(st): St, p: Principal, Json(b): Json<JwtMappingBody>) -> ApiResult {
    let s = p.db()?;
    let Some(jwt) = &st.jwt else {
        return Err(Problem::invalid("this gateway does not accept tokens (`auth.jwt` is not configured)"));
    };
    let key = keys::load(s, &p, b.key_id).await?;
    keys::require_write(&p, &key, false)?;
    // A token mapped to a key with admin scopes acts with its owner's roles, so as with minting such
    // a key, only that person or the master key can arrange it.
    if key.scopes.iter().any(|scope| scope.starts_with("admin")) && !p.is_root() && key.user_id != p.user_id() {
        return Err(Problem::forbidden("map a token to another user's admin-scoped key"));
    }
    let subject = b.subject.trim();
    if subject.is_empty() || subject.len() > 512 {
        return Err(Problem::invalid("`subject` must be 1 to 512 bytes"));
    }
    let mapping = s.create_jwt_mapping(&p.actor(), &jwt.issuer, subject, &key).await?;
    st.auth_cache.clear();
    created(mapping)
}

pub(crate) async fn list_jwt_mappings(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    let s = p.db()?;
    let page = s.list_jwt_mappings(q.page()).await?;
    let mut data = Vec::with_capacity(page.data.len());
    for mapping in page.data {
        if keys::load(s, &p, mapping.key_id).await.is_ok() {
            data.push(mapping);
        }
    }
    ok(json!({"data": data, "next_cursor": page.next_cursor, "has_more": page.next_cursor.is_some()}))
}

pub(crate) async fn delete_jwt_mapping(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let mapping = s.get_jwt_mapping(id).await?;
    let key = s.get_key(mapping.key_id).await?;
    let holds = p.has("keys:write", keys::key_res(&key)) || (keys::is_own(&p, &key) && p.key_allows("keys:write"));
    if !holds {
        return Err(Problem::not_found());
    }
    s.delete_jwt_mapping(&p.actor(), id, &key).await?;
    st.auth_cache.clear();
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Single sign-on providers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SsoBody {
    /// Short name used in the sign-in URL.
    id: String,
    issuer: String,
    client_id: String,
    /// Stored encrypted, and never returned.
    client_secret: String,
    /// This gateway's `/auth/sso/<id>/callback`, as registered with the provider.
    redirect_uri: String,
    scopes: Option<Vec<String>>,
    /// As `auth.oidc[].identity` in the config file.
    identity: Option<Value>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SsoPatchBody {
    issuer: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    redirect_uri: Option<String>,
    scopes: Option<Vec<String>>,
    identity: Option<Value>,
    enabled: Option<bool>,
}

fn check_secure(field: &str, url: &str) -> Result<(), Problem> {
    if is_secure_url(url) {
        Ok(())
    } else {
        Err(Problem::invalid(format!("`{field}` must use https (plain http only to this machine)")))
    }
}

fn check_identity(identity: &Value) -> Result<(), Problem> {
    serde_json::from_value::<IdentityConfig>(identity.clone())
        .map(|_| ())
        .map_err(|e| Problem::invalid(format!("`identity` is not valid: {e}")))
}

fn seal_secret(st: &AppState, id: &str, secret: &str) -> Result<Vec<u8>, Problem> {
    let keyring = st.keyring.as_ref().ok_or_else(|| Problem::invalid("`auth.key_pepper` is not configured"))?;
    keyring.seal(&sso_context(id), secret.as_bytes()).ok_or_else(Problem::internal)
}

/// Whoever controls a provider can sign in as anyone it vouches for, so this is for instance owners.
pub(crate) async fn create_sso_provider(State(st): St, p: Principal, Json(b): Json<SsoBody>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    let good_id = !b.id.is_empty()
        && b.id.len() <= 64
        && b.id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    if !good_id {
        return Err(Problem::invalid("`id` must be 1 to 64 letters, digits, `-` or `_`"));
    }
    if st.oidc.iter().any(|o| o.cfg.id == b.id) {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "the config file already defines this id",
        ));
    }
    check_secure("issuer", &b.issuer)?;
    check_secure("redirect_uri", &b.redirect_uri)?;
    if b.client_id.is_empty() || b.client_secret.is_empty() {
        return Err(Problem::invalid("`client_id` and `client_secret` are required"));
    }
    let identity = b.identity.unwrap_or_else(|| json!({}));
    check_identity(&identity)?;
    let row = NewSsoProvider {
        client_secret: seal_secret(&st, &b.id, &b.client_secret)?,
        id: b.id,
        issuer: b.issuer,
        client_id: b.client_id,
        redirect_uri: b.redirect_uri,
        scopes: b.scopes.unwrap_or_else(|| vec!["openid".into(), "email".into(), "profile".into()]),
        identity,
        enabled: b.enabled,
    };
    let provider = p.db()?.create_sso_provider(&p.actor(), row).await?;
    runtime::refresh(&st).await;
    created_tagged(&provider)
}

pub(crate) async fn list_sso_providers(p: Principal) -> ApiResult {
    p.require("roles:read", "roles:read", Res::Instance)?;
    ok(json!({"data": p.db()?.list_sso_providers().await?}))
}

pub(crate) async fn get_sso_provider(p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("roles:read", "roles:read", Res::Instance)?;
    p.read(&p.db()?.get_sso_provider(&id).await?)
}

pub(crate) async fn update_sso_provider(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<SsoPatchBody>,
) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    if let Some(issuer) = &b.issuer {
        check_secure("issuer", issuer)?;
    }
    if let Some(uri) = &b.redirect_uri {
        check_secure("redirect_uri", uri)?;
    }
    if let Some(identity) = &b.identity {
        check_identity(identity)?;
    }
    let patch = SsoPatch {
        issuer: b.issuer,
        client_id: b.client_id,
        client_secret: b.client_secret.as_deref().map(|secret| seal_secret(&st, &id, secret)).transpose()?,
        redirect_uri: b.redirect_uri,
        scopes: b.scopes,
        identity: b.identity,
        enabled: b.enabled,
    };
    let provider = p.db()?.update_sso_provider(&p.actor(), &id, patch).await?;
    runtime::refresh(&st).await;
    tagged(&provider)
}

pub(crate) async fn delete_sso_provider(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("roles:write", "roles:read", Res::Instance)?;
    p.db()?.delete_sso_provider(&p.actor(), &id).await?;
    runtime::refresh(&st).await;
    no_content()
}
