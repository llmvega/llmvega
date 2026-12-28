//! Plugins: services the gateway calls at points a request passes through. Each is a webhook that
//! speaks `llmvega.plugin.v1`, and says which points it wants in `hooks`:
//!
//! - `auth`: decides on a credential that is not one of the gateway's keys, and says who it
//!   belongs to: a key here, or a user (found or created as for a JWT).
//! - `route`: chooses the model group a request goes to, and the order its deployments are tried in.
//! - `pre_call`: sees a request before guardrails and the model, and lets it through, changes it or
//!   refuses it.
//! - `post_call`: sees a whole answer and lets it through, changes it or refuses it. A streamed
//!   answer goes on to the client as it comes, and is shown to the plugin once it has ended.
//! - `log`: receives every request as it went on the record, as an export destination.
//!
//! A call is signed when the plugin has a `signing_secret`
//! (`x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`), has a time limit,
//! and is not made for a while once the plugin keeps failing (a breaker). What a failure means is
//! the plugin's `on_error`: `deny` refuses the request, `allow` goes on as if it had let it through.
//! An auth plugin always refuses: it cannot vouch for anyone while it is down.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use lv_config::{PluginConfig, PluginHook, PluginOnError};
use lv_guardrails::Breaker;
use lv_router::{ModelAccess, model_matches};
use lv_store::keys;
use lv_types::{ErrorKind, LvError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, auth::AuthContext, metering::Kind};

pub(crate) const VERSION: &str = "llmvega.plugin.v1";

/// The most of a streamed answer a `post_call` plugin is shown.
const STREAM_SHOWN_BYTES: usize = 1 << 20;

/// How many failures within a minute open a plugin's breaker, and for how long.
const BREAKER_FAILURES: u32 = 5;
const BREAKER_WINDOW: Duration = Duration::from_secs(60);
const BREAKER_COOLDOWN: Duration = Duration::from_secs(30);

pub(crate) struct Plugin {
    pub config: PluginConfig,
    http: reqwest::Client,
    breaker: Breaker,
}

impl Plugin {
    fn new(config: PluginConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms))
            .connect_timeout(Duration::from_millis(config.timeout_ms.min(5_000)))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("plugins.{}: cannot build an HTTP client: {e}", config.name))?;
        Ok(Self { config, http, breaker: Breaker::new(BREAKER_FAILURES, BREAKER_WINDOW, BREAKER_COOLDOWN) })
    }

    fn has(&self, hook: PluginHook) -> bool {
        self.config.hooks.contains(&hook)
    }

    /// Whether it wants requests for this model. A request that names none is for every plugin.
    fn wants(&self, model: Option<&str>) -> bool {
        self.config.models.is_empty()
            || model.is_none_or(|m| self.config.models.iter().any(|pattern| model_matches(pattern, m)))
    }

    /// Calls the plugin. The error says what went wrong, without anything that was sent.
    async fn call(&self, body: &Value) -> Result<Value, String> {
        if !self.breaker.allow() {
            return Err("it failed repeatedly, so it is not being called for now".into());
        }
        let started = Instant::now();
        let result = self.send(body).await;
        match &result {
            Ok(_) => self.breaker.succeeded(),
            Err(_) => self.breaker.failed(),
        }
        tracing::debug!(plugin = %self.config.name, ms = started.elapsed().as_millis() as u64, ok = result.is_ok(), "plugin called");
        result
    }

    async fn send(&self, body: &Value) -> Result<Value, String> {
        let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let mut rb = self
            .http
            .post(&self.config.url)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-llmvega-plugin", VERSION);
        for (name, value) in &self.config.headers {
            rb = rb.header(name.as_str(), value.as_str());
        }
        if let Some(secret) = &self.config.signing_secret {
            let signature = lv_guardrails::signature(secret.as_bytes(), Utc::now().timestamp(), &bytes);
            rb = rb.header("x-llmvega-signature", signature);
        }
        let resp = rb.body(bytes).send().await.map_err(|e| {
            let e = e.without_url();
            if e.is_timeout() { "it did not answer in time".to_string() } else { format!("it cannot be reached: {e}") }
        })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("it answered {status}"));
        }
        let answer: Value = resp.json().await.map_err(|_| "its answer is not JSON".to_string())?;
        if answer.is_object() { Ok(answer) } else { Err("its answer is not a JSON object".into()) }
    }
}

