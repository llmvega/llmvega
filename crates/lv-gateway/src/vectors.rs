//! Vector stores (`/v1/vector_stores`) and retrieval (`/v1/rag/ingest`, `/v1/rag/query`).
//!
//! A store belongs to whoever made it, as a file does, and names the embedding model it uses. A file
//! added to it (one uploaded to `/v1/files`) is read as text, cut into overlapping chunks, and each
//! chunk embedded through routing with that model, the caller's access and budgets applying, and
//! kept in PostgreSQL with pgvector. A search embeds its query the same way and answers with the
//! nearest chunks. What embedding costs is recorded against the caller like any request.
//!
//! `/v1/rag/query` is a chat completion that first searches the stores it names with the last
//! thing the user said and gives the model what it found; it passes through metering, plugins,
//! guardrails and prompts as a chat completion.

use std::sync::Arc;

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use lv_router::{ExecMeta, ModelAccess};
use lv_store::{
    AttributeFilter, NewChunk, NewVectorStore, Store, StoreError, UsageEvent, VectorStore, VectorStoreFile,
};
use lv_types::{EmbeddingRequest, ErrorKind, LvError, Usage, embeddings::EmbeddingVector};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    AppState, AuthContext,
    auth::admit,
    files::{owner_of, store_for},
    handlers::{error_response, new_call_id},
};

type St = State<Arc<AppState>>;
type Auth = Extension<Arc<AuthContext>>;

/// OpenAI's defaults, in tokens.
const CHUNK_SIZE: i32 = 800;
const CHUNK_OVERLAP: i32 = 400;
/// Roughly how many characters make a token, for cutting text without a tokenizer.
const CHARS_PER_TOKEN: usize = 4;
/// How many chunks go to the embedding model at once.
const EMBED_BATCH: usize = 64;

fn unavailable(e: StoreError) -> LvError {
    match e {
        StoreError::NotFound => LvError::new(ErrorKind::NotFound, "not found"),
        StoreError::Conflict(m) => LvError::bad_request(m),
        e => {
            tracing::error!(error = %e, "vector stores unavailable");
            LvError::new(ErrorKind::ServiceUnavailable, "vector stores are temporarily unavailable")
        }
    }
}

fn not_found(what: &str, id: &str) -> LvError {
    LvError::new(ErrorKind::NotFound, format!("no {what} with id `{id}`"))
}

/// The caller's store, once vector stores can be used here.
fn vector_store_for(state: &AppState, auth: &AuthContext) -> Result<Store, LvError> {
    let store = store_for(state, auth)?;
    if !state.vectors_enabled.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(LvError::new(
            ErrorKind::ServiceUnavailable,
            "vector stores need the pgvector extension in the database, enabled when the gateway starts",
        ));
    }
    Ok(store)
}

fn respond(state: &AppState, result: Result<Value, LvError>) -> Response {
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(state, &new_call_id(), e),
    }
}

pub(crate) fn store_json(s: &VectorStore) -> Value {
    let total = s.files_in_progress + s.files_completed + s.files_failed + s.files_cancelled;
    json!({
        "id": s.id, "object": "vector_store", "created_at": s.created_at.timestamp(), "name": s.name,
        "usage_bytes": s.usage_bytes,
        "file_counts": {
            "in_progress": s.files_in_progress, "completed": s.files_completed, "failed": s.files_failed,
            "cancelled": s.files_cancelled, "total": total,
        },
        "status": if s.files_in_progress > 0 { "in_progress" } else { "completed" },
        "expires_after": s.expires_after_days.map(|d| json!({"anchor": "last_active_at", "days": d})),
        "expires_at": s.expires_at.map(|t| t.timestamp()),
        "last_active_at": s.last_active_at.timestamp(),
        "metadata": s.metadata.clone().unwrap_or_else(|| json!({})),
        "embedding_model": s.embedding_model,
        "chunking_strategy": chunking_json(s.chunk_size, s.chunk_overlap),
    })
}

fn chunking_json(size: i32, overlap: i32) -> Value {
    json!({"type": "static", "static": {"max_chunk_size_tokens": size, "chunk_overlap_tokens": overlap}})
}

pub(crate) fn file_json(f: &VectorStoreFile) -> Value {
    json!({
        "id": f.file_id, "object": "vector_store.file", "created_at": f.created_at.timestamp(),
        "vector_store_id": f.vector_store_id, "status": f.status, "last_error": f.last_error,
        "usage_bytes": f.usage_bytes, "attributes": f.attributes.clone().unwrap_or_else(|| json!({})),
        "chunking_strategy": chunking_json(f.chunk_size, f.chunk_overlap),
    })
}

