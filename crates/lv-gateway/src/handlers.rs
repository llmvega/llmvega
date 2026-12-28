use std::{convert::Infallible, sync::Arc, time::Instant};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Extension, Multipart, Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use lv_core::{ClientFormat, ExecMeta, FormValue, ForwardBody};
use lv_types::{
    EmbeddingRequest, LvError, OutputDelta, RerankRequest, TransformReport,
    wire::{
        anthropic_messages, gemini_generate,
        openai_chat::{self, ChunkEncoder},
        openai_responses,
    },
};
use serde_json::{Value, json};

use lv_router::ModelAccess;

use crate::{AppState, AuthContext, auth::admit, cache, metering::Kind};

/// An error rendered in the OpenAI error format.
pub struct ApiError(pub LvError);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut resp = (status, Json(self.0.to_openai_body())).into_response();
        record_failure(&mut resp, &self.0);
        if let Some(ra) = self.0.retry_after {
            let secs = ra.as_secs_f64().ceil().max(1.0) as u64;
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
        resp
    }
}

/// Marks a failed response with its stable error code and, when routing got that far, what failed,
/// so that the failure is recorded against them whichever API format it is rendered in.
fn record_failure(resp: &mut Response, err: &LvError) {
    resp.extensions_mut().insert(crate::metering::ErrorCode(err.kind.code()));
    if let Some(origin) = &err.origin {
        resp.extensions_mut().insert(lv_core::ExecMeta {
            model_group: origin.model_group.clone(),
            deployment_id: origin.deployment_id.clone(),
            attempts: origin.attempts,
            fallbacks: origin.fallbacks.clone(),
            ..Default::default()
        });
    }
}

pub(crate) fn new_call_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn set_header(resp: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        resp.headers_mut().insert(HeaderName::from_static(name), v);
    }
}

pub(crate) fn decorate(
    resp: &mut Response,
    state: &AppState,
    call_id: &str,
    meta: Option<&ExecMeta>,
    report: Option<&TransformReport>,
) {
    set_header(resp, "x-llmvega-call-id", call_id);
    if let Some(m) = meta {
        resp.extensions_mut().insert(m.clone());
        set_header(resp, "x-llmvega-model-group", &m.model_group);
        set_header(resp, "x-llmvega-deployment-id", &m.deployment_id);
        set_header(resp, "x-llmvega-attempts", &m.attempts.to_string());
        if !m.fallbacks.is_empty() {
            set_header(resp, "x-llmvega-fallbacks", &m.fallbacks.join(","));
        }
    }
    if state.debug_headers
        && let Some(r) = report.filter(|r| !r.is_empty())
    {
        set_header(resp, "x-llmvega-transform-warnings", &r.header_value());
    }
}

pub(crate) fn error_response(state: &AppState, call_id: &str, err: LvError) -> Response {
    let mut resp = ApiError(err).into_response();
    decorate(&mut resp, state, call_id, None, None);
    resp
}

fn parse_json(body: &Bytes) -> Result<Value, LvError> {
    serde_json::from_slice(body).map_err(|e| LvError::bad_request(format!("request body is not valid JSON: {e}")))
}

/// Routing hints may also come as headers: `x-llmvega-timeout` (seconds),
/// `x-llmvega-priority` (lower is more urgent) and `x-llmvega-tags` (comma-separated).
fn apply_routing_headers(conv: &mut lv_types::Conversation, headers: &HeaderMap) {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    if let Some(t) = get("x-llmvega-timeout").and_then(|v| v.parse::<f64>().ok()) {
        conv.extra_params.insert("timeout".into(), json!(t));
    }
    if let Some(p) = get("x-llmvega-priority").and_then(|v| v.parse::<i64>().ok()) {
        conv.extra_params.insert("priority".into(), json!(p));
    }
    if let Some(tags) = get("x-llmvega-tags") {
        let tags: Vec<&str> = tags.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
        conv.extra_params.insert("tags".into(), json!(tags));
    }
}

