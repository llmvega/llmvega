//! The MCP gateway: tools from many MCP servers offered behind one endpoint, to those granted them.
//!
//! `/mcp` serves every server a caller may use, each tool named `<server>__<tool>`; `/mcp/{server}`
//! serves one server's tools by their own names. `/mcp-rest/tools/list` and `/mcp-rest/tools/call`
//! do the same over plain JSON. The gateway speaks MCP to each server itself, adding the headers
//! stored for it, so callers never hold a server's credentials.
//!
//! Each tool call is recorded as a request of type `mcp_call`, named `mcp/<server>/<tool>`, and is
//! subject to the caller's budgets and rate limits under that name, charged the server's
//! `cost_per_call` (or the tool's own price), and looked at by the guardrails that apply to it:
//! its arguments before the call, its result after.
//!
//! A server is used by those granted it (an object permission on the key, its user, team, project
//! or organization), or by everyone when it is `available_to_all`; an organization's own server only
//! within that organization. A grant may name the only tools it gives.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use lv_config::McpServerConfig;
use lv_guardrails::Text;
use lv_pricing::CostBreakdown;
use lv_types::{ErrorKind, LvError};
use rmcp::{
    ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
        },
    },
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthContext,
    handlers::ApiError,
    metering::{Charged, Kind, PassThroughMeta},
};

/// Separates a server's name from its tool's in `/mcp`.
pub(crate) const SEPARATOR: &str = "__";
/// How long a server's list of tools is reused.
const TOOLS_TTL: Duration = Duration::from_secs(60);
/// How long connecting and listing tools may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// The seal context of a stored server's headers.
pub(crate) fn sealed_context(id: Uuid) -> String {
    format!("mcp-server:{id}")
}

/// How the gateway reaches a server.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Transport {
    Http { url: String, headers: BTreeMap<String, String> },
    Process { command: String, args: Vec<String>, env: BTreeMap<String, String> },
}

/// A server, from the configuration file or added while running.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerDef {
    pub name: String,
    pub description: Option<String>,
    /// `None` for one in the configuration file.
    pub id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub transport: Transport,
    pub allowed_tools: Vec<String>,
    pub available_to_all: bool,
    pub timeout: Duration,
    /// What a call of any of its tools costs.
    pub cost_per_call: Option<Decimal>,
    /// What a call of a particular tool costs, in place of `cost_per_call`.
    pub tool_costs: BTreeMap<String, Decimal>,
}

impl ServerDef {
    pub(crate) fn from_file(c: &McpServerConfig) -> Self {
        let transport = match (&c.url, &c.command) {
            (Some(url), _) => Transport::Http { url: url.clone(), headers: c.headers.clone() },
            (None, command) => Transport::Process {
                command: command.clone().unwrap_or_default(),
                args: c.args.clone(),
                env: c.env.clone(),
            },
        };
        Self {
            name: c.name.clone(),
            description: c.description.clone(),
            id: None,
            organization_id: None,
            transport,
            allowed_tools: c.allowed_tools.clone(),
            available_to_all: c.available_to_all,
            timeout: Duration::from_millis(c.timeout_ms),
            cost_per_call: c.cost_per_call.as_deref().and_then(lv_pricing::parse_price),
            tool_costs: c
                .tool_costs
                .iter()
                .filter_map(|(tool, cost)| Some((tool.clone(), lv_pricing::parse_price(cost)?)))
                .collect(),
        }
    }