/// Every configured plugin, in the order of the configuration, which is the order they are called in.
#[derive(Default)]
pub(crate) struct Plugins {
    list: Vec<Arc<Plugin>>,
}

impl Plugins {
    pub(crate) fn new(configs: &[PluginConfig]) -> Result<Self, String> {
        let list = configs.iter().cloned().map(Plugin::new).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { list: list.into_iter().map(Arc::new).collect() })
    }

    fn with(&self, hook: PluginHook) -> impl Iterator<Item = &Arc<Plugin>> {
        self.list.iter().filter(move |p| p.has(hook))
    }

    pub(crate) fn auth(&self) -> Option<&Arc<Plugin>> {
        self.with(PluginHook::Auth).next()
    }

    fn any(&self, hooks: &[PluginHook]) -> bool {
        self.list.iter().any(|p| hooks.iter().any(|h| p.has(*h)))
    }
}

fn caller(auth: &AuthContext) -> Value {
    json!({
        "key_id": auth.key_id,
        "user_id": auth.user_id,
        "team_id": auth.team_id,
        "project_id": auth.project_id,
        "organization_id": auth.organization_id,
        "end_user": auth.end_user,
    })
}

/// A short message from a plugin, fit to show a client: one line, and not too long.
fn message_of(answer: &Value) -> Option<String> {
    let text = answer.get("message")?.as_str()?;
    let clean: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
    (!clean.trim().is_empty()).then(|| clean.trim().to_string())
}

fn unavailable(plugin: &Plugin, why: &str) -> LvError {
    tracing::warn!(plugin = %plugin.config.name, why, "a plugin failed");
    LvError::new(ErrorKind::ServiceUnavailable, format!("the plugin `{}` is unavailable", plugin.config.name))
}

/// A plugin's refusal: its status, if a usual one, and its message.
fn refusal(plugin: &Plugin, answer: &Value) -> LvError {
    let kind = match answer.get("status").and_then(Value::as_u64) {
        Some(401) => ErrorKind::Authentication,
        Some(403) => ErrorKind::PermissionDenied,
        Some(404) => ErrorKind::NotFound,
        Some(422) => ErrorKind::UnprocessableEntity,
        Some(429) => ErrorKind::RateLimit,
        Some(500) => ErrorKind::InternalServer,
        Some(503) => ErrorKind::ServiceUnavailable,
        _ => ErrorKind::BadRequest,
    };
    let message = message_of(answer).unwrap_or_else(|| format!("refused by the plugin `{}`", plugin.config.name));
    LvError::new(kind, message)
}

// ---------------------------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------------------------

/// What a request asked for, for an auth plugin to decide by.
#[derive(Debug, Clone, Default)]
pub(crate) struct Asked {
    pub method: String,
    pub path: String,
    pub client_ip: Option<String>,
}

fn invalid_answer(plugin: &Plugin, why: &str) -> LvError {
    unavailable(plugin, &format!("its answer {why}"))
}

