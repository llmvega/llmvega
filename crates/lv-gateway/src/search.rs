//! Web search through one API: `/v1/search` sends a query to a search tool (Perplexity, Tavily,
//! Exa, Brave, Google's programmable search, Serper or a SearXNG instance) and answers its results
//! in one shape, `{object: "search", results: [{title, url, snippet, date, last_updated}]}`.
//!
//! A tool is set up in the configuration file or added while running (its key sealed). It is used
//! by those granted it (an object permission on the key, its user, team, project or organization)
//! or by everyone when it is `available_to_all`; an organization's own tool only within that
//! organization. What a search costs (`cost_per_query`) is recorded against the caller, and their
//! budgets and rate limits apply, under the name `search/<tool>`.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use lv_config::SearchToolConfig;
use lv_pricing::CostBreakdown;
use lv_types::{ErrorKind, LvError};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    auth::AuthContext,
    handlers::{error_response, new_call_id},
    metering::{Charged, PassThroughMeta},
};

/// The seal context of a stored tool's key.
pub(crate) fn sealed_context(id: Uuid) -> String {
    format!("search-tool:{id}")
}

/// The most results one search may ask for.
const MAX_RESULTS: u32 = 20;
const DEFAULT_RESULTS: u32 = 10;

/// A search tool, from the configuration file or added while running.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchToolDef {
    pub name: String,
    pub description: Option<String>,
    pub provider: String,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    pub engine_id: Option<String>,
    /// `None` for one in the configuration file.
    pub id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    pub cost_per_query: Option<Decimal>,
    pub available_to_all: bool,
    pub timeout: Duration,
}

impl SearchToolDef {
    pub(crate) fn from_file(c: &SearchToolConfig) -> Self {
        Self {
            name: c.name.clone(),
            description: c.description.clone(),
            provider: c.provider.clone(),
            api_key: c.api_key.clone(),
            api_base: c.api_base.clone(),
            engine_id: c.engine_id.clone(),
            id: None,
            organization_id: None,
            cost_per_query: c.cost_per_query.as_deref().and_then(lv_pricing::parse_price),
            available_to_all: c.available_to_all,
            timeout: Duration::from_millis(c.timeout_ms),
        }
    }

    /// A stored tool, with its key opened; `None` when it cannot be.
    pub(crate) fn from_stored(st: &AppState, s: &lv_store::SearchTool) -> Option<Self> {
        let api_key = match &s.sealed {
            None => None,
            Some(sealed) => {
                let plain = st.keyring.as_ref()?.open(&sealed_context(s.id), sealed)?;
                Some(String::from_utf8(plain).ok()?)
            }
        };
        Some(Self {
            name: s.name.clone(),
            description: s.description.clone(),
            provider: s.provider.clone(),
            api_key,
            api_base: s.api_base.clone(),
            engine_id: s.engine_id.clone(),
            id: Some(s.id),
            organization_id: s.organization_id,
            cost_per_query: s.cost_per_query,
            available_to_all: s.available_to_all,
            timeout: Duration::from_millis(s.timeout_ms.max(1) as u64),
        })
    }
}

/// Every enabled tool: the file's, then those added while running (the file's wins a name).
pub(crate) async fn tools(st: &AppState) -> Result<Vec<SearchToolDef>, LvError> {
    let mut out = st.search_tools.clone();
    if let Some(store) = &st.store {
        let stored = store.enabled_search_tools().await.map_err(|e| {
            tracing::error!(error = %e, "cannot read search tools");
            LvError::new(ErrorKind::ServiceUnavailable, "search tools cannot be read just now")
        })?;
        for s in &stored {
            if out.iter().any(|f| f.name == s.name) {
                continue;
            }
            match SearchToolDef::from_stored(st, s) {
                Some(def) => out.push(def),
                None => tracing::warn!(tool = %s.name, "a search tool's key cannot be opened; it is left out"),
            }
        }
    }
    Ok(out)
}

