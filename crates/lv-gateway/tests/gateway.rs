//! Gateway end-to-end tests: real HTTP client → gateway → mock provider.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";

struct Harness {
    base: String,
    mock: MockProvider,
    client: reqwest::Client,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    state: Arc<AppState>,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with("", "").await
    }

    async fn start_with(server_extra: &str, routing_extra: &str) -> Self {
        Self::start_full(server_extra, routing_extra, None, "").await
    }

    /// A gateway whose config also has `top_extra` (top-level YAML such as a `redis:` section).
    async fn start_redis(top_extra: &str) -> Self {
        Self::start_full("", "", None, top_extra).await
    }

    async fn start_full(
        server_extra: &str,
        routing_extra: &str,
        backend: Option<Arc<dyn lv_router::StateBackend>>,
        top_extra: &str,
    ) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let yaml = format!(
            r#"
server:
  request_body_limit_mb: 1
{server_extra}
auth:
  master_key: {MASTER}
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: broken
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: tiny
    deployments:
      - {{provider: openai, model: mock-context, api_base: "{oa}", api_key: mock-key}}
  - name: big
    deployments:
      - {{provider: anthropic, model: mock-big, api_base: "{an}", api_key: mock-key}}
  - name: tools
    deployments:
      - {{provider: openai, model: mock-tool, api_base: "{oa}", api_key: mock-key}}
  - name: midfail
    deployments:
      - {{provider: openai, model: mock-midfail, api_base: "{oa}", api_key: mock-key}}
  - name: drip
    deployments:
      - {{provider: openai, model: mock-drip-150, api_base: "{oa}", api_key: mock-key}}
  - name: gemini
    deployments:
      - {{provider: gemini, model: mock-gemini, api_base: "{an}", api_key: mock-key}}
  - name: bedrock
    deployments:
      - provider: bedrock
        model: "anthropic.mock-v1:0"
        api_base: "{an}"
        region: us-east-1
        credentials: {{aws_access_key_id: AKIDTEST, aws_secret_access_key: secret}}
  - name: cohere
    deployments:
      - {{provider: cohere, model: mock-command, api_base: "{an}", api_key: mock-key}}
  - name: ollama
    deployments:
      - {{provider: ollama, model: mock-llama, api_base: "{an}"}}
  - name: rerank
    deployments:
      - {{provider: cohere, model: mock-rerank, api_base: "{an}", api_key: mock-key}}
  - name: flaky
    deployments:
      - {{provider: openai, model: mock-flaky-1, api_base: "{oa}", api_key: mock-key}}
  - name: vertex-gemini
    deployments:
      - provider: vertex_ai
        model: gemini-2.5-flash
        api_base: "{an}"
        region: us-central1
        credentials: {{access_token: ya29.mock-static, vertex_project: proj-1}}
  - name: mixed
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{provider: openai, model: mock-slow-400, api_base: "{oa}", api_key: mock-key}}
  - name: small-ctx
    deployments:
      - {{provider: openai, model: mock-small, api_base: "{oa}", api_key: mock-key, max_input_tokens: 5}}
  - name: pair
    deployments:
      - {{provider: openai, model: mock-fail-429, api_base: "{oa}", api_key: mock-key}}
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: limited
    deployments:
      - {{provider: openai, model: mock-fail-429, api_base: "{oa}", api_key: mock-key}}
routing:
  retry_backoff_ms: 1
  num_retries: 1
  fallbacks:
    broken: [claude]
  context_window_fallbacks:
    tiny: [big]
    small-ctx: [claude]
  health_check: {{enabled: true, interval_secs: 3600, exclude_unhealthy: true}}
{routing_extra}
"#,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&format!("{yaml}\n{top_extra}\n"), &|_| None).unwrap();
        let state = match backend {
            Some(b) => AppState::build(&cfg, b, None).unwrap(),
            None => AppState::from_config(&cfg).await.unwrap(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(lv_gateway::serve_with_shutdown(
            listener,
            state.clone(),
            1024 * 1024,
            Duration::from_secs(2),
            async {
                rx.await.ok();
            },
        ));
        Self { base, mock, client: reqwest::Client::new(), shutdown: Some(tx), server, state }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.post(format!("{}{path}", self.base)).bearer_auth(MASTER)
    }

    async fn chat(&self, body: Value) -> reqwest::Response {
        self.post("/v1/chat/completions").json(&body).send().await.unwrap()
    }
}