/// Resolves a credential that is not one of ours with the auth plugin. An answer it lets be kept
/// is kept for `cache_secs`, under a hash of the credential.
pub(crate) async fn authenticate(
    state: &AppState,
    plugin: &Plugin,
    token: &str,
    asked: Option<&Asked>,
) -> Result<AuthContext, LvError> {
    let invalid = || LvError::new(ErrorKind::Authentication, "invalid API key");
    let (Some(store), Some(pepper)) = (&state.store, &state.key_pepper) else {
        return Err(invalid());
    };
    let hash = keys::hash(pepper, &format!("plugin:{}:{token}", plugin.config.name));
    let keep = Duration::from_secs(plugin.config.cache_secs);
    let generation = state.auth_cache.generation();
    if !keep.is_zero()
        && let Some(cached) = state.auth_cache.get(&hash, keep)
    {
        return cached;
    }
    let body = json!({
        "version": VERSION,
        "hook": "auth",
        "token": token,
        "method": asked.map(|a| a.method.as_str()),
        "path": asked.map(|a| a.path.as_str()),
        "client_ip": asked.and_then(|a| a.client_ip.as_deref()),
    });
    let answer = plugin.call(&body).await.map_err(|e| unavailable(plugin, &e))?;
    match answer.get("allow").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => {
            return Err(LvError::new(
                ErrorKind::Authentication,
                message_of(&answer).unwrap_or_else(|| "invalid API key".into()),
            ));
        }
        None => return Err(invalid_answer(plugin, "has no `allow`")),
    }
    let expires = match answer.get("expires_at") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
                .ok_or_else(|| invalid_answer(plugin, "has an `expires_at` that is not an RFC 3339 time"))?,
        ),
    };
    let mut ctx = if let Some(key) = answer.get("key_id") {
        let id: Uuid = key
            .as_str()
            .and_then(|k| k.parse().ok())
            .ok_or_else(|| invalid_answer(plugin, "has a `key_id` that is not an id"))?;
        let row = store.find_key_for_auth_by_id(id).await.map_err(|e| {
            tracing::error!(error = %e, "key lookup failed");
            LvError::new(ErrorKind::ServiceUnavailable, "authentication is temporarily unavailable")
        })?;
        let row = row.ok_or_else(|| invalid_answer(plugin, "names a key that does not exist"))?;
        crate::auth::context_from_row(crate::auth::expand_row(store, row).await?)?
    } else if let Some(user) = answer.get("user").filter(|u| u.is_object()) {
        crate::external::from_plugin(state, store, plugin, user, &answer).await?
    } else {
        return Err(invalid_answer(plugin, "names neither a `key_id` nor a `user`"));
    };
    if !plugin.config.allow_admin {
        ctx.scopes.retain(|s| !(s == "admin" || s.starts_with("admin:")));
    }
    ctx.valid_until = match (ctx.valid_until, expires) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if ctx.valid_until.is_some_and(|until| until <= Utc::now()) {
        return Err(invalid());
    }
    if !keep.is_zero() && answer.get("cache").and_then(Value::as_bool) != Some(false) {
        state.auth_cache.put(generation, hash, Ok(ctx.clone()));
    }
    Ok(ctx)
}

// ---------------------------------------------------------------------------------------------
// route
// ---------------------------------------------------------------------------------------------

/// Asks the routing plugin, if there is one for this model, where the request goes. A model it
/// chooses must be one the caller may use; deployments it names are tried in its order, and only
/// those.
pub(crate) async fn route(
    state: &AppState,
    auth: &AuthContext,
    model: &str,
    raw: Option<&Value>,
    access: ModelAccess,
) -> Result<ModelAccess, LvError> {
    let Some(plugins) = &state.plugins else { return Ok(access) };
    let Some(plugin) = plugins.with(PluginHook::Route).find(|p| p.wants(Some(model))) else {
        return Ok(access);
    };
    let group = access.route(model);
    let candidates: Vec<Value> = state
        .engine
        .candidates(&group)
        .await
        .into_iter()
        .map(|d| json!({"id": d.id, "provider": d.provider, "model": d.model, "region": d.region, "tags": d.tags, "healthy": d.healthy}))
        .collect();
    let body = json!({
        "version": VERSION,
        "hook": "route",
        "model": model,
        "group": group,
        "candidates": candidates,
        "caller": caller(auth),
        "body": raw,
    });
    let answer = match plugin.call(&body).await {
        Ok(answer) => answer,
        Err(e) => {
            return match plugin.config.on_error {
                PluginOnError::Deny => Err(unavailable(plugin, &e)),
                PluginOnError::Allow => {
                    tracing::warn!(plugin = %plugin.config.name, why = %e, "a routing plugin failed; routing as usual");
                    Ok(access)
                }
            };
        }
    };
    let mut access = access;
    let mut group = group;
    if let Some(chosen) = answer.get("model").filter(|m| !m.is_null()) {
        let chosen = chosen
            .as_str()
            .filter(|m| !m.is_empty())
            .ok_or_else(|| invalid_answer(plugin, "has a `model` that is not a name"))?;
        if chosen != model {
            auth.check_model(chosen).map_err(|_| {
                LvError::new(
                    ErrorKind::PermissionDenied,
                    format!("the routing plugin `{}` chose a model this caller may not use", plugin.config.name),
                )
            })?;
            access = access.redirected(model, chosen);
            group = access.route(model);
        }
    }
    if let Some(order) = answer.get("deployments").filter(|d| !d.is_null()) {
        let order: Vec<String> = order
            .as_array()
            .and_then(|list| list.iter().map(|d| d.as_str().map(String::from)).collect())
            .ok_or_else(|| invalid_answer(plugin, "has `deployments` that are not a list of ids"))?;
        if order.is_empty() {
            return Err(invalid_answer(plugin, "names no deployments"));
        }
        access = access.preferring(&group, order);
    }
    Ok(access)
}

