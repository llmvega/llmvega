//! Alerts by email and webhook, and FOCUS cost files, from the outside: rules are set up by instance administrators
//! only; outages, failure spikes, slow and hanging requests, failing log destinations, budget
//! crossings and the daily report reach the rules that want them, once between instances, and
//! what is over is said to be over; costs come out in FOCUS 1.4 columns, a caller seeing only what
//! is theirs, and the daily file is written once. Mail goes to a fake SMTP server run here. Tests
//! needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, body::Bytes, extract::State, routing::post};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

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
// A mail server
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Inbox {
    messages: Arc<Mutex<Vec<String>>>,
    /// While set, every message is refused.
    refusing: Arc<std::sync::atomic::AtomicBool>,
}

impl Inbox {
    async fn start() -> (Self, u16) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let inbox = Inbox::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = inbox.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let server = server.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"220 test ESMTP\r\n").await.unwrap();
                    let (mut in_data, mut message) = (false, String::new());
                    while let Ok(Some(line)) = lines.next_line().await {
                        if in_data {
                            if line == "." {
                                in_data = false;
                                if server.refusing.load(std::sync::atomic::Ordering::SeqCst) {
                                    message.clear();
                                    write.write_all(b"554 refused\r\n").await.unwrap();
                                } else {
                                    server.messages.lock().unwrap().push(std::mem::take(&mut message));
                                    write.write_all(b"250 ok\r\n").await.unwrap();
                                }
                            } else {
                                message.push_str(&line);
                                message.push('\n');
                            }
                        } else if line.to_uppercase().starts_with("DATA") {
                            in_data = true;
                            write.write_all(b"354 go\r\n").await.unwrap();
                        } else if line.to_uppercase().starts_with("QUIT") {
                            write.write_all(b"221 bye\r\n").await.unwrap();
                            break;
                        } else {
                            write.write_all(b"250 ok\r\n").await.unwrap();
                        }
                    }
                });
            }
        });
        (inbox, port)
    }

    /// Each message's subject, with folded header lines put back together.
    fn subjects(&self) -> Vec<String> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .map(|m| {
                let unfolded = m.replace("\n ", " ").replace("\n\t", " ");
                unfolded.lines().find_map(|l| l.strip_prefix("Subject: ")).map(str::to_string).unwrap_or_default()
            })
            .collect()
    }

    fn with(&self, words: &str) -> Vec<String> {
        self.subjects().into_iter().filter(|s| s.contains(words)).collect()
    }

    /// The whole of each message whose subject has `words`, folded lines put back together.
    fn bodies_with(&self, words: &str) -> Vec<String> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.replace("=\n", "").replace("\n ", " "))
            .filter(|m| m.contains(words))
            .collect()
    }

    async fn wait_for(&self, words: &str, count: usize) -> Vec<String> {
        for _ in 0..600 {
            if self.with(words).len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.with(words)
    }
}

// ---------------------------------------------------------------------------------------------
// A collector that refuses everything, for a failing log destination
// ---------------------------------------------------------------------------------------------

async fn refuse(State(_): State<()>, _: Bytes) -> axum::http::StatusCode {
    axum::http::StatusCode::BAD_REQUEST
}