/// `{type: auto}` or `{type: static, static: {max_chunk_size_tokens, chunk_overlap_tokens}}`.
fn chunking(v: Option<&Value>, default: (i32, i32)) -> Result<(i32, i32), LvError> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(default) };
    match v.get("type").and_then(Value::as_str) {
        Some("auto") => Ok((CHUNK_SIZE, CHUNK_OVERLAP)),
        Some("static") => {
            let get = |k: &str| v.get("static").and_then(|s| s.get(k)).and_then(Value::as_i64);
            let size = get("max_chunk_size_tokens").unwrap_or(CHUNK_SIZE as i64);
            let overlap = get("chunk_overlap_tokens").unwrap_or(CHUNK_OVERLAP as i64);
            if !(100..=4096).contains(&size) {
                return Err(LvError::bad_request("`max_chunk_size_tokens` is from 100 to 4096"));
            }
            if overlap < 0 || overlap * 2 > size {
                return Err(LvError::bad_request("`chunk_overlap_tokens` is at most half of `max_chunk_size_tokens`"));
            }
            Ok((size as i32, overlap as i32))
        }
        _ => Err(LvError::bad_request("`chunking_strategy.type` is `auto` or `static`")),
    }
}

/// Attributes: at most 16, keys up to 64 characters, values text (up to 512), numbers or true/false.
fn attributes(v: Option<&Value>) -> Result<Option<Value>, LvError> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(None) };
    let obj = v.as_object().ok_or_else(|| LvError::bad_request("`attributes` is an object"))?;
    if obj.len() > 16 {
        return Err(LvError::bad_request("`attributes`: at most 16"));
    }
    for (k, value) in obj {
        let fits = match value {
            Value::String(s) => s.chars().count() <= 512,
            Value::Number(_) | Value::Bool(_) => true,
            _ => false,
        };
        if k.is_empty() || k.chars().count() > 64 || !fits {
            return Err(LvError::bad_request(format!(
                "`attributes.{k}`: text up to 512 characters, a number or true/false"
            )));
        }
    }
    Ok(Some(v.clone()))
}

/// Metadata: at most 16 keys up to 64 characters, each with text up to 512.
fn metadata(v: Option<&Value>) -> Result<Option<Value>, LvError> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(None) };
    let obj = v.as_object().ok_or_else(|| LvError::bad_request("`metadata` is an object"))?;
    let fits = obj.len() <= 16
        && obj.iter().all(|(k, v)| k.chars().count() <= 64 && v.as_str().is_some_and(|s| s.chars().count() <= 512));
    if !fits {
        return Err(LvError::bad_request("`metadata`: at most 16 keys up to 64 characters, each with text up to 512"));
    }
    Ok(Some(v.clone()))
}

/// `{anchor: last_active_at, days}`.
fn expiry(v: Option<&Value>) -> Result<Option<i32>, LvError> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(None) };
    if v.get("anchor").and_then(Value::as_str) != Some("last_active_at") {
        return Err(LvError::bad_request("`expires_after.anchor` is `last_active_at`"));
    }
    match v.get("days").and_then(Value::as_i64) {
        Some(d) if (1..=365).contains(&d) => Ok(Some(d as i32)),
        _ => Err(LvError::bad_request("`expires_after.days` is from 1 to 365")),
    }
}

/// Cuts text into chunks of about `size` tokens, each starting `overlap` tokens before the last
/// ended, at spaces where it can.
pub(crate) fn chunk(text: &str, size: usize, overlap: usize) -> Vec<String> {
    let max = (size * CHARS_PER_TOKEN).max(1);
    let back = overlap * CHARS_PER_TOKEN;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let at = |i: usize| if i >= n { text.len() } else { chars[i].0 };
    let mut out = Vec::new();
    let mut start = 0;
    while start < n {
        let mut end = (start + max).min(n);
        if end < n {
            // Back to the last space in the second half of the chunk, if there is one.
            if let Some(space) = (start + max / 2..end).rev().find(|&i| chars[i].1.is_whitespace()) {
                end = space + 1;
            }
        }
        let piece = text[at(start)..at(end)].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        if end >= n {
            break;
        }
        let mut next = end.saturating_sub(back).max(start + 1);
        // Forward to the start of a word.
        while next < end && next > 0 && !chars[next - 1].1.is_whitespace() {
            next += 1;
        }
        start = if next >= end { end } else { next };
    }
    out
}