    /// A stored server, with its headers opened; `None` when they cannot be.
    pub(crate) fn from_stored(st: &AppState, s: &lv_store::McpServer) -> Option<Self> {
        let headers = match &s.sealed {
            None => BTreeMap::new(),
            Some(sealed) => {
                let plain = st.keyring.as_ref()?.open(&sealed_context(s.id), sealed)?;
                serde_json::from_slice(&plain).ok()?
            }
        };
        Some(Self {
            name: s.name.clone(),
            description: s.description.clone(),
            id: Some(s.id),
            organization_id: s.organization_id,
            transport: Transport::Http { url: s.url.clone(), headers },
            allowed_tools: s.allowed_tools.clone(),
            available_to_all: s.available_to_all,
            timeout: Duration::from_millis(s.timeout_ms.max(1) as u64),
            cost_per_call: s.cost_per_call,
            tool_costs: s.tool_costs.0.clone(),
        })
    }

    /// What one call of `tool` costs.
    pub(crate) fn price_of(&self, tool: &str) -> Decimal {
        self.tool_costs.get(tool).copied().or(self.cost_per_call).unwrap_or(Decimal::ZERO)
    }

    fn offers(&self, tool: &str) -> bool {
        self.allowed_tools.is_empty() || self.allowed_tools.iter().any(|t| t == tool)
    }
}

/// Which of a server's tools a caller may use.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolGrant {
    All,
    Only(Vec<String>),
}

impl ToolGrant {
    fn allows(&self, tool: &str) -> bool {
        match self {
            ToolGrant::All => true,
            ToolGrant::Only(list) => list.iter().any(|t| t == tool),
        }
    }

    fn widen(self, other: ToolGrant) -> ToolGrant {
        match (self, other) {
            (ToolGrant::All, _) | (_, ToolGrant::All) => ToolGrant::All,
            (ToolGrant::Only(mut a), ToolGrant::Only(b)) => {
                a.extend(b);
                a.sort();
                a.dedup();
                ToolGrant::Only(a)
            }
        }
    }
}

/// Which servers a caller may use, and which of their tools, given the grants that reach it.
pub(crate) fn reachable(
    auth: &AuthContext,
    servers: Vec<ServerDef>,
    grants: &[(String, Vec<String>)],
) -> Vec<(ServerDef, ToolGrant)> {
    servers
        .into_iter()
        .filter_map(|s| {
            if auth.is_master {
                return Some((s, ToolGrant::All));
            }
            // An organization's server is for those within it, whatever is granted.
            if s.organization_id.is_some() && s.organization_id != auth.organization_id {
                return None;
            }
            let granted = grants
                .iter()
                .filter(|(name, _)| *name == s.name)
                .map(|(_, tools)| if tools.is_empty() { ToolGrant::All } else { ToolGrant::Only(tools.clone()) })
                .reduce(ToolGrant::widen);
            let grant = match (s.available_to_all, granted) {
                (true, _) => ToolGrant::All,
                (false, Some(g)) => g,
                (false, None) => return None,
            };
            Some((s, grant))
        })
        .collect()
}

type Client = RunningService<RoleClient, ()>;
/// A server's tools, as it was when they were listed, and when.
type KnownTools = (ServerDef, Instant, Arc<Vec<Tool>>);

/// Connections to servers, and their tools, kept between requests.
#[derive(Default)]
pub(crate) struct McpHub {
    file: Vec<ServerDef>,
    /// Where an organization's servers may be besides the public internet.
    tenant_networks: lv_http::outbound::TenantNetworks,
    clients: tokio::sync::Mutex<HashMap<String, (ServerDef, Arc<Client>)>>,
    tools: Mutex<HashMap<String, KnownTools>>,
}

fn unavailable(name: &str, why: impl std::fmt::Display) -> LvError {
    LvError::new(ErrorKind::ServiceUnavailable, format!("MCP server `{name}` cannot be reached: {why}"))
}

/// Resolves MCP servers' names as the other outbound clients do ([`lv_http::outbound`]): an
/// organization's servers only to the public internet and `server.tenant_networks`.
struct GuardedResolver {
    tenant: Option<lv_http::outbound::TenantNetworks>,
}

