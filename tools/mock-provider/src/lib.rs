//! A deterministic mock of the OpenAI and Anthropic APIs.
//!
//! Behaviour is controlled by directives embedded in the requested model name, so tests need
//! no extra configuration:
//!
//! | directive    | effect                                                               |
//! |--------------|----------------------------------------------------------------------|
//! | `fail-<code>`| always fail with HTTP `<code>` in the provider's error format         |
//! | `flaky-<n>`  | the first `n` calls for this model fail with 503, later calls succeed |
//! | `slow-<ms>`  | wait `<ms>` before responding (before the first byte when streaming)  |
//! | `drip-<ms>`  | streams: wait `<ms>` between chunks                                   |
//! | `context`    | fail with a context-window-exceeded error                             |
//! | `tool`       | call the first tool in the request with `{"location":"Paris"}`        |
//! | `nousage`    | omit usage from responses                                             |
//! | `midfail`    | streams: send two chunks, then an error event                         |
//!
//! Responses echo the last user message: `Echo: <text>`. Token counts are whitespace word counts.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

mod batches;
mod cloud;
mod cloud_batches;
mod echo;
mod enterprise;
pub mod mail;
pub mod mcp;
mod media;
mod more;
pub mod realtime;
mod retrieval;
mod search;
mod secrets;
pub use secrets::{MOCK_KMS_KEY, mock_wrap};
mod videos;

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

#[derive(Debug, Default)]
pub struct MockState {
    pub api_key: String,
    /// OAuth/STS tokens issued, to check credential caching.
    pub tokens_issued: std::sync::atomic::AtomicU32,
    /// Replicate predictions: id → (settled prediction, polls before it settles).
    pub(crate) predictions: Mutex<HashMap<String, (Value, u32)>>,
    requests: Mutex<Vec<RecordedRequest>>,
    calls_per_model: Mutex<HashMap<String, u32>>,
    /// Uploaded and result files, by id.
    pub(crate) files: Mutex<HashMap<String, Vec<u8>>>,
    /// Batches by id, as they stand.
    pub(crate) batches: Mutex<HashMap<String, Value>>,
    /// Videos by id, as they stand.
    pub(crate) videos: Mutex<HashMap<String, Value>>,
    /// Secret managers' secrets, each as its versions (see `secrets`).
    pub(crate) secrets: Mutex<HashMap<String, Vec<String>>>,
    /// Tokens Vault issued at sign-in that still work.
    pub(crate) vault_logins: Mutex<std::collections::HashSet<String>>,
    /// Mail taken by the SMTP listener, when one runs ([`mail::serve_smtp`]).
    pub mail: Mutex<Vec<mail::Mail>>,
    /// How many times each image or audio job has been read (see `media`).
    pub(crate) media_polls: Mutex<HashMap<String, u32>>,
}

impl MockState {
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn record(&self, path: &str, headers: &HeaderMap, body: &Value) -> u32 {
        let headers =
            headers.iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string())).collect();
        self.requests.lock().unwrap().push(RecordedRequest { path: path.into(), headers, body: body.clone() });
        let model = body.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
        let mut calls = self.calls_per_model.lock().unwrap();
        let n = calls.entry(model).or_default();
        *n += 1;
        *n
    }
}

