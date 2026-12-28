//! Rate limits end to end: gateway, PostgreSQL, and counters in memory and in Redis. Skipped when
//! `LV_TEST_DATABASE_URL` is unset; the Redis ones also need `LV_TEST_REDIS_URL`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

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
    mock: MockProvider,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(db: &TestDb, top: &str) -> Self {
        Self::start_with(db, top, true).await
    }

    /// Without background tasks, an instance hears nothing from the database about changes.
    async fn start_with(db: &TestDb, top: &str, background: bool) -> Self {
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
  - name: fast
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
  - name: other
    deployments:
      - {{provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{provider: openai, model: mock-slow-3000, api_base: "{oa}", api_key: mock-key}}
  - name: drip
    deployments:
      - {{provider: openai, model: mock-drip-1500, api_base: "{oa}", api_key: mock-key}}
  - name: broken
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: sized
    deployments:
      - {{provider: openai, model: mock-c, api_base: "{oa}", api_key: mock-key, rpm: 8}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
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
        Self { base, client: reqwest::Client::new(), _state: state, mock, _shutdown: tx }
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

    async fn ask(&self, key: &str, model: &str) -> StatusCode {
        self.say(key, model, "one two three four").await.0
    }

    async fn say(&self, key: &str, model: &str, content: &str) -> (StatusCode, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": content}]});
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    async fn key(&self, body: Value) -> (String, String) {
        let made = self.make("/admin/v1/keys", MASTER, body).await;
        (made["key"].as_str().unwrap().to_string(), id(&made))
    }

    async fn limit(&self, body: Value) -> Value {
        self.make("/admin/v1/rate_limits", MASTER, body).await
    }

    /// Waits until the provider has had this many requests, which by then have passed all their checks.
    async fn wait_for_provider(&self, count: usize) {
        for _ in 0..1000 {
            if self.mock.state.request_count() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the provider never received request {count}");
    }

    /// Asks until refused, answering how many got through.
    async fn until_refused(&self, key: &str, model: &str, at_most: usize) -> usize {
        for n in 0..at_most {
            let status = self.ask(key, model).await;
            if status == StatusCode::TOO_MANY_REQUESTS {
                return n;
            }
            assert_eq!(status, StatusCode::OK);
        }
        at_most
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

fn redis_top() -> Option<String> {
    let url = std::env::var("LV_TEST_REDIS_URL").ok()?;
    Some(format!("redis: {{url: \"{url}\", namespace: t{}}}\n", uuid::Uuid::new_v4().simple()))
}

#[tokio::test]
async fn requests_per_minute_are_refused_past_the_limit_and_say_when_to_return() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 3})).await;

    assert_eq!(g.until_refused(&key, "fast", 10).await, 3);
    let body = json!({"model": "fast", "messages": [{"role": "user", "content": "hi"}]});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&retry), "{retry}");
    let refused: Value = resp.json().await.unwrap();
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("requests per minute") && message.contains('3'), "{message}");

    // Another key is untouched.
    let (free, _) = g.key(json!({})).await;
    assert_eq!(g.ask(&free, "fast").await, StatusCode::OK);
}