impl reqwest013::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest013::dns::Name) -> reqwest013::dns::Resolving {
        let host = name.as_str().to_string();
        let tenant = self.tenant.clone();
        Box::pin(async move {
            let addrs = lv_http::outbound::resolve_guarded(&host, tenant.as_ref()).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest013::dns::Addrs)
        })
    }
}

/// An HTTP client for MCP servers: never following redirects, so a server cannot send the gateway
/// (with its headers) somewhere else, and never connecting to the cloud metadata service.
fn http_client(tenant: Option<lv_http::outbound::TenantNetworks>) -> Result<reqwest013::Client, String> {
    // The MCP client's HTTP stack takes the process's rustls provider; ring is the gateway's.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    reqwest013::Client::builder()
        .redirect(reqwest013::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(GuardedResolver { tenant }))
        .connect_timeout(Duration::from_secs(10))
        .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}

impl McpHub {
    pub(crate) fn new(file: &[McpServerConfig], tenant_networks: lv_http::outbound::TenantNetworks) -> Self {
        Self { file: file.iter().map(ServerDef::from_file).collect(), tenant_networks, ..Self::default() }
    }

    pub(crate) fn file_defs(&self) -> &[ServerDef] {
        &self.file
    }

    pub(crate) fn file_names(&self) -> impl Iterator<Item = &str> {
        self.file.iter().map(|d| d.name.as_str())
    }

    /// Every enabled server: the file's, then those added while running.
    pub(crate) async fn servers(&self, st: &AppState) -> Result<Vec<ServerDef>, LvError> {
        let mut out = self.file.clone();
        if let Some(store) = &st.store {
            let stored = store.enabled_mcp_servers().await.map_err(|e| {
                tracing::error!(error = %e, "cannot read MCP servers");
                LvError::new(ErrorKind::ServiceUnavailable, "MCP servers cannot be read just now")
            })?;
            for s in &stored {
                if out.iter().any(|f| f.name == s.name) {
                    continue; // the file's wins
                }
                match ServerDef::from_stored(st, s) {
                    Some(def) => out.push(def),
                    None => {
                        tracing::warn!(server = %s.name, "an MCP server's headers cannot be opened; it is left out")
                    }
                }
            }
        }
        Ok(out)
    }