/// A running mock server. Dropping it stops the server.
pub struct MockProvider {
    pub addr: SocketAddr,
    pub state: Arc<MockState>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockProvider {
    /// Starts a server on an ephemeral localhost port.
    pub async fn start(api_key: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock provider");
        Self::serve(listener, api_key).await
    }

    pub async fn serve(listener: tokio::net::TcpListener, api_key: &str) -> Self {
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(MockState { api_key: api_key.to_string(), ..Default::default() });
        let app = router(state.clone());
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        Self { addr, state, handle }
    }

    /// Base URL for OpenAI-style clients (`…/v1`).
    pub fn openai_base(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// Base URL for Anthropic-style clients (the adapter appends `/v1/messages`).
    pub fn anthropic_base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub fn router(state: Arc<MockState>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(openai_chat))
        .route("/guardrail", post(guardrail_allow))
        .route("/echo", axum::routing::any(echo::echo))
        .route("/v1/realtime", get(realtime::realtime))
        .route("/openai/realtime", get(realtime::realtime))
        .route("/echo/{*rest}", axum::routing::any(echo::echo))
        .route("/v1/files", post(batches::upload))
        .route("/v1/files/{id}/content", get(batches::content))
        .route("/v1/batches", post(batches::create))
        .route("/v1/batches/{id}", get(batches::get))
        .route("/v1/batches/{id}/cancel", post(batches::cancel))
        .route("/openai/files", post(batches::upload))
        .route("/openai/files/{id}/content", get(batches::content))
        .route("/openai/batches", post(batches::create))
        .route("/openai/batches/{id}", get(batches::get))
        .route("/openai/batches/{id}/cancel", post(batches::cancel))
        .route("/v1/embeddings", post(openai_embeddings))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/messages/count_tokens", post(anthropic_count_tokens))
        .route("/openai/deployments/{deployment}/chat/completions", post(more::azure_chat))
        .route("/openai/deployments/{deployment}/embeddings", post(more::azure_embeddings))
        .route("/v1beta/models/{model_action}", post(more::gemini))
        .route("/model/{model}/{action}", post(more::bedrock))
        .route("/v2/chat", post(more::cohere_chat))
        .route("/oidc/v1/token", post(enterprise::databricks_token))
        .route("/oauth/token", post(enterprise::sap_token))
        .route("/identity/token", post(enterprise::ibm_iam))
        .route("/serving-endpoints/chat/completions", post(enterprise::databricks_chat))
        .route("/serving-endpoints/embeddings", post(enterprise::databricks_embeddings))
        .route("/api/v2/cortex/v1/chat/completions", post(enterprise::snowflake_chat))
        .route("/api/v2/cortex/inference:embed", post(enterprise::snowflake_embed))
        .route("/v2/inference/deployments/{deployment}/chat/completions", post(enterprise::sap_chat))
        .route("/ml/v1/text/chat", post(enterprise::watsonx_chat))
        .route("/ml/v1/text/chat_stream", post(enterprise::watsonx_chat_stream))
        .route("/ml/v1/text/embeddings", post(enterprise::watsonx_embeddings))
        .route("/endpoints/{endpoint}/{action}", post(enterprise::sagemaker))
        .route("/20231130/actions/chat", post(enterprise::oci_chat))
        .route("/20231130/actions/embedText", post(enterprise::oci_embed))
        .route("/v2/rerank", post(more::cohere_rerank))
        .route("/v2/embed", post(more::cohere_embed))
        .route("/api/chat", post(more::ollama_chat))
        .route("/api/embed", post(more::ollama_embed))
        .route("/google/token", post(cloud::google_token))
        .route("/azure/{tenant}/oauth2/v2.0/token", post(cloud::azure_token))
        .route("/sts/", post(cloud::sts))
        .route("/latest/api/token", axum::routing::put(cloud::imds_token))
        .route("/latest/meta-data/iam/security-credentials/", get(cloud::imds_roles))
        .route("/latest/meta-data/iam/security-credentials/{role}", get(cloud::imds_role_creds))
        .route("/ecs/credentials", get(cloud::container_creds))
        .route("/computeMetadata/v1/instance/service-accounts/default/token", get(cloud::gce_token))
        .route("/computeMetadata/v1/project/project-id", get(cloud::gce_project))
        .route(
            "/v1/projects/{project}/locations/{location}/publishers/{publisher}/models/{model_action}",
            post(cloud::vertex),
        )
        .route("/v1/completions", post(cloud::completions))
        .route("/v1/images/generations", post(cloud::images))
        .route("/v1/moderations", post(cloud::moderations))
        .route("/v1/ocr", post(search::ocr))
        .route("/v1/videos", post(videos::create))
        .route("/v1/videos/{id}", get(videos::get).delete(videos::delete))
        .route("/v1/videos/{id}/content", get(videos::content))
        .route("/v1/videos/{id}/remix", post(videos::remix))
        .route("/search/{provider}/search", post(search::search_post).get(search::search_get))
        .route("/search/brave/res/v1/web/search", get(search::brave))
        .route("/search/google_pse/customsearch/v1", get(search::google))
        .route("/v1/audio/speech", post(cloud::speech))
        .route("/v1/audio/transcriptions", post(cloud::transcriptions))
        .route("/v1/audio/translations", post(cloud::transcriptions))
        .route("/v1/responses", post(cloud::responses))
        .route("/v1/responses/compact", post(cloud::responses_compact))
        .route("/v1/models/{owner}/{name}/predictions", post(cloud::replicate_create_official))
        .route("/v1/predictions", post(cloud::replicate_create_versioned))
        .route("/v1/predictions/{id}", get(cloud::replicate_get))
        .route("/v1/predictions/{id}/stream", get(cloud::replicate_stream))
        .route("/_mock/requests", get(list_requests))
        .route("/_mock/mail", get(mail::list))
        .route("/vault/v1/auth/{mount}/login", post(secrets::vault_login))
        .route("/vault/v1/{mount}/{*path}", get(secrets::vault_read).post(secrets::vault_write))
        .route("/aws-sm/", post(secrets::aws_secrets))
        .route("/gsm/v1/projects/{project}/secrets", post(secrets::google_create))
        .route("/gsm/v1/projects/{project}/secrets/{secret_action}", post(secrets::google_add_version))
        .route("/gsm/v1/projects/{project}/secrets/{secret}/versions/{version}", get(secrets::google_access))
        .route("/kv-login/{tenant}/oauth2/v2.0/token", post(secrets::kv_login))
        .route("/kv-imds/metadata/identity/oauth2/token", get(secrets::kv_managed_identity))
        .route("/kv/secrets/{name}", get(secrets::kv_latest).put(secrets::kv_set))
        .route("/kv/secrets/{name}/{version}", get(secrets::kv_version))
        .route("/gkms/v1/{*key}", post(secrets::google_kms_decrypt))
        .route("/aws-kms/", post(secrets::aws_kms))
        .route("/conjur/authn/{account}/{login}/authenticate", post(secrets::conjur_login))
        .route("/conjur/secrets/{account}/variable/{id}", get(secrets::conjur_read).post(secrets::conjur_write))
        .route("/custom-sm/secrets/{*name}", get(secrets::custom_read).put(secrets::custom_write))
        .nest("/media", media::router())
        .nest("/retrieval", retrieval::router())
        .nest("/cloud-batches", cloud_batches::router())
        .with_state(state)
        .nest_service("/mcp", mcp::service())
}

async fn list_requests(State(state): State<Arc<MockState>>) -> Json<Value> {
    let reqs: Vec<Value> =
        state.requests().into_iter().map(|r| json!({"path": r.path, "headers": r.headers, "body": r.body})).collect();
    Json(Value::Array(reqs))
}

// ---------------------------------------------------------------------------------------------
// Directives
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Directives {
    fail: Option<u16>,
    flaky: Option<u32>,
    slow_ms: Option<u64>,
    drip_ms: Option<u64>,
    context: bool,
    tool: bool,
    no_usage: bool,
    mid_fail: bool,
    /// Prompt tokens reported as read from the provider's cache (`cached-N`).
    cached: Option<u64>,
}

fn directives(model: &str) -> Directives {
    let mut d = Directives::default();
    for part in model.split(['-', '/', ':', '_']).collect::<Vec<_>>().windows(2) {
        match part[0] {
            "fail" => d.fail = part[1].parse().ok(),
            "flaky" => d.flaky = part[1].parse().ok(),
            "slow" => d.slow_ms = part[1].parse().ok(),
            "drip" => d.drip_ms = part[1].parse().ok(),
            "cached" => d.cached = part[1].parse().ok(),
            _ => {}
        }
    }
    d.context = model.contains("context");
    d.tool = model.contains("tool");
    d.no_usage = model.contains("nousage");
    d.mid_fail = model.contains("midfail");
    d
}

/// Returns the error status to emit for this call, if any.
fn failure_for(d: &Directives, call_no: u32) -> Option<(u16, &'static str)> {
    if let Some(code) = d.fail {
        return Some((code, "mock failure"));
    }
    if d.context {
        return Some((
            400,
            "This model's maximum context length is 10 tokens. However, your messages resulted in 99 tokens",
        ));
    }
    if d.flaky.is_some_and(|n| call_no <= n) {
        return Some((503, "mock transient failure"));
    }
    None
}

fn words(s: &str) -> u64 {
    s.split_whitespace().count() as u64
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" ")
        }
        _ => String::new(),
    }
}