fn chat_req(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hello gateway"}]})
}

/// Splits an SSE body into the JSON payloads of its `data:` lines (excluding `[DONE]`).
fn sse_payloads(body: &str) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut done = false;
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if data == "[DONE]" {
                done = true;
            } else {
                out.push(serde_json::from_str(data).unwrap());
            }
        }
    }
    (out, done)
}

fn header<'a>(resp: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn chat_completion_over_openai_and_anthropic_deployments() {
    let h = Harness::start().await;
    for model in ["gpt", "claude"] {
        let resp = h.chat(chat_req(model)).await;
        assert_eq!(resp.status(), 200, "{model}");
        assert_eq!(header(&resp, "x-llmvega-model-group"), Some(model));
        assert_eq!(header(&resp, "x-llmvega-attempts"), Some("1"));
        assert!(header(&resp, "x-llmvega-call-id").is_some());
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["choices"][0]["message"]["content"], "Echo: hello gateway");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert_eq!(body["usage"]["completion_tokens"], 3);
    }
}

#[tokio::test]
async fn streaming_produces_openai_chunks_and_done() {
    let h = Harness::start().await;
    for model in ["gpt", "claude"] {
        let mut req = chat_req(model);
        req["stream"] = true.into();
        let resp = h.chat(req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "content-type"), Some("text/event-stream"));
        let (chunks, done) = sse_payloads(&resp.text().await.unwrap());
        assert!(done, "{model}: stream must end with [DONE]");
        assert!(chunks.iter().all(|c| c["object"] == "chat.completion.chunk"));
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        let text: String = chunks.iter().filter_map(|c| c["choices"][0]["delta"]["content"].as_str()).collect();
        assert_eq!(text, "Echo: hello gateway", "{model}");
        assert!(chunks.iter().any(|c| c["choices"][0]["finish_reason"] == "stop"));
        assert!(chunks.iter().all(|c| c.get("usage").is_none()), "usage only when requested");
    }
}

