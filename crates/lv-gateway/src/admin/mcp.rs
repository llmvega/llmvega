//! MCP servers through the management API: added (shared, or an organization's own), changed,
//! listed with the configuration file's, their tools listed and tried; and object permissions,
//! which grant a server (or some of its tools) to a key, a user, a team, a project or an organization.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_store::{McpServer, McpServerValues, NewObjectPermission};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, created, guardrails::place_of, no_content, ok};
use crate::{
    AppState,
    mcp::{ServerDef, Transport, sealed_context},
};

type St = State<Arc<AppState>>;

/// A server as listed: one added here, or one from the configuration file (`source: file`, changed
/// there). Headers are named, never shown.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct McpServerView {
    /// `null` for a server in the configuration file.
    id: Option<Uuid>,
    name: String,
    description: Option<String>,
    /// For a server reached over HTTP; a configuration file's may run a program instead.
    url: Option<String>,
    /// `http`, or `process` for a program the gateway runs.
    transport: String,
    organization_id: Option<Uuid>,
    header_names: Vec<String>,
    allowed_tools: Vec<String>,
    available_to_all: bool,
    enabled: bool,
    timeout_ms: u64,
    /// What a call of any of its tools costs, in dollars.
    cost_per_call: Option<String>,
    /// What a call of a particular tool costs, in place of `cost_per_call`.
    tool_costs: BTreeMap<String, String>,
    /// `runtime` or `file`.
    source: String,
    updated_by: Option<String>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn stored_view(s: &McpServer) -> McpServerView {
    McpServerView {
        id: Some(s.id),
        name: s.name.clone(),
        description: s.description.clone(),
        url: Some(lv_config::shown::url_shown(&s.url)),
        transport: "http".into(),
        organization_id: s.organization_id,
        header_names: s.header_names.clone(),
        allowed_tools: s.allowed_tools.clone(),
        available_to_all: s.available_to_all,
        enabled: s.enabled,
        timeout_ms: s.timeout_ms.max(0) as u64,
        cost_per_call: s.cost_per_call.map(|c| c.normalize().to_string()),
        tool_costs: shown_costs(&s.tool_costs.0),
        source: "runtime".into(),
        updated_by: Some(s.updated_by.clone()),
        updated_at: Some(s.updated_at),
    }
}

fn file_view(d: &ServerDef) -> McpServerView {
    let (url, transport, header_names) = match &d.transport {
        Transport::Http { url, headers } => {
            (Some(lv_config::shown::url_shown(url)), "http", headers.keys().cloned().collect())
        }
        Transport::Process { .. } => (None, "process", vec![]),
    };
    McpServerView {
        id: None,
        name: d.name.clone(),
        description: d.description.clone(),
        url,
        transport: transport.into(),
        organization_id: None,
        header_names,
        allowed_tools: d.allowed_tools.clone(),
        available_to_all: d.available_to_all,
        enabled: true,
        timeout_ms: d.timeout.as_millis() as u64,
        cost_per_call: d.cost_per_call.map(|c| c.normalize().to_string()),
        tool_costs: shown_costs(&d.tool_costs),
        source: "file".into(),
        updated_by: None,
        updated_at: None,
    }
}

fn shown_costs(costs: &BTreeMap<String, rust_decimal::Decimal>) -> BTreeMap<String, String> {
    costs.iter().map(|(tool, cost)| (tool.clone(), cost.normalize().to_string())).collect()
}

