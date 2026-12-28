//! The stateful Responses API (`responses: {store: true}`).
//!
//! The gateway owns the conversation. Each response is stored here, bound to its owner, and a
//! follow-up naming `previous_response_id` replays the history to whichever deployment serves it,
//! with `store: false` upstream. So chains work on every provider and survive failover between
//! them, and providers keep no copy. The cost is that state a provider keeps for itself, such as
//! reasoning without `encrypted_content`, does not carry over.

use std::{convert::Infallible, sync::Arc};

use axum::{
    Extension, Json,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::{Bytes, BytesMut};
use chrono::{Duration, Utc};
use futures::StreamExt;
use lv_router::ModelAccess;
use lv_store::{NewStoredResponse, Scope, Store, StoreError, StoredResponse};
use lv_types::{ErrorKind, LvError, wire::openai_responses};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, AuthContext,
    handlers::{FormatCall, error_response, new_call_id, serve_format},
};

const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

fn unavailable(e: StoreError) -> LvError {
    tracing::error!(error = %e, "stored responses unavailable");
    LvError::new(ErrorKind::ServiceUnavailable, "stored responses are temporarily unavailable")
}

fn not_found(id: &str) -> LvError {
    LvError::new(ErrorKind::NotFound, format!("no response with id `{id}`"))
}

/// The store limited to what this caller owns, so the database refuses anyone else's conversations
/// even if a check here were wrong. The master key sees everything.
fn store_for(state: &AppState, auth: &AuthContext) -> Option<Store> {
    let store = state.store.as_ref()?;
    if auth.is_master {
        return Some(store.clone());
    }
    Some(store.scoped(Scope {
        key: auth.key_id,
        user: auth.user_id,
        projects: auth.project_id.into_iter().collect(),
        teams: auth.team_id.filter(|_| auth.project_id.is_none()).into_iter().collect(),
        ..Default::default()
    }))
}

/// Everything after the request has been admitted, when this gateway stores responses and this
/// request involves stored state. Returns `None` to take the plain path.
pub(crate) async fn create(
    state: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    call_id: &str,
    raw: &Value,
    model: &str,
    access: &ModelAccess,
    headers: &axum::http::HeaderMap,
) -> Option<Response> {
    if !state.responses.store || state.store.is_none() {
        return None;
    }
    let keep = raw.get("store").and_then(Value::as_bool).unwrap_or(true);
    let previous = raw.get("previous_response_id").filter(|v| !v.is_null());
    if raw.get("background").and_then(Value::as_bool) == Some(true) {
        return Some(match create_background(state, auth, call_id, raw, model, access, headers, keep).await {
            Ok(response) => response,
            Err(e) => error_response(state, call_id, e),
        });
    }
    if !keep && previous.is_none() {
        return None;
    }
    Some(match create_stored(state, auth, call_id, raw, model, access, keep).await {
        Ok(response) => response,
        Err(e) => error_response(state, call_id, e),
    })
}

/// A request's input as a list of items.
fn input_items(raw: &Value) -> Result<Vec<Value>, LvError> {
    match raw.get("input") {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(text)) => Ok(vec![json!({"type": "message", "role": "user", "content": text})]),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(_) => Err(LvError::bad_request("`input` must be a string or an array of items").with_param("input")),
    }
}

/// Gives each stored input item an id, for listing them later.
fn with_item_ids(items: Vec<Value>) -> Vec<Value> {
    items
        .into_iter()
        .map(|mut item| {
            if let Some(obj) = item.as_object_mut()
                && !obj.contains_key("id")
            {
                obj.insert("id".into(), json!(format!("msg_{}", Uuid::new_v4().simple())));
            }
            item
        })
        .collect()
}

/// Earlier items as they must go upstream. Ids go, because with `store: false` the provider holds
/// nothing they could refer to; so does reasoning without `encrypted_content`, which it could only
/// have resolved from its own storage.
fn replayable(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|item| {
            item.get("type").and_then(Value::as_str) != Some("reasoning")
                || item.get("encrypted_content").is_some_and(|c| !c.is_null())
        })
        .map(|item| {
            let mut item = item.clone();
            if let Some(obj) = item.as_object_mut()
                && obj.get("type").and_then(Value::as_str) != Some("reasoning")
            {
                obj.remove("id");
                obj.remove("status");
            }
            item
        })
        .collect()
}