/// Which tools a caller may use, given the names of those granted to it.
pub(crate) fn reachable(auth: &AuthContext, tools: Vec<SearchToolDef>, granted: &[String]) -> Vec<SearchToolDef> {
    tools
        .into_iter()
        .filter(|t| {
            if auth.is_master {
                return true;
            }
            // An organization's tool is for those within it, whatever is granted.
            if t.organization_id.is_some() && t.organization_id != auth.organization_id {
                return false;
            }
            t.available_to_all || granted.contains(&t.name)
        })
        .collect()
}

/// The tools this caller may use.
async fn for_caller(st: &AppState, auth: &AuthContext) -> Result<Vec<SearchToolDef>, LvError> {
    if !auth.can_infer() {
        return Err(LvError::new(
            ErrorKind::PermissionDenied,
            "this key is not allowed to search (missing the `inference` scope)",
        ));
    }
    let all = tools(st).await?;
    let granted = match (&st.store, auth.is_master) {
        (Some(store), false) => store
            .grants_reaching(
                "search_tool",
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
                tracing::error!(error = %e, "cannot read search tool grants");
                LvError::new(ErrorKind::ServiceUnavailable, "search tool grants cannot be read just now")
            })?
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
        _ => vec![],
    };
    Ok(reachable(auth, all, &granted))
}

// ---------------------------------------------------------------------------------------------
// The query, and each provider's request and answer
// ---------------------------------------------------------------------------------------------

/// What is asked, in Perplexity's search API's terms, which the others are mapped from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchQuery {
    pub query: String,
    pub max_results: u32,
    /// Only results from these domains.
    pub domains: Vec<String>,
    /// Two-letter country code to favour.
    pub country: Option<String>,
    /// How much of each page to give back, at about 4 characters a token.
    pub max_tokens_per_page: Option<u32>,
}

impl SearchQuery {
    pub(crate) fn from_json(body: &Map<String, Value>) -> Result<Self, LvError> {
        let query = match body.get("query") {
            Some(Value::String(q)) if !q.trim().is_empty() => q.trim().to_string(),
            _ => return Err(LvError::bad_request("`query` is required: what to search for").with_param("query")),
        };
        if query.len() > 2000 {
            return Err(LvError::bad_request("`query`: at most 2000 characters").with_param("query"));
        }
        let max_results = match body.get("max_results") {
            None | Some(Value::Null) => DEFAULT_RESULTS,
            Some(v) => match v.as_u64() {
                Some(n @ 1..=20) => n as u32,
                _ => {
                    return Err(LvError::bad_request(format!("`max_results` is from 1 to {MAX_RESULTS}"))
                        .with_param("max_results"));
                }
            },
        };
        let domains = match body.get("search_domain_filter") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(items)) if items.len() <= 20 => items
                .iter()
                .map(|d| match d.as_str().map(str::trim) {
                    Some(d) if !d.is_empty() && !d.contains(char::is_whitespace) => Ok(d.to_string()),
                    _ => Err(LvError::bad_request("`search_domain_filter` lists domains, such as `example.com`")
                        .with_param("search_domain_filter")),
                })
                .collect::<Result<_, _>>()?,
            _ => {
                return Err(LvError::bad_request("`search_domain_filter` lists at most 20 domains")
                    .with_param("search_domain_filter"));
            }
        };
        let country = match body.get("country") {
            None | Some(Value::Null) => None,
            Some(Value::String(c)) if c.len() == 2 && c.chars().all(|c| c.is_ascii_alphabetic()) => {
                Some(c.to_ascii_uppercase())
            }
            _ => return Err(LvError::bad_request("`country` is a two-letter code").with_param("country")),
        };
        let max_tokens_per_page = match body.get("max_tokens_per_page") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n @ 1..=100_000) => Some(n as u32),
                _ => {
                    return Err(LvError::bad_request("`max_tokens_per_page` is from 1 to 100000")
                        .with_param("max_tokens_per_page"));
                }
            },
        };
        Ok(Self { query, max_results, domains, country, max_tokens_per_page })
    }

    /// The query with the domains as `site:` terms, for services without a filter of their own.
    fn with_sites(&self) -> String {
        match self.domains.as_slice() {
            [] => self.query.clone(),
            [one] => format!("{} site:{one}", self.query),
            many => {
                let sites: Vec<String> = many.iter().map(|d| format!("site:{d}")).collect();
                format!("{} ({})", self.query, sites.join(" OR "))
            }
        }
    }
}