async fn refusing_collector() -> String {
    let app = Router::new().route("/hook", post(refuse)).with_state(());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

/// Takes posts and keeps them, by path.
#[derive(Clone, Default)]
struct Hooks(Arc<Mutex<Vec<(String, Value)>>>);

impl Hooks {
    async fn start() -> (Self, String) {
        async fn take(State(hooks): State<Hooks>, uri: axum::http::Uri, body: Bytes) -> axum::http::StatusCode {
            let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
            hooks.0.lock().unwrap().push((uri.path().to_string(), body));
            axum::http::StatusCode::OK
        }
        let hooks = Hooks::default();
        let app = Router::new().route("/{*path}", post(take)).with_state(hooks.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (hooks, address)
    }

    fn at(&self, path: &str) -> Vec<Value> {
        self.0.lock().unwrap().iter().filter(|(p, _)| p == path).map(|(_, b)| b.clone()).collect()
    }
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

/// Looks every second, reports what is down at once, and counts failures and slowness over short
/// windows. Rules are given by each test.
const WATCH: &str = "check_every_secs: 1, down_for_secs: 0, hanging_after_secs: 1, daily_report_hour_utc: 23, \
    failure_spike: {window_secs: 3, min_requests: 3, error_rate: 0.5}, \
    slow_requests: {window_secs: 60, threshold_ms: 1000, min_count: 2}";

impl Gw {
    /// `mail` is the SMTP port, or `None` for a gateway that cannot send mail.
    async fn start(url: &str, mail: Option<u16>, top: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let email = match mail {
            Some(port) => format!(
                "server: {{public_url: \"https://gw.test\"}}\nemail: {{host: 127.0.0.1, port: {port}, tls: none, from: \"LLMVega <lv@gw.test>\"}}"
            ),
            None => String::new(),
        };
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
{email}
{top}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001", output_cost_per_token: "0.002"}}}}
  - name: pricey
    deployments:
      - {{id: pricey-1, provider: openai, model: mock-p, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "1"}}}}
  - name: flaky
    deployments:
      - {{id: flaky-1, provider: openai, model: m-flaky-4, api_base: "{oa}", api_key: mock-key, order: 1}}
      - {{id: steady-1, provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key, order: 2}}
  - name: failing
    deployments:
      - {{id: failing-1, provider: openai, model: m-fail-500, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{id: slow-1, provider: openai, model: m-slow-1200, api_base: "{oa}", api_key: mock-key}}
  - name: hang
    deployments:
      - {{id: hang-1, provider: openai, model: m-slow-3000, api_base: "{oa}", api_key: mock-key}}
  - name: shaky
    deployments:
      - {{id: shaky-a, provider: openai, model: m-flaky-3-a, api_base: "{oa}", api_key: mock-key, order: 1}}
      - {{id: shaky-b, provider: openai, model: m-flaky-3-b, api_base: "{oa}", api_key: mock-key, order: 2}}
  - name: rejecting
    deployments:
      - {{id: rejecting-1, provider: openai, model: m-fail-400, api_base: "{oa}", api_key: mock-key}}
  - name: drip
    deployments:
      - {{id: drip-1, provider: openai, model: m-drip-400, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 1, allowed_fails: 1, cooldown_secs: 1, max_cooldown_secs: 2}}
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

    async fn ask(&self, key: &str, model: &str) -> StatusCode {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hello there"}]});
        self.send(Method::POST, "/v1/chat/completions", key, Some(body)).await.0
    }

    /// A streamed answer, read to its end.
    async fn ask_streaming(&self, key: &str, model: &str) -> StatusCode {
        let body = json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "one two three"}]});
        let response = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        response.text().await.unwrap();
        status
    }

    async fn key(&self, body: Value) -> (String, String) {
        let v = self.ok(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await;
        (v["key"].as_str().unwrap().to_string(), v["id"].as_str().unwrap().to_string())
    }

    async fn id_of(&self, path: &str, body: Value) -> String {
        self.ok(Method::POST, path, MASTER, Some(body)).await["id"].as_str().unwrap().to_string()
    }

    async fn rule(&self, name: &str, kinds: &[&str]) -> String {
        let body =
            json!({"name": name, "emails": [format!("{name}@ops.test")], "kinds": kinds, "repeat_after_mins": 60});
        self.ok(Method::POST, "/admin/v1/alert_rules", MASTER, Some(body)).await["id"].as_str().unwrap().to_string()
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
        let mut binding = json!({"user_id": user, "role": role, "scope_type": scope_type, "scope_id": scope_id});
        if scope_type == "instance" {
            binding.as_object_mut().unwrap().remove("scope_id");
        }
        self.ok(Method::POST, "/admin/v1/role_bindings", MASTER, Some(binding)).await;
        self.key(json!({"user_id": user, "scopes": ["admin"]})).await.0
    }

    /// The request ids on the record.
    async fn recorded(&self, count: usize) {
        for _ in 0..400 {
            let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", MASTER, None).await;
            if v["data"].as_array().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fewer than {count} requests recorded");
    }
}

fn watch(rules: &str) -> String {
    format!("alerts: {{{WATCH}{rules}}}")
}

async fn as_system(db: &TestDb, sql: &str) {
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query(sql).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

/// Yesterday's usage, as the rollups would have it.
async fn yesterday_spent(db: &TestDb, team: Option<&str>, spend: &str) -> chrono::NaiveDate {
    let day = chrono::Utc::now().date_naive() - chrono::Duration::days(1);
    let team = team.unwrap_or("00000000-0000-0000-0000-000000000000");
    as_system(
        db,
        &format!(
            "INSERT INTO usage_daily (day, dimension_type, dimension_id, api_key_id, team_id, project_id, organization_id, \
                 model_group, deployment_id, provider, call_type, prompt_tokens, completion_tokens, spend, requests, successes, failures) \
             VALUES ('{day}', 'global', '', '00000000-0000-0000-0000-000000000000', '{team}', '00000000-0000-0000-0000-000000000000', \
                 '00000000-0000-0000-0000-000000000000', 'gpt', 'gpt-1', 'openai', 'chat', 1000, 500, {spend}, 40, 38, 2)"
        ),
    )
    .await;
    day
}

// ---------------------------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn rules_are_set_up_by_instance_administrators_and_checked() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [deployment_down]}]"),
    )
    .await;
    let org = g.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team = g.id_of("/admin/v1/teams", json!({"name": "T", "organization_id": org})).await;
    let org_admin = g.person("o@o.test", "admin", "organization", &org, &org).await;
    let viewer = g.person("v@o.test", "viewer", "instance", &Uuid::nil().to_string(), &org).await;
    let _ = team;

    // Instance administrators only.
    let body = json!({"name": "team-ops", "emails": ["t@o.test"]});
    let (s, _) = g.send(Method::POST, "/admin/v1/alert_rules", &org_admin, Some(body.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g.send(Method::GET, "/admin/v1/alert_rules", &org_admin, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g.send(Method::POST, "/admin/v1/alert_rules", &viewer, Some(body.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer reads but does not write");
    g.ok(Method::GET, "/admin/v1/alert_rules", &viewer, None).await;

    // Checked.
    for (bad, why) in [
        (json!({"name": "x", "emails": []}), "emails"),
        (json!({"name": "x", "emails": ["not an address"]}), "not an email address"),
        (json!({"name": "x", "emails": ["a@b.test"], "kinds": ["everything"]}), "not a kind"),
        (json!({"name": "x y", "emails": ["a@b.test"]}), "name"),
        (json!({"name": "x", "emails": ["a@b.test"], "repeat_after_mins": 0}), "repeat_after_mins"),
        (json!({"name": "oncall", "emails": ["a@b.test"]}), "configuration file"),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/alert_rules", MASTER, Some(bad.clone())).await;
        assert!(s == StatusCode::UNPROCESSABLE_ENTITY || s == StatusCode::CONFLICT, "{bad}: {s} {v}");
        assert!(v.to_string().contains(why), "{bad}: {v}");
    }

    let id = g.rule("finance", &["daily_report", "budget_exhausted"]).await;
    let (s, _) = g
        .send(Method::POST, "/admin/v1/alert_rules", MASTER, Some(json!({"name": "finance", "emails": ["a@b.test"]})))
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "names are unique");
    let listed = g.ok(Method::GET, "/admin/v1/alert_rules", MASTER, None).await;
    let names: Vec<(&str, &str)> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["name"].as_str().unwrap(), r["source"].as_str().unwrap()))
        .collect();
    assert_eq!(names, vec![("oncall", "file"), ("finance", "api")]);
    let (s, _) = g.send(Method::PUT, "/admin/v1/alert_rules/file-oncall", MASTER, Some(body.clone())).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "changed in the file");
    let changed = g
        .ok(
            Method::PUT,
            &format!("/admin/v1/alert_rules/{id}"),
            MASTER,
            Some(json!({"name": "finance", "emails": ["cfo@ops.test", "fin@ops.test"], "kinds": ["daily_report"]})),
        )
        .await;
    assert_eq!(changed["kinds"], json!(["daily_report"]));

    // A test reaches every address, and is not an alert.
    let tested = g.ok(Method::POST, &format!("/admin/v1/alert_rules/{id}/test"), MASTER, None).await;
    assert_eq!(tested["results"].as_array().unwrap().len(), 2);
    assert!(tested["results"].as_array().unwrap().iter().all(|r| r["sent"] == true));
    assert_eq!(inbox.wait_for("Test alert", 2).await.len(), 2);
    let history = g.ok(Method::GET, "/admin/v1/alerts", MASTER, None).await;
    assert_eq!(history["data"], json!([]));
    let (s, _) = g.send(Method::GET, "/admin/v1/alerts?kind=nonsense", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Changes are audited, and removing forgets.
    let audit = g.ok(Method::GET, &format!("/admin/v1/audit?object_id={id}"), MASTER, None).await;
    let actions: Vec<&str> = audit["data"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
    assert!(actions.contains(&"alert_rules.create") && actions.contains(&"alert_rules.update"), "{audit}");
    g.ok(Method::DELETE, &format!("/admin/v1/alert_rules/{id}"), MASTER, None).await;
    let (s, _) = g.send(Method::GET, &format!("/admin/v1/alert_rules/{id}"), MASTER, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Without mail, there is nothing to send with.
    let quiet = Gw::start(&db.url, None, "").await;
    let (s, v) = quiet.send(Method::POST, "/admin/v1/alert_rules", MASTER, Some(body)).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v.to_string().contains("email is not configured"));
    let config = Config::from_yaml(
        "database: {url: \"postgres://x\"}\nalerts: {rules: [{name: a, emails: [\"a@b.test\"]}]}\nmodel_groups: []\n",
        &|_| None,
    );
    assert!(config.unwrap_err().to_string().contains("alerts.rules need `email`"));
}

// ---------------------------------------------------------------------------------------------
// What is watched
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_deployment_out_of_rotation_is_reported_once_between_instances_and_its_return_too() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    // With routing state in Redis, both instances see the same breaker; without, only the one
    // taking the requests does.
    let redis = std::env::var("LV_TEST_REDIS_URL")
        .map(|url| format!("redis: {{url: \"{url}\", namespace: \"al{}\"}}\n", Uuid::new_v4().simple()))
        .unwrap_or_default();
    let top = format!(
        "{redis}{}",
        watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [deployment_down, model_group_down]}]")
    );
    let g = Gw::start(&db.url, Some(port), &top).await;
    let other = Gw::start(&db.url, Some(port), &top).await;
    let (key, _) = g.key(json!({})).await;
    // flaky-1 fails its first four calls, then works; steady-1 answers meanwhile.
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "flaky").await, StatusCode::OK);
    }
    let down = inbox.wait_for("Deployment flaky-1 of flaky is out of rotation", 1).await;
    assert_eq!(down.len(), 1, "{:?}", inbox.subjects());
    // Its cooldown ends, a probe fails, the next works: it is back.
    for _ in 0..80 {
        if !inbox.with("Resolved: Deployment flaky-1").is_empty() {
            break;
        }
        assert_eq!(g.ask(&key, "flaky").await, StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(inbox.with("Resolved: Deployment flaky-1").len(), 1, "{:?}", inbox.subjects());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let subjects = inbox.subjects();
    assert_eq!(subjects.len(), 2, "once each between the two instances: {subjects:?}");
    assert!(inbox.with("Model group").is_empty(), "steady-1 kept the group up");
    let history = g.ok(Method::GET, "/admin/v1/alerts?kind=deployment_down", MASTER, None).await;
    let resolved: Vec<bool> =
        history["data"].as_array().unwrap().iter().map(|n| n["resolved"].as_bool().unwrap()).collect();
    assert_eq!(resolved, vec![true, false], "newest first");
    drop(other);
}

#[tokio::test]
async fn a_model_group_with_no_deployment_left_is_reported_and_its_return_too() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [model_group_down]}]"),
    )
    .await;
    let (key, _) = g.key(json!({})).await;
    // Both deployments fail their first three calls, then work.
    for _ in 0..80 {
        if !inbox.with("Model group shaky has no deployment in rotation").is_empty() {
            break;
        }
        g.ask(&key, "shaky").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(inbox.with("Model group shaky has no deployment in rotation").len(), 1, "{:?}", inbox.subjects());
    for _ in 0..120 {
        if !inbox.with("Resolved: Model group shaky").is_empty() {
            break;
        }
        g.ask(&key, "shaky").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(inbox.with("Resolved: Model group shaky").len(), 1, "{:?}", inbox.subjects());
    assert!(inbox.with("Model group flaky").is_empty() && inbox.with("Model group gpt").is_empty());
}

#[tokio::test]
async fn an_outage_shorter_than_down_for_secs_is_not_reported() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [deployment_down]}]")
            .replace("down_for_secs: 0", "down_for_secs: 30"),
    )
    .await;
    let (key, _) = g.key(json!({})).await;
    // flaky-1 goes out of rotation and comes back within a few seconds.
    for _ in 0..40 {
        assert_eq!(g.ask(&key, "flaky").await, StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(inbox.subjects().is_empty(), "{:?}", inbox.subjects());
}

#[tokio::test]
async fn a_failure_spike_is_reported_once_and_said_to_be_over() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let top = watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [failure_spike]}]");
    let g = Gw::start(&db.url, Some(port), &top).await;
    let other = Gw::start(&db.url, Some(port), &top).await;
    let (key, _) = g.key(json!({})).await;
    // Answers a provider refused as the caller's fault are not failures of the gateway.
    for _ in 0..4 {
        assert_eq!(g.ask(&key, "rejecting").await.as_u16() / 100, 4);
    }
    // One failure is fewer requests than say anything.
    assert!(g.ask(&key, "failing").await.is_server_error());
    g.recorded(5).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(inbox.subjects().is_empty(), "{:?}", inbox.subjects());
    for _ in 0..3 {
        assert!(g.ask(&key, "failing").await.is_server_error());
    }
    g.recorded(8).await;
    let spike = inbox.wait_for("Requests to failing are failing", 1).await;
    assert_eq!(spike.len(), 1, "{:?}", inbox.subjects());
    // Its window passes with no more failures.
    let over = inbox.wait_for("Resolved: Requests to failing are failing", 1).await;
    assert_eq!(over.len(), 1, "{:?}", inbox.subjects());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(inbox.subjects().len(), 2, "{:?}", inbox.subjects());
    // The first failure may have left the three-second window by then; all that remain failed.
    let bodies = inbox.bodies_with("Requests to failing");
    assert!(bodies.iter().any(|b| b.contains("(100%, alerting from 50%)")), "{bodies:?}");
    drop(other);
}

