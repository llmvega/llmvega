//! What operators can see: metrics, traces, reports on failures and slowness, and that none of it holds
//! what was said. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{
    io::Write,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use axum::{Json, Router, http::HeaderMap, routing::post};
use chrono::Utc;
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::{UsageEvent, testing::TestDb};
use opentelemetry::trace::{SpanId, TraceId};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tracing_subscriber::{Layer as _, layer::SubscriberExt, util::SubscriberInitExt};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SCRAPER: &str = "scrape-token-0123456789";
/// What must never leave a request unless it is asked to.
const SECRET_WORDS: &str = "the-launch-code-is-swordfish";

macro_rules! database {
    () => {
        match TestDb::new().await {
            Some(db) => db,
            None => {
                eprintln!("LV_TEST_DATABASE_URL not set; skipping");
                return;
            }
        }
    };
}

// ---------------------------------------------------------------------------------------------
// What every test in this file shares: where spans and logs end up.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Sinks {
    spans: InMemorySpanExporter,
    provider: SdkTracerProvider,
    logs: Logs,
}

impl Sinks {
    fn logs(&self) -> String {
        String::from_utf8_lossy(&self.logs.0.lock().unwrap()).into_owned()
    }

    fn spans(&self) -> Vec<SpanData> {
        self.provider.force_flush().unwrap();
        self.spans.get_finished_spans().unwrap()
    }

    fn spans_of(&self, trace: &str) -> Vec<SpanData> {
        let trace = TraceId::from_hex(trace).unwrap();
        self.spans().into_iter().filter(|s| s.span_context.trace_id() == trace).collect()
    }
}

fn sinks() -> &'static Sinks {
    static SINKS: OnceLock<Sinks> = OnceLock::new();
    SINKS.get_or_init(|| {
        let spans = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(spans.clone()).build();
        let logs = Logs::default();
        let writer = logs.clone();
        let log_layer = tracing_subscriber::fmt::layer()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_filter(tracing_subscriber::filter::LevelFilter::INFO);
        tracing_subscriber::registry().with(lv_gateway::trace_layer(&provider, "llmvega")).with(log_layer).init();
        lv_gateway::send_trace_context_upstream();
        Sinks { spans, provider, logs }
    })
}