/// One result, as every provider's is answered.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_updated: Option<String>,
}

/// A request to a search service.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Outgoing {
    pub post: bool,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
}

fn base(def: &SearchToolDef, default: &str) -> String {
    def.api_base.as_deref().unwrap_or(default).trim_end_matches('/').to_string()
}

fn with_query(url: &str, pairs: &[(&str, String)]) -> Result<String, LvError> {
    let mut u = reqwest::Url::parse(url)
        .map_err(|_| LvError::new(ErrorKind::InternalServer, "the search tool's address is not valid"))?;
    u.query_pairs_mut().extend_pairs(pairs.iter().map(|(k, v)| (*k, v.as_str())));
    Ok(u.to_string())
}

fn key(def: &SearchToolDef) -> String {
    def.api_key.clone().unwrap_or_default()
}

/// The request a provider is sent for a query.
pub(crate) fn build(def: &SearchToolDef, q: &SearchQuery) -> Result<Outgoing, LvError> {
    let n = q.max_results;
    let json_post = |url: String, headers: Vec<(String, String)>, body: Value| Outgoing {
        post: true,
        url,
        headers: [vec![("content-type".to_string(), "application/json".to_string())], headers].concat(),
        body: Some(body),
    };
    let bearer = || vec![("authorization".to_string(), format!("Bearer {}", key(def)))];
    Ok(match def.provider.as_str() {
        "perplexity" => {
            let mut body = json!({"query": q.query, "max_results": n});
            if !q.domains.is_empty() {
                body["search_domain_filter"] = json!(q.domains);
            }
            if let Some(c) = &q.country {
                body["country"] = json!(c);
            }
            if let Some(t) = q.max_tokens_per_page {
                body["max_tokens_per_page"] = json!(t);
            }
            json_post(format!("{}/search", base(def, "https://api.perplexity.ai")), bearer(), body)
        }
        "tavily" => {
            let mut body = json!({"query": q.query, "max_results": n});
            if !q.domains.is_empty() {
                body["include_domains"] = json!(q.domains);
            }
            json_post(format!("{}/search", base(def, "https://api.tavily.com")), bearer(), body)
        }
        "exa" => {
            let chars = q.max_tokens_per_page.map_or(1000, |t| t.saturating_mul(4));
            let mut body = json!({"query": q.query, "numResults": n, "contents": {"text": {"maxCharacters": chars}}});
            if !q.domains.is_empty() {
                body["includeDomains"] = json!(q.domains);
            }
            if let Some(c) = &q.country {
                body["userLocation"] = json!(c);
            }
            json_post(format!("{}/search", base(def, "https://api.exa.ai")), vec![("x-api-key".into(), key(def))], body)
        }
        "brave" => {
            let mut pairs = vec![("q", q.with_sites()), ("count", n.to_string())];
            if let Some(c) = &q.country {
                pairs.push(("country", c.to_ascii_lowercase()));
            }
            Outgoing {
                post: false,
                url: with_query(&format!("{}/res/v1/web/search", base(def, "https://api.search.brave.com")), &pairs)?,
                headers: vec![("accept".into(), "application/json".into()), ("x-subscription-token".into(), key(def))],
                body: None,
            }
        }
        "google_pse" => {
            // Google answers at most 10 at a time.
            let mut pairs = vec![
                ("key", key(def)),
                ("cx", def.engine_id.clone().unwrap_or_default()),
                ("q", q.with_sites()),
                ("num", n.min(10).to_string()),
            ];
            if let Some(c) = &q.country {
                pairs.push(("gl", c.to_ascii_lowercase()));
            }
            Outgoing {
                post: false,
                url: with_query(&format!("{}/customsearch/v1", base(def, "https://www.googleapis.com")), &pairs)?,
                headers: vec![],
                body: None,
            }
        }
        "serper" => {
            let mut body = json!({"q": q.with_sites(), "num": n});
            if let Some(c) = &q.country {
                body["gl"] = json!(c.to_ascii_lowercase());
            }
            json_post(
                format!("{}/search", base(def, "https://google.serper.dev")),
                vec![("x-api-key".into(), key(def))],
                body,
            )
        }
        "searxng" => {
            let headers = match def.api_key.as_deref().filter(|k| !k.is_empty()) {
                Some(k) => vec![("authorization".to_string(), format!("Bearer {k}"))],
                None => vec![],
            };
            Outgoing {
                post: false,
                url: with_query(
                    &format!("{}/search", base(def, "")),
                    &[("q", q.with_sites()), ("format", "json".into())],
                )?,
                headers,
                body: None,
            }
        }
        other => return Err(LvError::new(ErrorKind::InternalServer, format!("unknown search provider `{other}`"))),
    })
}