/// Records what embedding cost, against the caller, like a request.
pub(crate) async fn charge(
    state: &Arc<AppState>,
    auth: &AuthContext,
    meta: &ExecMeta,
    (call_type, usage, context): (&str, &Usage, &lv_pricing::CostContext<'_>),
    started: chrono::DateTime<Utc>,
) {
    let cost = state.engine.cost(meta, usage, context);
    let total = cost.as_ref().map(|c| c.total);
    let (provider, upstream_model) = state.engine.deployment_target(meta).unzip();
    let event = UsageEvent {
        request_id: Uuid::now_v7(),
        started_at: started,
        ended_at: Utc::now(),
        call_type: call_type.into(),
        status: "success".into(),
        http_status: 200,
        api_key_id: auth.key_id,
        user_id: auth.user_id,
        team_id: auth.team_id,
        project_id: auth.project_id,
        organization_id: auth.organization_id,
        requested_model: Some(meta.model_group.clone()),
        model_group: Some(meta.model_group.clone()),
        deployment_id: Some(meta.deployment_id.clone()),
        provider: provider.clone(),
        upstream_model,
        attempts: meta.attempts,
        prompt_tokens: usage.prompt_tokens,
        cost: total,
        cost_breakdown: cost.as_ref().map(|c| json!(c)),
        tags: vec!["vector_store".into()],
        ..Default::default()
    };
    if let Some(usage) = &state.usage {
        usage.emit(event);
    }
    let entities = lv_store::entities_of(
        auth.key_id,
        auth.user_id,
        auth.team_id,
        auth.project_id,
        auth.organization_id,
        None,
        &[],
    )
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    crate::budgets::record_settled(state, entities, meta, provider.as_deref(), total.unwrap_or(Decimal::ZERO)).await;
}

/// Embeds texts with a store's model, as the caller may, and records the cost.
async fn embed(
    state: &Arc<AppState>,
    auth: &AuthContext,
    access: &ModelAccess,
    model: &str,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, LvError> {
    let mut out = Vec::with_capacity(texts.len());
    for group in texts.chunks(EMBED_BATCH) {
        let started = Utc::now();
        let req = EmbeddingRequest::from_openai(json!({"model": model, "input": group, "encoding_format": "float"}))?;
        let done = state.engine.embed(&req, access).await?;
        charge(state, auth, &done.meta, ("embedding", &done.output.usage, &Default::default()), started).await;
        if done.output.data.len() != group.len() {
            return Err(LvError::new(
                ErrorKind::ApiConnection,
                "the embedding model answered for fewer texts than it was sent",
            ));
        }
        for v in done.output.data {
            match v {
                EmbeddingVector::Float(f) if !f.is_empty() => out.push(f),
                _ => {
                    return Err(LvError::new(
                        ErrorKind::ApiConnection,
                        "the embedding model's answer is not a list of numbers",
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// Reads a file's text, cuts it, embeds the chunks and stores them; or marks the file failed.
pub(crate) async fn ingest(
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    access: ModelAccess,
    vs: VectorStore,
    file: VectorStoreFile,
    content: Vec<u8>,
) -> VectorStoreFile {
    let Some(store) = state.store.clone() else { return file };
    let result: Result<(), (String, String)> = async {
        let text = match (&state.vector_ocr_model, crate::ocr::media_type(&file.filename)) {
            // PDFs, documents and images are read by the OCR model, where there is one.
            (Some(model), Some(_)) => read_document(&state, &auth, model, &file.filename, &content).await?,
            (ocr, _) => String::from_utf8(content).map_err(|_| {
                let why = match ocr {
                    Some(_) => "this file is neither UTF-8 text nor a PDF, document or image",
                    None => {
                        "this file is not UTF-8 text, and no OCR model (`vector_stores.ocr_model`) is set to read it"
                    }
                };
                ("unsupported_file".to_string(), why.to_string())
            })?,
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let pieces = chunk(text, file.chunk_size as usize, file.chunk_overlap as usize);
        if pieces.is_empty() {
            return Err(("invalid_file".into(), "the file has no text".into()));
        }
        let vectors = embed(&state, &auth, &access, &vs.embedding_model, &pieces)
            .await
            .map_err(|e| ("server_error".to_string(), format!("embedding failed: {}", e.message)))?;
        let usage_bytes = pieces.iter().map(|p| p.len() as i64).sum();
        let chunks: Vec<NewChunk> =
            pieces.into_iter().zip(vectors).map(|(content, embedding)| NewChunk { content, embedding }).collect();
        store
            .complete_vector_store_file(&vs.id, &file.file_id, &chunks, usage_bytes)
            .await
            .map_err(|e| ("server_error".to_string(), e.to_string()))?;
        Ok(())
    }
    .await;
    if let Err((code, message)) = result {
        tracing::warn!(vector_store = %vs.id, file = %file.file_id, %code, %message, "a file could not be added to a vector store");
        if let Err(e) = store.fail_vector_store_file(&vs.id, &file.file_id, &code, &message).await {
            tracing::error!(error = %e, "cannot mark a vector store file failed");
        }
    }
    store.get_vector_store_file(&vs.id, &file.file_id).await.unwrap_or(file)
}

/// A document's text, read through the OCR model as the caller may use it, and paid for.
async fn read_document(
    state: &Arc<AppState>,
    auth: &AuthContext,
    model: &str,
    filename: &str,
    content: &[u8],
) -> Result<String, (String, String)> {
    let refused = |e: LvError| ("unsupported_file".to_string(), format!("reading it needs `{model}`: {}", e.message));
    auth.check_model(model).map_err(refused)?;
    crate::metering::counts_as_call(auth);
    let access = admit(state, auth, model, None).await.map_err(refused)?;
    let started = Utc::now();
    let read = crate::ocr::read(state, &access, model, filename, content)
        .await
        .map_err(|e| ("server_error".to_string(), format!("reading its text failed: {}", e.message)))?;
    let context = lv_pricing::CostContext { pages: read.pages, ..Default::default() };
    charge(state, auth, &read.meta, ("ocr", &Usage::default(), &context), started).await;
    Ok(read.text)
}

/// How a file is added: its attributes and chunking as asked for, and whether to wait for it.
#[derive(Default)]
struct Adding<'a> {
    attributes: Option<&'a Value>,
    chunking_strategy: Option<&'a Value>,
    wait: bool,
}

/// Adds one of the caller's files to a store: checked and marked in progress here, then ingested
/// in the background or waited for.
async fn add_file(
    state: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    store: &Store,
    vs: &VectorStore,
    file_id: &str,
    how: Adding<'_>,
) -> Result<VectorStoreFile, LvError> {
    let wait = how.wait;
    let attrs = attributes(how.attributes)?;
    let (size, overlap) = chunking(how.chunking_strategy, (vs.chunk_size, vs.chunk_overlap))?;
    let managed = store.get_file(file_id).await.map_err(|e| match e {
        StoreError::NotFound => not_found("file", file_id),
        e => unavailable(e),
    })?;
    let content = store.file_content(file_id).await.map_err(unavailable)?;
    crate::metering::counts_as_call(auth);
    let access = admit(state, auth, &vs.embedding_model, None).await?;
    auth.check_model(&vs.embedding_model)?;
    let row = store
        .add_vector_store_file(&vs.id, file_id, &managed.filename, attrs.as_ref(), size, overlap)
        .await
        .map_err(unavailable)?;
    let job = ingest(state.clone(), auth.clone(), access, vs.clone(), row.clone(), content);
    if wait {
        return Ok(job.await);
    }
    tokio::spawn(job);
    Ok(row)
}

// ---------------------------------------------------------------------------------------------
// Stores
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<i64>,
    order: Option<String>,
    after: Option<String>,
    filter: Option<String>,
}

fn page(data: Vec<Value>, more: bool, id_of: impl Fn(&Value) -> Option<String>) -> Value {
    json!({
        "object": "list",
        "first_id": data.first().and_then(&id_of),
        "last_id": data.last().and_then(&id_of),
        "has_more": more,
        "data": data,
    })
}

fn limit_of(q: &ListQuery) -> Result<i64, LvError> {
    match q.limit {
        None => Ok(20),
        Some(l) if (1..=100).contains(&l) => Ok(l),
        Some(_) => Err(LvError::bad_request("`limit` is from 1 to 100")),
    }
}

async fn create_store(
    state: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    store: &Store,
    body: &Map<String, Value>,
) -> Result<VectorStore, LvError> {
    let model = match body.get("embedding_model") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        Some(v) if !v.is_null() => return Err(LvError::bad_request("`embedding_model` is a model's name")),
        _ => state.vector_embedding_model.clone().ok_or_else(|| {
            LvError::bad_request("name an `embedding_model`: no `vector_stores.embedding_model` is configured")
        })?,
    };
    auth.check_model(&model)?;
    let name = match body.get("name") {
        Some(Value::String(n)) if n.chars().count() <= 256 => Some(n.clone()),
        Some(v) if !v.is_null() => return Err(LvError::bad_request("`name` is text up to 256 characters")),
        _ => None,
    };
    let (chunk_size, chunk_overlap) = chunking(body.get("chunking_strategy"), (CHUNK_SIZE, CHUNK_OVERLAP))?;
    let new = NewVectorStore {
        id: format!("vs_lv_{}", Uuid::new_v4().simple()),
        owner: owner_of(auth),
        name,
        embedding_model: model,
        metadata: metadata(body.get("metadata"))?,
        chunk_size,
        chunk_overlap,
        expires_after_days: expiry(body.get("expires_after"))?,
    };
    store.create_vector_store(&new).await.map_err(unavailable)
}

pub(crate) async fn create(State(state): St, Extension(auth): Auth, body: Bytes) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let body = object(&body)?;
        let file_ids: Vec<String> = match body.get("file_ids") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(a)) if a.len() <= 500 => a
                .iter()
                .map(|v| v.as_str().map(String::from).ok_or_else(|| LvError::bad_request("`file_ids` are ids")))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(LvError::bad_request("`file_ids`: at most 500 ids")),
        };
        let vs = create_store(&state, &auth, &store, &body).await?;
        for id in &file_ids {
            add_file(&state, &auth, &store, &vs, id, Adding::default()).await?;
        }
        let vs = store.get_vector_store(&vs.id).await.map_err(unavailable)?;
        Ok(store_json(&vs))
    }
    .await;
    respond(&state, result)
}

fn object(body: &Bytes) -> Result<Map<String, Value>, LvError> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(LvError::bad_request("the request body is a JSON object")),
    }
}

pub(crate) async fn list(State(state): St, Extension(auth): Auth, Query(q): Query<ListQuery>) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let newest_first = q.order.as_deref() != Some("asc");
        let (rows, more) =
            store.list_vector_stores(q.after.as_deref(), limit_of(&q)?, newest_first).await.map_err(unavailable)?;
        let data = rows.iter().map(store_json).collect();
        Ok(page(data, more, |v| v["id"].as_str().map(String::from)))
    }
    .await;
    respond(&state, result)
}

