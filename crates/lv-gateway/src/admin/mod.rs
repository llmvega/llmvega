//! The management API, `/admin/v1` (ARCHITECTURE.md §6, §6a).
//!
//! A principal is either the master key or a user acting through a virtual key with the
//! `admin` (or read-only `admin:read`) scope. Users hold permissions through role bindings at
//! instance, organization, team or project scope; a binding covers its scope and everything
//! beneath it. Resources outside a principal's view answer 404 so their existence is not
//! revealed; visible resources the principal may not change answer 403.

mod access;
mod alerts;
mod audit;
pub(crate) mod branding;
mod budgets;
mod cache;
mod guardrails;
mod health;
pub(crate) mod hub;
mod idempotency;
mod identity;
mod keys;
mod logs;
pub(crate) mod mcp;
mod models;
mod policies;
mod pricing;
pub(crate) mod prompts;
mod rate_limits;
mod reporting;
pub(crate) mod router;
pub(crate) mod search_tools;
mod settings;
mod spec;
mod stored_models;
mod tenancy;
pub(crate) mod vector_stores;

use std::sync::Arc;

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{FromRequestParts, Request},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use lv_store::{Actor, Grant, Page, Store, StoreError, Visibility};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, AuthContext};

pub use spec::openapi;

pub(crate) fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/v1/openapi.json", get(spec::serve))
        .route("/admin/v1/invitations", get(access::list_invitations).post(access::create_invitation))
        .route("/admin/v1/invitations/{id}", get(access::get_invitation).delete(access::revoke_invitation))
        .route("/admin/v1/access_groups", get(access::list_groups).post(access::create_group))
        .route(
            "/admin/v1/access_groups/{id}",
            get(access::get_group).patch(access::update_group).delete(access::delete_group),
        )
        .route("/admin/v1/users/{id}/password_resets", post(access::issue_password_reset))
        .route("/admin/v1/keys/names", get(keys::key_names))
        .route("/admin/v1/budgets", get(budgets::list_budgets).post(budgets::create_budget))
        .route(
            "/admin/v1/budgets/{id}",
            get(budgets::get_budget).patch(budgets::update_budget).delete(budgets::delete_budget),
        )
        .route("/admin/v1/budgets/{id}/assignments", get(budgets::list_assignments).post(budgets::assign))
        .route("/admin/v1/budget_assignments", get(budgets::assignments_of))
        .route("/admin/v1/budget_assignments/{id}", axum::routing::delete(budgets::unassign))
        .route("/admin/v1/budget_assignments/{id}/reset", post(budgets::reset))
        .route("/admin/v1/rate_limits", get(rate_limits::list).post(rate_limits::create))
        .route(
            "/admin/v1/rate_limits/{id}",
            get(rate_limits::get).patch(rate_limits::update).delete(rate_limits::delete),
        )
        .route("/admin/v1/rate_limits/{id}/usage", get(rate_limits::usage))
        .route("/admin/v1/usage:query", post(reporting::query_usage))
        .route("/admin/v1/requests", get(reporting::list_requests))
        .route("/admin/v1/requests:erase", post(reporting::erase_requests))
        .route("/admin/v1/requests/{id}", get(reporting::get_request))
        .route("/admin/v1/sessions/{id}", get(reporting::get_session))
        .route("/admin/v1/errors", get(reporting::list_errors))
        .route("/admin/v1/metrics/models", get(reporting::model_metrics))
        .route("/admin/v1/metrics/cache", get(reporting::cache_metrics))
        .route("/admin/v1/cache/settings", get(cache::settings).put(cache::put_settings).delete(cache::delete_settings))
        .route("/admin/v1/cache/settings/test", post(cache::test))
        .route("/admin/v1/cache/ping", get(cache::ping))
        .route("/admin/v1/cache/redis/info", get(cache::redis_info))
        .route("/admin/v1/cache/delete", post(cache::delete))
        .route("/admin/v1/cache/flushall", post(cache::flush_all))
        .route("/admin/v1/guardrails", get(guardrails::list).post(guardrails::create))
        .route("/admin/v1/guardrails/catalog", get(guardrails::catalog))
        .route("/admin/v1/guardrails/{id}", get(guardrails::get).put(guardrails::replace).delete(guardrails::delete))
        .route("/admin/v1/guardrails/{id}/test", post(guardrails::test))
        .route("/admin/v1/guardrail_attachments", get(guardrails::list_attachments).post(guardrails::attach))
        .route("/admin/v1/guardrail_attachments/{id}", axum::routing::delete(guardrails::detach))
        .route("/admin/v1/guardrail_submissions", get(guardrails::list_submissions).post(guardrails::submit))
        .route("/admin/v1/guardrail_submissions/{id}", get(guardrails::get_submission).delete(guardrails::withdraw))
        .route("/admin/v1/guardrail_submissions/{id}/approve", post(guardrails::approve))
        .route("/admin/v1/guardrail_submissions/{id}/decline", post(guardrails::decline))
        .route("/admin/v1/config", get(settings::config))
        .route(
            "/admin/v1/branding",
            get(branding::get_branding).put(branding::put_branding).delete(branding::delete_branding),
        )
        .route("/admin/v1/mcp_servers", get(mcp::list).post(mcp::create))
        .route("/admin/v1/mcp_servers/{id}", get(mcp::get).put(mcp::replace).delete(mcp::delete))
        .route("/admin/v1/mcp_servers/{id}/tools", get(mcp::tools))
        .route("/admin/v1/mcp_servers/{id}/tools/call", post(mcp::try_tool))
        .route("/admin/v1/search_tools", get(search_tools::list).post(search_tools::create))
        .route(
            "/admin/v1/search_tools/{id}",
            get(search_tools::get).put(search_tools::replace).delete(search_tools::delete),
        )
        .route("/admin/v1/search_tools/{id}/search", post(search_tools::try_search))
        .route("/admin/v1/vector_stores", get(vector_stores::list))
        .route(
            "/admin/v1/vector_stores/{id}",
            get(vector_stores::get).patch(vector_stores::rename).delete(vector_stores::delete),
        )
        .route("/admin/v1/vector_stores/{id}/files", get(vector_stores::files))
        .route("/admin/v1/vector_stores/{id}/search", post(vector_stores::search))
        .route("/admin/v1/object_permissions", get(mcp::list_grants).post(mcp::grant))
        .route("/admin/v1/object_permissions/{id}", axum::routing::delete(mcp::revoke))
        .route("/admin/v1/prompts", get(prompts::list).post(prompts::create))
        .route("/admin/v1/prompts/{id}", get(prompts::get).patch(prompts::describe).delete(prompts::delete))
        .route("/admin/v1/prompts/{id}/versions", get(prompts::versions).post(prompts::add_version))
        .route("/admin/v1/prompts/{id}/versions/{version}", get(prompts::get_version))
        .route("/admin/v1/prompts/{id}/live", post(prompts::set_live))
        .route("/admin/v1/prompts/{id}/render", post(prompts::render))
        .route("/admin/v1/model_hub", get(hub::hub))
        .route("/admin/v1/debug/transform", post(hub::preview))
        .route("/admin/v1/email/test", post(settings::test_email))
        .route("/admin/v1/alert_rules", get(alerts::list).post(alerts::create))
        .route("/admin/v1/alert_rules/{id}", get(alerts::get).put(alerts::replace).delete(alerts::delete))
        .route("/admin/v1/alert_rules/{id}/test", post(alerts::test))
        .route("/admin/v1/alerts", get(alerts::history))
        .route("/admin/v1/log_destinations", get(logs::list).post(logs::create))
        .route("/admin/v1/log_destinations/{id}", get(logs::get).put(logs::replace).delete(logs::delete))
        .route("/admin/v1/log_destinations/{id}/test", post(logs::test))
        .route("/admin/v1/log_exclusions", get(logs::list_exclusions))
        .route("/admin/v1/log_exclusions/{kind}/{id}", axum::routing::put(logs::exclude).delete(logs::include))
        .route("/admin/v1/keys/{id}/log_destinations", get(logs::for_key))
        .route("/admin/v1/keys/{id}/log_destinations/test", post(logs::test_for_key))
        .route("/admin/v1/cache/policies", get(cache::list_policies))
        .route(
            "/admin/v1/cache/policies/{scope_type}/{scope_id}",
            get(cache::get_policy).put(cache::put_policy).delete(cache::delete_policy),
        )
        .route("/admin/v1/metrics/models/slow", get(reporting::slow_requests))
        .route("/admin/v1/tags", get(reporting::list_tags).post(reporting::create_tag))
        .route(
            "/admin/v1/tags/{id}",
            get(reporting::get_tag).patch(reporting::update_tag).delete(reporting::delete_tag),
        )
        .route("/admin/v1/exports", post(reporting::create_export))
        .route("/admin/v1/exports/{id}", get(reporting::get_export))
        .route("/admin/v1/exports/{id}/download", get(reporting::download_export))
        .route("/admin/v1/pricing", get(pricing::summary))
        .route("/admin/v1/pricing/lookup", get(pricing::lookup))
        .route("/admin/v1/pricing/calculate", post(pricing::calculate))
        .route(
            "/admin/v1/pricing/adjustments",
            get(pricing::list_adjustments).put(pricing::set_adjustment).delete(pricing::delete_adjustment),
        )
        .route(
            "/admin/v1/pricing/overrides",
            get(pricing::list_overrides).put(pricing::set_override).delete(pricing::delete_override),
        )
        .route("/admin/v1/models", get(models::list_models))
        .route("/admin/v1/providers", get(stored_models::list_providers))
        .route("/admin/v1/credentials", get(stored_models::list_credentials).post(stored_models::create_credential))
        .route(
            "/admin/v1/credentials/{id}",
            get(stored_models::get_credential)
                .patch(stored_models::update_credential)
                .delete(stored_models::delete_credential),
        )
        .route(
            "/admin/v1/stored_models",
            get(stored_models::list_stored_models).post(stored_models::create_stored_model),
        )
        .route("/admin/v1/stored_models:test", post(stored_models::test_new_model))
        .route(
            "/admin/v1/model_group_settings",
            get(stored_models::list_group_settings)
                .put(stored_models::set_group_settings)
                .delete(stored_models::delete_group_settings),
        )
        // `POST /admin/v1/stored_models/{id}:block|:unblock|:test` share the `{id}` segment.
        .route(
            "/admin/v1/stored_models/{id}",
            get(stored_models::get_stored_model)
                .patch(stored_models::update_stored_model)
                .delete(stored_models::delete_stored_model)
                .post(stored_models::stored_model_action),
        )
        .route("/admin/v1/model_access_groups", get(models::list_config_groups))
        .route("/admin/v1/teams/available", get(tenancy::available_teams))
        .route("/admin/v1/teams/{id}/members:join", post(tenancy::join_team))
        .route("/admin/v1/teams/{id}/models", get(models::list_team_models).post(models::create_team_model))
        .route(
            "/admin/v1/teams/{id}/models/{model_id}",
            get(models::get_team_model).patch(models::update_team_model).delete(models::delete_team_model),
        )
        .route("/admin/v1/group_bindings", get(identity::list_group_bindings).post(identity::create_group_binding))
        .route("/admin/v1/group_bindings/{id}", axum::routing::delete(identity::delete_group_binding))
        .route("/admin/v1/jwt_key_mappings", get(identity::list_jwt_mappings).post(identity::create_jwt_mapping))
        .route("/admin/v1/jwt_key_mappings/{id}", axum::routing::delete(identity::delete_jwt_mapping))
        .route("/admin/v1/sso_providers", get(identity::list_sso_providers).post(identity::create_sso_provider))
        .route(
            "/admin/v1/sso_providers/{id}",
            get(identity::get_sso_provider).patch(identity::update_sso_provider).delete(identity::delete_sso_provider),
        )
        .route("/admin/v1/audit/{id}", get(audit::get_audit))
        .route("/admin/v1/keys:batchUpdate", post(keys::batch_update))
        .route("/admin/v1/users:batchCreate", post(tenancy::batch_create_users))
        .route("/admin/v1/teams/{id}/members:batchAdd", post(tenancy::batch_add_team_members))
        .route("/admin/v1/me", get(tenancy::me))
        .route("/admin/v1/permissions", get(tenancy::list_permissions))
        .route("/admin/v1/roles", get(tenancy::list_roles).post(tenancy::create_role))
        .route("/admin/v1/roles/{id}", axum::routing::patch(tenancy::update_role).delete(tenancy::delete_role))
        .route("/admin/v1/customers", get(tenancy::list_customers).post(tenancy::create_customer))
        .route(
            "/admin/v1/customers/{id}",
            get(tenancy::get_customer).patch(tenancy::update_customer).delete(tenancy::delete_customer),
        )
        .route("/admin/v1/role_bindings", get(tenancy::list_bindings).post(tenancy::create_binding))
        .route("/admin/v1/role_bindings/{id}", axum::routing::delete(tenancy::delete_binding))
        .route("/admin/v1/organizations", get(tenancy::list_orgs).post(tenancy::create_org))
        .route(
            "/admin/v1/organizations/{id}",
            get(tenancy::get_org).patch(tenancy::update_org).delete(tenancy::delete_org),
        )
        .route("/admin/v1/organizations/{id}/members", get(tenancy::org_members).post(tenancy::add_org_member))
        .route("/admin/v1/organizations/{id}/members/{user_id}", axum::routing::delete(tenancy::remove_org_member))
        .route("/admin/v1/teams", get(tenancy::list_teams).post(tenancy::create_team))
        .route("/admin/v1/teams/{id}", get(tenancy::get_team).patch(tenancy::update_team).delete(tenancy::delete_team))
        .route("/admin/v1/teams/{id}/members", get(tenancy::team_members).post(tenancy::add_team_member))
        .route("/admin/v1/teams/{id}/members/{user_id}", axum::routing::delete(tenancy::remove_team_member))
        .route("/admin/v1/projects", get(tenancy::list_projects).post(tenancy::create_project))
        .route(
            "/admin/v1/projects/{id}",
            get(tenancy::get_project).patch(tenancy::update_project).delete(tenancy::delete_project),
        )
        .route("/admin/v1/users", get(tenancy::list_users).post(tenancy::create_user))
        .route("/admin/v1/users/{id}", get(tenancy::get_user).patch(tenancy::update_user).delete(tenancy::delete_user))
        .route("/admin/v1/users/{id}/memberships", get(tenancy::user_memberships))
        .route("/admin/v1/keys", get(keys::list_keys).post(keys::create_key))
        // `POST /admin/v1/keys/{id}:rotate|:block|:unblock` share the `{id}` segment.
        .route(
            "/admin/v1/keys/{id}",
            get(keys::get_key).patch(keys::update_key).delete(keys::delete_key).post(keys::key_action),
        )
        .route("/admin/v1/audit", get(audit::list_audit))
        .route("/admin/v1/status", get(health::instance_status))
        .route(
            "/admin/v1/router/settings",
            get(router::settings).put(router::put_settings).delete(router::delete_settings),
        )
        .route("/admin/v1/metrics/guardrails", get(reporting::guardrail_metrics))
        .route("/admin/v1/policies", get(policies::list).post(policies::create))
        .route("/admin/v1/policies:resolve", post(policies::resolve))
        .route("/admin/v1/policies/{id}", get(policies::get).patch(policies::update).delete(policies::delete))
        .route("/admin/v1/policies/{id}/versions", get(policies::versions).post(policies::add_version))
        .route("/admin/v1/policies/{id}/versions/{version}", get(policies::version))
        .route("/admin/v1/policies/{id}/live_version", axum::routing::put(policies::publish))
        .route("/admin/v1/policies/{id}/compare", get(policies::compare))
        .route("/admin/v1/policies/{id}/impact", get(policies::impact))
        .route("/admin/v1/policy_attachments", get(policies::list_attachments).post(policies::attach))
        .route("/admin/v1/policy_attachments/{id}", axum::routing::delete(policies::detach))
        .route("/admin/v1/deployments/health", get(health::deployments_health))
        .route("/admin/v1/deployments/health/history", get(health::health_history))
        .route("/admin/v1/instances", get(health::list_instances))
        // `POST /admin/v1/instances/{id}:drain|:resume` share the `{id}` segment.
        .route("/admin/v1/instances/{id}", post(health::instance_action))
        .route("/admin/v1/deployments/health:check", post(health::run_health_checks))
        .route_layer(middleware::from_fn_with_state(state, idempotency::layer))
        .route_layer(middleware::from_fn(problems_only))
}