fn text(v: &Value, field: &str) -> Option<String> {
    v.get(field).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Text with the markup some services put around the words matched taken out.
fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&")
}

/// A provider's answer as results, at most as many as asked for and cut to the page length asked.
pub(crate) fn parse(provider: &str, body: &Value, q: &SearchQuery) -> Result<Vec<SearchResult>, LvError> {
    let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    let (items, url_field, snippet_fields, date_field): (Vec<Value>, &str, &[&str], &str) = match provider {
        "perplexity" => (list(body.get("results")), "url", &["snippet"], "date"),
        "tavily" => (list(body.get("results")), "url", &["content"], "published_date"),
        "exa" => (list(body.get("results")), "url", &["text", "summary"], "publishedDate"),
        "brave" => (list(body.pointer("/web/results")), "url", &["description"], "page_age"),
        "google_pse" => (list(body.get("items")), "link", &["snippet"], "date"),
        "serper" => (list(body.get("organic")), "link", &["snippet"], "date"),
        "searxng" => (list(body.get("results")), "url", &["content"], "publishedDate"),
        other => return Err(LvError::new(ErrorKind::InternalServer, format!("unknown search provider `{other}`"))),
    };
    let limit = q.max_tokens_per_page.map(|t| (t as usize).saturating_mul(4));
    Ok(items
        .iter()
        .filter_map(|item| {
            let url = text(item, url_field)?;
            let mut snippet = snippet_fields.iter().find_map(|f| text(item, f)).map(|s| plain(&s)).unwrap_or_default();
            if let Some(limit) = limit
                && snippet.len() > limit
            {
                let mut cut = limit;
                while !snippet.is_char_boundary(cut) {
                    cut -= 1;
                }
                snippet.truncate(cut);
            }
            Some(SearchResult {
                title: text(item, "title").map(|t| plain(&t)).unwrap_or_else(|| url.clone()),
                url,
                snippet,
                date: text(item, date_field),
                last_updated: text(item, "last_updated"),
            })
        })
        .take(q.max_results as usize)
        .collect())
}

/// Sends a query to a tool and reads its answer. A failure says what the service said, never the key.
pub(crate) async fn run(st: &AppState, def: &SearchToolDef, q: &SearchQuery) -> Result<Vec<SearchResult>, LvError> {
    let out = build(def, q)?;
    // An organization's tool reaches only the public internet.
    let http = if def.organization_id.is_some() { &st.tenant_http } else { &st.http };
    let mut rb = if out.post { http.post(&out.url) } else { http.get(&out.url) };
    for (k, v) in &out.headers {
        rb = rb.header(k, v);
    }
    if let Some(body) = &out.body {
        rb = rb.body(serde_json::to_vec(body).unwrap_or_default());
    }
    let tool = &def.name;
    let resp = rb.timeout(def.timeout).send().await.map_err(|e| {
        let kind = if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::ApiConnection };
        LvError::new(kind, format!("search tool `{tool}` cannot be reached"))
    })?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|_| LvError::new(ErrorKind::ApiConnection, format!("search tool `{tool}` stopped answering")))?;
    if !status.is_success() {
        let said: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
        let said = match &def.api_key {
            Some(k) if !k.is_empty() => said.replace(k.as_str(), "(hidden)"),
            _ => said,
        };
        let kind = match status.as_u16() {
            400 | 422 => ErrorKind::BadRequest,
            401 | 403 => ErrorKind::ApiConnection,
            429 => ErrorKind::RateLimit,
            408 | 504 => ErrorKind::Timeout,
            _ => ErrorKind::ApiConnection,
        };
        return Err(LvError::new(kind, format!("search tool `{tool}` answered {}: {}", status.as_u16(), said.trim())));
    }
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| LvError::new(ErrorKind::ApiConnection, format!("search tool `{tool}` did not answer JSON")))?;
    parse(&def.provider, &body, q)
}