fn last_user_text(messages: &[Value]) -> String {
    messages.iter().rev().find(|m| m["role"] == "user").map(|m| content_text(&m["content"])).unwrap_or_default()
}

fn prompt_words(body: &Value) -> u64 {
    let mut n =
        body["messages"].as_array().map(|ms| ms.iter().map(|m| words(&content_text(&m["content"]))).sum()).unwrap_or(0);
    n += words(&content_text(&body["system"]));
    n.max(1)
}

fn first_tool_name(body: &Value, anthropic: bool) -> String {
    let tools = body["tools"].as_array();
    tools
        .and_then(|t| t.first())
        .and_then(|t| if anthropic { t["name"].as_str() } else { t["function"]["name"].as_str() })
        .unwrap_or("get_weather")
        .to_string()
}

fn sse(events: Vec<String>, d: &Directives) -> Response {
    let (slow_ms, drip_ms) = (d.slow_ms, d.drip_ms.unwrap_or(1));
    let stream = async_stream::stream! {
        if let Some(ms) = slow_ms {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        for e in events {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(e));
            tokio::time::sleep(Duration::from_millis(drip_ms)).await;
        }
    };
    Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from_stream(stream)).unwrap()
}

// ---------------------------------------------------------------------------------------------
// OpenAI
// ---------------------------------------------------------------------------------------------