#[tokio::test]
async fn slow_and_hanging_requests_are_reported() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &watch(", rules: [{name: perf, emails: [\"perf@ops.test\"], kinds: [slow_requests, hanging_requests]}]"),
    )
    .await;
    let (key, _) = g.key(json!({})).await;
    // Two answers that each take over a second.
    let (a, b) = tokio::join!(g.ask(&key, "slow"), g.ask(&key, "slow"));
    assert_eq!((a, b), (StatusCode::OK, StatusCode::OK));
    // Quick ones are not slow, and nor is a stream that starts at once and goes on for a while.
    for _ in 0..2 {
        assert_eq!(g.ask(&key, "gpt").await, StatusCode::OK);
        assert_eq!(g.ask_streaming(&key, "drip").await, StatusCode::OK);
    }
    g.recorded(6).await;
    assert_eq!(inbox.wait_for("Requests to slow are slow", 1).await.len(), 1, "{:?}", inbox.subjects());
    assert!(inbox.with("gpt").is_empty() && inbox.with("drip").is_empty(), "{:?}", inbox.subjects());
    // One with no answer for over a second, while it waits. The slow ones above take 1.2 s, so a
    // look in their last 0.2 s rightly finds them unanswered too: only this model's are counted.
    let about_hang =
        || inbox.bodies_with("model hang").into_iter().filter(|b| b.contains("request has had no answer")).count();
    let waiting = g.ask(&key, "hang");
    let seen = async {
        for _ in 0..600 {
            if about_hang() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let (status, ()) = tokio::join!(waiting, seen);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(about_hang(), 1, "{:?}", inbox.subjects());
    let hanging = inbox.with("request has had no answer");
    assert!(hanging.iter().all(|s| s.contains("chat")), "{hanging:?}");
    // Once answered it is no longer waiting, so nothing more is said of it.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(about_hang(), 1, "{:?}", inbox.subjects());
}

#[tokio::test]
async fn a_log_destination_giving_batches_up_is_reported() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let address = refusing_collector().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &format!(
            "exports: {{flush_ms: 20, destinations: [{{name: siem, kind: webhook, webhook: {{url: \"{address}/hook\"}}}}]}}\n{}",
            watch(", rules: [{name: oncall, emails: [\"oncall@ops.test\"], kinds: [export_failing]}]")
        ),
    )
    .await;
    let (key, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "gpt").await, StatusCode::OK);
    let failing = inbox.wait_for("Request logs are not reaching siem", 1).await;
    assert_eq!(failing.len(), 1, "{:?}", inbox.subjects());
    assert!(inbox.bodies_with("not reaching siem").iter().any(|b| b.contains("400")), "the last error is given");
    // More given up on within the rule's repeat time says nothing new.
    assert_eq!(g.ask(&key, "gpt").await, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(inbox.subjects().len(), 1, "{:?}", inbox.subjects());
}