// ---------------------------------------------------------------------------------------------
// A gateway to test
// ---------------------------------------------------------------------------------------------

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    /// `top` is more configuration. `pricey` costs a dollar a token in, nothing out.
    async fn start(url: Option<&str>, top: &str, usage: &str, extra_groups: &str) -> Self {
        sinks();
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let database = url.map_or(String::new(), |u| format!("database: {{url: \"{u}\", max_connections: 5}}"));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
{database}
usage: {{flush_ms: 10, wal_dir: "{wal}"{usage}}}
{top}
model_groups:
  - name: pricey
    deployments:
      - {{id: pricey-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: flaky
    deployments:
      - {{id: flaky-1, provider: openai, model: mock-flaky-1, api_base: "{oa}", api_key: mock-key}}
  - name: broken
    deployments:
      - {{id: broken-1, provider: openai, model: mock-fail-500, api_base: "{oa}", api_key: mock-key}}
  - name: cut
    deployments:
      - {{id: cut-1, provider: openai, model: mock-midfail, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{id: slow-1, provider: openai, model: mock-slow-200, api_base: "{oa}", api_key: mock-key}}
{extra_groups}
routing: {{retry_backoff_ms: 1, num_retries: 2}}
"#,
            wal = wal.display(),
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
        lv_gateway::spawn_background_tasks(&state, &cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(lv_gateway::serve_with_shutdown(
            listener,
            state.clone(),
            1 << 20,
            Duration::from_secs(1),
            async {
                rx.await.ok();
            },
        ));
        Self { base, client: reqwest::Client::new(), mock, _state: state, _shutdown: tx }
    }

    async fn call(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn get(&self, path: &str, key: &str) -> Value {
        let (s, v) = self.call(Method::GET, path, key, None).await;
        assert_eq!(s, StatusCode::OK, "GET {path}: {v}");
        v
    }

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.call(Method::POST, path, key, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    async fn key(&self, body: Value) -> (String, String) {
        let made = self.make("/admin/v1/keys", MASTER, body).await;
        (made["key"].as_str().unwrap().to_string(), made["id"].as_str().unwrap().to_string())
    }

    /// Four prompt tokens, and what the gateway answered.
    fn chat(model: &str, extra: Value) -> Value {
        let mut body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    }

    async fn ask(&self, key: &str, model: &str, extra: Value) -> (StatusCode, Value) {
        self.call(Method::POST, "/v1/chat/completions", key, Some(Self::chat(model, extra))).await
    }

    async fn stream(&self, key: &str, model: &str) -> String {
        let body = Self::chat(model, json!({"stream": true, "stream_options": {"include_usage": true}}));
        let response = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.unwrap()
    }

    async fn scrape(&self) -> String {
        let response = self.client.get(format!("{}/metrics", self.base)).bearer_auth(SCRAPER).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.unwrap()
    }

    /// Waits until this many requests are on the record, and answers them.
    async fn recorded(&self, count: usize) -> Vec<Value> {
        let mut seen = vec![];
        for _ in 0..500 {
            seen = self.get("/admin/v1/requests?limit=200", MASTER).await["data"].as_array().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} requests recorded, wanted {count}", seen.len());
    }
}

/// The value of the one series with exactly these labels.
fn sample(text: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
    text.lines().filter(|l| !l.starts_with('#')).find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        let (series_name, rest) = series.split_once('{').unwrap_or((series, "}"));
        if series_name != name {
            return None;
        }
        let rest = rest.strip_suffix('}')?;
        let found: Vec<&str> = if rest.is_empty() { vec![] } else { rest.split(',').collect() };
        let wanted: Vec<String> = labels.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
        (found.len() == wanted.len() && wanted.iter().all(|w| found.contains(&w.as_str())))
            .then(|| value.parse().unwrap())
    })
}

const METRICS_ON: &str = "metrics: {enabled: true, bearer_token: scrape-token-0123456789}";

// ---------------------------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn metrics_state_what_requests_did() {
    let g = Gw::start(None, METRICS_ON, "", "").await;
    for _ in 0..3 {
        let (status, body) = g.ask(MASTER, "pricey", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert!(g.stream(MASTER, "pricey").await.contains("[DONE]"));
    let (status, _) = g.ask(MASTER, "broken", json!({})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    // The Anthropic and Gemini formats say no `code` in their bodies; the code is recorded all the same.
    let messages = json!({"model": "broken", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]});
    let (status, body) = g.call(Method::POST, "/v1/messages", MASTER, Some(messages)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let gemini = json!({"contents": [{"parts": [{"text": "hi"}]}]});
    let (status, body) = g.call(Method::POST, "/v1beta/models/broken:generateContent", MASTER, Some(gemini)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let (status, body) = g.ask(MASTER, "flaky", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Streams that fail partway, in the Anthropic and Gemini formats: the event says the code in the
    // format's own way (a comment line, a google.rpc.ErrorInfo), and it is recorded as said.
    let messages =
        json!({"model": "cut", "max_tokens": 50, "stream": true, "messages": [{"role": "user", "content": "a b c d"}]});
    let (status, body) = g.call(Method::POST, "/v1/messages", MASTER, Some(messages)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = body.as_str().unwrap().to_string();
    let said =
        body.lines().find_map(|l| l.strip_prefix(": error-code ")).expect("a code beside the error event").to_string();
    assert!(body.contains("event: error"), "{body}");
    let gemini = json!({"contents": [{"parts": [{"text": "a b c d"}]}]});
    let (status, body) =
        g.call(Method::POST, "/v1beta/models/cut:streamGenerateContent?alt=sse", MASTER, Some(gemini)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = body.as_str().unwrap().to_string();
    assert!(body.contains(&format!("\"reason\":\"{}\"", said.to_ascii_uppercase())), "{body}");

    let m = g.scrape().await;
    let call = [("call_type", "chat"), ("model", "pricey"), ("provider", "openai")];
    let finished = |status: &'static str, code: &'static str| {
        let mut labels = call.to_vec();
        labels.extend([("status", status), ("http_status", code)]);
        labels
    };
    assert_eq!(sample(&m, "llmvega_requests_total", &finished("success", "200")), Some(4.0), "{m}");
    let broken = [
        ("call_type", "chat"),
        ("model", "broken"),
        ("provider", "openai"),
        ("status", "error"),
        ("http_status", "500"),
    ];
    assert_eq!(sample(&m, "llmvega_requests_total", &broken), Some(1.0), "{m}");
    let code =
        [("call_type", "chat"), ("model", "broken"), ("provider", "openai"), ("error_code", "internal_server_error")];
    assert_eq!(sample(&m, "llmvega_request_errors_total", &code), Some(1.0), "{m}");
    for call_type in ["messages", "gemini"] {
        let code = [
            ("call_type", call_type),
            ("model", "broken"),
            ("provider", "openai"),
            ("error_code", "internal_server_error"),
        ];
        assert_eq!(sample(&m, "llmvega_request_errors_total", &code), Some(1.0), "{call_type}: {m}");
        let cut = [("call_type", call_type), ("model", "cut"), ("provider", "openai"), ("error_code", said.as_str())];
        assert_eq!(sample(&m, "llmvega_request_errors_total", &cut), Some(1.0), "{call_type} cut short: {m}");
    }

    // Each request's prompt tokens are read from what the provider said, and cost a dollar each.
    let plain_requests = 3.0;
    let tokens = [("model", "pricey"), ("provider", "openai"), ("kind", "prompt"), ("estimated", "false")];
    let prompt = sample(&m, "llmvega_tokens_total", &tokens).unwrap();
    assert!(prompt >= plain_requests, "{prompt}");
    let spend = sample(&m, "llmvega_spend_total", &[("model", "pricey"), ("provider", "openai")]).unwrap();
    assert_eq!(spend, prompt, "a dollar a token");

    // Timing: every request once, and first text only for the stream.
    let timed = [("call_type", "chat"), ("model", "pricey"), ("provider", "openai"), ("stream", "false")];
    assert_eq!(sample(&m, "llmvega_request_duration_seconds_count", &timed), Some(3.0));
    let streamed = [("call_type", "chat"), ("model", "pricey"), ("provider", "openai"), ("stream", "true")];
    assert_eq!(sample(&m, "llmvega_request_duration_seconds_count", &streamed), Some(1.0));
    assert_eq!(sample(&m, "llmvega_time_to_first_token_seconds_count", &call), Some(1.0));

    // The flaky one failed once and was tried again, and each of the three calls to the broken one,
    // one in each API format, was tried three times.
    assert_eq!(sample(&m, "llmvega_retries_total", &[("model", "flaky")]), Some(1.0), "{m}");
    assert_eq!(sample(&m, "llmvega_retries_total", &[("model", "broken")]), Some(6.0), "{m}");

    // Where deployments stand. The broken one has failed enough times to be cooling down or not, so
    // what is stated is that it has exactly one state.
    let pricey = [("deployment", "pricey-1"), ("model", "pricey"), ("provider", "openai"), ("state", "closed")];
    assert_eq!(sample(&m, "llmvega_deployment_state", &pricey), Some(1.0), "{m}");
    let states: f64 = ["closed", "open", "half_open"]
        .iter()
        .map(|state| {
            let labels = [("deployment", "broken-1"), ("model", "broken"), ("provider", "openai"), ("state", *state)];
            sample(&m, "llmvega_deployment_state", &labels).unwrap()
        })
        .sum();
    assert_eq!(states, 1.0);
    assert_eq!(sample(&m, "llmvega_model_deployments", &[("model", "pricey")]), Some(1.0));
    assert_eq!(sample(&m, "llmvega_model_deployments_available", &[("model", "pricey")]), Some(1.0));
    assert_eq!(sample(&m, "llmvega_service_up", &[("service", "routing_state")]), Some(1.0));
    assert_eq!(sample(&m, "llmvega_build_info", &[("version", env!("CARGO_PKG_VERSION"))]), Some(1.0));
}

#[tokio::test]
async fn metrics_need_their_token_and_are_off_until_asked_for() {
    let g = Gw::start(None, METRICS_ON, "", "").await;
    let url = format!("{}/metrics", g.base);
    assert_eq!(g.client.get(&url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let wrong = g.client.get(&url).bearer_auth("scrape-token-wrong").send().await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    // The master key opens the gateway, not this.
    let master = g.client.get(&url).bearer_auth(MASTER).send().await.unwrap();
    assert_eq!(master.status(), StatusCode::UNAUTHORIZED);
    let right = g.client.get(&url).bearer_auth(SCRAPER).send().await.unwrap();
    assert_eq!(right.status(), StatusCode::OK);
    assert!(right.headers()["content-type"].to_str().unwrap().starts_with("text/plain"));

    let off = Gw::start(None, "", "", "").await;
    let url = format!("{}/metrics", off.base);
    assert_eq!(off.client.get(&url).bearer_auth(SCRAPER).send().await.unwrap().status(), StatusCode::NOT_FOUND);

    let public = Gw::start(None, "metrics: {enabled: true, public: true}", "", "").await;
    let url = format!("{}/metrics", public.base);
    assert_eq!(public.client.get(&url).send().await.unwrap().status(), StatusCode::OK);
}

#[test]
fn metrics_and_tracing_must_be_set_up_safely() {
    let check = |top: &str| {
        let groups = "model_groups: [{name: m, deployments: [{provider: openai, model: m, api_key: k}]}]";
        let yaml = format!("auth: {{allow_unauthenticated: true}}\n{groups}\n{top}\n");
        Config::from_yaml(&yaml, &|_| None).map(|_| ()).map_err(|e| e.to_string())
    };
    assert!(check("metrics: {enabled: true}").unwrap_err().contains("bearer_token"));
    assert!(check("metrics: {enabled: true, public: true, key_budget_gauges: true}").unwrap_err().contains("labels"));
    assert!(check("tracing: {enabled: true}").unwrap_err().contains("otlp_endpoint"));
    let ratio = "tracing: {enabled: true, otlp_endpoint: 'http://c/', sample_ratio: 2}";
    assert!(check(ratio).unwrap_err().contains("sample_ratio"));
    assert!(check("usage: {body_retention_days: 0}").unwrap_err().contains("body_retention_days"));
    assert!(check("usage: {daily_retention_days: -1}").unwrap_err().contains("daily_retention_days"));
    assert!(check("metrics: {enabled: true, public: true, labels: [team, key]}").is_ok());
}

#[tokio::test]
async fn a_caller_cannot_add_series() {
    let g = Gw::start(None, METRICS_ON, "", "").await;
    let before = g.scrape().await.lines().filter(|l| !l.starts_with('#')).count();
    for i in 0..50 {
        let (status, _) = g.ask(MASTER, &format!("made-up-model-{i}"), json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let after = g.scrape().await;
    assert!(!after.contains("made-up-model"), "{after}");
    let added = after.lines().filter(|l| !l.starts_with('#')).count() - before;
    // All of these fall under one set of labels, whose histogram and counters are a few dozen lines.
    assert!(added < 40, "{added} series added");
    let refused =
        [("call_type", "chat"), ("model", "none"), ("provider", "none"), ("status", "error"), ("http_status", "404")];
    assert_eq!(sample(&after, "llmvega_requests_total", &refused), Some(50.0));
}

#[tokio::test]
async fn refused_credentials_are_counted() {
    let g = Gw::start(None, METRICS_ON, "", "").await;
    assert_eq!(g.ask("sk-not-a-real-key-000000", "pricey", json!({})).await.0, StatusCode::UNAUTHORIZED);
    let bare = g.client.post(format!("{}/v1/chat/completions", g.base)).json(&json!({})).send().await.unwrap();
    assert_eq!(bare.status(), StatusCode::UNAUTHORIZED);
    let m = g.scrape().await;
    assert_eq!(sample(&m, "llmvega_auth_failures_total", &[("reason", "credential")]), Some(2.0), "{m}");
}

#[tokio::test]
async fn tenants_are_labels_only_when_asked_for() {
    let db = database!();
    let top =
        "metrics: {enabled: true, bearer_token: scrape-token-0123456789, labels: [team, key], key_budget_gauges: true}";
    let g = Gw::start(Some(&db.url), top, "", "").await;
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let team = g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (key, key_id) = g.key(json!({"team_id": team})).await;
    let budget = g.make("/admin/v1/budgets", MASTER, json!({"name": "b", "max_budget": "100"})).await;
    let path = format!("/admin/v1/budgets/{}/assignments", budget["id"].as_str().unwrap());
    g.make(&path, MASTER, json!({"entity_type": "key", "entity_id": key_id})).await;
    assert_eq!(g.ask(&key, "pricey", json!({})).await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey", json!({})).await.0, StatusCode::OK);

    let m = g.scrape().await;
    let labels = [
        ("call_type", "chat"),
        ("model", "pricey"),
        ("provider", "openai"),
        ("status", "success"),
        ("http_status", "200"),
        ("team", team.as_str()),
        ("key", key_id.as_str()),
    ];
    assert_eq!(sample(&m, "llmvega_requests_total", &labels), Some(2.0), "{m}");
    // Spend so far, and the limit it is against.
    let spend = sample(&m, "llmvega_key_budget_spend", &[("key", key_id.as_str())]).unwrap();
    assert!(spend > 0.0 && spend <= 100.0, "{spend}");
    assert_eq!(sample(&m, "llmvega_key_budget_limit", &[("key", key_id.as_str())]), Some(100.0), "{m}");

    // Whatever is emitted has been written, once it has had the time.
    let mut usage = g.scrape().await;
    for _ in 0..200 {
        if sample(&usage, "llmvega_usage_events", &[("outcome", "written")]) == Some(2.0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        usage = g.scrape().await;
    }
    assert_eq!(sample(&usage, "llmvega_usage_events", &[("outcome", "emitted")]), Some(2.0), "{usage}");
    assert_eq!(sample(&usage, "llmvega_usage_events", &[("outcome", "written")]), Some(2.0), "{usage}");
    assert_eq!(sample(&usage, "llmvega_usage_events", &[("outcome", "lost")]), Some(0.0), "{usage}");
    assert_eq!(sample(&usage, "llmvega_service_up", &[("service", "database")]), Some(1.0), "{usage}");

    let plain = Gw::start(Some(&db.url), METRICS_ON, "", "").await;
    assert_eq!(plain.ask(&key, "pricey", json!({})).await.0, StatusCode::OK);
    let m = plain.scrape().await;
    assert!(!m.contains(&key_id) && !m.contains(&team), "{m}");
    assert!(!m.contains("llmvega_key_budget_spend{"), "{m}");
}

// ---------------------------------------------------------------------------------------------
// Traces
// ---------------------------------------------------------------------------------------------

const TRACING_ON: &str = "tracing: {enabled: true, otlp_endpoint: 'http://127.0.0.1:9/v1/traces'}";

fn named<'a>(spans: &'a [SpanData], name: &str) -> Vec<&'a SpanData> {
    spans.iter().filter(|s| s.name == name).collect()
}

fn attribute(span: &SpanData, key: &str) -> Option<String> {
    span.attributes.iter().find(|kv| kv.key.as_str() == key).map(|kv| kv.value.to_string())
}

#[tokio::test]
async fn a_request_is_a_tree_of_spans_inside_the_callers_trace() {
    let db = database!();
    let g = Gw::start(Some(&db.url), TRACING_ON, "", "").await;
    let (key, _) = g.key(json!({})).await;
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let parent = "00f067aa0ba902b7";
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key)
        .header("traceparent", format!("00-{trace}-{parent}-01"))
        .json(&Gw::chat("flaky", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llmvega-trace-id"], trace, "says which trace this is");
    response.text().await.unwrap();

    let spans = sinks().spans_of(trace);
    let root = named(&spans, "POST /v1/chat/completions");
    assert_eq!(root.len(), 1, "{:?}", spans.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
    let root = root[0];
    assert_eq!(root.parent_span_id, SpanId::from_hex(parent).unwrap(), "continues the caller's span");
    assert_eq!(attribute(root, "http.response.status_code").as_deref(), Some("200"));
    assert_eq!(attribute(root, "http.route").as_deref(), Some("/v1/chat/completions"));
    for name in ["auth", "budget.check", "rate_limit.check", "router.pick", "provider.call"] {
        let found = named(&spans, name);
        assert!(!found.is_empty(), "no {name} span");
        for span in found {
            assert_eq!(span.parent_span_id, root.span_context.span_id(), "{name} hangs off the request");
        }
    }

    // One span for each try: the first failed, and it says how.
    let mut calls = named(&spans, "provider.call");
    calls.sort_by_key(|s| s.start_time);
    assert_eq!(calls.len(), 2);
    assert_eq!(attribute(calls[0], "deployment").as_deref(), Some("flaky-1"));
    assert_eq!(attribute(calls[0], "attempt").as_deref(), Some("1"));
    assert!(attribute(calls[0], "error.kind").is_some());
    assert_eq!(attribute(calls[1], "attempt").as_deref(), Some("2"));
    assert!(attribute(calls[1], "error.kind").is_none());

    // The log entry leads to the trace.
    let logged = g.recorded(1).await;
    assert_eq!(logged[0]["trace_id"], trace);

    // The span covers the call, so a slow provider shows up as a long span.
    let slow_trace = "4bf92f3577b34da6a3ce929d0e0e4737";
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key)
        .header("traceparent", format!("00-{slow_trace}-{parent}-01"))
        .json(&Gw::chat("slow", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap();
    let spans = sinks().spans_of(slow_trace);
    let call = named(&spans, "provider.call");
    assert_eq!(call.len(), 1);
    let lasted = call[0].end_time.duration_since(call[0].start_time).unwrap();
    assert!(lasted >= Duration::from_millis(200), "provider.call lasted {lasted:?}");
}

#[tokio::test]
async fn looking_in_the_cache_is_a_span_that_says_how_it_went() {
    let g = Gw::start(None, &format!("{TRACING_ON}\ncache: {{enabled: true}}"), "", "").await;
    let send = async |trace: &str| {
        let response = g
            .client
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(MASTER)
            .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
            .json(&Gw::chat("pricey", json!({})))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.text().await.unwrap();
    };
    let (miss, hit) = ("11112222333344445555666677778888", "99990000aaaabbbbccccddddeeeeffff");
    send(miss).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(hit).await;
    let spans = sinks().spans_of(miss);
    assert_eq!(attribute(named(&spans, "cache")[0], "hit").as_deref(), Some("false"));
    assert_eq!(named(&spans, "provider.call").len(), 1);
    let spans = sinks().spans_of(hit);
    assert_eq!(attribute(named(&spans, "cache")[0], "hit").as_deref(), Some("true"));
    assert!(named(&spans, "provider.call").is_empty(), "no provider had anything to do with it");
}

#[tokio::test]
async fn providers_can_be_told_the_trace() {
    // This binary installs the trace context source once, as `propagate_upstream` does at startup. The
    // header carries the provider call's own span, so the provider's spans hang off the right try.
    let g = Gw::start(None, TRACING_ON, "", "").await;
    let trace = "aaaabbbbccccddddeeeeffff00001111";
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
        .json(&Gw::chat("pricey", json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap();
    let sent = g.mock.state.requests();
    let header = sent.last().unwrap().headers.get("traceparent").unwrap().clone();
    let parts: Vec<&str> = header.split('-').collect();
    assert_eq!(parts[1], trace);
    let spans = sinks().spans_of(trace);
    let call = named(&spans, "provider.call");
    assert_eq!(parts[2], call[0].span_context.span_id().to_string());
}

/// A provider that sends the first of a stream at once and the rest later.
async fn dribbling_provider() -> String {
    let event = |content: &str| {
        let chunk = json!({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "d",
            "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]});
        format!("data: {chunk}\n\n")
    };
    let (first, second) = (event("one"), event("two"));
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let (first, second) = (first.clone(), second.clone());
            async move {
                let body = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(first);
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    yield Ok(second);
                    yield Ok("data: [DONE]\n\n".to_string());
                };
                ([("content-type", "text/event-stream")], axum::body::Body::from_stream(body))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn a_streams_span_lasts_as_long_as_the_stream() {
    let base = dribbling_provider().await;
    let group = format!(
        "  - name: dribble\n    deployments:\n      - {{id: dribble-1, provider: openai, model: d, api_base: \"{base}\", api_key: k}}\n"
    );
    let g = Gw::start(None, TRACING_ON, "", &group).await;
    let trace = "1111222233334444aaaabbbbccccdddd";
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
        .json(&Gw::chat("dribble", json!({"stream": true})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Headers are here, and the stream still running: the request has not ended.
    let spans = sinks().spans_of(trace);
    assert!(named(&spans, "POST /v1/chat/completions").is_empty(), "ended before the stream did");
    assert!(response.text().await.unwrap().contains("[DONE]"));
    let mut root = None;
    for _ in 0..100 {
        let spans = sinks().spans_of(trace);
        if let Some(found) = named(&spans, "POST /v1/chat/completions").first() {
            root = Some((*found).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let root = root.expect("ends with the stream");
    let lasted = root.end_time.duration_since(root.start_time).unwrap();
    assert!(lasted >= Duration::from_millis(380), "{lasted:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn traces_go_out_over_otlp_with_their_credential() {
    type Delivery = (HeaderMap, Vec<u8>);
    #[derive(Clone, Default)]
    struct Received(Arc<Mutex<Vec<Delivery>>>);
    let received = Received::default();
    let keeper = received.clone();
    let collector = Router::new().route(
        "/v1/traces",
        post(move |headers: HeaderMap, body: axum::body::Bytes| {
            let keeper = keeper.clone();
            async move {
                keeper.0.lock().unwrap().push((headers, body.to_vec()));
                axum::http::StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });

    let config = lv_config::TracingConfig {
        enabled: true,
        otlp_endpoint: Some(endpoint),
        otlp_headers: [("x-collector-key".to_string(), "let-me-in".to_string())].into(),
        service_name: "llmvega-under-test".into(),
        ..Default::default()
    };
    tokio::task::spawn_blocking(move || {
        let provider = lv_gateway::tracer_provider(&config).unwrap();
        let subscriber = tracing_subscriber::registry().with(lv_gateway::trace_layer(&provider, &config.service_name));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(target: "lv_gateway", "a.span.to.send", deployment = "d-1");
            span.in_scope(|| tracing::info!(target: "lv_gateway", "something happened"));
        });
        provider.force_flush().unwrap();
        provider.shutdown().unwrap();
    })
    .await
    .unwrap();

    let got = received.0.lock().unwrap();
    assert_eq!(got.len(), 1);
    let (headers, body) = &got[0];
    assert_eq!(headers["x-collector-key"], "let-me-in");
    assert_eq!(headers["content-type"], "application/x-protobuf");
    let text = String::from_utf8_lossy(body);
    for expected in ["a.span.to.send", "llmvega-under-test", "d-1", "something happened"] {
        assert!(text.contains(expected), "{expected} not sent");
    }
}

// ---------------------------------------------------------------------------------------------
// What is said in a request stays out of everything, unless asked for
// ---------------------------------------------------------------------------------------------

/// A provider whose errors quote the prompt, as some do.
async fn quoting_provider() -> String {
    let app = Router::new().route(
        "/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let said = body.pointer("/messages/0/content").and_then(Value::as_str).unwrap_or("").to_string();
            let error = json!({"error": {"message": format!("I cannot process: {said}"), "code": "content_refused"}});
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(error))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn quoting_group(base: &str) -> String {
    format!(
        "  - name: quoting\n    deployments:\n      - {{id: quoting-1, provider: openai, model: q, api_base: \"{base}\", api_key: k}}\n"
    )
}

/// Everything recorded in the database about requests, as text.
async fn recorded_text(db: &TestDb) -> String {
    let mut tx = db.raw.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let rows: Vec<(Value,)> =
        sqlx::query_as("SELECT to_jsonb(l) FROM request_logs l").fetch_all(&mut *tx).await.unwrap();
    let daily: Vec<(Value,)> =
        sqlx::query_as("SELECT to_jsonb(d) FROM usage_daily d").fetch_all(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    format!("{rows:?}{daily:?}")
}

#[tokio::test]
async fn what_is_said_reaches_no_sink_by_default() {
    let db = database!();
    let base = quoting_provider().await;
    let top = format!("{METRICS_ON}\n{TRACING_ON}");
    let g = Gw::start(Some(&db.url), &top, "", &quoting_group(&base)).await;
    let (key, _) = g.key(json!({})).await;
    let trace = "99998888777766665555444433332222";
    let message = json!({"model": "quoting", "messages": [{"role": "user", "content": SECRET_WORDS}]});
    // It fails, and the error goes back to who asked, which is the one place it belongs.
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key)
        .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
        .json(&message)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response.text().await.unwrap().contains(SECRET_WORDS), "the provider really did quote it");
    // And it succeeds, normally and as a stream.
    let good = json!({"model": "pricey", "messages": [{"role": "user", "content": SECRET_WORDS}]});
    let (status, _) = g.call(Method::POST, "/v1/chat/completions", &key, Some(good.clone())).await;
    assert_eq!(status, StatusCode::OK);
    let mut stream = good;
    stream["stream"] = json!(true);
    let (status, _) = g.call(Method::POST, "/v1/chat/completions", &key, Some(stream)).await;
    assert_eq!(status, StatusCode::OK);

    let logged = g.recorded(3).await;
    let failed = logged.iter().find(|r| r["status"] == "error").unwrap();
    assert_eq!(failed["error_code"], "internal_server_error", "how it failed is kept");
    assert!(failed["error_message"].is_null());

    assert!(!recorded_text(&db).await.contains(SECRET_WORDS), "in the database");
    assert!(!g.scrape().await.contains(SECRET_WORDS), "in metrics");
    let spans = sinks().spans_of(trace);
    assert!(!spans.is_empty());
    assert!(!format!("{spans:?}").contains(SECRET_WORDS), "in spans");
    assert!(!format!("{:?}", sinks().spans()).contains(SECRET_WORDS), "in other spans");
    let logs = sinks().logs();
    assert!(logs.contains("deployment attempt failed"), "the log saw the failure");
    assert!(!logs.contains(SECRET_WORDS), "in logs");
}

#[tokio::test]
async fn a_request_can_ask_to_keep_its_words_out_of_the_log() {
    let db = database!();
    let g = Gw::start(Some(&db.url), "", ", store_bodies: true", "").await;
    let (key, _) = g.key(json!({})).await;
    let ask_of = async |model: &str, wanted: StatusCode, session: &str, header: bool, metadata: Value, stream: bool| {
        let mut body = Gw::chat(model, json!({"metadata": metadata, "stream": stream}));
        body["metadata"]["session_id"] = json!(session);
        let mut request = g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&body);
        if header {
            request = request.header("x-llmvega-no-log", "true");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), wanted);
        response.text().await.unwrap();
    };
    let ask = async |session: &str, header: bool, metadata: Value, stream: bool| {
        ask_of("pricey", StatusCode::OK, session, header, metadata, stream).await;
    };
    ask("kept", false, json!({}), false).await;
    ask("kept-stream", false, json!({}), true).await;
    ask("by-header", true, json!({}), false).await;
    ask("by-header-stream", true, json!({}), true).await;
    ask("by-metadata", false, json!({"no_log": true}), false).await;
    ask("by-metadata-text", false, json!({"no_log": "true"}), false).await;
    ask("by-metadata-stream", false, json!({"no_log": true}), true).await;
    ask("not-really", false, json!({"no_log": false}), false).await;
    // A failure's response is kept too, and asking covers that as well.
    let failed = StatusCode::INTERNAL_SERVER_ERROR;
    ask_of("broken", failed, "kept-failure", false, json!({}), false).await;
    ask_of("broken", failed, "failure-by-header", true, json!({}), false).await;
    ask_of("broken", failed, "failure-by-metadata", false, json!({"no_log": true}), false).await;
    let rows = g.recorded(11).await;
    assert_eq!(rows.len(), 11);
    for row in rows {
        let session = row["session_id"].as_str().unwrap().to_string();
        let id = row["request_id"].as_str().unwrap();
        assert!(session.contains("failure") || row["cost"].as_str().is_some(), "{session} still counts");
        let full = g.get(&format!("/admin/v1/requests/{id}"), MASTER).await;
        let kept = session.starts_with("kept") || session == "not-really";
        assert_eq!(!full["request_body"].is_null(), kept, "{session} request: {full}");
        assert_eq!(!full["response_body"].is_null(), kept, "{session} response: {full}");
    }
}

#[tokio::test]
async fn asking_not_to_be_logged_can_be_refused() {
    let db = database!();
    let g = Gw::start(Some(&db.url), "", ", store_bodies: true, allow_no_log: false", "").await;
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .header("x-llmvega-no-log", "true")
        .json(&Gw::chat("pricey", json!({"metadata": {"no_log": true}})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap();
    let rows = g.recorded(1).await;
    let id = rows[0]["request_id"].as_str().unwrap();
    let full = g.get(&format!("/admin/v1/requests/{id}"), MASTER).await;
    assert!(!full["request_body"].is_null() && !full["response_body"].is_null(), "{full}");
}

#[tokio::test]
async fn error_messages_are_kept_when_asked_for_without_credentials() {
    let db = database!();
    let base = quoting_provider().await;
    let g = Gw::start(Some(&db.url), "", ", store_error_messages: true", &quoting_group(&base)).await;
    let body =
        json!({"model": "quoting", "messages": [{"role": "user", "content": "sk-abcdefghijklmnopqrstuvwxyz is mine"}]});
    let (status, _) = g.call(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let rows = g.recorded(1).await;
    assert_eq!(rows[0]["error_message"], "I cannot process: [removed] is mine");

    // Unless this request asked otherwise.
    let response = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .header("x-llmvega-no-log", "1")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    response.text().await.unwrap();
    let rows = g.recorded(2).await;
    assert!(rows[0]["error_message"].is_null(), "{}", rows[0]);
}

// ---------------------------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------------------------

fn event(team: Option<Uuid>, model: &str, millis: i64, status: &str, code: Option<&str>) -> UsageEvent {
    let started_at = Utc::now() - chrono::Duration::minutes(10);
    UsageEvent {
        request_id: Uuid::now_v7(),
        started_at,
        ended_at: started_at + chrono::Duration::milliseconds(millis),
        call_type: "chat".into(),
        status: status.into(),
        http_status: if status == "success" { 200 } else { 500 },
        error_code: code.map(String::from),
        team_id: team,
        model_group: Some(model.into()),
        deployment_id: Some(format!("{model}-1")),
        provider: Some("openai".into()),
        completion_tokens: if status == "success" { 100 } else { 0 },
        prompt_tokens: 10,
        ..Default::default()
    }
}

#[tokio::test]
async fn reports_say_how_models_are_doing_and_how_they_fail() {
    let db = database!();
    let g = Gw::start(Some(&db.url), "", "", "").await;
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let team_id = |v: Value| v["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let ours = team_id(g.make("/admin/v1/teams", MASTER, json!({"name": "A", "organization_id": org})).await);
    let theirs = team_id(g.make("/admin/v1/teams", MASTER, json!({"name": "B", "organization_id": org})).await);
    let org_id = org.parse::<Uuid>().unwrap();

    // 100 ms up to 1000 ms, on our team's model.
    let mut events: Vec<UsageEvent> = (1..=10).map(|i| event(Some(ours), "m", i * 100, "success", None)).collect();
    let mut streamed = event(Some(ours), "m", 500, "success", None);
    streamed.first_token_at = Some(streamed.started_at + chrono::Duration::milliseconds(40));
    streamed.stream = true;
    events.push(streamed);
    events.push(event(Some(ours), "m", 50, "error", Some("rate_limited")));
    events.push(event(Some(ours), "m", 50, "error", Some("rate_limited")));
    events.push(event(Some(ours), "m", 60, "error", Some("overloaded")));
    // Someone else's, much slower and failing otherwise.
    events.push(event(Some(theirs), "n", 90_000, "success", None));
    events.push(event(Some(theirs), "n", 10, "error", Some("secret_failure")));
    // All in one organization, as real ones are: a role anywhere in it passes row-level security, so
    // only the reports' own check on the permission keeps the "key-keeper" below from reading them.
    for e in &mut events {
        e.organization_id = Some(org_id);
    }
    db.store.record_usage(&events).await.unwrap();

    let all = g.get("/admin/v1/metrics/models", MASTER).await;
    let rows = all["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{all}");
    let m = rows.iter().find(|r| r["model_group"] == "m").unwrap();
    assert_eq!(m["requests"], 14);
    assert_eq!(m["failures"], 3);
    assert_eq!(m["deployment_id"], "m-1");
    assert_eq!(m["provider"], "openai");
    // Eleven successes, of 100..1000 and a 500: failures are fast and must not flatter this.
    let p50 = m["latency_p50_ms"].as_f64().unwrap();
    assert!((p50 - 500.0).abs() < 1.0, "{p50}");
    let p95 = m["latency_p95_ms"].as_f64().unwrap();
    assert!((p95 - 950.0).abs() < 1.0, "{p95}");
    let first = m["first_token_p50_ms"].as_f64().unwrap();
    assert!((first - 40.0).abs() < 1.0, "{first}");
    assert_eq!(m["completion_tokens"], 1100);
    assert_eq!(m["prompt_tokens"], 140);
    let rate = m["tokens_per_second"].as_f64().unwrap();
    let expected = 1100.0 / (6.0); // 5500 ms in the ten, 500 ms in the stream.
    assert!((rate - expected).abs() < 0.5, "{rate} against {expected}");

    let errors = g.get("/admin/v1/errors", MASTER).await;
    let codes = |v: &Value| -> Vec<(String, i64)> {
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["error_code"].as_str().unwrap().to_string(), r["requests"].as_i64().unwrap()))
            .collect()
    };
    let mut seen = codes(&errors);
    seen.sort();
    assert_eq!(
        seen,
        [("overloaded".to_string(), 1), ("rate_limited".to_string(), 2), ("secret_failure".to_string(), 1)]
    );
    assert_eq!(errors["data"][0]["http_status"], 500);
    // Narrowed by a filter.
    let only = g.get("/admin/v1/errors?error_code=overloaded", MASTER).await;
    assert_eq!(codes(&only), [("overloaded".to_string(), 1)]);
    let log = g.get("/admin/v1/requests?error_code=rate_limited", MASTER).await;
    assert_eq!(log["data"].as_array().unwrap().len(), 2);

    let slow = g.get("/admin/v1/metrics/models/slow?at_least_ms=900&limit=2", MASTER).await;
    let latencies: Vec<&str> =
        slow["data"].as_array().unwrap().iter().map(|r| r["model_group"].as_str().unwrap()).collect();
    assert_eq!(latencies, ["n", "m"], "slowest first: {slow}");

    // Someone who can see only our team sees only that, in all of them.
    let reader = g.make("/admin/v1/users", MASTER, json!({"email": "r@a.test", "organization_id": org})).await;
    let reader = reader["id"].as_str().unwrap().to_string();
    let path = format!("/admin/v1/teams/{ours}/members");
    let (s, v) = g.call(Method::POST, &path, MASTER, Some(json!({"user_id": reader}))).await;
    assert!(s.is_success(), "{v}");
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": reader, "role": "viewer", "scope_type": "team", "scope_id": ours}),
    )
    .await;
    let (scoped, _) = g.key(json!({"user_id": reader, "scopes": ["admin"]})).await;
    let mine = g.get("/admin/v1/metrics/models", &scoped).await;
    assert_eq!(mine["data"].as_array().unwrap().len(), 1, "{mine}");
    assert_eq!(mine["data"][0]["model_group"], "m");
    let mine = g.get("/admin/v1/errors", &scoped).await;
    assert!(!mine.to_string().contains("secret_failure"), "{mine}");
    let mine = g.get("/admin/v1/metrics/models/slow", &scoped).await;
    assert!(!mine.to_string().contains("\"n\""), "{mine}");
    // Naming the other team gets nothing rather than a refusal that confirms it exists.
    let named = g.get(&format!("/admin/v1/errors?team_id={theirs}"), &scoped).await;
    assert!(named["data"].as_array().unwrap().is_empty(), "{named}");

    // A role for something else opens none of them.
    g.make("/admin/v1/roles", MASTER, json!({"id": "key-keeper", "name": "K", "permissions": ["keys:read"]})).await;
    let keeper = g.make("/admin/v1/users", MASTER, json!({"email": "k@a.test", "organization_id": org})).await;
    let keeper = keeper["id"].as_str().unwrap().to_string();
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": keeper, "role": "key-keeper", "scope_type": "organization", "scope_id": org}),
    )
    .await;
    let (other, _) = g.key(json!({"user_id": keeper, "scopes": ["admin"]})).await;
    for path in ["/admin/v1/metrics/models", "/admin/v1/errors", "/admin/v1/metrics/models/slow"] {
        let got = g.get(path, &other).await;
        assert!(got["data"].as_array().unwrap().is_empty(), "{path}: {got}");
    }

    // Reports stay short enough to read.
    let from = (Utc::now() - chrono::Duration::days(40)).to_rfc3339().replace('+', "%2B");
    let (status, body) = g.call(Method::GET, &format!("/admin/v1/errors?from={from}"), MASTER, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // And by default cover a day.
    let mut old = event(Some(ours), "ancient", 10, "error", Some("long_ago"));
    old.started_at = Utc::now() - chrono::Duration::days(3);
    old.ended_at = old.started_at;
    db.store.record_usage(&[old]).await.unwrap();
    assert!(!g.get("/admin/v1/errors", MASTER).await.to_string().contains("long_ago"));
    let from = (Utc::now() - chrono::Duration::days(4)).to_rfc3339().replace('+', "%2B");
    let wider = g.get(&format!("/admin/v1/errors?from={from}"), MASTER).await;
    assert!(wider.to_string().contains("long_ago"), "{wider}");
}

// ---------------------------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn old_records_go_on_their_own_schedules() {
    let db = database!();
    db.store.maintain_log_partitions(1, 30).await.unwrap();
    let at = |days: i64| Utc::now() - chrono::Duration::days(days);
    let with_body = |days: i64, team: &str| {
        let mut e = event(None, team, 10, "success", None);
        e.started_at = at(days);
        e.ended_at = at(days);
        e.request_body = Some(json!({"said": team}));
        e.response_body = Some(json!({"answered": team}));
        e.cost = Some("1".parse().unwrap());
        e
    };
    db.store
        .record_usage(&[with_body(0, "today"), with_body(5, "last-week"), with_body(20, "last-month")])
        .await
        .unwrap();

    // Bodies past their time go, and the log entries stay.
    let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
    let yaml = format!(
        "auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}\ndatabase: {{url: \"{}\"}}\nmodel_groups: [{{name: m, deployments: [{{provider: openai, model: m, api_key: k}}]}}]\nusage: {{wal_dir: \"{}\", body_retention_days: 3, daily_retention_days: 10, log_retention_days: 15}}\n",
        db.url,
        wal.display()
    );
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    lv_gateway::spawn_background_tasks(&state, &cfg);

    let everything = lv_store::Visibility { all: true, ..Default::default() };
    let filter = lv_store::RequestFilter::default();
    let mut rows = vec![];
    for _ in 0..200 {
        rows = db.store.list_requests(&everything, &filter, None, 100).await.unwrap().0;
        if rows.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let groups: Vec<&str> = rows.iter().map(|r| r.model_group.as_deref().unwrap()).collect();
    assert_eq!(groups, ["today", "last-week"], "the log past 15 days has gone");

    for _ in 0..200 {
        let (kept, _) = db.store.get_request_bodies(&everything, rows[1].request_id).await.unwrap();
        if kept.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (said, answered) = db.store.get_request_bodies(&everything, rows[1].request_id).await.unwrap();
    assert!(said.is_none() && answered.is_none(), "past 3 days");
    let (said, answered) = db.store.get_request_bodies(&everything, rows[0].request_id).await.unwrap();
    assert!(said.is_some() && answered.is_some(), "today's stay");

    // Totals past 10 days have gone, those within them have not.
    let totals = async || -> Vec<(String,)> {
        let mut tx = db.raw.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let rows =
            sqlx::query_as("SELECT DISTINCT model_group FROM usage_daily WHERE dimension_type = 'global' ORDER BY 1")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        rows
    };
    let mut left = totals().await;
    for _ in 0..200 {
        if left.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        left = totals().await;
    }
    let left: Vec<&str> = left.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(left, ["last-week", "today"]);
}