    /// The servers this caller may use, with the tools granted.
    pub(crate) async fn for_caller(
        &self,
        st: &AppState,
        auth: &AuthContext,
    ) -> Result<Vec<(ServerDef, ToolGrant)>, LvError> {
        if !auth.can_infer() {
            return Err(LvError::new(
                ErrorKind::PermissionDenied,
                "this key is not allowed to use tools (missing the `inference` scope)",
            ));
        }
        let servers = self.servers(st).await?;
        let grants = match (&st.store, auth.is_master) {
            (Some(store), false) => store
                .grants_reaching(
                    "mcp_server",
                    &lv_store::Subjects {
                        key: auth.key_id,
                        user: auth.user_id,
                        team: auth.team_id,
                        project: auth.project_id,
                        organization: auth.organization_id,
                    },
                )
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "cannot read MCP grants");
                    LvError::new(ErrorKind::ServiceUnavailable, "MCP grants cannot be read just now")
                })?,
            _ => vec![],
        };
        Ok(reachable(auth, servers, &grants))
    }

    async fn connect(&self, def: &ServerDef) -> Result<Client, String> {
        let started = match &def.transport {
            Transport::Http { url, headers } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                for (name, value) in headers {
                    let name = axum::http::HeaderName::try_from(name.as_str()).map_err(|e| e.to_string())?;
                    let value = axum::http::HeaderValue::try_from(value.as_str()).map_err(|e| e.to_string())?;
                    config.custom_headers.insert(name, value);
                }
                let transport = StreamableHttpClientTransport::with_client(
                    http_client(def.organization_id.map(|_| self.tenant_networks.clone()))?,
                    config,
                );
                tokio::time::timeout(LIST_TIMEOUT, ().serve(transport)).await
            }
            Transport::Process { command, args, env } => {
                let mut cmd = tokio::process::Command::new(command);
                cmd.args(args).envs(env).kill_on_drop(true);
                let transport = TokioChildProcess::new(cmd).map_err(|e| format!("cannot start `{command}`: {e}"))?;
                tokio::time::timeout(LIST_TIMEOUT, ().serve(transport)).await
            }
        };
        match started {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("it did not answer in time".into()),
        }
    }

    /// A connection to a server, made once and kept while the server stays as it is.
    async fn client(&self, def: &ServerDef) -> Result<Arc<Client>, LvError> {
        let mut clients = self.clients.lock().await;
        if let Some((known, client)) = clients.get(&def.name)
            && known == def
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        let client = Arc::new(self.connect(def).await.map_err(|e| unavailable(&def.name, e))?);
        clients.insert(def.name.clone(), (def.clone(), client.clone()));
        Ok(client)
    }

    async fn forget(&self, name: &str) {
        self.clients.lock().await.remove(name);
        self.tools.lock().unwrap().remove(name);
    }

    /// What a server offers, as it says, less what it is not allowed to offer.
    pub(crate) async fn tools(&self, def: &ServerDef) -> Result<Arc<Vec<Tool>>, LvError> {
        if let Some((known, at, tools)) = self.tools.lock().unwrap().get(&def.name)
            && known == def
            && at.elapsed() < TOOLS_TTL
        {
            return Ok(tools.clone());
        }
        let mut last = None;
        for _ in 0..2 {
            let client = self.client(def).await?;
            match tokio::time::timeout(LIST_TIMEOUT, client.peer().list_all_tools()).await {
                Ok(Ok(all)) => {
                    let tools: Arc<Vec<Tool>> = Arc::new(all.into_iter().filter(|t| def.offers(&t.name)).collect());
                    self.tools.lock().unwrap().insert(def.name.clone(), (def.clone(), Instant::now(), tools.clone()));
                    return Ok(tools);
                }
                // A connection that went stale is made again, once.
                Ok(Err(e)) => last = Some(e.to_string()),
                Err(_) => last = Some("it did not answer in time".into()),
            }
            self.forget(&def.name).await;
        }
        Err(unavailable(&def.name, last.unwrap_or_default()))
    }

    /// Calls one tool. Never repeated: a tool may have done something before failing.
    pub(crate) async fn call(
        &self,
        def: &ServerDef,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, LvError> {
        let client = self.client(def).await?;
        let mut params = CallToolRequestParams::new(tool.to_string());
        params.arguments = arguments;
        match tokio::time::timeout(def.timeout, client.peer().call_tool_once(params)).await {
            Ok(Ok(CallToolResponse::Complete(result))) => Ok(result),
            Ok(Ok(_)) => Err(LvError::new(
                ErrorKind::UnsupportedParams,
                format!("tool `{tool}` asked for more from its caller, which the gateway does not relay"),
            )),
            Ok(Err(e)) => {
                self.forget(&def.name).await;
                Err(LvError::new(ErrorKind::ApiConnection, format!("MCP server `{}` failed the call: {e}", def.name)))
            }
            Err(_) => Err(LvError::new(
                ErrorKind::Timeout,
                format!("tool `{tool}` did not finish within {} ms", def.timeout.as_millis()),
            )),
        }
    }
}

/// A tool as a caller sees it: named for the server it is on when several are served together.
fn shown_tool(tool: &Tool, server: &ServerDef, prefixed: bool) -> Tool {
    let mut t = tool.clone();
    if prefixed {
        t.name = format!("{}{SEPARATOR}{}", server.name, tool.name).into();
    }
    t
}

