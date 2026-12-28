//! Mock endpoints for the enterprise clouds: Databricks, Snowflake Cortex, SAP AI Core, IBM
//! watsonx.ai, Amazon SageMaker and OCI Generative AI, with their token endpoints. Each checks the
//! provider's own sign-in, translates to the OpenAI mock and back, so replies are the same echo.

use std::{collections::HashMap, sync::Arc, sync::atomic::Ordering};

use axum::{
    Form, Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use bytes::Bytes;
use serde_json::{Value, json};

use super::{MockState, openai_chat, openai_embeddings};

pub(crate) const DATABRICKS_TOKEN: &str = "databricks-oauth-mock";
pub(crate) const SAP_TOKEN: &str = "sap-oauth-mock";
pub(crate) const IAM_TOKEN: &str = "iam-mock";

fn json_error(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

fn bearer(headers: &HeaderMap) -> &str {
    header_str(headers, "authorization").strip_prefix("Bearer ").unwrap_or_default()
}

/// The headers the OpenAI mock accepts.
fn as_openai(state: &MockState, headers: &HeaderMap) -> HeaderMap {
    let mut h = headers.clone();
    h.insert(header::AUTHORIZATION, format!("Bearer {}", state.api_key).parse().unwrap());
    h
}

/// Records a request under its own path without counting it against a model's directives.
fn note(state: &MockState, path: &str, headers: &HeaderMap, body: &Value) {
    let mut b = body.clone();
    if let Some(o) = b.as_object_mut() {
        o.remove("model");
    }
    state.record(path, headers, &b);
}

/// HTTP basic credentials as (user, password).
fn basic(headers: &HeaderMap) -> Option<(String, String)> {
    let enc = header_str(headers, "authorization").strip_prefix("Basic ")?;
    let raw = base64::engine::general_purpose::STANDARD.decode(enc).ok()?;
    let s = String::from_utf8(raw).ok()?;
    let (u, p) = s.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

async fn body_json(resp: Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap_or_default();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn body_bytes(resp: Response) -> (StatusCode, Bytes) {
    let status = resp.status();
    (status, axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Token endpoints: Databricks and SAP (client credentials, basic auth), IBM IAM (API key)
// ---------------------------------------------------------------------------------------------

fn client_credentials(state: &MockState, headers: &HeaderMap, form: &HashMap<String, String>, token: &str) -> Response {
    let secret_ok = basic(headers).is_some_and(|(_, secret)| secret == state.api_key);
    if !secret_ok || form.get("grant_type").map(String::as_str) != Some("client_credentials") {
        return json_error(401, json!({"error": "invalid_client"}));
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"access_token": token, "token_type": "Bearer", "expires_in": 3600})).into_response()
}

pub(crate) async fn databricks_token(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.record("/oidc/v1/token", &headers, &json!(form));
    if form.get("scope").map(String::as_str) != Some("all-apis") {
        return json_error(400, json!({"error": "invalid_scope"}));
    }
    client_credentials(&state, &headers, &form, DATABRICKS_TOKEN)
}

pub(crate) async fn sap_token(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    state.record("/oauth/token", &headers, &json!(form));
    client_credentials(&state, &headers, &form, SAP_TOKEN)
}

pub(crate) async fn ibm_iam(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut shown = form.clone();
    shown.remove("apikey");
    state.record("/identity/token", &headers, &json!(shown));
    if form.get("grant_type").map(String::as_str) != Some("urn:ibm:params:oauth:grant-type:apikey")
        || form.get("apikey") != Some(&state.api_key)
    {
        return json_error(
            400,
            json!({"errorCode": "BXNIM0415E", "errorMessage": "Provided API key could not be found."}),
        );
    }
    state.tokens_issued.fetch_add(1, Ordering::SeqCst);
    Json(json!({"access_token": IAM_TOKEN, "token_type": "Bearer", "expires_in": 3600})).into_response()
}

// ---------------------------------------------------------------------------------------------
// Databricks: /serving-endpoints/chat/completions, /serving-endpoints/embeddings
// ---------------------------------------------------------------------------------------------

fn databricks_gate(state: &MockState, headers: &HeaderMap) -> Result<HeaderMap, Box<Response>> {
    let t = bearer(headers);
    if t != state.api_key && t != DATABRICKS_TOKEN {
        return Err(Box::new(json_error(
            401,
            json!({"error_code": "UNAUTHENTICATED", "message": "Invalid access token."}),
        )));
    }
    Ok(as_openai(state, headers))
}

pub(crate) async fn databricks_chat(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    note(&state, "/serving-endpoints/chat/completions", &headers, &body);
    match databricks_gate(&state, &headers) {
        Ok(h) => openai_chat(State(state), h, Json(body)).await,
        Err(r) => *r,
    }
}

pub(crate) async fn databricks_embeddings(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    match databricks_gate(&state, &headers) {
        Ok(h) => openai_embeddings(State(state), h, Json(body)).await,
        Err(r) => *r,
    }
}

// ---------------------------------------------------------------------------------------------
// Snowflake Cortex: /api/v2/cortex/v1/chat/completions, /api/v2/cortex/inference:embed
// ---------------------------------------------------------------------------------------------

fn snowflake_gate(state: &MockState, headers: &HeaderMap) -> Result<HeaderMap, Box<Response>> {
    let token = bearer(headers);
    let ok = match header_str(headers, "x-snowflake-authorization-token-type") {
        "PROGRAMMATIC_ACCESS_TOKEN" => token == state.api_key,
        "KEYPAIR_JWT" => {
            let parts: Vec<&str> = token.split('.').collect();
            let claims: Value = parts
                .get(1)
                .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p).ok())
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
            parts.len() == 3
                && claims["iss"].as_str().is_some_and(|i| i.contains(".SHA256:"))
                && claims["sub"].as_str().is_some_and(|s| s.contains('.'))
        }
        _ => false,
    };
    if !ok {
        return Err(Box::new(json_error(401, json!({"code": "390303", "message": "Invalid OAuth access token."}))));
    }
    Ok(as_openai(state, headers))
}

pub(crate) async fn snowflake_chat(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    note(&state, "/api/v2/cortex/v1/chat/completions", &headers, &body);
    match snowflake_gate(&state, &headers) {
        Ok(h) => openai_chat(State(state), h, Json(body)).await,
        Err(r) => *r,
    }
}

pub(crate) async fn snowflake_embed(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    note(&state, "/api/v2/cortex/inference:embed", &headers, &body);
    let h = match snowflake_gate(&state, &headers) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    let req = json!({"model": body["model"], "input": body["text"]});
    let (status, v) = body_json(openai_embeddings(State(state), h, Json(req)).await).await;
    if !status.is_success() {
        return json_error(status.as_u16(), v);
    }
    let data: Vec<Value> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| json!({"object": "embedding", "index": d["index"], "embedding": [d["embedding"]]}))
        .collect();
    Json(json!({"object": "list", "data": data, "model": body["model"], "usage": {"total_tokens": v["usage"]["prompt_tokens"]}}))
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// SAP AI Core: /v2/inference/deployments/{id}/chat/completions?api-version=…
// ---------------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub(crate) struct ApiVersion {
    #[serde(rename = "api-version")]
    api_version: Option<String>,
}

pub(crate) async fn sap_chat(
    State(state): State<Arc<MockState>>,
    Path(deployment): Path<String>,
    Query(q): Query<ApiVersion>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    note(&state, &format!("/v2/inference/deployments/{deployment}/chat/completions"), &headers, &body);
    if q.api_version.is_none() {
        return json_error(400, json!({"error": {"message": "api-version is required"}}));
    }
    if header_str(&headers, "ai-resource-group").is_empty() {
        return json_error(400, json!({"error": {"message": "Missing header AI-Resource-Group"}}));
    }
    if bearer(&headers) != SAP_TOKEN {
        return json_error(401, json!({"error": {"message": "Unauthorized"}}));
    }
    body["model"] = deployment.into();
    let h = as_openai(&state, &headers);
    openai_chat(State(state), h, Json(body)).await
}

// ---------------------------------------------------------------------------------------------
// watsonx.ai: /ml/v1/text/chat, /ml/v1/text/chat_stream, /ml/v1/text/embeddings (?version=…)
// ---------------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub(crate) struct Version {
    version: Option<String>,
}