/// Admission for bodies that name their model; a missing model is reported by the decoder.
async fn admit_raw(state: &Arc<AppState>, auth: &AuthContext, raw: &Value) -> Result<ModelAccess, LvError> {
    match raw.get("model").and_then(Value::as_str) {
        Some(model) => admit(state, auth, model, Some(raw)).await,
        None => Ok(auth.model_access()),
    }
}

pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let started = Instant::now();
    let mut raw = match parse_json(&body) {
        Ok(v) => v,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let access = match admit_raw(&state, &auth, &raw).await {
        Ok(a) => a,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let asked = raw.clone();
    let mut conv = match openai_chat::decode_request(raw) {
        Ok(c) => c,
        Err(e) => return error_response(&state, &call_id, e),
    };
    apply_routing_headers(&mut conv, &headers);
    if let Err(e) = auth.check_model(&conv.model) {
        return error_response(&state, &call_id, e);
    }

    let ask = cache::Ask { kind: Kind::Chat, model: &conv.model, access: &access, raw: &asked, also: &[] };
    if let Some(hit) = cache::lookup(&state, &auth, &controls, &call_id, ask).await {
        return hit;
    }

    if !conv.stream {
        return match state.engine.chat(&conv, &access).await {
            Ok(out) => {
                let usage = out.output.usage.unwrap_or_default();
                tracing::info!(
                    call_id, model_group = %out.meta.model_group, deployment = %out.meta.deployment_id,
                    attempts = out.meta.attempts, prompt_tokens = usage.prompt_tokens,
                    completion_tokens = usage.completion_tokens, latency_ms = started.elapsed().as_millis() as u64,
                    "chat completion"
                );
                crate::metering::note_usage(&auth, &usage);
                let mut resp = Json(openai_chat::encode_response(&out.output)).into_response();
                decorate(&mut resp, &state, &call_id, Some(&out.meta), Some(&out.report));
                resp
            }
            Err(e) => {
                tracing::warn!(call_id, model = %conv.model, kind = ?e.kind, "chat completion failed");
                error_response(&state, &call_id, e)
            }
        };
    }

    let outcome = match state.engine.chat_stream(&conv, &access).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(call_id, model = %conv.model, kind = ?e.kind, "chat stream failed to start");
            return error_response(&state, &call_id, e);
        }
    };
    let include_usage = conv.stream_include_usage;
    let log_call_id = call_id.clone();
    let log_meta = outcome.meta.clone();
    let stream_auth = auth.clone();
    let mut deltas = outcome.stream;
    let body = async_stream::stream! {
        let mut encoder = ChunkEncoder::default();
        while let Some(item) = deltas.next().await {
            match item {
                Ok(OutputDelta::Usage { usage }) => {
                    crate::metering::note_usage(&stream_auth, &usage);
                    tracing::info!(
                        call_id = %log_call_id, model_group = %log_meta.model_group, deployment = %log_meta.deployment_id,
                        prompt_tokens = usage.prompt_tokens, completion_tokens = usage.completion_tokens,
                        estimated = usage.estimated, latency_ms = started.elapsed().as_millis() as u64,
                        "chat stream completed"
                    );
                    if include_usage
                        && let Some(chunk) = encoder.encode(&OutputDelta::Usage { usage }) {
                            yield Ok::<Bytes, Infallible>(Bytes::from(format!("data: {chunk}\n\n")));
                        }
                }
                Ok(delta) => {
                    if let Some(chunk) = encoder.encode(&delta) {
                        yield Ok(Bytes::from(format!("data: {chunk}\n\n")));
                    }
                }
                Err(e) => {
                    tracing::warn!(call_id = %log_call_id, kind = ?e.kind, "chat stream failed mid-stream");
                    yield Ok(Bytes::from(format!("data: {}\n\n", e.to_openai_body())));
                    return;
                }
            }
        }
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
    };
    let mut resp = Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(body))
        .expect("static response parts are valid");
    decorate(&mut resp, &state, &call_id, Some(&outcome.meta), Some(&outcome.report));
    resp
}

