//! Plugins end to end, against a plugin server of the test's own: custom auth, routing, changing
//! and refusing requests and answers, failing open or closed, signatures, and logging. Skipped when
//! `LV_TEST_DATABASE_URL` is unset.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SIGNING: &str = "plugin-signing-secret-0123456789abcdef";

macro_rules! database {
    () => {
        match TestDb::new().await {
            Some(db) => db,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

// ---------------------------------------------------------------------------------------------
// A plugin server: answers by a function of the test's, and keeps what it was sent.
// ---------------------------------------------------------------------------------------------

type Answer = Box<dyn Fn(&Value) -> (u16, Value) + Send + Sync>;

struct Plugin {
    received: Mutex<Vec<(HeaderMap, Value)>>,
    answer: Mutex<Answer>,
}

impl Plugin {
    fn calls(&self, hook: &str) -> Vec<Value> {
        self.received.lock().unwrap().iter().filter(|(_, b)| b["hook"] == hook).map(|(_, b)| b.clone()).collect()
    }

    fn answer(&self, f: impl Fn(&Value) -> (u16, Value) + Send + Sync + 'static) {
        *self.answer.lock().unwrap() = Box::new(f);
    }
}

async fn take(
    State(p): State<Arc<Plugin>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (axum::http::StatusCode, Json<Value>) {
    let (status, answer) = (p.answer.lock().unwrap())(&body);
    p.received.lock().unwrap().push((headers, body));
    (axum::http::StatusCode::from_u16(status).unwrap(), Json(answer))
}

async fn plugin_server() -> (Arc<Plugin>, String) {
    let p = Arc::new(Plugin {
        received: Mutex::default(),
        answer: Mutex::new(Box::new(|_: &Value| (200, json!({"action": "continue"})))),
    });
    let app = Router::new().route("/plugin", post(take)).with_state(p.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/plugin", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (p, address)
}

// ---------------------------------------------------------------------------------------------
// A gateway
// ---------------------------------------------------------------------------------------------

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(db: &TestDb, plugins: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let (oa, an) = (mock.openai_base(), mock.anthropic_base());
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
exports: {{flush_ms: 20}}
plugins: {plugins}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-a, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
      - {{id: gpt-b, provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{id: claude-1, provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: secret-model
    deployments:
      - {{id: secret-1, provider: openai, model: mock-secret, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#,
            url = db.url,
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

    async fn chat(&self, key: &str, model: &str, text: &str) -> (StatusCode, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": text}]});
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    /// The model each call to the mock provider asked for, in order.
    fn upstream_models(&self) -> Vec<String> {
        self.mock.state.requests().iter().filter_map(|r| r.body["model"].as_str().map(String::from)).collect()
    }
}

fn plugins(url: &str, hooks: &str, extra: &str) -> String {
    format!("[{{name: hooks, url: \"{url}\", hooks: [{hooks}], signing_secret: {SIGNING}{extra}}}]")
}

// ---------------------------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_auth_plugin_vouches_for_credentials_as_keys_or_users() {
    let db = database!();
    let (p, url) = plugin_server().await;
    let g = Gw::start(&db, &plugins(&url, "auth", ", identity: {auto_provision: true}")).await;
    let (_, made) =
        g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"name": "svc", "models": ["gpt"]}))).await;
    let key_id = made["id"].as_str().unwrap().to_string();
    // An administrator's key, which may list keys when presented itself.
    let (_, org) = g.call(Method::POST, "/admin/v1/organizations", MASTER, Some(json!({"name": "Acme"}))).await;
    let org = org["id"].as_str().unwrap().to_string();
    let (_, user) = g
        .call(Method::POST, "/admin/v1/users", MASTER, Some(json!({"email": "root@acme.test", "organization_id": org})))
        .await;
    let user = user["id"].as_str().unwrap().to_string();
    let binding = json!({"user_id": user, "role": "admin", "scope_type": "organization", "scope_id": org});
    let (status, body) = g.call(Method::POST, "/admin/v1/role_bindings", MASTER, Some(binding)).await;
    assert!(status.is_success(), "{body}");
    let (_, admin) = g
        .call(
            Method::POST,
            "/admin/v1/keys",
            MASTER,
            Some(json!({"name": "adm", "user_id": user, "scopes": ["inference", "admin"]})),
        )
        .await;
    let admin_id = admin["id"].as_str().unwrap_or_else(|| panic!("{admin}")).to_string();
    let (status, body) = g.call(Method::GET, "/admin/v1/keys", admin["key"].as_str().unwrap(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (key_for, admin_for) = (key_id.clone(), admin_id.clone());
    p.answer(move |b: &Value| match b["token"].as_str().unwrap_or_default() {
        "acme-key" => (200, json!({"allow": true, "key_id": key_for})),
        "acme-admin" => (200, json!({"allow": true, "key_id": admin_for})),
        "acme-user" => (
            200,
            json!({
                "allow": true,
                "user": {"id": "u-1", "email": "ada@example.com", "email_verified": true, "name": "Ada"},
                "scopes": ["inference", "admin"],
                "cache": false,
            }),
        ),
        "acme-expired" => (200, json!({"allow": true, "key_id": key_for, "expires_at": "2001-01-01T00:00:00Z"})),
        "acme-broken" => (200, json!({"allow": true})),
        _ => (200, json!({"allow": false, "message": "unknown to acme"})),
    });

    // As a key: its models and limits, and the plugin is asked once while its answer is kept.
    assert_eq!(g.chat("acme-key", "gpt", "hi").await.0, StatusCode::OK);
    assert_eq!(g.chat("acme-key", "gpt", "hi").await.0, StatusCode::OK);
    assert_eq!(g.chat("acme-key", "claude", "hi").await.0, StatusCode::FORBIDDEN, "the key's models only");
    let asked = p.calls("auth");
    assert_eq!(asked.iter().filter(|b| b["token"] == "acme-key").count(), 1, "kept");
    assert_eq!(asked[0]["version"], "llmvega.plugin.v1");
    assert_eq!((asked[0]["method"].as_str(), asked[0]["path"].as_str()), (Some("POST"), Some("/v1/chat/completions")));
    assert_eq!(asked[0]["client_ip"], "127.0.0.1");

    // Refused, with the plugin's own words.
    let (status, body) = g.chat("acme-nobody", "gpt", "hi").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.to_string().contains("unknown to acme"), "{body}");

    // As a user, created on first use. Administrative scopes are taken away unless allowed.
    let (status, _) = g.call(Method::GET, "/admin/v1/keys", "acme-user", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no admin scope");
    let (_, users) = g.call(Method::GET, "/admin/v1/users?q=ada@example.com", MASTER, None).await;
    assert_eq!(users["data"].as_array().map(Vec::len), Some(1), "{users}");
    let (status, _) = g.call(Method::GET, "/admin/v1/keys", "acme-admin", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "nor through an admin key");
    g.call(Method::GET, "/admin/v1/keys", "acme-user", None).await;
    assert_eq!(
        p.calls("auth").iter().filter(|b| b["token"] == "acme-user").count(),
        2,
        "an answer not to keep is not kept"
    );

    // Expired, or an answer it cannot use: refused, never let through.
    assert_eq!(g.chat("acme-expired", "gpt", "hi").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(g.chat("acme-broken", "gpt", "hi").await.0, StatusCode::SERVICE_UNAVAILABLE);

    // Something shaped like a key of ours never goes to the plugin.
    let before = p.received.lock().unwrap().len();
    assert_eq!(g.chat("sk-lv-not-a-real-key", "gpt", "hi").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(p.received.lock().unwrap().len(), before);

    // Each call is signed.
    let (headers, body) = p.received.lock().unwrap()[0].clone();
    let signature = headers["x-llmvega-signature"].to_str().unwrap().to_string();
    let t: i64 = signature.split(',').next().unwrap().trim_start_matches("t=").parse().unwrap();
    let expected = lv_guardrails::signature(SIGNING.as_bytes(), t, &serde_json::to_vec(&body).unwrap());
    assert_eq!(signature, expected);

    // Down: refused, whatever on_error says.
    p.answer(|_: &Value| (500, json!({})));
    assert_eq!(g.chat("acme-other", "gpt", "hi").await.0, StatusCode::SERVICE_UNAVAILABLE);
    // Our own keys and the master key do not need it.
    assert_eq!(g.chat(made["key"].as_str().unwrap(), "gpt", "hi").await.0, StatusCode::OK);
    assert_eq!(g.chat(MASTER, "gpt", "hi").await.0, StatusCode::OK);
}

// ---------------------------------------------------------------------------------------------
// route
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_routing_plugin_chooses_the_group_and_the_deployments() {
    let db = database!();
    let (p, url) = plugin_server().await;
    let g = Gw::start(&db, &plugins(&url, "route", ", models: [gpt, claude]")).await;
    let (_, made) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["gpt", "claude"]}))).await;
    let key = made["key"].as_str().unwrap().to_string();

    // Only the deployment chosen, every time.
    p.answer(|_: &Value| (200, json!({"deployments": ["gpt-b"]})));
    for _ in 0..5 {
        assert_eq!(g.chat(&key, "gpt", "hi").await.0, StatusCode::OK);
    }
    assert!(g.upstream_models().iter().all(|m| m == "mock-b"), "{:?}", g.upstream_models());
    let asked = p.calls("route");
    assert_eq!(asked[0]["group"], "gpt");
    let ids: Vec<&str> = asked[0]["candidates"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
    assert_eq!(ids, ["gpt-a", "gpt-b"]);
    assert_eq!(asked[0]["body"]["messages"][0]["content"], "hi", "content-based routing sees the request");

    // Another group the caller may use.
    p.answer(|_: &Value| (200, json!({"model": "claude"})));
    let (status, body) = g.chat(&key, "gpt", "hi").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(g.upstream_models().last().unwrap(), "mock-claude");

    // Not one it may not.
    p.answer(|_: &Value| (200, json!({"model": "secret-model"})));
    let (status, body) = g.chat(&key, "gpt", "hi").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Deployments that are not the group's.
    p.answer(|_: &Value| (200, json!({"deployments": ["claude-1"]})));
    assert_eq!(g.chat(&key, "gpt", "hi").await.0, StatusCode::SERVICE_UNAVAILABLE);

    // Models it did not ask for go as usual, without it.
    let before = p.calls("route").len();
    assert_eq!(g.chat(MASTER, "secret-model", "hi").await.0, StatusCode::OK);
    assert_eq!(p.calls("route").len(), before);

    // Down, failing closed by default.
    p.answer(|_: &Value| (503, json!({})));
    assert_eq!(g.chat(&key, "gpt", "hi").await.0, StatusCode::SERVICE_UNAVAILABLE);
}

// ---------------------------------------------------------------------------------------------
// pre_call and post_call
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn plugins_change_or_refuse_requests_and_answers() {
    let db = database!();
    let (p, url) = plugin_server().await;
    let g = Gw::start(&db, &plugins(&url, "pre_call, post_call", "")).await;
    p.answer(|b: &Value| match (b["hook"].as_str(), b["body"]["messages"][0]["content"].as_str()) {
        (Some("pre_call"), Some("rewrite me")) => {
            let mut body = b["body"].clone();
            body["messages"][0]["content"] = json!("rewritten");
            (200, json!({"action": "modify", "body": body}))
        }
        (Some("pre_call"), Some("forbidden")) => {
            (200, json!({"action": "reject", "status": 403, "message": "not here"}))
        }
        (Some("post_call"), _) if b["request"]["messages"][0]["content"] == "redact the answer" => {
            let mut answer = b["response"].clone();
            answer["choices"][0]["message"]["content"] = json!("[redacted]");
            (200, json!({"action": "modify", "body": answer}))
        }
        _ => (200, json!({"action": "continue"})),
    });

    let (status, body) = g.chat(MASTER, "gpt", "rewrite me").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], "Echo: rewritten", "the model got the changed request");
    let sent = g.mock.state.requests().last().unwrap().body.clone();
    assert_eq!(sent["messages"][0]["content"], "rewritten");

    let (status, body) = g.chat(MASTER, "gpt", "forbidden").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["message"], "not here");
    // In each API's own shape.
    let (status, body) = g
        .call(
            Method::POST,
            "/v1/messages",
            MASTER,
            Some(json!({"model": "claude", "max_tokens": 10, "messages": [{"role": "user", "content": "forbidden"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!((body["type"].as_str(), body["error"]["message"].as_str()), (Some("error"), Some("not here")), "{body}");

    let (status, body) = g.chat(MASTER, "gpt", "redact the answer").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], "[redacted]");
    let post = p.calls("post_call");
    let last = post.last().unwrap();
    assert_eq!((last["streamed"].as_bool(), last["model"].as_str()), (Some(false), Some("gpt")));
    assert_eq!(last["response"]["choices"][0]["message"]["content"], "Echo: redact the answer");

    // A streamed answer goes to the client as it comes, and to the plugin once it has ended.
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .json(&json!({"model": "gpt", "stream": true, "messages": [{"role": "user", "content": "stream please"}]}))
        .send()
        .await
        .unwrap();
    let text = resp.text().await.unwrap();
    assert!(text.contains("data: [DONE]"), "{text}");
    let mut shown = None;
    for _ in 0..100 {
        shown = p.calls("post_call").into_iter().find(|b| b["streamed"] == true);
        if shown.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let shown = shown.expect("shown the stream");
    assert_eq!(shown["response"].as_str(), Some(text.as_str()));
    assert_eq!(shown["response_truncated"], false);
}

#[tokio::test]
async fn a_failing_plugin_fails_closed_or_open_as_configured() {
    let db = database!();
    let (closed, closed_url) = plugin_server().await;
    let (open, open_url) = plugin_server().await;
    let both = format!(
        "[{{name: closed, url: \"{closed_url}\", hooks: [pre_call], models: [gpt]}}, {{name: open, url: \"{open_url}\", hooks: [pre_call], models: [claude], on_error: allow, timeout_ms: 200}}]"
    );
    let g = Gw::start(&db, &both).await;
    closed.answer(|_: &Value| (500, json!({})));
    let (status, body) = g.chat(MASTER, "gpt", "hi").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.to_string().contains("plugin `closed` is unavailable"), "{body}");

    // Too slow, or answering nonsense, is failing too: here it is let through.
    open.answer(|_: &Value| {
        std::thread::sleep(Duration::from_millis(400));
        (200, json!({"action": "continue"}))
    });
    let body = json!({"model": "claude", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(g.call(Method::POST, "/v1/messages", MASTER, Some(body.clone())).await.0, StatusCode::OK);
    open.answer(|_: &Value| (200, json!({"action": "dance"})));
    assert_eq!(g.call(Method::POST, "/v1/messages", MASTER, Some(body)).await.0, StatusCode::OK);

    // One that keeps failing is left alone for a while, so requests do not each wait for it.
    for _ in 0..5 {
        g.chat(MASTER, "gpt", "hi").await;
    }
    let calls = closed.received.lock().unwrap().len();
    for _ in 0..5 {
        assert_eq!(g.chat(MASTER, "gpt", "hi").await.0, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(closed.received.lock().unwrap().len(), calls, "not called while its breaker is open");
}

// ---------------------------------------------------------------------------------------------
// log
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_log_plugin_receives_every_request_on_the_record() {
    let db = database!();
    let (p, url) = plugin_server().await;
    let g = Gw::start(&db, &plugins(&url, "log", "")).await;
    for _ in 0..3 {
        assert_eq!(g.chat(MASTER, "gpt", "one two three").await.0, StatusCode::OK);
    }
    let mut events = Vec::new();
    for _ in 0..200 {
        events = p
            .received
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, b)| b["events"].as_array().cloned().unwrap_or_default())
            .collect();
        if events.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e["schema"] == "llmvega.request.v1" && e["model"]["requested"] == "gpt"));
    assert!(!serde_json::to_string(&events).unwrap().contains("one two three"), "no bodies unless asked");
    let (headers, _) = p.received.lock().unwrap()[0].clone();
    assert!(headers["x-llmvega-signature"].to_str().unwrap().starts_with("t="));
    // It is a destination like any other.
    let (_, listed) = g.call(Method::GET, "/admin/v1/log_destinations", MASTER, None).await;
    assert!(listed.to_string().contains("plugin-hooks"), "{listed}");
}
