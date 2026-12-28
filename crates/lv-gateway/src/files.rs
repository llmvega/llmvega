//! The OpenAI Files and Batches APIs (`/v1/files`, `/v1/batches`), for OpenAI, Azure OpenAI,
//! Anthropic, Bedrock and Vertex AI deployments (see `lv_providers::batches`).
//!
//! Files are held here, bound to their owner. A batch reads its file, checks that every request
//! names the same model this key may use, and is handed through routing to a deployment that
//! runs batches: the file is uploaded there with each request's model rewritten
//! to the deployment's, and the batch started. Instances share following batches up; when one ends,
//! its results become files here, and what it used is recorded and counted against budgets at the
//! catalog's batch prices, once.

use std::sync::Arc;

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Multipart, Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use lv_router::ExecMeta;
use lv_store::{
    BatchProgress, FileOwner, ManagedBatch, ManagedFile, NewManagedBatch, Scope, Store, StoreError, UsageEvent,
};
use lv_types::{ErrorKind, LvError, Usage};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState, AuthContext,
    handlers::{error_response, new_call_id},
};

type St = State<Arc<AppState>>;
type Auth = Extension<Arc<AuthContext>>;

/// What a file may be for. `batch_output` is the gateway's own, for a batch's results.
const PURPOSES: [&str; 6] = ["batch", "assistants", "fine-tune", "vision", "user_data", "evals"];
/// The endpoints a batch's requests may call.
const ENDPOINTS: [&str; 4] = ["/v1/chat/completions", "/v1/embeddings", "/v1/completions", "/v1/responses"];
/// The most requests in one batch, as OpenAI allows.
const MOST_REQUESTS: usize = 50_000;

fn unavailable(e: StoreError) -> LvError {
    tracing::error!(error = %e, "files unavailable");
    LvError::new(ErrorKind::ServiceUnavailable, "files are temporarily unavailable")
}

fn not_found(what: &str, id: &str) -> LvError {
    LvError::new(ErrorKind::NotFound, format!("no {what} with id `{id}`"))
}

pub(crate) fn owner_of(auth: &AuthContext) -> FileOwner {
    FileOwner {
        key_id: auth.key_id,
        user_id: auth.user_id,
        team_id: auth.team_id,
        project_id: auth.project_id,
        organization_id: auth.organization_id,
    }
}

/// The store limited to what this caller owns; the master key sees everything.
pub(crate) fn store_for(state: &AppState, auth: &AuthContext) -> Result<Store, LvError> {
    if !auth.can_infer() {
        return Err(LvError::new(ErrorKind::PermissionDenied, "this key cannot call models, so it has no files"));
    }
    let store =
        state.store.as_ref().ok_or_else(|| LvError::new(ErrorKind::ServiceUnavailable, "files need a database"))?;
    if auth.is_master {
        return Ok(store.clone());
    }
    Ok(store.scoped(Scope {
        key: auth.key_id,
        user: auth.user_id,
        projects: auth.project_id.into_iter().collect(),
        teams: auth.team_id.filter(|_| auth.project_id.is_none()).into_iter().collect(),
        ..Default::default()
    }))
}

fn file_json(f: &ManagedFile) -> Value {
    json!({
        "id": f.id, "object": "file", "bytes": f.bytes, "created_at": f.created_at.timestamp(),
        "expires_at": f.expires_at.timestamp(), "filename": f.filename, "purpose": f.purpose, "status": "processed",
    })
}

fn respond(state: &AppState, call_id: &str, result: Result<Value, LvError>) -> Response {
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(state, call_id, e),
    }
}

// ---------------------------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------------------------

pub(crate) async fn upload(State(state): St, Extension(auth): Auth, form: Multipart) -> Response {
    let call_id = new_call_id();
    respond(&state, &call_id, upload_inner(&state, &auth, form).await)
}