#[tokio::test]
async fn streaming_usage_chunk_when_requested() {
    let h = Harness::start().await;
    let mut req = chat_req("claude");
    req["stream"] = true.into();
    req["stream_options"] = json!({"include_usage": true});
    let (chunks, _) = sse_payloads(&h.chat(req).await.text().await.unwrap());
    let usage = chunks.iter().find_map(|c| c.get("usage")).expect("usage chunk");
    assert_eq!(usage["completion_tokens"], 3);
    assert!(usage["prompt_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn streaming_tool_calls() {
    let h = Harness::start().await;
    let req = json!({
        "model": "tools", "stream": true,
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]
    });
    let (chunks, done) = sse_payloads(&h.chat(req).await.text().await.unwrap());
    assert!(done);
    let first_tool = chunks.iter().find_map(|c| c["choices"][0]["delta"]["tool_calls"][0]["function"]["name"].as_str());
    assert_eq!(first_tool, Some("get_weather"));
    let args: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect();
    assert_eq!(args, r#"{"location":"Paris"}"#);
}

#[tokio::test]
async fn mid_stream_failure_is_reported_in_band() {
    let h = Harness::start().await;
    let req = json!({"model": "midfail", "stream": true, "messages": [{"role": "user", "content": "one two three"}]});
    let resp = h.chat(req).await;
    assert_eq!(resp.status(), 200);
    let (chunks, done) = sse_payloads(&resp.text().await.unwrap());
    assert!(!done, "a failed stream must not claim completion");
    assert_eq!(chunks.last().unwrap()["error"]["type"], "server_error");
}

#[tokio::test]
async fn authentication() {
    let h = Harness::start().await;
    let url = format!("{}/v1/chat/completions", h.base);
    let resp = h.client.post(&url).json(&chat_req("gpt")).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "authentication_error");
    assert!(body["error"]["message"].as_str().unwrap().contains("missing API key"));

    let resp = h.client.post(&url).bearer_auth("sk-wrong-key-000000000").json(&chat_req("gpt")).send().await.unwrap();
    assert_eq!(resp.status(), 401);

    for header_name in ["x-api-key", "api-key", "x-goog-api-key"] {
        let resp = h.client.post(&url).header(header_name, MASTER).json(&chat_req("gpt")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "{header_name}");
    }
    // Health endpoints need no key.
    let resp = h.client.get(format!("{}/healthz", h.base)).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(h.mock.state.request_count(), 3, "rejected requests must not reach the provider");
}

#[tokio::test]
async fn request_validation_errors() {
    let h = Harness::start().await;
    let resp = h.post("/v1/chat/completions").body("{not json").send().await.unwrap();
    assert_eq!(resp.status(), 400);
    assert!(resp.json::<Value>().await.unwrap()["error"]["message"].as_str().unwrap().contains("not valid JSON"));

    let resp = h.chat(json!({"model": "gpt", "messages": []})).await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["param"], "messages");

    let resp = h.chat(chat_req("no-such-model")).await;
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(body["error"]["param"], "model");

    // Over the 1 MB limit. The server may answer 413 or reset the connection while the client is
    // still uploading; either way the request must be refused before reaching the provider.
    let huge = "x".repeat(2 * 1024 * 1024);
    let body = json!({"model": "gpt", "messages": [{"role": "user", "content": huge}]});
    match h.post("/v1/chat/completions").json(&body).send().await {
        Ok(resp) => assert_eq!(resp.status(), 413),
        Err(e) => assert!(e.is_request() || e.is_body() || e.is_connect(), "unexpected error: {e}"),
    }
    assert_eq!(h.mock.state.request_count(), 0, "invalid requests must never reach the provider");
}