#[tokio::test]
async fn limits_apply_at_every_level() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let project = id(&g.make("/admin/v1/projects", MASTER, json!({"name": "P", "team_id": team})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test", "organization_id": org})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user}))).await;

    for (entity_type, entity_id, shared) in [
        ("user", user.clone(), json!({"user_id": user})),
        ("team", team.clone(), json!({"team_id": team})),
        ("project", project.clone(), json!({"project_id": project})),
        ("organization", org.clone(), json!({"organization_id": org})),
        ("team_member", format!("{team}:{user}"), json!({"team_id": team, "user_id": user})),
        ("organization_member", format!("{org}:{user}"), json!({"organization_id": org, "user_id": user})),
    ] {
        let limit = g.limit(json!({"entity_type": entity_type, "entity_id": entity_id, "rpm": 2})).await;
        // Two keys share it: the limit is on what they belong to.
        let (first, _) = g.key(shared.clone()).await;
        let (second, _) = g.key(shared).await;
        assert_eq!(g.ask(&first, "fast").await, StatusCode::OK, "{entity_type}");
        assert_eq!(g.ask(&second, "fast").await, StatusCode::OK, "{entity_type}");
        assert_eq!(g.ask(&first, "fast").await, StatusCode::TOO_MANY_REQUESTS, "{entity_type}");
        assert_eq!(g.ask(&second, "fast").await, StatusCode::TOO_MANY_REQUESTS, "{entity_type}");
        let (s, _) = g.call(Method::DELETE, &format!("/admin/v1/rate_limits/{}", id(&limit)), MASTER, None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        // Taken off straight away: this instance does not wait for its cache.
        assert_eq!(g.ask(&first, "fast").await, StatusCode::OK, "{entity_type} removed");
    }
}

#[tokio::test]
async fn end_users_and_tags_have_limits_too() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, _) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "customer", "entity_id": "alice", "rpm": 1})).await;
    g.limit(json!({"entity_type": "tag", "entity_id": "batch-job", "rpm": 1})).await;
    let as_user = |user: &str| json!({"model": "fast", "user": user, "messages": [{"role": "user", "content": "hi"}]});
    let post = |body: Value| g.call(Method::POST, "/v1/chat/completions", &key, Some(body));

    assert_eq!(post(as_user("alice")).await.0, StatusCode::OK);
    assert_eq!(post(as_user("alice")).await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(post(as_user("bob")).await.0, StatusCode::OK);

    let tagged =
        json!({"model": "fast", "metadata": {"tags": ["batch-job"]}, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(post(tagged.clone()).await.0, StatusCode::OK);
    assert_eq!(post(tagged).await.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_limit_can_be_for_one_model() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "model": "fast", "rpm": 1})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(g.ask(&key, "other").await, StatusCode::OK);

    // The same key can have a limit per model at once, which count separately.
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "model": "oth*", "rpm": 2})).await;
    assert_eq!(g.ask(&key, "other").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "other").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "other").await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_request_refused_by_one_limit_does_not_use_up_the_others() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let (tight, tight_id) = g.key(json!({"team_id": team})).await;
    let (other, _) = g.key(json!({"team_id": team})).await;
    g.limit(json!({"entity_type": "team", "entity_id": team, "rpm": 3})).await;
    g.limit(json!({"entity_type": "key", "entity_id": tight_id, "rpm": 1})).await;

    assert_eq!(g.ask(&tight, "fast").await, StatusCode::OK);
    for _ in 0..5 {
        assert_eq!(g.ask(&tight, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    }
    // All those refusals cost the team nothing: it has two left of its three.
    assert_eq!(g.until_refused(&other, "fast", 5).await, 2);
}

#[tokio::test]
async fn tokens_are_estimated_going_in_and_corrected_coming_out() {
    let db = database!();
    let g = Gw::start(&db, "").await;

    // 8,000 characters in one word: thought to be 2,000 tokens, and is one. The estimate fills a limit
    // of 1,000, and the correction has to empty it again for the next request to pass.
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "tpm": 1000})).await;
    let long_word = "x".repeat(8000);
    assert_eq!(g.say(&key, "fast", &long_word).await.0, StatusCode::OK);
    assert_eq!(g.say(&key, "fast", "hi").await.0, StatusCode::OK, "the estimate was corrected down");

    // 4,000 one-letter words: thought to be about 2,000 tokens, and is 4,000. The limit of 3,000 looks
    // fine until the correction, and only that refuses the next request.
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "tpm": 3000})).await;
    let many_words = "a ".repeat(4000);
    assert_eq!(g.say(&key, "fast", &many_words).await.0, StatusCode::OK);
    let (s, refused) = g.say(&key, "fast", "hi").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "the estimate was corrected up: {refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("tokens per minute"), "{refused}");

    // A day's limit counts the same way.
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "tpd": 3000})).await;
    assert_eq!(g.say(&key, "fast", &many_words).await.0, StatusCode::OK);
    let (s, refused) = g.say(&key, "fast", "hi").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(refused["error"]["message"].as_str().unwrap().contains("tokens per day"), "{refused}");

    // `max_tokens` counts on the way in, by the configured share of it.
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "tpm": 1000, "max_parallel": 10})).await;
    let hold = json!({"model": "slow", "max_tokens": 2000, "messages": [{"role": "user", "content": "hi"}]});
    let before = g.mock.state.request_count();
    let running = {
        let (client, url, key, hold) =
            (g.client.clone(), format!("{}/v1/chat/completions", g.base), key.clone(), hold.clone());
        tokio::spawn(async move { client.post(url).bearer_auth(key).json(&hold).send().await.unwrap().status() })
    };
    g.wait_for_provider(before + 1).await;
    assert_eq!(
        g.ask(&key, "fast").await,
        StatusCode::TOO_MANY_REQUESTS,
        "half of max_tokens is 1,000, which fills it while the request runs"
    );
    assert_eq!(running.await.unwrap(), StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "released when it finished");
}