// ---------------------------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------------------------

type St = State<Arc<AppState>>;
type Auth = Extension<Arc<AuthContext>>;

/// `GET /v1/search/tools`: the tools the caller may use.
pub(crate) async fn list(State(st): St, Extension(auth): Auth) -> Response {
    match for_caller(&st, &auth).await {
        Ok(tools) => {
            let data: Vec<Value> = tools
                .iter()
                .map(|t| json!({"name": t.name, "description": t.description, "provider": t.provider}))
                .collect();
            Json(json!({"object": "list", "data": data})).into_response()
        }
        Err(e) => error_response(&st, &new_call_id(), e),
    }
}

/// `POST /v1/search`, naming the tool in `search_tool_name`.
pub(crate) async fn search(State(st): St, Extension(auth): Auth, body: Bytes) -> Response {
    serve(&st, &auth, None, &body).await
}

/// `POST /v1/search/{tool}`.
pub(crate) async fn search_with(
    State(st): St,
    Extension(auth): Auth,
    Path(tool): Path<String>,
    body: Bytes,
) -> Response {
    serve(&st, &auth, Some(tool), &body).await
}

async fn serve(st: &AppState, auth: &AuthContext, tool: Option<String>, body: &Bytes) -> Response {
    let call_id = new_call_id();
    match answer(st, auth, tool, body).await {
        Ok((def, results)) => {
            let mut resp =
                Json(json!({"object": "search", "search_tool_name": def.name, "results": results})).into_response();
            if let Ok(v) = call_id.parse() {
                resp.headers_mut().insert("x-llmvega-call-id", v);
            }
            resp.extensions_mut().insert(PassThroughMeta {
                route: "search".into(),
                provider: Some(def.provider.clone()),
                deployment_id: None,
                model: Some(def.name.clone()),
            });
            let cost = def.cost_per_query.unwrap_or(Decimal::ZERO);
            resp.extensions_mut().insert(Charged(CostBreakdown { tools: cost, total: cost, ..Default::default() }));
            resp
        }
        Err(e) => error_response(st, &call_id, e),
    }
}