/// The conversation so far, oldest first. A gap fails rather than continuing with half a
/// conversation the caller believes is whole.
async fn history(store: &Store, previous: &Value) -> Result<Vec<Value>, LvError> {
    let param = "previous_response_id";
    let id = previous
        .as_str()
        .ok_or_else(|| LvError::bad_request("`previous_response_id` must be a string").with_param(param))?;
    let chain = store.response_chain(id).await.map_err(|e| match e {
        StoreError::NotFound => not_found(id).with_param(param),
        StoreError::Invalid(message) => LvError::bad_request(message).with_param(param),
        e => unavailable(e),
    })?;
    let mut items = Vec::new();
    for row in &chain {
        if matches!(row.status.as_str(), "queued" | "in_progress") {
            return Err(LvError::bad_request(format!("response `{}` has not finished yet", row.id)).with_param(param));
        }
        if row.status == "cancelled" {
            return Err(LvError::bad_request(format!(
                "response `{}` was cancelled, so it cannot be continued",
                row.id
            ))
            .with_param(param));
        }
        if row.status == "failed" {
            return Err(LvError::bad_request(format!("response `{}` failed, so it cannot be continued", row.id))
                .with_param(param));
        }
        items.extend(replayable(row.input.as_array().map_or(&[][..], Vec::as_slice)));
        items.extend(replayable(row.response.get("output").and_then(Value::as_array).map_or(&[][..], Vec::as_slice)));
    }
    Ok(items)
}

/// What goes upstream for `raw`, with the conversation so far, and this request's own items.
async fn upstream_of(store: &Store, raw: &Value) -> Result<(Value, Vec<Value>), LvError> {
    let new_items = input_items(raw)?;
    let previous = raw.get("previous_response_id").filter(|v| !v.is_null());
    let mut upstream_input = match previous {
        Some(id) => history(store, id).await?,
        None => vec![],
    };
    upstream_input.extend(new_items.iter().cloned());
    let mut upstream = raw.clone();
    let body = upstream.as_object_mut().ok_or_else(|| LvError::bad_request("request body must be a JSON object"))?;
    body.remove("previous_response_id");
    body.remove("background");
    body.insert("input".into(), Value::Array(upstream_input));
    // The provider keeps nothing: the conversation is held here, under this gateway's rules.
    body.insert("store".into(), json!(false));
    Ok((upstream, new_items))
}

