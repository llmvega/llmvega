//! The Realtime API from the outside: a WebSocket relayed to an OpenAI or Azure OpenAI deployment,
//! chosen by routing with failover; each response recorded with its text, audio and cached tokens
//! costed at the model's own rates; budgets, rate limits and the key checked again after each response. Tests
//! needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use futures::{SinkExt, StreamExt};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::Method;
use serde_json::{Value, json};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: Arc<MockProvider>,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str) -> Self {
        let mock = Arc::new(MockProvider::start("mock-key").await);
        let oa = mock.openai_base();
        let root = mock.anthropic_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
model_groups:
  - name: rt
    deployments:
      - {{id: rt-1, provider: openai, model: gpt-realtime, api_base: "{oa}", api_key: mock-key}}
  - name: rt-az
    deployments:
      - {{id: rt-az-1, provider: azure, model: my-rt, base_model: gpt-realtime, api_base: "{root}", api_key: mock-key, api_version: "2025-04-01-preview"}}
  - name: rt-failover
    deployments:
      - {{id: down, provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key, order: 0}}
      - {{id: up, provider: openai, model: gpt-realtime, api_base: "{oa}", api_key: mock-key, order: 1}}
  - name: claude
    deployments:
      - {{id: claude-1, provider: anthropic, model: mock-claude, api_base: "{root}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 1}}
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

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Value {
        let mut r = self.client.request(method.clone(), format!("{}{path}", self.base)).bearer_auth(MASTER);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        assert!(status.is_success(), "{method} {path}: {status} {v}");
        v
    }

    async fn key(&self) -> (String, String) {
        let v = self.ok(Method::POST, "/admin/v1/keys", Some(json!({}))).await;
        (v["key"].as_str().unwrap().to_string(), v["id"].as_str().unwrap().to_string())
    }

    /// Opens a session, or answers the status it was refused with.
    async fn connect(&self, query: &str, headers: &[(&str, &str)]) -> Result<Ws, u16> {
        let url = format!("{}/v1/realtime?{query}", self.base.replace("http://", "ws://"));
        let mut request = url.into_client_request().unwrap();
        for (k, v) in headers {
            let name = tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
            request.headers_mut().insert(name, v.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((ws, _)) => Ok(ws),
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
            Err(e) => panic!("connection failed: {e}"),
        }
    }

    async fn realtime_logged(&self, n: usize) -> Vec<Value> {
        for _ in 0..100 {
            let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", None).await;
            let rows: Vec<Value> =
                v["data"].as_array().unwrap().iter().filter(|r| r["call_type"] == "realtime").cloned().collect();
            if rows.len() >= n {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("fewer than {n} realtime responses were recorded");
    }
}

async fn next_event(ws: &mut Ws) -> Value {
    loop {
        let message =
            tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("an event").unwrap().unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

async fn send(ws: &mut Ws, event: Value) {
    ws.send(Message::Text(event.to_string().into())).await.unwrap();
}

/// One response asked for and its events, up to `response.done`.
async fn one_response(ws: &mut Ws) -> Vec<Value> {
    send(ws, json!({"type": "response.create"})).await;
    let mut events = vec![];
    loop {
        let event = next_event(ws).await;
        let done = event["type"] == "response.done" || event["type"] == "error";
        events.push(event);
        if done {
            return events;
        }
    }
}

/// The close code the gateway ends a session with, after any other events.
async fn closed_with(ws: &mut Ws) -> u16 {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("the session to end") {
            Some(Ok(Message::Close(frame))) => return frame.map_or(1005, |f| u16::from(f.code)),
            Some(Ok(Message::Text(text))) => panic!("an event after the refusal: {text}"),
            Some(Ok(_)) => {}
            None | Some(Err(_)) => panic!("the connection ended without a close frame"),
        }
    }
}

/// gpt-realtime's prices for the mock's usage: 6 text in at $4, 10 uncached audio in at $32, 2
/// cached text and 2 cached audio at $0.40, 3 text out at $16 and 7 audio out at $64, per million.
const ONE_RESPONSE: f64 = 0.0008416;

#[tokio::test]
async fn a_session_is_relayed_and_each_response_recorded_at_audio_prices() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let (key, key_id) = g.key().await;
    let bearer = format!("Bearer {key}");
    let mut ws = g
        .connect("model=rt&intent=conversation", &[("authorization", &bearer), ("openai-beta", "realtime=v1")])
        .await
        .unwrap();
    let created = next_event(&mut ws).await;
    assert_eq!(created["type"], "session.created");
    assert_eq!(created["session"]["model"], "gpt-realtime", "the deployment's model: {created}");
    assert_eq!(created["session"]["beta"], "realtime=v1", "the client's API version went on");
    assert_eq!(created["session"]["intent"], "conversation", "and its own settings");
    assert_eq!(
        g.mock.state.requests().iter().rev().find(|r| r.path == "/realtime").unwrap().headers["authorization"],
        "Bearer mock-key"
    );

    send(&mut ws, json!({"type": "session.update", "session": {"voice": "alloy"}})).await;
    assert_eq!(next_event(&mut ws).await["type"], "session.updated");
    for _ in 0..2 {
        let events = one_response(&mut ws).await;
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["response.created", "response.output_text.delta", "response.done"]);
    }
    ws.send(Message::Binary(vec![1u8, 2, 3].into())).await.unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(echoed, Message::Binary(vec![1u8, 2, 3].into()));
    ws.close(None).await.unwrap();

    let rows = g.realtime_logged(2).await;
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert_eq!(r["status"], "success");
        assert_eq!(r["api_key_id"], key_id.as_str());
        assert_eq!((r["model_group"].as_str(), r["deployment_id"].as_str()), (Some("rt"), Some("rt-1")));
        assert_eq!(
            (r["prompt_tokens"].as_i64(), r["completion_tokens"].as_i64(), r["cache_read_tokens"].as_i64()),
            (Some(20), Some(10), Some(4))
        );
        let cost: f64 = r["cost"].as_str().unwrap().parse().unwrap();
        assert!((cost - ONE_RESPONSE).abs() < 1e-12, "{r}");
    }
}

#[tokio::test]
async fn azure_sessions_from_a_browser_send_the_key_as_a_subprotocol() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let (key, _) = g.key().await;
    let protocols = format!("realtime, openai-insecure-api-key.{key}, openai-beta.realtime-v1");
    let mut ws = g.connect("model=rt-az", &[("sec-websocket-protocol", &protocols)]).await.unwrap();
    let created = next_event(&mut ws).await;
    assert_eq!(created["session"]["model"], "my-rt");
    assert_eq!(created["session"]["beta"], "realtime=v1");
    let got = g.mock.state.requests().into_iter().rev().find(|r| r.path == "/realtime").unwrap();
    assert_eq!(got.headers["api-key"], "mock-key");
    assert_eq!(got.body["path"], "/openai/realtime");
    let query = got.body["query"].as_str().unwrap();
    assert!(query.contains("api-version=2025-04-01-preview") && query.contains("deployment=my-rt"), "{query}");
    assert!(!query.contains(&key) && !got.headers.values().any(|v| v.contains(&key)), "the gateway's key stays here");
    one_response(&mut ws).await;
    let rows = g.realtime_logged(1).await;
    assert_eq!(rows[0]["provider"], "azure");
    let cost: f64 = rows[0]["cost"].as_str().unwrap().parse().unwrap();
    assert!(cost > 0.0, "priced as gpt-realtime: {}", rows[0]);
}

#[tokio::test]
async fn a_refused_deployment_is_followed_by_the_next_and_refusals_are_plain() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let (key, _) = g.key().await;
    let bearer = format!("Bearer {key}");
    let mut ws = g.connect("model=rt-failover", &[("authorization", &bearer)]).await.unwrap();
    assert_eq!(next_event(&mut ws).await["session"]["model"], "gpt-realtime");
    one_response(&mut ws).await;
    let rows = g.realtime_logged(1).await;
    assert_eq!(rows[0]["deployment_id"], "up", "{}", rows[0]);
    assert_eq!(rows[0]["attempts"], 2);

    assert_eq!(g.connect("model=rt", &[]).await.err(), Some(401), "a key is needed");
    assert_eq!(g.connect("", &[("authorization", &bearer)]).await.err(), Some(400), "a model is needed");
    assert_eq!(
        g.connect("model=claude", &[("authorization", &bearer)]).await.err(),
        Some(400),
        "only OpenAI and Azure"
    );
    assert_eq!(g.connect("model=nope", &[("authorization", &bearer)]).await.err(), Some(404));
}

#[tokio::test]
async fn a_budget_spent_mid_session_stops_further_responses() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let (key, key_id) = g.key().await;
    let budget = g.ok(Method::POST, "/admin/v1/budgets", Some(json!({"name": "tiny", "max_budget": "0.0005"}))).await;
    g.ok(
        Method::POST,
        &format!("/admin/v1/budgets/{}/assignments", budget["id"].as_str().unwrap()),
        Some(json!({"entity_type": "key", "entity_id": key_id})),
    )
    .await;
    let mut ws = g.connect("model=rt", &[("authorization", &format!("Bearer {key}"))]).await.unwrap();
    next_event(&mut ws).await;
    let first = one_response(&mut ws).await;
    assert_eq!(first.last().unwrap()["type"], "response.done", "the first response is within the budget");
    // Found when that response finished, as a provider may begin the next one on its own.
    let refused = next_event(&mut ws).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["error"]["code"], "budget_exceeded", "{refused}");
    assert_eq!(closed_with(&mut ws).await, 1008);
    // Nor can a new session start.
    assert_eq!(g.connect("model=rt", &[("authorization", &format!("Bearer {key}"))]).await.err(), Some(429));
}

#[tokio::test]
async fn rate_limits_count_each_response_and_end_the_session_when_reached() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let (key, key_id) = g.key().await;
    g.ok(Method::POST, "/admin/v1/rate_limits", Some(json!({"entity_type": "key", "entity_id": key_id, "rpm": 2})))
        .await;
    let mut ws = g.connect("model=rt", &[("authorization", &format!("Bearer {key}"))]).await.unwrap();
    next_event(&mut ws).await;
    // Opening is one request and the first response's check the second, both within the limit.
    let first = one_response(&mut ws).await;
    assert_eq!(first.last().unwrap()["type"], "response.done", "{first:?}");
    // The check after the second response would be a third.
    let second = one_response(&mut ws).await;
    assert_eq!(second.last().unwrap()["type"], "response.done", "{second:?}");
    let refused = next_event(&mut ws).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["error"]["code"], "rate_limited", "{refused}");
    assert_eq!(closed_with(&mut ws).await, 1008);
    assert_eq!(g.realtime_logged(2).await.len(), 2);
    assert_eq!(g.connect("model=rt", &[("authorization", &format!("Bearer {key}"))]).await.err(), Some(429));
}