async fn upload_inner(state: &AppState, auth: &AuthContext, mut form: Multipart) -> Result<Value, LvError> {
    let store = store_for(state, auth)?;
    let (mut purpose, mut file) = (None, None);
    while let Some(field) = form.next_field().await.map_err(|e| LvError::bad_request(format!("invalid upload: {e}")))? {
        match field.name().unwrap_or_default() {
            "purpose" => {
                purpose = Some(field.text().await.map_err(|e| LvError::bad_request(format!("invalid purpose: {e}")))?)
            }
            "file" => {
                let name = field.file_name().unwrap_or("upload").to_string();
                let data = field.bytes().await.map_err(|e| LvError::bad_request(format!("invalid upload: {e}")))?;
                file = Some((name, data));
            }
            _ => {}
        }
    }
    let purpose = purpose.ok_or_else(|| LvError::bad_request("`purpose` is required").with_param("purpose"))?;
    if !PURPOSES.contains(&purpose.as_str()) {
        return Err(LvError::bad_request(format!("`purpose` is one of {}", PURPOSES.join(", "))).with_param("purpose"));
    }
    let (filename, data) = file.ok_or_else(|| LvError::bad_request("`file` is required").with_param("file"))?;
    if data.len() > state.files.max_bytes {
        return Err(LvError::bad_request(format!(
            "the file is larger than the {} bytes allowed",
            state.files.max_bytes
        ))
        .with_param("file"));
    }
    if purpose == "batch" {
        // Checked now, so that a bad file fails here rather than when a batch is made from it.
        batch_lines(&data)?;
    }
    let id = format!("file-lv-{}", Uuid::new_v4().simple());
    let expires = Utc::now() + Duration::days(state.files.retention_days);
    let row =
        store.create_file(&id, &owner_of(auth), &purpose, &filename, &data, expires).await.map_err(unavailable)?;
    Ok(file_json(&row))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    purpose: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
}

fn list_json(data: Vec<Value>, more: bool) -> Value {
    let edge = |v: Option<&Value>| v.and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
    json!({"object": "list", "data": data.clone(), "first_id": edge(data.first()), "last_id": edge(data.last()), "has_more": more})
}

pub(crate) async fn list(State(state): St, Extension(auth): Auth, Query(q): Query<ListQuery>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let store = store_for(&state, &auth)?;
        let limit = q.limit.unwrap_or(100).clamp(1, 10_000);
        let (rows, more) =
            store.list_files(q.purpose.as_deref(), q.after.as_deref(), limit).await.map_err(unavailable)?;
        Ok(list_json(rows.iter().map(file_json).collect(), more))
    }
    .await;
    respond(&state, &call_id, result)
}

pub(crate) async fn get(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let store = store_for(&state, &auth)?;
        match store.get_file(&id).await {
            Ok(f) => Ok(file_json(&f)),
            Err(StoreError::NotFound) => Err(not_found("file", &id)),
            Err(e) => Err(unavailable(e)),
        }
    }
    .await;
    respond(&state, &call_id, result)
}

pub(crate) async fn content(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let store = store_for(&state, &auth)?;
        match store.file_content(&id).await {
            Ok(bytes) => Ok(bytes),
            Err(StoreError::NotFound) => Err(not_found("file", &id)),
            Err(e) => Err(unavailable(e)),
        }
    }
    .await;
    match result {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(),
        Err(e) => error_response(&state, &call_id, e),
    }
}

pub(crate) async fn delete(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let store = store_for(&state, &auth)?;
        match store.delete_file(&id).await {
            Ok(()) => Ok(json!({"id": id, "object": "file", "deleted": true})),
            Err(StoreError::NotFound) => Err(not_found("file", &id)),
            Err(e) => Err(unavailable(e)),
        }
    }
    .await;
    respond(&state, &call_id, result)
}

// ---------------------------------------------------------------------------------------------
// Batches
// ---------------------------------------------------------------------------------------------

