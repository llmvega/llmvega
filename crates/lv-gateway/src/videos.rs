//! The OpenAI Videos API (`/v1/videos`), for deployments that offer it.
//!
//! Making a video is routed like any model call: the model's access, budgets and limits are
//! checked, and the request goes to one of its deployments with the model rewritten. The video is
//! then held here, bound to its owner, and every later look, remix, download or deletion goes to
//! the deployment that made it. Instances share following videos up; when one completes, what it
//! cost (its seconds at `output_cost_per_second`) is recorded and counted against budgets, once. A
//! video that fails costs nothing.

use std::sync::Arc;

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::header,
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use futures::StreamExt;
use lv_core::{FormValue, ForwardBody, NativeBody};
use lv_router::ExecMeta;
use lv_store::{NewVideo, Store, StoreError, UsageEvent, Video, VideoProgress};
use lv_types::{ErrorKind, LvError, Usage};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    AppState, AuthContext,
    files::{owner_of, store_for},
    handlers::{error_response, new_call_id, read_form},
};

type St = State<Arc<AppState>>;
type Auth = Extension<Arc<AuthContext>>;

/// The model a request that names none makes its video with, as OpenAI's API does.
const DEFAULT_MODEL: &str = "sora-2";
/// What a finished video can be downloaded as.
const VARIANTS: [&str; 3] = ["video", "thumbnail", "spritesheet"];
/// The longest prompt taken.
const MAX_PROMPT: usize = 32_000;

fn unavailable(e: StoreError) -> LvError {
    tracing::error!(error = %e, "videos unavailable");
    LvError::new(ErrorKind::ServiceUnavailable, "videos are temporarily unavailable")
}

fn not_found(id: &str) -> LvError {
    LvError::new(ErrorKind::NotFound, format!("no video with id `{id}`"))
}

fn respond(state: &AppState, result: Result<Value, LvError>) -> Response {
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(state, &new_call_id(), e),
    }
}

/// A video as OpenAI's API shows one, with `cost` once it has been settled.
fn video_json(v: &Video) -> Value {
    json!({
        "id": v.id, "object": "video", "model": v.model_group, "status": v.status, "progress": v.progress,
        "created_at": v.created_at.timestamp(), "completed_at": v.completed_at.map(|t| t.timestamp()),
        "expires_at": v.expires_at.timestamp(), "seconds": v.seconds, "size": v.size, "prompt": v.prompt,
        "remixed_from_video_id": v.remixed_from, "error": v.error,
        "cost": v.cost.map(|c| c.normalize().to_string()),
    })
}

/// A number of seconds or a size, which OpenAI's API gives as a string.
fn text_of(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// How a video stands, from the provider's video object.
fn progress_of(provider: &Value, v: Option<&Video>) -> VideoProgress {
    let status = provider
        .get("status")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| v.map(|v| v.status.clone()))
        .unwrap_or_else(|| "queued".into());
    let progress = provider.get("progress").and_then(Value::as_i64).map(|p| p.clamp(0, 100) as i32);
    VideoProgress {
        progress: progress.unwrap_or_else(|| if status == "completed" { 100 } else { v.map_or(0, |v| v.progress) }),
        status,
        seconds: text_of(provider.get("seconds")),
        size: text_of(provider.get("size")),
        error: provider.get("error").filter(|e| !e.is_null()).cloned(),
    }
}

async fn collect(mut stream: impl futures::Stream<Item = Result<Bytes, LvError>> + Unpin) -> Result<Vec<u8>, LvError> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

fn video_object(bytes: &[u8]) -> Result<Value, LvError> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|_| LvError::new(ErrorKind::ApiConnection, "the provider's video could not be read"))?;
    if v.get("id").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Err(LvError::new(ErrorKind::ApiConnection, "the provider's answer named no video"));
    }
    Ok(v)
}