fn res_of(org: Option<Uuid>) -> Res {
    org.map_or(Res::Instance, Res::Org)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpServerBody {
    /// Letters, digits, `-` and `_`, without `__`. Unique among every server, the file's too.
    name: String,
    #[serde(default)]
    description: Option<String>,
    /// Its streamable HTTP address.
    url: String,
    /// The organization it belongs to; left out for a shared server (instance administrators).
    /// Fixed once made.
    #[serde(default)]
    organization_id: Option<Uuid>,
    /// Sent with every request to it, such as `authorization`. Left out on a change, the stored ones
    /// are kept; `{}` removes them.
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
    /// The only tools offered from it; empty offers all it lists.
    #[serde(default)]
    allowed_tools: Vec<String>,
    /// Whether every caller (within its organization, for an organization's) may use it ungranted.
    #[serde(default)]
    available_to_all: bool,
    #[serde(default = "yes")]
    enabled: bool,
    /// How long a tool call may take, at most 600000.
    #[serde(default = "default_timeout")]
    timeout_ms: u32,
    /// What a call of any of its tools costs, in dollars, charged to the caller.
    #[serde(default)]
    cost_per_call: Option<String>,
    /// What a call of a particular tool costs, in place of `cost_per_call`.
    #[serde(default)]
    tool_costs: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}

fn default_timeout() -> u32 {
    30_000
}

const RESERVED: &[&str] = &["host", "content-length", "content-type", "transfer-encoding", "connection", "accept"];

fn problems(st: &AppState, b: &McpServerBody, renaming_from: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if !lv_config::valid_mcp_name(&b.name) {
        out.push("`name`: letters, digits, `-` and `_`, without `__`, at most 64".into());
    }
    if renaming_from != Some(b.name.as_str()) && st.mcp.file_names().any(|n| n == b.name) {
        out.push(format!("`name`: the configuration file already has a server named `{}`", b.name));
    }
    let http = (b.url.starts_with("https://") || b.url.starts_with("http://")) && reqwest::Url::parse(&b.url).is_ok();
    if !http || b.url.len() > 2048 {
        out.push("`url` must be an http or https address".into());
    } else if !lv_http::outbound::safe_url(&b.url) {
        out.push("`url` must not be the cloud metadata service".into());
    } else if b.organization_id.is_some() && !lv_http::outbound::tenant_url(&b.url, &st.tenant_networks) {
        out.push("`url`: an organization's server must be on the public internet or in `server.tenant_networks`; an instance administrator can add a shared one on another network".into());
    }
    if b.description.as_ref().is_some_and(|d| d.len() > 1000) {
        out.push("`description`: at most 1000 characters".into());
    }
    if b.timeout_ms == 0 || b.timeout_ms > 600_000 {
        out.push("`timeout_ms` is from 1 to 600000".into());
    }
    if b.allowed_tools.iter().any(|t| t.trim().is_empty() || t.len() > 200) || b.allowed_tools.len() > 500 {
        out.push("`allowed_tools`: names of tools, at most 500".into());
    }
    if b.cost_per_call.as_deref().is_some_and(|c| lv_pricing::parse_price(c.trim()).is_none()) {
        out.push("`cost_per_call` is a number of dollars, 0 or more".into());
    }
    if b.tool_costs.len() > 500 || b.tool_costs.keys().any(|t| t.trim().is_empty() || t.len() > 200) {
        out.push("`tool_costs`: names of tools, at most 500".into());
    }
    for (tool, cost) in &b.tool_costs {
        if lv_pricing::parse_price(cost.trim()).is_none() {
            out.push(format!("`tool_costs.{tool}` is a number of dollars, 0 or more"));
        }
    }
    for (name, value) in b.headers.iter().flatten() {
        let valid = !name.is_empty()
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            && !value.bytes().any(|c| c == b'\r' || c == b'\n' || c == 0)
            && value.len() <= 8192;
        if !valid {
            out.push(format!("`headers`: `{name}` is not a valid header"));
        } else if RESERVED.contains(&name.to_ascii_lowercase().as_str())
            || name.to_ascii_lowercase().starts_with("mcp-")
        {
            out.push(format!("`headers`: `{name}` is set by the gateway"));
        }
    }
    out
}

fn values(st: &AppState, id: Uuid, b: &McpServerBody, org: Option<Uuid>) -> Result<McpServerValues, Problem> {
    let (sealed, header_names) = match &b.headers {
        None => (None, vec![]),
        Some(h) if h.is_empty() => (Some(vec![]), vec![]),
        Some(h) => {
            let keyring = st
                .keyring
                .as_ref()
                .ok_or_else(|| Problem::invalid("storing headers needs `auth.key_pepper` or `secrets`"))?;
            let plain = serde_json::to_vec(h).map_err(|_| Problem::invalid("cannot store these headers"))?;
            let sealed = keyring
                .seal(&sealed_context(id), &plain)
                .ok_or_else(|| Problem::invalid("cannot seal these headers"))?;
            (Some(sealed), h.keys().map(|k| k.to_ascii_lowercase()).collect())
        }
    };
    Ok(McpServerValues {
        id,
        name: b.name.clone(),
        description: b.description.clone().filter(|d| !d.trim().is_empty()),
        url: b.url.clone(),
        organization_id: org,
        // Empty stands for "no headers".
        sealed,
        header_names,
        allowed_tools: b.allowed_tools.clone(),
        available_to_all: b.available_to_all,
        enabled: b.enabled,
        timeout_ms: b.timeout_ms as i32,
        cost_per_call: b.cost_per_call.as_deref().and_then(|c| lv_pricing::parse_price(c.trim())),
        tool_costs: b
            .tool_costs
            .iter()
            .filter_map(|(tool, cost)| Some((tool.clone(), lv_pricing::parse_price(cost.trim())?)))
            .collect(),
    })
}

/// Every server the caller may see: the file's (to instance readers) and those added here.
pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    if !p.key_allows("mcp_servers:read") {
        return Err(Problem::forbidden("read MCP servers (mcp_servers:read)"));
    }
    let mut data: Vec<McpServerView> = Vec::new();
    if p.has("mcp_servers:read", Res::Instance) {
        data.extend(st.mcp.file_defs().iter().map(file_view));
    }
    if let Ok(db) = p.db() {
        data.extend(db.list_mcp_servers().await?.iter().map(stored_view));
    }
    ok(json!({ "data": data }))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<McpServerBody>) -> ApiResult {
    let res = res_of(b.organization_id);
    p.require("mcp_servers:write", "mcp_servers:read", res)?;
    let problems = problems(&st, &b, None);
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let s = p.db()?;
    if let Some(org) = b.organization_id {
        s.get_org(org).await?;
    }
    let id = Uuid::now_v7();
    let v = values(&st, id, &b, b.organization_id)?;
    let row = s.create_mcp_server(&p.actor(), &v).await?;
    created(stored_view(&row))
}