pub async fn embeddings(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let mut raw = match parse_json(&body) {
        Ok(v) => v,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let access = match admit_raw(&state, &auth, &raw).await {
        Ok(a) => a,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let req = match EmbeddingRequest::from_openai(raw).and_then(|r| auth.check_model(&r.model).map(|_| r)) {
        Ok(r) => r,
        Err(e) => return error_response(&state, &call_id, e),
    };
    // Each input is cached by itself, and only those the cache lacks go to the provider.
    let items = cache::embedding_lookup(&state, &auth, &controls, &access, &req).await;
    if let Some(items) = &items
        && items.all_found()
        && let Some(hit) = items.serve(&state, &auth, &call_id, &req.model)
    {
        return hit;
    }
    let asked = items.as_ref().map(|items| items.missing_from(&req));
    match state.engine.embed(asked.as_ref().unwrap_or(&req), &access).await {
        Ok(mut out) => {
            // What this call cost, and not the items that cost nothing this time.
            crate::metering::note_usage(&auth, &lv_types::Usage::new(out.output.usage.prompt_tokens, 0));
            if let Some(items) = items {
                out.output = match items.merge(&state, &auth, &req, out.output, &out.meta) {
                    Ok(merged) => merged,
                    Err(e) => return error_response(&state, &call_id, e),
                };
            }
            let mut resp = Json(out.output.to_openai()).into_response();
            decorate(&mut resp, &state, &call_id, Some(&out.meta), None);
            resp
        }
        Err(e) => error_response(&state, &call_id, e),
    }
}

/// Errors are rendered in the client's own format so its SDK maps them to the right exception.
fn error_renderer(format: ClientFormat) -> fn(&LvError) -> Value {
    match format {
        ClientFormat::Responses => |e| e.to_openai_body(),
        ClientFormat::AnthropicMessages | ClientFormat::AnthropicCountTokens => anthropic_messages::encode_error,
        ClientFormat::Gemini | ClientFormat::GeminiCountTokens => gemini_generate::encode_error,
    }
}

/// Serves a non-OpenAI-chat client format through the engine and wraps the result.
pub(crate) struct FormatCall<'a> {
    pub(crate) format: ClientFormat,
    pub(crate) model: &'a str,
    pub(crate) raw: &'a Value,
    pub(crate) conv: &'a Result<lv_types::Conversation, LvError>,
    pub(crate) extra_headers: &'a [(String, String)],
    pub(crate) access: &'a ModelAccess,
}

pub(crate) async fn serve_format(state: &AppState, call_id: &str, call: FormatCall<'_>) -> Response {
    let FormatCall { format, model, raw, conv, extra_headers, access } = call;
    let on_error = error_renderer(format);
    match state.engine.serve_format(format, model, raw, conv, extra_headers, access).await {
        Ok(out) => {
            let mut resp = Response::builder()
                .header(header::CONTENT_TYPE, out.response.content_type.as_deref().unwrap_or("application/json"))
                .header(header::CACHE_CONTROL, "no-cache")
                .body(Body::from_stream(out.response.body))
                .expect("static response parts are valid");
            decorate(&mut resp, state, call_id, Some(&out.meta), None);
            resp
        }
        Err(e) => format_error(state, call_id, &e, on_error),
    }
}

fn format_error(state: &AppState, call_id: &str, err: &LvError, render: fn(&LvError) -> Value) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = (status, Json(render(err))).into_response();
    record_failure(&mut resp, err);
    if let Some(ra) = err.retry_after {
        resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(ra.as_secs_f64().ceil().max(1.0) as u64));
    }
    decorate(&mut resp, state, call_id, None, None);
    resp
}

/// Request headers forwarded to Anthropic when a request is passed through natively.
fn anthropic_passthrough_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    ["anthropic-beta"]
        .iter()
        .filter_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(|v| (h.to_string(), v.to_string())))
        .collect()
}

fn model_of(raw: &Value) -> Result<String, LvError> {
    raw.get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .map(String::from)
        .ok_or_else(|| LvError::bad_request("model: Field required").with_param("model"))
}