/// The prompt and the rest of a request's fields, checked.
fn check_prompt(params: &Map<String, Value>) -> Result<String, LvError> {
    let prompt = params.get("prompt").and_then(Value::as_str).unwrap_or_default();
    if prompt.trim().is_empty() {
        return Err(LvError::bad_request("`prompt` is required").with_param("prompt"));
    }
    if prompt.len() > MAX_PROMPT {
        return Err(LvError::bad_request(format!("`prompt` is at most {MAX_PROMPT} characters")).with_param("prompt"));
    }
    Ok(prompt.to_string())
}

// ---------------------------------------------------------------------------------------------
// Making videos
// ---------------------------------------------------------------------------------------------

/// `POST /v1/videos`, as JSON or as a form (with an `input_reference` image).
pub(crate) async fn create(State(state): St, Extension(auth): Auth, request: Request) -> Response {
    let result = create_inner(&state, &auth, request).await;
    respond(&state, result)
}

async fn create_inner(state: &Arc<AppState>, auth: &AuthContext, request: Request) -> Result<Value, LvError> {
    let store = store_for(state, auth)?;
    let is_form = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("multipart/form-data"));
    let (params, body) = if is_form {
        let form = Multipart::from_request(request, &())
            .await
            .map_err(|e| LvError::bad_request(format!("invalid multipart body: {e}")))?;
        let mut fields = read_form(form).await?;
        if !fields.iter().any(|(n, _)| n == "model") {
            fields.push(("model".into(), FormValue::Text(DEFAULT_MODEL.into())));
        }
        let params: Map<String, Value> = fields
            .iter()
            .filter_map(|(n, v)| match v {
                FormValue::Text(t) => Some((n.clone(), Value::String(t.clone()))),
                FormValue::File { .. } => None,
            })
            .collect();
        (params, ForwardBody::Multipart(fields))
    } else {
        let bytes = Bytes::from_request(request, &()).await.map_err(|e| LvError::bad_request(e.to_string()))?;
        let Ok(Value::Object(mut params)) = serde_json::from_slice::<Value>(&bytes) else {
            return Err(LvError::bad_request("the body must be a JSON object or a form"));
        };
        params.entry("model").or_insert_with(|| json!(DEFAULT_MODEL));
        (params.clone(), ForwardBody::Json(Value::Object(params)))
    };
    let model = params.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
    let prompt = check_prompt(&params)?;
    auth.check_model(&model)?;
    if crate::guardrails::apply_to(state, auth, &model) {
        // They do not look at video prompts yet, so videos are refused where they would apply.
        return Err(LvError::bad_request(
            "guardrails apply to this key or model, and they cannot look at video prompts yet, so videos are not allowed here",
        ));
    }
    crate::metering::counts_as_call(auth);
    let access = crate::auth::admit(state, auth, &model, Some(&Value::Object(params.clone()))).await?;
    let out = state.engine.forward(&model, "videos", &body, &access).await?;
    let made = video_object(&collect(out.response.body).await?)?;
    let row = keep(state, &store, auth, &out.meta, &made, &params, (&prompt, None)).await?;
    Ok(video_json(&row))
}

/// Holds a video the provider has started, as the caller's.
async fn keep(
    state: &AppState,
    store: &Store,
    auth: &AuthContext,
    meta: &ExecMeta,
    made: &Value,
    asked: &Map<String, Value>,
    (prompt, remixed_from): (&str, Option<&Video>),
) -> Result<Video, LvError> {
    let (provider, upstream_model) = match remixed_from {
        Some(v) => (v.provider.clone(), v.upstream_model.clone()),
        None => state.engine.deployment_target(meta).unwrap_or_default(),
    };
    let p = progress_of(made, None);
    store
        .create_video(&NewVideo {
            id: format!("video_lv_{}", Uuid::new_v4().simple()),
            owner: owner_of(auth),
            model_group: meta.model_group.clone(),
            deployment_id: meta.deployment_id.clone(),
            provider,
            upstream_model,
            upstream_id: made["id"].as_str().unwrap_or_default().to_string(),
            status: p.status,
            progress: p.progress,
            seconds: p.seconds.or_else(|| text_of(asked.get("seconds"))).or_else(|| remixed_from?.seconds.clone()),
            size: p.size.or_else(|| text_of(asked.get("size"))).or_else(|| remixed_from?.size.clone()),
            prompt: Some(prompt.to_string()),
            remixed_from: remixed_from.map(|v| v.id.clone()),
            expires_at: Utc::now() + Duration::days(state.files.retention_days),
        })
        .await
        .map_err(unavailable)
}