// ---------------------------------------------------------------------------------------------
// Errors (RFC 9457 problem details)
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct Problem {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl Problem {
    pub fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self { status, code, detail: detail.into() }
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "the resource does not exist or is not visible to you")
    }

    pub fn forbidden(what: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "permission_denied", format!("you do not have permission to {what}"))
    }

    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "error", "the request failed")
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", detail)
    }

    /// What went wrong, for a person to read.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl From<StoreError> for Problem {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => Problem::not_found(),
            StoreError::Conflict(m) => Problem::new(StatusCode::CONFLICT, "conflict", m),
            StoreError::Invalid(m) => Problem::invalid(m),
            StoreError::Stale => Problem::new(
                StatusCode::PRECONDITION_FAILED,
                "precondition_failed",
                "the resource has changed since it was read; fetch it again",
            ),
            StoreError::Db(e) => {
                tracing::error!(error = %e, "database error");
                Problem::new(StatusCode::SERVICE_UNAVAILABLE, "database_unavailable", "the database is unavailable")
            }
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let title = self.status.canonical_reason().unwrap_or("Error");
        let body = json!({
            "type": format!("https://llmvega.com/problems/{}", self.code),
            "title": title,
            "status": self.status.as_u16(),
            "code": self.code,
            "detail": self.detail,
        });
        let mut resp = (self.status, Json(body)).into_response();
        resp.headers_mut().insert(header::CONTENT_TYPE, "application/problem+json".parse().unwrap());
        resp
    }
}

