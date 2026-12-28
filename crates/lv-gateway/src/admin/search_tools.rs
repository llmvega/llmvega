//! Search tools through the management API: added (shared, or an organization's own), changed,
//! listed with the configuration file's, and tried. Who may use one is granted through
//! `/admin/v1/object_permissions` with `object_type: search_tool`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use lv_store::{SearchTool, SearchToolValues};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, created, no_content, ok};
use crate::{
    AppState,
    search::{SearchQuery, SearchToolDef, sealed_context},
};

type St = State<Arc<AppState>>;

/// A tool as listed: one added here, or one from the configuration file (`source: file`, changed
/// there). Its key is never shown.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SearchToolView {
    /// `null` for a tool in the configuration file.
    id: Option<Uuid>,
    name: String,
    description: Option<String>,
    provider: String,
    api_base: Option<String>,
    engine_id: Option<String>,
    organization_id: Option<Uuid>,
    has_api_key: bool,
    /// Dollars a search costs.
    cost_per_query: Option<String>,
    available_to_all: bool,
    enabled: bool,
    timeout_ms: u64,
    /// `runtime` or `file`.
    source: String,
    updated_by: Option<String>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn stored_view(s: &SearchTool) -> SearchToolView {
    SearchToolView {
        id: Some(s.id),
        name: s.name.clone(),
        description: s.description.clone(),
        provider: s.provider.clone(),
        api_base: s.api_base.as_deref().map(lv_config::shown::url_shown),
        engine_id: s.engine_id.clone(),
        organization_id: s.organization_id,
        has_api_key: s.sealed.is_some(),
        cost_per_query: s.cost_per_query.map(|c| c.normalize().to_string()),
        available_to_all: s.available_to_all,
        enabled: s.enabled,
        timeout_ms: s.timeout_ms.max(0) as u64,
        source: "runtime".into(),
        updated_by: Some(s.updated_by.clone()),
        updated_at: Some(s.updated_at),
    }
}

fn file_view(d: &SearchToolDef) -> SearchToolView {
    SearchToolView {
        id: None,
        name: d.name.clone(),
        description: d.description.clone(),
        provider: d.provider.clone(),
        api_base: d.api_base.as_deref().map(lv_config::shown::url_shown),
        engine_id: d.engine_id.clone(),
        organization_id: None,
        has_api_key: d.api_key.as_ref().is_some_and(|k| !k.is_empty()),
        cost_per_query: d.cost_per_query.map(|c| c.normalize().to_string()),
        available_to_all: d.available_to_all,
        enabled: true,
        timeout_ms: d.timeout.as_millis() as u64,
        source: "file".into(),
        updated_by: None,
        updated_at: None,
    }
}

fn res_of(org: Option<Uuid>) -> Res {
    org.map_or(Res::Instance, Res::Org)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchToolBody {
    /// Letters, digits, `-` and `_`. Unique among every tool, the file's too.
    name: String,
    #[serde(default)]
    description: Option<String>,
    /// `perplexity`, `tavily`, `exa`, `brave`, `google_pse`, `serper` or `searxng`.
    provider: String,
    /// The service's key, sealed when stored. Left out on a change, the stored one is kept; `""`
    /// removes it.
    #[serde(default)]
    api_key: Option<String>,
    /// Instead of the service's own address (and required for `searxng`).
    #[serde(default)]
    api_base: Option<String>,
    /// Google's programmable search engine id (`cx`), for `google_pse`.
    #[serde(default)]
    engine_id: Option<String>,
    /// Dollars a search costs, recorded against the caller and their budgets.
    #[serde(default)]
    cost_per_query: Option<String>,
    /// The organization it belongs to; left out for a shared tool (instance administrators).
    /// Fixed once made.
    #[serde(default)]
    organization_id: Option<Uuid>,
    /// Whether every caller (within its organization, for an organization's) may use it ungranted.
    #[serde(default)]
    available_to_all: bool,
    #[serde(default = "yes")]
    enabled: bool,
    /// How long a search may take, at most 600000.
    #[serde(default = "default_timeout")]
    timeout_ms: u32,
}

fn yes() -> bool {
    true
}

fn default_timeout() -> u32 {
    30_000
}

fn problems(st: &AppState, b: &SearchToolBody, renaming_from: Option<&str>, has_key: bool) -> Vec<String> {
    let mut out = Vec::new();
    let valid_name = !b.name.is_empty()
        && b.name.len() <= 64
        && b.name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    if !valid_name {
        out.push("`name`: letters, digits, `-` and `_`, at most 64".into());
    }
    if renaming_from != Some(b.name.as_str()) && st.search_tools.iter().any(|t| t.name == b.name) {
        out.push(format!("`name`: the configuration file already has a search tool named `{}`", b.name));
    }
    // The key may be the one already stored.
    let key = match b.api_key.as_deref() {
        Some(k) => Some(k),
        None if has_key => Some("(stored)"),
        None => None,
    };
    out.extend(lv_config::search_tool_problems(
        &b.provider,
        key,
        b.api_base.as_deref(),
        b.engine_id.as_deref(),
        b.cost_per_query.as_deref(),
    ));
    if b.api_base.as_ref().is_some_and(|u| u.len() > 2048 || !lv_http::outbound::safe_url(u)) {
        out.push("`api_base` must not be the cloud metadata service".into());
    } else if b.organization_id.is_some()
        && b.api_base.as_ref().is_some_and(|u| !lv_http::outbound::tenant_url(u, &st.tenant_networks))
    {
        out.push("`api_base`: an organization's tool must be on the public internet or in `server.tenant_networks`; an instance administrator can add a shared one on another network".into());
    }
    if b.description.as_ref().is_some_and(|d| d.len() > 1000) {
        out.push("`description`: at most 1000 characters".into());
    }
    if b.api_key.as_ref().is_some_and(|k| k.len() > 4096 || k.contains(['\r', '\n'])) {
        out.push("`api_key` is not a valid key".into());
    }
    if b.timeout_ms == 0 || b.timeout_ms > 600_000 {
        out.push("`timeout_ms` is from 1 to 600000".into());
    }
    out
}

fn values(st: &AppState, id: Uuid, b: &SearchToolBody, org: Option<Uuid>) -> Result<SearchToolValues, Problem> {
    let sealed = match b.api_key.as_deref() {
        None => None,
        Some("") => Some(vec![]),
        Some(k) => {
            let keyring = st
                .keyring
                .as_ref()
                .ok_or_else(|| Problem::invalid("storing a key needs `auth.key_pepper` or `secrets`"))?;
            Some(
                keyring
                    .seal(&sealed_context(id), k.as_bytes())
                    .ok_or_else(|| Problem::invalid("cannot seal this key"))?,
            )
        }
    };
    Ok(SearchToolValues {
        id,
        name: b.name.clone(),
        description: b.description.clone().filter(|d| !d.trim().is_empty()),
        provider: b.provider.clone(),
        api_base: b.api_base.clone().filter(|u| !u.trim().is_empty()),
        engine_id: b.engine_id.clone().filter(|e| !e.trim().is_empty()),
        organization_id: org,
        sealed,
        cost_per_query: b.cost_per_query.as_deref().and_then(|c| c.trim().parse::<Decimal>().ok()),
        available_to_all: b.available_to_all,
        enabled: b.enabled,
        timeout_ms: b.timeout_ms as i32,
    })
}

/// Every tool the caller may see: the file's (to instance readers) and those added here.
pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    if !p.key_allows("search_tools:read") {
        return Err(Problem::forbidden("read search tools (search_tools:read)"));
    }
    let mut data: Vec<SearchToolView> = Vec::new();
    if p.has("search_tools:read", Res::Instance) {
        data.extend(st.search_tools.iter().map(file_view));
    }
    if let Ok(db) = p.db() {
        data.extend(db.list_search_tools().await?.iter().map(stored_view));
    }
    ok(json!({ "data": data }))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<SearchToolBody>) -> ApiResult {
    p.require("search_tools:write", "search_tools:read", res_of(b.organization_id))?;
    let problems = problems(&st, &b, None, false);
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let s = p.db()?;
    if let Some(org) = b.organization_id {
        s.get_org(org).await?;
    }
    let id = Uuid::now_v7();
    let v = values(&st, id, &b, b.organization_id)?;
    created(stored_view(&s.create_search_tool(&p.actor(), &v).await?))
}