/// `POST /v1/videos/{id}/remix`: a new video from one already made, by the deployment that made it.
pub(crate) async fn remix(State(state): St, Extension(auth): Auth, Path(id): Path<String>, body: Bytes) -> Response {
    let result = async {
        let (store, v) = load(&state, &auth, &id).await?;
        let Ok(Value::Object(params)) = serde_json::from_slice::<Value>(&body) else {
            return Err(LvError::bad_request("the body must be a JSON object"));
        };
        let prompt = check_prompt(&params)?;
        if v.status != "completed" {
            return Err(LvError::bad_request("only a completed video can be remixed"));
        }
        auth.check_model(&v.model_group)?;
        if crate::guardrails::apply_to(&state, &auth, &v.model_group) {
            return Err(LvError::bad_request(
                "guardrails apply to this key or model, and they cannot look at video prompts yet, so videos are not allowed here",
            ));
        }
        crate::metering::counts_as_call(&auth);
        crate::auth::admit(&state, &auth, &v.model_group, Some(&Value::Object(params.clone()))).await?;
        let path = format!("videos/{}/remix", v.upstream_id);
        let (answer, _) = state
            .engine
            .deployment_call(&v.deployment_id, reqwest::Method::POST, &path, &NativeBody::Json(json!({"prompt": prompt})))
            .await?;
        let made = video_object(&answer)?;
        let meta = ExecMeta {
            model_group: v.model_group.clone(),
            deployment_id: v.deployment_id.clone(),
            attempts: 1,
            ..Default::default()
        };
        let row = keep(&state, &store, &auth, &meta, &made, &params, (&prompt, Some(&v))).await?;
        Ok(video_json(&row))
    }
    .await;
    respond(&state, result)
}

// ---------------------------------------------------------------------------------------------
// Looking at videos
// ---------------------------------------------------------------------------------------------

async fn load(state: &AppState, auth: &AuthContext, id: &str) -> Result<(Store, Video), LvError> {
    let store = store_for(state, auth)?;
    match store.get_video(id).await {
        Ok(v) => Ok((store, v)),
        Err(StoreError::NotFound) => Err(not_found(id)),
        Err(e) => Err(unavailable(e)),
    }
}

/// A video as it stands now: one not yet ended is looked at again first.
async fn current(state: &Arc<AppState>, auth: &AuthContext, id: &str) -> Result<(Store, Video), LvError> {
    let (store, v) = load(state, auth, id).await?;
    if v.settled {
        return Ok((store, v));
    }
    if let Err(e) = follow(state, &store, &v).await {
        tracing::warn!(video = %v.id, error = %e.message, "cannot look at a video; showing how it last stood");
        return Ok((store, v));
    }
    let v = store.get_video(id).await.map_err(unavailable)?;
    Ok((store, v))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    after: Option<String>,
    limit: Option<i64>,
    order: Option<String>,
}

/// `GET /v1/videos`: the caller's videos, newest first unless `order=asc`.
pub(crate) async fn list(State(state): St, Extension(auth): Auth, Query(q): Query<ListQuery>) -> Response {
    let result = async {
        let store = store_for(&state, &auth)?;
        let limit = q.limit.unwrap_or(20).clamp(1, 100);
        let oldest_first = match q.order.as_deref() {
            None | Some("desc") => false,
            Some("asc") => true,
            Some(_) => return Err(LvError::bad_request("`order` is `asc` or `desc`").with_param("order")),
        };
        let (rows, more) = store.list_videos(q.after.as_deref(), limit, oldest_first).await.map_err(unavailable)?;
        let data: Vec<Value> = rows.iter().map(video_json).collect();
        Ok(json!({
            "object": "list", "first_id": rows.first().map(|v| &v.id), "last_id": rows.last().map(|v| &v.id),
            "has_more": more, "data": data,
        }))
    }
    .await;
    respond(&state, result)
}