/// How long a running background response's lease lasts, and how often it is renewed (which is
/// also how soon a cancellation from another instance is noticed).
const LEASE_SECS: f64 = 30.0;
const RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// `background: true`: stored at once as queued and answered with that, then run here. Its usage is
/// recorded as a request of its own when it finishes; the queued answer is not recorded.
#[allow(clippy::too_many_arguments)]
async fn create_background(
    state: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    call_id: &str,
    raw: &Value,
    model: &str,
    access: &ModelAccess,
    headers: &axum::http::HeaderMap,
    keep: bool,
) -> Result<Response, LvError> {
    if !keep {
        return Err(LvError::bad_request("a background response is stored: it cannot have `store: false`")
            .with_param("background"));
    }
    if raw.get("stream").and_then(Value::as_bool) == Some(true) {
        return Err(LvError::bad_request("background responses are not streamed; retrieve them when they finish")
            .with_param("stream"));
    }
    if auth.note.snapshot().guardrails_after {
        // Those guardrails look at the answer as it is returned, which a background run never is.
        return Err(LvError::bad_request(
            "guardrails that look at the answer apply to this request, so it cannot run in the background",
        )
        .with_param("background"));
    }
    let store = store_for(state, auth).ok_or_else(|| LvError::new(ErrorKind::ServiceUnavailable, "no database"))?;
    let (upstream, new_items) = upstream_of(&store, raw).await?;
    let id = format!("resp_{}", Uuid::new_v4().simple());
    let previous = raw.get("previous_response_id").and_then(Value::as_str).map(String::from);
    let queued = json!({
        "id": id, "object": "response", "created_at": Utc::now().timestamp(), "status": "queued",
        "background": true, "model": model, "output": [], "previous_response_id": previous, "store": true,
    });
    let row = NewStoredResponse {
        id: id.clone(),
        key_id: auth.key_id,
        user_id: auth.user_id,
        team_id: auth.team_id,
        project_id: auth.project_id,
        organization_id: auth.organization_id,
        previous_id: previous,
        model: model.to_string(),
        status: "queued".into(),
        input: Value::Array(with_item_ids(new_items)),
        response: queued.clone(),
        expires_at: Utc::now() + Duration::days(state.responses.retention_days),
    };
    store.start_background_response(row, LEASE_SECS).await.map_err(unavailable)?;
    // The run is recorded when it finishes; this answer, which costs nothing, is not.
    let run_auth = Arc::new(AuthContext { note: Arc::new(auth.note.fresh_copy()), ..(**auth).clone() });
    auth.note.update(|n| n.not_recorded = true);
    tokio::spawn(run_background(
        state.clone(),
        run_auth,
        id,
        upstream,
        model.to_string(),
        access.clone(),
        headers.clone(),
    ));
    let _ = call_id;
    Ok(Json(queued).into_response())
}

async fn run_background(
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    id: String,
    upstream: Value,
    model: String,
    access: ModelAccess,
    headers: axum::http::HeaderMap,
) {
    let Some(store) = state.store.clone() else { return };
    let call_id = new_call_id();
    let conv = openai_responses::decode_request(upstream.clone());
    let call = {
        let (state, call_id) = (state.clone(), call_id.clone());
        let (upstream, model, access) = (upstream.clone(), model.clone(), access.clone());
        async move {
            let call = FormatCall {
                format: lv_core::ClientFormat::Responses,
                model: &model,
                raw: &upstream,
                conv: &conv,
                extra_headers: &[],
                access: &access,
            };
            serve_format(&state, &call_id, call).await
        }
    };
    let metered = crate::metering::around(state.clone(), auth, crate::metering::Kind::Responses, None, &headers, call);
    tokio::pin!(metered);
    let mut renew = tokio::time::interval(RENEW_EVERY);
    let response = loop {
        tokio::select! {
            response = &mut metered => break response,
            _ = renew.tick() => match store.renew_background_response(&id, LEASE_SECS).await {
                // Cancelled, or gone: the call is dropped, which cancels it upstream.
                Ok(Some(status)) if status == "cancelled" => return,
                Ok(None) => return,
                Ok(Some(_)) => {}
                Err(e) => tracing::warn!(error = %e, id, "cannot renew a background response's lease"),
            },
        }
    };
    let ok = response.status().is_success();
    let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES).await.unwrap_or_default();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let previous = upstream_previous(&store, &id).await;
    let mut out = if ok && parsed.is_object() {
        parsed
    } else {
        let error = parsed.get("error").cloned().unwrap_or_else(|| json!({"message": "the model call failed"}));
        json!({"object": "response", "model": model, "output": [], "status": "failed", "error": error})
    };
    if let Some(obj) = out.as_object_mut() {
        obj.insert("id".into(), json!(id));
        obj.insert("background".into(), json!(true));
        obj.insert("store".into(), json!(true));
        obj.insert("previous_response_id".into(), json!(previous));
    }
    let status =
        out.get("status").and_then(Value::as_str).unwrap_or(if ok { "completed" } else { "failed" }).to_string();
    match store.finish_background_response(&id, &status, &out).await {
        Ok(true) => {}
        Ok(false) => tracing::info!(id, "a background response ended after it was cancelled or given up on"),
        Err(e) => tracing::error!(error = %e, id, "cannot record how a background response ended"),
    }
}

async fn upstream_previous(store: &Store, id: &str) -> Option<String> {
    store.get_stored_response(id).await.ok().and_then(|r| r.previous_id)
}