fn openai_error(status: u16, message: &str) -> Response {
    let code = match status {
        400 if message.contains("context length") => "context_length_exceeded",
        401 => "invalid_api_key",
        429 => "rate_limit_exceeded",
        _ => "mock_error",
    };
    let mut resp = (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"error": {"message": message, "type": "mock_error", "code": code}})),
    )
        .into_response();
    if status == 429 {
        resp.headers_mut().insert("retry-after", "0".parse().unwrap());
    }
    resp
}

/// A guardrail that allows everything, for measuring what calling one costs.
async fn guardrail_allow() -> Json<Value> {
    Json(json!({"action": "allow"}))
}

fn bearer_ok(state: &MockState, headers: &HeaderMap) -> bool {
    headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "))
        == Some(state.api_key.as_str())
}

async fn openai_chat(State(state): State<Arc<MockState>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let call_no = state.record("/v1/chat/completions", &headers, &body);
    if !bearer_ok(&state, &headers) {
        return openai_error(401, "Incorrect API key provided");
    }
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return openai_error(status, msg);
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let reply = format!("Echo: {}", last_user_text(&messages));
    let prompt = prompt_words(&body);
    let id = format!("chatcmpl-mock{call_no}");
    let tool_name = first_tool_name(&body, false);
    let stream = body["stream"].as_bool().unwrap_or(false);

    if !stream {
        if let Some(ms) = d.slow_ms {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let (message, finish, completion) = if d.tool {
            (
                json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_mock1", "type": "function", "function": {"name": tool_name, "arguments": "{\"location\":\"Paris\"}"}}]}),
                "tool_calls",
                3,
            )
        } else {
            (json!({"role": "assistant", "content": reply}), "stop", words(&reply))
        };
        let mut resp = json!({
            "id": id, "object": "chat.completion", "created": 1_700_000_000, "model": model,
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        });
        if !d.no_usage {
            resp["usage"] =
                json!({"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion});
            if let Some(cached) = d.cached {
                resp["usage"]["prompt_tokens_details"] = json!({"cached_tokens": cached.min(prompt)});
            }
        }
        return Json(resp).into_response();
    }

    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id": id, "object": "chat.completion.chunk", "created": 1_700_000_000, "model": model,
                   "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let mut events = vec![chunk(json!({"role": "assistant", "content": ""}), Value::Null)];

    let completion = if d.tool {
        events.push(chunk(json!({"tool_calls": [{"index": 0, "id": "call_mock1", "type": "function", "function": {"name": tool_name, "arguments": ""}}]}), Value::Null));
        events.push(chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"location\":"}}]}),
            Value::Null,
        ));
        events.push(chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}), Value::Null));
        events.push(chunk(json!({}), json!("tool_calls")));
        3
    } else {
        let ws: Vec<&str> = reply.split(' ').collect();
        for (i, w) in ws.iter().enumerate() {
            let text = if i + 1 < ws.len() { format!("{w} ") } else { w.to_string() };
            events.push(chunk(json!({"content": text}), Value::Null));
            if d.mid_fail && i == 1 {
                events.push(format!(
                    "data: {}\n\n",
                    json!({"error": {"message": "mock mid-stream failure", "code": 500}})
                ));
                return sse(events, &d);
            }
        }
        events.push(chunk(json!({}), json!("stop")));
        words(&reply)
    };
    let include_usage = body["stream_options"]["include_usage"].as_bool().unwrap_or(false);
    if include_usage && !d.no_usage {
        events.push(format!(
            "data: {}\n\n",
            json!({"id": id, "object": "chat.completion.chunk", "created": 1_700_000_000, "model": model, "choices": [],
                   "usage": {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}})
        ));
    }
    events.push("data: [DONE]\n\n".into());
    sse(events, &d)
}