async fn stored(p: &Principal, id: &str, write: bool) -> Result<McpServer, Problem> {
    let id = Uuid::parse_str(id).map_err(|_| Problem::not_found())?;
    let row = p.db()?.get_mcp_server(id).await?;
    let perm = if write { "mcp_servers:write" } else { "mcp_servers:read" };
    p.require(perm, "mcp_servers:read", res_of(row.organization_id))?;
    Ok(row)
}

pub(crate) async fn get(p: Principal, Path(id): Path<String>) -> ApiResult {
    ok(stored_view(&stored(&p, &id, false).await?))
}

pub(crate) async fn replace(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(mut b): Json<McpServerBody>,
) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    if b.organization_id.is_some() && b.organization_id != row.organization_id {
        return Err(Problem::invalid("a server's organization cannot change; add another"));
    }
    b.organization_id = row.organization_id;
    let problems = problems(&st, &b, Some(&row.name));
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let v = values(&st, row.id, &b, row.organization_id)?;
    ok(stored_view(&p.db()?.replace_mcp_server(&p.actor(), row.id, &v).await?))
}

pub(crate) async fn delete(p: Principal, Path(id): Path<String>) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    p.db()?.delete_mcp_server(&p.actor(), row.id).await?;
    no_content()
}

/// A server by its name (the file's or one added here) or its id, and where it sits.
async fn by_name(st: &AppState, p: &Principal, name: &str, perm: &str) -> Result<ServerDef, Problem> {
    if let Some(d) = st.mcp.file_defs().iter().find(|d| d.name == name) {
        p.require(perm, "mcp_servers:read", Res::Instance)?;
        return Ok(d.clone());
    }
    let rows = p.db()?.list_mcp_servers().await?;
    let id = Uuid::parse_str(name).ok();
    let row = rows.iter().find(|r| r.name == name || Some(r.id) == id).ok_or_else(Problem::not_found)?;
    p.require(perm, "mcp_servers:read", res_of(row.organization_id))?;
    ServerDef::from_stored(st, row).ok_or_else(|| Problem::invalid("this server's headers cannot be opened"))
}