/// The tools a caller may use, from every server or from `only`.
async fn caller_tools(st: &AppState, auth: &AuthContext, only: Option<&str>) -> Result<Vec<Tool>, LvError> {
    let mut out = Vec::new();
    for (server, grant) in visible(st, auth, only).await? {
        // One server that cannot be reached does not hide the others' tools.
        let tools = match st.mcp.tools(&server).await {
            Ok(tools) => tools,
            Err(e) if only.is_none() => {
                tracing::warn!(server = %server.name, error = %e.message, "MCP server left out of the tool list");
                continue;
            }
            Err(e) => return Err(e),
        };
        out.extend(tools.iter().filter(|t| grant.allows(&t.name)).map(|t| shown_tool(t, &server, only.is_none())));
    }
    Ok(out)
}

/// The servers to serve: all a caller may use, or the one named, which must be among them.
async fn visible(
    st: &AppState,
    auth: &AuthContext,
    only: Option<&str>,
) -> Result<Vec<(ServerDef, ToolGrant)>, LvError> {
    let all = st.mcp.for_caller(st, auth).await?;
    match only {
        None => Ok(all),
        Some(name) => {
            let one: Vec<_> = all.into_iter().filter(|(s, _)| s.name == name).collect();
            if one.is_empty() {
                // Whether it exists is not told to those who may not use it.
                return Err(LvError::new(
                    ErrorKind::NotFound,
                    format!("no MCP server named `{name}` is available to this key"),
                ));
            }
            Ok(one)
        }
    }
}

/// The name a tool call is counted, limited, guarded and logged by.
pub(crate) fn counted_name(server: &str, tool: &str) -> String {
    format!("mcp/{server}/{tool}")
}

/// Where a call came from, for its request log.
struct Origin {
    client_ip: Option<String>,
    headers: HeaderMap,
}

impl Origin {
    fn of(st: &AppState, parts: Option<&Parts>) -> Self {
        let headers = parts.map(|p| p.headers.clone()).unwrap_or_default();
        let peer = parts.and_then(|p| p.extensions.get::<ConnectInfo<std::net::SocketAddr>>()).map(|c| c.0.ip());
        let client_ip = crate::auth::request_ip(st, peer, &headers).map(|ip| ip.to_string());
        Self { client_ip, headers }
    }
}

/// Calls a tool by the name a caller knows it by, recorded as a request: answers the response sent
/// over plain JSON, and the result or error for MCP.
async fn caller_call(
    st: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    only: Option<&str>,
    name: &str,
    arguments: Option<JsonObject>,
    origin: Origin,
) -> (Response, Result<CallToolResult, LvError>) {
    let mut answer = None;
    let call = async {
        let call_id = Uuid::now_v7();
        let outcome = guarded_call(st, auth, only, name, arguments).await;
        let mut response = match &outcome {
            Ok((server, tool, result)) => {
                let mut response = Json(result).into_response();
                response.extensions_mut().insert(PassThroughMeta {
                    route: "mcp".into(),
                    provider: Some(server.name.clone()),
                    deployment_id: None,
                    model: Some(counted_name(&server.name, tool)),
                });
                // A call the tool itself failed is not paid for.
                let cost = if result.is_error == Some(true) { Decimal::ZERO } else { server.price_of(tool) };
                response.extensions_mut().insert(Charged(CostBreakdown {
                    tools: cost,
                    total: cost,
                    ..Default::default()
                }));
                response
            }
            Err(e) => ApiError(e.clone()).into_response(),
        };
        if let Ok(v) = call_id.to_string().parse() {
            response.headers_mut().insert("x-llmvega-call-id", v);
        }
        answer = Some(outcome.map(|(_, _, result)| result));
        response
    };
    let response =
        crate::metering::around(st.clone(), auth.clone(), Kind::McpCall, origin.client_ip, &origin.headers, call).await;
    let answer = answer.unwrap_or_else(|| Err(LvError::new(ErrorKind::InternalServer, "the tool call was not made")));
    (response, answer)
}