#[tokio::test]
async fn fallback_and_retry_headers() {
    let h = Harness::start().await;
    let resp = h.chat(chat_req("broken")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-model-group"), Some("claude"));
    assert_eq!(header(&resp, "x-llmvega-fallbacks"), Some("claude"));
    assert_eq!(header(&resp, "x-llmvega-attempts"), Some("3"));
}

#[tokio::test]
async fn context_window_fallback() {
    let h = Harness::start().await;
    let resp = h.chat(chat_req("tiny")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-model-group"), Some("big"));
    assert_eq!(header(&resp, "x-llmvega-attempts"), Some("2"), "context errors are not retried in-group");
}

#[tokio::test]
async fn upstream_errors_map_to_openai_errors_with_retry_after() {
    let h = Harness::start().await;
    let resp = h.chat(chat_req("limited")).await;
    assert_eq!(resp.status(), 429);
    assert!(header(&resp, "retry-after").is_some());
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["provider"], "openai");
}

#[tokio::test]
async fn embeddings_and_models() {
    let h = Harness::start().await;
    let resp = h
        .post("/v1/embeddings")
        .json(&json!({"model": "gpt", "input": ["a", "b"], "dimensions": 3}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["object"], "list");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    assert_eq!(body["data"][1]["index"], 1);
    assert_eq!(body["data"][0]["embedding"].as_array().unwrap().len(), 3);

    let resp = h.client.get(format!("{}/v1/models", h.base)).bearer_auth(MASTER).send().await.unwrap();
    let body: Value = resp.json().await.unwrap();
    let ids: Vec<&str> = body["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"gpt") && ids.contains(&"claude"));
}

#[tokio::test]
async fn transform_warnings_header_in_debug_mode() {
    let h = Harness::start_with("  debug_headers: true", "").await;
    let mut req = chat_req("claude");
    req["seed"] = 42.into();
    let resp = h.chat(req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-transform-warnings"), Some("dropped=seed"));
    let plain = Harness::start().await;
    let mut req = chat_req("claude");
    req["seed"] = 42.into();
    assert!(header(&plain.chat(req).await, "x-llmvega-transform-warnings").is_none());
}

#[tokio::test]
async fn graceful_shutdown_drains_in_flight_streams() {
    let mut h = Harness::start().await;
    // Start a slow stream, then request shutdown while it is in flight.
    // `drip` streams ~150ms per chunk, so the body is still in flight when shutdown starts.
    let req = json!({"model": "drip", "stream": true, "messages": [{"role": "user", "content": "drain me please"}]});
    let started = std::time::Instant::now();
    let pending = h.chat(req).await;
    assert_eq!(pending.status(), 200);
    h.shutdown.take().unwrap().send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!h.state.ready.load(std::sync::atomic::Ordering::SeqCst));
    let (chunks, done) = sse_payloads(&pending.text().await.unwrap());
    assert!(done, "in-flight stream must complete during drain");
    let text: String = chunks.iter().filter_map(|c| c["choices"][0]["delta"]["content"].as_str()).collect();
    assert_eq!(text, "Echo: drain me please");
    assert!(started.elapsed() >= Duration::from_millis(500), "stream really was in flight during shutdown");
    let res = tokio::time::timeout(Duration::from_secs(5), &mut h.server).await.expect("server stops").unwrap();
    assert!(res.is_ok());
}

#[tokio::test]
async fn native_providers_through_the_openai_endpoint() {
    let h = Harness::start().await;
    for model in ["gemini", "bedrock", "cohere", "ollama"] {
        let resp = h.chat(chat_req(model)).await;
        assert_eq!(resp.status(), 200, "{model}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "Echo: hello gateway", "{model}");
        assert_eq!(body["usage"]["completion_tokens"], 3, "{model}");

        let mut req = chat_req(model);
        req["stream"] = true.into();
        let (chunks, done) = sse_payloads(&h.chat(req).await.text().await.unwrap());
        assert!(done, "{model}");
        let text: String = chunks.iter().filter_map(|c| c["choices"][0]["delta"]["content"].as_str()).collect();
        assert_eq!(text, "Echo: hello gateway", "{model}");
    }
    let bedrock = h.mock.state.requests().into_iter().find(|r| r.path.starts_with("/model/")).unwrap();
    // The mock records the decoded path; the encoded URL itself is asserted in the bedrock unit tests.
    assert_eq!(bedrock.path, "/model/anthropic.mock-v1:0/converse");
    assert!(bedrock.headers["authorization"].starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/"));
}

fn messages_req(model: &str) -> Value {
    json!({"model": model, "max_tokens": 64, "system": "be brief", "messages": [{"role": "user", "content": "hello messages"}]})
}

/// Parses Anthropic SSE into (event, data) pairs.
fn anthropic_events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|block| {
            let mut name = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(n) = line.strip_prefix("event: ") {
                    name = Some(n.to_string());
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(d).ok();
                }
            }
            Some((name?, data?))
        })
        .collect()
}

#[tokio::test]
async fn anthropic_messages_endpoint_works_for_any_provider() {
    let h = Harness::start().await;
    for model in ["claude", "gemini", "gpt"] {
        let resp = h
            .client
            .post(format!("{}/v1/messages", h.base))
            .header("x-api-key", MASTER)
            .json(&messages_req(model))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{model}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["type"], "message");
        assert_eq!(body["content"][0], json!({"type": "text", "text": "Echo: hello messages"}), "{model}");
        assert_eq!(body["stop_reason"], "end_turn");
        assert_eq!(body["usage"]["output_tokens"], 3);

        let mut req = messages_req(model);
        req["stream"] = true.into();
        let resp = h
            .client
            .post(format!("{}/v1/messages", h.base))
            .header("x-api-key", MASTER)
            .json(&req)
            .send()
            .await
            .unwrap();
        let events = anthropic_events(&resp.text().await.unwrap());
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names.first(), Some(&"message_start"), "{model}");
        assert_eq!(&names[names.len() - 2..], &["message_delta", "message_stop"], "{model}");
        let text: String = events.iter().filter_map(|(_, d)| d["delta"]["text"].as_str()).collect();
        assert_eq!(text, "Echo: hello messages", "{model}");
        let (_, delta) = &events[events.len() - 2];
        assert_eq!(delta["usage"]["output_tokens"], 3, "{model}");
    }
}