pub async fn anthropic_messages(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let (mut raw, model) = match parse_json(&body)
        .and_then(|raw| model_of(&raw).map(|m| (raw, m)))
        .and_then(|(raw, m)| auth.check_model(&m).map(|_| (raw, m)))
    {
        Ok(v) => v,
        Err(e) => return format_error(&state, &call_id, &e, anthropic_messages::encode_error),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return format_error(&state, &call_id, &e, anthropic_messages::encode_error),
    };
    let access = match admit(&state, &auth, &model, Some(&raw)).await {
        Ok(a) => a,
        Err(e) => return format_error(&state, &call_id, &e, anthropic_messages::encode_error),
    };
    let conv = anthropic_messages::decode_request(raw.clone());
    if let Err(e) = &conv {
        // Validation errors are reported up front, whichever path the request would take.
        return format_error(&state, &call_id, e, anthropic_messages::encode_error);
    }
    let extra = anthropic_passthrough_headers(&headers);
    // The headers a provider acts on change the answer.
    let also: Vec<&str> = extra.iter().flat_map(|(name, value)| [name.as_str(), value.as_str()]).collect();
    let ask = cache::Ask { kind: Kind::Messages, model: &model, access: &access, raw: &raw, also: &also };
    if let Some(hit) = cache::lookup(&state, &auth, &controls, &call_id, ask).await {
        return hit;
    }
    serve_format(
        &state,
        &call_id,
        FormatCall {
            format: ClientFormat::AnthropicMessages,
            model: &model,
            raw: &raw,
            conv: &conv,
            extra_headers: &extra,
            access: &access,
        },
    )
    .await
}

pub async fn anthropic_count_tokens(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let (mut raw, model) = match parse_json(&body)
        .and_then(|raw| model_of(&raw).map(|m| (raw, m)))
        .and_then(|(raw, m)| auth.check_model(&m).map(|_| (raw, m)))
    {
        Ok(v) => v,
        Err(e) => return format_error(&state, &call_id, &e, anthropic_messages::encode_error),
    };
    let access = match admit(&state, &auth, &model, Some(&raw)).await {
        Ok(a) => a,
        Err(e) => return format_error(&state, &call_id, &e, anthropic_messages::encode_error),
    };
    // count_tokens bodies carry no max_tokens; the IR decoder requires one.
    let mut for_ir = raw.clone();
    for_ir["max_tokens"] = 1.into();
    let conv = anthropic_messages::decode_request(for_ir);
    if let Value::Object(o) = &mut raw {
        o.remove("stream");
    }
    let extra = anthropic_passthrough_headers(&headers);
    let mut resp = serve_format(
        &state,
        &call_id,
        FormatCall {
            format: ClientFormat::AnthropicCountTokens,
            model: &model,
            raw: &raw,
            conv: &conv,
            extra_headers: &extra,
            access: &access,
        },
    )
    .await;
    if resp.status().is_success() && !state.engine.serves_natively(&access.route(&model), lv_core::NativeApi::Anthropic)
    {
        set_header(&mut resp, "x-llmvega-estimated", "true");
    }
    resp
}

