//! Budgets end to end: gateway, PostgreSQL, the usage pipeline and spend counters, in memory and in
//! Redis. Skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use rust_decimal::Decimal;
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

struct Gw {
    base: String,
    client: reqwest::Client,
    store: lv_store::Store,
    state: Arc<AppState>,
    _mock: MockProvider,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    /// Every request costs a dollar per prompt token here, so amounts are easy to reason about. "pricey"
    /// is `one two three four`: four dollars. `cheap` costs nothing per token and a cent per request.
    async fn start(db: &TestDb, top: &str, background: bool) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
{top}
model_groups:
  - name: pricey
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: other
    deployments:
      - {{provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: cheap
    deployments:
      - {{provider: openai, model: mock-c, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_request: "0.01"}}}}
  - name: slow
    deployments:
      - {{provider: openai, model: mock-slow-200, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: both
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
      - {{provider: groq, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: solo
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: backup
    deployments:
      - {{provider: groq, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
routing: {{retry_backoff_ms: 1, num_retries: 0, fallbacks: {{solo: [backup]}}}}
"#,
            url = db.url,
            wal = wal.display(),
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
        if background {
            lv_gateway::spawn_background_tasks(&state, &cfg);
        }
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
        Self { base, client: reqwest::Client::new(), store: db.store.clone(), state, _mock: mock, _shutdown: tx }
    }

    /// As if a management change had just been announced.
    fn state_clear(&self) {
        lv_gateway::forget_cached_limits(&self.state);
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

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.call(Method::POST, path, key, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    /// A four-token request.
    async fn ask(&self, key: &str, model: &str) -> (StatusCode, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    async fn ask_as(&self, key: &str, extra: Value) -> (StatusCode, Value) {
        let mut body = json!({"model": "pricey", "messages": [{"role": "user", "content": "one two three four"}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    /// A budget applied to something, answering the assignment.
    async fn budget(&self, terms: Value, assign: Value) -> Value {
        let mut terms = terms;
        terms["name"] = json!(format!("b-{}", uuid::Uuid::new_v4().simple()));
        let budget = self.make("/admin/v1/budgets", MASTER, terms).await;
        self.make(&format!("/admin/v1/budgets/{}/assignments", id(&budget)), MASTER, assign).await
    }

    async fn key(&self, body: Value) -> (String, String) {
        let made = self.make("/admin/v1/keys", MASTER, body).await;
        (made["key"].as_str().unwrap().to_string(), id(&made))
    }

    /// The record's spend, waiting for the pipeline.
    async fn recorded(&self, assignment: &str, expected: &str) -> Decimal {
        let want: Decimal = expected.parse().unwrap();
        let mut got = Decimal::ZERO;
        // Recording runs after the response, so it can lag well behind on a busy machine.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            let mut tx = self.store.pool().begin().await.unwrap();
            sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
            got = sqlx::query_scalar("SELECT spend FROM budget_assignments WHERE id = $1::uuid")
                .bind(assignment)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            if got == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        got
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

#[tokio::test]
async fn a_used_up_budget_refuses_requests_and_says_why() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let (key, key_id) = g.key(json!({})).await;
    let assignment = g
        .budget(json!({"max_budget": "10", "duration": "1mo"}), json!({"entity_type": "key", "entity_id": key_id}))
        .await;
    assert!(assignment["reset_at"].is_string());

    // $4, $8, $12: the third is let through because it could not be known in advance, and is the last.
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    }
    let (s, refused) = g.ask(&key, "pricey").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["error"]["code"], "budget_exceeded");
    assert!(refused["error"]["message"].as_str().unwrap().contains("resets at"), "{refused}");
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key)
        .json(&json!({"model": "pricey", "messages": [{"role": "user", "content": "x"}]}))
        .send()
        .await
        .unwrap();
    assert!(resp.headers().contains_key("retry-after"));
    // The record agrees, exactly once, and refused requests cost nothing.
    assert_eq!(g.recorded(&id(&assignment), "12").await, Decimal::from(12));

    // Starting over lets it through.
    let path = format!("/admin/v1/budget_assignments/{}/reset", id(&assignment));
    let (s, reset) = g.call(Method::POST, &path, MASTER, None).await;
    assert_eq!((s, reset["spend"].as_str()), (StatusCode::OK, Some("0")), "{reset}");
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
}

#[tokio::test]
async fn budgets_apply_at_every_level() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let project = id(&g.make("/admin/v1/projects", MASTER, json!({"name": "P", "team_id": team})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test", "organization_id": org})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user}))).await;
    let terms = json!({"max_budget": "1"});

    for (entity_type, entity_id, expect_code) in [
        ("team", team.clone(), true),
        ("project", project.clone(), true),
        ("organization", org.clone(), true),
        ("user", user.clone(), true),
        ("team_member", format!("{team}:{user}"), true),
        ("organization_member", format!("{org}:{user}"), true),
    ] {
        let (key, _) = g.key(json!({"project_id": project, "user_id": user})).await;
        let made = g.budget(terms.clone(), json!({"entity_type": entity_type, "entity_id": entity_id})).await;
        assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK, "{entity_type}: first");
        let (s, v) = g.ask(&key, "pricey").await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{entity_type}: {v}");
        assert!(expect_code && v["error"]["code"] == "budget_exceeded");
        // Taken away again, so the next level can be seen alone.
        g.call(Method::DELETE, &format!("/admin/v1/budget_assignments/{}", id(&made)), MASTER, None).await;
        assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK, "{entity_type}: lifted");
    }

    // An end user, named by its organization: the same name elsewhere is someone else.
    let customer = json!({"entity_type": "customer", "entity_id": "c1", "organization_id": org});
    g.budget(terms.clone(), customer).await;
    let (in_org, _) = g.key(json!({"organization_id": org})).await;
    let (elsewhere, _) = g.key(json!({})).await;
    let as_c1 = json!({"user": "c1"});
    assert_eq!(g.ask_as(&in_org, as_c1.clone()).await.0, StatusCode::OK);
    assert_eq!(g.ask_as(&in_org, as_c1.clone()).await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask_as(&in_org, json!({"user": "c2"})).await.0, StatusCode::OK);
    assert_eq!(g.ask_as(&elsewhere, as_c1).await.0, StatusCode::OK);

    // A tag, from the body or a header.
    g.budget(terms.clone(), json!({"entity_type": "tag", "entity_id": "ci"})).await;
    let tagged = json!({"metadata": {"tags": ["ci", "x"]}});
    assert_eq!(g.ask_as(&elsewhere, tagged.clone()).await.0, StatusCode::OK);
    assert_eq!(g.ask_as(&elsewhere, tagged).await.0, StatusCode::TOO_MANY_REQUESTS);
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&elsewhere)
        .header("x-llmvega-tags", "ci")
        .json(&json!({"model": "pricey", "messages": [{"role": "user", "content": "x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask(&elsewhere, "pricey").await.0, StatusCode::OK, "without the tag");
}

#[tokio::test]
async fn limits_can_be_per_model_with_a_cheaper_way_out() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let (key, key_id) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "1"}), json!({"entity_type": "key", "entity_id": key_id, "model": "pricey"})).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask(&key, "other").await.0, StatusCode::OK, "only that model");

    // With a fallback, requests carry on elsewhere instead of being refused.
    let (key, key_id) = g.key(json!({})).await;
    g.budget(
        json!({"max_budget": "1"}),
        json!({"entity_type": "key", "entity_id": key_id, "model": "pricey", "fallback_model": "cheap"}),
    )
    .await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key)
        .json(&json!({"model": "pricey", "messages": [{"role": "user", "content": "x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-llmvega-model-group"], "cheap");

    // Not to somewhere the key may not go.
    let (limited, limited_id) = g.key(json!({"models": ["pricey"]})).await;
    let on_limited =
        json!({"entity_type": "key", "entity_id": limited_id, "model": "pricey", "fallback_model": "cheap"});
    g.budget(json!({"max_budget": "1"}), on_limited).await;
    assert_eq!(g.ask(&limited, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&limited, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    // Nor around a limit on the fallback itself.
    let (both, both_id) = g.key(json!({})).await;
    g.budget(
        json!({"max_budget": "1"}),
        json!({"entity_type": "key", "entity_id": both_id, "fallback_model": "cheap"}),
    )
    .await;
    assert_eq!(g.ask(&both, "pricey").await.0, StatusCode::OK);
    assert_eq!(
        g.ask(&both, "pricey").await.0,
        StatusCode::TOO_MANY_REQUESTS,
        "an all-model budget covers the fallback too"
    );
}

#[tokio::test]
async fn temporary_increases_help_until_they_expire() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let budget = g.make("/admin/v1/budgets", MASTER, json!({"name": "b", "max_budget": "1"})).await;
    let (key, key_id) = g.key(json!({})).await;
    g.make(
        &format!("/admin/v1/budgets/{}/assignments", id(&budget)),
        MASTER,
        json!({"entity_type": "key", "entity_id": key_id}),
    )
    .await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);

    let path = format!("/admin/v1/budgets/{}", id(&budget));
    let (s, _) = g.call(Method::PATCH, &path, MASTER, Some(json!({"temp_increase": "100"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "it must say when it ends");
    let (s, v) = g
        .call(Method::PATCH, &path, MASTER, Some(json!({"temp_increase": "100", "temp_increase_expires_in": "1h"})))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);

    // Past its time it stops counting, with no one having to do anything.
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE budgets SET temp_increase_expires_at = now() - interval '1 second'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    g.state.engine.set_price_overrides(Default::default());
    let (s, _) = g.call(Method::PATCH, &path, MASTER, Some(json!({"name": "renamed"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn windows_reset_on_schedule() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let (key, key_id) = g.key(json!({})).await;
    let assignment = g
        .budget(json!({"max_budget": "1", "duration": "1d"}), json!({"entity_type": "key", "entity_id": key_id}))
        .await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.recorded(&id(&assignment), "4").await, Decimal::from(4));

    // Not due: nothing changes.
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);

    // Due: a new window, with nothing spent and the next reset ahead.
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE budget_assignments SET reset_at = now() - interval '1 second'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    let (_, list) = g
        .call(
            Method::GET,
            &format!("/admin/v1/budgets/{}/assignments", assignment["budget_id"].as_str().unwrap()),
            MASTER,
            None,
        )
        .await;
    let next: chrono::DateTime<chrono::Utc> = list["data"][0]["reset_at"].as_str().unwrap().parse().unwrap();
    assert!(next > chrono::Utc::now());
    let (_, audit) = g.call(Method::GET, "/admin/v1/audit?object_type=budget_assignment", MASTER, None).await;
    assert!(audit.to_string().contains("budgets.reset"), "{audit}");
}

#[tokio::test]
async fn sessions_can_have_budgets_of_their_own() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let (key, key_id) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "1", "per_session": true}), json!({"entity_type": "key", "entity_id": key_id})).await;
    let session = |s: &str| json!({"metadata": {"session_id": s}});
    assert_eq!(g.ask_as(&key, session("a")).await.0, StatusCode::OK);
    assert_eq!(g.ask_as(&key, session("a")).await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask_as(&key, session("b")).await.0, StatusCode::OK, "another session has its own");
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK, "no session named: nothing to hold it to");
}

#[tokio::test]
async fn provider_budgets_count_what_providers_are_paid() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let assignment =
        g.budget(json!({"soft_budget": "1"}), json!({"entity_type": "provider", "entity_id": "openai"})).await;
    let (key, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.recorded(&id(&assignment), "4").await, Decimal::from(4));
}

#[tokio::test]
async fn soft_limits_and_refusal_status_are_configurable() {
    let db = database!();
    let g = Gw::start(&db, "budgets: {exceeded_status: 402}\n", false).await;
    let (key, key_id) = g.key(json!({})).await;
    // A soft limit alone blocks nothing.
    let (free, free_id) = g.key(json!({})).await;
    g.budget(json!({"soft_budget": "1"}), json!({"entity_type": "key", "entity_id": free_id})).await;
    for _ in 0..3 {
        assert_eq!(g.ask(&free, "pricey").await.0, StatusCode::OK);
    }
    g.budget(json!({"max_budget": "1"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::PAYMENT_REQUIRED);
}

#[tokio::test]
async fn near_the_limit_requests_are_held_back() {
    let db = database!();
    let g = Gw::start(&db, "budgets: {throttle_from: \"0.5\", throttle_max_ms: 2000}\n", false).await;
    let (key, key_id) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "100"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    // The fastest of several, since any one of them can be slowed by whatever else this machine is doing.
    let mut fastest = Duration::MAX;
    for _ in 0..12 {
        let started = std::time::Instant::now();
        assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
        fastest = fastest.min(started.elapsed());
    }
    assert!(fastest < Duration::from_millis(500), "plenty left, at under half: {fastest:?}");
    for _ in 0..8 {
        assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    }
    // $80 of $100, so 60% of the way from half to the limit: at least 1.2 seconds, on any machine.
    let started = std::time::Instant::now();
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert!(started.elapsed() >= Duration::from_millis(1200), "$80 of $100 spent: {:?}", started.elapsed());
}

/// Two instances, with counters in Redis: what one spends, the other refuses on.
#[tokio::test]
async fn instances_share_spend_through_redis() {
    let db = database!();
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        return;
    };
    let top = format!("redis: {{url: \"{url}\", namespace: t{}}}\n", uuid::Uuid::new_v4().simple());
    let first = Gw::start(&db, &top, false).await;
    let second = Gw::start(&db, &top, false).await;
    let (key, key_id) = first.key(json!({})).await;
    first.budget(json!({"max_budget": "5"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    assert_eq!(first.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(second.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(first.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
}

/// Concurrent requests can overshoot, because a cost is known only at the end. It must be no worse
/// than the requests already running.
#[tokio::test]
async fn racing_requests_overshoot_only_by_what_was_running() {
    let db = database!();
    let g = Arc::new(Gw::start(&db, "", true).await);
    let (key, key_id) = g.key(json!({})).await;
    let assignment = g.budget(json!({"max_budget": "20"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    const CONCURRENT: usize = 8;
    let mut tasks = vec![];
    for _ in 0..40 {
        let (g, key) = (g.clone(), key.clone());
        tasks.push(tokio::spawn(async move { g.ask(&key, "slow").await.0 }));
        if tasks.len() % CONCURRENT == 0 {
            for task in tasks.drain(..) {
                let _ = task.await.unwrap();
            }
        }
    }
    for task in tasks {
        let _ = task.await.unwrap();
    }
    // Waves of eight at $4 each, and a wave starts only below $20. The record is exact, so it settles
    // on a multiple of $4 no higher than $19.99 plus one wave.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let spent = g.recorded(&id(&assignment), "32").await;
    assert!(spent >= Decimal::from(20), "{spent}");
    assert!(spent <= Decimal::from(52), "{spent}");
    assert!((spent % Decimal::from(4)).is_zero(), "{spent}");
}

#[tokio::test]
async fn the_budgets_on_one_thing_are_listed_with_their_terms() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let (_, key_id) = g.key(json!({})).await;
    let (_, other_id) = g.key(json!({})).await;
    let mine = g
        .budget(json!({"max_budget": "5", "duration": "1d"}), json!({"entity_type": "key", "entity_id": key_id}))
        .await;
    g.budget(json!({"max_budget": "9"}), json!({"entity_type": "key", "entity_id": other_id})).await;
    let customer = g.budget(json!({"max_budget": "2"}), json!({"entity_type": "customer", "entity_id": "alice"})).await;

    let (s, listed) = g
        .call(Method::GET, &format!("/admin/v1/budget_assignments?entity_type=key&entity_id={key_id}"), MASTER, None)
        .await;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let rows = listed["data"].as_array().unwrap();
    assert_eq!(rows.iter().map(id).collect::<Vec<_>>(), vec![id(&mine)]);
    let max: Decimal = rows[0]["budget"]["max_budget"].as_str().unwrap().parse().unwrap();
    assert_eq!((max, rows[0]["budget"]["duration"].as_str()), (Decimal::from(5), Some("1d")));
    assert_eq!(rows[0]["spend"], mine["spend"]);

    // A customer is named as requests name it.
    let (_, alice) =
        g.call(Method::GET, "/admin/v1/budget_assignments?entity_type=customer&entity_id=alice", MASTER, None).await;
    assert_eq!(alice["data"].as_array().unwrap().iter().map(id).collect::<Vec<_>>(), vec![id(&customer)]);
    let (s, _) = g.call(Method::GET, "/admin/v1/budget_assignments?entity_type=key", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // What an instance-wide budget applies to is not shown to a key without instance rights.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Elsewhere"})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "o@x.test", "organization_id": org})).await);
    let binding = json!({"user_id": user, "role": "admin", "scope_type": "organization", "scope_id": org});
    g.make("/admin/v1/role_bindings", MASTER, binding).await;
    let (outsider, _) = g.key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let (_, none) = g
        .call(Method::GET, &format!("/admin/v1/budget_assignments?entity_type=key&entity_id={key_id}"), &outsider, None)
        .await;
    assert_eq!(none["data"], json!([]), "{none}");
}

#[tokio::test]
async fn only_those_above_something_can_limit_it() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let identity = |email: &'static str, role: &'static str, scope: (&'static str, String)| {
        let g = &g;
        let (org, team) = (org.clone(), team.clone());
        async move {
            let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": email, "organization_id": org})).await);
            g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user})))
                .await;
            g.make(
                "/admin/v1/role_bindings",
                MASTER,
                json!({"user_id": user, "role": role, "scope_type": scope.0, "scope_id": scope.1}),
            )
            .await;
            g.key(json!({"user_id": user, "scopes": ["admin"]})).await.0
        }
    };
    let team_admin = identity("t@a.test", "admin", ("team", team.clone())).await;
    let org_admin = identity("o@a.test", "admin", ("organization", org.clone())).await;
    let developer = identity("d@a.test", "developer", ("team", team.clone())).await;

    let terms = |name: &str| json!({"name": name, "max_budget": "1", "organization_id": org});
    // The organization itself is not visible to someone who only holds a role in a team.
    assert_eq!(g.call(Method::POST, "/admin/v1/budgets", &developer, Some(terms("x"))).await.0, StatusCode::NOT_FOUND);
    let budget = g.make("/admin/v1/budgets", &org_admin, terms("org budget")).await;
    let assign = format!("/admin/v1/budgets/{}/assignments", id(&budget));
    let on_team = json!({"entity_type": "team", "entity_id": team});

    // A team cannot lift or set its own limit: that is its organization's.
    assert_eq!(g.call(Method::POST, &assign, &team_admin, Some(on_team.clone())).await.0, StatusCode::NOT_FOUND);
    let made = g.make(&assign, &org_admin, on_team).await;
    let item = format!("/admin/v1/budget_assignments/{}", id(&made));
    // The row sits at the organization, and the team's admin cannot remove it.
    assert_eq!(g.call(Method::DELETE, &item, &team_admin, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::POST, &format!("{item}/reset"), &team_admin, None).await.0, StatusCode::NOT_FOUND);
    // A team's admin may limit the team's keys.
    let (_, team_key) = g.key(json!({"team_id": team})).await;
    let on_key = json!({"entity_type": "key", "entity_id": team_key});
    assert_eq!(g.call(Method::POST, &assign, &team_admin, Some(on_key)).await.0, StatusCode::CREATED);

    // An organization's budget stays inside it, and others cannot see it or apply it.
    let foreign_team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "F", "organization_id": other_org})).await);
    let abroad = json!({"entity_type": "team", "entity_id": foreign_team});
    assert_eq!(g.call(Method::POST, &assign, MASTER, Some(abroad)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let outsider_user =
        id(&g.make("/admin/v1/users", MASTER, json!({"email": "x@a.test", "organization_id": other_org})).await);
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": outsider_user, "role": "admin", "scope_type": "organization", "scope_id": other_org}),
    )
    .await;
    let outsider = g.key(json!({"user_id": outsider_user, "scopes": ["admin"]})).await.0;
    assert_eq!(
        g.call(Method::GET, &format!("/admin/v1/budgets/{}", id(&budget)), &outsider, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.call(Method::DELETE, &item, &outsider, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::GET, "/admin/v1/budgets", &outsider, None).await.1["data"].as_array().unwrap().len(), 0);

    // Deleting one still in use would silently lift a limit.
    assert_eq!(
        g.call(Method::DELETE, &format!("/admin/v1/budgets/{}", id(&budget)), MASTER, None).await.0,
        StatusCode::CONFLICT
    );

    // Bad terms are refused.
    for bad in [
        json!({"name": "a", "max_budget": "-1"}),
        json!({"name": "a", "max_budget": "lots"}),
        json!({"name": "a", "duration": "someday"}),
        json!({"name": "a", "timezone": "Mars/Olympus"}),
    ] {
        assert_eq!(
            g.call(Method::POST, "/admin/v1/budgets", MASTER, Some(bad)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let any = g.make("/admin/v1/budgets", MASTER, json!({"name": "any", "max_budget": "1"})).await;
    let assign_any = format!("/admin/v1/budgets/{}/assignments", id(&any));
    for bad in [
        json!({"entity_type": "nonsense", "entity_id": "x"}),
        json!({"entity_type": "provider", "entity_id": "no-such"}),
        json!({"entity_type": "tag", "entity_id": "t", "fallback_model": "no-such-model"}),
        json!({"entity_type": "tag", "entity_id": "t", "model": "group:x"}),
        json!({"entity_type": "team_member", "entity_id": "not-a-pair"}),
    ] {
        assert_eq!(g.call(Method::POST, &assign_any, MASTER, Some(bad)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

/// The record is what counters start from after a restart, so a replay must not inflate it.
#[tokio::test]
async fn a_replayed_event_adds_to_a_budget_once() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let (_, key_id) = g.key(json!({})).await;
    let assignment = g.budget(json!({"max_budget": "100"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    let event = lv_store::UsageEvent {
        request_id: uuid::Uuid::now_v7(),
        started_at: chrono::Utc::now(),
        ended_at: chrono::Utc::now(),
        call_type: "chat".into(),
        status: "success".into(),
        api_key_id: key_id.parse().ok(),
        cost: Some(Decimal::from(3)),
        ..Default::default()
    };
    assert_eq!(db.store.record_usage(std::slice::from_ref(&event)).await.unwrap(), 1);
    assert_eq!(db.store.record_usage(std::slice::from_ref(&event)).await.unwrap(), 0);
    assert_eq!(g.recorded(&id(&assignment), "3").await, Decimal::from(3));
}

/// Which provider served each recorded request, once `count` of them are on the record.
async fn providers_recorded(g: &Gw, count: usize) -> Vec<String> {
    for _ in 0..500 {
        let (_, logs) = g.call(Method::GET, "/admin/v1/requests?limit=200", MASTER, None).await;
        let rows = logs["data"].as_array().unwrap();
        if rows.len() >= count {
            return rows.iter().map(|r| r["provider"].as_str().unwrap_or_default().to_string()).collect();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("fewer than {count} requests were recorded");
}

#[tokio::test]
async fn a_provider_past_its_budget_gets_no_more_requests() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let (key, _) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "4"}), json!({"entity_type": "provider", "entity_id": "openai"})).await;

    // Until one request has gone to OpenAI, either can serve; after that only the other does.
    let mut spent = false;
    for _ in 0..40 {
        assert_eq!(g.ask(&key, "both").await.0, StatusCode::OK);
        let (_, logs) = g.call(Method::GET, "/admin/v1/requests?provider=openai", MASTER, None).await;
        if !logs["data"].as_array().unwrap().is_empty() {
            spent = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(spent, "nothing ever went to openai");
    let (_, before) = g.call(Method::GET, "/admin/v1/requests?provider=openai", MASTER, None).await;
    let count = before["data"].as_array().unwrap().len();
    for _ in 0..10 {
        assert_eq!(g.ask(&key, "both").await.0, StatusCode::OK, "the other provider can still serve");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, after) = g.call(Method::GET, "/admin/v1/requests?provider=openai", MASTER, None).await;
    assert_eq!(after["data"].as_array().unwrap().len(), count, "openai got more after its budget ran out");

    // With nowhere else to go, it falls back, and with no fallback it says why.
    let (status, _) = g.ask(&key, "solo").await;
    assert_eq!(status, StatusCode::OK, "falls back to the group on the other provider");
    let (status, refused) = g.ask(&key, "pricey").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["error"]["code"], "budget_exceeded");
    assert!(refused["error"]["message"].as_str().unwrap().contains("every deployment of `pricey`"), "{refused}");
    let mut reached_groq = false;
    for _ in 0..500 {
        if providers_recorded(&g, 1).await.iter().any(|p| p == "groq") {
            reached_groq = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(reached_groq, "nothing was served by the other provider");
}

#[tokio::test]
async fn one_deployment_can_have_a_budget_of_its_own() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let (key, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "other").await.0, StatusCode::OK);
    providers_recorded(&g, 2).await;
    let (_, logs) = g.call(Method::GET, "/admin/v1/requests?model=pricey", MASTER, None).await;
    let deployment = logs["data"][0]["deployment_id"].as_str().unwrap().to_string();

    let assignment =
        g.budget(json!({"max_budget": "4"}), json!({"entity_type": "deployment", "entity_id": deployment})).await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK, "this one crosses it");
    assert_eq!(g.recorded(&id(&assignment), "4").await, Decimal::from(4));
    let (status, refused) = g.ask(&key, "pricey").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(g.ask(&key, "other").await.0, StatusCode::OK, "the same provider's other deployment is fine");

    let (status, v) = g
        .call(
            Method::POST,
            &format!(
                "/admin/v1/budgets/{}/assignments",
                id(&g.make("/admin/v1/budgets", MASTER, json!({"name": "x", "max_budget": "1"})).await)
            ),
            MASTER,
            Some(json!({"entity_type": "deployment", "entity_id": "nowhere"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

#[tokio::test]
async fn provider_budgets_stop_routing_on_every_instance() {
    let db = database!();
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let top = format!("redis: {{url: \"{url}\", namespace: t{}}}\n", uuid::Uuid::new_v4().simple());
    let a = Gw::start(&db, &top, true).await;
    let b = Gw::start(&db, &top, true).await;
    let (key, _) = a.key(json!({})).await;
    a.budget(json!({"max_budget": "4"}), json!({"entity_type": "provider", "entity_id": "openai"})).await;
    assert_eq!(a.ask(&key, "solo").await.0, StatusCode::OK);
    // Spent on one instance, and known on the other as soon as its budgets are read again.
    b.state_clear();
    let (status, _) = b.ask(&key, "pricey").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn an_access_group_can_have_a_budget_and_a_limit_as_a_whole() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let group = g
        .make(
            "/admin/v1/access_groups",
            MASTER,
            json!({"name": "premium", "organization_id": org, "models": ["pricey", "slow"]}),
        )
        .await;
    let (one, _) = g.key(json!({"organization_id": org})).await;
    let (two, _) = g.key(json!({"organization_id": org})).await;
    let (foreign, _) = g.key(json!({"organization_id": other})).await;

    let assignment = g
        .budget(
            json!({"max_budget": "4", "organization_id": org}),
            json!({"entity_type": "access_group", "entity_id": id(&group)}),
        )
        .await;
    // Shared across the group's models and everyone asking for them.
    assert_eq!(g.ask(&one, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.recorded(&id(&assignment), "4").await, Decimal::from(4));
    let (status, refused) = g.ask(&two, "pricey").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("access group"), "{refused}");
    assert_eq!(g.ask(&two, "slow").await.0, StatusCode::TOO_MANY_REQUESTS, "every model in it");
    assert_eq!(g.ask(&two, "other").await.0, StatusCode::OK, "models outside it are not affected");
    assert_eq!(g.ask(&foreign, "pricey").await.0, StatusCode::OK, "nor another organization");

    // Changing what is in the group takes effect at once.
    let path = format!("/admin/v1/access_groups/{}", id(&group));
    let (s, v) = g.call(Method::PATCH, &path, MASTER, Some(json!({"models": ["slow"]}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.ask(&two, "pricey").await.0, StatusCode::OK);

    // Rate limits work the same way.
    let limited = g
        .make("/admin/v1/access_groups", MASTER, json!({"name": "cheap", "organization_id": org, "models": ["cheap"]}))
        .await;
    g.make(
        "/admin/v1/rate_limits",
        MASTER,
        json!({"entity_type": "access_group", "entity_id": id(&limited), "rpm": 1}),
    )
    .await;
    assert_eq!(g.ask(&one, "cheap").await.0, StatusCode::OK);
    assert_eq!(g.ask(&two, "cheap").await.0, StatusCode::TOO_MANY_REQUESTS, "shared by everyone");
    assert_eq!(g.ask(&foreign, "cheap").await.0, StatusCode::OK);
}

#[tokio::test]
async fn responses_say_what_a_key_has_spent_and_has_left() {
    let db = database!();
    let g = Gw::start(&db, "", true).await;
    let (key, key_id) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "10"}), json!({"entity_type": "key", "entity_id": key_id})).await;
    let body = json!({"model": "pricey", "messages": [{"role": "user", "content": "one two three four"}]});
    let post = || g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&body).send();
    let first = post().await.unwrap();
    assert_eq!(first.headers()["x-llmvega-response-cost"], "4");
    assert_eq!(first.headers()["x-llmvega-key-spend"], "4", "this request included");
    assert_eq!(first.headers()["x-llmvega-key-remaining-budget"], "6");
    let second = post().await.unwrap();
    assert_eq!(second.headers()["x-llmvega-key-spend"], "8");
    assert_eq!(second.headers()["x-llmvega-key-remaining-budget"], "2");
    let third = post().await.unwrap();
    assert_eq!(third.headers()["x-llmvega-key-spend"], "12");
    assert_eq!(third.headers()["x-llmvega-key-remaining-budget"], "0", "never below nothing");

    // A key with no budget of its own has nothing to state.
    let (free, _) = g.key(json!({})).await;
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&free).json(&body).send().await.unwrap();
    assert!(resp.headers().contains_key("x-llmvega-response-cost"));
    assert!(!resp.headers().contains_key("x-llmvega-key-spend"));

    // Nor does one covered only by its team's budget, or by a budget for one model.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    g.budget(json!({"max_budget": "100"}), json!({"entity_type": "team", "entity_id": team})).await;
    let (in_team, _) = g.key(json!({"team_id": team})).await;
    let (narrow, narrow_id) = g.key(json!({})).await;
    g.budget(json!({"max_budget": "100"}), json!({"entity_type": "key", "entity_id": narrow_id, "model": "pricey"}))
        .await;
    for key in [&in_team, &narrow] {
        let resp =
            g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(key).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key("x-llmvega-key-spend"));
    }
}

/// Without the notice other instances get, so this is the instance that made the change acting on it.
#[tokio::test]
async fn changing_an_access_group_applies_at_once_where_it_was_changed() {
    let db = database!();
    let g = Gw::start(&db, "", false).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let group = id(&g
        .make(
            "/admin/v1/access_groups",
            MASTER,
            json!({"name": "premium", "organization_id": org, "models": ["pricey", "slow"]}),
        )
        .await);
    let (key, _) = g.key(json!({"organization_id": org})).await;
    g.budget(
        json!({"max_budget": "4", "organization_id": org}),
        json!({"entity_type": "access_group", "entity_id": group}),
    )
    .await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask(&key, "slow").await.0, StatusCode::TOO_MANY_REQUESTS);

    let path = format!("/admin/v1/access_groups/{group}");
    let (s, v) = g.call(Method::PATCH, &path, MASTER, Some(json!({"models": ["slow"]}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK, "no longer in the group");
    assert_eq!(g.ask(&key, "slow").await.0, StatusCode::TOO_MANY_REQUESTS, "still in it");

    assert_eq!(g.call(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(g.ask(&key, "slow").await.0, StatusCode::OK, "the group is gone");
}

#[tokio::test]
async fn crossing_a_budget_sends_one_email_per_line_crossed() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let db = database!();
    let messages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inbox = messages.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let inbox = inbox.clone();
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 test ESMTP\r\n").await.unwrap();
                let (mut in_data, mut message) = (false, String::new());
                while let Ok(Some(line)) = lines.next_line().await {
                    if in_data {
                        if line == "." {
                            in_data = false;
                            inbox.lock().unwrap().push(std::mem::take(&mut message));
                            write.write_all(b"250 ok\r\n").await.unwrap();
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
    let top = format!(
        "server: {{public_url: \"https://gw.test\"}}\nemail: {{host: 127.0.0.1, port: {port}, tls: none, from: \"LLMVega <lv@gw.test>\"}}\nbudgets: {{alert_emails: [\"ops@a.test\"]}}\n"
    );
    let g = Gw::start(&db, &top, true).await;
    let (key, key_id) = g.key(json!({})).await;
    g.budget(
        json!({"name": "ignored", "max_budget": "14", "soft_budget": "5"}),
        json!({"entity_type": "key", "entity_id": key_id}),
    )
    .await;
    let wait_for = |count: usize| {
        let messages = messages.clone();
        async move {
            for _ in 0..300 {
                if messages.lock().unwrap().len() >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            messages.lock().unwrap().clone()
        }
    };
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $4: below both
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(messages.lock().unwrap().is_empty(), "nothing crossed yet");

    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $8: past the soft limit
    let sent = wait_for(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("ops@a.test") && sent[0].contains("soft limit"), "{}", sent[0]);
    assert!(sent[0].contains('8'), "{}", sent[0]);

    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $12: still past it, which crosses nothing
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(messages.lock().unwrap().len(), 1, "already past that line");

    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $16: past the limit
    let sent = wait_for(2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[1].contains("used up"), "{}", sent[1]);

    // Refused from here on, which crosses nothing further.
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::TOO_MANY_REQUESTS);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(messages.lock().unwrap().len(), 2, "one email per line crossed");
}