/// A batch file's requests: one JSON object per line, each with a `custom_id`, `method: "POST"`, a
/// `url` and a `body`.
fn batch_lines(data: &[u8]) -> Result<Vec<Value>, LvError> {
    let text = std::str::from_utf8(data).map_err(|_| LvError::bad_request("a batch file is UTF-8 JSON lines"))?;
    let mut lines = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let at = n + 1;
        let v: Value =
            serde_json::from_str(line).map_err(|e| LvError::bad_request(format!("line {at} is not JSON: {e}")))?;
        let id = v
            .get("custom_id")
            .and_then(Value::as_str)
            .ok_or_else(|| LvError::bad_request(format!("line {at} has no `custom_id`")))?;
        if !ids.insert(id.to_string()) {
            return Err(LvError::bad_request(format!("line {at}: `custom_id` `{id}` is used twice")));
        }
        if v.get("method").and_then(Value::as_str) != Some("POST") {
            return Err(LvError::bad_request(format!("line {at}: `method` must be POST")));
        }
        let url = v.get("url").and_then(Value::as_str).unwrap_or_default();
        if !ENDPOINTS.contains(&url) {
            return Err(LvError::bad_request(format!("line {at}: `url` is one of {}", ENDPOINTS.join(", "))));
        }
        if v.pointer("/body/model").and_then(Value::as_str).is_none() {
            return Err(LvError::bad_request(format!("line {at}: `body.model` is required")));
        }
        lines.push(v);
    }
    if lines.is_empty() {
        return Err(LvError::bad_request("a batch file needs at least one request"));
    }
    if lines.len() > MOST_REQUESTS {
        return Err(LvError::bad_request(format!("a batch holds at most {MOST_REQUESTS} requests")));
    }
    Ok(lines)
}