#[tokio::test]
async fn anthropic_messages_tool_use_and_errors() {
    let h = Harness::start().await;
    let req = json!({"model": "tools", "max_tokens": 64, "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"name": "get_weather", "input_schema": {"type": "object"}}]});
    let resp =
        h.client.post(format!("{}/v1/messages", h.base)).header("x-api-key", MASTER).json(&req).send().await.unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["stop_reason"], "tool_use");
    assert_eq!(body["content"][0]["type"], "tool_use");
    assert_eq!(body["content"][0]["input"], json!({"location": "Paris"}));

    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", MASTER)
        .json(&json!({"model": "claude", "messages": [{"role": "user", "content": "x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(body["error"]["message"].as_str().unwrap().contains("max_tokens"));

    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", MASTER)
        .json(&messages_req("limited"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);
    assert_eq!(resp.json::<Value>().await.unwrap()["error"]["type"], "rate_limit_error");
}

#[tokio::test]
async fn rerank_endpoint() {
    let h = Harness::start().await;
    let resp = h
        .post("/v1/rerank")
        .json(&json!({"model": "rerank", "query": "capital of france", "top_n": 2, "return_documents": true,
                      "documents": ["Berlin is in Germany", "Paris is the capital of France", "France has wine"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-model-group"), Some("rerank"));
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["results"].as_array().unwrap().len(), 2);
    assert_eq!(body["results"][0]["index"], 1);
    assert_eq!(body["results"][0]["document"]["text"], "Paris is the capital of France");
    let resp =
        h.post("/v1/rerank").json(&json!({"model": "gpt", "query": "q", "documents": ["a"]})).send().await.unwrap();
    assert_eq!(resp.status(), 400, "OpenAI deployments cannot rerank");
}

#[tokio::test]
async fn forwarded_openai_endpoints() {
    let h = Harness::start().await;
    let resp = h.post("/v1/completions").json(&json!({"model": "gpt", "prompt": "say hi"})).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-model-group"), Some("gpt"));
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["text"], "Echo: say hi");
    assert_eq!(body["model"], "mock-gpt", "model rewritten to the deployment's");

    let resp =
        h.post("/v1/completions").json(&json!({"model": "gpt", "prompt": "a b", "stream": true})).send().await.unwrap();
    assert_eq!(header(&resp, "content-type"), Some("text/event-stream"));
    let (chunks, done) = sse_payloads(&resp.text().await.unwrap());
    assert!(done);
    let text: String = chunks.iter().filter_map(|c| c["choices"][0]["text"].as_str()).collect();
    assert_eq!(text.trim(), "Echo: a b");

    let resp = h
        .post("/v1/images/generations")
        .json(&json!({"model": "gpt", "prompt": "a cat", "n": 2}))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"].as_array().unwrap().len(), 2);

    let resp = h
        .post("/v1/moderations")
        .json(&json!({"model": "gpt", "input": ["hello", "graphic violence"]}))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["results"][1]["flagged"], true);
    assert_eq!(body["results"][0]["flagged"], false);

    let resp = h
        .post("/v1/audio/speech")
        .json(&json!({"model": "gpt", "input": "hi there", "voice": "nova"}))
        .send()
        .await
        .unwrap();
    assert_eq!(header(&resp, "content-type"), Some("audio/mpeg"));
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"MOCKAUDIO:nova:hi there");

    let form = reqwest::multipart::Form::new().text("model", "gpt").text("language", "en").part(
        "file",
        reqwest::multipart::Part::bytes(vec![1u8; 1234]).file_name("clip.wav").mime_str("audio/wav").unwrap(),
    );
    let resp = h.post("/v1/audio/transcriptions").multipart(form).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["text"], "transcribed clip.wav (1234 bytes) with mock-gpt");
    let rec = h.mock.state.requests().into_iter().find(|r| r.path == "/v1/audio/transcriptions").unwrap();
    assert_eq!(rec.body["fields"]["language"], "en", "non-file fields are forwarded");

    let resp = h.post("/v1/responses").json(&json!({"model": "gpt", "input": "hello responses"})).send().await.unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["output"][0]["content"][0]["text"], "Echo: hello responses");
    let resp =
        h.post("/v1/responses").json(&json!({"model": "gpt", "input": "x", "stream": true})).send().await.unwrap();
    let text = resp.text().await.unwrap();
    assert!(text.contains("event: response.completed"));
}

#[tokio::test]
async fn forwarding_retries_and_rejects_non_openai_providers() {
    let h = Harness::start().await;
    let resp = h.post("/v1/completions").json(&json!({"model": "flaky", "prompt": "x"})).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-attempts"), Some("2"));

    let resp = h.post("/v1/images/generations").json(&json!({"model": "claude", "prompt": "x"})).send().await.unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unsupported_params");

    let resp = h.post("/v1/completions").json(&json!({"prompt": "x"})).send().await.unwrap();
    assert_eq!(resp.status(), 400);
    let resp = h
        .post("/v1/audio/transcriptions")
        .multipart(reqwest::multipart::Form::new().text("language", "en"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn vertex_deployment_from_config() {
    let h = Harness::start().await;
    let resp = h.chat(chat_req("vertex-gemini")).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "Echo: hello gateway");
    let rec = h.mock.state.requests().into_iter().find(|r| r.path.contains("gemini-2.5-flash")).unwrap();
    assert_eq!(rec.headers["authorization"], "Bearer ya29.mock-static");
}

#[tokio::test]
async fn responses_api_is_bridged_for_non_openai_providers() {
    let h = Harness::start().await;
    for model in ["claude", "gemini", "bedrock"] {
        let resp = h
            .post("/v1/responses")
            .json(&json!({"model": model, "input": "bridge me", "instructions": "be brief"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{model}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["object"], "response");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["output"][0]["content"][0]["text"], "Echo: bridge me", "{model}");
        assert_eq!(body["usage"]["output_tokens"], 3);

        let resp = h
            .post("/v1/responses")
            .json(&json!({"model": model, "input": "stream me", "stream": true}))
            .send()
            .await
            .unwrap();
        let events = anthropic_events(&resp.text().await.unwrap());
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names.first(), Some(&"response.created"), "{model}");
        assert_eq!(names.last(), Some(&"response.completed"), "{model}");
        let text: String = events
            .iter()
            .filter(|(n, _)| n == "response.output_text.delta")
            .filter_map(|(_, d)| d["delta"].as_str())
            .collect();
        assert_eq!(text, "Echo: stream me", "{model}");
    }
    // Tools work through the bridge.
    let resp = h
        .post("/v1/responses")
        .json(
            &json!({"model": "claude", "input": "weather?", "tool_choice": {"type": "function", "name": "get_weather"},
        "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]}),
        )
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let call = body["output"].as_array().unwrap().iter().find(|o| o["type"] == "function_call").unwrap();
    assert_eq!(call["name"], "get_weather");
    // Stateful features need a native deployment.
    let resp = h
        .post("/v1/responses")
        .json(&json!({"model": "claude", "input": "x", "previous_response_id": "resp_1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert!(resp.json::<Value>().await.unwrap()["error"]["message"].as_str().unwrap().contains("native Responses API"));
    // OpenAI deployments still get the request unchanged.
    let resp = h
        .post("/v1/responses")
        .json(&json!({"model": "gpt", "input": "native", "previous_response_id": "resp_1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let rec = h.mock.state.requests().into_iter().rev().find(|r| r.path == "/v1/responses").unwrap();
    assert_eq!(rec.body["previous_response_id"], "resp_1");
}

#[tokio::test]
async fn anthropic_messages_pass_through_unchanged_to_anthropic() {
    let h = Harness::start().await;
    let mut req = messages_req("claude");
    req["container"] = "ctr_123".into(); // a field the IR does not model
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", MASTER)
        .header("anthropic-beta", "context-1m-2025-08-07")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let rec = h.mock.state.requests().into_iter().rev().find(|r| r.path == "/v1/messages").unwrap();
    assert_eq!(rec.body["container"], "ctr_123", "native passthrough keeps unknown fields");
    assert_eq!(rec.body["model"], "mock-claude", "model rewritten to the deployment's");
    assert_eq!(rec.headers["anthropic-beta"], "context-1m-2025-08-07");
    assert_eq!(rec.headers["x-api-key"], "mock-key", "client key replaced by the provider key");
}

#[tokio::test]
async fn anthropic_count_tokens_native_and_estimated() {
    let h = Harness::start().await;
    let body = json!({"model": "claude", "messages": [{"role": "user", "content": "count these four words"}]});
    let resp = h
        .client
        .post(format!("{}/v1/messages/count_tokens", h.base))
        .header("x-api-key", MASTER)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(header(&resp, "x-llmvega-estimated").is_none());
    assert_eq!(resp.json::<Value>().await.unwrap()["input_tokens"], 1004, "answered by the provider");

    let mut body = body;
    body["model"] = "gpt".into();
    let resp = h
        .client
        .post(format!("{}/v1/messages/count_tokens", h.base))
        .header("x-api-key", MASTER)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-estimated"), Some("true"));
    assert!(resp.json::<Value>().await.unwrap()["input_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn gemini_format_endpoint_for_any_provider() {
    let h = Harness::start().await;
    let body = json!({"contents": [{"role": "user", "parts": [{"text": "hello google"}]}], "generationConfig": {"maxOutputTokens": 50}});
    for model in ["gpt", "claude", "gemini"] {
        let resp = h
            .client
            .post(format!("{}/v1beta/models/{model}:generateContent", h.base))
            .header("x-goog-api-key", MASTER)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{model}");
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["candidates"][0]["content"]["parts"][0]["text"], "Echo: hello google", "{model}");
        assert_eq!(v["candidates"][0]["finishReason"], "STOP");

        let resp = h
            .client
            .post(format!("{}/v1beta/models/{model}:streamGenerateContent?alt=sse&key={MASTER}", h.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{model}: query-string key accepted");
        let (chunks, _) = sse_payloads(&resp.text().await.unwrap());
        let text: String =
            chunks.iter().filter_map(|c| c["candidates"][0]["content"]["parts"][0]["text"].as_str()).collect();
        assert_eq!(text, "Echo: hello google", "{model}");
        assert!(chunks.last().unwrap()["usageMetadata"]["totalTokenCount"].as_u64().unwrap() > 0);
    }
    let resp = h
        .client
        .post(format!("{}/v1beta/models/gpt:countTokens", h.base))
        .header("x-goog-api-key", MASTER)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(resp.json::<Value>().await.unwrap()["totalTokens"].as_u64().unwrap() > 0);
    let resp = h
        .client
        .post(format!("{}/v1beta/models/nope:generateContent", h.base))
        .header("x-goog-api-key", MASTER)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(resp.json::<Value>().await.unwrap()["error"]["status"], "NOT_FOUND");
}

#[tokio::test]
async fn health_checks_mark_and_route_around_unhealthy_deployments() {
    let h = Harness::start().await;
    let resp = h.post("/admin/v1/deployments/health:check").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let rows = body["data"].as_array().unwrap();
    let row = |model: &str| rows.iter().find(|r| r["model"] == model).unwrap().clone();
    assert_eq!(row("mock-fail-503")["health"]["healthy"], false);
    assert!(row("mock-fail-503")["health"]["error"].as_str().unwrap().contains("service_unavailable"));
    assert_eq!(row("mock-gpt")["health"]["healthy"], true);
    // The admin API needs the master key.
    let resp = h.client.get(format!("{}/admin/v1/deployments/health", h.base)).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    // `mixed` has one failing deployment; with exclude_unhealthy it is never tried.
    for _ in 0..10 {
        let resp = h.chat(chat_req("mixed")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "x-llmvega-attempts"), Some("1"));
    }
}

#[tokio::test]
async fn instances_sharing_state_honour_each_others_breakers() {
    let backend: Arc<dyn lv_router::StateBackend> = Arc::new(lv_router::MemoryBackend::default());
    let a = Harness::start_full("", "", Some(backend.clone()), "").await;
    let b = Harness::start_full("", "", Some(backend), "").await;
    // Instance A calls `pair` until its rate-limited deployment is cooled down. The deployment is
    // chosen at random, so how many calls that takes varies: up to 60 are allowed.
    let mut limited = Value::Null;
    for _ in 0..60 {
        let resp = a.chat(chat_req("pair")).await;
        assert_eq!(resp.status(), 200);
        let state: Value = a
            .client
            .get(format!("{}/admin/v1/deployments/health", a.base))
            .bearer_auth(MASTER)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        limited = state["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["model_group"] == "pair" && r["model"] == "mock-fail-429")
            .unwrap()
            .clone();
        if limited["breaker"] == "open" {
            break;
        }
    }
    assert_eq!(limited["breaker"], "open", "{limited}");
    // Instance B never sends traffic to it.
    for _ in 0..10 {
        let resp = b.chat(chat_req("pair")).await;
        assert_eq!(header(&resp, "x-llmvega-attempts"), Some("1"));
    }
    assert!(
        b.mock.state.requests().iter().all(|r| r.body["model"] != "mock-fail-429"),
        "instance B avoided the open breaker"
    );
}

#[tokio::test]
async fn timeout_header_and_context_window_precheck() {
    let h = Harness::start().await;
    let resp =
        h.post("/v1/chat/completions").header("x-llmvega-timeout", "0.1").json(&chat_req("slow")).send().await.unwrap();
    assert_eq!(resp.status(), 408);
    let resp = h.chat(chat_req("slow")).await;
    assert_eq!(resp.status(), 200, "without the header the configured timeout applies");

    let long = json!({"model": "small-ctx", "messages": [{"role": "user", "content": "this prompt is clearly longer than five tokens of context"}]});
    let resp = h.chat(long).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-llmvega-model-group"), Some("claude"));
    assert!(
        h.mock.state.requests().iter().all(|r| r.body["model"] != "mock-small"),
        "no upstream call that was bound to fail"
    );
}

#[tokio::test]
async fn gateways_configured_with_redis_share_routing_state() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let ns = format!("lvtest-gw-{}", std::process::id());
    let redis_yaml = format!("redis: {{url: \"{url}\", namespace: \"{ns}\"}}");
    let a = Harness::start_redis(&redis_yaml).await;
    let b = Harness::start_redis(&redis_yaml).await;
    // The choice is random, so keep going until A has met the failing deployment.
    let met_failure = |h: &Harness| h.mock.state.requests().iter().any(|r| r.body["model"] == "mock-fail-429");
    for _ in 0..100 {
        assert_eq!(a.chat(chat_req("pair")).await.status(), 200);
        if met_failure(&a) {
            break;
        }
    }
    assert!(met_failure(&a));
    for _ in 0..10 {
        let resp = b.chat(chat_req("pair")).await;
        assert_eq!(header(&resp, "x-llmvega-attempts"), Some("1"));
    }
    assert!(
        b.mock.state.requests().iter().all(|r| r.body["model"] != "mock-fail-429"),
        "instance B saw A's open breaker through Redis"
    );
    let state: Value = b
        .client
        .get(format!("{}/admin/v1/deployments/health", b.base))
        .bearer_auth(MASTER)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let open = state["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "mock-fail-429" && r["model_group"] == "pair")
        .unwrap()
        .clone();
    assert_eq!(open["breaker"], "open");
}

#[tokio::test]
async fn management_api_needs_a_database() {
    let h = Harness::start().await;
    let resp = h.client.get(format!("{}/admin/v1/keys", h.base)).bearer_auth(MASTER).send().await.unwrap();
    assert_eq!(resp.status(), 501);
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    let me: Value =
        h.client.get(format!("{}/admin/v1/me", h.base)).bearer_auth(MASTER).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["is_master"], true);
    let resp = h.client.get(format!("{}/admin/v1/keys", h.base)).bearer_auth("sk-wrong").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}
