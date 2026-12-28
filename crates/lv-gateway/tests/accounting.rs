//! The exit test of spend tracking: whatever fails and however often, every request is on the record
//! exactly once, and every total agrees with the record, to the last decimal place. Skipped when
//! `LV_TEST_DATABASE_URL` is unset; the outage tests also need `LV_TEST_REDIS_URL`.

use std::{
    path::{Path, PathBuf},
    str::FromStr,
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
use reqwest::StatusCode;
use rust_decimal::Decimal;
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

struct Gw {
    base: String,
    client: reqwest::Client,
    state: Arc<AppState>,
    mock: MockProvider,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn new_wal() -> PathBuf {
    std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()))
}

impl Gw {
    /// `pricey` is a dollar per prompt token, and `tiny` a ten-millionth of one. `flaky` always fails
    /// its first deployment and serves from its second. `doomed` falls back to `pricey`.
    async fn start(database_url: &str, top: &str, wal: &Path) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let dollar = r#"prices: {input_cost_per_token: "1", output_cost_per_token: "0"}"#;
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{database_url}", max_connections: 5}}
usage: {{flush_ms: 10, claim_after_secs: 1, wal_dir: "{wal}"}}
{top}
model_groups:
  - name: pricey
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, {dollar}}}
  - name: tiny
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.0000001", output_cost_per_token: "0"}}}}
  - name: flaky
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key, order: 1, {dollar}}}
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, order: 2, {dollar}}}
  - name: doomed
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key, {dollar}}}
  - name: broken
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key, {dollar}}}
  - name: midfail
    deployments:
      - {{provider: openai, model: mock-midfail, api_base: "{oa}", api_key: mock-key, {dollar}}}
  - name: drip
    deployments:
      - {{provider: openai, model: mock-drip-500, api_base: "{oa}", api_key: mock-key, {dollar}}}