/// String values in `v`, each with its JSON pointer from `at`.
fn strings_in(v: &Value, at: &str, out: &mut Vec<(String, String)>) {
    match v {
        Value::String(s) => out.push((at.to_string(), s.clone())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                strings_in(item, &format!("{at}/{i}"), out);
            }
        }
        Value::Object(fields) => {
            for (k, item) in fields {
                strings_in(item, &format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")), out);
            }
        }
        _ => {}
    }
}

/// Guardrails over the strings of `doc` at `found`, with what they masked put back in place.
async fn guard_strings(
    st: &AppState,
    auth: &AuthContext,
    counted: &str,
    tool: &str,
    after: bool,
    doc: &mut Value,
    found: Vec<(String, String)>,
) -> Result<bool, LvError> {
    let role = if after { "tool" } else { "input" };
    let texts: Vec<Text> = found.iter().map(|(_, t)| Text { role: role.into(), text: t.clone() }).collect();
    let masked = crate::guardrails::check_tool(st, auth, counted, tool, after, &texts).await?;
    let mut changed = false;
    for ((at, _), replacement) in found.iter().zip(masked) {
        if let (Some(new), Some(Value::String(old))) = (replacement, doc.pointer_mut(at)) {
            *old = new;
            changed = true;
        }
    }
    Ok(changed)
}

/// Finds the tool, checks the caller's budgets and limits, and makes the call with guardrails on
/// both sides.
async fn guarded_call(
    st: &AppState,
    auth: &AuthContext,
    only: Option<&str>,
    name: &str,
    arguments: Option<JsonObject>,
) -> Result<(ServerDef, String, CallToolResult), LvError> {
    let (server_name, tool) = match only {
        Some(server) => (server, name),
        None => name.split_once(SEPARATOR).ok_or_else(|| {
            LvError::new(
                ErrorKind::NotFound,
                format!("tools here are named `<server>{SEPARATOR}<tool>`; `{name}` is not"),
            )
        })?,
    };
    let servers = visible(st, auth, Some(server_name)).await?;
    let (server, grant) = servers.into_iter().next().expect("visible returns the one named");
    let offered = st.mcp.tools(&server).await?;
    if !grant.allows(tool) || !offered.iter().any(|t| t.name == tool) {
        return Err(LvError::new(ErrorKind::NotFound, format!("no tool named `{name}` is available to this key")));
    }
    // Budgets and rate limits, as for a model of this name.
    let counted = counted_name(&server.name, tool);
    let mut asked = Value::Object(arguments.unwrap_or_default());
    auth.note.record_request(&counted, Some(&json!({"name": name, "arguments": asked})), None);
    let checked = crate::budgets::check(st, auth, &counted, auth.model_access()).await?;
    if !checked.delay.is_zero() {
        tokio::time::sleep(checked.delay).await;
    }
    crate::rate_limits::check(st, auth, &counted, None).await?;

    let mut found = Vec::new();
    strings_in(&asked, "", &mut found);
    guard_strings(st, auth, &counted, tool, false, &mut asked, found).await?;
    let arguments = match asked {
        Value::Object(fields) => Some(fields),
        _ => None,
    };

    let started = Instant::now();
    let result = st.mcp.call(&server, tool, arguments).await;
    tracing::info!(
        server = %server.name, tool, key = ?auth.key_id, ms = started.elapsed().as_millis() as u64,
        ok = result.as_ref().is_ok_and(|r| r.is_error != Some(true)), "MCP tool call"
    );
    let result = result?;

    // The result: its text, and the strings of its structured content.
    let mut doc = serde_json::to_value(&result).map_err(|e| LvError::new(ErrorKind::InternalServer, e.to_string()))?;
    let mut found = Vec::new();
    for (i, block) in doc["content"].as_array().into_iter().flatten().enumerate() {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            found.push((format!("/content/{i}/text"), text.to_string()));
        }
    }
    if let Some(structured) = doc.get("structuredContent") {
        strings_in(structured, "/structuredContent", &mut found);
    }
    let result = if guard_strings(st, auth, &counted, tool, true, &mut doc, found).await? {
        serde_json::from_value(doc).map_err(|e| LvError::new(ErrorKind::InternalServer, e.to_string()))?
    } else {
        result
    };
    Ok((server, tool.to_string(), result))
}