/// Our view of a batch, in OpenAI's shape and with our ids.
fn batch_json(b: &ManagedBatch) -> Value {
    json!({
        "id": b.id, "object": "batch", "endpoint": b.endpoint, "completion_window": b.completion_window,
        "input_file_id": b.input_file_id, "status": b.status, "output_file_id": b.output_file_id,
        "error_file_id": b.error_file_id, "errors": b.errors, "request_counts": b.request_counts,
        "metadata": b.metadata, "created_at": b.created_at.timestamp(), "expires_at": b.expires_at.timestamp(),
        "model": b.model_group, "usage": b.usage,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBatch {
    input_file_id: String,
    endpoint: String,
    #[serde(default = "a_day")]
    completion_window: String,
    #[serde(default)]
    metadata: Option<Value>,
}

fn a_day() -> String {
    "24h".into()
}

pub(crate) async fn create_batch(State(state): St, Extension(auth): Auth, body: Bytes) -> Response {
    let call_id = new_call_id();
    let result = create_batch_inner(&state, &auth, &body).await;
    respond(&state, &call_id, result)
}

async fn create_batch_inner(state: &Arc<AppState>, auth: &AuthContext, body: &[u8]) -> Result<Value, LvError> {
    let store = store_for(state, auth)?;
    let b: CreateBatch =
        serde_json::from_slice(body).map_err(|e| LvError::bad_request(format!("invalid request: {e}")))?;
    if !ENDPOINTS.contains(&b.endpoint.as_str()) {
        return Err(
            LvError::bad_request(format!("`endpoint` is one of {}", ENDPOINTS.join(", "))).with_param("endpoint")
        );
    }
    if b.completion_window != "24h" {
        return Err(LvError::bad_request("`completion_window` is 24h").with_param("completion_window"));
    }
    let file = match store.get_file(&b.input_file_id).await {
        Ok(f) => f,
        Err(StoreError::NotFound) => return Err(not_found("file", &b.input_file_id).with_param("input_file_id")),
        Err(e) => return Err(unavailable(e)),
    };
    if file.purpose != "batch" {
        return Err(LvError::bad_request("the file's purpose must be `batch`").with_param("input_file_id"));
    }
    let lines = batch_lines(&store.file_content(&file.id).await.map_err(unavailable)?)?;
    if let Some(other) = lines.iter().find(|l| l["url"] != b.endpoint.as_str()) {
        return Err(LvError::bad_request(format!(
            "request `{}` calls {}, not {}",
            other["custom_id"], other["url"], b.endpoint
        )));
    }
    let model = lines[0]["body"]["model"].as_str().unwrap_or_default().to_string();
    if let Some(other) = lines.iter().find(|l| l["body"]["model"] != model.as_str()) {
        return Err(LvError::bad_request(format!(
            "every request in a batch names the same model; `{}` names {}",
            other["custom_id"], other["body"]["model"]
        )));
    }
    auth.check_model(&model)?;
    if crate::guardrails::apply_to(state, auth, &model) {
        // They look at requests as they are made, which a batch's are not.
        return Err(LvError::bad_request(
            "guardrails apply to this key or model, and they cannot look at a batch's requests, so batches are not allowed here",
        ));
    }
    // Budgets and model access are checked once, for the batch as a whole.
    crate::metering::counts_as_call(auth);
    let access = crate::auth::admit(state, auth, &model, None).await?;
    let (submitted, meta) = state
        .engine
        .submit_batch(&model, &access, &lines, &b.endpoint, &b.completion_window, b.metadata.as_ref())
        .await?;
    let row = store
        .create_batch(&NewManagedBatch {
            id: format!("batch_lv_{}", Uuid::new_v4().simple()),
            owner: owner_of(auth),
            endpoint: b.endpoint.clone(),
            completion_window: b.completion_window.clone(),
            model_group: meta.model_group.clone(),
            deployment_id: submitted.deployment_id.clone(),
            provider: submitted.provider.clone(),
            upstream_model: submitted.upstream_model.clone(),
            input_file_id: file.id.clone(),
            provider_batch_id: submitted.provider_batch_id.clone(),
            provider_input_file_id: submitted.provider_file_id.clone(),
            status: submitted.status.clone(),
            request_counts: json!({"total": lines.len(), "completed": 0, "failed": 0}),
            metadata: b.metadata.clone(),
            expires_at: Utc::now() + Duration::days(state.files.retention_days),
        })
        .await
        .map_err(unavailable)?;
    Ok(batch_json(&row))
}

#[derive(Debug, Deserialize)]
pub(crate) struct BatchListQuery {
    after: Option<String>,
    limit: Option<i64>,
}

pub(crate) async fn list_batches(State(state): St, Extension(auth): Auth, Query(q): Query<BatchListQuery>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let store = store_for(&state, &auth)?;
        let limit = q.limit.unwrap_or(20).clamp(1, 100);
        let (rows, more) = store.list_batches(q.after.as_deref(), limit).await.map_err(unavailable)?;
        Ok(list_json(rows.iter().map(batch_json).collect(), more))
    }
    .await;
    respond(&state, &call_id, result)
}

async fn load_batch(state: &AppState, auth: &AuthContext, id: &str) -> Result<(Store, ManagedBatch), LvError> {
    let store = store_for(state, auth)?;
    match store.get_batch(id).await {
        Ok(b) => Ok((store, b)),
        Err(StoreError::NotFound) => Err(not_found("batch", id)),
        Err(e) => Err(unavailable(e)),
    }
}

pub(crate) async fn get_batch(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let result = load_batch(&state, &auth, &id).await.map(|(_, b)| batch_json(&b));
    respond(&state, &call_id, result)
}

/// Asks the provider to cancel; the batch shows `cancelling` until the provider says it has ended.
pub(crate) async fn cancel_batch(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let call_id = new_call_id();
    let result = async {
        let (store, b) = load_batch(&state, &auth, &id).await?;
        if lv_store::BATCH_ENDED.contains(&b.status.as_str()) {
            return Ok(batch_json(&b));
        }
        let look = state.engine.batch_cancel(&b.deployment_id, &b.provider_batch_id).await?;
        let progress = progress_of(&look, &b);
        store.update_batch(&b.id, &progress).await.map_err(unavailable)?;
        store.poll_batch_soon(&b.id).await.map_err(unavailable)?;
        let mut view = batch_json(&b);
        view["status"] = json!(progress.status);
        Ok(view)
    }
    .await;
    respond(&state, &call_id, result)
}

// ---------------------------------------------------------------------------------------------
// Following batches up
// ---------------------------------------------------------------------------------------------

/// How a batch stands, from the provider's answer. Results files become ours when the batch ends.
fn progress_of(look: &lv_providers::batches::Look, b: &ManagedBatch) -> BatchProgress {
    BatchProgress {
        status: if look.status.is_empty() { b.status.clone() } else { look.status.clone() },
        request_counts: look.request_counts.clone().unwrap_or_else(|| b.request_counts.clone()),
        errors: look.errors.clone(),
        output_file_id: None,
        error_file_id: None,
    }
}

/// What every request of a results file used, summed.
fn usage_of(results: &[u8]) -> (Usage, u64, u64) {
    let (mut usage, mut ok, mut failed) = (Usage::default(), 0, 0);
    for line in String::from_utf8_lossy(results).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let body = v.pointer("/response/body");
        let status = v.pointer("/response/status_code").and_then(Value::as_u64).unwrap_or(0);
        if (200..300).contains(&status) {
            ok += 1;
        } else {
            failed += 1;
        }
        if let Some(u) = body.and_then(|b| b.get("usage")) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            // Chat and embeddings say prompt/completion; Responses says input/output.
            usage.prompt_tokens += n("prompt_tokens") + n("input_tokens");
            usage.completion_tokens += n("completion_tokens") + n("output_tokens");
        }
    }
    usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
    (usage, ok, failed)
}