routing: {{retry_backoff_ms: 1, num_retries: 2, allowed_fails: 1000, fallbacks: {{doomed: [pricey]}}}}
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
        Self { base, client: reqwest::Client::new(), state, mock, _shutdown: tx }
    }

    async fn make(&self, path: &str, body: Value) -> Value {
        let resp =
            self.client.post(format!("{}{path}", self.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
        let status = resp.status();
        let v: Value = resp.json().await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    async fn key(&self) -> (String, String) {
        let made = self.make("/admin/v1/keys", json!({})).await;
        (made["key"].as_str().unwrap().to_string(), made["id"].as_str().unwrap().to_string())
    }

    async fn budget(&self, key_id: &str, limit: &str) -> String {
        let name = format!("b-{}", uuid::Uuid::new_v4().simple());
        let budget = self.make("/admin/v1/budgets", json!({"name": name, "max_budget": limit})).await;
        let path = format!("/admin/v1/budgets/{}/assignments", budget["id"].as_str().unwrap());
        let assignment = self.make(&path, json!({"entity_type": "key", "entity_id": key_id})).await;
        assignment["id"].as_str().unwrap().to_string()
    }

    /// Four prompt tokens, answering the status and what the response says it cost.
    async fn ask(&self, key: &str, model: &str) -> (StatusCode, Option<Decimal>) {
        ask_at(&self.client, &self.base, key, model).await
    }
}

async fn ask_at(client: &reqwest::Client, base: &str, key: &str, model: &str) -> (StatusCode, Option<Decimal>) {
    let body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
    let resp = client.post(format!("{base}/v1/chat/completions")).bearer_auth(key).json(&body).send().await.unwrap();
    let status = resp.status();
    let cost = resp.headers().get("x-llmvega-response-cost").map(|v| Decimal::from_str(v.to_str().unwrap()).unwrap());
    resp.bytes().await.unwrap();
    (status, cost)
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

/// What the record says, read directly.
#[derive(Debug, Default, PartialEq, Clone)]
struct Ledger {
    rows: i64,
    distinct: i64,
    successes: i64,
    spend: Decimal,
    prompt_tokens: i64,
}

async fn ledger(db: &TestDb, key_id: Option<&str>) -> Ledger {
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let row: (i64, i64, i64, Option<Decimal>, Option<i64>) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT request_id), count(*) FILTER (WHERE status = 'success'), sum(cost), sum(prompt_tokens)::bigint \
         FROM request_logs WHERE ($1::uuid IS NULL OR api_key_id = $1)",
    )
    .bind(key_id.map(|k| k.parse::<uuid::Uuid>().unwrap()))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    Ledger {
        rows: row.0,
        distinct: row.1,
        successes: row.2,
        spend: row.3.unwrap_or_default(),
        prompt_tokens: row.4.unwrap_or(0),
    }
}

/// Waits for this many requests to be on the record, and then a little longer, for any extras.
async fn settled(db: &TestDb, key_id: Option<&str>, rows: i64) -> Ledger {
    for _ in 0..3000 {
        if ledger(db, key_id).await.rows >= rows {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    ledger(db, key_id).await
}

/// Each view of the daily totals must add up to the record itself.
async fn assert_totals_agree(db: &TestDb) {
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let (requests, spend, tokens): (i64, Option<Decimal>, Option<i64>) =
        sqlx::query_as("SELECT count(*), sum(cost), sum(prompt_tokens)::bigint FROM request_logs")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let global: (Option<i64>, Option<Decimal>, Option<i64>) = sqlx::query_as(
        "SELECT sum(requests)::bigint, sum(spend), sum(prompt_tokens)::bigint FROM usage_daily WHERE dimension_type = 'global'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(global.0.unwrap_or(0), requests, "requests in the daily totals against the record");
    assert_eq!(global.1.unwrap_or_default(), spend.unwrap_or_default(), "spend in the daily totals against the record");
    assert_eq!(global.2.unwrap_or(0), tokens.unwrap_or(0), "tokens in the daily totals against the record");
    let (with_key, key_spend): (i64, Option<Decimal>) =
        sqlx::query_as("SELECT count(*), sum(cost) FROM request_logs WHERE api_key_id IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let keys: (Option<i64>, Option<Decimal>) =
        sqlx::query_as("SELECT sum(requests)::bigint, sum(spend) FROM usage_daily WHERE dimension_type = 'key'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(keys.0.unwrap_or(0), with_key, "the key view against the record");
    assert_eq!(keys.1.unwrap_or_default(), key_spend.unwrap_or_default(), "the key view's spend against the record");
    tx.commit().await.unwrap();
}

async fn assignment_spend(db: &TestDb, id: &str) -> Decimal {
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let spend = sqlx::query_scalar("SELECT spend FROM budget_assignments WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    spend
}

#[tokio::test]
async fn retries_and_fallbacks_charge_only_for_what_succeeded() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let assignment = g.budget(&key_id, "100000").await;

    for model in ["flaky", "doomed", "pricey"] {
        for _ in 0..5 {
            let (status, cost) = g.ask(&key, model).await;
            assert_eq!(status, StatusCode::OK, "{model}");
            assert_eq!(cost, Some(Decimal::from(4)), "{model}: charged once");
        }
    }
    // Every attempt at the provider was made, and one request came of each attempt that succeeded.
    assert!(g.mock.state.request_count() > 15, "the failing deployments were really tried");

    let on_record = settled(&db, Some(&key_id), 15).await;
    assert_eq!(on_record.rows, 15, "one record per request, not per attempt");
    assert_eq!(on_record.distinct, 15);
    assert_eq!(on_record.successes, 15);
    assert_eq!(on_record.spend, Decimal::from(60));
    assert_eq!(on_record.prompt_tokens, 60);
    assert_totals_agree(&db).await;
    assert_eq!(assignment_spend(&db, &assignment).await, Decimal::from(60));
}

#[tokio::test]
async fn failures_are_on_the_record_and_cost_nothing() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let assignment = g.budget(&key_id, "100000").await;

    for _ in 0..4 {
        let (status, cost) = g.ask(&key, "broken").await;
        assert!(status.is_server_error(), "{status}");
        assert_eq!(cost, None);
    }
    let on_record = settled(&db, Some(&key_id), 4).await;
    assert_eq!((on_record.rows, on_record.distinct, on_record.successes), (4, 4, 0));
    assert_eq!(on_record.spend, Decimal::ZERO);
    assert_totals_agree(&db).await;
    assert_eq!(assignment_spend(&db, &assignment).await, Decimal::ZERO);
}

#[tokio::test]
async fn refused_requests_cost_nothing_and_use_up_nothing() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let assignment = g.budget(&key_id, "6").await;
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $4
    assert_eq!(g.ask(&key, "pricey").await.0, StatusCode::OK); // $8, the last
    let reached = g.mock.state.request_count();
    for _ in 0..5 {
        let (status, cost) = g.ask(&key, "pricey").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(cost, None);
    }
    assert_eq!(g.mock.state.request_count(), reached, "refused before reaching the provider");
    let on_record = settled(&db, Some(&key_id), 7).await;
    assert_eq!((on_record.rows, on_record.distinct, on_record.successes), (7, 7, 2));
    assert_eq!(on_record.spend, Decimal::from(8));
    assert_totals_agree(&db).await;
    assert_eq!(assignment_spend(&db, &assignment).await, Decimal::from(8));
}

#[tokio::test]
async fn streams_count_once_however_they_end() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let url = format!("{}/v1/chat/completions", g.base);
    let stream = |model: &str| {
        json!({"model": model, "stream": true, "stream_options": {"include_usage": true},
               "messages": [{"role": "user", "content": "one two three four"}]})
    };

    // To its end.
    for _ in 0..3 {
        let resp = g.client.post(&url).bearer_auth(&key).json(&stream("pricey")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.text().await.unwrap();
    }
    let finished = settled(&db, Some(&key_id), 3).await;
    assert_eq!((finished.rows, finished.distinct, finished.successes), (3, 3, 3));
    assert_eq!(finished.spend, Decimal::from(12), "its usage counted once, not per chunk");

    // Failing part way.
    let resp = g.client.post(&url).bearer_auth(&key).json(&stream("midfail")).send().await.unwrap();
    resp.text().await.ok();
    let failed = settled(&db, Some(&key_id), 4).await;
    assert_eq!((failed.rows, failed.distinct), (4, 4));

    // With the client walking away.
    let mut resp = g.client.post(&url).bearer_auth(&key).json(&stream("drip")).send().await.unwrap();
    resp.chunk().await.unwrap();
    drop(resp);
    let left = settled(&db, Some(&key_id), 5).await;
    assert_eq!((left.rows, left.distinct), (5, 5), "recorded once, when it was abandoned");
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let (status, estimated): (String, bool) =
        sqlx::query_as("SELECT status, usage_estimated FROM request_logs WHERE status = 'client_disconnected'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(status, "client_disconnected");
    assert!(estimated, "and says its usage is an estimate");
    assert_totals_agree(&db).await;
}

/// The record ignores a second copy of an event. A budget's counter would not, so it is the one to ask.
#[tokio::test]
async fn a_finished_stream_counts_against_a_budget_once() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    g.budget(&key_id, "1000").await;
    let url = format!("{}/v1/chat/completions", g.base);
    let stream = json!({"model": "pricey", "stream": true, "stream_options": {"include_usage": true},
                        "messages": [{"role": "user", "content": "one two three four"}]});
    for _ in 0..3 {
        let resp = g.client.post(&url).bearer_auth(&key).json(&stream).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.text().await.unwrap();
    }
    settled(&db, Some(&key_id), 3).await;
    let whole = json!({"model": "pricey", "messages": [{"role": "user", "content": "one two three four"}]});
    let resp = g.client.post(&url).bearer_auth(&key).json(&whole).send().await.unwrap();
    assert_eq!(resp.headers()["x-llmvega-key-spend"], "16", "three streams and this request, at $4 each");
}

#[tokio::test]
async fn delivering_events_again_changes_nothing_even_all_at_once() {
    let db = database!();
    let org = {
        let a = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
        db.store.create_org(&a, "O", vec![], json!({})).await.unwrap()
    };
    let started = chrono::Utc::now();
    let events: Vec<lv_store::UsageEvent> = (0..50)
        .map(|n| lv_store::UsageEvent {
            request_id: uuid::Uuid::now_v7(),
            started_at: started + chrono::Duration::microseconds(n),
            ended_at: started + chrono::Duration::seconds(1),
            call_type: "chat".into(),
            status: "success".into(),
            http_status: 200,
            organization_id: Some(org.id),
            provider: Some("openai".into()),
            model_group: Some("m".into()),
            deployment_id: Some("m/openai/x#0".into()),
            prompt_tokens: 3,
            cost: Some(Decimal::from_str("0.1").unwrap()),
            ..Default::default()
        })
        .collect();
    // Overlapping batches, from several writers at once, several times over.
    let mut writers = vec![];
    for round in 0..6 {
        let (store, events) = (db.store.clone(), events.clone());
        writers.push(tokio::spawn(async move {
            let part = if round % 2 == 0 { &events[..35] } else { &events[15..] };
            store.record_usage(part).await.unwrap()
        }));
    }
    let mut first_times = 0;
    for writer in writers {
        first_times += writer.await.unwrap();
    }
    assert_eq!(first_times, 50, "each event was new exactly once");
    let on_record = ledger(&db, None).await;
    assert_eq!((on_record.rows, on_record.distinct), (50, 50));
    assert_eq!(on_record.spend, Decimal::from(5));
    assert_totals_agree(&db).await;
    // And later, whole.
    assert_eq!(db.store.record_usage(&events).await.unwrap(), 0);
    assert_eq!(ledger(&db, None).await, on_record);
    assert_totals_agree(&db).await;
}

#[tokio::test]
async fn small_prices_add_up_exactly() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let assignment = g.budget(&key_id, "100").await;
    let each = Decimal::from_str("0.0000004").unwrap();
    for _ in 0..300 {
        let (status, cost) = g.ask(&key, "tiny").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cost, Some(each));
    }
    let on_record = settled(&db, Some(&key_id), 300).await;
    // In floating point, 300 times 0.0000004 is not 0.00012.
    assert_eq!(on_record.spend, Decimal::from_str("0.00012").unwrap());
    assert_eq!(assignment_spend(&db, &assignment).await, Decimal::from_str("0.00012").unwrap());
    assert_totals_agree(&db).await;
}

#[tokio::test]
async fn every_response_states_the_cost_on_the_record() {
    let db = database!();
    let g = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = g.key().await;
    let body = json!({"model": "pricey", "messages": [{"role": "user", "content": "one two three four"}]});
    let mut stated = vec![];
    for _ in 0..10 {
        let resp = g
            .client
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(&key)
            .json(&body)
            .send()
            .await
            .unwrap();
        let cost = Decimal::from_str(resp.headers()["x-llmvega-response-cost"].to_str().unwrap()).unwrap();
        assert_eq!(cost, Decimal::from(4), "four prompt tokens at $1");
        let id: uuid::Uuid = resp.headers()["x-llmvega-call-id"].to_str().unwrap().parse().unwrap();
        stated.push((id, cost));
    }
    settled(&db, Some(&key_id), 10).await;
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    for (id, cost) in stated {
        let recorded: Decimal = sqlx::query_scalar("SELECT cost FROM request_logs WHERE request_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(recorded, cost, "{id}");
    }
    tx.commit().await.unwrap();
}

/// A way to something that can be cut.
struct Forwarder {
    addr: String,
    up: Arc<AtomicBool>,
    cut: tokio::sync::watch::Sender<u32>,
}

impl Forwarder {
    async fn start(target: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let up = Arc::new(AtomicBool::new(true));
        let (cut, _) = tokio::sync::watch::channel(0);
        let (live, cuts) = (up.clone(), cut.clone());
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                if !live.load(Ordering::SeqCst) {
                    continue;
                }
                let target = target.clone();
                let mut cut = cuts.subscribe();
                tokio::spawn(async move {
                    let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = cut.changed() => {}
                    }
                });
            }
        });
        Self { addr, up, cut }
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::SeqCst);
        if !up {
            self.cut.send_modify(|n| *n += 1);
        }
    }
}