#[tokio::test]
async fn a_failed_request_gives_back_its_tokens_but_not_its_request() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "tpm": 1000, "rpm": 3})).await;
    let long = "x".repeat(8000);
    assert!(g.say(&key, "broken", &long).await.0.is_server_error());
    assert!(g.say(&key, "broken", &long).await.0.is_server_error(), "no tokens were kept against it");
    // The third still passes on tokens, and is the last by requests.
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn parallel_slots_are_given_back_however_a_request_ends() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "max_parallel": 1})).await;
    let url = format!("{}/v1/chat/completions", g.base);

    // Finishing.
    let body = json!({"model": "slow", "messages": [{"role": "user", "content": "hi"}]});
    let running = {
        let (client, url, key, body) = (g.client.clone(), url.clone(), key.clone(), body.clone());
        tokio::spawn(async move { client.post(url).bearer_auth(key).json(&body).send().await.unwrap().status() })
    };
    g.wait_for_provider(1).await;
    let (s, refused) = g.say(&key, "fast", "hi").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("parallel"), "{refused}");
    assert_eq!(running.await.unwrap(), StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);

    // Failing.
    assert!(g.ask(&key, "broken").await.is_server_error());
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);

    // A stream runs to its end, holding its slot until then.
    let stream = json!({"model": "drip", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let resp = g.client.post(&url).bearer_auth(&key).json(&stream).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "while it is running");
    resp.text().await.unwrap();
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);

    // A stream the client walks away from.
    let mut resp = g.client.post(&url).bearer_auth(&key).json(&stream).send().await.unwrap();
    resp.chunk().await.unwrap();
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "while it is running");
    drop(resp);
    let mut freed = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if g.ask(&key, "fast").await == StatusCode::OK {
            freed = true;
            break;
        }
    }
    assert!(freed, "the abandoned stream kept its slot");
}

#[tokio::test]
async fn a_parallel_slot_runs_out_if_its_holder_never_returns() {
    let db = database!();
    // Long enough that a busy machine still asks again inside the lease.
    let g = Gw::start(&db, "rate_limits: {parallel_lease_secs: 3}").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "max_parallel": 1})).await;
    let url = format!("{}/v1/chat/completions", g.base);
    let stream = json!({"model": "drip", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let resp = g.client.post(&url).bearer_auth(&key).json(&stream).send().await.unwrap();
    let held = std::time::Instant::now();
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    tokio::time::sleep(Duration::from_millis(3100).saturating_sub(held.elapsed())).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "still streaming, as a crashed instance would look");
    drop(resp);
}

#[tokio::test]
async fn sessions_can_be_limited_to_stop_runaway_agents() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    let limit = g.limit(json!({"entity_type": "key", "entity_id": key_id, "max_session_requests": 2})).await;
    let path = format!("/admin/v1/rate_limits/{}/usage", id(&limit));
    let of = |session: &str| format!("{path}?session_id={session}");
    let in_session = |session: &str| {
        let body = json!({"model": "fast", "messages": [{"role": "user", "content": "hi"}]});
        g.client
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(&key)
            .header("x-llmvega-session-id", session)
            .json(&body)
            .send()
    };
    assert_eq!(in_session("a").await.unwrap().status(), StatusCode::OK);
    assert_eq!(in_session("a").await.unwrap().status(), StatusCode::OK);
    let refused = in_session("a").await.unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(refused.text().await.unwrap().contains("session"));
    assert_eq!(in_session("b").await.unwrap().status(), StatusCode::OK);
    // A session's use is read without counting, and only when a session is named.
    let (s, a) = g.call(Method::GET, &of("a"), MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["session"], json!({"used": 2, "limit": 2}));
    let (_, b) = g.call(Method::GET, &of("b"), MASTER, None).await;
    assert_eq!(b["session"], json!({"used": 1, "limit": 2}));
    let (_, b) = g.call(Method::GET, &of("b"), MASTER, None).await;
    assert_eq!(b["session"]["used"], 1);
    let (_, unseen) = g.call(Method::GET, &of("never-seen"), MASTER, None).await;
    assert_eq!(unseen["session"], json!({"used": 0, "limit": 2}));
    let (_, none) = g.call(Method::GET, &path, MASTER, None).await;
    assert_eq!(none["session"], Value::Null);
    let (s, long) = g.call(Method::GET, &of(&"x".repeat(513)), MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{long}");
    assert_eq!(in_session("b").await.unwrap().status(), StatusCode::OK);
    // Outside any session, there is nothing to count.
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    }
}