// ---------------------------------------------------------------------------------------------
// pre_call and post_call
// ---------------------------------------------------------------------------------------------

/// A failed plugin: the response to refuse with, or nothing to go on as if it had let things through.
fn failed(plugin: &Plugin, format: lv_guardrails::Format, why: &str) -> Option<Response> {
    match plugin.config.on_error {
        PluginOnError::Deny => Some(crate::guardrails::error_response(format, &unavailable(plugin, why))),
        PluginOnError::Allow => {
            tracing::warn!(plugin = %plugin.config.name, why, "a plugin failed; going on without it");
            None
        }
    }
}

/// What a plugin decided about a request or an answer.
enum Decision {
    Keep,
    Replace(Value),
    Refuse(Response),
}

/// Reads a `pre_call` or `post_call` answer; a failure follows `on_error`.
fn decide(plugin: &Plugin, format: lv_guardrails::Format, called: Result<Value, String>) -> Decision {
    let answer = match called {
        Ok(answer) => answer,
        Err(e) => return failed(plugin, format, &e).map_or(Decision::Keep, Decision::Refuse),
    };
    let fail = |why: &str| failed(plugin, format, why).map_or(Decision::Keep, Decision::Refuse);
    match answer.get("action").and_then(Value::as_str) {
        Some("continue") => Decision::Keep,
        Some("modify") => match answer.get("body").filter(|b| b.is_object()) {
            Some(new) => Decision::Replace(new.clone()),
            None => fail("its answer modifies without a `body` object"),
        },
        Some("reject") => Decision::Refuse(crate::guardrails::error_response(format, &refusal(plugin, &answer))),
        _ => fail("its answer has no `action` it knows"),
    }
}

