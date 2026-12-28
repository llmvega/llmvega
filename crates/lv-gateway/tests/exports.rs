//! Request logs leaving the gateway, from the outside: requests through the gateway reach the
//! destinations they belong to, once each and only once on the record, with nothing a destination is
//! not allowed to see; destinations set up while running apply on every instance; tenants send only
//! to allowed addresses and only their own requests; and credentials never show. Tests needing a
//! database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SCRAPER: &str = "scrape-token-0123456789";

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
// A collector
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Collector {
    received: Mutex<Vec<(HeaderMap, Value)>>,
    answers: Mutex<VecDeque<axum::http::StatusCode>>,
    always: Mutex<Option<axum::http::StatusCode>>,
}

async fn take(State(c): State<Arc<Collector>>, headers: HeaderMap, body: Bytes) -> axum::http::StatusCode {
    let answer =
        c.answers.lock().unwrap().pop_front().or(*c.always.lock().unwrap()).unwrap_or(axum::http::StatusCode::OK);
    if answer.is_success() {
        c.received.lock().unwrap().push((headers, serde_json::from_slice(&body).unwrap_or(Value::Null)));
    }
    answer
}

async fn collector() -> (Arc<Collector>, String) {
    let c = Arc::new(Collector::default());
    let app = Router::new()
        .route("/hook", post(take))
        .route("/api/public/ingestion", post(take))
        .route("/runs/batch", post(take))
        .route("/api/v2/logs", post(take))
        .with_state(c.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (c, address)
}

impl Collector {
    /// Every event received, test events left out.
    fn events(&self) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, batch)| batch["events"].as_array().cloned().unwrap_or_default())
            .filter(|e| e["test"] != true)
            .collect()
    }

    fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> =
            self.events().iter().map(|e| e["request_id"].as_str().unwrap().to_string()).collect();
        ids.sort();
        ids
    }

    fn tests(&self) -> usize {
        self.received
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, batch)| batch["events"].as_array().cloned().unwrap_or_default())
            .filter(|e| e["test"] == true)
            .count()
    }
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting until {what}");
}

// ---------------------------------------------------------------------------------------------
// A gateway
// ---------------------------------------------------------------------------------------------