fn watsonx_gate(state: &MockState, headers: &HeaderMap, q: &Version, body: &Value) -> Result<HeaderMap, Box<Response>> {
    let err = |status: u16, code: &str, message: &str| {
        Box::new(json_error(status, json!({"errors": [{"code": code, "message": message}], "status_code": status})))
    };
    if q.version.is_none() {
        return Err(err(400, "missing_version", "version is required"));
    }
    if bearer(headers) != IAM_TOKEN {
        return Err(err(401, "authentication_token_not_valid", "Failed to authenticate the request"));
    }
    if body.get("project_id").is_none() && body.get("space_id").is_none() {
        return Err(err(400, "invalid_request_entity", "Either project_id or space_id must be specified"));
    }
    Ok(as_openai(state, headers))
}

async fn watsonx_chat_inner(
    state: Arc<MockState>,
    q: Version,
    headers: HeaderMap,
    body: Value,
    stream: bool,
) -> Response {
    let path = if stream { "/ml/v1/text/chat_stream" } else { "/ml/v1/text/chat" };
    note(&state, path, &headers, &body);
    let h = match watsonx_gate(&state, &headers, &q, &body) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    let mut req = body.clone();
    if let Some(o) = req.as_object_mut() {
        if let Some(m) = o.remove("model_id") {
            o.insert("model".into(), m);
        }
        o.remove("project_id");
        o.remove("space_id");
        if stream {
            o.insert("stream".into(), true.into());
            o.insert("stream_options".into(), json!({"include_usage": true}));
        }
    }
    openai_chat(State(state), h, Json(req)).await
}

