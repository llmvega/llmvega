//! Mock token endpoints (Google OAuth, Azure Entra, AWS STS), Vertex AI routes, and the
//! remaining OpenAI endpoints (completions, images, moderations, audio, responses).

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use axum::{
    Form, Json,
    extract::{Multipart, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use serde_json::{Value, json};

use super::{MockState, anthropic_messages, directives, failure_for, more, words};

pub(crate) fn json_error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
}

fn b64url_decode(s: &str) -> Vec<u8> {
    let val = |c: u8| -> u32 {
        (match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            _ => 63,
        }) as u32
    };
    let v: Vec<u32> = s.bytes().filter(|c| *c != b'=').map(val).collect();
    let mut out = Vec::new();
    for chunk in v.chunks(4) {
        let mut n = 0u32;
        for (i, x) in chunk.iter().enumerate() {
            n |= x << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Token endpoints
// ---------------------------------------------------------------------------------------------

/// Google OAuth token endpoint: accepts the JWT-bearer grant (claims are checked, the signature
/// is not) and the refresh-token grant.
pub(crate) async fn google_token(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.record("/google/token", &headers, &json!(form));
    let n = state.tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
    match form.get("grant_type").map(String::as_str) {
        Some("urn:ietf:params:oauth:grant-type:jwt-bearer") => {
            let assertion = form.get("assertion").cloned().unwrap_or_default();
            let parts: Vec<&str> = assertion.split('.').collect();
            let claims: Value =
                parts.get(1).and_then(|p| serde_json::from_slice(&b64url_decode(p)).ok()).unwrap_or(Value::Null);
            if parts.len() != 3
                || claims["scope"] != "https://www.googleapis.com/auth/cloud-platform"
                || claims["iss"].as_str().is_none()
            {
                return json_error(400, json!({"error": "invalid_grant", "error_description": "Invalid JWT"}));
            }
        }
        Some("refresh_token") if form.get("refresh_token").is_some_and(|t| !t.is_empty()) => {}
        _ => return json_error(400, json!({"error": "unsupported_grant_type"})),
    }
    Json(json!({"access_token": format!("ya29.mock-{n}"), "expires_in": 3599, "token_type": "Bearer"})).into_response()
}

pub(crate) async fn azure_token(
    State(state): State<Arc<MockState>>,
    Path(tenant): Path<String>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.record(&format!("/azure/{tenant}/token"), &headers, &json!(form));
    if form.get("client_secret") != Some(&state.api_key)
        || form.get("grant_type").map(String::as_str) != Some("client_credentials")
    {
        return json_error(
            401,
            json!({"error": "invalid_client", "error_description": "AADSTS7000215: Invalid client secret provided."}),
        );
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"token_type": "Bearer", "expires_in": 3599, "access_token": "azure-ad-mock"})).into_response()
}

pub(crate) async fn sts(State(state): State<Arc<MockState>>, headers: HeaderMap, body: Bytes) -> Response {
    let form: HashMap<String, String> = String::from_utf8_lossy(&body)
        .split('&')
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.replace("%3A", ":").replace("%2F", "/"))))
        .collect();
    state.record("/sts", &headers, &json!(form));
    if form.get("Action").map(String::as_str) == Some("AssumeRoleWithWebIdentity") {
        if form.get("WebIdentityToken").is_none_or(|t| t.is_empty()) {
            return (
                StatusCode::BAD_REQUEST,
                "<ErrorResponse><Error><Message>missing token</Message></Error></ErrorResponse>",
            )
                .into_response();
        }
        state.tokens_issued.fetch_add(1, Ordering::SeqCst);
        let xml = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials>\
            <AccessKeyId>ASIAMOCKWEBIDENTITY</AccessKeyId><SecretAccessKey>wi-secret</SecretAccessKey>\
            <SessionToken>wi-session-token</SessionToken></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        return ([(header::CONTENT_TYPE, "text/xml")], xml).into_response();
    }
    let signed = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("/sts/aws4_request"));
    if !signed || form.get("Action").map(String::as_str) != Some("AssumeRole") {
        return (StatusCode::FORBIDDEN, "<ErrorResponse><Error><Message>not signed</Message></Error></ErrorResponse>")
            .into_response();
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    let xml = "<AssumeRoleResponse><AssumeRoleResult><Credentials>\
        <AccessKeyId>ASIAMOCKASSUMED</AccessKeyId><SecretAccessKey>assumed-secret</SecretAccessKey>\
        <SessionToken>assumed-session-token</SessionToken><Expiration>2030-01-01T00:00:00Z</Expiration>\
        </Credentials></AssumeRoleResult></AssumeRoleResponse>";
    ([(header::CONTENT_TYPE, "text/xml")], xml).into_response()
}

// ---------------------------------------------------------------------------------------------
// Vertex AI
// ---------------------------------------------------------------------------------------------