/// The middleware. Sits inside metering, so a refused request is recorded like any other, and
/// outside guardrails, which see the request as plugins left it.
pub(crate) async fn layer(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let Some(plugins) = state.plugins.clone() else {
        return next.run(request).await;
    };
    if !plugins.any(&[PluginHook::PreCall, PluginHook::PostCall]) {
        return next.run(request).await;
    }
    let Some(kind) = Kind::of(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let json_body = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    let Some(auth) = request.extensions().get::<Arc<AuthContext>>().cloned() else {
        return next.run(request).await;
    };
    if !json_body {
        return next.run(request).await;
    }
    let format = crate::guardrails::format_of(kind);
    let (mut parts, bytes) = match crate::body::read(request).await {
        Ok(read) => read,
        Err(refused) => return *refused,
    };
    let Ok(mut raw) = serde_json::from_slice::<Value>(&bytes) else {
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    };
    let model = raw.get("model").and_then(Value::as_str).map(String::from).or_else(|| {
        parts.uri.path().strip_prefix("/v1beta/models/").and_then(|m| m.split(':').next()).map(String::from)
    });
    let pre: Vec<_> = plugins.with(PluginHook::PreCall).filter(|p| p.wants(model.as_deref())).cloned().collect();
    let post: Vec<_> = plugins.with(PluginHook::PostCall).filter(|p| p.wants(model.as_deref())).cloned().collect();
    if pre.is_empty() && post.is_empty() {
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    }
    let request_id = Uuid::now_v7().to_string();
    let path = parts.uri.path().to_string();
    let mut changed = false;
    for plugin in &pre {
        let body = json!({
            "version": VERSION,
            "hook": "pre_call",
            "request_id": request_id,
            "call_type": kind.name(),
            "path": path,
            "model": model,
            "caller": caller(&auth),
            "body": raw,
        });
        match decide(plugin, format, plugin.call(&body).await) {
            Decision::Keep => {}
            Decision::Replace(new) => {
                raw = new;
                changed = true;
            }
            Decision::Refuse(response) => return response,
        }
    }
    let body = if changed { Bytes::from(serde_json::to_vec(&raw).unwrap_or_default()) } else { bytes };
    parts.headers.remove(header::CONTENT_LENGTH);
    let response = next.run(Request::from_parts(parts, Body::from(body))).await;
    if post.is_empty() || !response.status().is_success() {
        return response;
    }
    let content_type =
        response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let shown = move |answer: Value, streamed: bool| {
        json!({
            "version": VERSION,
            "hook": "post_call",
            "request_id": request_id,
            "call_type": kind.name(),
            "path": path,
            "model": model,
            "caller": caller(&auth),
            "request": raw,
            "streamed": streamed,
            "response": answer,
        })
    };
    if content_type.starts_with("text/event-stream") {
        let (parts, body) = response.into_parts();
        let shown = move |text: String, cut: bool| {
            let mut v = shown(Value::String(text), true);
            v["response_truncated"] = json!(cut);
            v
        };
        return Response::from_parts(parts, after_stream(body, post, shown));
    }
    if !content_type.starts_with("application/json") {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let e = LvError::new(ErrorKind::ApiConnection, "the answer could not be read");
            return crate::guardrails::error_response(format, &e);
        }
    };
    let Ok(mut answer) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let mut changed = false;
    for plugin in &post {
        match decide(plugin, format, plugin.call(&shown(answer.clone(), false)).await) {
            Decision::Keep => {}
            Decision::Replace(new) => {
                answer = new;
                changed = true;
            }
            Decision::Refuse(response) => return response,
        }
    }
    if !changed {
        return Response::from_parts(parts, Body::from(bytes));
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(serde_json::to_vec(&answer).unwrap_or_default()))
}

/// Passes a stream on as it comes, keeping up to [`STREAM_SHOWN_BYTES`] of it, and once it has
/// ended shows what was kept to each plugin, in the background. Their answers change nothing.
fn after_stream(body: Body, plugins: Vec<Arc<Plugin>>, shown: impl Fn(String, bool) -> Value + Send + 'static) -> Body {
    let mut upstream = body.into_data_stream();
    let stream = async_stream::stream! {
        let mut kept: Vec<u8> = Vec::new();
        let mut cut = false;
        while let Some(chunk) = upstream.next().await {
            if let Ok(bytes) = &chunk {
                let room = STREAM_SHOWN_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&bytes[..bytes.len().min(room)]);
                cut |= bytes.len() > room;
            }
            yield chunk;
        }
        let body = shown(String::from_utf8_lossy(&kept).into_owned(), cut);
        tokio::spawn(async move {
            for plugin in plugins {
                if let Err(e) = plugin.call(&body).await {
                    tracing::warn!(plugin = %plugin.config.name, why = %e, "a plugin was not shown a streamed answer");
                }
            }
        });
    };
    Body::from_stream(stream)
}

/// Whether a credential is shaped like a JWT, which JWT verification gets first.
pub(crate) fn looks_like_jwt(token: &str) -> bool {
    token.split('.').count() == 3
}