async fn create_stored(
    state: &AppState,
    auth: &AuthContext,
    call_id: &str,
    raw: &Value,
    model: &str,
    access: &ModelAccess,
    keep: bool,
) -> Result<Response, LvError> {
    let store = store_for(state, auth).ok_or_else(|| LvError::new(ErrorKind::ServiceUnavailable, "no database"))?;
    let (upstream, new_items) = upstream_of(&store, raw).await?;
    let previous = raw.get("previous_response_id").filter(|v| !v.is_null());
    let conv = openai_responses::decode_request(upstream.clone());
    let call = FormatCall {
        format: lv_core::ClientFormat::Responses,
        model,
        raw: &upstream,
        conv: &conv,
        extra_headers: &[],
        access,
    };
    let response = serve_format(state, call_id, call).await;
    if !response.status().is_success() {
        return Ok(response);
    }
    let capture = Capture {
        store,
        row: NewStoredResponse {
            id: format!("resp_{}", Uuid::new_v4().simple()),
            key_id: auth.key_id,
            user_id: auth.user_id,
            team_id: auth.team_id,
            project_id: auth.project_id,
            organization_id: auth.organization_id,
            previous_id: previous.and_then(Value::as_str).map(String::from),
            model: model.to_string(),
            status: String::new(),
            input: Value::Array(with_item_ids(new_items)),
            response: Value::Null,
            expires_at: Utc::now() + Duration::days(state.responses.retention_days),
        },
        keep,
    };
    let is_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/event-stream"));
    Ok(if is_stream { capture.stream(response) } else { capture.whole(response).await })
}

/// Makes a response ours on the way out, and stores it when it finishes.
struct Capture {
    store: Store,
    row: NewStoredResponse,
    keep: bool,
}

impl Capture {
    /// Replaces the provider's identifiers with ours: its id means nothing, since it kept nothing.
    fn rewrite(&self, response: &mut Value) {
        if let Some(obj) = response.as_object_mut() {
            obj.insert("id".into(), json!(self.row.id));
            obj.insert("previous_response_id".into(), json!(self.row.previous_id));
            obj.insert("store".into(), json!(self.keep));
        }
    }

    /// Stores a finished response. Failing leaves the client's answer intact, so it is logged.
    async fn persist(&self, response: &Value) -> bool {
        if !self.keep {
            return false;
        }
        let mut row = self.row.clone();
        row.status = response.get("status").and_then(Value::as_str).unwrap_or("completed").to_string();
        row.response = response.clone();
        match self.store.create_stored_response(row).await {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(error = %e, id = %self.row.id, "cannot store a response");
                false
            }
        }
    }

    async fn whole(self, response: Response) -> Response {
        let (mut parts, body) = response.into_parts();
        let Ok(bytes) = to_bytes(body, MAX_RESPONSE_BYTES).await else {
            return error_response_plain();
        };
        let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
            return Response::from_parts(parts, Body::from(bytes));
        };
        self.rewrite(&mut value);
        if self.keep && !self.persist(&value).await {
            // Tell the truth: this id cannot be retrieved or continued.
            value["store"] = json!(false);
        }
        parts.headers.remove(header::CONTENT_LENGTH);
        Response::from_parts(parts, Body::from(serde_json::to_vec(&value).unwrap_or_default()))
    }

    /// Rewrites each event. The terminal one is stored before it is sent, so a client that follows
    /// up the moment it sees `response.completed` finds the response there.
    fn stream(self, response: Response) -> Response {
        let (mut parts, body) = response.into_parts();
        parts.headers.remove(header::CONTENT_LENGTH);
        let mut upstream = body.into_data_stream();
        let out = async_stream::stream! {
            let mut buffer = BytesMut::new();
            while let Some(chunk) = upstream.next().await {
                let Ok(chunk) = chunk else {
                    tracing::warn!(id = %self.row.id, "the upstream stream failed; nothing was stored");
                    return;
                };
                buffer.extend_from_slice(&chunk);
                while let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
                    let frame = buffer.split_to(end + 2);
                    yield Ok::<Bytes, Infallible>(self.frame(&frame).await);
                }
            }
            if !buffer.is_empty() {
                yield Ok(self.frame(&buffer).await);
            }
        };
        Response::from_parts(parts, Body::from_stream(out))
    }

    async fn frame(&self, frame: &[u8]) -> Bytes {
        let Ok(text) = std::str::from_utf8(frame) else {
            return Bytes::copy_from_slice(frame);
        };
        let mut out = String::with_capacity(text.len() + 64);
        for line in text.split_inclusive('\n') {
            let Some(data) = line.strip_prefix("data: ") else {
                out.push_str(line);
                continue;
            };
            let Ok(mut event) = serde_json::from_str::<Value>(data.trim_end()) else {
                out.push_str(line);
                continue;
            };
            if let Some(response) = event.get_mut("response") {
                self.rewrite(response);
                let status = response.get("status").and_then(Value::as_str).unwrap_or_default();
                if !matches!(status, "in_progress" | "queued" | "") {
                    self.persist(response).await;
                }
            }
            out.push_str("data: ");
            out.push_str(&event.to_string());
            out.push('\n');
        }
        Bytes::from(out)
    }
}