pub(crate) async fn vertex(
    State(state): State<Arc<MockState>>,
    Path((project, location, publisher, model_action)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let token_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.starts_with("Bearer ya29.mock-"));
    if !token_ok {
        return json_error(
            401,
            json!({"error": {"code": 401, "message": "Request had invalid authentication credentials.", "status": "UNAUTHENTICATED"}}),
        );
    }
    let (model, action) = model_action.split_once(':').unwrap_or((&model_action, ""));
    let mut h = headers.clone();
    h.insert("x-vertex-path", format!("{project}/{location}/{publisher}").parse().unwrap());
    match (publisher.as_str(), action) {
        ("anthropic", "rawPredict" | "streamRawPredict") => {
            if body["anthropic_version"] != "vertex-2023-10-16" || body.get("model").is_some() {
                return json_error(
                    400,
                    json!({"type": "error", "error": {"type": "invalid_request_error", "message": "anthropic_version must be vertex-2023-10-16 and model must be in the URL"}}),
                );
            }
            body["model"] = model.into();
            h.insert("x-api-key", state.api_key.parse().unwrap());
            h.insert("anthropic-version", "2023-06-01".parse().unwrap());
            anthropic_messages(State(state), h, Json(body)).await
        }
        ("google", "predict") => {
            state.record(&format!("/vertex/{model}:predict"), &headers, &body);
            let dims = body["parameters"]["outputDimensionality"].as_u64().unwrap_or(8) as usize;
            let preds: Vec<Value> = body["instances"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| {
                    let text = i["content"].as_str().unwrap_or_default();
                    json!({"embeddings": {"values": super::embed_text(text, dims), "statistics": {"token_count": words(text).max(1)}}})
                })
                .collect();
            Json(json!({"predictions": preds})).into_response()
        }
        ("google", _) => {
            h.insert("x-goog-api-key", state.api_key.parse().unwrap());
            more::gemini(State(state), Path(model_action.clone()), h, Json(body)).await
        }
        _ => json_error(404, json!({"error": {"code": 404, "message": "publisher not found", "status": "NOT_FOUND"}})),
    }
}

// ---------------------------------------------------------------------------------------------
// OpenAI: completions, images, moderations, audio, responses
// ---------------------------------------------------------------------------------------------

fn bearer_ok(state: &MockState, headers: &HeaderMap) -> bool {
    headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {}", state.api_key))
}

/// Shared auth + directive handling. Returns the model on success.
pub(crate) fn openai_gate(
    state: &MockState,
    path: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Result<String, Box<Response>> {
    let call_no = state.record(path, headers, body);
    if !bearer_ok(state, headers) {
        return Err(Box::new(json_error(
            401,
            json!({"error": {"message": "Incorrect API key provided", "type": "invalid_request_error", "code": "invalid_api_key"}}),
        )));
    }
    let model = body["model"].as_str().unwrap_or_default().to_string();
    if let Some((status, msg)) = failure_for(&directives(&model), call_no) {
        return Err(Box::new(json_error(
            status,
            json!({"error": {"message": msg, "type": "mock_error", "code": "mock"}}),
        )));
    }
    Ok(model)
}

fn sse(events: Vec<String>) -> Response {
    let body = events.concat();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

pub(crate) async fn completions(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = match openai_gate(&state, "/v1/completions", &headers, &body) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let prompt = body["prompt"].as_str().unwrap_or_default();
    let reply = format!("Echo: {prompt}");
    let usage = json!({"prompt_tokens": words(prompt).max(1), "completion_tokens": words(&reply), "total_tokens": words(prompt).max(1) + words(&reply)});
    if body["stream"].as_bool() == Some(true) {
        let mut ev: Vec<String> = reply
            .split(' ')
            .map(|w| format!("data: {}\n\n", json!({"id": "cmpl-mock", "object": "text_completion", "model": model, "choices": [{"index": 0, "text": format!("{w} "), "finish_reason": null}]})))
            .collect();
        ev.push(format!("data: {}\n\n", json!({"id": "cmpl-mock", "object": "text_completion", "model": model, "choices": [{"index": 0, "text": "", "finish_reason": "stop"}], "usage": usage})));
        ev.push("data: [DONE]\n\n".into());
        return sse(ev);
    }
    Json(json!({"id": "cmpl-mock", "object": "text_completion", "created": 1_700_000_000, "model": model,
        "choices": [{"index": 0, "text": reply, "finish_reason": "stop"}], "usage": usage}))
    .into_response()
}

pub(crate) async fn images(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = openai_gate(&state, "/v1/images/generations", &headers, &body) {
        return *r;
    }
    let n = body["n"].as_u64().unwrap_or(1);
    let data: Vec<Value> =
        (0..n).map(|i| json!({"b64_json": format!("bW9jay1pbWFnZS0{i}"), "revised_prompt": body["prompt"]})).collect();
    Json(json!({"created": 1_700_000_000, "data": data, "usage": {"input_tokens": 5, "output_tokens": 100, "total_tokens": 105}})).into_response()
}

pub(crate) async fn moderations(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = match openai_gate(&state, "/v1/moderations", &headers, &body) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    let results: Vec<Value> = inputs
        .iter()
        .map(|t| {
            let flagged = t.to_lowercase().contains("violence");
            json!({"flagged": flagged, "categories": {"violence": flagged}, "category_scores": {"violence": if flagged { 0.98 } else { 0.01 }}})
        })
        .collect();
    Json(json!({"id": "modr-mock", "model": model, "results": results})).into_response()
}

pub(crate) async fn speech(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = openai_gate(&state, "/v1/audio/speech", &headers, &body) {
        return *r;
    }
    let audio = format!(
        "MOCKAUDIO:{}:{}",
        body["voice"].as_str().unwrap_or("alloy"),
        body["input"].as_str().unwrap_or_default()
    );
    ([(header::CONTENT_TYPE, "audio/mpeg")], audio).into_response()
}

pub(crate) async fn transcriptions(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let mut model = String::new();
    let mut file: Option<(String, usize)> = None;
    let mut fields = serde_json::Map::new();
    while let Ok(Some(field)) = form.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" {
            let fname = field.file_name().unwrap_or("audio").to_string();
            let data = field.bytes().await.unwrap_or_default();
            file = Some((fname, data.len()));
        } else {
            let text = field.text().await.unwrap_or_default();
            if name == "model" {
                model = text.clone();
            }
            fields.insert(name, text.into());
        }
    }
    let record = Value::Object(fields);
    if let Err(r) =
        openai_gate(&state, "/v1/audio/transcriptions", &headers, &json!({"model": model, "fields": record}))
    {
        return *r;
    }
    let Some((fname, len)) = file else {
        return json_error(400, json!({"error": {"message": "file is required", "type": "invalid_request_error"}}));
    };
    Json(json!({"text": format!("transcribed {fname} ({len} bytes) with {model}")})).into_response()
}

