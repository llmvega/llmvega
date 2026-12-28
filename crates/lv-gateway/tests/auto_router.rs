//! Auto-routers end to end: a semantic router choosing by example phrases, embedded with
//! the mock provider's bag-of-words model; a complexity router choosing by tier; the default when
//! nothing is chosen; and a key that may use the router but not the model it chose. The last is
//! skipped when `LV_TEST_DATABASE_URL` is unset.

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
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

const ROUTERS: &str = r#"
auto_routers:
  - name: auto
    kind: semantic
    default: general
    embedding_model: embed
    threshold: 0.4
    routes:
      - model: coder
        utterances: ["write a python function", "fix this rust compile error", "refactor my javascript code"]
      - model: writer
        utterances: ["write a poem about the sea", "draft a short story", "compose song lyrics"]
  - name: by-effort
    kind: complexity
    default: general
    tiers: {simple: small, complex: large, reasoning: thinker}
"#;

impl Gw {
    async fn start(database: Option<&TestDb>) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let group = |name: &str| {
            format!(
                "  - name: {name}\n    deployments:\n      - {{id: {name}-1, provider: openai, model: mock-{name}, api_base: \"{oa}\", api_key: mock-key}}\n"
            )
        };
        let mut groups = String::new();
        for name in ["general", "coder", "writer", "small", "large", "thinker"] {
            groups.push_str(&group(name));
        }
        groups.push_str(&format!(
            "  - name: embed\n    deployments:\n      - {{id: embed-1, provider: openai, model: mock-words, api_base: \"{oa}\", api_key: mock-key}}\n"
        ));
        let db =
            database.map_or(String::new(), |db| format!("database: {{url: \"{}\", max_connections: 5}}\n", db.url));
        let yaml = format!(
            "auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}\n{db}routing: {{retry_backoff_ms: 1, num_retries: 0}}\nmodel_groups:\n{groups}{ROUTERS}"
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

    async fn call(
        &self,
        method: Method,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, Option<String>) {
        let mut r = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let group = resp.headers().get("x-llmvega-model-group").and_then(|v| v.to_str().ok()).map(String::from);
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)), group)
    }

    /// The model group a chat to `model` went to.
    async fn routed(&self, key: &str, model: &str, text: &str) -> String {
        let body = json!({"model": model, "messages": [{"role": "user", "content": text}]});
        let (status, answer, group) = self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        group.expect("the group header")
    }

    fn embedding_calls(&self) -> usize {
        self.mock.state.requests().iter().filter(|r| r.body["model"] == "mock-words").count()
    }
}

#[tokio::test]
async fn a_semantic_router_goes_to_the_route_a_prompt_resembles() {
    let g = Gw::start(None).await;
    let (_, models, _) = g.call(Method::GET, "/v1/models", MASTER, None).await;
    let ids: Vec<&str> = models["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
    assert!(ids.contains(&"auto") && ids.contains(&"by-effort"), "{ids:?}");
    assert_eq!(g.routed(MASTER, "auto", "please fix this rust compile error in my code").await, "coder");
    // The examples are embedded once (one call per route), then only each prompt.
    let after_first = g.embedding_calls();
    assert_eq!(after_first, 3);
    assert_eq!(g.routed(MASTER, "auto", "write a poem about the moon").await, "writer");
    assert_eq!(g.embedding_calls(), after_first + 1);
    // Nothing close enough, and no prompt text at all, go to the default.
    assert_eq!(g.routed(MASTER, "auto", "zebra quantum marmalade").await, "general");
    let body = json!({"model": "auto", "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}]}]});
    let (_, _, group) = g.call(Method::POST, "/v1/chat/completions", MASTER, Some(body)).await;
    assert_eq!(group.as_deref(), Some("general"));
}

#[tokio::test]
async fn a_complexity_router_goes_to_its_tiers_model() {
    let g = Gw::start(None).await;
    assert_eq!(g.routed(MASTER, "by-effort", "What is the capital of France?").await, "small");
    let hard = "Design a distributed database schema and explain the concurrency algorithm:\n```sql\nselect 1\n```";
    assert_eq!(g.routed(MASTER, "by-effort", hard).await, "large");
    assert_eq!(g.routed(MASTER, "by-effort", "Prove that there are infinitely many primes.").await, "thinker");
    // The medium tier has no model of its own, so it goes to the default.
    assert_eq!(g.routed(MASTER, "by-effort", "Fix this: ```let x = 1```").await, "general");
    // Nothing was embedded for it.
    assert_eq!(g.embedding_calls(), 0);
}

#[tokio::test]
async fn a_router_cannot_send_a_caller_where_their_key_may_not_go() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let g = Gw::start(Some(&db)).await;
    let (status, made, _) =
        g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["by-effort", "small"]}))).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let key = made["key"].as_str().unwrap();
    assert_eq!(g.routed(key, "by-effort", "What is the capital of France?").await, "small");
    let body = json!({"model": "by-effort", "messages": [{"role": "user", "content": "Prove that 2 + 2 = 4."}]});
    let (status, answer, _) = g.call(Method::POST, "/v1/chat/completions", key, Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert!(answer["error"]["message"].as_str().unwrap().contains("auto-router `by-effort`"), "{answer}");
    // Nor may a key without the router use it.
    let (_, other, _) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["small"]}))).await;
    let body = json!({"model": "by-effort", "messages": [{"role": "user", "content": "hi"}]});
    let (status, _, _) = g.call(Method::POST, "/v1/chat/completions", other["key"].as_str().unwrap(), Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[test]
fn a_router_is_checked_when_the_file_is_read() {
    let base = "auth: {master_key: sk-master-0123456789abcdef, key_pepper: test-pepper-0123456789abcdef-0123456789}\nmodel_groups:\n  - name: a\n    deployments: [{provider: openai, model: m, api_key: k}]\n";
    let bad = [
        ("auto_routers: [{name: a, kind: complexity, default: a, tiers: {simple: a}}]", "has this name already"),
        ("auto_routers: [{name: r, kind: semantic, default: a, routes: [{model: a, utterances: [x]}]}]", "needs one"),
        ("auto_routers: [{name: r, kind: semantic, default: a, embedding_model: a, routes: []}]", "at least one"),
        (
            "auto_routers: [{name: r, kind: semantic, default: a, embedding_model: a, threshold: 2, routes: [{model: a, utterances: [x]}]}]",
            "from -1 to 1",
        ),
        ("auto_routers: [{name: r, kind: complexity, default: a}]", "at least one tier"),
        (
            "auto_routers: [{name: r, kind: complexity, default: a, tiers: {simple: a}}, {name: r, kind: complexity, default: a, tiers: {simple: a}}]",
            "named twice",
        ),
    ];
    for (routers, want) in bad {
        let err = Config::from_yaml(&format!("{base}{routers}\n"), &|_| None).unwrap_err().to_string();
        assert!(err.contains(want), "{routers}: {err}");
    }
    Config::from_yaml(
        &format!("{base}auto_routers: [{{name: r, kind: complexity, default: a, tiers: {{simple: a}}}}]\n"),
        &|_| None,
    )
    .unwrap();
}