async fn answer(
    st: &AppState,
    auth: &AuthContext,
    tool: Option<String>,
    body: &Bytes,
) -> Result<(SearchToolDef, Vec<SearchResult>), LvError> {
    let raw: Value = serde_json::from_slice(body).map_err(|_| LvError::bad_request("the body must be JSON"))?;
    let Value::Object(obj) = &raw else {
        return Err(LvError::bad_request("the body must be a JSON object"));
    };
    let name = match (tool, obj.get("search_tool_name").and_then(Value::as_str)) {
        (Some(t), _) => t,
        (None, Some(t)) => t.to_string(),
        (None, None) => {
            return Err(LvError::bad_request("`search_tool_name` is required: the search tool to use")
                .with_param("search_tool_name"));
        }
    };
    let q = SearchQuery::from_json(obj)?;
    let def = for_caller(st, auth).await?.into_iter().find(|t| t.name == name).ok_or_else(|| {
        LvError::new(ErrorKind::NotFound, format!("there is no search tool `{name}` that this key may use"))
    })?;
    // Budgets and rate limits, as for a model of that name.
    let counted = format!("search/{}", def.name);
    auth.note.record_request(&counted, Some(&raw), None);
    let checked = crate::budgets::check(st, auth, &counted, auth.model_access()).await?;
    if !checked.delay.is_zero() {
        tokio::time::sleep(checked.delay).await;
    }
    crate::rate_limits::check(st, auth, &counted, Some(&raw)).await?;
    let results = run(st, &def, &q).await?;
    Ok((def, results))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(provider: &str) -> SearchToolDef {
        SearchToolDef {
            name: "web".into(),
            description: None,
            provider: provider.into(),
            api_key: Some("k-1".into()),
            api_base: None,
            engine_id: Some("cx-1".into()),
            id: None,
            organization_id: None,
            cost_per_query: None,
            available_to_all: false,
            timeout: Duration::from_secs(5),
        }
    }

    fn query(body: Value) -> SearchQuery {
        SearchQuery::from_json(body.as_object().unwrap()).unwrap()
    }

    #[test]
    fn a_query_is_read_and_checked() {
        let q = query(json!({"query": " rust ", "max_results": 3, "search_domain_filter": ["a.com"], "country": "gb"}));
        assert_eq!((q.query.as_str(), q.max_results, q.country.as_deref()), ("rust", 3, Some("GB")));
        assert_eq!(query(json!({"query": "x"})).max_results, 10);
        for (body, needle) in [
            (json!({}), "`query` is required"),
            (json!({"query": "x", "max_results": 0}), "from 1 to 20"),
            (json!({"query": "x", "max_results": 21}), "from 1 to 20"),
            (json!({"query": "x", "search_domain_filter": ["a b"]}), "lists domains"),
            (json!({"query": "x", "country": "GBR"}), "two-letter"),
            (json!({"query": "x", "max_tokens_per_page": 0}), "from 1 to 100000"),
        ] {
            let err = SearchQuery::from_json(body.as_object().unwrap()).unwrap_err();
            assert!(err.message.contains(needle), "{body}: {}", err.message);
        }
    }

    #[test]
    fn each_provider_is_asked_in_its_own_terms() {
        let q = query(
            json!({"query": "rust", "max_results": 15, "search_domain_filter": ["a.com", "b.org"], "country": "US", "max_tokens_per_page": 50}),
        );

        let p = build(&tool("perplexity"), &q).unwrap();
        assert_eq!(p.url, "https://api.perplexity.ai/search");
        assert!(p.headers.contains(&("authorization".into(), "Bearer k-1".into())));
        assert_eq!(
            p.body.unwrap(),
            json!({"query": "rust", "max_results": 15, "search_domain_filter": ["a.com", "b.org"], "country": "US", "max_tokens_per_page": 50})
        );

        let t = build(&tool("tavily"), &q).unwrap();
        assert_eq!(t.url, "https://api.tavily.com/search");
        assert_eq!(t.body.unwrap(), json!({"query": "rust", "max_results": 15, "include_domains": ["a.com", "b.org"]}));

        let e = build(&tool("exa"), &q).unwrap();
        assert!(e.headers.contains(&("x-api-key".into(), "k-1".into())));
        assert_eq!(
            e.body.unwrap(),
            json!({"query": "rust", "numResults": 15, "includeDomains": ["a.com", "b.org"], "userLocation": "US", "contents": {"text": {"maxCharacters": 200}}})
        );

        let b = build(&tool("brave"), &q).unwrap();
        assert!(!b.post);
        assert_eq!(
            b.url,
            "https://api.search.brave.com/res/v1/web/search?q=rust+%28site%3Aa.com+OR+site%3Ab.org%29&count=15&country=us"
        );
        assert!(b.headers.contains(&("x-subscription-token".into(), "k-1".into())));

        let g = build(&tool("google_pse"), &q).unwrap();
        assert_eq!(
            g.url,
            "https://www.googleapis.com/customsearch/v1?key=k-1&cx=cx-1&q=rust+%28site%3Aa.com+OR+site%3Ab.org%29&num=10&gl=us"
        );

        let s = build(&tool("serper"), &q).unwrap();
        assert_eq!(s.url, "https://google.serper.dev/search");
        assert_eq!(s.body.unwrap(), json!({"q": "rust (site:a.com OR site:b.org)", "num": 15, "gl": "us"}));

        let mut searx = tool("searxng");
        searx.api_key = None;
        searx.api_base = Some("http://searx.internal/".into());
        let x = build(&searx, &query(json!({"query": "rust", "search_domain_filter": ["a.com"]}))).unwrap();
        assert_eq!(x.url, "http://searx.internal/search?q=rust+site%3Aa.com&format=json");
        assert!(x.headers.is_empty());
    }

    #[test]
    fn each_providers_answer_is_read_into_one_shape() {
        let q = query(json!({"query": "rust", "max_results": 2}));
        let one = |title: &str, url: &str, snippet: &str, date: Option<&str>| SearchResult {
            title: title.into(),
            url: url.into(),
            snippet: snippet.into(),
            date: date.map(String::from),
            last_updated: None,
        };
        let cases = [
            (
                "perplexity",
                json!({"results": [{"title": "A", "url": "https://a", "snippet": "sa", "date": "2026-01-01"}]}),
                vec![one("A", "https://a", "sa", Some("2026-01-01"))],
            ),
            (
                "tavily",
                json!({"results": [{"title": "A", "url": "https://a", "content": "sa", "score": 0.9}]}),
                vec![one("A", "https://a", "sa", None)],
            ),
            (
                "exa",
                json!({"results": [{"title": "A", "url": "https://a", "text": "sa", "publishedDate": "2026-02-02"}]}),
                vec![one("A", "https://a", "sa", Some("2026-02-02"))],
            ),
            (
                "brave",
                json!({"web": {"results": [{"title": "<strong>A</strong>", "url": "https://a", "description": "s &amp; <strong>a</strong>"}]}}),
                vec![one("A", "https://a", "s & a", None)],
            ),
            (
                "google_pse",
                json!({"items": [{"title": "A", "link": "https://a", "snippet": "sa"}]}),
                vec![one("A", "https://a", "sa", None)],
            ),
            (
                "serper",
                json!({"organic": [{"title": "A", "link": "https://a", "snippet": "sa", "date": "Jan 1"}]}),
                vec![one("A", "https://a", "sa", Some("Jan 1"))],
            ),
            (
                "searxng",
                json!({"results": [{"title": "A", "url": "https://a", "content": "sa"}, {"title": "no address"}]}),
                vec![one("A", "https://a", "sa", None)],
            ),
        ];
        for (provider, body, want) in cases {
            assert_eq!(parse(provider, &body, &q).unwrap(), want, "{provider}");
        }
        // No more than asked for, and each page cut to the length asked.
        let many = json!({"results": [
            {"title": "1", "url": "https://1", "snippet": "abcdefghij"},
            {"title": "2", "url": "https://2", "snippet": "x"},
            {"title": "3", "url": "https://3", "snippet": "y"}]});
        let short = query(json!({"query": "rust", "max_results": 2, "max_tokens_per_page": 1}));
        let got = parse("perplexity", &many, &short).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].snippet, "abcd");
        // Nothing found is no results, not an error.
        assert!(parse("brave", &json!({}), &q).unwrap().is_empty());
    }

    #[test]
    fn tools_are_reached_by_grant_or_by_being_for_everyone() {
        let org = Uuid::now_v7();
        let mut everyone = tool("tavily");
        everyone.name = "open".into();
        everyone.available_to_all = true;
        let mut theirs = tool("tavily");
        theirs.name = "theirs".into();
        theirs.organization_id = Some(Uuid::now_v7());
        theirs.available_to_all = true;
        let granted = tool("tavily");
        let all = vec![everyone, theirs, granted];
        let mut caller = AuthContext::master();
        caller.is_master = false;
        caller.organization_id = Some(org);
        let names = |v: Vec<SearchToolDef>| v.into_iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names(reachable(&caller, all.clone(), &[])), ["open"]);
        assert_eq!(names(reachable(&caller, all.clone(), &["web".into(), "theirs".into()])), ["open", "web"]);
        let master = AuthContext::master();
        assert_eq!(names(reachable(&master, all, &[])), ["open", "theirs", "web"]);
    }
}