pub(crate) async fn responses(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = match openai_gate(&state, "/v1/responses", &headers, &body) {
        Ok(m) => m,
        Err(r) => return *r,
    };
    if let Some(ms) = directives(&model).slow_ms {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
    let input = match &body["input"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let reply = format!("Echo: {input}");
    let usage = json!({"input_tokens": words(&input).max(1), "output_tokens": words(&reply), "total_tokens": words(&input).max(1) + words(&reply)});
    let response = |status: &str, text: &str| {
        json!({"id": "resp_mock1", "object": "response", "status": status, "model": model,
            "output": [{"type": "message", "id": "msg_mock1", "role": "assistant", "status": status,
                        "content": [{"type": "output_text", "text": text, "annotations": []}]}],
            "usage": usage})
    };
    if body["stream"].as_bool() == Some(true) {
        let mut ev = vec![format!(
            "event: response.created\ndata: {}\n\n",
            json!({"type": "response.created", "response": response("in_progress", "")})
        )];
        for w in reply.split(' ') {
            ev.push(format!("event: response.output_text.delta\ndata: {}\n\n", json!({"type": "response.output_text.delta", "item_id": "msg_mock1", "output_index": 0, "content_index": 0, "delta": format!("{w} ")})));
        }
        ev.push(format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type": "response.completed", "response": response("completed", &reply)})
        ));
        return sse(ev);
    }
    Json(response("completed", &reply)).into_response()
}

pub(crate) async fn responses_compact(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = openai_gate(&state, "/v1/responses/compact", &headers, &body) {
        return *r;
    }
    Json(json!({"id": "resp_compact1", "object": "response.compaction", "created_at": 1, "output": [
        {"id": "cmp_mock1", "type": "compaction", "encrypted_content": "opaque"},
    ], "usage": {"input_tokens": 5, "output_tokens": 1, "total_tokens": 6}}))
    .into_response()
}

// ---------------------------------------------------------------------------------------------
// Instance metadata (AWS IMDSv2, Google metadata server)
// ---------------------------------------------------------------------------------------------

pub(crate) async fn imds_token(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    state.record("/imds/token", &headers, &Value::Null);
    if !headers.contains_key("x-aws-ec2-metadata-token-ttl-seconds") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    "imds-session-token".into_response()
}

fn imds_ok(headers: &HeaderMap) -> bool {
    headers.get("x-aws-ec2-metadata-token").and_then(|v| v.to_str().ok()) == Some("imds-session-token")
}

pub(crate) async fn imds_roles(headers: HeaderMap) -> Response {
    if !imds_ok(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    "mock-instance-role\n".into_response()
}

pub(crate) async fn imds_role_creds(
    State(state): State<Arc<MockState>>,
    Path(role): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !imds_ok(&headers) || role != "mock-instance-role" {
        return StatusCode::NOT_FOUND.into_response();
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"Code": "Success", "AccessKeyId": "ASIAMOCKIMDS", "SecretAccessKey": "imds-secret", "Token": "imds-creds-token", "Expiration": "2030-01-01T00:00:00Z"}))
        .into_response()
}