/// Rejections from extractors and the router (bad JSON, a malformed id, a wrong method) arrive
/// as plain text; this gives every error from the management API the same shape.
pub(crate) async fn problems_only(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    let status = resp.status();
    let is_problem = resp.headers().get(header::CONTENT_TYPE).is_some_and(|v| v == "application/problem+json");
    if !(status.is_client_error() || status.is_server_error()) || is_problem {
        return resp;
    }
    let code = match status {
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY | StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            "invalid_request"
        }
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::PAYLOAD_TOO_LARGE => "too_large",
        _ => "error",
    };
    let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap_or_default();
    let detail = match String::from_utf8_lossy(&body).trim() {
        "" => status.canonical_reason().unwrap_or("Error").to_string(),
        text => text.to_string(),
    };
    Problem::new(status, code, detail).into_response()
}

pub(crate) type ApiResult = Result<Response, Problem>;

pub(crate) fn ok(v: impl serde::Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

pub(crate) fn created(v: impl serde::Serialize) -> ApiResult {
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

/// A resource with a version, exposed as its `ETag`.
pub(crate) trait Versioned: serde::Serialize {
    fn version(&self) -> DateTime<Utc>;
}

macro_rules! versioned {
    ($($t:ty),*) => {$(
        impl Versioned for $t {
            fn version(&self) -> DateTime<Utc> {
                self.updated_at
            }
        }
    )*};
}
versioned!(
    lv_store::Organization,
    lv_store::Team,
    lv_store::Project,
    lv_store::User,
    lv_store::Customer,
    lv_store::ApiKey,
    lv_store::Role,
    lv_store::TeamModel,
    lv_store::Budget,
    lv_store::RateLimit,
    lv_store::Tag,
    lv_store::SsoProvider
);

pub(crate) fn etag(version: DateTime<Utc>) -> String {
    format!("\"{}\"", version.timestamp_micros())
}

fn with_etag(mut resp: Response, version: DateTime<Utc>) -> Response {
    if let Ok(v) = etag(version).parse() {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

/// `200` with the resource's `ETag`.
pub(crate) fn tagged(v: &impl Versioned) -> ApiResult {
    Ok(with_etag(Json(v).into_response(), v.version()))
}

/// `201` with the resource's `ETag`.
pub(crate) fn created_tagged(v: &impl Versioned) -> ApiResult {
    Ok(with_etag((StatusCode::CREATED, Json(v)).into_response(), v.version()))
}

/// A body versioned by something else in it (a key's response also carries its secret).
pub(crate) fn body_tagged(status: StatusCode, v: impl serde::Serialize, version: DateTime<Utc>) -> ApiResult {
    Ok(with_etag((status, Json(v)).into_response(), version))
}

/// `If-Match`: `None` for no condition or `*` (the row exists, or the store answers 404). A value
/// that is not one of our versions can never match, so it stays as an empty list.
fn parse_if_match(headers: &HeaderMap) -> Option<Vec<i64>> {
    let values: Vec<&str> = headers.get_all(header::IF_MATCH).iter().filter_map(|v| v.to_str().ok()).collect();
    if values.is_empty() || values.iter().any(|v| v.trim() == "*") {
        return None;
    }
    Some(
        values
            .iter()
            .flat_map(|v| v.split(','))
            .filter_map(|v| v.trim().strip_prefix('"')?.strip_suffix('"')?.parse().ok())
            .collect(),
    )
}

pub(crate) fn no_content() -> ApiResult {
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------------------------------------------------------------------------------------------
// Principals and authorization
// ---------------------------------------------------------------------------------------------

/// Where a resource lives, for permission checks.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Res {
    Instance,
    Org(Uuid),
    Team { org: Option<Uuid>, team: Uuid },
    Project { org: Option<Uuid>, team: Uuid, project: Uuid },
}

pub(crate) struct Principal {
    pub auth: Arc<AuthContext>,
    grants: Vec<Grant>,
    pub request_id: String,
    if_match: Option<Vec<i64>>,
    if_none_match: Option<String>,
    /// The store, limited to this principal's tenants by row-level security.
    db: Option<Store>,
}

impl Principal {
    pub fn is_root(&self) -> bool {
        self.auth.is_master
    }

    pub fn user_id(&self) -> Option<Uuid> {
        self.auth.user_id
    }

    pub fn key_id(&self) -> Option<Uuid> {
        self.auth.key_id
    }

    pub fn actor(&self) -> Actor {
        match (self.auth.is_master, self.auth.user_id) {
            (true, _) => Actor {
                kind: "master_key",
                id: "master".into(),
                request_id: Some(self.request_id.clone()),
                if_match: self.if_match.clone(),
            },
            (false, Some(u)) => Actor {
                kind: "user",
                id: u.to_string(),
                request_id: Some(self.request_id.clone()),
                if_match: self.if_match.clone(),
            },
            (false, None) => Actor {
                kind: "key",
                id: self.auth.key_id.map(|k| k.to_string()).unwrap_or_default(),
                request_id: Some(self.request_id.clone()),
                if_match: self.if_match.clone(),
            },
        }
    }

    /// Whether the key in use may exercise `perm` at all, whatever its user's roles grant.
    pub fn key_allows(&self, perm: &str) -> bool {
        self.is_root()
            || self.auth.scopes.iter().any(|s| {
                s == "admin" || (s == "admin:read" && perm.ends_with(":read")) || s.strip_prefix("admin:") == Some(perm)
            })
    }

    fn perm_matches(&self, granted: &[String], perm: &str) -> bool {
        self.key_allows(perm) && granted.iter().any(|g| g == "*" || g == perm)
    }

    /// Whether the principal holds `perm` on `res`.
    pub fn has(&self, perm: &str, res: Res) -> bool {
        if self.is_root() {
            return true;
        }
        self.grants.iter().filter(|g| self.perm_matches(&g.permissions, perm)).any(|g| {
            match (g.scope_type.as_str(), g.scope_id, res) {
                ("instance", _, _) => true,
                ("organization", Some(o), Res::Org(r)) => o == r,
                ("organization", Some(o), Res::Team { org, .. } | Res::Project { org, .. }) => org == Some(o),
                ("team", Some(t), Res::Team { team, .. } | Res::Project { team, .. }) => t == team,
                ("project", Some(p), Res::Project { project, .. }) => p == project,
                _ => false,
            }
        })
    }

    /// Requires `perm` on `res`; answers 404 when the principal cannot even read the resource
    /// (the instance itself is never hidden).
    pub fn require(&self, perm: &str, read_perm: &str, res: Res) -> Result<(), Problem> {
        if self.has(perm, res) {
            Ok(())
        } else if self.has(read_perm, res) || matches!(res, Res::Instance) {
            Err(Problem::forbidden(&format!("perform this action ({perm})")))
        } else {
            Err(Problem::not_found())
        }
    }

    /// Scopes in which the principal holds `perm`, for list queries.
    pub fn visibility(&self, perm: &str) -> Visibility {
        // People can always see their own records, unless the key in use excludes this resource.
        let user_id = self.user_id().filter(|_| self.key_allows(perm));
        let mut v = Visibility { all: self.is_root(), user_id, ..Default::default() };
        for g in self.grants.iter().filter(|g| self.perm_matches(&g.permissions, perm)) {
            match (g.scope_type.as_str(), g.scope_id) {
                ("instance", _) => v.all = true,
                ("organization", Some(id)) => v.org_ids.push(id),
                ("team", Some(id)) => v.team_ids.push(id),
                ("project", Some(id)) => v.project_ids.push(id),
                _ => {}
            }
        }
        v
    }

    pub fn db(&self) -> Result<&Store, Problem> {
        self.db.as_ref().ok_or_else(no_database)
    }

    /// `200` with the resource's `ETag`, or `304` if the client already has this version.
    pub fn read(&self, v: &impl Versioned) -> ApiResult {
        let current = etag(v.version());
        if let Some(have) = &self.if_none_match
            && (have.trim() == "*" || have.split(',').any(|h| h.trim() == current))
        {
            return Ok(with_etag(StatusCode::NOT_MODIFIED.into_response(), v.version()));
        }
        tagged(v)
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }
}

impl FromRequestParts<Arc<AppState>> for Principal {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, Problem> {
        let auth = parts
            .extensions
            .get::<Arc<AuthContext>>()
            .cloned()
            .ok_or_else(|| Problem::new(StatusCode::UNAUTHORIZED, "unauthenticated", "missing credentials"))?;
        principal(state, auth, &parts.headers).await
    }
}

/// The organization and team an audit row is filed under.
pub(crate) fn audit_scope(res: Res) -> (Option<Uuid>, Option<Uuid>) {
    match res {
        Res::Instance => (None, None),
        Res::Org(o) => (Some(o), None),
        Res::Team { org, team } | Res::Project { org, team, .. } => (org, Some(team)),
    }
}

/// Trims and checks a display name.
pub(crate) fn valid_name(name: &str) -> Result<String, Problem> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 200 {
        return Err(Problem::invalid("`name` must be 1 to 200 characters"));
    }
    Ok(n.to_string())
}

fn no_database() -> Problem {
    Problem::new(
        StatusCode::NOT_IMPLEMENTED,
        "no_database",
        "the management API needs a database (configure `database`)",
    )
}

/// Resolves the admin principal for a request.
pub(crate) async fn principal(
    state: &AppState,
    auth: Arc<AuthContext>,
    headers: &HeaderMap,
) -> Result<Principal, Problem> {
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    let if_match = parse_if_match(headers);
    let if_none_match = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(String::from);
    if auth.is_master {
        return Ok(Principal { auth, grants: vec![], request_id, if_match, if_none_match, db: state.store.clone() });
    }
    if !auth.scopes.iter().any(|s| s == "admin" || s.starts_with("admin:")) {
        return Err(Problem::new(StatusCode::FORBIDDEN, "permission_denied", "this key has no admin scope"));
    }
    let Some(user) = auth.user_id else {
        return Err(Problem::new(StatusCode::FORBIDDEN, "permission_denied", "admin keys must belong to a user"));
    };
    let system = state.store.as_ref().ok_or_else(no_database)?;
    let mut grants = system.grants_for_user(user).await?;
    if !auth.mapped_grants.is_empty() {
        let roles = system.list_roles().await?;
        grants.extend(auth.mapped_grants.iter().filter_map(|m| {
            let role = roles.iter().find(|r| r.id == m.role_id)?;
            Some(Grant {
                role_id: m.role_id.clone(),
                permissions: role.permissions.clone(),
                scope_type: m.scope_type.clone(),
                scope_id: m.scope_id,
            })
        }));
    }
    let db = system.scoped(system.scope_for(user, &grants).await?);
    Ok(Principal { auth, grants, request_id, if_match, if_none_match, db: Some(db) })
}

// ---------------------------------------------------------------------------------------------
// Shared request helpers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct PageQuery {
    pub limit: Option<i64>,
    pub cursor: Option<Uuid>,
}

impl PageQuery {
    pub fn page(&self) -> Page {
        Page::new(self.cursor, self.limit)
    }
}

pub(crate) fn paged<T: serde::Serialize>(p: lv_store::Paged<T>) -> ApiResult {
    ok(json!({"data": p.data, "next_cursor": p.next_cursor, "has_more": p.next_cursor.is_some()}))
}

/// The most items one batch request may carry.
pub(crate) const MAX_BATCH: usize = 100;

/// Runs one outcome per item and reports each: a batch does not stop at the first failure, and
/// items that succeeded stay done. Answers `200`; the caller reads each item's `status`.
pub(crate) fn batch_response(outcomes: Vec<Result<Value, Problem>>) -> ApiResult {
    let succeeded = outcomes.iter().filter(|o| o.is_ok()).count();
    let failed = outcomes.len() - succeeded;
    let results: Vec<Value> = outcomes
        .into_iter()
        .enumerate()
        .map(|(index, outcome)| match outcome {
            Ok(data) => json!({"index": index, "status": 200, "data": data}),
            Err(p) => json!({"index": index, "status": p.status.as_u16(), "code": p.code, "detail": p.detail}),
        })
        .collect();
    ok(json!({"results": results, "succeeded": succeeded, "failed": failed}))
}

pub(crate) fn check_batch_size(len: usize) -> Result<(), Problem> {
    if len == 0 || len > MAX_BATCH {
        return Err(Problem::invalid(format!("a batch holds 1 to {MAX_BATCH} items")));
    }
    Ok(())
}

/// Reads a duration such as `30s`, `90m`, `12h`, `30d` or `2w`, in seconds. Months and years are not
/// offered, because they have no fixed length.
pub(crate) fn parse_duration(text: &str, field: &str) -> Result<i64, Problem> {
    let invalid =
        || Problem::invalid(format!("`{field}` must be a positive number and a unit: s, m, h, d or w, as in `30d`"));
    let text = text.trim();
    let split = text.len().checked_sub(1).filter(|at| text.is_char_boundary(*at)).ok_or_else(invalid)?;
    let (number, unit) = text.split_at(split);
    let number: i64 = number.parse().map_err(|_| invalid())?;
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        _ => return Err(invalid()),
    };
    match number.checked_mul(unit) {
        Some(secs) if secs > 0 => Ok(secs),
        _ => Err(invalid()),
    }
}

pub(crate) fn valid_email(email: &str) -> Result<String, Problem> {
    let email = email.trim();
    if email.len() > 320 || !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
        return Err(Problem::invalid("`email` is not a valid address"));
    }
    Ok(email.to_string())
}