/// What a server offers now, less what it is not allowed to offer.
pub(crate) async fn tools(State(st): St, p: Principal, Path(name): Path<String>) -> ApiResult {
    let def = by_name(&st, &p, &name, "mcp_servers:read").await?;
    match st.mcp.tools(&def).await {
        Ok(tools) => ok(json!({ "data": *tools })),
        Err(e) => Err(Problem::new(axum::http::StatusCode::BAD_GATEWAY, "bad_gateway", e.message)),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TryToolBody {
    tool: String,
    #[serde(default)]
    arguments: Option<serde_json::Map<String, Value>>,
}

/// Calls one of a server's tools, as its administrators may, to see that it works.
pub(crate) async fn try_tool(
    State(st): St,
    p: Principal,
    Path(name): Path<String>,
    Json(b): Json<TryToolBody>,
) -> ApiResult {
    let def = by_name(&st, &p, &name, "mcp_servers:write").await?;
    let offered = st
        .mcp
        .tools(&def)
        .await
        .map_err(|e| Problem::new(axum::http::StatusCode::BAD_GATEWAY, "bad_gateway", e.message))?;
    if !offered.iter().any(|t| t.name == b.tool) {
        return Err(Problem::invalid(format!("`{}` offers no tool named `{}`", def.name, b.tool)));
    }
    let started = std::time::Instant::now();
    match st.mcp.call(&def, &b.tool, b.arguments).await {
        Ok(result) => ok(json!({ "result": result, "ms": started.elapsed().as_millis() as u64 })),
        Err(e) => ok(json!({ "error": e.message, "ms": started.elapsed().as_millis() as u64 })),
    }
}

// ---------------------------------------------------------------------------------------------
// Object permissions
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantBody {
    /// `key`, `team`, `project` or `organization` (granted by their administrators), or `user`
    /// (instance administrators).
    subject_type: String,
    subject_id: Uuid,
    /// `mcp_server` or `search_tool`.
    object_type: String,
    /// The server's or the search tool's name; or `group:<id>`, an access group's MCP servers.
    object_id: String,
    /// For an MCP server, the only tools granted; empty grants all it offers.
    #[serde(default)]
    tools: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GrantQuery {
    object_type: Option<String>,
    object_id: Option<String>,
    subject_type: Option<String>,
    subject_id: Option<Uuid>,
}

/// The permissions that govern grants of one kind of object.
fn grant_permissions(object_type: &str) -> Result<(&'static str, &'static str), Problem> {
    match object_type {
        "mcp_server" => Ok(("mcp_servers:write", "mcp_servers:read")),
        "search_tool" => Ok(("search_tools:write", "search_tools:read")),
        _ => Err(Problem::invalid("`object_type` is `mcp_server` or `search_tool`")),
    }
}

pub(crate) async fn list_grants(p: Principal, Query(q): Query<GrantQuery>) -> ApiResult {
    let readable = match q.object_type.as_deref() {
        Some(t) => p.key_allows(grant_permissions(t)?.1),
        None => p.key_allows("mcp_servers:read") || p.key_allows("search_tools:read"),
    };
    if !readable {
        return Err(Problem::forbidden("read MCP servers or search tools (mcp_servers:read, search_tools:read)"));
    }
    let subject = match (&q.subject_type, q.subject_id) {
        (Some(t), Some(id)) => Some((t.as_str(), id)),
        (None, None) => None,
        _ => return Err(Problem::invalid("`subject_type` and `subject_id` go together")),
    };
    let rows = p.db()?.list_object_permissions(q.object_type.as_deref(), q.object_id.as_deref(), subject).await?;
    ok(json!({ "data": rows }))
}

pub(crate) async fn grant(State(st): St, p: Principal, Json(b): Json<GrantBody>) -> ApiResult {
    let (write, read) = grant_permissions(&b.object_type)?;
    let s = p.db()?;
    let (res, org, team) = match b.subject_type.as_str() {
        "user" => {
            s.get_user(b.subject_id).await?;
            (Res::Instance, None, None)
        }
        "key" | "team" | "project" | "organization" => place_of(s, &b.subject_type, &b.subject_id.to_string()).await?,
        _ => return Err(Problem::invalid("`subject_type` is key, user, team, project or organization")),
    };
    p.require(write, read, res)?;
    // The object must exist, and an organization's own only within it.
    let owner = if b.object_type == "search_tool" {
        if !b.tools.is_empty() {
            return Err(Problem::invalid("`tools` are for an MCP server"));
        }
        let tools = crate::search::tools(&st).await.map_err(|e| Problem::invalid(e.message))?;
        tools
            .iter()
            .find(|t| t.name == b.object_id)
            .ok_or_else(|| Problem::invalid(format!("no search tool is named `{}`", b.object_id)))?
            .organization_id
    } else if let Some(group) = b.object_id.strip_prefix("group:") {
        // An access group's servers, granted together, every tool.
        if !b.tools.is_empty() {
            return Err(Problem::invalid("`tools` cannot narrow a grant of an access group"));
        }
        let id =
            Uuid::parse_str(group).map_err(|_| Problem::invalid("`group:` is followed by an access group's id"))?;
        let group = s.get_access_group(id).await.map_err(|_| Problem::invalid(format!("no access group `{id}`")))?;
        group.organization_id
    } else {
        let servers = st.mcp.servers(&st).await.map_err(|e| Problem::invalid(e.message))?;
        servers
            .iter()
            .find(|d| d.name == b.object_id)
            .ok_or_else(|| Problem::invalid(format!("no MCP server is named `{}`", b.object_id)))?
            .organization_id
    };
    if owner.is_some() && owner != org {
        return Err(Problem::invalid("an organization's own can be granted only within that organization"));
    }
    if b.tools.iter().any(|t| t.trim().is_empty()) || b.tools.len() > 500 {
        return Err(Problem::invalid("`tools`: names of tools, at most 500"));
    }
    let row = s
        .create_object_permission(
            &p.actor(),
            &NewObjectPermission {
                subject_type: b.subject_type,
                subject_id: b.subject_id,
                object_type: b.object_type,
                object_id: b.object_id,
                tools: b.tools,
                organization_id: org,
                team_id: team,
            },
        )
        .await?;
    created(row)
}

pub(crate) async fn revoke(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = s.get_object_permission(id).await?;
    let res = match row.subject_type.as_str() {
        "user" => Res::Instance,
        kind => place_of(s, kind, &row.subject_id.to_string()).await.map(|(r, ..)| r).unwrap_or(Res::Instance),
    };
    let (write, read) = grant_permissions(&row.object_type)?;
    p.require(write, read, res)?;
    s.delete_object_permission(&p.actor(), id).await?;
    no_content()
}