#[tokio::test]
async fn responses_say_how_much_is_left_of_the_tightest_limit() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let (key, key_id) = g.key(json!({"team_id": team})).await;
    g.limit(json!({"entity_type": "team", "entity_id": team, "rpm": 100, "tpm": 50000})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 10, "tpm": 900000})).await;
    let body = json!({"model": "fast", "messages": [{"role": "user", "content": "hi"}]});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let header = |name: &str| resp.headers()[name].to_str().unwrap().parse::<i64>().unwrap();
    assert_eq!(header("x-ratelimit-limit-requests"), 10);
    assert_eq!(header("x-ratelimit-remaining-requests"), 9);
    assert_eq!(header("x-ratelimit-limit-tokens"), 50000);
    assert!((49000..50000).contains(&header("x-ratelimit-remaining-tokens")));

    // Nothing to say when nothing limits it.
    let (free, _) = g.key(json!({})).await;
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&free).json(&body).send().await.unwrap();
    assert!(!resp.headers().contains_key("x-ratelimit-limit-requests"));
}

#[tokio::test]
async fn counting_tokens_is_not_a_request_to_a_model() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1, "max_parallel": 1})).await;
    let body = json!({"model": "fast", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]});
    for _ in 0..5 {
        let (s, v) = g.call(Method::POST, "/v1/messages/count_tokens", &key, Some(body.clone())).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
}

#[tokio::test]
async fn best_effort_limits_give_way_while_the_model_has_room() {
    let db = database!();
    let g = Gw::start(&db, "rate_limits: {saturation: 0.5}").await;
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 2, "limit_type": "best_effort"})).await;
    // Twice its limit and a bit, because `sized` takes 8 a minute and half of that is not reached yet.
    for n in 0..4 {
        assert_eq!(g.ask(&key, "sized").await, StatusCode::OK, "{n}");
    }
    let refused = g.say(&key, "sized", "hi").await;
    assert_eq!(refused.0, StatusCode::TOO_MANY_REQUESTS, "{}", refused.1);
    assert!(refused.1["error"]["message"].as_str().unwrap().contains("busy"), "{}", refused.1);

    // On a model that does not say what it can take, there is no telling, so the limit holds.
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 2, "limit_type": "best_effort"})).await;
    assert_eq!(g.until_refused(&key, "fast", 5).await, 2);
}