#[tokio::test]
async fn budget_crossings_reach_only_the_rules_that_want_them() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let g = Gw::start(
        &db.url,
        Some(port),
        &watch(
            ", rules: [{name: finance, emails: [\"fin@ops.test\"], kinds: [budget_exhausted]}, \
             {name: oncall, emails: [\"oncall@ops.test\"], kinds: [deployment_down]}]",
        ),
    )
    .await;
    let (key, key_id) = g.key(json!({})).await;
    let budget = g.id_of("/admin/v1/budgets", json!({"name": "b", "max_budget": "12", "soft_budget": "3"})).await;
    g.ok(
        Method::POST,
        &format!("/admin/v1/budgets/{budget}/assignments"),
        MASTER,
        Some(json!({"entity_type": "key", "entity_id": key_id})),
    )
    .await;
    // Each call costs $5 (two words in, three out, at $1 a token): $5, $10, then $15 is past $12.
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "pricey").await, StatusCode::OK);
    }
    let used_up = inbox.wait_for("has been used up", 1).await;
    assert_eq!(used_up.len(), 1, "{:?}", inbox.subjects());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let all = inbox.messages.lock().unwrap().clone();
    assert_eq!(all.len(), 1, "the soft limit was crossed too, but nobody asked: {:?}", inbox.subjects());
    assert!(all[0].contains("fin@ops.test") && !all[0].contains("oncall@ops.test"));
}