async fn stored(p: &Principal, id: &str, write: bool) -> Result<SearchTool, Problem> {
    let id = Uuid::parse_str(id).map_err(|_| Problem::not_found())?;
    let row = p.db()?.get_search_tool(id).await?;
    let perm = if write { "search_tools:write" } else { "search_tools:read" };
    p.require(perm, "search_tools:read", res_of(row.organization_id))?;
    Ok(row)
}

pub(crate) async fn get(p: Principal, Path(id): Path<String>) -> ApiResult {
    ok(stored_view(&stored(&p, &id, false).await?))
}

pub(crate) async fn replace(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(mut b): Json<SearchToolBody>,
) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    if b.organization_id.is_some() && b.organization_id != row.organization_id {
        return Err(Problem::invalid("a tool's organization cannot change; add another"));
    }
    b.organization_id = row.organization_id;
    let problems = problems(&st, &b, Some(&row.name), row.sealed.is_some());
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let v = values(&st, row.id, &b, row.organization_id)?;
    ok(stored_view(&p.db()?.replace_search_tool(&p.actor(), row.id, &v).await?))
}

pub(crate) async fn delete(p: Principal, Path(id): Path<String>) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    p.db()?.delete_search_tool(&p.actor(), row.id).await?;
    no_content()
}

/// A tool by its name (the file's or one added here) or its id, and where it sits.
pub(crate) async fn by_name(st: &AppState, p: &Principal, name: &str, perm: &str) -> Result<SearchToolDef, Problem> {
    if let Some(d) = st.search_tools.iter().find(|d| d.name == name) {
        p.require(perm, "search_tools:read", Res::Instance)?;
        return Ok(d.clone());
    }
    let rows = p.db()?.list_search_tools().await?;
    let id = Uuid::parse_str(name).ok();
    let row = rows.iter().find(|r| r.name == name || Some(r.id) == id).ok_or_else(Problem::not_found)?;
    p.require(perm, "search_tools:read", res_of(row.organization_id))?;
    SearchToolDef::from_stored(st, row).ok_or_else(|| Problem::invalid("this tool's key cannot be opened"))
}

/// Searches with a tool, as its administrators may, to see that it works. Not recorded or charged.
pub(crate) async fn try_search(
    State(st): St,
    p: Principal,
    Path(name): Path<String>,
    Json(b): Json<serde_json::Map<String, Value>>,
) -> ApiResult {
    let def = by_name(&st, &p, &name, "search_tools:write").await?;
    let q = SearchQuery::from_json(&b).map_err(|e| Problem::invalid(e.message))?;
    let started = std::time::Instant::now();
    match crate::search::run(&st, &def, &q).await {
        Ok(results) => ok(json!({ "results": results, "ms": started.elapsed().as_millis() as u64 })),
        Err(e) => ok(json!({ "error": e.message, "ms": started.elapsed().as_millis() as u64 })),
    }
}
