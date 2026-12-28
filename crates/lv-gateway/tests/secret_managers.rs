//! Secret managers end to end: a configuration read from one, deployments' credentials followed
//! while running, and keys' secrets kept in one when keys are made and rotated. Vault stands in for
//! all four kinds here; each kind's own API is tested in `lv-secrets`. The tests that need a
//! database skip themselves when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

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
    state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

fn yaml(mock: &MockProvider, auth: &str, database: Option<&str>, vault_token: &str) -> String {
    let database =
        database.map(|url| format!("database: {{url: \"{url}\", max_connections: 5}}\n")).unwrap_or_default();
    format!(
        r#"
secret_managers:
  - name: vault
    kind: hashicorp_vault
    refresh_secs: 10
    vault: {{address: "http://{addr}/vault", token: {vault_token}}}
auth:
  master_key: ${{secret:vault:gw/master#key}}
  key_pepper: {PEPPER}
{auth}
{database}
model_groups:
  - name: gpt
    deployments:
      - provider: openai
        model: mock-gpt
        api_base: "{oa}"
        api_key: ${{secret:vault:llm/openai#key}}
        headers: {{x-tenant: "${{secret:vault:llm/tenant}}"}}
routing:
  retry_backoff_ms: 1
  num_retries: 0
"#,
        addr = mock.addr,
        oa = mock.openai_base(),
    )
}

fn seed(mock: &MockProvider) {
    mock.state.put_secret("vault:secret/gw/master", json!({"key": MASTER}).to_string());
    mock.state.put_secret("vault:secret/llm/openai", json!({"key": "mock-key", "org": "unused"}).to_string());
    mock.state.put_secret("vault:secret/llm/tenant", json!({"value": "tenant-1"}).to_string());
}

impl Gw {
    async fn start(src: &str) -> Self {
        let cfg = lv_gateway::config_from_yaml(src, &|_| None).await.unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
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
        Self { base, client: reqwest::Client::new(), state, _shutdown: tx }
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

    async fn chat(&self, key: &str) -> StatusCode {
        let body = json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]});
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await.0
    }
}

fn tenants_sent(mock: &MockProvider) -> Vec<String> {
    mock.state
        .requests()
        .into_iter()
        .filter(|r| r.path.contains("chat/completions"))
        .filter_map(|r| r.headers.get("x-tenant").cloned())
        .collect()
}

#[tokio::test]
async fn credentials_come_from_a_secret_manager_and_follow_its_changes() {
    let mock = MockProvider::start("mock-key").await;
    seed(&mock);
    let g = Gw::start(&yaml(&mock, "", None, "mock-root")).await;

    // The master key came from Vault, and so did the deployment's key and header.
    assert_eq!(g.chat(MASTER).await, StatusCode::OK);
    assert_eq!(g.chat("sk-not-the-master-key-0000").await, StatusCode::UNAUTHORIZED);
    let sent = mock.state.requests().into_iter().find(|r| r.path.contains("chat/completions")).unwrap();
    assert_eq!(sent.headers["authorization"], "Bearer mock-key");
    assert_eq!(tenants_sent(&mock), ["tenant-1"]);

    // Changed in Vault: used once its refresh is due, without a restart.
    mock.state.put_secret("vault:secret/llm/tenant", json!({"value": "tenant-2"}).to_string());
    assert_eq!(g.chat(MASTER).await, StatusCode::OK);
    assert_eq!(tenants_sent(&mock).last().unwrap(), "tenant-1", "not yet due");
    tokio::time::sleep(Duration::from_millis(10_100)).await;
    let mut latest = String::new();
    for _ in 0..50 {
        assert_eq!(g.chat(MASTER).await, StatusCode::OK, "no call waits on, or fails for, the refresh");
        latest = tenants_sent(&mock).last().unwrap().clone();
        if latest == "tenant-2" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(latest, "tenant-2");

    // Vault becomes unreadable: what was read goes on being used.
    mock.state.delete_secret("vault:secret/llm/tenant");
    tokio::time::sleep(Duration::from_millis(10_100)).await;
    for _ in 0..5 {
        assert_eq!(g.chat(MASTER).await, StatusCode::OK);
    }
    assert_eq!(tenants_sent(&mock).last().unwrap(), "tenant-2");
}

#[tokio::test]
async fn a_secret_that_cannot_be_read_stops_the_start_and_says_which() {
    let mock = MockProvider::start("mock-key").await;
    seed(&mock);
    mock.state.delete_secret("vault:secret/gw/master");
    let err = lv_gateway::config_from_yaml(&yaml(&mock, "", None, "mock-root"), &|_| None).await.unwrap_err();
    assert!(err.contains("${secret:vault:gw/master}") && err.contains("no such secret"), "{err}");

    // A deployment's credentials are read before the start too.
    seed(&mock);
    mock.state.delete_secret("vault:secret/llm/openai");
    let cfg = lv_gateway::config_from_yaml(&yaml(&mock, "", None, "mock-root"), &|_| None).await.unwrap();
    let err = AppState::from_config(&cfg).await.err().unwrap();
    assert!(err.contains("deployments' credentials") && err.contains("llm/openai"), "{err}");

    // Vault refusing is said as such, and nothing of the secrets appears.
    seed(&mock);
    let err = lv_gateway::config_from_yaml(&yaml(&mock, "", None, "bad-token"), &|_| None).await.unwrap_err();
    assert!(err.contains("403") && err.contains("permission denied") && !err.contains(MASTER), "{err}");

    // A reference to a manager nobody configured is a mistake in the file.
    let src = yaml(&mock, "", None, "mock-root").replace("${secret:vault:llm/tenant}", "${secret:elsewhere:x}");
    let err = lv_gateway::config_from_yaml(&src, &|_| None).await.unwrap_err();
    assert!(err.contains("model_groups[0].deployments[0].headers.x-tenant") && err.contains("`elsewhere`"), "{err}");

    // Without a gateway to read them, references outside deployments' credentials cannot be used.
    let err = lv_config::Config::from_yaml(&yaml(&mock, "", None, "mock-root"), &|_| None).unwrap_err().to_string();
    assert!(err.contains("auth.master_key") && err.contains("has not been read"), "{err}");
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

fn stored(mock: &MockProvider, name: &str) -> Vec<String> {
    mock.state
        .secret_versions(&format!("vault:secret/{name}"))
        .iter()
        .map(|v| serde_json::from_str::<Value>(v).unwrap()["value"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn keys_are_kept_in_a_secret_manager_when_made_and_rotated() {
    let db = database!();
    let mock = MockProvider::start("mock-key").await;
    seed(&mock);
    let storage = "  key_storage: {manager: vault, name: \"llmvega/keys/{key_id}\"}\n";
    let g = Gw::start(&yaml(&mock, storage, Some(&db.url), "mock-root")).await;

    let (status, made) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"name": "svc"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let (id, key) = (made["id"].as_str().unwrap().to_string(), made["key"].as_str().unwrap().to_string());
    assert_eq!(stored(&mock, &format!("llmvega/keys/{id}")), std::slice::from_ref(&key));
    assert_eq!(g.chat(&key).await, StatusCode::OK);

    let (status, rotated) = g.call(Method::POST, &format!("/admin/v1/keys/{id}:rotate"), MASTER, None).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let new = rotated["key"].as_str().unwrap().to_string();
    assert_eq!(stored(&mock, &format!("llmvega/keys/{id}")), [key.clone(), new.clone()]);
    assert_eq!(g.chat(&new).await, StatusCode::OK);

    // Once the manager refuses, keys are neither made nor rotated, and nothing changes.
    mock.state.put_secret("vault:secret/gw/broken", json!({"key": "x"}).to_string());
    let broken = yaml(&mock, storage, Some(&db.url), "mock-root").replace(
        "  key_storage: {manager: vault",
        "  key_storage: {manager: refuses",
    ).replace(
        "secret_managers:\n",
        "secret_managers:\n  - {name: refuses, kind: hashicorp_vault, vault: {address: \"http://ADDR/vault\", token: bad-token}}\n",
    ).replace("ADDR", &mock.addr.to_string());
    let b = Gw::start(&broken).await;
    let (status, problem) = b.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"name": "lost"}))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{problem}");
    assert!(problem.to_string().contains("permission denied"), "{problem}");
    let (_, listed) = b.call(Method::GET, "/admin/v1/keys?name=lost", MASTER, None).await;
    assert_eq!(listed["data"].as_array().map(Vec::len), Some(0), "not kept: {listed}");
    let (status, _) = b.call(Method::POST, &format!("/admin/v1/keys/{id}:rotate"), MASTER, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(b.chat(&new).await, StatusCode::OK, "the key keeps its secret");
    drop(b);
    drop(g);
    drop(db);
}

#[tokio::test]
async fn scheduled_rotation_sends_new_secrets_to_secret_managers() {
    let db = database!();
    let mock = MockProvider::start("mock-key").await;
    seed(&mock);
    let auth = "  key_rotation: {secret_manager: {manager: vault, name: \"rotated/{key_id}\"}}\n  key_storage: {manager: vault, name: \"keys/{key_id}\"}\n";
    let g = Gw::start(&yaml(&mock, auth, Some(&db.url), "mock-root")).await;
    let (_, made) =
        g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"name": "svc", "rotation_interval": "30d"}))).await;
    let (id, old) = (made["id"].as_str().unwrap().to_string(), made["key"].as_str().unwrap().to_string());

    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query(&format!("UPDATE api_keys SET next_rotation_at = now() - interval '1 minute' WHERE id = '{id}'"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // A claim skips rows locked at that moment, so as the scheduler would, this goes round again.
    for _ in 0..100 {
        lv_gateway::run_key_maintenance(&g.state).await;
        if !stored(&mock, &format!("rotated/{id}")).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let rotated = stored(&mock, &format!("rotated/{id}"));
    assert_eq!(rotated.len(), 1);
    let new = rotated[0].clone();
    assert_ne!(new, old);
    assert_eq!(stored(&mock, &format!("keys/{id}")), [old.clone(), new.clone()], "where keys are kept, too");
    assert_eq!(g.chat(&new).await, StatusCode::OK);
    let (_, after) = g.call(Method::GET, &format!("/admin/v1/keys/{id}"), MASTER, None).await;
    assert_eq!(after["rotation_count"], 1);
    drop(g);
    drop(db);
}
