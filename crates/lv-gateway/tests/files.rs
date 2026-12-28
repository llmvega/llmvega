//! Files and batches from the outside: files belong to their owner; a batch runs on an OpenAI or
//! Azure OpenAI deployment with its requests' model rewritten there, its results come back as files,
//! and what it used is recorded and counted against budgets at batch prices, once between
//! instances. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode, multipart};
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

struct Gw {
    base: String,
    client: reqwest::Client,
    _mock: Arc<MockProvider>,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str, mock: Arc<MockProvider>, top: &str) -> Self {
        let oa = mock.openai_base();
        let root = oa.trim_end_matches("/v1").to_string();
        let anthropic_batches = format!("http://{}/cloud-batches/anthropic", mock.addr);
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
files: {{batch_poll_secs: 1, max_bytes: 4000}}
{top}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.01", output_cost_per_token: "0.02", input_cost_per_token_batches: "0.005", output_cost_per_token_batches: "0.01"}}}}
  - name: az
    deployments:
      - {{id: az-1, provider: azure, model: my-deployment, api_base: "{root}", api_key: mock-key, api_version: "2024-10-21"}}
  - name: failing
    deployments:
      - {{id: failing-1, provider: openai, model: mock-fail-batch, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{id: claude-1, provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key, prices: {{input_cost_per_token: "0.01", output_cost_per_token: "0.02", input_cost_per_token_batches: "0.005", output_cost_per_token_batches: "0.01"}}}}
  - name: local
    deployments:
      - {{id: local-1, provider: groq, model: m, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#,
            wal = wal.display(),
            an = anthropic_batches,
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
        let mut r = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn ok(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> Value {
        let (s, v) = self.send(method.clone(), path, key, body).await;
        assert!(s.is_success(), "{method} {path}: {s} {v}");
        v
    }

    async fn upload(&self, key: &str, purpose: &str, name: &str, data: Vec<u8>) -> (StatusCode, Value) {
        let form = multipart::Form::new()
            .text("purpose", purpose.to_string())
            .part("file", multipart::Part::bytes(data).file_name(name.to_string()));
        let resp =
            self.client.post(format!("{}/v1/files", self.base)).bearer_auth(key).multipart(form).send().await.unwrap();
        let status = resp.status();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn content(&self, key: &str, id: &str) -> (StatusCode, String) {
        let resp =
            self.client.get(format!("{}/v1/files/{id}/content", self.base)).bearer_auth(key).send().await.unwrap();
        (resp.status(), resp.text().await.unwrap())
    }

    async fn key(&self, body: Value) -> (String, String) {
        let v = self.ok(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await;
        (v["key"].as_str().unwrap().to_string(), v["id"].as_str().unwrap().to_string())
    }

    async fn until_ended(&self, key: &str, id: &str) -> Value {
        for _ in 0..200 {
            let v = self.ok(Method::GET, &format!("/v1/batches/{id}"), key, None).await;
            if v["usage"].is_object() {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("batch {id} never settled");
    }

    async fn batches_logged(&self) -> Vec<Value> {
        let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", MASTER, None).await;
        v["data"].as_array().unwrap().iter().filter(|r| r["call_type"] == "batch").cloned().collect()
    }
}

fn lines(model: &str, texts: &[&str]) -> Vec<u8> {
    let mut out = String::new();
    for (i, t) in texts.iter().enumerate() {
        out.push_str(
            &json!({"custom_id": format!("req-{i}"), "method": "POST", "url": "/v1/chat/completions",
                    "body": {"model": model, "messages": [{"role": "user", "content": t}]}})
            .to_string(),
        );
        out.push('\n');
    }
    out.into_bytes()
}

#[tokio::test]
async fn files_belong_to_whoever_uploaded_them() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g = Gw::start(&db.url, mock, "").await;
    let (key, _) = g.key(json!({})).await;
    let (other, _) = g.key(json!({})).await;
    let (s, file) = g.upload(&key, "user_data", "notes.txt", b"hello file".to_vec()).await;
    assert_eq!(s, StatusCode::OK, "{file}");
    let id = file["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("file-lv-"));
    assert_eq!((file["bytes"].as_i64(), file["purpose"].as_str()), (Some(10), Some("user_data")));
    assert_eq!(g.content(&key, &id).await, (StatusCode::OK, "hello file".to_string()));
    let listed = g.ok(Method::GET, "/v1/files", &key, None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    // Someone else's key sees nothing of it.
    assert_eq!(g.send(Method::GET, &format!("/v1/files/{id}"), &other, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.content(&other, &id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.ok(Method::GET, "/v1/files", &other, None).await["data"], json!([]));
    assert_eq!(g.send(Method::DELETE, &format!("/v1/files/{id}"), &other, None).await.0, StatusCode::NOT_FOUND);
    // What is refused.
    assert_eq!(g.upload(&key, "nonsense", "a", b"x".to_vec()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        g.upload(&key, "user_data", "big", vec![b'x'; 5000]).await.0,
        StatusCode::BAD_REQUEST,
        "over files.max_bytes"
    );
    let (s, v) = g.upload(&key, "batch", "bad.jsonl", b"{\"custom_id\": \"a\"}\n".to_vec()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a batch file is checked when it arrives: {v}");
    // Deleted, it is gone.
    assert_eq!(g.ok(Method::DELETE, &format!("/v1/files/{id}"), &key, None).await["deleted"], true);
    assert_eq!(g.content(&key, &id).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_batch_runs_on_openai_and_its_results_and_spend_come_back_once() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    // Two instances follow batches up; the batch is settled once.
    let g = Gw::start(&db.url, mock.clone(), "").await;
    let other = Gw::start(&db.url, mock.clone(), "").await;
    let (key, key_id) = g.key(json!({})).await;
    let (_, file) = g.upload(&key, "batch", "in.jsonl", lines("gpt", &["one two", "three four five"])).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions", "completion_window": "24h", "metadata": {"job": "nightly"}})),
        )
        .await;
    let id = batch["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("batch_lv_"), "{batch}");
    assert_eq!(batch["status"], "validating");
    assert_eq!(batch["request_counts"]["total"], 2);
    assert_eq!(batch["metadata"]["job"], "nightly");
    // A budget the batch will use up, to see that its spend counts.
    let budget =
        g.ok(Method::POST, "/admin/v1/budgets", MASTER, Some(json!({"name": "tiny", "max_budget": "0.05"}))).await;
    g.ok(
        Method::POST,
        &format!("/admin/v1/budgets/{}/assignments", budget["id"].as_str().unwrap()),
        MASTER,
        Some(json!({"entity_type": "key", "entity_id": key_id})),
    )
    .await;

    let done = g.until_ended(&key, &id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["request_counts"]["completed"], 2);
    let out = done["output_file_id"].as_str().unwrap();
    assert!(out.starts_with("file-lv-"), "the results are a file of ours: {done}");
    let (s, results) = g.content(&key, out).await;
    assert_eq!(s, StatusCode::OK);
    assert!(results.contains("\"custom_id\":\"req-1\"") && results.contains("Echo: three four five"), "{results}");
    assert!(results.contains("\"model\":\"mock-a\""), "each request went with the deployment's model: {results}");
    // Usage: (2 + 3) words in, (3 + 4) out; at batch prices 5 * 0.005 + 7 * 0.01 = 0.095.
    assert_eq!(
        (done["usage"]["prompt_tokens"].as_u64(), done["usage"]["completion_tokens"].as_u64()),
        (Some(5), Some(7))
    );
    assert_eq!(done["usage"]["cost"], "0.095", "{done}");
    // Recorded once, between both instances.
    let mut logged = vec![];
    for _ in 0..100 {
        logged = g.batches_logged().await;
        if !logged.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let logged_after = g.batches_logged().await;
    assert_eq!(logged_after.len(), 1, "{logged:?}");
    assert_eq!(logged_after[0]["prompt_tokens"], 5);
    assert_eq!(logged_after[0]["cost"].as_str().map(|c| c.parse::<f64>().unwrap()), Some(0.095));
    // And counted against the key's budget: it is now used up.
    let (s, v) = g
        .send(
            Method::POST,
            "/v1/chat/completions",
            &key,
            Some(json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]})),
        )
        .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    drop(other);
}

#[tokio::test]
async fn a_batch_runs_on_azure_and_failed_requests_come_back_as_an_errors_file() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g = Gw::start(&db.url, mock, "").await;
    let (key, _) = g.key(json!({})).await;
    let (_, file) = g.upload(&key, "batch", "in.jsonl", lines("az", &["hello"])).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions"})),
        )
        .await;
    let done = g.until_ended(&key, batch["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "completed", "{done}");
    let (_, results) = g.content(&key, done["output_file_id"].as_str().unwrap()).await;
    assert!(results.contains("\"model\":\"my-deployment\""), "the Azure deployment's name: {results}");

    let (_, file) = g.upload(&key, "batch", "in.jsonl", lines("failing", &["a", "b"])).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions"})),
        )
        .await;
    let done = g.until_ended(&key, batch["id"].as_str().unwrap()).await;
    assert!(done["output_file_id"].is_null(), "{done}");
    let (_, errors) = g.content(&key, done["error_file_id"].as_str().unwrap()).await;
    assert_eq!(errors.lines().count(), 2, "{errors}");
    assert_eq!(done["usage"]["requests_failed"], 2);
}

#[tokio::test]
async fn a_batch_runs_on_anthropic_under_the_callers_own_ids() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g = Gw::start(&db.url, mock, "").await;
    let (key, _) = g.key(json!({})).await;
    // Ids Anthropic would refuse: spaces, slashes, and longer than 64.
    let long = "x".repeat(80);
    let ids = ["first one", "second/one", long.as_str()];
    let texts = ["hello", "please fail", "bye"];
    let file: String = ids
        .iter()
        .zip(texts)
        .map(|(id, t)| {
            json!({"custom_id": id, "method": "POST", "url": "/v1/chat/completions",
                   "body": {"model": "claude", "max_tokens": 50, "messages": [{"role": "user", "content": t}]}})
            .to_string()
                + "\n"
        })
        .collect();
    let (_, file) = g.upload(&key, "batch", "in.jsonl", file.into_bytes()).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions"})),
        )
        .await;
    assert_eq!(batch["status"], "in_progress", "{batch}");
    let done = g.until_ended(&key, batch["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["request_counts"], json!({"total": 3, "completed": 2, "failed": 1}));
    let (_, results) = g.content(&key, done["output_file_id"].as_str().unwrap()).await;
    let results: Vec<Value> = results.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    // In the order asked, under the caller's ids, as chat completions.
    assert_eq!(results.iter().map(|r| r["custom_id"].clone()).collect::<Vec<_>>(), vec![json!(ids[0]), json!(ids[2])]);
    assert_eq!(results[0]["response"]["body"]["object"], "chat.completion");
    assert_eq!(results[0]["response"]["body"]["choices"][0]["message"]["content"], "echo: hello");
    let (_, errors) = g.content(&key, done["error_file_id"].as_str().unwrap()).await;
    let error: Value = serde_json::from_str(errors.lines().next().unwrap()).unwrap();
    assert_eq!((error["custom_id"].clone(), error["response"]["status_code"].clone()), (json!(ids[1]), json!(400)));
    // Two answered requests, at batch prices: 20 input tokens at 0.005 and 10 output at 0.01.
    assert_eq!(done["usage"]["prompt_tokens"], 20);
    assert_eq!(done["usage"]["cost"], "0.2");
    // The request log is written in the background.
    let mut logged = Vec::new();
    for _ in 0..100 {
        logged = g.batches_logged().await;
        if !logged.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(logged.len(), 1);
}

#[tokio::test]
async fn an_anthropic_batch_can_be_cancelled() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g = Gw::start(&db.url, mock, "").await;
    let (key, _) = g.key(json!({})).await;
    let (_, file) = g.upload(&key, "batch", "in.jsonl", lines("claude", &["a", "b"])).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions"})),
        )
        .await;
    let id = batch["id"].as_str().unwrap();
    let cancelling = g.ok(Method::POST, &format!("/v1/batches/{id}/cancel"), &key, None).await;
    assert_eq!(cancelling["status"], "cancelling", "{cancelling}");
    let done = g.until_ended(&key, id).await;
    assert_eq!(done["status"], "cancelled", "{done}");
    assert!(done["output_file_id"].is_null(), "{done}");
    let (_, errors) = g.content(&key, done["error_file_id"].as_str().unwrap()).await;
    assert!(errors.lines().all(|l| l.contains("batch_cancelled")), "{errors}");
    assert_eq!(done["usage"]["cost"], "0");
}

#[tokio::test]
async fn batches_that_cannot_run_as_asked_are_refused() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g =
        Gw::start(&db.url, mock, "guardrails: [{name: g, kind: builtin, models: [az], builtin: {secrets: {}}}]").await;
    let (key, _) = g.key(json!({})).await;
    let (narrow, _) = g.key(json!({"models": ["az"]})).await;
    let create = |file: &Value, endpoint: &str| json!({"input_file_id": file["id"], "endpoint": endpoint});
    let mixed = [("a", "gpt"), ("b", "claude")]
        .iter()
        .map(|(id, model)| {
            json!({"custom_id": id, "method": "POST", "url": "/v1/chat/completions", "body": {"model": model, "messages": []}})
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (_, mixed) = g.upload(&key, "batch", "mixed.jsonl", mixed.into_bytes()).await;
    let (s, v) = g.send(Method::POST, "/v1/batches", &key, Some(create(&mixed, "/v1/chat/completions"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("same model"), "{v}");
    let (_, local) = g.upload(&key, "batch", "l.jsonl", lines("local", &["a"])).await;
    let (s, v) = g.send(Method::POST, "/v1/batches", &key, Some(create(&local, "/v1/chat/completions"))).await;
    assert_eq!(s.as_u16() / 100, 4, "{v}");
    assert!(v.to_string().contains("Anthropic, Bedrock or Vertex AI"), "{v}");
    let (_, claude_embed) = g
        .upload(
            &key,
            "batch",
            "ce.jsonl",
            json!({"custom_id": "e", "method": "POST", "url": "/v1/embeddings", "body": {"model": "claude", "input": "x"}})
                .to_string()
                .into_bytes(),
        )
        .await;
    let (s, v) = g.send(Method::POST, "/v1/batches", &key, Some(create(&claude_embed, "/v1/embeddings"))).await;
    assert_eq!(s.as_u16() / 100, 4, "{v}");
    assert!(v.to_string().contains("chat completions only"), "{v}");
    let (_, gpt) = g.upload(&key, "batch", "g.jsonl", lines("gpt", &["a"])).await;
    let (s, _) = g.send(Method::POST, "/v1/batches", &key, Some(create(&gpt, "/v1/embeddings"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "its requests call another endpoint");
    let (_, notes) = g.upload(&key, "user_data", "n.txt", b"x".to_vec()).await;
    let (s, _) = g.send(Method::POST, "/v1/batches", &key, Some(create(&notes, "/v1/chat/completions"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "not a batch file");
    let (_, gpt_narrow) = g.upload(&narrow, "batch", "g.jsonl", lines("gpt", &["a"])).await;
    let (s, v) = g.send(Method::POST, "/v1/batches", &narrow, Some(create(&gpt_narrow, "/v1/chat/completions"))).await;
    assert!(s.is_client_error(), "a model this key may not use: {v}");
    let (_, az) = g.upload(&key, "batch", "a.jsonl", lines("az", &["a"])).await;
    let (s, v) = g.send(Method::POST, "/v1/batches", &key, Some(create(&az, "/v1/chat/completions"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("guardrails apply"), "{v}");
}

#[tokio::test]
async fn a_batch_can_be_cancelled() {
    let db = database!();
    let mock = Arc::new(MockProvider::start("mock-key").await);
    let g = Gw::start(&db.url, mock, "").await;
    let (key, _) = g.key(json!({})).await;
    let (_, file) = g.upload(&key, "batch", "in.jsonl", lines("gpt", &["a"])).await;
    let batch = g
        .ok(
            Method::POST,
            "/v1/batches",
            &key,
            Some(json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions"})),
        )
        .await;
    let id = batch["id"].as_str().unwrap();
    let cancelling = g.ok(Method::POST, &format!("/v1/batches/{id}/cancel"), &key, None).await;
    assert_eq!(cancelling["status"], "cancelling", "{cancelling}");
    let done = g.until_ended(&key, id).await;
    assert_eq!(done["status"], "cancelled", "{done}");
    assert_eq!(done["usage"]["cost"], "0", "nothing ran, so nothing to pay");
    // Someone else's cannot be cancelled, or seen.
    let (other, _) = g.key(json!({})).await;
    assert_eq!(g.send(Method::POST, &format!("/v1/batches/{id}/cancel"), &other, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.ok(Method::GET, "/v1/batches", &other, None).await["data"], json!([]));
    assert_eq!(g.ok(Method::GET, "/v1/batches", &key, None).await["data"].as_array().unwrap().len(), 1);
}