/// Deterministic pseudo-embedding derived from the input text.
fn embed_text(text: &str, dims: usize) -> Vec<f64> {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    (0..dims)
        .map(|i| {
            let x = h.rotate_left((i % 64) as u32) ^ (i as u64).wrapping_mul(0x9e3779b97f4a7c15);
            ((x % 2000) as f64 / 1000.0) - 1.0
        })
        .collect()
}

/// A bag of words: texts sharing words are near each other, so searches find what they should.
fn embed_words(text: &str, dims: usize) -> Vec<f64> {
    let mut v = vec![0.0; dims];
    for word in text.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in word.to_lowercase().bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        v[(h % dims as u64) as usize] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm == 0.0 {
        v[0] = 1.0;
        return v;
    }
    v.into_iter().map(|x| x / norm).collect()
}

async fn openai_embeddings(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_no = state.record("/v1/embeddings", &headers, &body);
    if !bearer_ok(&state, &headers) {
        return openai_error(401, "Incorrect API key provided");
    }
    let model = body["model"].as_str().unwrap_or_default().to_string();
    if let Some((status, msg)) = failure_for(&directives(&model), call_no) {
        return openai_error(status, msg);
    }
    let inputs: Vec<String> = match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().map(|i| i.as_str().map(String::from).unwrap_or_else(|| i.to_string())).collect(),
        _ => vec![],
    };
    let dims = body["dimensions"].as_u64().unwrap_or(8) as usize;
    let mut data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let v = if model.contains("words") { embed_words(t, dims.max(64)) } else { embed_text(t, dims) };
            json!({"object": "embedding", "index": i, "embedding": v})
        })
        .collect();
    // A provider that answers with fewer vectors than it was sent inputs.
    if model.contains("shortlist") {
        data.pop();
    }
    let tokens: u64 = inputs.iter().map(|t| words(t).max(1)).sum();
    Json(json!({"object": "list", "data": data, "model": model, "usage": {"prompt_tokens": tokens, "total_tokens": tokens}}))
        .into_response()
}

// ---------------------------------------------------------------------------------------------
// Anthropic
// ---------------------------------------------------------------------------------------------

fn anthropic_error(status: u16, message: &str) -> Response {
    let etype = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    let message =
        if message.contains("context length") { "prompt is too long: 99 tokens > 10 maximum" } else { message };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"type": "error", "error": {"type": etype, "message": message}})),
    )
        .into_response()
}

async fn anthropic_count_tokens(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.record("/v1/messages/count_tokens", &headers, &body);
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(state.api_key.as_str()) {
        return anthropic_error(401, "invalid x-api-key");
    }
    Json(json!({"input_tokens": prompt_words(&body) + 1000})).into_response()
}