struct Gw {
    base: String,
    client: reqwest::Client,
    _mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str, top: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        // A test that sets `usage` itself gets a log directory of its own all the same.
        let usage = if top.contains("usage:") {
            String::new()
        } else {
            format!("usage: {{flush_ms: 10, wal_dir: \"{}\"}}", wal.display())
        };
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
{usage}
metrics: {{enabled: true, bearer_token: {SCRAPER}}}
{top}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001", output_cost_per_token: "0.002"}}}}
  - name: broken
    deployments:
      - {{id: broken-1, provider: openai, model: mock-fail-400, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#,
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
        Self { base, client: reqwest::Client::new(), _mock: mock, _state: state, _shutdown: tx }
    }

    async fn send(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn ok(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> Value {
        let (s, v) = self.send(method.clone(), path, key, body).await;
        assert!(s.is_success(), "{method} {path}: {s} {v}");
        v
    }

    async fn ask(&self, key: &str, model: &str, words: &str) -> StatusCode {
        let body = json!({"model": model, "messages": [{"role": "user", "content": words}]});
        self.send(Method::POST, "/v1/chat/completions", key, Some(body)).await.0
    }

    async fn key(&self, body: Value) -> (String, String) {
        let v = self.ok(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await;
        (v["key"].as_str().unwrap().to_string(), v["id"].as_str().unwrap().to_string())
    }

    /// Waits until this instance says whether `key_id` is left out of exports, as `want`.
    async fn knows_excluded(&self, key_id: &str, want: bool) -> bool {
        for _ in 0..200 {
            let v = self.ok(Method::GET, &format!("/admin/v1/keys/{key_id}/log_destinations"), MASTER, None).await;
            if v["excluded"] == json!(want) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    async fn id_of(&self, path: &str, body: Value) -> String {
        self.ok(Method::POST, path, MASTER, Some(body)).await["id"].as_str().unwrap().to_string()
    }

    /// The request ids on the record, oldest first.
    async fn recorded(&self, count: usize) -> Vec<String> {
        for _ in 0..400 {
            let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", MASTER, None).await;
            let mut ids: Vec<String> =
                v["data"].as_array().unwrap().iter().map(|r| r["request_id"].as_str().unwrap().to_string()).collect();
            if ids.len() >= count {
                ids.sort();
                return ids;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fewer than {count} requests recorded");
    }

    /// Someone holding `role` at a scope, and a key of theirs that may use the management API.
    async fn person(&self, email: &str, role: &str, scope_type: &str, scope_id: &str, org: &str) -> String {
        let user = self.id_of("/admin/v1/users", json!({"email": email, "organization_id": org})).await;
        if scope_type == "team" {
            self.ok(
                Method::POST,
                &format!("/admin/v1/teams/{scope_id}/members"),
                MASTER,
                Some(json!({"user_id": user})),
            )
            .await;
        }
        self.ok(
            Method::POST,
            "/admin/v1/role_bindings",
            MASTER,
            Some(json!({"user_id": user, "role": role, "scope_type": scope_type, "scope_id": scope_id})),
        )
        .await;
        self.key(json!({"user_id": user, "scopes": ["admin"]})).await.0
    }

    async fn scrape(&self) -> String {
        let response = self.client.get(format!("{}/metrics", self.base)).bearer_auth(SCRAPER).send().await.unwrap();
        response.text().await.unwrap()
    }
}

fn hook(name: &str, address: &str) -> Value {
    json!({"name": name, "kind": "webhook", "webhook": {"url": format!("{address}/hook")}})
}

const FAST: &str = "exports: {flush_ms: 20, retry_for_secs: 5}";

// ---------------------------------------------------------------------------------------------
// What is sent
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn requests_are_sent_once_they_are_on_the_record_and_say_what_happened() {
    let db = database!();
    let (c, address) = collector().await;
    let g = Gw::start(
        &db.url,
        &format!(
            "exports: {{flush_ms: 20, destinations: [{{name: hook, kind: webhook, webhook: {{url: \"{address}/hook\", signing_secret: \"0123456789abcdef\"}}}}]}}"
        ),
    )
    .await;
    let team = g.id_of("/admin/v1/teams", json!({"name": "T"})).await;
    let (key, key_id) = g.key(json!({"team_id": team})).await;
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "gpt", "one two three").await, StatusCode::OK);
    }
    assert_eq!(g.ask(&key, "broken", "one two three").await, StatusCode::BAD_REQUEST);
    let recorded = g.recorded(4).await;
    wait_for("all four are sent", || c.ids().len() >= 4).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.ids(), recorded, "exactly what is on the record, once each");

    let events = c.events();
    let ok = events.iter().find(|e| e["status"] == "success").unwrap();
    assert_eq!(ok["schema"], "llmvega.request.v1");
    assert_eq!(ok["model"]["requested"], "gpt");
    assert_eq!(ok["attribution"]["api_key_id"], key_id.as_str());
    assert_eq!(ok["attribution"]["team_id"], team.as_str());
    assert!(ok["usage"]["prompt_tokens"].as_u64().unwrap() > 0);
    assert!(ok["cost"].as_str().unwrap().parse::<f64>().unwrap() > 0.0);
    let failed = events.iter().find(|e| e["status"] != "success").unwrap();
    assert_eq!(failed["http_status"], 400);
    assert!(failed["error"].is_object());
    // What was said is not sent: bodies are not even kept by default.
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains("one two three"));
    // Each batch is signed.
    for (headers, _) in c.received.lock().unwrap().iter() {
        assert!(headers["x-llmvega-signature"].to_str().unwrap().starts_with("t="));
    }
    // And counted.
    let metrics = g.scrape().await;
    assert!(metrics.contains(r#"llmvega_export_events{destination="hook",outcome="delivered"} 4"#), "{metrics}");
}

#[tokio::test]
async fn bodies_and_identities_go_only_where_they_are_allowed() {
    let db = database!();
    let (with, a) = collector().await;
    let (without, b) = collector().await;
    let g = Gw::start(
        &db.url,
        &format!(
            r#"usage: {{flush_ms: 10, store_bodies: true}}
exports:
  flush_ms: 20
  destinations:
    - {{name: everything, kind: webhook, include_bodies: true, webhook: {{url: "{a}/hook"}}}}
    - {{name: anonymous, kind: webhook, redact_identities: true, webhook: {{url: "{b}/hook"}}}}"#
        ),
    )
    .await;
    let (key, key_id) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "gpt", "the secret plan").await, StatusCode::OK);
    wait_for("both have it", || with.events().len() == 1 && without.events().len() == 1).await;
    let full = serde_json::to_string(&with.events()).unwrap();
    assert!(full.contains("the secret plan") && full.contains(&key_id));
    let bare = serde_json::to_string(&without.events()).unwrap();
    assert!(!bare.contains("the secret plan") && !bare.contains(&key_id), "{bare}");
}

#[tokio::test]
async fn a_destination_that_is_down_gets_what_it_missed_and_others_are_not_held_up() {
    let db = database!();
    let (down, a) = collector().await;
    let (up, b) = collector().await;
    let g = Gw::start(
        &db.url,
        &format!(
            "exports: {{flush_ms: 20, retry_for_secs: 30, destinations: [{{name: down, kind: webhook, webhook: {{url: \"{a}/hook\"}}}}, {{name: up, kind: webhook, webhook: {{url: \"{b}/hook\"}}}}]}}"
        ),
    )
    .await;
    down.answers.lock().unwrap().extend([axum::http::StatusCode::SERVICE_UNAVAILABLE; 2]);
    let (key, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "gpt", "hello").await, StatusCode::OK);
    wait_for("the other has it at once", || up.events().len() == 1).await;
    wait_for("the one that was down has it after retrying", || down.events().len() == 1).await;
    let metrics = g.scrape().await;
    assert!(metrics.contains(r#"llmvega_export_events{destination="down",outcome="failed_attempts"} 2"#), "{metrics}");
}

// ---------------------------------------------------------------------------------------------
// Destinations set up while running
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn destinations_set_up_while_running_apply_on_every_instance_and_keep_their_secrets() {
    let db = database!();
    let (c, address) = collector().await;
    let one = Gw::start(&db.url, FAST).await;
    let two = Gw::start(&db.url, FAST).await;
    let body = json!({"destination": {
        "name": "shared", "kind": "webhook",
        "webhook": {"url": format!("{address}/hook?token=QUERYSECRET"), "headers": {"authorization": "Bearer HEADERSECRET"}, "signing_secret": "SIGNINGSECRET-0123"},
    }});
    let made = one.ok(Method::POST, "/admin/v1/log_destinations", MASTER, Some(body.clone())).await;
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["source"], "runtime");
    // A name is one owner's once.
    assert_eq!(one.send(Method::POST, "/admin/v1/log_destinations", MASTER, Some(body)).await.0, StatusCode::CONFLICT);

    // A request through the other instance reaches it.
    let (key, _) = two.key(json!({})).await;
    let mut seen = false;
    for _ in 0..40 {
        assert_eq!(two.ask(&key, "gpt", "hello").await, StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !c.events().is_empty() {
            seen = true;
            break;
        }
    }
    assert!(seen, "the other instance never sent to it");
    let (headers, _) = c.received.lock().unwrap()[0].clone();
    assert_eq!(headers["authorization"], "Bearer HEADERSECRET");

    // Shown, listed and audited without its secrets; stored sealed.
    let shown = one.ok(Method::GET, &format!("/admin/v1/log_destinations/{id}"), MASTER, None).await;
    let listed = one.ok(Method::GET, "/admin/v1/log_destinations", MASTER, None).await;
    let audit = one.ok(Method::GET, "/admin/v1/audit?limit=50", MASTER, None).await;
    let stored: Vec<u8> = {
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let row: (Vec<u8>,) = sqlx::query_as("SELECT sealed FROM log_destinations WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        row.0
    };
    for text in [shown.to_string(), listed.to_string(), audit.to_string(), String::from_utf8_lossy(&stored).to_string()]
    {
        for secret in ["QUERYSECRET", "HEADERSECRET", "SIGNINGSECRET"] {
            assert!(!text.contains(secret), "{secret} shown in {text}");
        }
    }
    assert!(shown["settings"]["webhook"]["headers"]["authorization"].is_string());

    // Tested on demand.
    let tested = one.ok(Method::POST, &format!("/admin/v1/log_destinations/{id}/test"), MASTER, None).await;
    assert_eq!(tested["delivered"], true);
    wait_for("the test arrives", || c.tests() == 1).await;

    // Replaced: the other instance follows.
    let replaced = json!({"destination": {"name": "shared", "kind": "webhook", "enabled": false, "webhook": {"url": format!("{address}/hook")}}});
    one.ok(Method::PUT, &format!("/admin/v1/log_destinations/{id}"), MASTER, Some(replaced)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = c.events().len();
    assert_eq!(two.ask(&key, "gpt", "hello").await, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(c.events().len(), before, "turned off on every instance");

    // And removed.
    assert_eq!(
        one.send(Method::DELETE, &format!("/admin/v1/log_destinations/{id}"), MASTER, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        one.send(Method::GET, &format!("/admin/v1/log_destinations/{id}"), MASTER, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn langfuse_langsmith_and_datadog_get_requests_in_their_own_shapes() {
    let db = database!();
    let (c, address) = collector().await;
    let g = Gw::start(&db.url, FAST).await;
    for d in [
        json!({"name": "lf", "kind": "langfuse", "langfuse": {"host": address, "public_key": "pk-lf-1", "secret_key": "LFSECRET"}}),
        json!({"name": "ls", "kind": "langsmith", "langsmith": {"endpoint": address, "api_key": "LSSECRET", "project": "gateway"}}),
        json!({"name": "dd", "kind": "datadog", "datadog": {"endpoint": address, "api_key": "DDSECRET", "service": "gw", "tags": ["env:test"]}}),
    ] {
        g.ok(Method::POST, "/admin/v1/log_destinations", MASTER, Some(json!({"destination": d}))).await;
    }
    let (key, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "gpt", "hello").await, StatusCode::OK);
    wait_for("all three hear of it", || c.received.lock().unwrap().len() >= 3).await;
    let received = c.received.lock().unwrap().clone();
    let sent_with = |header: &str, value: &str| {
        received
            .iter()
            .find(|(h, _)| h.get(header).and_then(|v| v.to_str().ok()) == Some(value))
            .map(|(_, body)| body.clone())
            .unwrap_or_else(|| panic!("nothing sent with {header}"))
    };

    // Langfuse: the project's keys, and a trace holding its generation.
    let lf = sent_with("authorization", "Basic cGstbGYtMTpMRlNFQ1JFVA==");
    let items = lf["batch"].as_array().unwrap();
    assert_eq!(items[0]["type"], "trace-create");
    assert_eq!(items[0]["body"]["name"], "gpt");
    assert_eq!(items[1]["type"], "generation-create");
    assert_eq!(items[1]["body"]["traceId"], items[0]["body"]["id"]);
    assert!(items[1]["body"]["usageDetails"]["input"].as_u64().unwrap() > 0);
    let request_id = items[0]["body"]["id"].as_str().unwrap().to_string();

    // LangSmith: a root run in the project, under the same id.
    let ls = sent_with("x-api-key", "LSSECRET");
    let run = &ls["post"][0];
    assert_eq!((run["id"].as_str(), run["run_type"].as_str()), (Some(request_id.as_str()), Some("llm")));
    assert_eq!(run["session_name"], "gateway");

    // Datadog: an entry under the service, tagged.
    let dd = sent_with("dd-api-key", "DDSECRET");
    let entry = &dd[0];
    assert_eq!((entry["service"].as_str(), entry["ddsource"].as_str()), (Some("gw"), Some("llmvega")));
    assert!(entry["ddtags"].as_str().unwrap().split(',').any(|t| t == "env:test"));
    assert_eq!(entry["request_id"], request_id.as_str());

    // Their keys are never shown.
    let listed = g.ok(Method::GET, "/admin/v1/log_destinations", MASTER, None).await.to_string();
    for secret in ["LFSECRET", "LSSECRET", "DDSECRET"] {
        assert!(!listed.contains(secret), "{secret} shown");
    }
    assert!(listed.contains("pk-lf-1"));
}

#[tokio::test]
async fn what_is_wrong_with_a_destination_is_said_before_it_is_saved() {
    let db = database!();
    let g = Gw::start(
        &db.url,
        "exports: {destinations: [{name: from-file, kind: webhook, webhook: {url: \"https://example.com/h\"}}]}",
    )
    .await;
    let bad = [
        json!({"name": "has space", "kind": "webhook", "webhook": {"url": "https://example.com/"}}),
        json!({"name": "a", "kind": "webhook", "webhook": {"url": "ftp://example.com/"}}),
        json!({"name": "a", "kind": "webhook"}),
        json!({"name": "a", "kind": "webhook", "webhook": {"url": "https://example.com/", "headers": {"host": "x"}}}),
        json!({"name": "a", "kind": "webhook", "webhook": {"url": "https://example.com/", "signing_secret": "short"}}),
        json!({"name": "a", "kind": "otlp", "otlp": {"endpoint": "example.com"}}),
        json!({"name": "a", "kind": "azure", "azure": {"account": "x", "container": "y"}}),
        json!({"name": "a", "kind": "s3", "s3": {"bucket": "b"}}),
        json!({"name": "a", "kind": "webhook", "nonsense": true, "webhook": {"url": "https://example.com/"}}),
        json!({"name": "a", "kind": "langfuse", "langfuse": {"public_key": "pk"}}),
        json!({"name": "a", "kind": "langsmith", "langsmith": {"api_key": "k", "project": ""}}),
        json!({"name": "a", "kind": "datadog", "datadog": {"api_key": "k", "site": "not a site"}}),
        json!({"name": "a", "kind": "datadog", "datadog": {"api_key": "line\nbreak"}}),
    ];
    for destination in bad {
        let (s, v) =
            g.send(Method::POST, "/admin/v1/log_destinations", MASTER, Some(json!({"destination": destination}))).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{destination}: {v}");
    }
    // The file's destinations are shown, and changed only there.
    let listed = g.ok(Method::GET, "/admin/v1/log_destinations", MASTER, None).await;
    assert_eq!(listed["data"][0]["id"], "file-from-file");
    assert_eq!(listed["data"][0]["source"], "file");
    let (s, _) = g.send(Method::DELETE, "/admin/v1/log_destinations/file-from-file", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = g
        .send(
            Method::POST,
            "/admin/v1/log_destinations",
            MASTER,
            Some(json!({"destination": hook("from-file", "https://example.com")})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "the file's name is taken");
}

// ---------------------------------------------------------------------------------------------
// Tenants
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_team_sends_its_own_requests_and_only_to_allowed_addresses() {
    let db = database!();
    let (theirs, address) = collector().await;
    let (instance, other) = collector().await;
    let g = Gw::start(
        &db.url,
        &format!(
            "exports: {{flush_ms: 20, allowed_destinations: [\"{address}/hook\"], destinations: [{{name: all, kind: webhook, webhook: {{url: \"{other}/hook\"}}}}]}}"
        ),
    )
    .await;
    let org = g.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let a = g.id_of("/admin/v1/teams", json!({"name": "A", "organization_id": org})).await;
    let b = g.id_of("/admin/v1/teams", json!({"name": "B", "organization_id": org})).await;
    let admin_a = g.person("a@o.test", "admin", "team", &a, &org).await;
    let viewer_a = g.person("v@o.test", "viewer", "team", &a, &org).await;
    let own = |name: &str, url: String| json!({"owner_type": "team", "owner_id": a, "destination": hook(name, &url)});

    // Not at an address it is allowed, and not one for every request.
    for (body, why) in [
        (own("elsewhere", other.clone()), StatusCode::UNPROCESSABLE_ENTITY),
        (own("sneaky", format!("{address}/hook/../../admin")), StatusCode::UNPROCESSABLE_ENTITY),
        (json!({"destination": hook("everyone", &address)}), StatusCode::FORBIDDEN),
        // A team it cannot see is one it is not told of.
        (
            json!({"owner_type": "team", "owner_id": b, "destination": hook("next-door", &address)}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/log_destinations", &admin_a, Some(body.clone())).await;
        assert_eq!(s, why, "{body}: {v}");
    }
    // A viewer cannot add one.
    let (s, _) =
        g.send(Method::POST, "/admin/v1/log_destinations", &viewer_a, Some(own("mine", address.clone()))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // A bucket of a team's own needs keys of its own, never the gateway's.
    let bucket = json!({"owner_type": "team", "owner_id": a, "destination": {"name": "bucket", "kind": "s3", "s3": {"bucket": "b", "region": "eu-west-1", "endpoint": format!("{address}/hook")}}});
    let (s, v) = g.send(Method::POST, "/admin/v1/log_destinations", &admin_a, Some(bucket)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("`access_key_id`"), "says what it needs, not the gateway's own: {v}");

    let made = g.ok(Method::POST, "/admin/v1/log_destinations", &admin_a, Some(own("mine", address.clone()))).await;
    let id = made["id"].as_str().unwrap().to_string();
    // The team's admin sees theirs and not the instance's; the viewer sees theirs too.
    for who in [&admin_a, &viewer_a] {
        let listed = g.ok(Method::GET, "/admin/v1/log_destinations", who, None).await;
        let ids: Vec<&str> = listed["data"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![id.as_str()]);
    }

    let (key_a, _) = g.key(json!({"team_id": a})).await;
    let (key_b, _) = g.key(json!({"team_id": b})).await;
    assert_eq!(g.ask(&key_a, "gpt", "hello").await, StatusCode::OK);
    assert_eq!(g.ask(&key_b, "gpt", "hello").await, StatusCode::OK);
    wait_for("the instance's has both", || instance.events().len() == 2).await;
    wait_for("the team's has its own", || theirs.events().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(theirs.events().len(), 1);
    assert_eq!(theirs.events()[0]["attribution"]["team_id"], a.as_str());

    // Counted together, under a label the team did not choose.
    let metrics = g.scrape().await;
    assert!(metrics.contains(r#"llmvega_export_events{destination="team",outcome="delivered"} 1"#), "{metrics}");
    assert!(!metrics.contains("destination=\"mine\""));

    // Another team's admin cannot see or touch it.
    let admin_b = g.person("b@o.test", "admin", "team", &b, &org).await;
    for method in [Method::GET, Method::DELETE] {
        let (s, _) = g.send(method, &format!("/admin/v1/log_destinations/{id}"), &admin_b, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    // Sending what requests said needs the right to read it.
    g.ok(
        Method::POST,
        "/admin/v1/roles",
        MASTER,
        Some(json!({"id": "log-keeper", "name": "Log keeper", "permissions": ["logs:read", "logs:write"]})),
    )
    .await;
    let keeper = g.person("k@o.test", "log-keeper", "team", &a, &org).await;
    let mut with_bodies = own("with-bodies", address.clone());
    with_bodies["destination"]["include_bodies"] = json!(true);
    let (s, v) = g.send(Method::POST, "/admin/v1/log_destinations", &keeper, Some(with_bodies.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let mut without = own("plain", address.clone());
    without["destination"]["enabled"] = json!(false);
    g.ok(Method::POST, "/admin/v1/log_destinations", &keeper, Some(without)).await;
    with_bodies["destination"]["enabled"] = json!(false);
    g.ok(Method::POST, "/admin/v1/log_destinations", &admin_a, Some(with_bodies)).await;

    // An instance whose configuration no longer allows the address does not send there.
    let before = theirs.events().len();
    let narrower = Gw::start(&db.url, "exports: {flush_ms: 20}").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(narrower.ask(&key_a, "gpt", "hello").await, StatusCode::OK);
    narrower.recorded(3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(theirs.events().len(), before, "not sent from where it is no longer allowed");
}

#[test]
fn destinations_in_the_file_need_a_database() {
    let yaml = "exports: {destinations: [{name: a, kind: webhook, webhook: {url: \"https://example.com/\"}}]}";
    let error = Config::from_yaml(yaml, &|_| None).unwrap_err().to_string();
    assert!(error.contains("need a `database`"), "{error}");
}

#[tokio::test]
async fn a_key_or_a_team_left_out_is_exported_nowhere_and_only_an_instance_administrator_says_so() {
    let db = database!();
    let (c, address) = collector().await;
    let g = Gw::start(
        &db.url,
        &format!("exports: {{flush_ms: 20, destinations: [{{name: all, kind: webhook, webhook: {{url: \"{address}/hook\"}}}}]}}"),
    )
    .await;
    let org = g.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team = g.id_of("/admin/v1/teams", json!({"name": "T", "organization_id": org})).await;
    let team_admin = g.person("t@o.test", "admin", "team", &team, &org).await;
    let (quiet, quiet_id) = g.key(json!({"team_id": team})).await;
    let (loud, _) = g.key(json!({})).await;

    let (s, _) = g.send(Method::PUT, &format!("/admin/v1/log_exclusions/key/{quiet_id}"), &team_admin, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not theirs to say");
    let (s, _) = g.send(Method::PUT, &format!("/admin/v1/log_exclusions/key/{}", Uuid::now_v7()), MASTER, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let two = Gw::start(
        &db.url,
        &format!("exports: {{flush_ms: 20, destinations: [{{name: all, kind: webhook, webhook: {{url: \"{address}/hook\"}}}}]}}"),
    )
    .await;
    // Once the other instance has seen a first exclusion it has loaded what there is and is
    // listening, so from then on only being told can bring it the next.
    let (_, probe_id) = g.key(json!({})).await;
    g.ok(Method::PUT, &format!("/admin/v1/log_exclusions/key/{probe_id}"), MASTER, None).await;
    assert!(two.knows_excluded(&probe_id, true).await, "the other instance never saw the first exclusion");
    g.ok(Method::DELETE, &format!("/admin/v1/log_exclusions/key/{probe_id}"), MASTER, None).await;

    g.ok(Method::PUT, &format!("/admin/v1/log_exclusions/key/{quiet_id}"), MASTER, None).await;
    assert_eq!(g.ok(Method::GET, "/admin/v1/log_exclusions", MASTER, None).await["keys"], json!([quiet_id]));
    // The other instance hears of it.
    assert!(two.knows_excluded(&quiet_id, true).await, "the other instance was not told");

    assert_eq!(g.ask(&quiet, "gpt", "hello").await, StatusCode::OK);
    assert_eq!(two.ask(&quiet, "gpt", "hello").await, StatusCode::OK);
    assert_eq!(g.ask(&loud, "gpt", "hello").await, StatusCode::OK);
    g.recorded(3).await;
    wait_for("the other arrives", || c.events().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.events().len(), 1, "the left-out key's requests went nowhere, through either instance");
    // Its key's health says so.
    let health = g.ok(Method::GET, &format!("/admin/v1/keys/{quiet_id}/log_destinations"), MASTER, None).await;
    assert_eq!((health["excluded"].clone(), health["destinations"].clone()), (json!(true), json!([])));

    // Let back in, and then the team left out instead.
    g.ok(Method::DELETE, &format!("/admin/v1/log_exclusions/key/{quiet_id}"), MASTER, None).await;
    g.ok(Method::PUT, &format!("/admin/v1/log_exclusions/team/{team}"), MASTER, None).await;
    assert_eq!(g.ask(&quiet, "gpt", "hello").await, StatusCode::OK);
    g.recorded(4).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(c.events().len(), 1, "its team is left out");
    g.ok(Method::DELETE, &format!("/admin/v1/log_exclusions/team/{team}"), MASTER, None).await;
    assert_eq!(g.ask(&quiet, "gpt", "hello").await, StatusCode::OK);
    wait_for("back in", || c.events().len() == 2).await;
}

#[tokio::test]
async fn a_keys_health_says_where_its_requests_go_and_whether_they_get_there() {
    let db = database!();
    let (good, a) = collector().await;
    let (bad, b) = collector().await;
    *bad.always.lock().unwrap() = Some(axum::http::StatusCode::FORBIDDEN);
    let g = Gw::start(
        &db.url,
        &format!(
            "exports: {{flush_ms: 20, destinations: [{{name: good, kind: webhook, webhook: {{url: \"{a}/hook\"}}}}, {{name: bad, kind: webhook, webhook: {{url: \"{b}/hook\"}}}}]}}"
        ),
    )
    .await;
    let (_, key_id) = g.key(json!({})).await;
    let health = g.ok(Method::GET, &format!("/admin/v1/keys/{key_id}/log_destinations"), MASTER, None).await;
    let names: Vec<&str> =
        health["destinations"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["bad", "good"]);
    let tested = g.ok(Method::POST, &format!("/admin/v1/keys/{key_id}/log_destinations/test"), MASTER, None).await;
    let result =
        |id: &str| tested["tests"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap()["result"].clone();
    assert_eq!(result("file-good")["delivered"], true);
    assert_eq!(result("file-bad")["delivered"], false);
    assert!(result("file-bad")["error"].as_str().unwrap().contains("403"));
    assert!(!result("file-bad")["error"].as_str().unwrap().contains("127.0.0.1"), "no address in what is said");
    assert_eq!(good.tests(), 1);
}

#[tokio::test]
async fn instances_sharing_redis_send_each_request_once_between_them() {
    let db = database!();
    let Ok(redis) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("LV_TEST_REDIS_URL not set; skipping");
        return;
    };
    let (c, address) = collector().await;
    let top = format!(
        "redis: {{url: \"{redis}\", namespace: \"exp{}\"}}\nexports: {{flush_ms: 20, destinations: [{{name: all, kind: webhook, webhook: {{url: \"{address}/hook\"}}}}]}}",
        Uuid::new_v4().simple()
    );
    let one = Gw::start(&db.url, &top).await;
    let two = Gw::start(&db.url, &top).await;
    // Both have joined the stream before anything is sent.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (key, _) = one.key(json!({})).await;
    for i in 0..20 {
        let through = if i % 2 == 0 { &one } else { &two };
        assert_eq!(through.ask(&key, "gpt", "hello").await, StatusCode::OK);
    }
    let recorded = one.recorded(20).await;
    wait_for("all twenty are sent", || c.ids().len() >= 20).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(c.ids(), recorded, "each once, whichever instance recorded or sent it");
}