/// The server half: what an MCP client sees at `/mcp` or `/mcp/{server}`.
#[derive(Clone)]
struct Gateway {
    st: Arc<AppState>,
}

/// Which server a request to `/mcp/{server}` is for.
#[derive(Clone)]
struct OnlyServer(String);

fn from_parts<T: Clone + Send + Sync + 'static>(ctx: &RequestContext<RoleServer>) -> Option<T> {
    ctx.extensions.get::<axum::http::request::Parts>().and_then(|p| p.extensions.get::<T>().cloned())
}

fn mcp_error(e: LvError) -> ErrorData {
    match e.kind {
        ErrorKind::NotFound => ErrorData::invalid_params(e.message, None),
        ErrorKind::PermissionDenied | ErrorKind::Authentication => ErrorData::invalid_request(e.message, None),
        _ => ErrorData::internal_error(e.message, None),
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("llmvega", env!("CARGO_PKG_VERSION")))
            .with_instructions("Tools from the MCP servers this key may use.")
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let auth =
            from_parts::<Arc<AuthContext>>(&ctx).ok_or_else(|| ErrorData::invalid_request("not signed in", None))?;
        let only = from_parts::<OnlyServer>(&ctx).map(|o| o.0);
        let tools = caller_tools(&self.st, &auth, only.as_deref()).await.map_err(mcp_error)?;
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let auth =
            from_parts::<Arc<AuthContext>>(&ctx).ok_or_else(|| ErrorData::invalid_request("not signed in", None))?;
        let only = from_parts::<OnlyServer>(&ctx).map(|o| o.0);
        let origin = Origin::of(&self.st, ctx.extensions.get::<Parts>());
        let (_, outcome) =
            caller_call(&self.st, &auth, only.as_deref(), &request.name, request.arguments, origin).await;
        match outcome {
            Ok(result) => Ok(result.into()),
            // What the caller should read comes back as a failed tool result, not a protocol error.
            // Limits and budgets are told as such, so a client can wait and try again.
            Err(e) if !matches!(e.kind, ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
                Ok(CallToolResult::error(vec![rmcp::model::ContentBlock::text(e.message)]).into())
            }
            Err(e) => Err(mcp_error(e)),
        }
    }
}

type McpService = StreamableHttpService<Gateway, NeverSessionManager>;

fn service(st: Arc<AppState>) -> McpService {
    // Stateless, so any instance answers any request; the caller's key is checked on each.
    let mut config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    config.legacy_session_mode = false;
    config.json_response = true;
    config.sse_keep_alive = None;
    StreamableHttpService::new(move || Ok(Gateway { st: st.clone() }), Arc::new(NeverSessionManager::default()), config)
}