/// Checks a model list against its parents' lists, with access groups expanded on both sides. A
/// reference must name a group this caller can see, and all of that group's models must fit.
pub(crate) async fn validate_models(
    s: &Store,
    requested: &[String],
    parents: &[(&str, &[String])],
) -> Result<(), Problem> {
    let mut names = Vec::with_capacity(requested.len());
    for m in requested {
        match m.strip_prefix("group:") {
            Some(reference) => {
                let unknown = || Problem::invalid(format!("unknown access group `{m}`"));
                if let Some(models) = s.model_groups().get(reference) {
                    names.extend(models.iter().cloned());
                } else {
                    let id: Uuid = reference.parse().map_err(|_| unknown())?;
                    names.extend(s.get_access_group(id).await.map_err(|_| unknown())?.models);
                }
            }
            None => names.push(m.clone()),
        }
    }
    let mut expanded = Vec::with_capacity(parents.len());
    for (what, list) in parents {
        expanded.push((*what, s.expand_model_list(list).await?));
    }
    let views: Vec<(&str, &[String])> = expanded.iter().map(|(w, l)| (*w, l.as_slice())).collect();
    models_within(&names, &views)
}

/// Checks that every model in `requested` is allowed by each non-empty parent allow-list.
pub(crate) fn models_within(requested: &[String], parents: &[(&str, &[String])]) -> Result<(), Problem> {
    for (what, allowed) in parents.iter().filter(|(_, a)| !a.is_empty()) {
        for m in requested {
            if !allowed.iter().any(|a| crate::auth::model_matches(a, m)) {
                return Err(Problem::invalid(format!("model `{m}` is not allowed by the {what}")));
            }
        }
    }
    Ok(())
}