/// `GET /v1/videos/{id}`.
pub(crate) async fn get(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let result = current(&state, &auth, &id).await.map(|(_, v)| video_json(&v));
    respond(&state, result)
}

#[derive(Debug, Deserialize)]
pub(crate) struct ContentQuery {
    variant: Option<String>,
}

/// `GET /v1/videos/{id}/content`: the finished video, or its `thumbnail` or `spritesheet`.
pub(crate) async fn content(
    State(state): St,
    Extension(auth): Auth,
    Path(id): Path<String>,
    Query(q): Query<ContentQuery>,
) -> Response {
    let result = async {
        let variant = q.variant.as_deref().unwrap_or("video");
        if !VARIANTS.contains(&variant) {
            return Err(
                LvError::bad_request(format!("`variant` is one of {}", VARIANTS.join(", "))).with_param("variant")
            );
        }
        let (_, v) = current(&state, &auth, &id).await?;
        if v.status != "completed" {
            return Err(LvError::bad_request(format!("the video is {}, not completed", v.status)));
        }
        let path = format!("videos/{}/content?variant={variant}", v.upstream_id);
        state.engine.deployment_call(&v.deployment_id, reqwest::Method::GET, &path, &NativeBody::None).await
    }
    .await;
    match result {
        Ok((bytes, content_type)) => {
            let fallback = if q.variant.as_deref().is_none_or(|v| v == "video") { "video/mp4" } else { "image/webp" };
            ([(header::CONTENT_TYPE, content_type.unwrap_or_else(|| fallback.into()))], Body::from(bytes))
                .into_response()
        }
        Err(e) => error_response(&state, &new_call_id(), e),
    }
}

