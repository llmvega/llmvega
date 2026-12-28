//! Reading back what requests did, and above all who may. Skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

struct Gw {
    base: String,
    client: reqwest::Client,
    _state: Arc<AppState>,
    _mock: MockProvider,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    /// A dollar per prompt token on `pricey`, and nothing on `free`, so totals are easy to state.
    async fn start(db: &TestDb, top: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"{top}}}
model_groups:
  - name: pricey
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: other
    deployments:
      - {{provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "2", output_cost_per_token: "0"}}}}
  - name: cached
    deployments:
      - {{provider: openai, model: mock-cached-3, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", cache_read_input_token_cost: "0.25", output_cost_per_token: "0"}}}}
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
        Self { base, client: reqwest::Client::new(), _state: state, _mock: mock, _shutdown: tx }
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
        (made["key"].as_str().unwrap().to_string(), id(&made))
    }

    /// Four prompt tokens.
    async fn ask(&self, key: &str, model: &str, extra: Value) -> Value {
        let mut body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let (s, v) = self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v
    }

    /// Waits until this many requests are on the record.
    async fn recorded(&self, count: usize) {
        let mut seen = 0;
        for _ in 0..500 {
            seen = self.get("/admin/v1/requests?limit=200", MASTER).await["data"].as_array().unwrap().len();
            if seen >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{seen} requests recorded, wanted {count}");
    }

    async fn usage(&self, key: &str, query: Value) -> Value {
        let mut query = query;
        let today = chrono::Utc::now().date_naive();
        query["from"] = json!(today - chrono::Duration::days(1));
        query["to"] = json!(today + chrono::Duration::days(1));
        let (s, v) = self.call(Method::POST, "/admin/v1/usage:query", key, Some(query)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v
    }

    /// Someone holding `role` over `scope`, and a key that acts as them.
    async fn person(&self, email: &str, org: &str, role: &str, scope: (&str, &str)) -> (String, String) {
        let user = id(&self.make("/admin/v1/users", MASTER, json!({"email": email, "organization_id": org})).await);
        if scope.0 == "team" {
            let path = format!("/admin/v1/teams/{}/members", scope.1);
            let (s, v) = self.call(Method::POST, &path, MASTER, Some(json!({"user_id": user}))).await;
            assert!(s.is_success(), "{v}");
        }
        let binding = json!({"user_id": user, "role": role, "scope_type": scope.0, "scope_id": scope.1});
        self.make("/admin/v1/role_bindings", MASTER, binding).await;
        (self.key(json!({"user_id": user, "scopes": ["admin"]})).await.0, user)
    }

    async fn finished_export(&self, key: &str, id: &str) -> Value {
        for _ in 0..500 {
            let export = self.get(&format!("/admin/v1/exports/{id}"), key).await;
            if export["status"] == "done" || export["status"] == "failed" {
                return export;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the export never finished");
    }

    async fn download(&self, key: &str, id: &str) -> (StatusCode, String, String) {
        let resp = self
            .client
            .get(format!("{}/admin/v1/exports/{id}/download", self.base))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let kind = resp.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        (status, kind, resp.text().await.unwrap())
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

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

/// One row, or panics, as a query over one group should give.
fn total(report: &Value, metric: &str) -> Value {
    let rows = report["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{report}");
    rows[0][metric].clone()
}

#[tokio::test]
async fn totals_add_up_however_they_are_cut() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team_a = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "A", "organization_id": org})).await);
    let team_b = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "B", "organization_id": org})).await);
    let (a, key_a) = g.key(json!({"team_id": team_a})).await;
    let (b, _) = g.key(json!({"team_id": team_b})).await;

    g.ask(&a, "pricey", json!({"user": "alice", "metadata": {"tags": ["x", "y"]}})).await; // $4
    g.ask(&a, "other", json!({"user": "alice"})).await; // $8
    g.ask(&b, "pricey", json!({"metadata": {"tags": ["x"]}})).await; // $4
    g.recorded(3).await;

    let all = g.usage(MASTER, json!({})).await;
    assert_eq!(all["dimension"], "global");
    assert_eq!(total(&all, "spend"), "16");
    assert_eq!(total(&all, "requests"), 3);
    assert_eq!(total(&all, "successes"), 3);
    assert_eq!(total(&all, "failures"), 0);
    assert_eq!(total(&all, "prompt_tokens"), 12);

    let by_model = g.usage(MASTER, json!({"group_by": ["model_group"], "metrics": ["spend"]})).await;
    let rows: Vec<(String, String)> = by_model["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["model_group"].as_str().unwrap().into(), r["spend"].as_str().unwrap().into()))
        .collect();
    assert_eq!(rows, [("other".to_string(), "8".to_string()), ("pricey".to_string(), "8".to_string())]);
    assert_eq!(by_model["data"][0].as_object().unwrap().len(), 2, "only what was asked for");

    let by_team = g.usage(MASTER, json!({"group_by": ["team"], "metrics": ["spend"]})).await;
    let mut rows: Vec<(String, String)> = by_team["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["team"].as_str().unwrap().into(), r["spend"].as_str().unwrap().into()))
        .collect();
    rows.sort();
    let mut expected = vec![(team_a.clone(), "12".to_string()), (team_b.clone(), "4".to_string())];
    expected.sort();
    assert_eq!(rows, expected);

    let one_key = g.usage(MASTER, json!({"filters": {"key": [key_a]}, "metrics": ["requests"]})).await;
    assert_eq!(total(&one_key, "requests"), 2);
    let today = g.usage(MASTER, json!({"group_by": ["day"], "metrics": ["requests"]})).await;
    assert_eq!(total(&today, "day"), json!(chrono::Utc::now().date_naive()));
    let by_provider = g.usage(MASTER, json!({"filters": {"provider": ["openai"]}, "metrics": ["requests"]})).await;
    assert_eq!(total(&by_provider, "requests"), 3);
    assert!(
        g.usage(MASTER, json!({"filters": {"provider": ["elsewhere"]}})).await["data"].as_array().unwrap().is_empty()
    );

    // Tags overlap, so each is its own view, and the view says so.
    let tags = g.usage(MASTER, json!({"group_by": ["tag"], "metrics": ["spend"]})).await;
    assert_eq!(tags["dimension"], "tag");
    let rows: Vec<(&str, &str)> = tags["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["tag"].as_str().unwrap(), r["spend"].as_str().unwrap()))
        .collect();
    assert_eq!(rows, [("x", "8"), ("y", "4")]);
    let alice = g.usage(MASTER, json!({"filters": {"customer": ["alice"]}, "metrics": ["spend"]})).await;
    assert_eq!(total(&alice, "spend"), "12");

    // Nothing asked of it can be written into the query.
    let bad = json!({"from": "2026-01-01", "to": "2026-01-02", "group_by": ["day; DROP TABLE tags"]});
    assert_eq!(
        g.call(Method::POST, "/admin/v1/usage:query", MASTER, Some(bad)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let bad = json!({"from": "2026-01-02", "to": "2026-01-01"});
    assert_eq!(
        g.call(Method::POST, "/admin/v1/usage:query", MASTER, Some(bad)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let bad = json!({"from": "2026-01-01", "to": "2026-01-02", "group_by": ["tag", "customer"]});
    assert_eq!(
        g.call(Method::POST, "/admin/v1/usage:query", MASTER, Some(bad)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn what_caching_saved_is_totalled_in_money() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (a, _) = g.key(json!({})).await;
    // Four prompt tokens, three of them read from the provider's cache at a quarter of the price.
    let answer = g.ask(&a, "cached", json!({})).await;
    assert_eq!(answer["usage"]["prompt_tokens_details"]["cached_tokens"], 3, "{answer}");
    g.ask(&a, "pricey", json!({})).await;
    g.recorded(2).await;

    let all = g.usage(MASTER, json!({"metrics": ["spend", "cache_savings", "cache_read_tokens"]})).await;
    assert_eq!(total(&all, "cache_read_tokens"), 3);
    assert_eq!(total(&all, "spend"), "5.75", "1 + 0.75 for the cached call, 4 for the other");
    assert_eq!(total(&all, "cache_savings"), "2.25", "3 tokens at 0.25 rather than 1");
    let by_model = g.usage(MASTER, json!({"group_by": ["model_group"], "metrics": ["cache_savings"]})).await;
    let rows: Vec<(&str, &str)> = by_model["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["model_group"].as_str().unwrap(), r["cache_savings"].as_str().unwrap()))
        .collect();
    assert_eq!(rows, [("cached", "2.25"), ("pricey", "0")]);

    // The request itself says what its cache read saved.
    let logs = g.get("/admin/v1/requests", MASTER).await;
    let cached = logs["data"].as_array().unwrap().iter().find(|r| r["model_group"] == "cached").unwrap();
    assert_eq!(cached["cost_breakdown"]["cache_saved"], "2.25", "{cached}");
}

#[tokio::test]
async fn people_see_only_the_usage_their_roles_cover() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let sibling = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "S", "organization_id": org})).await);
    let foreign = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "F", "organization_id": other_org})).await);

    let (org_admin, _) = g.person("o@a.test", &org, "admin", ("organization", &org)).await;
    let (viewer, _) = g.person("v@a.test", &org, "viewer", ("team", &team)).await;
    let (foreigner, _) = g.person("f@a.test", &other_org, "viewer", ("team", &foreign)).await;

    // Someone with no role at all, who makes requests of their own.
    let loner = id(&g.make("/admin/v1/users", MASTER, json!({"email": "l@a.test", "organization_id": org})).await);
    let (s, v) =
        g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": loner}))).await;
    assert!(s.is_success(), "{v}");
    let (loner_key, _) = g.key(json!({"user_id": loner, "team_id": team, "scopes": ["admin", "inference"]})).await;

    let (in_team, _) = g.key(json!({"team_id": team})).await;
    let (in_sibling, _) = g.key(json!({"team_id": sibling})).await;
    let (in_foreign, _) = g.key(json!({"team_id": foreign})).await;
    g.ask(&in_team, "pricey", json!({})).await; // $4
    g.ask(&in_sibling, "pricey", json!({})).await; // $4
    g.ask(&in_sibling, "other", json!({})).await; // $8
    g.ask(&in_foreign, "pricey", json!({})).await; // $4
    g.ask(&loner_key, "pricey", json!({})).await; // $4, in the team and theirs
    g.recorded(5).await;

    let spend = |report: Value| {
        report["data"].as_array().unwrap().first().map(|r| r["spend"].as_str().unwrap().to_string()).unwrap_or_default()
    };
    let metrics = json!({"metrics": ["spend"]});
    assert_eq!(spend(g.usage(MASTER, metrics.clone()).await), "24");
    assert_eq!(spend(g.usage(&org_admin, metrics.clone()).await), "20", "the whole organization");
    assert_eq!(spend(g.usage(&viewer, metrics.clone()).await), "8", "the team only");
    assert_eq!(spend(g.usage(&foreigner, metrics.clone()).await), "4", "the other organization only");
    assert_eq!(spend(g.usage(&loner_key, metrics.clone()).await), "4", "their own only");

    // Filtering for someone else's team changes nothing about that.
    let at_sibling = json!({"metrics": ["spend"], "filters": {"team": [sibling]}});
    assert_eq!(spend(g.usage(&viewer, at_sibling.clone()).await), "", "not their team");
    assert_eq!(spend(g.usage(&foreigner, at_sibling.clone()).await), "");
    assert_eq!(spend(g.usage(&loner_key, at_sibling).await), "");
    assert_eq!(spend(g.usage(&org_admin, json!({"metrics": ["spend"], "filters": {"team": [sibling]}})).await), "12");
    // Nor does asking for another view: a person with no role sees only themselves there too.
    let everyone = json!({"metrics": ["spend"], "group_by": ["user"]});
    let rows = g.usage(&loner_key, everyone).await;
    assert_eq!(rows["data"].as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows["data"][0]["user"], loner);
    // Nor does naming someone else.
    let colleague = id(&g.make("/admin/v1/users", MASTER, json!({"email": "c@a.test", "organization_id": org})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": colleague}))).await;
    let (colleague_key, _) = g.key(json!({"user_id": colleague, "team_id": team})).await;
    g.ask(&colleague_key, "pricey", json!({})).await; // $4
    g.recorded(6).await;
    let theirs = json!({"metrics": ["spend"], "filters": {"user": [colleague]}});
    assert_eq!(spend(g.usage(MASTER, theirs.clone()).await), "4");
    assert_eq!(spend(g.usage(&loner_key, theirs).await), "", "not their own");

    // A key can be narrower than its person.
    let person = id(&g.make("/admin/v1/users", MASTER, json!({"email": "n@a.test", "organization_id": org})).await);
    let binding = json!({"user_id": person, "role": "admin", "scope_type": "organization", "scope_id": org});
    g.make("/admin/v1/role_bindings", MASTER, binding).await;
    let (narrow, _) = g.key(json!({"user_id": person, "scopes": ["admin:keys:read"]})).await;
    assert_eq!(spend(g.usage(&narrow, metrics).await), "", "this key does not read usage");
}

#[tokio::test]
async fn the_request_log_can_be_searched_and_paged() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    let (other, _) = g.key(json!({})).await;
    for n in 0..5 {
        g.ask(&key, "pricey", json!({"metadata": {"session_id": "s1", "tags": [format!("t{n}")]}})).await;
    }
    g.ask(&key, "other", json!({"user": "alice"})).await;
    g.ask(&other, "pricey", json!({})).await;
    g.recorded(7).await;

    let ids = |v: &Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|r| r["request_id"].as_str().unwrap().to_string()).collect()
    };
    // Pages meet exactly: nothing lost or repeated.
    let first = g.get("/admin/v1/requests?limit=3", MASTER).await;
    assert_eq!(first["has_more"], true);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = g.get(&format!("/admin/v1/requests?limit=3&cursor={cursor}"), MASTER).await;
    let third_cursor = second["next_cursor"].as_str().unwrap();
    let third = g.get(&format!("/admin/v1/requests?limit=3&cursor={third_cursor}"), MASTER).await;
    assert_eq!(third["has_more"], false);
    let mut seen: Vec<String> = [ids(&first), ids(&second), ids(&third)].concat();
    assert_eq!(seen.len(), 7);
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 7);
    let starts: Vec<&str> =
        first["data"].as_array().unwrap().iter().map(|r| r["started_at"].as_str().unwrap()).collect();
    let mut newest_first = starts.clone();
    newest_first.sort_by(|a, b| b.cmp(a));
    assert_eq!(starts, newest_first);
    let (s, _) = g.call(Method::GET, "/admin/v1/requests?cursor=nonsense", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    let count = |path: String| {
        let g = &g;
        async move { g.get(&path, MASTER).await["data"].as_array().unwrap().len() }
    };
    assert_eq!(count(format!("/admin/v1/requests?key_id={key_id}")).await, 6);
    assert_eq!(count("/admin/v1/requests?session_id=s1".into()).await, 5);
    assert_eq!(count("/admin/v1/requests?end_user=alice".into()).await, 1);
    assert_eq!(count("/admin/v1/requests?model=other".into()).await, 1);
    assert_eq!(count("/admin/v1/requests?tag=t3".into()).await, 1);
    assert_eq!(count("/admin/v1/requests?provider=openai".into()).await, 7);
    assert_eq!(count("/admin/v1/requests?status=error".into()).await, 0);
    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ");
    assert_eq!(count(format!("/admin/v1/requests?from={future}")).await, 0);

    // One at a time.
    let one = ids(&first)[0].clone();
    let row = g.get(&format!("/admin/v1/requests/{one}"), MASTER).await;
    assert_eq!(row["request_id"], one.as_str());
    assert_eq!(row["provider"], "openai");
    let missing = uuid::Uuid::new_v4();
    assert_eq!(
        g.call(Method::GET, &format!("/admin/v1/requests/{missing}"), MASTER, None).await.0,
        StatusCode::NOT_FOUND
    );

    // By session.
    let session = g.get("/admin/v1/sessions/s1", MASTER).await;
    assert_eq!(session["requests"], 5);
    assert_eq!(session["spend"], "20");
    assert_eq!(session["prompt_tokens"], 20);
    assert_eq!(session["failures"], 0);
    assert_eq!(session["models"], json!(["pricey"]));
    assert_eq!(g.call(Method::GET, "/admin/v1/sessions/nobody", MASTER, None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn nobody_reads_another_tenants_requests() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let foreign = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "F", "organization_id": other_org})).await);
    let (viewer, _) = g.person("v@a.test", &org, "viewer", ("team", &team)).await;
    let (in_team, _) = g.key(json!({"team_id": team})).await;
    let (in_foreign, _) = g.key(json!({"team_id": foreign})).await;
    g.ask(&in_team, "pricey", json!({"metadata": {"session_id": "ours"}})).await;
    g.ask(&in_foreign, "pricey", json!({"metadata": {"session_id": "theirs"}})).await;
    g.recorded(2).await;

    let all = g.get("/admin/v1/requests?limit=200", MASTER).await;
    let of_session = |session: &str| {
        all["data"].as_array().unwrap().iter().find(|r| r["session_id"] == session).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let visible = g.get("/admin/v1/requests", &viewer).await;
    let seen: Vec<&str> =
        visible["data"].as_array().unwrap().iter().map(|r| r["session_id"].as_str().unwrap()).collect();
    assert_eq!(seen, ["ours"]);
    // Naming it does not help, and answers as if it did not exist.
    let (s, _) = g.call(Method::GET, &format!("/admin/v1/requests/{}", of_session("theirs")), &viewer, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        g.call(Method::GET, &format!("/admin/v1/requests/{}", of_session("ours")), &viewer, None).await.0,
        StatusCode::OK
    );
    assert_eq!(g.call(Method::GET, "/admin/v1/sessions/theirs", &viewer, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::GET, "/admin/v1/sessions/ours", &viewer, None).await.0, StatusCode::OK);
    let visible = g.get(&format!("/admin/v1/requests?team_id={foreign}"), &viewer).await;
    assert!(visible["data"].as_array().unwrap().is_empty());
}