pub(crate) fn metadata_or_empty(v: Option<Value>) -> Result<Value, Problem> {
    match v {
        None => Ok(json!({})),
        Some(Value::Object(o)) => Ok(Value::Object(o)),
        Some(_) => Err(Problem::invalid("`metadata` must be an object")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(perms: &[&str], scope: &str, id: Option<Uuid>) -> Grant {
        Grant {
            role_id: "r".into(),
            permissions: perms.iter().map(|p| p.to_string()).collect(),
            scope_type: scope.into(),
            scope_id: id,
        }
    }

    fn user(grants: Vec<Grant>, read_only: bool) -> Principal {
        keyed(grants, if read_only { "admin:read" } else { "admin" })
    }

    fn keyed(grants: Vec<Grant>, scope: &str) -> Principal {
        let auth = AuthContext {
            is_master: false,
            user_id: Some(Uuid::now_v7()),
            scopes: vec![scope.into()],
            ..AuthContext::master()
        };
        Principal {
            auth: Arc::new(auth),
            grants,
            request_id: "r".into(),
            if_match: None,
            if_none_match: None,
            db: None,
        }
    }

    /// The application's checks would hide a principal that was handed the system store, so this
    /// goes straight to the store a principal is given.
    #[tokio::test]
    async fn principals_get_a_store_limited_to_their_tenants() {
        let Some(db) = lv_store::testing::TestDb::new().await else {
            return;
        };
        let yaml = "auth:\n  master_key: sk-master-0123456789abcdef\n  key_pepper: test-pepper-0123456789abcdef-0123456789\n\
                    model_groups:\n  - name: g\n    deployments:\n      - {provider: openai, model: m, api_key: k}\n";
        let cfg = lv_config::Config::from_yaml(yaml, &|_| None).unwrap();
        let backend = std::sync::Arc::new(lv_router::MemoryBackend::default());
        let state = AppState::build(&cfg, backend, Some(db.store.clone())).unwrap();
        let actor = Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
        let s = &db.store;
        let mine = s.create_org(&actor, "Mine", vec![], json!({})).await.unwrap();
        let other = s.create_org(&actor, "Other", vec![], json!({})).await.unwrap();
        let user = s.create_user_in(&actor, "a@x.test", None, json!({}), Some(mine.id)).await.unwrap();
        s.create_binding(&actor, user.id, "admin", "organization", Some(mine.id), (Some(mine.id), None)).await.unwrap();

        let auth = AuthContext {
            is_master: false,
            user_id: Some(user.id),
            scopes: vec!["admin".into()],
            ..AuthContext::master()
        };
        let p = principal(&state, Arc::new(auth), &HeaderMap::new()).await.unwrap();
        assert_eq!(p.db().unwrap().get_org(mine.id).await.unwrap().id, mine.id);
        assert!(matches!(p.db().unwrap().get_org(other.id).await, Err(StoreError::NotFound)));

        let root = principal(&state, Arc::new(AuthContext::master()), &HeaderMap::new()).await.unwrap();
        assert_eq!(root.db().unwrap().get_org(other.id).await.unwrap().id, other.id);
    }

    #[test]
    fn scopes_cover_their_descendants_only() {
        let (o1, o2, t1, t2, p1) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let org_admin = user(vec![grant(&["teams:write"], "organization", Some(o1))], false);
        assert!(org_admin.has("teams:write", Res::Org(o1)));
        assert!(org_admin.has("teams:write", Res::Team { org: Some(o1), team: t1 }));
        assert!(org_admin.has("teams:write", Res::Project { org: Some(o1), team: t1, project: p1 }));
        assert!(!org_admin.has("teams:write", Res::Team { org: Some(o2), team: t2 }));
        assert!(!org_admin.has("teams:write", Res::Instance));
        assert!(!org_admin.has("keys:write", Res::Org(o1)), "permission not in the role");

        let team_dev = user(vec![grant(&["keys:write", "keys:read"], "team", Some(t1))], false);
        assert!(team_dev.has("keys:write", Res::Project { org: Some(o1), team: t1, project: p1 }));
        assert!(!team_dev.has("keys:write", Res::Org(o1)), "a team grant does not reach up to the org");

        let owner = user(vec![grant(&["*"], "instance", None)], false);
        assert!(owner.has("roles:write", Res::Team { org: None, team: t2 }));
        let viewer_key = user(vec![grant(&["*"], "instance", None)], true);
        assert!(
            viewer_key.has("keys:read", Res::Instance) && !viewer_key.has("keys:write", Res::Instance),
            "admin:read keys only read"
        );
    }

    #[test]
    fn narrow_key_scopes_limit_what_the_roles_grant() {
        let owner = || vec![grant(&["*"], "instance", None)];
        let keys_only = keyed(owner(), "admin:keys:write");
        assert!(keys_only.has("keys:write", Res::Instance));
        assert!(!keys_only.has("keys:read", Res::Instance) && !keys_only.has("teams:write", Res::Instance));
        assert!(keys_only.visibility("keys:read").user_id.is_none(), "not even the holder's own keys");
        // The scope cannot exceed the role.
        let viewer = keyed(vec![grant(&["keys:read"], "instance", None)], "admin:keys:write");
        assert!(!viewer.has("keys:write", Res::Instance));
    }

    #[test]
    fn visibility_lists_scopes_with_the_permission() {
        let (o1, t1) = (Uuid::now_v7(), Uuid::now_v7());
        let p = user(
            vec![grant(&["teams:read"], "organization", Some(o1)), grant(&["keys:read"], "team", Some(t1))],
            false,
        );
        let v = p.visibility("teams:read");
        assert_eq!((v.all, v.org_ids.clone(), v.team_ids.is_empty()), (false, vec![o1], true));
        assert_eq!(p.visibility("keys:read").team_ids, vec![t1]);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s", "f").unwrap(), 30);
        assert_eq!(parse_duration("90m", "f").unwrap(), 5400);
        assert_eq!(parse_duration(" 12h ", "f").unwrap(), 43_200);
        assert_eq!(parse_duration("30d", "f").unwrap(), 2_592_000);
        assert_eq!(parse_duration("2w", "f").unwrap(), 1_209_600);
        for bad in ["", "d", "30", "30x", "-1d", "0h", "1mo", "1.5h", "9999999999999999d", "é"] {
            assert!(parse_duration(bad, "f").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn model_subsets() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(models_within(&s(&["gpt"]), &[("team", &s(&["gpt", "claude"]))]).is_ok());
        assert!(models_within(&s(&["openai/gpt-4o"]), &[("team", &s(&["openai/*"]))]).is_ok());
        assert!(models_within(&s(&["gemini"]), &[("team", &s(&["gpt"]))]).is_err());
        assert!(models_within(&s(&["anything"]), &[("team", &[])]).is_ok());
    }
}