fn error_response_plain() -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error": {"message": "the provider's response was too large", "type": "api_error"}})),
    )
        .into_response()
}

/// The caller's view of the store, for the routes that read stored responses.
fn reader(state: &AppState, auth: &AuthContext) -> Result<Store, LvError> {
    if !auth.can_infer() {
        return Err(LvError::new(
            ErrorKind::PermissionDenied,
            "this key is not allowed to use responses (missing the `inference` scope)",
        ));
    }
    if !state.responses.store {
        return Err(LvError::new(ErrorKind::NotFound, "stored responses are not enabled on this gateway"));
    }
    store_for(state, auth)
        .ok_or_else(|| LvError::new(ErrorKind::NotFound, "stored responses are not enabled on this gateway"))
}

/// A second check beside the database's: the same rule as the row-level policy.
fn owns(auth: &AuthContext, row: &StoredResponse) -> bool {
    if auth.is_master || (auth.key_id.is_some() && row.key_id == auth.key_id) {
        return true;
    }
    match (row.project_id, row.team_id) {
        (Some(project), _) => auth.project_id == Some(project),
        (None, Some(team)) => auth.project_id.is_none() && auth.team_id == Some(team),
        (None, None) => row.user_id.is_some() && row.user_id == auth.user_id,
    }
}

async fn load(state: &AppState, auth: &AuthContext, id: &str) -> Result<(Store, StoredResponse), LvError> {
    let store = reader(state, auth)?;
    let row = store.get_stored_response(id).await.map_err(|e| match e {
        StoreError::NotFound => not_found(id),
        e => unavailable(e),
    })?;
    if !owns(auth, &row) {
        return Err(not_found(id));
    }
    Ok((store, row))
}

type Auth = Extension<Arc<AuthContext>>;
type St = State<Arc<AppState>>;

#[derive(Deserialize)]
pub(crate) struct RetrieveQuery {
    stream: Option<bool>,
    starting_after: Option<i64>,
}

/// A stored response as a stream, from just after `starting_after` if given.
fn replay(row: &StoredResponse, starting_after: Option<i64>) -> Response {
    let frames: String = openai_responses::replay_events(&row.response)
        .into_iter()
        .filter(|(_, data)| starting_after.is_none_or(|after| data["sequence_number"].as_i64() > Some(after)))
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect();
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(frames))
        .expect("static response parts are valid")
}

pub(crate) async fn retrieve(
    State(state): St,
    Extension(auth): Auth,
    Path(id): Path<String>,
    Query(q): Query<RetrieveQuery>,
) -> Response {
    let call_id = new_call_id();
    match load(&state, &auth, &id).await {
        Ok((_, row)) if q.stream == Some(true) => replay(&row, q.starting_after),
        Ok((_, row)) => Json(row.response).into_response(),
        Err(e) => error_response(&state, &call_id, e),
    }
}