async fn owned(store: &Store, id: &str) -> Result<VectorStore, LvError> {
    store.get_vector_store(id).await.map_err(|e| match e {
        StoreError::NotFound => not_found("vector store", id),
        e => unavailable(e),
    })
}

pub(crate) async fn get(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        Ok(store_json(&owned(&store, &id).await?))
    }
    .await;
    respond(&state, result)
}

pub(crate) async fn update(State(state): St, Extension(auth): Auth, Path(id): Path<String>, body: Bytes) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let body = object(&body)?;
        owned(&store, &id).await?;
        let name = match body.get("name") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(n)) if n.chars().count() <= 256 => Some(Some(n.clone())),
            Some(_) => return Err(LvError::bad_request("`name` is text up to 256 characters")),
        };
        let meta = body.get("metadata").map(|v| metadata(Some(v))).transpose()?;
        let exp = body.get("expires_after").map(|v| expiry(Some(v))).transpose()?;
        let vs = store.update_vector_store(&id, name, meta, exp).await.map_err(unavailable)?;
        Ok(store_json(&vs))
    }
    .await;
    respond(&state, result)
}

pub(crate) async fn delete(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        if !store.delete_vector_store(&id).await.map_err(unavailable)? {
            return Err(not_found("vector store", &id));
        }
        Ok(json!({"id": id, "object": "vector_store.deleted", "deleted": true}))
    }
    .await;
    respond(&state, result)
}