#[tokio::test]
async fn the_daily_report_goes_out_once_between_instances_and_is_retried_if_mail_fails() {
    let db = database!();
    let (inbox, port) = Inbox::start().await;
    let team = TeamOf::create(&db).await;
    let day = yesterday_spent(&db, Some(&team.0), "12.5").await;
    let top = watch(", rules: [{name: finance, emails: [\"fin@ops.test\"], kinds: [daily_report]}]")
        .replace("daily_report_hour_utc: 23", "daily_report_hour_utc: 0");
    // The first attempt finds the mail server refusing.
    inbox.refusing.store(true, std::sync::atomic::Ordering::SeqCst);
    let g = Gw::start(&db.url, Some(port), &top).await;
    let other = Gw::start(&db.url, Some(port), &top).await;
    // Wait for the refused attempt to be recorded; a busy machine can take a while to make it.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let failed = g.ok(Method::GET, "/admin/v1/alerts?kind=daily_report", MASTER, None).await;
        if failed["data"].as_array().unwrap().iter().any(|n| n["status"] == "failed") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no failed attempt recorded: {failed}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(inbox.subjects().is_empty());
    inbox.refusing.store(false, std::sync::atomic::Ordering::SeqCst);
    let sent = inbox.wait_for(&format!("Daily report for {day}"), 1).await;
    assert_eq!(sent.len(), 1, "{:?}", inbox.subjects());
    assert!(sent[0].contains("$12.50") && sent[0].contains("40 requests"), "{}", sent[0]);
    let body = inbox.bodies_with("Daily report").pop().unwrap();
    assert!(body.contains("Top teams by spend") && body.contains("Reporting"), "{body}");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(inbox.subjects().len(), 1, "once between the instances: {:?}", inbox.subjects());
    drop(other);
}