/// `/v1/responses/compact`: shortens a conversation. The result goes back as `input` on the next
/// request. A stored chain named by `previous_response_id` is compacted like any other input, and
/// nothing about the compaction is stored.
pub(crate) async fn compact(State(state): St, Extension(auth): Auth, body: Bytes) -> Response {
    let call_id = new_call_id();
    match compact_inner(&state, &auth, &call_id, &body).await {
        Ok(response) => response,
        Err(e) => error_response(&state, &call_id, e),
    }
}

async fn compact_inner(
    state: &Arc<AppState>,
    auth: &AuthContext,
    call_id: &str,
    body: &[u8],
) -> Result<Response, LvError> {
    let mut raw: Value = serde_json::from_slice(body)
        .map_err(|e| LvError::bad_request(format!("request body is not valid JSON: {e}")))?;
    let model = raw
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .map(String::from)
        .ok_or_else(|| LvError::bad_request("`model` is required").with_param("model"))?;
    let access = crate::auth::admit(state, auth, &model, Some(&raw)).await?;
    let previous = raw.get("previous_response_id").filter(|v| !v.is_null()).cloned();
    let mut items = match &previous {
        Some(id) if state.responses.store => {
            let store =
                store_for(state, auth).ok_or_else(|| LvError::new(ErrorKind::ServiceUnavailable, "no database"))?;
            history(&store, id).await?
        }
        _ => vec![],
    };
    items.extend(input_items(&raw)?);
    if state.responses.store
        && let Some(body) = raw.as_object_mut()
    {
        body.remove("previous_response_id");
        body.insert("input".into(), Value::Array(items.clone()));
    }
    let instructions = raw.get("instructions").and_then(Value::as_str);
    let summary = if previous.is_some() && !state.responses.store {
        Err(LvError::bad_request(
            "`previous_response_id` needs stored responses (`responses: {store: true}`) or a deployment with native Responses API support",
        )
        .with_param("previous_response_id"))
    } else if items.is_empty() {
        Err(LvError::bad_request("`input` must contain at least one item").with_param("input"))
    } else {
        openai_responses::compaction_request(&model, &items, instructions)
    };
    let out = state.engine.compact(&model, &raw, &summary, &access).await?;
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, out.response.content_type.as_deref().unwrap_or("application/json"))
        .body(Body::from_stream(out.response.body))
        .expect("static response parts are valid");
    if let Ok(value) = call_id.parse() {
        response.headers_mut().insert("x-llmvega-call-id", value);
    }
    Ok(response)
}

/// Removes it for good. Responses that followed it can still be read, but can no longer be continued.
pub(crate) async fn delete(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let outcome = async {
        let (store, row) = load(&state, &auth, &id).await?;
        store.delete_stored_response(&row.id).await.map_err(|e| match e {
            StoreError::NotFound => not_found(&id),
            e => unavailable(e),
        })
    };
    match outcome.await {
        Ok(()) => Json(json!({"id": id, "object": "response.deleted", "deleted": true})).into_response(),
        Err(e) => error_response(&state, &call_id, e),
    }
}

#[derive(Deserialize)]
pub(crate) struct ItemsQuery {
    limit: Option<usize>,
    after: Option<String>,
    order: Option<String>,
}