/// Marks a request to `/mcp/{server}` with the server it is for.
async fn only_server(Path(server): Path<String>, mut req: Request, next: axum::middleware::Next) -> Response {
    req.extensions_mut().insert(OnlyServer(server));
    next.run(req).await
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolCallBody {
    /// `<server>__<tool>`, or the tool's own name with `server`.
    name: String,
    /// The server, when `name` is the tool's own name.
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    arguments: Option<JsonObject>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub(crate) struct RestTool {
    /// `<server>__<tool>`, as `/mcp` names it.
    name: String,
    server: String,
    tool: String,
    description: Option<String>,
    input_schema: Value,
}

async fn rest_list(
    State(st): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
) -> Result<Json<Value>, ApiError> {
    let mut out = Vec::new();
    for (server, grant) in visible(&st, &auth, None).await.map_err(ApiError)? {
        let Ok(tools) = st.mcp.tools(&server).await else { continue };
        for t in tools.iter().filter(|t| grant.allows(&t.name)) {
            out.push(RestTool {
                name: format!("{}{SEPARATOR}{}", server.name, t.name),
                server: server.name.clone(),
                tool: t.name.to_string(),
                description: t.description.as_ref().map(|d| d.to_string()),
                input_schema: Value::Object((*t.input_schema).clone()),
            });
        }
    }
    Ok(Json(json!({ "tools": out })))
}

async fn rest_call(State(st): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, bytes) = match crate::body::read(request).await {
        Ok(read) => read,
        Err(refused) => return *refused,
    };
    let Some(auth) = parts.extensions.get::<Arc<AuthContext>>().cloned() else {
        return ApiError(LvError::new(ErrorKind::Authentication, "no key was given")).into_response();
    };
    let body: ToolCallBody = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(e) => return ApiError(LvError::bad_request(format!("the body is not a tool call: {e}"))).into_response(),
    };
    let origin = Origin::of(&st, Some(&parts));
    caller_call(&st, &auth, body.server.as_deref(), &body.name, body.arguments, origin).await.0
}

/// The MCP routes, behind the same key check as model calls.
pub(crate) fn router(st: &Arc<AppState>) -> Router<Arc<AppState>> {
    let svc = service(st.clone());
    let one =
        Router::new().route_service("/mcp/{server}", svc.clone()).route_layer(axum::middleware::from_fn(only_server));
    Router::new()
        .route_service("/mcp", svc)
        .merge(one)
        .route("/mcp-rest/tools/list", get(rest_list))
        .route("/mcp-rest/tools/call", post(rest_call))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, org: Option<Uuid>, everyone: bool) -> ServerDef {
        ServerDef {
            name: name.into(),
            description: None,
            id: None,
            organization_id: org,
            transport: Transport::Http { url: "http://x".into(), headers: BTreeMap::new() },
            allowed_tools: vec![],
            available_to_all: everyone,
            timeout: Duration::from_secs(1),
            cost_per_call: None,
            tool_costs: BTreeMap::new(),
        }
    }

    fn caller(org: Option<Uuid>) -> AuthContext {
        let mut a = AuthContext::master();
        a.is_master = false;
        a.organization_id = org;
        a
    }

    #[test]
    fn servers_are_reached_by_grant_or_by_being_for_everyone() {
        let org = Uuid::now_v7();
        let other = Uuid::now_v7();
        let servers = vec![
            server("open", None, true),
            server("granted", None, false),
            server("ungranted", None, false),
            server("ours", Some(org), true),
            server("theirs", Some(other), true),
            server("theirs-granted", Some(other), false),
        ];
        let grants = vec![
            ("granted".to_string(), vec!["a".to_string()]),
            ("granted".to_string(), vec!["b".to_string()]),
            ("theirs-granted".to_string(), vec![]),
        ];
        let got: Vec<_> =
            reachable(&caller(Some(org)), servers.clone(), &grants).into_iter().map(|(s, g)| (s.name, g)).collect();
        assert_eq!(
            got,
            vec![
                ("open".to_string(), ToolGrant::All),
                ("granted".to_string(), ToolGrant::Only(vec!["a".into(), "b".into()])),
                ("ours".to_string(), ToolGrant::All),
            ],
            "another organization's server is not reached even when granted"
        );
        assert_eq!(reachable(&AuthContext::master(), servers, &[]).len(), 6);
    }

    #[test]
    fn a_grant_of_every_tool_outweighs_one_of_some() {
        assert_eq!(ToolGrant::Only(vec!["a".into()]).widen(ToolGrant::All), ToolGrant::All);
        assert!(ToolGrant::Only(vec!["a".into()]).allows("a"));
        assert!(!ToolGrant::Only(vec!["a".into()]).allows("b"));
    }
}