// ---------------------------------------------------------------------------------------------
// Files in a store
// ---------------------------------------------------------------------------------------------

pub(crate) async fn add(State(state): St, Extension(auth): Auth, Path(id): Path<String>, body: Bytes) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let body = object(&body)?;
        let vs = owned(&store, &id).await?;
        let file_id = body
            .get("file_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LvError::bad_request("`file_id` is required"))?;
        let f = add_file(
            &state,
            &auth,
            &store,
            &vs,
            file_id,
            Adding {
                attributes: body.get("attributes"),
                chunking_strategy: body.get("chunking_strategy"),
                wait: false,
            },
        )
        .await?;
        Ok(file_json(&f))
    }
    .await;
    respond(&state, result)
}

pub(crate) async fn list_files(
    State(state): St,
    Extension(auth): Auth,
    Path(id): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        owned(&store, &id).await?;
        if let Some(f) = q.filter.as_deref()
            && !["in_progress", "completed", "failed", "cancelled"].contains(&f)
        {
            return Err(LvError::bad_request("`filter` is in_progress, completed, failed or cancelled"));
        }
        let (rows, more) = store
            .list_vector_store_files(&id, q.filter.as_deref(), q.after.as_deref(), limit_of(&q)?)
            .await
            .map_err(unavailable)?;
        Ok(page(rows.iter().map(file_json).collect(), more, |v| v["id"].as_str().map(String::from)))
    }
    .await;
    respond(&state, result)
}

async fn owned_file(store: &Store, id: &str, file_id: &str) -> Result<VectorStoreFile, LvError> {
    owned(store, id).await?;
    store.get_vector_store_file(id, file_id).await.map_err(|e| match e {
        StoreError::NotFound => not_found("file in this vector store", file_id),
        e => unavailable(e),
    })
}