/// The database lets through whatever any of a person's roles reach. Reports go by the role for reports,
/// so a role over an organization for some other purpose shows them nothing more than their own.
#[tokio::test]
async fn a_role_for_something_else_does_not_open_reports() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    g.make("/admin/v1/roles", MASTER, json!({"id": "key-keeper", "name": "Key keeper", "permissions": ["keys:read"]}))
        .await;
    let (keeper, keeper_id) = g.person("k@a.test", &org, "key-keeper", ("organization", &org)).await;
    let colleague = id(&g.make("/admin/v1/users", MASTER, json!({"email": "c@a.test", "organization_id": org})).await);
    let (own_key, _) =
        g.key(json!({"user_id": keeper_id, "organization_id": org, "scopes": ["admin", "inference"]})).await;
    let (their_key, _) = g.key(json!({"user_id": colleague, "organization_id": org})).await;
    g.ask(&own_key, "pricey", json!({"metadata": {"session_id": "mine"}})).await;
    g.ask(&their_key, "pricey", json!({"metadata": {"session_id": "theirs"}})).await;
    g.recorded(2).await;

    // Usage, cut by person and for that other person by name.
    let rows = g.usage(&keeper, json!({"metrics": ["spend"], "group_by": ["user"]})).await;
    assert_eq!(rows["data"].as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows["data"][0]["user"], keeper_id);
    let theirs = g.usage(&keeper, json!({"metrics": ["spend"], "filters": {"user": [colleague]}})).await;
    assert!(theirs["data"].as_array().unwrap().is_empty(), "{theirs}");

    // The request log, listed and by name.
    let all = g.get("/admin/v1/requests?limit=200", MASTER).await;
    let their_request =
        all["data"].as_array().unwrap().iter().find(|r| r["session_id"] == "theirs").unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
    let visible = g.get("/admin/v1/requests", &keeper).await;
    let seen: Vec<&str> =
        visible["data"].as_array().unwrap().iter().map(|r| r["session_id"].as_str().unwrap()).collect();
    assert_eq!(seen, ["mine"]);
    let path = format!("/admin/v1/requests/{their_request}");
    assert_eq!(g.call(Method::GET, &path, &keeper, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::GET, "/admin/v1/sessions/theirs", &keeper, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::GET, "/admin/v1/sessions/mine", &keeper, None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn tags_can_be_registered_and_show_what_they_spent() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let (org_admin, _) = g.person("o@a.test", &org, "admin", ("organization", &org)).await;
    let (foreigner, _) = g.person("f@a.test", &other_org, "admin", ("organization", &other_org)).await;
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let (viewer, _) = g.person("v@a.test", &org, "viewer", ("team", &team)).await;

    let tag = g
        .make("/admin/v1/tags", &org_admin, json!({"name": "batch", "description": "Nightly", "organization_id": org}))
        .await;
    let tag_id = id(&tag);
    assert_eq!(tag["description"], "Nightly");
    let again = json!({"name": "batch", "organization_id": org});
    assert_eq!(g.call(Method::POST, "/admin/v1/tags", &org_admin, Some(again)).await.0, StatusCode::CONFLICT);
    // Another organization can use the same name, and cannot make one in this one.
    g.make("/admin/v1/tags", &foreigner, json!({"name": "batch", "organization_id": other_org})).await;
    let into_ours = json!({"name": "mine", "organization_id": org});
    assert_eq!(g.call(Method::POST, "/admin/v1/tags", &foreigner, Some(into_ours)).await.0, StatusCode::NOT_FOUND);
    // Only an instance admin can make a shared one.
    let shared = json!({"name": "shared"});
    assert_eq!(g.call(Method::POST, "/admin/v1/tags", &org_admin, Some(shared.clone())).await.0, StatusCode::FORBIDDEN);
    g.make("/admin/v1/tags", MASTER, shared).await;

    let path = format!("/admin/v1/tags/{tag_id}");
    assert_eq!(g.call(Method::GET, &path, &foreigner, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.call(Method::PATCH, &path, &foreigner, Some(json!({"description": "x"}))).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.call(Method::DELETE, &path, &foreigner, None).await.0, StatusCode::NOT_FOUND);
    let names = |v: Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(names(g.get("/admin/v1/tags", &foreigner).await).len(), 2, "theirs and the shared one");
    assert_eq!(names(g.get("/admin/v1/tags", MASTER).await).len(), 3);

    // Spend under it, as far as the caller can see.
    let (in_team, _) = g.key(json!({"team_id": team})).await;
    g.ask(&in_team, "pricey", json!({"metadata": {"tags": ["batch"]}})).await;
    g.recorded(1).await;
    let seen = g.get(&path, &org_admin).await;
    assert_eq!(seen["last_30_days"]["spend"], "4");
    assert_eq!(seen["last_30_days"]["requests"], 1);

    // A viewer of one team does not see an organization's tag.
    assert_eq!(g.call(Method::PATCH, &path, &viewer, Some(json!({"description": "x"}))).await.0, StatusCode::NOT_FOUND);
    // A viewer of the organization reads it and cannot change it.
    let (org_viewer, _) = g.person("ov@a.test", &org, "viewer", ("organization", &org)).await;
    assert_eq!(g.call(Method::GET, &path, &org_viewer, None).await.0, StatusCode::OK);
    assert_eq!(
        g.call(Method::PATCH, &path, &org_viewer, Some(json!({"description": "x"}))).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(g.call(Method::DELETE, &path, &org_viewer, None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.get(&path, &org_admin).await["description"], "Nightly", "unchanged");
    let (s, v) = g.call(Method::PATCH, &path, &org_admin, Some(json!({"description": "Weekly"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["description"], "Weekly");
    assert_eq!(g.call(Method::DELETE, &path, &org_admin, None).await.0, StatusCode::NO_CONTENT);
    // What was recorded under it stays.
    let kept = g.usage(MASTER, json!({"filters": {"tag": ["batch"]}, "metrics": ["requests"]})).await;
    assert_eq!(total(&kept, "requests"), 1);
}

#[tokio::test]
async fn exports_arrive_in_either_format_and_only_for_their_owner() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let sibling = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "S", "organization_id": org})).await);
    let (viewer, _) = g.person("v@a.test", &org, "viewer", ("team", &team)).await;
    let (stranger, _) = g.person("s@a.test", &org, "admin", ("organization", &org)).await;
    let (in_team, _) = g.key(json!({"team_id": team})).await;
    let (in_sibling, _) = g.key(json!({"team_id": sibling})).await;
    g.ask(&in_team, "pricey", json!({"user": "=cmd|' /C calc'!A0"})).await;
    g.ask(&in_team, "other", json!({})).await;
    g.ask(&in_sibling, "pricey", json!({"user": "hidden"})).await;
    g.recorded(3).await;

    let today = chrono::Utc::now().date_naive();
    let usage_query =
        json!({"from": today, "to": today, "group_by": ["model_group"], "metrics": ["spend", "requests"]});
    let export =
        g.make("/admin/v1/exports", &viewer, json!({"kind": "usage", "format": "csv", "query": usage_query})).await;
    let done = g.finished_export(&viewer, &id(&export)).await;
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(done["row_count"], 2);
    let (s, kind, body) = g.download(&viewer, &id(&export)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(kind.starts_with("text/csv"), "{kind}");
    assert_eq!(body, "model_group,spend,requests\r\nother,8,1\r\npricey,4,1\r\n", "the viewer's team only");

    // Someone else, even with a broader role, does not get what this person exported.
    let (s, _, _) = g.download(&stranger, &id(&export)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        g.call(Method::GET, &format!("/admin/v1/exports/{}", id(&export)), &stranger, None).await.0,
        StatusCode::NOT_FOUND
    );

    // The request log, as CSV that a spreadsheet will not run.
    let export = g.make("/admin/v1/exports", &viewer, json!({"kind": "requests", "format": "csv", "query": {}})).await;
    assert_eq!(g.finished_export(&viewer, &id(&export)).await["row_count"], 2);
    let (_, _, body) = g.download(&viewer, &id(&export)).await;
    assert_eq!(body.lines().count(), 3, "{body}");
    assert!(body.starts_with("request_id,started_at"), "{body}");
    assert!(body.contains("'=cmd"), "{body}");
    assert!(!body.contains(",=cmd"), "{body}");
    assert!(!body.contains("hidden"), "another team's request: {body}");

    // As JSON, more than a page of it.
    let (master_key, _) = g.key(json!({})).await;
    for _ in 0..3 {
        g.ask(&master_key, "pricey", json!({})).await;
    }
    g.recorded(6).await;
    let export = g.make("/admin/v1/exports", MASTER, json!({"kind": "requests", "format": "json", "query": {}})).await;
    assert_eq!(g.finished_export(MASTER, &id(&export)).await["row_count"], 6);
    let (_, kind, body) = g.download(MASTER, &id(&export)).await;
    assert!(kind.starts_with("application/json"));
    let rows: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 6);
    assert!(rows[0].get("request_body").is_none(), "bodies are never exported");

    // Mistakes are refused up front.
    for bad in [
        json!({"kind": "usage", "format": "xml", "query": usage_query}),
        json!({"kind": "keys", "format": "csv", "query": {}}),
        json!({"kind": "usage", "format": "csv", "query": {"from": today}}),
        json!({"kind": "usage", "format": "csv", "query": {"from": today, "to": today, "group_by": ["nothing"]}}),
    ] {
        assert_eq!(
            g.call(Method::POST, "/admin/v1/exports", MASTER, Some(bad.clone())).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn an_export_too_large_fails_and_says_so() {
    let db = database!();
    let g = Gw::start(&db, ", export_max_bytes: 200").await;
    let (key, _) = g.key(json!({})).await;
    for _ in 0..3 {
        g.ask(&key, "pricey", json!({})).await;
    }
    g.recorded(3).await;
    let export = g.make("/admin/v1/exports", MASTER, json!({"kind": "requests", "format": "csv", "query": {}})).await;
    let done = g.finished_export(MASTER, &id(&export)).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"].as_str().unwrap().contains("larger"), "{done}");
    let (s, _, body) = g.download(MASTER, &id(&export)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("larger"));
}

#[tokio::test]
async fn exports_given_up_on_are_marked_and_old_ones_removed() {
    let db = database!();
    let store = &db.store;
    let running = store.create_export("usage", "csv", &json!({}), (None, None), 10).await.unwrap();
    let old = store.create_export("usage", "csv", &json!({}), (None, None), 10).await.unwrap();
    let fresh = store.create_export("usage", "csv", &json!({}), (None, None), 10).await.unwrap();
    let mut tx = db.raw.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE exports SET created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(running.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE exports SET created_at = now() - interval '8 days' WHERE id = $1")
        .bind(old.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    store.tidy_exports().await.unwrap();
    let after = store.get_export(running.id).await.unwrap();
    assert_eq!(after.status, "failed");
    assert!(after.error.unwrap().contains("stopped"));
    assert!(store.get_export(old.id).await.is_err());
    assert_eq!(store.get_export(fresh.id).await.unwrap().status, "pending");
    // Too many running at once are refused.
    let owner = (None, Some(uuid::Uuid::new_v4()));
    for _ in 0..2 {
        store.create_export("usage", "csv", &json!({}), owner, 2).await.unwrap();
    }
    assert!(store.create_export("usage", "csv", &json!({}), owner, 2).await.is_err());
}

#[tokio::test]
async fn the_database_itself_keeps_reports_within_their_tenant() {
    let db = database!();
    let store = db.store.clone();
    let a = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let org = store.create_org(&a, "O", vec![], json!({})).await.unwrap();
    let tag = store.create_tag(&a, "t", None, json!({}), Some(org.id)).await.unwrap();
    let owner = uuid::Uuid::now_v7();
    let export = store.create_export("usage", "csv", &json!({}), (Some(owner), None), 3).await.unwrap();

    let count = |table: &'static str, row: uuid::Uuid, settings: Vec<(&'static str, String)>| {
        let pool = db.store.pool().clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            for (name, value) in settings {
                sqlx::query("SELECT set_config($1, $2, true)").bind(name).bind(value).execute(&mut *tx).await.unwrap();
            }
            let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE id = $1"))
                .bind(row)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            n
        }
    };
    let someone = || uuid::Uuid::new_v4().to_string();
    assert_eq!(count("tags", tag.id, vec![]).await, 0, "no scope, no rows");
    assert_eq!(count("tags", tag.id, vec![("lv.scope_orgs", someone())]).await, 0);
    assert_eq!(count("tags", tag.id, vec![("lv.scope_orgs", org.id.to_string())]).await, 1);
    assert_eq!(count("exports", export.id, vec![]).await, 0, "no scope, no rows");
    assert_eq!(count("exports", export.id, vec![("lv.scope_user", someone())]).await, 0);
    assert_eq!(
        count("exports", export.id, vec![("lv.scope_orgs", org.id.to_string())]).await,
        0,
        "a tenant does not reach it"
    );
    assert_eq!(count("exports", export.id, vec![("lv.scope_user", owner.to_string())]).await, 1);
}

#[tokio::test]
async fn bodies_are_kept_only_when_asked_and_shown_only_to_those_allowed() {
    let db = database!();
    // Off by default.
    let g = Gw::start(&db, "").await;
    let (key, _) = g.key(json!({})).await;
    g.ask(&key, "pricey", json!({})).await;
    g.recorded(1).await;
    let one = g.get("/admin/v1/requests", MASTER).await["data"][0]["request_id"].as_str().unwrap().to_string();
    let row = g.get(&format!("/admin/v1/requests/{one}"), MASTER).await;
    assert!(row["request_body"].is_null() && row["response_body"].is_null(), "{row}");
    drop(g);

    let db = database!();
    let g = Gw::start(&db, ", store_bodies: true, body_max_bytes: 2000, redact_fields: [\"ssn\"]").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let (org_admin, _) = g.person("o@a.test", &org, "admin", ("organization", &org)).await;
    let (viewer, _) = g.person("v@a.test", &org, "viewer", ("team", &team)).await;
    let (key, _) = g.key(json!({"team_id": team})).await;
    g.ask(&key, "pricey", json!({"metadata": {"api_key": "sk-should-not-be-kept", "ssn": "123", "note": "kept"}}))
        .await;
    g.recorded(1).await;
    let one = g.get("/admin/v1/requests", MASTER).await["data"][0]["request_id"].as_str().unwrap().to_string();
    let path = format!("/admin/v1/requests/{one}");

    let row = g.get(&path, &org_admin).await;
    assert_eq!(row["request_body"]["messages"][0]["content"], "one two three four");
    assert_eq!(row["request_body"]["metadata"]["api_key"], "[redacted]", "{row}");
    assert_eq!(row["request_body"]["metadata"]["ssn"], "[redacted]", "a field named in the configuration");
    assert_eq!(row["request_body"]["metadata"]["note"], "kept");
    assert!(row["response_body"]["choices"][0]["message"]["content"].is_string(), "{row}");
    assert!(row["response_body"]["usage"]["prompt_tokens"].is_number(), "token counts are not secrets: {row}");

    // Seeing that a request happened is one permission. Seeing what was said is another.
    let row = g.get(&path, &viewer).await;
    assert!(row.get("request_body").is_none() && row.get("response_body").is_none(), "{row}");
    assert!(!row.to_string().contains("one two three four"));
    let listed = g.get("/admin/v1/requests", MASTER).await;
    assert!(listed["data"][0].get("request_body").is_none(), "never in lists");

    // Cut short past the limit, saying so.
    let long = "word ".repeat(1000);
    let body =
        json!({"model": "pricey", "messages": [{"role": "user", "content": long}], "metadata": {"session_id": "long"}});
    let (s, v) = g.call(Method::POST, "/v1/chat/completions", &key, Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    g.recorded(2).await;
    let list = g.get("/admin/v1/requests?session_id=long", MASTER).await;
    let row = g.get(&format!("/admin/v1/requests/{}", list["data"][0]["request_id"].as_str().unwrap()), MASTER).await;
    assert_eq!(row["request_body"]["truncated"], true, "{row}");
    assert!(row["request_body"]["bytes"].as_u64().unwrap() > 5000);
    assert!(row["request_body"]["preview"].as_str().unwrap().len() <= 2000);

    // A stream is kept as its events.
    let body = json!({"model": "pricey", "stream": true, "messages": [{"role": "user", "content": "hello"}], "metadata": {"session_id": "streamed"}});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.text().await.unwrap();
    g.recorded(3).await;
    let list = g.get("/admin/v1/requests?session_id=streamed", MASTER).await;
    let row = g.get(&format!("/admin/v1/requests/{}", list["data"][0]["request_id"].as_str().unwrap()), MASTER).await;
    assert_eq!(row["request_body"]["messages"][0]["content"], "hello");
    assert!(!row["response_body"]["events"].as_array().unwrap().is_empty(), "{row}");
    assert_eq!(row["response_body"]["truncated"], false);

    // A failure is kept too: that is when it is most wanted.
    let bad = json!({"model": "nothing-of-this-name", "messages": [{"role": "user", "content": "hi"}], "metadata": {"session_id": "failed"}});
    let (s, _) = g.call(Method::POST, "/v1/chat/completions", &key, Some(bad)).await;
    assert!(s.is_client_error());
    g.recorded(4).await;
    let list = g.get("/admin/v1/requests?session_id=failed", MASTER).await;
    let row = g.get(&format!("/admin/v1/requests/{}", list["data"][0]["request_id"].as_str().unwrap()), MASTER).await;
    assert_eq!(row["status"], "error");
    assert!(row["response_body"]["error"].is_object(), "{row}");

    // What was said can be searched, ignoring case, by those who may read it.
    let from = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let search = |text: &str| format!("/admin/v1/requests?from={from}&body_contains={text}");
    let sessions = |v: &Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|r| r["session_id"].as_str().unwrap_or("").to_string()).collect()
    };
    assert_eq!(sessions(&g.get(&search("HeLLo"), MASTER).await), ["streamed"]);
    assert_eq!(sessions(&g.get(&search("hello"), &org_admin).await), ["streamed"]);
    assert_eq!(g.get(&search("Echo: one two"), MASTER).await["data"].as_array().unwrap().len(), 1, "the answer too");
    // Not by someone who may only see that requests happened, nor for what was never kept.
    assert!(g.get(&search("hello"), &viewer).await["data"].as_array().unwrap().is_empty());
    assert!(g.get(&search("sk-should-not"), MASTER).await["data"].as_array().unwrap().is_empty(), "redacted");
    assert!(g.get(&search("%25%25%25"), MASTER).await["data"].as_array().unwrap().is_empty(), "taken literally");
    // Bounded, so a search never reads the whole log.
    for bad in [
        "/admin/v1/requests?body_contains=hello".to_string(),
        format!("/admin/v1/requests?from={from}&body_contains=he"),
        "/admin/v1/requests?from=2020-01-01T00:00:00Z&body_contains=hello".to_string(),
    ] {
        let (s, v) = g.call(Method::GET, &bad, MASTER, None).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }
}

#[tokio::test]
async fn logging_only_guardrails_mask_what_is_kept_and_nothing_else() {
    let db = database!();
    let g = Gw::start(&db, ", store_bodies: true").await;
    let guard = json!({"name": "log-mail", "kind": "builtin", "phases": ["logging_only"],
        "builtin": {"pii": {"entities": ["email"], "action": "block"}}});
    g.make("/admin/v1/guardrails", MASTER, guard).await;
    let (s, v) = g
        .call(
            Method::POST,
            "/admin/v1/guardrails",
            MASTER,
            Some(json!({"name": "hook", "url": "https://h.example/x", "phases": ["logging_only"]})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "built-in only: {v}");

    // The request is not refused, though the guardrail says block: it only looks at what is kept.
    let (key, _) = g.key(json!({})).await;
    let body = json!({"model": "pricey", "messages": [{"role": "user", "content": "write to ann@corp.example"}], "metadata": {"session_id": "mail"}});
    let (s, v) = g.call(Method::POST, "/v1/chat/completions", &key, Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    g.recorded(1).await;
    let list = g.get("/admin/v1/requests?session_id=mail", MASTER).await;
    let row = g.get(&format!("/admin/v1/requests/{}", list["data"][0]["request_id"].as_str().unwrap()), MASTER).await;
    assert_eq!(row["request_body"]["messages"][0]["content"], "write to [EMAIL]", "{row}");
    assert!(!row.to_string().contains("ann@corp.example"), "{row}");
}

#[tokio::test]
async fn a_key_or_a_team_can_keep_bodies_or_keep_them_out() {
    let db = database!();
    // The instance keeps nothing.
    let g = Gw::start(&db, ", redact_fields: [\"ssn\"]").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let keeps = id(&g
        .make("/admin/v1/teams", MASTER, json!({"name": "K", "organization_id": org, "store_bodies": "on"}))
        .await);
    let quiet = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "Q", "organization_id": org})).await);
    let team = g.get(&format!("/admin/v1/teams/{keeps}"), MASTER).await;
    assert_eq!(team["store_bodies"], "on", "{team}");

    let (in_keeping, _) = g.key(json!({"team_id": keeps})).await;
    let (opted_out, _) = g.key(json!({"team_id": keeps, "store_bodies": "off"})).await;
    let (on_its_own, _) = g.key(json!({"store_bodies": "on"})).await;
    let (plain, _) = g.key(json!({"team_id": quiet})).await;
    let session = |s: &str| json!({"metadata": {"session_id": s, "ssn": "123"}});
    g.ask(&in_keeping, "pricey", session("team-on")).await;
    g.ask(&opted_out, "pricey", session("key-off")).await;
    g.ask(&on_its_own, "pricey", session("key-on")).await;
    g.ask(&plain, "pricey", session("plain")).await;
    g.recorded(4).await;
    let body_of = |s: &'static str| {
        let g = &g;
        async move {
            let list = g.get(&format!("/admin/v1/requests?session_id={s}"), MASTER).await;
            let one = list["data"][0]["request_id"].as_str().unwrap().to_string();
            g.get(&format!("/admin/v1/requests/{one}"), MASTER).await["request_body"].clone()
        }
    };
    let kept = body_of("team-on").await;
    assert_eq!(kept["messages"][0]["content"], "one two three four", "{kept}");
    assert_eq!(kept["metadata"]["ssn"], "[redacted]", "kept the way the configuration says: {kept}");
    assert!(body_of("key-off").await.is_null(), "off on the key wins over on for the team");
    assert!(body_of("key-on").await.is_object());
    assert!(body_of("plain").await.is_null(), "the instance's default");

    // A request can still ask to be left out.
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&on_its_own)
        .header("x-llmvega-no-log", "true")
        .json(&json!({"model": "pricey", "messages": [{"role": "user", "content": "hi"}], "metadata": {"session_id": "asked"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    g.recorded(5).await;
    assert!(body_of("asked").await.is_null());

    // Off on the team wins over on for the key.
    let (wants, wants_id) = g.key(json!({"team_id": quiet, "store_bodies": "on"})).await;
    let (s, v) =
        g.call(Method::PATCH, &format!("/admin/v1/teams/{quiet}"), MASTER, Some(json!({"store_bodies": "off"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    g.ask(&wants, "pricey", session("team-off")).await;
    g.recorded(6).await;
    assert!(body_of("team-off").await.is_null());

    // A key's owner may turn keeping off, but not on; it applies only to teams and keys.
    let (owner, user) = g.person("own@a.test", &org, "viewer", ("team", &quiet)).await;
    let (_, own_id) = g.key(json!({"team_id": quiet, "user_id": user})).await;
    let path = format!("/admin/v1/keys/{own_id}");
    let (s, v) = g.call(Method::PATCH, &path, &owner, Some(json!({"store_bodies": "off"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["store_bodies"], "off");
    let (s, _) = g.call(Method::PATCH, &path, &owner, Some(json!({"store_bodies": "on"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g
        .call(Method::PATCH, &format!("/admin/v1/keys/{wants_id}"), MASTER, Some(json!({"store_bodies": "always"})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a value that is not one of the three");
    let (s, v) = g
        .call(Method::PATCH, &format!("/admin/v1/organizations/{org}"), MASTER, Some(json!({"store_bodies": "on"})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("teams and keys only"), "{v}");
}

/// What one end user, key, person or organization sent can be erased, with what was said, by those
/// allowed to, within what they reach; and the erasure is on the audit log.
#[tokio::test]
async fn a_customers_requests_are_erased_within_the_erasers_reach() {
    let db = database!();
    let g = Gw::start(&db, ", store_bodies: true").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let foreign = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "F", "organization_id": other_org})).await);
    let (admin, _) = g.person("adm@a.test", &org, "admin", ("organization", &org)).await;
    let (viewer, _) = g.person("view@a.test", &org, "viewer", ("organization", &org)).await;
    let (ours, _) = g.key(json!({"team_id": team})).await;
    let (theirs, theirs_id) = g.key(json!({"team_id": foreign})).await;
    g.ask(&ours, "pricey", json!({"user": "alice"})).await;
    g.ask(&ours, "pricey", json!({"user": "alice"})).await;
    g.ask(&ours, "pricey", json!({"user": "bob"})).await;
    g.ask(&theirs, "pricey", json!({"user": "alice"})).await;
    g.recorded(4).await;
    let gw = &g;
    let erase = |key: String, body: Value| async move {
        gw.call(Method::POST, "/admin/v1/requests:erase", &key, Some(body)).await
    };

    // Naming nobody, or holding no grant to delete, erases nothing.
    let (s, v) = erase(admin.clone(), json!({})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let (s, v) = erase(viewer.clone(), json!({"end_user": "alice"})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // An organization's admin erases alice there, and not in the other organization.
    let (s, gone) = erase(admin.clone(), json!({"end_user": "alice"})).await;
    assert_eq!(s, StatusCode::OK, "{gone}");
    assert_eq!(gone["request_logs"], 2, "{gone}");
    assert!(gone["daily_totals"].as_i64().unwrap() >= 1, "{gone}");
    let left = g.get("/admin/v1/requests?limit=200", MASTER).await;
    let mut who: Vec<(String, String)> = left["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["end_user"].as_str().unwrap().to_string(), r["team_id"].as_str().unwrap().to_string()))
        .collect();
    who.sort();
    let mut want = vec![("alice".to_string(), foreign.clone()), ("bob".to_string(), team.clone())];
    want.sort();
    assert_eq!(who, want);
    let alice = g.usage(MASTER, json!({"filters": {"customer": ["alice"]}, "metrics": ["requests"]})).await;
    assert_eq!(total(&alice, "requests"), json!(1), "the other organization's totals stay: {alice}");

    // The instance's owner erases a key's requests anywhere; it is recorded who did it, and what went.
    let (s, gone) = erase(MASTER.to_string(), json!({"key_id": theirs_id})).await;
    assert_eq!(s, StatusCode::OK, "{gone}");
    assert_eq!(gone["request_logs"], 1, "{gone}");
    let audit = g.get("/admin/v1/audit?action=requests.erase", MASTER).await;
    let entries = audit["data"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{audit}");
    assert!(entries.iter().any(|e| e["object_id"] == format!("key:{theirs_id}")), "{audit}");
    assert_eq!(g.get("/admin/v1/requests?limit=200", MASTER).await["data"].as_array().unwrap().len(), 1);
}