/// The address a `postgres://` or `redis://` URL names.
fn authority(url: &str) -> String {
    let after_scheme = url.split("://").nth(1).unwrap();
    let after_login = after_scheme.rsplit('@').next().unwrap();
    after_login.split('/').next().unwrap().to_string()
}

/// Requests from several clients at once, answering how many were answered 200 and what they cost.
async fn traffic(base: &str, key: &str, count: usize, workers: usize) -> (i64, Decimal) {
    let mut tasks = vec![];
    for worker in 0..workers {
        let (base, key) = (base.to_string(), key.to_string());
        let share = count / workers + usize::from(worker < count % workers);
        tasks.push(tokio::spawn(async move {
            let client = reqwest::Client::new();
            let mut done = (0_i64, Decimal::ZERO);
            for _ in 0..share {
                let (status, cost) = ask_at(&client, &base, &key, "pricey").await;
                assert_eq!(status, StatusCode::OK, "requests must keep working through an outage");
                done.0 += 1;
                done.1 += cost.expect("a whole response states its cost");
            }
            done
        }));
    }
    let mut total = (0, Decimal::ZERO);
    for task in tasks {
        let done = task.await.unwrap();
        total.0 += done.0;
        total.1 += done.1;
    }
    total
}

/// The test the stage is judged on. Two instances share Redis and the database, and take traffic
/// through outages of each in turn and then of both. Then everything returns.
#[tokio::test]
async fn nothing_is_lost_or_counted_twice_through_outages() {
    let db = database!();
    let Ok(redis_url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let redis = Forwarder::start(authority(&redis_url)).await;
    let postgres = Forwarder::start(authority(&db.url)).await;
    let database_url = db.url.replace(&authority(&db.url), &postgres.addr);
    let top = format!("redis: {{url: \"redis://{}\", namespace: t{}}}\n", redis.addr, uuid::Uuid::new_v4().simple());
    let a = Gw::start(&database_url, &top, &new_wal()).await;
    let b = Gw::start(&database_url, &top, &new_wal()).await;
    let (key, key_id) = a.key().await;
    let assignment = a.budget(&key_id, "100000").await;
    // Resolved and cached on both, since neither can read it from the database during an outage.
    assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(b.ask(&key, "pricey").await.0, StatusCode::OK);
    let mut answered = (2_i64, Decimal::from(8));
    let mut add = |more: (i64, Decimal)| {
        answered.0 += more.0;
        answered.1 += more.1;
        answered
    };

    let (one, two) = tokio::join!(traffic(&a.base, &key, 30, 3), traffic(&b.base, &key, 30, 3));
    add(one);
    add(two);
    redis.set_up(false);
    let (one, two) = tokio::join!(traffic(&a.base, &key, 30, 3), traffic(&b.base, &key, 30, 3));
    add(one);
    add(two);
    redis.set_up(true);
    tokio::time::sleep(Duration::from_secs(4)).await;
    postgres.set_up(false);
    let (one, two) = tokio::join!(traffic(&a.base, &key, 30, 3), traffic(&b.base, &key, 30, 3));
    add(one);
    add(two);
    redis.set_up(false);
    let (one, two) = tokio::join!(traffic(&a.base, &key, 30, 3), traffic(&b.base, &key, 30, 3));
    add(one);
    add(two);
    redis.set_up(true);
    postgres.set_up(true);
    let (one, two) = tokio::join!(traffic(&a.base, &key, 20, 2), traffic(&b.base, &key, 20, 2));
    let (requests, spend) = add({
        let mut both = one;
        both.0 += two.0;
        both.1 += two.1;
        both
    });

    let on_record = settled(&db, Some(&key_id), requests).await;
    assert_eq!(on_record.rows, requests, "every request answered is on the record");
    assert_eq!(on_record.distinct, requests, "and only once");
    assert_eq!(on_record.spend, spend, "what clients were told they spent is what was recorded");
    assert_eq!(on_record.prompt_tokens, requests * 4);
    assert_totals_agree(&db).await;
    assert_eq!(assignment_spend(&db, &assignment).await, spend, "the budget's record agrees");
}

/// What was spent while Redis was away reached the record but not the counter. A budget must not
/// forget it.
#[tokio::test]
async fn a_budget_still_counts_what_was_spent_while_redis_was_away() {
    let db = database!();
    let Ok(redis_url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("skipping: LV_TEST_REDIS_URL not set");
        return;
    };
    let redis = Forwarder::start(authority(&redis_url)).await;
    let namespace = format!("t{}", uuid::Uuid::new_v4().simple());
    let top = format!("redis: {{url: \"redis://{}\", namespace: {namespace}}}\n", redis.addr);
    let a = Gw::start(&db.url, &top, &new_wal()).await;
    let b = Gw::start(&db.url, &top, &new_wal()).await;
    let (key, key_id) = a.key().await;
    let assignment = a.budget(&key_id, "20").await;
    let (warm, warm_id) = b.key().await;
    let warm_assignment = b.budget(&warm_id, "1000").await;
    assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK); // $4, with the counter made
    redis.set_up(false);
    for _ in 0..4 {
        assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK); // $20, only in `a`'s memory and the record
    }
    let on_record = settled(&db, Some(&key_id), 5).await;
    assert_eq!(on_record.spend, Decimal::from(20));
    redis.set_up(true);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(assignment_spend(&db, &assignment).await, Decimal::from(20));

    // Until `b` has found Redis again it uses its own count, and this is about what it does after that.
    let mut direct = redis::Client::open(redis_url.as_str()).unwrap().get_multiplexed_async_connection().await.unwrap();
    let mut reached = false;
    for _ in 0..40 {
        assert_eq!(b.ask(&warm, "pricey").await.0, StatusCode::OK);
        let found: Vec<String> = redis::cmd("KEYS")
            .arg(format!("{namespace}:spend:{warm_assignment}:*"))
            .query_async(&mut direct)
            .await
            .unwrap();
        if !found.is_empty() {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(reached, "the other instance never reached Redis again");
    let counters: Vec<String> =
        redis::cmd("KEYS").arg(format!("{namespace}:spend:{assignment}:*")).query_async(&mut direct).await.unwrap();
    let counted: i64 = redis::cmd("GET").arg(&counters[0]).query_async(&mut direct).await.unwrap();
    assert_eq!(counted, 4 * 10_000_000_000, "the counter missed what was spent during the outage");

    // The other instance knows nothing of this but the counter and, once it looks again, the record.
    lv_gateway::forget_cached_limits(&b.state);
    let (status, _) = b.ask(&key, "pricey").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "the counter alone says only $4");
}