pub(crate) async fn get_file(
    State(state): St,
    Extension(auth): Auth,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        Ok(file_json(&owned_file(&store, &id, &file_id).await?))
    }
    .await;
    respond(&state, result)
}

pub(crate) async fn file_content(
    State(state): St,
    Extension(auth): Auth,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let f = owned_file(&store, &id, &file_id).await?;
        let chunks = store.vector_store_file_chunks(&id, &file_id).await.map_err(unavailable)?;
        let data: Vec<Value> = chunks.into_iter().map(|text| json!({"type": "text", "text": text})).collect();
        Ok(json!({
            "file_id": f.file_id, "filename": f.filename, "attributes": f.attributes.clone().unwrap_or_else(|| json!({})),
            "content": data,
        }))
    }
    .await;
    respond(&state, result)
}

pub(crate) async fn remove_file(
    State(state): St,
    Extension(auth): Auth,
    Path((id, file_id)): Path<(String, String)>,
) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        owned(&store, &id).await?;
        if !store.remove_vector_store_file(&id, &file_id).await.map_err(unavailable)? {
            return Err(not_found("file in this vector store", &file_id));
        }
        Ok(json!({"id": file_id, "object": "vector_store.file.deleted", "deleted": true}))
    }
    .await;
    respond(&state, result)
}

// ---------------------------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------------------------

/// What a search asks for.
pub(crate) struct Search {
    pub query: String,
    pub limit: i64,
    pub filter: Option<AttributeFilter>,
    pub threshold: Option<f64>,
}

impl Search {
    pub(crate) fn read(body: &Map<String, Value>, default_limit: i64) -> Result<Self, LvError> {
        let query = match body.get("query") {
            Some(Value::String(q)) if !q.trim().is_empty() => q.clone(),
            Some(Value::Array(a)) if !a.is_empty() && a.iter().all(Value::is_string) => {
                a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
            }
            _ => return Err(LvError::bad_request("`query` is text, or a list of texts")),
        };
        Self::with(query, body, default_limit)
    }

    fn with(query: String, body: &Map<String, Value>, default_limit: i64) -> Result<Self, LvError> {
        let limit = match body.get("max_num_results").or_else(|| body.get("top_k")) {
            None | Some(Value::Null) => default_limit,
            Some(v) => v
                .as_i64()
                .filter(|n| (1..=50).contains(n))
                .ok_or_else(|| LvError::bad_request("`max_num_results` is from 1 to 50"))?,
        };
        let filter = match body.get("filters") {
            None | Some(Value::Null) => None,
            Some(f) => Some(AttributeFilter::parse(f).map_err(|e| LvError::bad_request(format!("`filters`: {e}")))?),
        };
        let threshold = match body
            .get("ranking_options")
            .and_then(|r| r.get("score_threshold"))
            .or_else(|| body.get("score_threshold"))
        {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_f64()
                    .filter(|t| (0.0..=1.0).contains(t))
                    .ok_or_else(|| LvError::bad_request("`score_threshold` is from 0 to 1"))?,
            ),
        };
        Ok(Self { query, limit, filter, threshold })
    }
}

/// Searches stores the caller owns, which must share one embedding model.
pub(crate) async fn search_stores(
    state: &Arc<AppState>,
    auth: &Arc<AuthContext>,
    store: &Store,
    ids: &[String],
    s: &Search,
) -> Result<Vec<lv_store::ChunkHit>, LvError> {
    let mut model: Option<String> = None;
    for id in ids {
        let vs = owned(store, id).await?;
        match &model {
            Some(m) if *m != vs.embedding_model => {
                return Err(LvError::bad_request(
                    "the vector stores searched together must use the same embedding model",
                ));
            }
            _ => model = Some(vs.embedding_model.clone()),
        }
    }
    let model = model.ok_or_else(|| LvError::bad_request("name at least one vector store"))?;
    crate::metering::counts_as_call(auth);
    let access = admit(state, auth, &model, None).await?;
    auth.check_model(&model)?;
    let query = embed(state, auth, &access, &model, std::slice::from_ref(&s.query)).await?.pop().unwrap_or_default();
    let mut hits = store.search_vector_stores(ids, &query, s.filter.as_ref(), s.limit).await.map_err(unavailable)?;
    if let Some(t) = s.threshold {
        hits.retain(|h| h.score >= t);
    }
    for id in ids {
        if let Err(e) = store.touch_vector_store(id).await {
            tracing::warn!(error = %e, "cannot mark a vector store used");
        }
    }
    Ok(hits)
}

pub(crate) fn hit_json(h: &lv_store::ChunkHit) -> Value {
    json!({
        "file_id": h.file_id, "filename": h.filename, "score": h.score,
        "attributes": h.attributes.clone().unwrap_or_else(|| json!({})),
        "content": [{"type": "text", "text": h.content}],
    })
}