pub(crate) async fn watsonx_chat(
    State(state): State<Arc<MockState>>,
    Query(q): Query<Version>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    watsonx_chat_inner(state, q, headers, body, false).await
}

pub(crate) async fn watsonx_chat_stream(
    State(state): State<Arc<MockState>>,
    Query(q): Query<Version>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    watsonx_chat_inner(state, q, headers, body, true).await
}

pub(crate) async fn watsonx_embeddings(
    State(state): State<Arc<MockState>>,
    Query(q): Query<Version>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    note(&state, "/ml/v1/text/embeddings", &headers, &body);
    let h = match watsonx_gate(&state, &headers, &q, &body) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    let req = json!({"model": body["model_id"], "input": body["inputs"]});
    let (status, v) = body_json(openai_embeddings(State(state), h, Json(req)).await).await;
    if !status.is_success() {
        return json_error(status.as_u16(), v);
    }
    let results: Vec<Value> =
        v["data"].as_array().into_iter().flatten().map(|d| json!({"embedding": d["embedding"]})).collect();
    Json(json!({"model_id": body["model_id"], "results": results, "input_token_count": v["usage"]["prompt_tokens"]}))
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// SageMaker: /endpoints/{name}/invocations, /endpoints/{name}/invocations-response-stream
// ---------------------------------------------------------------------------------------------

pub(crate) async fn sagemaker(
    State(state): State<Arc<MockState>>,
    Path((endpoint, action)): Path<(String, String)>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    note(&state, &format!("/endpoints/{endpoint}/{action}"), &headers, &body);
    let auth = header_str(&headers, "authorization");
    if !(auth.starts_with("AWS4-HMAC-SHA256 Credential=") && auth.contains("/sagemaker/aws4_request"))
        || !headers.contains_key("x-amz-date")
    {
        return json_error(403, json!({"message": "The security token included in the request is invalid."}));
    }
    let h = as_openai(&state, &headers);
    if let Some(inputs) = body.get("inputs").cloned() {
        // Text Embeddings Inference: a bare array of vectors.
        let (status, v) =
            body_json(openai_embeddings(State(state), h, Json(json!({"model": endpoint, "input": inputs}))).await)
                .await;
        if !status.is_success() {
            return json_error(status.as_u16(), v);
        }
        let vectors: Vec<Value> = v["data"].as_array().into_iter().flatten().map(|d| d["embedding"].clone()).collect();
        return Json(Value::Array(vectors)).into_response();
    }
    body["model"] = endpoint.into();
    match action.as_str() {
        "invocations" => {
            let resp = openai_chat(State(state), h, Json(body)).await;
            let status = resp.status();
            if status.is_client_error() || status.is_server_error() {
                // A container's own error comes back wrapped as a 424.
                let (_, v) = body_json(resp).await;
                return json_error(
                    424,
                    json!({"ErrorCode": "CLIENT_ERROR_FROM_MODEL", "OriginalStatusCode": status.as_u16(),
                        "OriginalMessage": v.to_string(), "message": v.to_string()}),
                );
            }
            resp
        }
        "invocations-response-stream" => {
            let resp = openai_chat(State(state), h, Json(body)).await;
            if !resp.status().is_success() {
                return resp;
            }
            let (_, sse) = body_bytes(resp).await;
            // Cut the server-sent events into uneven pieces, as a container's stream arrives.
            let mut events = Vec::new();
            for piece in sse.chunks(37) {
                events.push(Bytes::from(super::more::lv_event(
                    &[
                        (":event-type", "PayloadPart"),
                        (":content-type", "application/octet-stream"),
                        (":message-type", "event"),
                    ],
                    piece,
                )));
            }
            let s = futures::stream::iter(events.into_iter().map(Ok::<Bytes, std::io::Error>));
            Response::builder()
                .header(header::CONTENT_TYPE, "application/vnd.amazon.eventstream")
                .body(Body::from_stream(s))
                .unwrap()
        }
        _ => json_error(404, json!({"message": "Unknown action"})),
    }
}

// ---------------------------------------------------------------------------------------------
// OCI Generative AI: /20231130/actions/chat, /20231130/actions/embedText
// ---------------------------------------------------------------------------------------------

fn oci_gate(headers: &HeaderMap, raw_len: usize) -> Result<(), Box<Response>> {
    let auth = header_str(headers, "authorization");
    let well_formed = auth.starts_with("Signature version=\"1\",keyId=\"")
        && auth.contains("algorithm=\"rsa-sha256\"")
        && auth.contains("headers=\"(request-target) date host x-content-sha256 content-type content-length\"")
        && auth.contains("signature=\"");
    let lengths_match = header_str(headers, "content-length").parse::<usize>().ok() == Some(raw_len);
    if !well_formed
        || !lengths_match
        || header_str(headers, "x-content-sha256").is_empty()
        || header_str(headers, "date").is_empty()
    {
        return Err(Box::new(json_error(
            401,
            json!({"code": "NotAuthenticated", "message": "The required information to complete authentication was not provided."}),
        )));
    }
    Ok(())
}

fn oci_text(content: &Value) -> String {
    content.as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" ")
}