pub async fn responses(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let (mut raw, model) = match parse_json(&body)
        .and_then(|raw| model_of(&raw).map(|m| (raw, m)))
        .and_then(|(raw, m)| auth.check_model(&m).map(|_| (raw, m)))
    {
        Ok(v) => v,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let access = match admit(&state, &auth, &model, Some(&raw)).await {
        Ok(a) => a,
        Err(e) => return error_response(&state, &call_id, e),
    };
    // A stored response or a conversation is state to create, which an old answer would not.
    if let Some(response) = crate::responses::create(&state, &auth, &call_id, &raw, &model, &access, &headers).await {
        return response;
    }
    let ask = cache::Ask { kind: Kind::Responses, model: &model, access: &access, raw: &raw, also: &[] };
    if let Some(hit) = cache::lookup(&state, &auth, &controls, &call_id, ask).await {
        return hit;
    }
    let conv = openai_responses::decode_request(raw.clone());
    serve_format(
        &state,
        &call_id,
        FormatCall {
            format: ClientFormat::Responses,
            model: &model,
            raw: &raw,
            conv: &conv,
            extra_headers: &[],
            access: &access,
        },
    )
    .await
}

/// `/v1beta/models/{model}:{generateContent|streamGenerateContent|countTokens}`.
pub async fn gemini(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    Path(model_action): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let Some((model, action)) = model_action.split_once(':') else {
        let e = LvError::new(lv_types::ErrorKind::NotFound, format!("unknown method `{model_action}`"));
        return format_error(&state, &call_id, &e, gemini_generate::encode_error);
    };
    if let Err(e) = auth.check_model(model) {
        return format_error(&state, &call_id, &e, gemini_generate::encode_error);
    }
    let (format, stream) = match action {
        "generateContent" => (ClientFormat::Gemini, false),
        "streamGenerateContent" => (ClientFormat::Gemini, true),
        "countTokens" => (ClientFormat::GeminiCountTokens, false),
        other => {
            let e = LvError::new(lv_types::ErrorKind::NotFound, format!("unsupported method `{other}`"));
            return format_error(&state, &call_id, &e, gemini_generate::encode_error);
        }
    };
    let mut raw = match parse_json(&body) {
        Ok(v) => v,
        Err(e) => return format_error(&state, &call_id, &e, gemini_generate::encode_error),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return format_error(&state, &call_id, &e, gemini_generate::encode_error),
    };
    let access = match admit(&state, &auth, model, Some(&raw)).await {
        Ok(a) => a,
        Err(e) => return format_error(&state, &call_id, &e, gemini_generate::encode_error),
    };
    let conv = gemini_generate::decode_request(model, raw.clone(), stream);
    if let Err(e) = &conv {
        return format_error(&state, &call_id, e, gemini_generate::encode_error);
    }
    if format == ClientFormat::Gemini {
        // Which method is in the path and not the body, and it decides the form of the answer.
        let also = [action];
        let ask = cache::Ask { kind: Kind::Gemini, model, access: &access, raw: &raw, also: &also };
        if let Some(hit) = cache::lookup(&state, &auth, &controls, &call_id, ask).await {
            return hit;
        }
    }
    serve_format(
        &state,
        &call_id,
        FormatCall { format, model, raw: &raw, conv: &conv, extra_headers: &[], access: &access },
    )
    .await
}

pub async fn rerank(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call_id = new_call_id();
    let mut raw = match parse_json(&body) {
        Ok(v) => v,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let controls = match cache::controls(&state, &auth, &mut raw, &headers) {
        Ok(c) => c,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let access = match admit_raw(&state, &auth, &raw).await {
        Ok(a) => a,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let asked = raw.clone();
    let req = match RerankRequest::from_json(raw).and_then(|r| auth.check_model(&r.model).map(|_| r)) {
        Ok(r) => r,
        Err(e) => return error_response(&state, &call_id, e),
    };
    let ask = cache::Ask { kind: Kind::Rerank, model: &req.model, access: &access, raw: &asked, also: &[] };
    if let Some(hit) = cache::lookup(&state, &auth, &controls, &call_id, ask).await {
        return hit;
    }
    match state.engine.rerank(&req, &access).await {
        Ok(out) => {
            let mut resp = Json(out.output.to_json(&req)).into_response();
            decorate(&mut resp, &state, &call_id, Some(&out.meta), None);
            resp
        }
        Err(e) => error_response(&state, &call_id, e),
    }
}

async fn forward(
    state: &AppState,
    call_id: &str,
    model: &str,
    path: &str,
    body: ForwardBody,
    access: &ModelAccess,
) -> Response {
    match state.engine.forward(model, path, &body, access).await {
        Ok(out) => {
            let mut resp = Response::builder()
                .header(header::CONTENT_TYPE, out.response.content_type.as_deref().unwrap_or("application/json"))
                .body(Body::from_stream(out.response.body))
                .expect("static response parts are valid");
            decorate(&mut resp, state, call_id, Some(&out.meta), None);
            resp
        }
        Err(e) => error_response(state, call_id, e),
    }
}

/// OpenAI JSON endpoints forwarded to OpenAI-API deployments with the model rewritten.
pub(crate) async fn forward_json(
    state: &Arc<AppState>,
    auth: &AuthContext,
    (kind, path): (Kind, &str),
    headers: &HeaderMap,
    body: &Bytes,
    default_model: Option<&str>,
) -> Response {
    let call_id = new_call_id();
    let mut json = match parse_json(body) {
        Ok(v) => v,
        Err(e) => return error_response(state, &call_id, e),
    };
    let controls = match cache::controls(state, auth, &mut json, headers) {
        Ok(c) => c,
        Err(e) => return error_response(state, &call_id, e),
    };
    let Some(model) =
        json.get("model").and_then(Value::as_str).map(String::from).or_else(|| default_model.map(String::from))
    else {
        return error_response(state, &call_id, LvError::bad_request("`model` is required").with_param("model"));
    };
    let access = match admit(state, auth, &model, Some(&json)).await {
        Ok(a) => a,
        Err(e) => return error_response(state, &call_id, e),
    };
    let also = [path];
    let ask = cache::Ask { kind, model: &model, access: &access, raw: &json, also: &also };
    if let Some(hit) = cache::lookup(state, auth, &controls, &call_id, ask).await {
        return hit;
    }
    forward(state, &call_id, &model, path, ForwardBody::Json(json), &access).await
}

/// A multipart body's fields, files kept whole.
pub(crate) async fn read_form(mut form: Multipart) -> Result<Vec<(String, FormValue)>, LvError> {
    let mut fields = Vec::new();
    while let Some(field) =
        form.next_field().await.map_err(|e| LvError::bad_request(format!("invalid multipart body: {e}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        let value = match field.file_name().map(String::from) {
            Some(filename) => {
                let content_type = field.content_type().map(String::from);
                let data = field.bytes().await.map_err(|e| LvError::bad_request(format!("invalid upload: {e}")))?;
                FormValue::File { filename, content_type, data }
            }
            None => FormValue::Text(
                field.text().await.map_err(|e| LvError::bad_request(format!("invalid form field: {e}")))?,
            ),
        };
        fields.push((name, value));
    }
    Ok(fields)
}

/// OpenAI multipart endpoints (audio transcription/translation, image edits/variations).
async fn forward_multipart(
    state: &Arc<AppState>,
    auth: &AuthContext,
    (kind, path): (Kind, &str),
    headers: &HeaderMap,
    form: Multipart,
) -> Response {
    let call_id = new_call_id();
    // A form has only the header for them.
    let controls = match cache::controls(state, auth, &mut Value::Null, headers) {
        Ok(c) => c,
        Err(e) => return error_response(state, &call_id, e),
    };
    let fields = match read_form(form).await {
        Ok(f) => f,
        Err(e) => return error_response(state, &call_id, e),
    };
    let model = fields.iter().find_map(|(n, v)| match (n.as_str(), v) {
        ("model", FormValue::Text(m)) => Some(m.clone()),
        _ => None,
    });
    let Some(model) = model else {
        return error_response(state, &call_id, LvError::bad_request("`model` is required").with_param("model"));
    };
    // Text fields count as the request's parameters, so these endpoints get the same checks.
    let params: serde_json::Map<String, Value> = fields
        .iter()
        .filter_map(|(n, v)| match v {
            FormValue::Text(t) => Some((n.clone(), Value::String(t.clone()))),
            _ => None,
        })
        .collect();
    let access = match admit(state, auth, &model, Some(&Value::Object(params))).await {
        Ok(a) => a,
        Err(e) => return error_response(state, &call_id, e),
    };
    let question = cache::form_question(&fields);
    let also = [path];
    let ask = cache::Ask { kind, model: &model, access: &access, raw: &question, also: &also };
    if let Some(hit) = cache::lookup(state, auth, &controls, &call_id, ask).await {
        return hit;
    }
    forward(state, &call_id, &model, path, ForwardBody::Multipart(fields), &access).await
}

pub async fn completions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward_json(&state, &auth, (Kind::Completion, "completions"), &headers, &body, None).await
}

pub async fn image_generations(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward_json(&state, &auth, (Kind::Image, "images/generations"), &headers, &body, None).await
}

pub async fn moderations(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward_json(&state, &auth, (Kind::Moderation, "moderations"), &headers, &body, Some("omni-moderation-latest"))
        .await
}

pub async fn audio_speech(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward_json(&state, &auth, (Kind::Speech, "audio/speech"), &headers, &body, None).await
}

pub async fn audio_transcriptions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    forward_multipart(&state, &auth, (Kind::Transcription, "audio/transcriptions"), &headers, form).await
}

pub async fn audio_translations(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    forward_multipart(&state, &auth, (Kind::Transcription, "audio/translations"), &headers, form).await
}

pub async fn image_edits(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    forward_multipart(&state, &auth, (Kind::Image, "images/edits"), &headers, form).await
}

pub async fn image_variations(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    forward_multipart(&state, &auth, (Kind::Image, "images/variations"), &headers, form).await
}

pub async fn list_models(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Arc<AuthContext>>,
) -> Json<Value> {
    let mut names = state.engine.models();
    // What this caller can ask for that others cannot: their aliases and their team's own models;
    // and the aliases everyone has, except those hidden.
    let hidden = state.engine.model_aliases();
    names.extend(auth.aliases.keys().filter(|a| !hidden.hidden.contains(*a)).cloned());
    names.extend(auth.team_models.iter().cloned());
    if let Some(routers) = &state.auto_routers {
        names.extend(routers.names().map(String::from));
    }
    names.sort();
    names.dedup();
    let data: Vec<Value> = names
        .into_iter()
        .filter(|m| auth.can_use_model(m))
        .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "llmvega"}))
        .collect();
    Json(json!({"object": "list", "data": data}))
}