pub(crate) async fn search(State(state): St, Extension(auth): Auth, Path(id): Path<String>, body: Bytes) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let body = object(&body)?;
        let s = Search::read(&body, 10)?;
        let hits = search_stores(&state, &auth, &store, std::slice::from_ref(&id), &s).await?;
        Ok(json!({
            "object": "vector_store.search_results.page", "search_query": [s.query],
            "data": hits.iter().map(hit_json).collect::<Vec<_>>(), "has_more": false, "next_page": null,
        }))
    }
    .await;
    respond(&state, result)
}

// ---------------------------------------------------------------------------------------------
// Retrieval
// ---------------------------------------------------------------------------------------------

/// `/v1/rag/ingest`: a file (one uploaded, or `text` given here) added to a store (one named, or a
/// new one), waited for.
pub(crate) async fn rag_ingest(State(state): St, Extension(auth): Auth, body: Bytes) -> Response {
    let result = async {
        let store = vector_store_for(&state, &auth)?;
        let body = object(&body)?;
        let file_id = match (body.get("file_id").and_then(Value::as_str), body.get("text").and_then(Value::as_str)) {
            (Some(id), None) => id.to_string(),
            (None, Some(text)) => {
                if text.len() > state.files.max_bytes {
                    return Err(LvError::bad_request("`text` is larger than files may be"));
                }
                let filename = body.get("filename").and_then(Value::as_str).unwrap_or("text.txt");
                let id = format!("file-lv-{}", Uuid::new_v4().simple());
                let expires = Utc::now() + Duration::days(state.files.retention_days);
                store
                    .create_file(&id, &owner_of(&auth), "assistants", filename, text.as_bytes(), expires)
                    .await
                    .map_err(unavailable)?;
                id
            }
            _ => return Err(LvError::bad_request("give either `file_id` or `text`")),
        };
        let vs = match body.get("vector_store_id").and_then(Value::as_str) {
            Some(id) => owned(&store, id).await?,
            None => {
                let mut fresh = Map::new();
                for k in ["embedding_model", "chunking_strategy", "metadata", "expires_after"] {
                    if let Some(v) = body.get(k) {
                        fresh.insert(k.into(), v.clone());
                    }
                }
                if let Some(n) = body.get("vector_store_name") {
                    fresh.insert("name".into(), n.clone());
                }
                create_store(&state, &auth, &store, &fresh).await?
            }
        };
        let f = add_file(
            &state,
            &auth,
            &store,
            &vs,
            &file_id,
            Adding { attributes: body.get("attributes"), chunking_strategy: body.get("chunking_strategy"), wait: true },
        )
        .await?;
        Ok(json!({
            "object": "rag.ingestion", "vector_store_id": vs.id, "file_id": f.file_id, "status": f.status,
            "chunks": f.chunks, "last_error": f.last_error,
        }))
    }
    .await;
    respond(&state, result)
}

/// The text of the last thing the user said.
fn last_user_text(messages: &[Value]) -> Option<String> {
    let m = messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
    match m.get("content")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let text: Vec<&str> = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            (!text.is_empty()).then(|| text.join("\n"))
        }
        _ => None,
    }
    .filter(|t| !t.trim().is_empty())
}

/// What the model is told it found.
pub(crate) fn context_message(hits: &[lv_store::ChunkHit]) -> Value {
    let mut text = String::from(
        "Answer using the passages below where they are relevant, and say when they do not answer the question. \
         Each passage names the file it comes from.\n",
    );
    for (i, h) in hits.iter().enumerate() {
        text.push_str(&format!("\n[{}] ({})\n{}\n", i + 1, h.filename, h.content));
    }
    json!({"role": "system", "content": text})
}