/// Keeps a results file here as the batch owner's.
async fn keep_results(store: &Store, b: &ManagedBatch, bytes: &[u8], name: &str) -> Result<String, LvError> {
    let id = format!("file-lv-{}", Uuid::new_v4().simple());
    let owner = FileOwner {
        key_id: b.key_id,
        user_id: b.user_id,
        team_id: b.team_id,
        project_id: b.project_id,
        organization_id: b.organization_id,
    };
    store
        .create_file(&id, &owner, "batch_output", &format!("{}_{name}.jsonl", b.id), bytes, b.expires_at)
        .await
        .map_err(unavailable)?;
    Ok(id)
}

/// The batch's requests' ids, in the order they were submitted.
async fn custom_ids(store: &Store, b: &ManagedBatch) -> Result<Vec<String>, LvError> {
    let data = store.file_content(&b.input_file_id).await.map_err(unavailable)?;
    Ok(String::from_utf8_lossy(&data)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get("custom_id").and_then(Value::as_str).map(String::from))
        .collect())
}

/// One look at a batch: its progress, and when it has ended, its results and its spend.
async fn follow(state: &Arc<AppState>, store: &Store, b: &ManagedBatch) -> Result<(), LvError> {
    let look = state.engine.batch_look(&b.deployment_id, &b.provider_batch_id).await?;
    let mut progress = progress_of(&look, b);
    if !look.ended() {
        return store.update_batch(&b.id, &progress).await.map_err(unavailable);
    }
    // Only providers other than OpenAI's need the ids given back.
    let ids = if b.provider == "openai" || b.provider == "azure" { Vec::new() } else { custom_ids(store, b).await? };
    let results = state.engine.batch_results(&b.deployment_id, &b.provider_batch_id, &look, &ids).await?;
    let mut usage = Usage::default();
    let (mut ok, mut failed) = (0, 0);
    if let Some(bytes) = &results.output {
        progress.output_file_id = Some(keep_results(store, b, bytes, "output").await?);
        (usage, ok, failed) = usage_of(bytes);
    }
    if let Some(bytes) = &results.errors {
        progress.error_file_id = Some(keep_results(store, b, bytes, "errors").await?);
        failed += usage_of(bytes).2;
    }
    if look.request_counts.is_none() {
        progress.request_counts = json!({"total": ok + failed, "completed": ok, "failed": failed});
    }
    store.update_batch(&b.id, &progress).await.map_err(unavailable)?;
    settle(state, store, b, &progress, usage, ok, failed).await;
    Ok(())
}