#[tokio::test]
async fn a_busy_model_is_shared_by_weight() {
    let db = database!();
    let g = Gw::start(&db, "rate_limits: {saturation: 0.5}").await;
    let (heavy, heavy_id) = g.key(json!({})).await;
    let (light, light_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": heavy_id, "limit_type": "dynamic", "priority_weight": 3})).await;
    g.limit(json!({"entity_type": "key", "entity_id": light_id, "limit_type": "dynamic", "priority_weight": 1})).await;
    // Both are active from here, so of 8 a minute the shares are 6 and 2. Nothing is enforced until the
    // model is half full.
    assert_eq!(g.ask(&light, "sized").await, StatusCode::OK);
    for n in 0..4 {
        assert_eq!(g.ask(&heavy, "sized").await, StatusCode::OK, "{n}");
    }
    assert_eq!(g.ask(&light, "sized").await, StatusCode::OK, "1 of its 2");
    assert_eq!(g.ask(&light, "sized").await, StatusCode::TOO_MANY_REQUESTS, "its 2 are used");
    assert_eq!(g.ask(&heavy, "sized").await, StatusCode::OK, "5 of its 6");
    assert_eq!(g.ask(&heavy, "sized").await, StatusCode::OK, "6 of its 6");
    assert_eq!(g.ask(&heavy, "sized").await, StatusCode::TOO_MANY_REQUESTS, "its 6 are used");
}

#[tokio::test]
async fn instances_share_limits_through_redis() {
    let db = database!();
    let Some(top) = redis_top() else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let a = Gw::start(&db, &top).await;
    let b = Gw::start(&db, &top).await;
    let (key, key_id) = a.key(json!({})).await;
    a.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 4, "tpm": 3000, "max_parallel": 1})).await;

    assert_eq!(a.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(a.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(a.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);

    // Parallel slots and corrected tokens are shared as well.
    let (key, key_id) = a.key(json!({})).await;
    a.limit(json!({"entity_type": "key", "entity_id": key_id, "tpm": 3000, "max_parallel": 1})).await;
    let stream = json!({"model": "drip", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let resp =
        a.client.post(format!("{}/v1/chat/completions", a.base)).bearer_auth(&key).json(&stream).send().await.unwrap();
    assert_eq!(b.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "the slot is held on the other instance");
    resp.text().await.unwrap();
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(a.say(&key, "fast", &"a ".repeat(4000)).await.0, StatusCode::OK);
    assert_eq!(
        b.ask(&key, "fast").await,
        StatusCode::TOO_MANY_REQUESTS,
        "corrected up, as seen from the other instance"
    );

    // Removing a limit on one instance reaches the other at once, cached as it is there.
    let (key, key_id) = a.key(json!({})).await;
    let limit = a.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1})).await;
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    let (s, _) = a.call(Method::DELETE, &format!("/admin/v1/rate_limits/{}", id(&limit)), MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let mut lifted = false;
    for _ in 0..100 {
        if b.ask(&key, "fast").await == StatusCode::OK {
            lifted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lifted, "the other instance is still enforcing a removed limit");
}

#[tokio::test]
async fn what_a_limit_has_used_is_read_without_counting() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (key, key_id) = g.key(json!({})).await;
    let (_, other_id) = g.key(json!({})).await;
    let limit =
        g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 3, "tpd": 100000, "max_parallel": 2})).await;
    g.limit(json!({"entity_type": "key", "entity_id": other_id, "rpm": 5})).await;

    // Listed by what they apply to.
    let (s, mine) =
        g.call(Method::GET, &format!("/admin/v1/rate_limits?entity_type=key&entity_id={key_id}"), MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{mine}");
    let listed: Vec<String> = mine["data"].as_array().unwrap().iter().map(id).collect();
    assert_eq!(listed, vec![id(&limit)]);
    let (s, _) = g.call(Method::GET, "/admin/v1/rate_limits?entity_type=key", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Or by the kind of thing they are on, on the server rather than a page at a time.
    let tagged = g.limit(json!({"entity_type": "tag", "entity_id": "batch-jobs", "rpm": 7})).await;
    let (s, keys) = g.call(Method::GET, "/admin/v1/rate_limits?kind=key", MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{keys}");
    let kinds: Vec<&str> =
        keys["data"].as_array().unwrap().iter().map(|r| r["entity_type"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["key", "key"]);
    let (s, tags) = g.call(Method::GET, "/admin/v1/rate_limits?kind=tag", MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{tags}");
    let listed: Vec<String> = tags["data"].as_array().unwrap().iter().map(id).collect();
    assert_eq!(listed, vec![id(&tagged)]);
    let (s, wrong) = g.call(Method::GET, "/admin/v1/rate_limits?kind=planet", MASTER, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{wrong}");

    let path = format!("/admin/v1/rate_limits/{}/usage", id(&limit));
    let (s, fresh) = g.call(Method::GET, &path, MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["rpm"], json!({"used": 0, "limit": 3}));
    assert_eq!(fresh["max_parallel"], json!({"used": 0, "limit": 2}));
    assert_eq!(fresh["tpm"], Value::Null, "a limit it does not set is not reported");
    assert_eq!(fresh["counted"], "this_instance");

    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    for _ in 0..5 {
        g.call(Method::GET, &path, MASTER, None).await;
    }
    let (_, used) = g.call(Method::GET, &path, MASTER, None).await;
    assert_eq!(used["rpm"]["used"], 2);
    assert!(used["tpd"]["used"].as_i64().unwrap() > 0, "{used}");
    // Reading counted nothing: one request is left.
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);

    // A running stream holds a parallel slot, and is seen to.
    let (key, key_id) = g.key(json!({})).await;
    let limit = g.limit(json!({"entity_type": "key", "entity_id": key_id, "max_parallel": 2})).await;
    let stream = json!({"model": "drip", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(&key).json(&stream).send().await.unwrap();
    let path = format!("/admin/v1/rate_limits/{}/usage", id(&limit));
    assert_eq!(g.call(Method::GET, &path, MASTER, None).await.1["max_parallel"]["used"], 1);
    resp.text().await.unwrap();
    assert_eq!(g.call(Method::GET, &path, MASTER, None).await.1["max_parallel"]["used"], 0);

    // Someone who cannot see the limit cannot read it either.
    let (other_key, _) = g.key(json!({})).await;
    assert_eq!(g.call(Method::GET, &path, &other_key, None).await.0.as_u16() / 100, 4);
}

#[tokio::test]
async fn what_a_limit_has_used_is_shared_through_redis() {
    let db = database!();
    let Some(top) = redis_top() else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let a = Gw::start(&db, &top).await;
    let b = Gw::start(&db, &top).await;
    let (key, key_id) = a.key(json!({})).await;
    let limit = a.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 4, "tpm": 3000})).await;
    assert_eq!(a.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(a.ask(&key, "fast").await, StatusCode::OK);
    let path = format!("/admin/v1/rate_limits/{}/usage", id(&limit));
    let (s, seen) = b.call(Method::GET, &path, MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{seen}");
    assert_eq!((seen["rpm"]["used"].as_i64(), seen["counted"].as_str()), (Some(2), Some("shared")));
    assert!(seen["tpm"]["used"].as_i64().unwrap() > 0, "{seen}");
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(b.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "reading counted nothing");

    // The instance says whether the counters it shares answer.
    let (_, status) = b.call(Method::GET, "/admin/v1/status", MASTER, None).await;
    let counters = status["services"].as_array().unwrap().iter().find(|c| c["name"] == "rate_limit_counters");
    assert_eq!(counters.and_then(|c| c["up"].as_bool()), Some(true), "{status}");
}

#[tokio::test]
async fn racing_requests_on_redis_do_not_pass_the_limit() {
    let db = database!();
    let Some(top) = redis_top() else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let a = Arc::new(Gw::start(&db, &top).await);
    let b = Arc::new(Gw::start(&db, &top).await);
    let (key, key_id) = a.key(json!({})).await;
    a.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 10})).await;
    let mut asks = vec![];
    for n in 0..60 {
        let (g, key) = (if n % 2 == 0 { a.clone() } else { b.clone() }, key.clone());
        asks.push(tokio::spawn(async move { g.ask(&key, "fast").await }));
    }
    let mut passed = 0;
    for ask in asks {
        if ask.await.unwrap() == StatusCode::OK {
            passed += 1;
        }
    }
    assert_eq!(passed, 10, "the check and the count must be one step");
}

/// A way to Redis that can be cut.
struct Forwarder {
    url: String,
    up: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
    cut: tokio::sync::watch::Sender<u32>,
}

impl Forwarder {
    async fn start(target: &str) -> Self {
        let authority = target.trim_start_matches("redis://").trim_end_matches('/').to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let up = Arc::new(AtomicBool::new(true));
        let (cut, _) = tokio::sync::watch::channel(0);
        let silent = Arc::new(AtomicBool::new(false));
        let (live, cuts, quiet) = (up.clone(), cut.clone(), silent.clone());
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let quiet = quiet.clone();
                if quiet.load(Ordering::SeqCst) {
                    // Accepted, then nothing.
                    tokio::spawn(async move {
                        while quiet.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        drop(inbound);
                    });
                    continue;
                }
                if !live.load(Ordering::SeqCst) {
                    continue;
                }
                let authority = authority.clone();
                let mut cut = cuts.subscribe();
                tokio::spawn(async move {
                    let Ok(mut outbound) = tokio::net::TcpStream::connect(authority).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = cut.changed() => {}
                    }
                    // Holding the line open and saying nothing, as a stalled network does.
                    while quiet.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    drop(inbound);
                });
            }
        });
        Self { url, up, silent, cut }
    }

    /// Connections stay open, and nothing comes back on them.
    fn go_silent(&self) {
        self.silent.store(true, Ordering::SeqCst);
        self.cut.send_modify(|n| *n += 1);
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::SeqCst);
        if !up {
            self.cut.send_modify(|n| *n += 1);
        }
    }
}