pub(crate) async fn oci_chat(State(state): State<Arc<MockState>>, headers: HeaderMap, raw: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    note(&state, "/20231130/actions/chat", &headers, &body);
    if let Err(r) = oci_gate(&headers, raw.len()) {
        return *r;
    }
    let model = body.pointer("/servingMode/modelId").or_else(|| body.pointer("/servingMode/endpointId"));
    let chat = &body["chatRequest"];
    if body["compartmentId"].as_str().is_none() || model.is_none() || chat["apiFormat"] != "GENERIC" {
        return json_error(400, json!({"code": "InvalidParameter", "message": "Invalid chat request"}));
    }
    let messages: Vec<Value> = chat["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| json!({"role": m["role"].as_str().unwrap_or_default().to_lowercase(), "content": oci_text(&m["content"])}))
        .collect();
    let req = json!({"model": model, "messages": messages, "max_tokens": chat["maxTokens"]});
    let h = as_openai(&state, &headers);
    let (status, v) = body_json(openai_chat(State(state), h, Json(req)).await).await;
    if !status.is_success() {
        let message = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("error");
        return json_error(status.as_u16(), json!({"code": "Error", "message": message}));
    }
    let text = v.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or_default().to_string();
    let usage = json!({"promptTokens": v["usage"]["prompt_tokens"], "completionTokens": v["usage"]["completion_tokens"], "totalTokens": v["usage"]["total_tokens"]});
    if chat["isStream"] == true {
        let ws: Vec<&str> = text.split(' ').collect();
        let mut events = Vec::new();
        for (i, w) in ws.iter().enumerate() {
            let piece = if i + 1 < ws.len() { format!("{w} ") } else { w.to_string() };
            let ev =
                json!({"index": 0, "message": {"role": "ASSISTANT", "content": [{"type": "TEXT", "text": piece}]}});
            events.push(Bytes::from(format!("data: {ev}\n\n")));
        }
        events.push(Bytes::from(format!("data: {}\n\n", json!({"finishReason": "stop", "usage": usage}))));
        let s = futures::stream::iter(events.into_iter().map(Ok::<Bytes, std::io::Error>));
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    Json(json!({
        "modelId": model,
        "modelVersion": "1.0",
        "chatResponse": {
            "apiFormat": "GENERIC",
            "timeCreated": "2026-01-01T00:00:00.000Z",
            "choices": [{"index": 0, "message": {"role": "ASSISTANT", "content": [{"type": "TEXT", "text": text}]}, "finishReason": "stop"}],
            "usage": usage,
        }
    }))
    .into_response()
}

pub(crate) async fn oci_embed(State(state): State<Arc<MockState>>, headers: HeaderMap, raw: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    note(&state, "/20231130/actions/embedText", &headers, &body);
    if let Err(r) = oci_gate(&headers, raw.len()) {
        return *r;
    }
    let model = body.pointer("/servingMode/modelId").cloned().unwrap_or(Value::Null);
    let h = as_openai(&state, &headers);
    let (status, v) =
        body_json(openai_embeddings(State(state), h, Json(json!({"model": model, "input": body["inputs"]}))).await)
            .await;
    if !status.is_success() {
        return json_error(status.as_u16(), json!({"code": "Error", "message": "embedding failed"}));
    }
    let vectors: Vec<Value> = v["data"].as_array().into_iter().flatten().map(|d| d["embedding"].clone()).collect();
    Json(json!({"id": "emb-1", "embeddings": vectors, "modelId": model})).into_response()
}