/// `/v1/rag/query`: a chat completion answered with what the named stores hold.
pub(crate) async fn rag_query(State(state): St, Extension(auth): Auth, headers: HeaderMap, body: Bytes) -> Response {
    let prepared = async {
        let store = vector_store_for(&state, &auth)?;
        let mut body = object(&body)?;
        let config = match body.remove("retrieval_config") {
            Some(Value::Object(c)) => c,
            None | Some(Value::Null) => Map::new(),
            Some(_) => return Err(LvError::bad_request("`retrieval_config` is an object")),
        };
        let ids_value = config
            .get("vector_store_ids")
            .cloned()
            .or_else(|| config.get("vector_store_id").map(|v| json!([v])))
            .or_else(|| body.remove("vector_store_ids"))
            .ok_or_else(|| LvError::bad_request("name the stores to search in `retrieval_config.vector_store_ids`"))?;
        let ids: Vec<String> = ids_value
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 10)
            .and_then(|a| a.iter().map(|v| v.as_str().map(String::from)).collect())
            .ok_or_else(|| LvError::bad_request("`vector_store_ids`: from 1 to 10 ids"))?;
        let messages = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        let query =
            last_user_text(&messages).ok_or_else(|| LvError::bad_request("there is no user message to search with"))?;
        let s = Search::with(query, &config, 5)?;
        let hits = search_stores(&state, &auth, &store, &ids, &s).await?;
        if !hits.is_empty() {
            // After the request's own system messages, before the conversation.
            let at = messages
                .iter()
                .position(|m| !matches!(m.get("role").and_then(Value::as_str), Some("system" | "developer")))
                .unwrap_or(messages.len());
            let mut messages = messages;
            messages.insert(at, context_message(&hits));
            body.insert("messages".into(), Value::Array(messages));
        }
        Ok((body, hits))
    }
    .await;
    let (body, hits) = match prepared {
        Ok(p) => p,
        Err(e) => return error_response(&state, &new_call_id(), e),
    };
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let bytes = Bytes::from(serde_json::to_vec(&Value::Object(body)).unwrap_or_default());
    let mut response =
        crate::handlers::chat_completions(State(state.clone()), Extension(auth.clone()), headers, bytes).await;
    if let Ok(v) = HeaderValue::from_str(&hits.len().to_string()) {
        response.headers_mut().insert("x-llmvega-retrieved", v);
    }
    if stream || !response.status().is_success() {
        return response;
    }
    // A whole answer also says what it was given.
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return error_response(
            &state,
            &new_call_id(),
            LvError::new(ErrorKind::ApiConnection, "the answer could not be read"),
        );
    };
    let Ok(Value::Object(mut answer)) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    answer.insert("search_results".into(), Value::Array(hits.iter().map(hit_json).collect()));
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(serde_json::to_vec(&Value::Object(answer)).unwrap_or_default()))
}

/// Removes expired stores now and then.
pub(crate) fn spawn(state: Arc<AppState>) {
    let Some(store) = state.store.clone().filter(|_| state.vectors_enabled.load(std::sync::atomic::Ordering::Relaxed))
    else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            match store.sweep_vector_stores().await {
                Ok(0) => {}
                Ok(n) => tracing::info!(removed = n, "removed expired vector stores"),
                Err(e) => tracing::warn!(error = %e, "cannot remove expired vector stores"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_into_overlapping_chunks_at_spaces() {
        let words: Vec<String> = (0..300).map(|i| format!("w{i:03}")).collect();
        let text = words.join(" ");
        // 100 tokens is about 400 characters; each word with its space is 5.
        let chunks = chunk(&text, 100, 25);
        assert!(chunks.len() > 3, "{}", chunks.len());
        for c in &chunks {
            assert!(c.len() <= 400, "{}", c.len());
            assert!(c.starts_with('w') && c.split(' ').all(|w| w.len() == 4), "cut inside a word: {c}");
        }
        // Each chunk starts within the one before it.
        let first_of_second = chunks[1].split(' ').next().unwrap();
        assert!(chunks[0].contains(first_of_second));
        assert_eq!(chunks.last().unwrap().split(' ').next_back(), Some("w299"));
        assert_eq!(chunk("short text", 100, 0), vec!["short text"]);
        assert!(chunk("   ", 100, 10).is_empty());
        // Text without spaces is still cut, and nothing is lost.
        let solid = "x".repeat(1000);
        let pieces = chunk(&solid, 100, 0);
        assert_eq!(pieces.iter().map(String::len).sum::<usize>(), 1000);
        let multibyte = "é".repeat(500);
        assert!(!chunk(&multibyte, 100, 10).is_empty());
    }

    #[test]
    fn retrieval_reads_the_last_thing_the_user_said() {
        let m = vec![
            json!({"role": "user", "content": "first"}),
            json!({"role": "assistant", "content": "ok"}),
            json!({"role": "user", "content": [{"type": "text", "text": "refund"}, {"type": "image_url"}]}),
        ];
        assert_eq!(last_user_text(&m).as_deref(), Some("refund"));
        assert!(last_user_text(&[json!({"role": "system", "content": "x"})]).is_none());
        for bad in [json!({"type": "static", "static": {"max_chunk_size_tokens": 50}}), json!({"type": "x"})] {
            assert!(chunking(Some(&bad), (800, 400)).is_err());
        }
        assert_eq!(
            chunking(
                Some(&json!({"type": "static", "static": {"max_chunk_size_tokens": 200, "chunk_overlap_tokens": 0}})),
                (1, 1)
            )
            .unwrap(),
            (200, 0)
        );
    }
}