async fn behind_forwarder(db: &TestDb, policy: &str) -> Option<(Gw, Forwarder)> {
    let target = std::env::var("LV_TEST_REDIS_URL").ok()?;
    let forwarder = Forwarder::start(&target).await;
    let top = format!(
        "redis: {{url: \"{}\", namespace: t{}}}\nrate_limits: {{on_redis_down: {policy}, expected_instances: 2}}\n",
        forwarder.url,
        uuid::Uuid::new_v4().simple()
    );
    Some((Gw::start(db, &top).await, forwarder))
}

#[tokio::test]
async fn without_redis_each_instance_holds_its_share_by_default() {
    let db = database!();
    let Some((g, redis)) = behind_forwarder(&db, "local").await else {
        return;
    };
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 4})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "through Redis");
    redis.set_up(false);
    // Half of 4, counted here from nothing.
    assert_eq!(g.until_refused(&key, "fast", 6).await, 2);

    // When it returns, the count there is what matters again.
    redis.set_up(true);
    let mut back = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if g.ask(&key, "fast").await == StatusCode::OK {
            back = true;
            break;
        }
    }
    assert!(back, "still refused once Redis returned");
}

#[tokio::test]
async fn without_redis_limits_can_be_dropped_or_held_shut() {
    let db = database!();
    let Some((g, redis)) = behind_forwarder(&db, "open").await else {
        return;
    };
    let (key, key_id) = g.key(json!({})).await;
    let (free, _) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS);
    redis.set_up(false);
    for _ in 0..3 {
        assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "nothing limits it now");
    }

    let Some((g, redis)) = behind_forwarder(&db, "closed").await else {
        return;
    };
    let (key, key_id) = g.key(json!({})).await;
    let (free_too, _) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 100})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    redis.set_up(false);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::SERVICE_UNAVAILABLE);
    // Only those with a limit depend on it.
    assert_eq!(g.ask(&free_too, "fast").await, StatusCode::OK);
    drop(free);
}