/// The credentials endpoint of an ECS task or an EKS pod, which wants the container's token.
pub(crate) async fn container_creds(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("mock-container-token") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"AccessKeyId": "ASIAMOCKCONTAINER", "SecretAccessKey": "container-secret", "Token": "container-creds-token", "Expiration": "2030-01-01T00:00:00Z", "RoleArn": "arn:aws:iam::1:role/task"}))
        .into_response()
}

pub(crate) async fn gce_token(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    if headers.get("metadata-flavor").and_then(|v| v.to_str().ok()) != Some("Google") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let n = state.tokens_issued.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({"access_token": format!("ya29.mock-gce-{n}"), "expires_in": 3599, "token_type": "Bearer"}))
        .into_response()
}

pub(crate) async fn gce_project(headers: HeaderMap) -> Response {
    if headers.get("metadata-flavor").and_then(|v| v.to_str().ok()) != Some("Google") {
        return StatusCode::FORBIDDEN.into_response();
    }
    "gce-project".into_response()
}

// ---------------------------------------------------------------------------------------------
// Replicate predictions
// ---------------------------------------------------------------------------------------------

fn replicate_error(status: u16, detail: &str) -> Response {
    json_error(status, json!({"title": "Error", "detail": detail, "status": status}))
}

async fn replicate_create(state: Arc<MockState>, model: String, headers: HeaderMap, body: Value) -> Response {
    let mut recorded = body.clone();
    recorded["model"] = model.clone().into();
    let call_no = state.record("/replicate/predictions", &headers, &recorded);
    if !bearer_ok(&state, &headers) {
        return replicate_error(401, "Unauthenticated");
    }
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return replicate_error(status, msg);
    }
    let prompt = body["input"]["prompt"].as_str().unwrap_or_default();
    let reply = format!("Echo: {prompt}");
    let id = format!("pred{call_no}");
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("localhost");
    let urls = json!({"get": format!("http://{host}/v1/predictions/{id}"), "stream": format!("http://{host}/v1/predictions/{id}/stream")});
    let words: Vec<String> =
        reply.split(' ').enumerate().map(|(i, w)| if i == 0 { w.to_string() } else { format!(" {w}") }).collect();
    let settled = json!({"id": id, "status": "succeeded", "output": words, "urls": urls,
        "metrics": {"input_token_count": words_count(prompt), "output_token_count": words_count(&reply)}});
    let streaming = body["stream"].as_bool() == Some(true);
    let polls = if model.contains("poll") { 2 } else { 0 };
    state.predictions.lock().unwrap().insert(id.clone(), (settled.clone(), polls));
    if streaming || polls > 0 {
        return (StatusCode::CREATED, Json(json!({"id": id, "status": "starting", "urls": urls}))).into_response();
    }
    (StatusCode::CREATED, Json(settled)).into_response()
}

fn words_count(s: &str) -> u64 {
    words(s).max(1)
}

pub(crate) async fn replicate_create_official(
    State(state): State<Arc<MockState>>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    replicate_create(state, format!("{owner}/{name}"), headers, body).await
}

pub(crate) async fn replicate_create_versioned(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let model = format!("version:{}", body["version"].as_str().unwrap_or_default());
    replicate_create(state, model, headers, body).await
}

pub(crate) async fn replicate_get(
    State(state): State<Arc<MockState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !bearer_ok(&state, &headers) {
        return replicate_error(401, "Unauthenticated");
    }
    let mut preds = state.predictions.lock().unwrap();
    let Some((settled, polls)) = preds.get_mut(&id) else {
        return replicate_error(404, "Not found");
    };
    if *polls > 0 {
        *polls -= 1;
        return Json(json!({"id": id, "status": "processing", "urls": settled["urls"]})).into_response();
    }
    Json(settled.clone()).into_response()
}

pub(crate) async fn replicate_stream(
    State(state): State<Arc<MockState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !bearer_ok(&state, &headers) {
        return replicate_error(401, "Unauthenticated");
    }
    let Some((settled, _)) = state.predictions.lock().unwrap().get(&id).cloned() else {
        return replicate_error(404, "Not found");
    };
    let mut ev: Vec<String> = settled["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|w| format!("event: output\nid: {id}\ndata: {w}\n\n"))
        .collect();
    ev.push("event: done\ndata: {}\n\n".into());
    sse(ev)
}