/// Records what an ended batch used and counts its cost against budgets, at batch prices, once.
async fn settle(
    state: &Arc<AppState>,
    store: &Store,
    b: &ManagedBatch,
    progress: &BatchProgress,
    usage: Usage,
    ok: u64,
    failed: u64,
) {
    let meta = ExecMeta {
        model_group: b.model_group.clone(),
        deployment_id: b.deployment_id.clone(),
        attempts: 1,
        ..Default::default()
    };
    let context = lv_core::CostContext { service_tier: Some("batches"), ..Default::default() };
    let cost = state.engine.cost(&meta, &usage, &context);
    let total = cost.as_ref().map(|c| c.total);
    let summary = json!({
        "prompt_tokens": usage.prompt_tokens, "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens, "requests_succeeded": ok, "requests_failed": failed,
        "cost": total.map(|c| c.normalize().to_string()),
    });
    match store.settle_batch(&b.id, &summary).await {
        Ok(true) => {}
        // Another instance settled it first.
        Ok(false) => return,
        Err(e) => {
            tracing::error!(error = %e, batch = %b.id, "cannot settle a batch; it will be tried again");
            return;
        }
    }
    let event = UsageEvent {
        request_id: Uuid::now_v7(),
        started_at: b.created_at,
        ended_at: Utc::now(),
        call_type: "batch".into(),
        status: if progress.status == "completed" { "success".into() } else { progress.status.clone() },
        http_status: 200,
        api_key_id: b.key_id,
        user_id: b.user_id,
        team_id: b.team_id,
        project_id: b.project_id,
        organization_id: b.organization_id,
        requested_model: Some(b.model_group.clone()),
        model_group: Some(b.model_group.clone()),
        deployment_id: Some(b.deployment_id.clone()),
        provider: Some(b.provider.clone()),
        upstream_model: Some(b.upstream_model.clone()),
        attempts: 1,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        cost: total,
        cost_breakdown: cost.as_ref().map(|c| json!(c)),
        ..Default::default()
    };
    if let Some(usage) = &state.usage {
        usage.emit(event);
    }
    let entities = lv_store::entities_of(b.key_id, b.user_id, b.team_id, b.project_id, b.organization_id, None, &[])
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    crate::budgets::record_settled(state, entities, &meta, Some(&b.provider), total.unwrap_or(Decimal::ZERO)).await;
    tracing::info!(batch = %b.id, status = %progress.status, ok, failed, "settled a batch");
}

/// Follows up batches until the process ends; instances share them through the database.
pub(crate) fn spawn(state: Arc<AppState>) {
    let Some(store) = state.store.clone() else { return };
    let every = std::time::Duration::from_secs(state.files.batch_poll_secs.max(1));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let due = match store.claim_due_batches(50, every.as_secs_f64()).await {
                Ok(due) => due,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot look for batches to follow up");
                    continue;
                }
            };
            for b in &due {
                if let Err(e) = follow(&state, &store, b).await {
                    tracing::warn!(batch = %b.id, error = %e.message, "cannot follow up a batch; it will be tried again");
                }
            }
            if let Err(e) = store.sweep_files().await {
                tracing::warn!(error = %e, "cannot remove expired files");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_file_is_checked_line_by_line() {
        let good = b"{\"custom_id\":\"a\",\"method\":\"POST\",\"url\":\"/v1/chat/completions\",\"body\":{\"model\":\"gpt\"}}\n\n";
        assert_eq!(batch_lines(good).unwrap().len(), 1);
        let twice = b"{\"custom_id\":\"a\",\"method\":\"POST\",\"url\":\"/v1/chat/completions\",\"body\":{\"model\":\"gpt\"}}\n{\"custom_id\":\"a\",\"method\":\"POST\",\"url\":\"/v1/chat/completions\",\"body\":{\"model\":\"gpt\"}}";
        assert!(batch_lines(twice).unwrap_err().message.contains("used twice"));
        let get =
            b"{\"custom_id\":\"a\",\"method\":\"GET\",\"url\":\"/v1/chat/completions\",\"body\":{\"model\":\"gpt\"}}";
        assert!(batch_lines(get).unwrap_err().message.contains("POST"));
        let elsewhere =
            b"{\"custom_id\":\"a\",\"method\":\"POST\",\"url\":\"/admin/v1/keys\",\"body\":{\"model\":\"gpt\"}}";
        assert!(batch_lines(elsewhere).unwrap_err().message.contains("`url`"));
        assert!(batch_lines(b"not json").unwrap_err().message.contains("line 1"));
        assert!(batch_lines(b"").is_err());
    }

    #[test]
    fn a_results_file_adds_up_what_each_request_used() {
        let results = concat!(
            "{\"custom_id\":\"a\",\"response\":{\"status_code\":200,\"body\":{\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n",
            "{\"custom_id\":\"b\",\"response\":{\"status_code\":200,\"body\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}}\n",
            "{\"custom_id\":\"c\",\"response\":{\"status_code\":400,\"body\":{\"error\":{}}}}\n",
        );
        let (usage, ok, failed) = usage_of(results.as_bytes());
        assert_eq!((usage.prompt_tokens, usage.completion_tokens, usage.total_tokens), (13, 7, 20));
        assert_eq!((ok, failed), (2, 1));
    }
}