/// Creating anything sends a notice that clears other caches. Before cutting the database a test waits
/// that out and asks again, or a late notice takes away the very entry it is relying on.
async fn let_notices_arrive() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// Losing the database is not a reason to stop serving what is already known. Whatever could not be
/// heard about meanwhile, of any kind, is forgotten as soon as the instance can listen again.
#[tokio::test]
async fn known_keys_keep_working_through_a_database_outage_until_it_ends() {
    let db = database!();
    let postgres = Forwarder::start(authority(&db.url)).await;
    let cut_off = db.url.replace(&authority(&db.url), &postgres.addr);
    let a = Gw::start(&cut_off, "", &new_wal()).await;
    let b = Gw::start(&db.url, "", &new_wal()).await;
    let (key, key_id) = b.key().await;
    let (budgeted, budgeted_id) = b.key().await;
    let name = format!("b-{}", uuid::Uuid::new_v4().simple());
    let budget = b.make("/admin/v1/budgets", json!({"name": name, "max_budget": "1000"})).await;
    let budget_path = format!("/admin/v1/budgets/{}", budget["id"].as_str().unwrap());
    b.make(&format!("{budget_path}/assignments"), json!({"entity_type": "key", "entity_id": budgeted_id})).await;
    let_notices_arrive().await;
    assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(a.ask(&budgeted, "pricey").await.0, StatusCode::OK);

    postgres.set_up(false);
    tokio::time::sleep(Duration::from_secs(2)).await;
    for _ in 0..5 {
        assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK);
        assert_eq!(a.ask(&budgeted, "pricey").await.0, StatusCode::OK);
    }

    // Changed where the database can still be reached. The other instance cannot hear of it yet.
    let revoke =
        b.client.delete(format!("{}/admin/v1/keys/{key_id}", b.base)).bearer_auth(MASTER).send().await.unwrap();
    assert!(revoke.status().is_success(), "{}", revoke.status());
    let lower = b
        .client
        .patch(format!("{}{budget_path}", b.base))
        .bearer_auth(MASTER)
        .json(&json!({"max_budget": "1"}))
        .send()
        .await
        .unwrap();
    assert!(lower.status().is_success(), "{}", lower.status());
    assert_eq!(a.ask(&key, "pricey").await.0, StatusCode::OK);
    assert_eq!(a.ask(&budgeted, "pricey").await.0, StatusCode::OK);

    postgres.set_up(true);
    let mut heard = (false, false);
    for _ in 0..200 {
        heard.0 |= a.ask(&key, "pricey").await.0 == StatusCode::UNAUTHORIZED;
        heard.1 |= a.ask(&budgeted, "pricey").await.0 == StatusCode::TOO_MANY_REQUESTS;
        if heard == (true, true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(heard, (true, true), "(revoked key refused, lowered budget applied) after the database came back");
}

/// Instances stop while events wait on disk. Whatever starts next delivers them, once.
#[tokio::test]
async fn events_waiting_on_disk_survive_a_restart() {
    let db = database!();
    let postgres = Forwarder::start(authority(&db.url)).await;
    let database_url = db.url.replace(&authority(&db.url), &postgres.addr);
    let wal = new_wal();
    let first = Gw::start(&database_url, "", &wal).await;
    let (key, key_id) = first.key().await;
    let_notices_arrive().await;
    assert_eq!(first.ask(&key, "pricey").await.0, StatusCode::OK);
    postgres.set_up(false);
    let mut cost = Decimal::from(4);
    for _ in 0..20 {
        let (status, each) = first.ask(&key, "pricey").await;
        assert_eq!(status, StatusCode::OK);
        cost += each.unwrap();
    }
    // Long enough for them to have gone to disk.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let files: Vec<_> = std::fs::read_dir(&wal).unwrap().collect();
    assert!(!files.is_empty(), "the events should be waiting on disk");
    assert_ne!(ledger(&db, Some(&key_id)).await.rows, 21, "and not yet on the record");

    drop(first);
    postgres.set_up(true);
    let second = Gw::start(&db.url, "", &wal).await;
    let on_record = settled(&db, Some(&key_id), 21).await;
    assert_eq!(on_record.rows, 21);
    assert_eq!(on_record.distinct, 21);
    assert_eq!(on_record.spend, cost);
    assert_totals_agree(&db).await;
    drop(second);
}

/// Instances starting together make the same partitions, which without care deadlocks.
#[tokio::test]
async fn instances_making_log_partitions_together_do_not_collide() {
    let db = database!();
    for _ in 0..5 {
        let mut tasks = vec![];
        // Days nobody has made yet, so each round really does create partitions. Each instance has
        // its own pool, as real ones do, so they queue on the database's lock rather than on a
        // shared pool's connections, whose wait times out.
        for _ in 0..8 {
            let store = lv_store::Store::connect(&db.url, 1).await.unwrap().system();
            tasks.push(tokio::spawn(async move { store.maintain_log_partitions(40, 90).await }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        sqlx::query(
            "DO $$ DECLARE t text; BEGIN FOR t IN SELECT c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid \
             WHERE i.inhparent = 'request_logs'::regclass AND c.relname ~ '^request_logs_[0-9]{8}$' LOOP EXECUTE format('DROP TABLE %I', t); END LOOP; END $$",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
async fn what_was_answered_before_shutting_down_is_on_the_record() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let mock = MockProvider::start("mock-key").await;
    let oa = mock.openai_base();
    let wal = new_wal();
    // Written out only once an hour or a thousand at a time: here, only by shutting down.
    let yaml = format!(
        r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 3600000, batch_size: 1000, wal_dir: "{wal}"}}
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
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
    let server = tokio::spawn(lv_gateway::serve_with_shutdown(
        listener,
        state.clone(),
        1 << 20,
        Duration::from_secs(5),
        async {
            rx.await.ok();
        },
    ));
    let client = reqwest::Client::new();
    for _ in 0..3 {
        assert_eq!(ask_at(&client, &base, MASTER, "gpt").await.0, StatusCode::OK);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ledger(&db, None).await.rows, 0, "nothing written out yet");

    tx.send(()).unwrap();
    server.await.unwrap().unwrap();
    let after = ledger(&db, None).await;
    assert_eq!((after.rows, after.distinct, after.successes), (3, 3, 3), "written out on the way down");
    std::fs::remove_dir_all(wal).ok();
}