/// A team named `Reporting`, made directly.
struct TeamOf(String);

impl TeamOf {
    async fn create(db: &TestDb) -> Self {
        let id = Uuid::now_v7();
        as_system(db, &format!("INSERT INTO teams (id, name) VALUES ('{id}', 'Reporting')")).await;
        Self(id.to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// FOCUS
// ---------------------------------------------------------------------------------------------

/// Rows of a CSV, as column name to cell, for the simple cells written here.
fn rows_of(csv: &str) -> Vec<std::collections::HashMap<String, String>> {
    let mut lines = csv.lines();
    let head: Vec<String> = lines.next().unwrap().split(',').map(str::to_string).collect();
    lines
        .map(|line| {
            // Cells with commas or quotes are quoted; the Tags cell is the only one here.
            let mut cells = Vec::new();
            let (mut cell, mut quoted, mut chars) = (String::new(), false, line.chars().peekable());
            while let Some(c) = chars.next() {
                match c {
                    '"' if quoted && chars.peek() == Some(&'"') => {
                        cell.push('"');
                        chars.next();
                    }
                    '"' => quoted = !quoted,
                    ',' if !quoted => cells.push(std::mem::take(&mut cell)),
                    _ => cell.push(c),
                }
            }
            cells.push(cell);
            head.iter().cloned().zip(cells).collect()
        })
        .collect()
}

async fn export_focus(g: &Gw, key: &str, from: &str, to: &str) -> String {
    let created = g
        .ok(
            Method::POST,
            "/admin/v1/exports",
            key,
            Some(json!({"kind": "focus", "format": "csv", "query": {"from": from, "to": to}})),
        )
        .await;
    let id = created["id"].as_str().unwrap();
    for _ in 0..200 {
        let export = g.ok(Method::GET, &format!("/admin/v1/exports/{id}"), key, None).await;
        if export["status"] == "done" {
            break;
        }
        assert_ne!(export["status"], "failed", "{export}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let response =
        g.client.get(format!("{}/admin/v1/exports/{id}/download", g.base)).bearer_auth(key).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/csv"));
    response.text().await.unwrap()
}

#[tokio::test]
async fn costs_come_out_in_focus_columns_showing_each_caller_only_theirs() {
    let db = database!();
    let g = Gw::start(&db.url, None, "").await;
    let org = g.id_of("/admin/v1/organizations", json!({"name": "Acme"})).await;
    let team_a = g.id_of("/admin/v1/teams", json!({"name": "Search", "organization_id": org})).await;
    let team_b = g.id_of("/admin/v1/teams", json!({"name": "Ads", "organization_id": org})).await;
    let (key_a, key_a_id) = g.key(json!({"team_id": team_a, "name": "search-ci"})).await;
    let (key_b, _) = g.key(json!({"team_id": team_b})).await;
    for _ in 0..2 {
        assert_eq!(g.ask(&key_a, "gpt").await, StatusCode::OK);
    }
    assert_eq!(g.ask(&key_b, "gpt").await, StatusCode::OK);
    g.recorded(3).await;
    let today = chrono::Utc::now().date_naive().to_string();

    let all = export_focus(&g, MASTER, &today, &today).await;
    assert!(all.starts_with("BilledCost,BillingAccountId,BillingAccountName,BillingAccountType,BillingCurrency,"));
    let rows = rows_of(&all);
    assert_eq!(rows.len(), 2, "{all}");
    let search = rows.iter().find(|r| r["SubAccountName"] == "Search").unwrap();
    assert_eq!(search["BillingAccountId"], org);
    assert_eq!(search["BillingAccountName"], "Acme");
    assert_eq!(search["SubAccountId"], team_a);
    assert_eq!(search["SubAccountType"], "Team");
    assert_eq!(search["x_ApiKeyId"], key_a_id);
    assert_eq!(search["x_ApiKeyName"], "search-ci");
    assert_eq!(search["x_Requests"], "2");
    assert_eq!(search["SkuId"], "mock-a");
    assert_eq!(search["ChargePeriodStart"], format!("{today}T00:00:00Z"));
    assert_eq!(search["PricingUnit"], "Tokens");
    assert_eq!(search["BilledCost"], search["EffectiveCost"]);
    let cost: f64 = search["BilledCost"].parse().unwrap();
    assert!(cost > 0.0, "{search:?}");
    // The same spend as the usage report gives.
    let usage = g
        .ok(
            Method::POST,
            "/admin/v1/usage:query",
            MASTER,
            Some(json!({"from": today, "to": today, "group_by": ["team"], "metrics": ["spend"], "filters": {"team": [team_a]}})),
        )
        .await;
    let spend: f64 = usage["data"][0]["spend"]
        .as_str()
        .map_or_else(|| usage["data"][0]["spend"].as_f64().unwrap(), |s| s.parse().unwrap());
    assert!((spend - cost).abs() < 1e-9, "{usage} against {cost}");

    // A team's administrator gets their team's rows only.
    // A team's administrator gets their team's rows only, even when another role of theirs lets
    // them see more of the organization for other purposes.
    g.ok(
        Method::POST,
        "/admin/v1/roles",
        MASTER,
        Some(json!({"id": "key-reader", "name": "Key reader", "permissions": ["keys:read"]})),
    )
    .await;
    let user = g.id_of("/admin/v1/users", json!({"email": "a@acme.test", "organization_id": org})).await;
    g.ok(Method::POST, &format!("/admin/v1/teams/{team_a}/members"), MASTER, Some(json!({"user_id": user}))).await;
    for (role, scope_type, scope_id) in [("admin", "team", &team_a), ("key-reader", "organization", &org)] {
        let binding = json!({"user_id": user, "role": role, "scope_type": scope_type, "scope_id": scope_id});
        g.ok(Method::POST, "/admin/v1/role_bindings", MASTER, Some(binding)).await;
    }
    let admin_a = g.key(json!({"user_id": user, "scopes": ["admin"]})).await.0;
    let theirs = rows_of(&export_focus(&g, &admin_a, &today, &today).await);
    assert_eq!(theirs.len(), 1, "{theirs:?}");
    assert_eq!(theirs[0]["SubAccountName"], "Search");

    // Only CSV, and only a month at a time.
    for (query, format) in [
        (json!({"from": today, "to": today}), "json"),
        (json!({"from": "2026-01-01", "to": "2026-03-01"}), "csv"),
        (json!({"from": today, "to": "2020-01-01"}), "csv"),
        (json!({"from": today}), "csv"),
    ] {
        let (s, v) = g
            .send(
                Method::POST,
                "/admin/v1/exports",
                MASTER,
                Some(json!({"kind": "focus", "format": format, "query": query})),
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{query} {format}: {v}");
    }
}

#[tokio::test]
async fn the_daily_focus_file_is_written_once_between_instances() {
    let (Ok(endpoint), Ok(account), Ok(key)) = (
        std::env::var("LV_TEST_AZURE_ENDPOINT"),
        std::env::var("LV_TEST_AZURE_ACCOUNT"),
        std::env::var("LV_TEST_AZURE_KEY"),
    ) else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let db = database!();
    let day = yesterday_spent(&db, None, "3.25").await;
    let container = format!("focus{}", Uuid::new_v4().simple());
    let target = lv_cache::AzureTarget {
        account: account.clone(),
        container: container.clone(),
        endpoint: Some(endpoint.clone()),
        auth: lv_cache::AzureAuth::SharedKey(key.clone()),
        prefix: "costs".into(),
    };
    lv_cache::azure_create_container(&target).await.unwrap();
    let top = format!(
        "focus: {{hour_utc: 0, azure: {{account: \"{account}\", container: \"{container}\", access_key: \"{key}\", endpoint: \"{endpoint}\", prefix: costs}}}}"
    );
    let g = Gw::start(&db.url, None, &top).await;
    let other = Gw::start(&db.url, None, &top).await;
    let mut done = false;
    for _ in 0..200 {
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let claims: Vec<(bool,)> = sqlx::query_as("SELECT done FROM scheduled_runs WHERE job = 'focus' AND day = $1")
            .bind(day)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        if claims == vec![(true,)] {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(done, "yesterday's file was written and marked so");
    // One object, in the month's folder under the prefix, and nothing anywhere else.
    let month = lv_cache::AzureTarget { prefix: format!("costs/focus/{}", day.format("%Y/%m")), ..target.clone() };
    let in_month = lv_cache::azure_cache(&month, u64::MAX, Duration::from_secs(3600)).unwrap();
    assert_eq!(in_month.delete_prefix("").await.unwrap(), 1);
    let everywhere = lv_cache::azure_cache(&target, u64::MAX, Duration::from_secs(3600)).unwrap();
    assert_eq!(everywhere.delete_prefix("").await.unwrap(), 0, "nothing else");
    drop((g, other));
}

#[tokio::test]
async fn alerts_are_posted_to_webhooks_in_each_ones_format_and_their_addresses_stay_hidden() {
    let db = database!();
    let (hooks, address) = Hooks::start().await;
    // No email at all: a rule may have only webhooks.
    let g = Gw::start(
        &db.url,
        None,
        &watch(&format!(
            ", rules: [{{name: chat, webhooks: [{{url: \"{address}/slack/T0/B0/secret\", format: slack}}], kinds: [model_group_down]}}]"
        )),
    )
    .await;
    let (key, _) = g.key(json!({})).await;
    for _ in 0..80 {
        if !hooks.at("/slack/T0/B0/secret").is_empty() {
            break;
        }
        g.ask(&key, "shaky").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let posted = hooks.at("/slack/T0/B0/secret");
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(
        posted[0]["text"].as_str().unwrap().contains("Model group shaky has no deployment in rotation"),
        "{posted:?}"
    );

    // Rules kept in the database: each format, the address sealed and never shown.
    let body = json!({"name": "hooks", "kinds": ["daily_report"], "webhooks": [
        {"url": format!("{address}/json/secret-path")},
        {"url": format!("{address}/teams/secret-path"), "format": "teams"},
        {"url": format!("{address}/discord/secret-path"), "format": "discord"},
    ]});
    let made = g.ok(Method::POST, "/admin/v1/alert_rules", MASTER, Some(body)).await;
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["webhooks"][1], json!({"format": "teams", "host": "127.0.0.1"}));
    let listed = g.ok(Method::GET, "/admin/v1/alert_rules", MASTER, None).await;
    assert!(!listed.to_string().contains("secret"), "{listed}");
    let audit = g.ok(Method::GET, &format!("/admin/v1/audit?object_id={id}"), MASTER, None).await;
    assert!(!audit.to_string().contains("secret-path"), "{audit}");
    let (sealed,): (Vec<u8>,) = {
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        sqlx::query_as("SELECT webhooks FROM alert_rules WHERE name = 'hooks'").fetch_one(&mut *tx).await.unwrap()
    };
    assert!(!String::from_utf8_lossy(&sealed).contains("secret-path"), "kept sealed");

    // Replaced without them, they stay; a test reaches each.
    g.ok(Method::PUT, &format!("/admin/v1/alert_rules/{id}"), MASTER, Some(json!({"name": "hooks", "kinds": []})))
        .await;
    let tested = g.ok(Method::POST, &format!("/admin/v1/alert_rules/{id}/test"), MASTER, None).await;
    assert_eq!(tested["results"].as_array().unwrap().len(), 3, "{tested}");
    assert!(tested["results"].as_array().unwrap().iter().all(|r| r["sent"] == true), "{tested}");
    assert!(hooks.at("/json/secret-path")[0]["subject"].as_str().unwrap().contains("Test alert"));
    assert_eq!(hooks.at("/json/secret-path")[0]["resolved"], false);
    assert!(hooks.at("/teams/secret-path")[0]["text"].as_str().unwrap().contains("Test alert"));
    assert!(hooks.at("/discord/secret-path")[0]["content"].as_str().unwrap().contains("Test alert"));

    // Checked: an address the gateway would send in the clear, a rule with nowhere to go, and
    // addresses when there is no email.
    for (bad, why) in [
        (json!({"name": "x", "webhooks": [{"url": "http://hooks.example.com/x"}]}), "https"),
        (json!({"name": "x", "webhooks": [{"url": "https://hooks.example.com/x", "format": "pager"}]}), "pager"),
        (json!({"name": "x"}), "emails"),
        (json!({"name": "x", "emails": ["a@b.test"]}), "email is not configured"),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/alert_rules", MASTER, Some(bad.clone())).await;
        assert!(s.is_client_error(), "{bad}: {s} {v}");
        assert!(v.to_string().contains(why), "{bad}: {v}");
    }
}