#[tokio::test]
async fn a_slot_taken_during_an_outage_is_given_back_where_it_was_taken() {
    let db = database!();
    let Some((g, redis)) = behind_forwarder(&db, "local").await else {
        return;
    };
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "max_parallel": 2})).await;
    redis.set_up(false);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "the slot came back");
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
}

#[tokio::test]
async fn a_redis_that_stops_answering_costs_requests_little() {
    let db = database!();
    let Some((g, redis)) = behind_forwarder(&db, "local").await else {
        return;
    };
    let (key, key_id) = g.key(json!({})).await;
    g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1000})).await;
    let budget = g.make("/admin/v1/budgets", MASTER, json!({"name": "b", "max_budget": "1000"})).await;
    let path = format!("/admin/v1/budgets/{}/assignments", id(&budget));
    g.make(&path, MASTER, json!({"entity_type": "key", "entity_id": key_id})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    redis.go_silent();

    // The first finds out, which takes as long as the shortest wait; after that, nobody waits for long.
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    let started = std::time::Instant::now();
    for _ in 0..5 {
        assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    }
    assert!(started.elapsed() < Duration::from_millis(3000), "5 requests took {:?}", started.elapsed());
}

#[tokio::test]
async fn an_instance_applies_its_own_changes_without_waiting_to_hear_of_them() {
    let db = database!();
    let g = Gw::start_with(&db, "", false).await;
    let (key, key_id) = g.key(json!({})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "caches that nothing limits it");

    let limit = g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1})).await;
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "created");

    let path = format!("/admin/v1/rate_limits/{}", id(&limit));
    let (s, v) = g.call(Method::PATCH, &path, MASTER, Some(json!({"rpm": 1000}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "raised");

    let (s, _) = g.call(Method::PATCH, &path, MASTER, Some(json!({"rpm": 1}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::TOO_MANY_REQUESTS, "lowered");

    let (s, _) = g.call(Method::DELETE, &path, MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(g.ask(&key, "fast").await, StatusCode::OK, "removed");
}

#[tokio::test]
async fn limits_are_validated() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let (_, key_id) = g.key(json!({})).await;
    for bad in [
        json!({"entity_type": "key", "entity_id": key_id}),
        json!({"entity_type": "key", "entity_id": key_id, "rpm": 0}),
        json!({"entity_type": "key", "entity_id": key_id, "rpm": -1}),
        json!({"entity_type": "key", "entity_id": key_id, "rpm": 1, "limit_type": "other"}),
        json!({"entity_type": "key", "entity_id": key_id, "rpm": 1, "priority_weight": 0}),
        json!({"entity_type": "key", "entity_id": key_id, "rpm": 1, "model": "group:x"}),
        json!({"entity_type": "provider", "entity_id": "openai", "rpm": 1}),
        json!({"entity_type": "somewhere", "entity_id": "x", "rpm": 1}),
    ] {
        let (s, v) = g.call(Method::POST, "/admin/v1/rate_limits", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }
    let made = g.limit(json!({"entity_type": "key", "entity_id": key_id, "rpm": 1})).await;
    let (s, _) = g
        .call(
            Method::POST,
            "/admin/v1/rate_limits",
            MASTER,
            Some(json!({"entity_type": "key", "entity_id": key_id, "rpm": 2})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "one limit per subject and model");

    // Replacing: what is not named stops being limited.
    let path = format!("/admin/v1/rate_limits/{}", id(&made));
    let (s, changed) = g.call(Method::PATCH, &path, MASTER, Some(json!({"tpm": 500}))).await;
    assert_eq!(s, StatusCode::OK, "{changed}");
    assert_eq!(changed["tpm"], 500);
    assert!(changed["rpm"].is_null());
    let (s, listed) = g.call(Method::GET, "/admin/v1/rate_limits", MASTER, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn only_those_above_something_can_limit_it() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let foreign = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "F", "organization_id": other_org})).await);

    let member = |email: &'static str, role: &'static str| {
        let (g, org, team) = (&g, org.clone(), team.clone());
        async move {
            let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": email, "organization_id": org})).await);
            let (s, v) = g
                .call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user})))
                .await;
            assert!(s.is_success(), "{v}");
            let binding = json!({"user_id": user, "role": role, "scope_type": "team", "scope_id": team});
            g.make("/admin/v1/role_bindings", MASTER, binding).await;
            let (key, _) = g.key(json!({"user_id": user, "scopes": ["admin"]})).await;
            (key, user)
        }
    };
    let (admin, _) = member("admin@a.test", "admin").await;
    let (developer, developer_id) = member("dev@a.test", "developer").await;

    // A team admin cannot lift its own team's limit: that takes someone above the team.
    let on_team = json!({"entity_type": "team", "entity_id": team, "rpm": 1000});
    let (s, v) = g.call(Method::POST, "/admin/v1/rate_limits", &admin, Some(on_team.clone())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the organization is not theirs to see: {v}");
    g.limit(on_team).await;

    // It can set one on someone in the team.
    let on_member = json!({"entity_type": "team_member", "entity_id": format!("{team}:{developer_id}"), "rpm": 5});
    let (s, v) = g.call(Method::POST, "/admin/v1/rate_limits", &admin, Some(on_member.clone())).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let member_limit = id(&v);

    // A developer can read that, and cannot change it.
    let path = format!("/admin/v1/rate_limits/{member_limit}");
    let (s, v) = g.call(Method::GET, &path, &developer, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = g.call(Method::PATCH, &path, &developer, Some(json!({"rpm": 1000}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g.call(Method::DELETE, &path, &developer, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Another organization's are not there at all, for reading or changing.
    let foreign_limit = g.limit(json!({"entity_type": "team", "entity_id": foreign, "rpm": 1})).await;
    let path = format!("/admin/v1/rate_limits/{}", id(&foreign_limit));
    for (method, body) in [(Method::GET, None), (Method::PATCH, Some(json!({"rpm": 1000}))), (Method::DELETE, None)] {
        let (s, _) = g.call(method, &path, &admin, body).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }
    let (s, _) = g
        .call(
            Method::POST,
            "/admin/v1/rate_limits",
            &admin,
            Some(json!({"entity_type": "team", "entity_id": foreign, "rpm": 9})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, listed) = g.call(Method::GET, "/admin/v1/rate_limits", &admin, None).await;
    let seen: Vec<&str> = listed["data"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert!(seen.contains(&member_limit.as_str()), "{listed}");
    assert!(!seen.contains(&foreign_limit["id"].as_str().unwrap()), "{listed}");
}

#[tokio::test]
async fn the_database_itself_keeps_limits_within_their_tenant() {
    let db = database!();
    let g = Gw::start(&db, "").await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "m@a.test", "organization_id": org})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user}))).await;
    let entity_id = format!("{team}:{user}");
    let made = g.limit(json!({"entity_type": "team_member", "entity_id": entity_id, "rpm": 1})).await;

    let count = |settings: Vec<(&'static str, String)>| {
        let pool = db.store.pool().clone();
        let wanted = id(&made);
        async move {
            let mut tx = pool.begin().await.unwrap();
            for (name, value) in settings {
                sqlx::query("SELECT set_config($1, $2, true)").bind(name).bind(value).execute(&mut *tx).await.unwrap();
            }
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM rate_limits WHERE id = $1::uuid")
                .bind(wanted)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            n
        }
    };
    assert_eq!(count(vec![]).await, 0, "no scope, no rows");
    assert_eq!(count(vec![("lv.scope_orgs", uuid::Uuid::new_v4().to_string())]).await, 0, "someone else's");
    assert_eq!(count(vec![("lv.scope_orgs", org)]).await, 1);
    assert_eq!(count(vec![("lv.scope_teams", team)]).await, 1);
    assert_eq!(count(vec![("lv.scope_all", "on".into())]).await, 1);
}