/// `DELETE /v1/videos/{id}`: removed from its provider and from here. One that has completed
/// without being settled yet is settled first, so that deleting it does not escape its cost.
pub(crate) async fn delete(State(state): St, Extension(auth): Auth, Path(id): Path<String>) -> Response {
    let result = async {
        let (store, v) = current(&state, &auth, &id).await?;
        let path = format!("videos/{}", v.upstream_id);
        match state.engine.deployment_call(&v.deployment_id, reqwest::Method::DELETE, &path, &NativeBody::None).await {
            Ok(_) => {}
            // Already gone there, or its deployment is: it still goes from here.
            Err(e) if e.kind == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match store.delete_video(&v.id).await {
            Ok(()) | Err(StoreError::NotFound) => {}
            Err(e) => return Err(unavailable(e)),
        }
        Ok(json!({"id": v.id, "object": "video.deleted", "deleted": true}))
    }
    .await;
    respond(&state, result)
}

// ---------------------------------------------------------------------------------------------
// Following videos up
// ---------------------------------------------------------------------------------------------

/// One look at a video: its progress, and when it has ended, its cost.
async fn follow(state: &Arc<AppState>, store: &Store, v: &Video) -> Result<(), LvError> {
    let path = format!("videos/{}", v.upstream_id);
    let (answer, _) =
        state.engine.deployment_call(&v.deployment_id, reqwest::Method::GET, &path, &NativeBody::None).await?;
    let provider = video_object(&answer)?;
    let progress = progress_of(&provider, Some(v));
    store.update_video(&v.id, &progress).await.map_err(unavailable)?;
    if lv_store::VIDEO_ENDED.contains(&progress.status.as_str()) {
        settle(state, store, v, &progress).await;
    }
    Ok(())
}

/// The seconds a video lasts, as its provider or its request gave them.
fn seconds_of(text: Option<&str>) -> Decimal {
    text.and_then(|s| s.trim().trim_end_matches('s').parse::<Decimal>().ok()).unwrap_or_default().max(Decimal::ZERO)
}

/// Records what an ended video cost and counts it against budgets, once. A failed video is
/// recorded at no cost.
async fn settle(state: &Arc<AppState>, store: &Store, v: &Video, progress: &VideoProgress) {
    let meta = ExecMeta {
        model_group: v.model_group.clone(),
        deployment_id: v.deployment_id.clone(),
        attempts: 1,
        ..Default::default()
    };
    let completed = progress.status == "completed";
    let seconds = seconds_of(progress.seconds.as_deref().or(v.seconds.as_deref()));
    let cost = if completed {
        let context = lv_core::CostContext { seconds, ..Default::default() };
        state.engine.cost(&meta, &Usage::default(), &context)
    } else {
        None
    };
    let total = cost.as_ref().map(|c| c.total).or((!completed).then_some(Decimal::ZERO));
    match store.settle_video(&v.id, total).await {
        Ok(true) => {}
        // Another instance settled it first.
        Ok(false) => return,
        Err(e) => {
            tracing::error!(error = %e, video = %v.id, "cannot settle a video; it will be tried again");
            return;
        }
    }
    let event = UsageEvent {
        request_id: Uuid::now_v7(),
        started_at: v.created_at,
        ended_at: Utc::now(),
        call_type: "video".into(),
        status: if completed { "success".into() } else { "failed".into() },
        http_status: 200,
        api_key_id: v.key_id,
        user_id: v.user_id,
        team_id: v.team_id,
        project_id: v.project_id,
        organization_id: v.organization_id,
        requested_model: Some(v.model_group.clone()),
        model_group: Some(v.model_group.clone()),
        deployment_id: Some(v.deployment_id.clone()),
        provider: Some(v.provider.clone()),
        upstream_model: Some(v.upstream_model.clone()),
        attempts: 1,
        cost: total,
        cost_breakdown: cost.as_ref().map(|c| json!(c)),
        ..Default::default()
    };
    if let Some(usage) = &state.usage {
        usage.emit(event);
    }
    if completed {
        let entities =
            lv_store::entities_of(v.key_id, v.user_id, v.team_id, v.project_id, v.organization_id, None, &[])
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        crate::budgets::record_settled(state, entities, &meta, Some(&v.provider), total.unwrap_or(Decimal::ZERO)).await;
    }
    tracing::info!(video = %v.id, status = %progress.status, %seconds, "settled a video");
}

/// Follows up videos until the process ends; instances share them through the database.
pub(crate) fn spawn(state: Arc<AppState>) {
    let Some(store) = state.store.clone() else { return };
    let every = std::time::Duration::from_secs(state.files.batch_poll_secs.max(1));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let due = match store.claim_due_videos(50, every.as_secs_f64()).await {
                Ok(due) => due,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot look for videos to follow up");
                    continue;
                }
            };
            for v in &due {
                if let Err(e) = follow(&state, &store, v).await {
                    tracing::warn!(video = %v.id, error = %e.message, "cannot follow up a video; it will be tried again");
                }
            }
            if let Err(e) = store.sweep_videos().await {
                tracing::warn!(error = %e, "cannot remove expired videos");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_videos_progress_and_length_are_read_from_its_provider() {
        let p = progress_of(&json!({"id": "v1", "status": "in_progress", "progress": 140, "seconds": "8"}), None);
        assert_eq!((p.status.as_str(), p.progress, p.seconds.as_deref()), ("in_progress", 100, Some("8")));
        let done = progress_of(&json!({"id": "v1", "status": "completed", "size": "720x1280"}), None);
        assert_eq!((done.progress, done.size.as_deref()), (100, Some("720x1280")));
        let failed = progress_of(&json!({"id": "v1", "status": "failed", "error": {"message": "no"}}), None);
        assert_eq!(failed.error, Some(json!({"message": "no"})));
        assert_eq!(seconds_of(Some("12")), Decimal::from(12));
        assert_eq!(seconds_of(Some("4s")), Decimal::from(4));
        assert_eq!(seconds_of(Some("-3")), Decimal::ZERO);
        assert_eq!(seconds_of(None), Decimal::ZERO);
        assert!(video_object(br#"{"status": "queued"}"#).is_err());
        assert_eq!(text_of(Some(&json!(8))), Some("8".into()));
    }
}