pub async fn healthz() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// `GET /readyz`: 200 while this instance should be sent requests; 503 while it drains (shutting
/// down, or asked to) or cannot read the routing state. The database is not part of the answer, since
/// every instance shares it and keys already checked keep working while it is away; `?verbose` adds
/// whether each service answered, without what went wrong, which `GET /admin/v1/status` gives to
/// those who may see it.
pub async fn readyz(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let routing = state.engine.state_ok().await;
    let (code, status) = if !crate::instances::is_ready(&state) {
        (StatusCode::SERVICE_UNAVAILABLE, "draining")
    } else if routing.is_err() {
        (StatusCode::SERVICE_UNAVAILABLE, "routing state unavailable")
    } else {
        (StatusCode::OK, "ready")
    };
    if !q.contains_key("verbose") {
        let mut body = json!({"status": status});
        if let Err(e) = &routing {
            body["error"] = json!(e);
        }
        return (code, Json(body)).into_response();
    }
    let wait = std::time::Duration::from_secs(2);
    let up = |ok: bool| if ok { "up" } else { "down" };
    let mut checks = serde_json::Map::new();
    checks.insert("routing_state".into(), json!(up(routing.is_ok())));
    if let Some(store) = &state.store {
        let ok = matches!(tokio::time::timeout(wait, store.ping()).await, Ok(Ok(())));
        checks.insert("database".into(), json!(up(ok)));
    }
    if let Some(limits) = &state.rate_limits
        && let Some(outcome) = limits.shared_counters().await
    {
        checks.insert("rate_limit_counters".into(), json!(up(outcome.is_ok())));
    }
    let body = json!({
        "status": status,
        "version": env!("CARGO_PKG_VERSION"),
        "instance": state.instance_name,
        "checks": checks,
    });
    (code, Json(body)).into_response()
}