async fn anthropic_messages(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let call_no = state.record("/v1/messages", &headers, &body);
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(state.api_key.as_str()) {
        return anthropic_error(401, "invalid x-api-key");
    }
    if headers.get("anthropic-version").is_none() {
        return anthropic_error(400, "anthropic-version header is required");
    }
    if body.get("max_tokens").and_then(Value::as_u64).is_none() {
        return anthropic_error(400, "max_tokens: Field required");
    }
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let d = directives(&model);
    if let Some((status, msg)) = failure_for(&d, call_no) {
        return anthropic_error(status, msg);
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let reply = format!("Echo: {}", last_user_text(&messages));
    let prompt = prompt_words(&body);
    let id = format!("msg_mock{call_no}");
    let tool_name = first_tool_name(&body, true);
    // Forced tool choice (used for structured output emulation) must be honoured.
    let forced_tool = body["tool_choice"]["name"].as_str().map(String::from);
    let use_tool = d.tool || forced_tool.is_some();
    let tool_name = forced_tool.unwrap_or(tool_name);

    if !body["stream"].as_bool().unwrap_or(false) {
        if let Some(ms) = d.slow_ms {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let (content, stop, completion) = if use_tool {
            (
                json!([{"type": "tool_use", "id": "toolu_mock1", "name": tool_name, "input": {"location": "Paris"}}]),
                "tool_use",
                3,
            )
        } else {
            (json!([{"type": "text", "text": reply}]), "end_turn", words(&reply))
        };
        let mut resp = json!({
            "id": id, "type": "message", "role": "assistant", "model": model,
            "content": content, "stop_reason": stop, "stop_sequence": null,
        });
        if !d.no_usage {
            resp["usage"] = json!({"input_tokens": prompt, "output_tokens": completion, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0});
        }
        return Json(resp).into_response();
    }

    let ev = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let mut events = vec![
        ev(
            "message_start",
            json!({"type": "message_start", "message": {"id": id, "type": "message", "role": "assistant", "model": model, "content": [], "usage": {"input_tokens": prompt, "output_tokens": 1}}}),
        ),
        ev("ping", json!({"type": "ping"})),
    ];
    let (stop, completion) = if use_tool {
        events.push(ev("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_mock1", "name": tool_name, "input": {}}})));
        events.push(ev("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"location\":"}})));
        events.push(ev("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"Paris\"}"}})));
        events.push(ev("content_block_stop", json!({"type": "content_block_stop", "index": 0})));
        ("tool_use", 3)
    } else {
        events.push(ev(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ));
        let ws: Vec<&str> = reply.split(' ').collect();
        for (i, w) in ws.iter().enumerate() {
            let text = if i + 1 < ws.len() { format!("{w} ") } else { w.to_string() };
            events.push(ev(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            ));
            if d.mid_fail && i == 1 {
                events.push(ev(
                    "error",
                    json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
                ));
                return sse(events, &d);
            }
        }
        events.push(ev("content_block_stop", json!({"type": "content_block_stop", "index": 0})));
        ("end_turn", words(&reply))
    };
    let usage = if d.no_usage { json!({}) } else { json!({"output_tokens": completion}) };
    events.push(ev(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": usage}),
    ));
    events.push(ev("message_stop", json!({"type": "message_stop"})));
    sse(events, &d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_directives() {
        let d = directives("gpt-fail-429");
        assert_eq!(d.fail, Some(429));
        let d = directives("m-flaky-2-slow-50-tool-nousage");
        assert_eq!((d.flaky, d.slow_ms, d.tool, d.no_usage), (Some(2), Some(50), true, true));
        assert!(directives("plain").fail.is_none());
    }

    #[test]
    fn embeddings_are_deterministic() {
        assert_eq!(embed_text("a", 4), embed_text("a", 4));
        assert_ne!(embed_text("a", 4), embed_text("b", 4));
        assert!(embed_text("x", 16).iter().all(|v| (-1.0..=1.0).contains(v)));
    }
}