pub(crate) async fn input_items_list(
    State(state): St,
    Extension(auth): Auth,
    Path(id): Path<String>,
    Query(q): Query<ItemsQuery>,
) -> Response {
    let call_id = new_call_id();
    let row = match load(&state, &auth, &id).await {
        Ok((_, row)) => row,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let mut items = row.input.as_array().cloned().unwrap_or_default();
    match q.order.as_deref() {
        None | Some("desc") => items.reverse(),
        Some("asc") => {}
        Some(_) => {
            return error_response(
                &state,
                &call_id,
                LvError::bad_request("`order` must be asc or desc").with_param("order"),
            );
        }
    }
    if let Some(after) = &q.after {
        let position = items.iter().position(|i| i.get("id").and_then(Value::as_str) == Some(after.as_str()));
        match position {
            Some(at) => {
                items.drain(..=at);
            }
            None => {
                return error_response(
                    &state,
                    &call_id,
                    LvError::bad_request("`after` names no item in this list").with_param("after"),
                );
            }
        }
    }
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let has_more = items.len() > limit;
    items.truncate(limit);
    let edge = |i: Option<&Value>| i.and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
    Json(json!({"object": "list", "first_id": edge(items.first()), "last_id": edge(items.last()), "has_more": has_more, "data": items}))
        .into_response()
}

/// Cancels a background response that is queued or running, from any instance: the instance
/// running it notices at its next lease renewal and drops the call. A finished one is returned as
/// it is.
pub(crate) async fn cancel(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let store = match load(&state, &auth, &id).await {
        Ok((store, _)) => store,
        Err(e) => return error_response(&state, &call_id, e),
    };
    match store.cancel_background_response(&id).await {
        Ok(response) => Json(response).into_response(),
        Err(StoreError::Invalid(message)) => error_response(&state, &call_id, LvError::bad_request(message)),
        Err(StoreError::NotFound) => error_response(&state, &call_id, not_found(&id)),
        Err(e) => error_response(&state, &call_id, unavailable(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_drop_what_only_the_provider_could_resolve() {
        let items = vec![
            json!({"type": "message", "id": "msg_1", "status": "completed", "role": "assistant", "content": []}),
            json!({"type": "reasoning", "id": "rs_1", "summary": []}),
            json!({"type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "abc"}),
            json!({"type": "function_call", "id": "fc_1", "call_id": "c", "name": "n", "arguments": "{}"}),
        ];
        let out = replayable(&items);
        assert_eq!(out.len(), 3);
        assert!(out[0].get("id").is_none() && out[0].get("status").is_none());
        assert_eq!(out[1]["id"], "rs_2", "encrypted reasoning travels intact");
        assert!(out[2].get("id").is_none());
        assert_eq!(out[2]["call_id"], "c");
    }

    #[test]
    fn input_forms() {
        assert_eq!(input_items(&json!({"input": "hi"})).unwrap()[0]["content"], "hi");
        assert_eq!(input_items(&json!({"input": [{"role": "user", "content": "x"}]})).unwrap().len(), 1);
        assert!(input_items(&json!({})).unwrap().is_empty());
        assert!(input_items(&json!({"input": 3})).is_err());
    }

    #[test]
    fn ownership_is_the_narrowest_scope() {
        let id = || Some(Uuid::now_v7());
        let (key, user, team, project) = (id(), id(), id(), id());
        let row = |key_id, user_id, team_id, project_id| StoredResponse {
            id: "r".into(),
            key_id,
            user_id,
            team_id,
            project_id,
            organization_id: None,
            previous_id: None,
            model: "m".into(),
            status: "completed".into(),
            input: json!([]),
            response: json!({}),
        };
        let caller = |key_id, user_id, team_id, project_id| AuthContext {
            is_master: false,
            key_id,
            user_id,
            team_id,
            project_id,
            ..AuthContext::master()
        };
        // The same key, always.
        assert!(owns(&caller(key, None, None, None), &row(key, None, None, None)));
        // A project's response: its project, not the wider team.
        let in_project = row(id(), None, team, project);
        assert!(owns(&caller(id(), None, team, project), &in_project));
        assert!(!owns(&caller(id(), None, team, None), &in_project));
        // A team's: the team, not a project within it.
        let in_team = row(id(), None, team, None);
        assert!(owns(&caller(id(), None, team, None), &in_team));
        assert!(!owns(&caller(id(), None, team, project), &in_team));
        // No team: the same person only.
        let personal = row(id(), user, None, None);
        assert!(owns(&caller(id(), user, None, None), &personal));
        assert!(!owns(&caller(id(), id(), None, None), &personal));
        assert!(!owns(&caller(id(), None, None, None), &row(id(), None, None, None)), "nothing in common");
        assert!(owns(&AuthContext::master(), &personal));
    }
}
