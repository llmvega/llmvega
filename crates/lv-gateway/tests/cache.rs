//! The response cache from the outside. What matters most is what it must not do: hand one tenant
//! another's answer, get a request past a check, keep a failure or part of an answer, or fail a request
//! because the cache did. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode, header::HeaderMap};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SCRAPER: &str = "scrape-token-0123456789";
const ON: &str = "cache: {enabled: true}\n";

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
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn hit(&self) -> bool {
        self.header("x-llmvega-cache-hit") == Some("true")
    }
}

impl Gw {
    async fn start(url: Option<&str>, top: &str) -> Self {
        Self::start_with(url, top, "").await
    }

    /// `pricey` costs a dollar a token in. `top` is more configuration, and `groups` more model groups.
    async fn start_with(url: Option<&str>, top: &str, groups: &str) -> Self {
        Self::start_full(url, top, groups, true).await
    }

    /// Without background tasks there is no listening for changes, so this instance knows only what it did.
    async fn start_full(url: Option<&str>, top: &str, groups: &str, background: bool) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let (oa, an) = (mock.openai_base(), mock.anthropic_base());
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let database = url.map_or(String::new(), |u| format!("database: {{url: \"{u}\", max_connections: 5}}"));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
{database}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
metrics: {{enabled: true, bearer_token: {SCRAPER}}}
{top}
model_groups:
  - name: pricey
    deployments:
      - {{id: pricey-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: other
    deployments:
      - {{id: other-1, provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key}}
  - name: broken
    deployments:
      - {{id: broken-1, provider: openai, model: mock-fail-500, api_base: "{oa}", api_key: mock-key}}
  - name: cut-short
    deployments:
      - {{id: cut-1, provider: openai, model: mock-midfail, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{id: slow-1, provider: openai, model: mock-slow-3000, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{id: claude-1, provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: gem
    deployments:
      - {{id: gem-1, provider: gemini, model: mock-gemini, api_base: "{an}", api_key: mock-key}}
  - name: reranker
    deployments:
      - {{id: rerank-1, provider: cohere, model: mock-rerank, api_base: "{an}", api_key: mock-key}}
  - name: embedder
    deployments:
      - {{id: embed-1, provider: openai, model: mock-embed, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "1", output_cost_per_token: "0"}}}}
  - name: eu-only
    deployments:
      - {{id: eu-1, provider: openai, model: mock-eu, api_base: "{oa}", api_key: mock-key, region: eu-west-1}}
{groups}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#,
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
        Self { base, client: reqwest::Client::new(), mock, _state: state, _shutdown: tx }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        key: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Answer {
        let mut request = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        Answer { status, headers, text: response.text().await.unwrap() }
    }

    fn body(model: &str, extra: Value) -> Value {
        let mut body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    }

    async fn ask(&self, key: &str, model: &str, extra: Value) -> Answer {
        self.send(Method::POST, "/v1/chat/completions", key, Some(Self::body(model, extra)), &[]).await
    }

    /// Asks, and insists on an answer.
    async fn fine(&self, key: &str, model: &str, extra: Value) -> Answer {
        let answer = self.ask(key, model, extra).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        answer
    }

    fn calls(&self) -> usize {
        self.mock.state.request_count()
    }

    /// Storing happens just after answering, so a test that wants a hit waits for it.
    async fn settled(&self) {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    async fn admin(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let answer = self.send(method, path, key, body, &[]).await;
        let json = answer.json();
        (answer.status, json)
    }

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.admin(Method::POST, path, key, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    async fn get(&self, path: &str, key: &str) -> Value {
        let (s, v) = self.admin(Method::GET, path, key, None).await;
        assert_eq!(s, StatusCode::OK, "GET {path}: {v}");
        v
    }

    async fn key(&self, body: Value) -> String {
        self.make("/admin/v1/keys", MASTER, body).await["key"].as_str().unwrap().to_string()
    }

    async fn team(&self, name: &str) -> String {
        self.make("/admin/v1/teams", MASTER, json!({"name": name})).await["id"].as_str().unwrap().to_string()
    }

    async fn scrape(&self) -> String {
        let response = self.client.get(format!("{}/metrics", self.base)).bearer_auth(SCRAPER).send().await.unwrap();
        response.text().await.unwrap()
    }

    async fn recorded(&self, count: usize) -> Vec<Value> {
        let mut seen = vec![];
        for _ in 0..500 {
            seen = self.get("/admin/v1/requests?limit=200", MASTER).await["data"].as_array().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} requests recorded, wanted {count}", seen.len());
    }
}

fn money(value: &Value) -> f64 {
    value.as_str().unwrap_or_else(|| panic!("not an amount: {value}")).parse().unwrap()
}

fn temporary(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("lv-cache-e2e-{name}-{}", Uuid::new_v4().simple()))
}

// ---------------------------------------------------------------------------------------------
// Hits and misses
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_same_question_is_answered_once() {
    let g = Gw::start(None, ON).await;
    let first = g.fine(MASTER, "pricey", json!({})).await;
    assert_eq!(first.header("x-llmvega-cache-hit"), Some("false"));
    let key = first.header("x-llmvega-cache-key").unwrap().to_string();
    assert!(key.starts_with("master/"), "{key}");
    g.settled().await;

    let second = g.fine(MASTER, "pricey", json!({})).await;
    assert!(second.hit());
    assert_eq!(second.text, first.text, "the very same answer");
    assert_eq!(second.header("x-llmvega-cache-key"), Some(key.as_str()));
    assert_eq!(second.header("x-llmvega-response-cost"), Some("0"));
    assert_eq!(second.header("x-llmvega-attempts"), Some("0"), "no provider was tried");
    assert_eq!(second.header("x-llmvega-model-group"), Some("pricey"));
    assert!(second.header("x-llmvega-cache-age").is_some());
    assert_ne!(second.header("x-llmvega-call-id"), first.header("x-llmvega-call-id"), "a request of its own");
    assert_eq!(g.calls(), 1);

    // The order of fields does not make it another question, nor does how it should be treated.
    let reordered = json!({"messages": [{"content": "one two three four", "role": "user"}], "model": "pricey"});
    assert!(g.send(Method::POST, "/v1/chat/completions", MASTER, Some(reordered), &[]).await.hit());
    assert!(g.fine(MASTER, "pricey", json!({"metadata": {"session_id": "s"}, "tags": ["t"]})).await.hit());
    assert_eq!(g.calls(), 1);

    // Anything that could change the answer does.
    for different in
        [json!({"temperature": 0.5}), json!({"max_tokens": 3}), json!({"user": "someone"}), json!({"seed": 1})]
    {
        assert!(!g.fine(MASTER, "pricey", different.clone()).await.hit(), "{different}");
    }
    assert!(!g.fine(MASTER, "other", json!({})).await.hit());
    let reworded = json!({"model": "pricey", "messages": [{"role": "user", "content": "one two three"}]});
    assert!(!g.send(Method::POST, "/v1/chat/completions", MASTER, Some(reworded), &[]).await.hit());
    assert_eq!(g.calls(), 7);
}

#[tokio::test]
async fn caching_is_off_until_it_is_turned_on() {
    let g = Gw::start(None, "").await;
    let first = g.fine(MASTER, "pricey", json!({"cache": {"ttl": 60}})).await;
    assert_eq!(first.header("x-llmvega-cache-hit"), None);
    g.settled().await;
    g.fine(MASTER, "pricey", json!({})).await;
    assert_eq!(g.calls(), 2);
    assert!(g.mock.state.requests()[0].body.get("cache").is_none(), "providers never see the field");
}

#[tokio::test]
async fn providers_do_not_see_cache_controls() {
    let g = Gw::start(None, ON).await;
    g.fine(MASTER, "pricey", json!({"cache": {"ttl": 60}})).await;
    g.send(Method::POST, "/v1/messages", MASTER, Some(json!({"model": "claude", "max_tokens": 5, "cache": {"ttl": 60}, "messages": [{"role": "user", "content": "hi"}]})), &[]).await;
    g.send(
        Method::POST,
        "/v1/completions",
        MASTER,
        Some(json!({"model": "other", "prompt": "hi", "cache": {"ttl": 60}})),
        &[],
    )
    .await;
    let requests = g.mock.state.requests();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert!(request.body.get("cache").is_none(), "{}: {}", request.path, request.body);
    }
}

#[tokio::test]
async fn streams_are_replayed_as_they_were_sent() {
    let g = Gw::start(None, ON).await;
    let stream = json!({"stream": true, "stream_options": {"include_usage": true}});
    let first = g.fine(MASTER, "pricey", stream.clone()).await;
    assert!(first.text.contains("[DONE]"));
    g.settled().await;
    let second = g.fine(MASTER, "pricey", stream.clone()).await;
    assert!(second.hit());
    assert_eq!(second.text, first.text);
    assert!(second.header("content-type").unwrap().starts_with("text/event-stream"));
    assert_eq!(g.calls(), 1);

    // A stream and a plain answer take different forms, so one does not stand in for the other.
    let plain = g.fine(MASTER, "pricey", json!({})).await;
    assert!(!plain.hit());
    assert!(plain.json().get("choices").is_some());
    // And asking for usage changes what a stream holds.
    assert!(!g.fine(MASTER, "pricey", json!({"stream": true})).await.hit());
}

#[tokio::test]
async fn every_format_is_cached_and_kept_apart() {
    let top = "cache: {enabled: true, call_types: [chat, completion, embedding, rerank, messages, gemini, responses, moderation]}\n";
    let g = Gw::start(None, top).await;
    let cases: Vec<(&str, Value)> = vec![
        ("/v1/completions", json!({"model": "other", "prompt": "hello"})),
        (
            "/v1/messages",
            json!({"model": "claude", "max_tokens": 5, "messages": [{"role": "user", "content": "hello"}]}),
        ),
        ("/v1beta/models/gem:generateContent", json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]})),
        ("/v1/rerank", json!({"model": "reranker", "query": "q", "documents": ["a", "b"]})),
        ("/v1/moderations", json!({"model": "other", "input": "hello"})),
        ("/v1/responses", json!({"model": "other", "input": "hello", "store": false})),
    ];
    for (path, body) in cases {
        let before = g.calls();
        let first = g.send(Method::POST, path, MASTER, Some(body.clone()), &[]).await;
        assert_eq!(first.status, StatusCode::OK, "{path}: {}", first.text);
        assert_eq!(first.header("x-llmvega-cache-hit"), Some("false"), "{path}");
        g.settled().await;
        let second = g.send(Method::POST, path, MASTER, Some(body), &[]).await;
        assert!(second.hit(), "{path}");
        assert_eq!(second.text, first.text, "{path}");
        assert_eq!(g.calls(), before + 1, "{path}");
    }
    // Which Gemini method was asked for is in the path.
    let body = json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]});
    let streamed =
        g.send(Method::POST, "/v1beta/models/gem:streamGenerateContent?alt=sse", MASTER, Some(body), &[]).await;
    assert!(!streamed.hit());
    // The Anthropic headers a provider acts on change the answer.
    let body = json!({"model": "claude", "max_tokens": 5, "messages": [{"role": "user", "content": "hello"}]});
    let with_beta = g.send(Method::POST, "/v1/messages", MASTER, Some(body), &[("anthropic-beta", "x-1")]).await;
    assert!(!with_beta.hit());
}

#[tokio::test]
async fn the_same_body_to_another_kind_of_call_is_another_question() {
    let g = Gw::start(None, "cache: {enabled: true, call_types: [chat, messages]}\n").await;
    let body = json!({"model": "claude", "max_tokens": 5, "messages": [{"role": "user", "content": "hello"}]});
    let chat = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    assert_eq!(chat.status, StatusCode::OK, "{}", chat.text);
    assert!(chat.json().get("choices").is_some(), "{}", chat.text);
    g.settled().await;
    let messages = g.send(Method::POST, "/v1/messages", MASTER, Some(body), &[]).await;
    assert_eq!(messages.status, StatusCode::OK, "{}", messages.text);
    assert!(!messages.hit(), "an answer in the other format would be no answer at all");
    assert!(messages.json().get("choices").is_none(), "{}", messages.text);
    assert_eq!(g.calls(), 2);
}

#[tokio::test]
async fn what_is_left_out_of_the_call_types_is_not_cached() {
    let g = Gw::start(None, "cache: {enabled: true, call_types: [completion]}\n").await;
    g.fine(MASTER, "other", json!({})).await;
    g.settled().await;
    let again = g.fine(MASTER, "other", json!({})).await;
    assert_eq!(again.header("x-llmvega-cache-hit"), None);
    assert_eq!(g.calls(), 2);
}

#[tokio::test]
async fn stored_responses_are_not_answered_from_the_cache() {
    let db = database!();
    let top = "responses: {store: true}\ncache: {enabled: true, call_types: [responses]}\n";
    let g = Gw::start(Some(&db.url), top).await;
    let body = json!({"model": "other", "input": "hello"});
    let first = g.send(Method::POST, "/v1/responses", MASTER, Some(body.clone()), &[]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    g.settled().await;
    let second = g.send(Method::POST, "/v1/responses", MASTER, Some(body), &[]).await;
    assert_eq!(second.header("x-llmvega-cache-hit"), None, "each creates a response to continue from");
    assert_ne!(first.json()["id"], second.json()["id"]);
}

// ---------------------------------------------------------------------------------------------
// What is not worth keeping
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn failures_and_parts_of_answers_are_not_kept() {
    let g = Gw::start(None, ON).await;
    // A failure.
    assert!(!g.ask(MASTER, "broken", json!({})).await.status.is_success());
    g.settled().await;
    let again = g.ask(MASTER, "broken", json!({})).await;
    assert!(!again.status.is_success() && !again.hit());
    assert_eq!(g.calls(), 2);

    // A stream that failed part way.
    let cut = g.fine(MASTER, "cut-short", json!({"stream": true})).await;
    assert!(cut.text.contains("error"), "{}", cut.text);
    g.settled().await;
    assert!(!g.fine(MASTER, "cut-short", json!({"stream": true})).await.hit());
    assert_eq!(g.calls(), 4);
}

#[tokio::test]
async fn a_stream_the_client_left_is_not_kept() {
    let g = Gw::start(None, ON).await;
    let long = "word ".repeat(2000);
    let body = json!({"model": "pricey", "stream": true, "messages": [{"role": "user", "content": long}]});
    let mut response =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.chunk().await.unwrap().expect("the first of it");
    drop(response);
    g.settled().await;
    let again = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body), &[]).await;
    assert!(!again.hit());
    assert_eq!(g.calls(), 2);
}

#[tokio::test]
async fn answers_too_big_to_keep_are_only_answered() {
    let g = Gw::start(None, "cache: {enabled: true, max_entry_bytes: 50}\n").await;
    g.fine(MASTER, "pricey", json!({})).await;
    g.fine(MASTER, "other", json!({"stream": true})).await;
    g.settled().await;
    assert!(!g.fine(MASTER, "pricey", json!({})).await.hit());
    assert!(!g.fine(MASTER, "other", json!({"stream": true})).await.hit());
    assert_eq!(g.calls(), 4);
}

#[tokio::test]
async fn asking_not_to_be_logged_means_not_being_kept_either() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let ask = async |extra: Value, header: bool| {
        let headers: &[(&str, &str)] = if header { &[("x-llmvega-no-log", "true")] } else { &[] };
        g.send(Method::POST, "/v1/chat/completions", MASTER, Some(Gw::body("pricey", extra)), headers).await
    };
    assert_eq!(ask(json!({}), true).await.status, StatusCode::OK);
    g.settled().await;
    assert!(!ask(json!({}), true).await.hit());
    assert_eq!(g.calls(), 2);
    let quiet = json!({"metadata": {"no_log": true}});
    assert_eq!(ask(quiet.clone(), false).await.status, StatusCode::OK);
    g.settled().await;
    assert!(!ask(quiet, false).await.hit(), "metadata is not part of the question, so it would have hit");
    assert_eq!(g.calls(), 4);
}

// ---------------------------------------------------------------------------------------------
// Keeping tenants apart
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn one_tenants_answer_is_never_anothers() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let (a, b) = (g.team("A").await, g.team("B").await);
    let in_a = g.key(json!({"team_id": a})).await;
    let also_in_a = g.key(json!({"team_id": a})).await;
    let in_b = g.key(json!({"team_id": b})).await;
    let alone = g.key(json!({})).await;
    let also_alone = g.key(json!({})).await;

    let first = g.fine(&in_a, "other", json!({})).await;
    assert!(first.header("x-llmvega-cache-key").unwrap().starts_with(&format!("team-{a}/")));
    g.settled().await;
    assert_eq!(g.calls(), 1);

    for (who, key) in [("team B", &in_b), ("a key with no team", &alone), ("the master key", &MASTER.to_string())] {
        assert!(!g.fine(key, "other", json!({})).await.hit(), "{who}");
    }
    assert_eq!(g.calls(), 4);
    g.settled().await;

    // Within a team, it is the team's.
    assert!(g.fine(&also_in_a, "other", json!({})).await.hit());
    // Keys with no team do not share with each other.
    assert!(!g.fine(&also_alone, "other", json!({})).await.hit());
}

#[tokio::test]
async fn naming_a_namespace_cannot_reach_another_tenants() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let (a, b) = (g.team("A").await, g.team("B").await);
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);
    let shared_name = json!({"cache": {"namespace": "together"}});

    let first = g.fine(&in_a, "other", shared_name.clone()).await;
    let filed = first.header("x-llmvega-cache-key").unwrap();
    assert!(filed.starts_with(&format!("team-{a}.sub-")), "under the team: {filed}");
    assert!(!filed.contains("together"), "and what it was called says nothing: {filed}");
    g.settled().await;

    // The same name means something else to someone else.
    assert!(!g.fine(&in_b, "other", shared_name.clone()).await.hit());
    // Nor can a tenant's namespace be named from outside it.
    let pretending = json!({"cache": {"namespace": format!("team-{a}")}});
    assert!(!g.fine(&in_b, "other", pretending).await.hit());
    let climbing = json!({"cache": {"namespace": format!("../team-{a}")}});
    assert!(!g.fine(&in_b, "other", climbing).await.hit());
    let not_under_the_name = json!({});
    assert!(!g.fine(&in_a, "other", not_under_the_name).await.hit(), "a namespace is separate from the rest");
    g.settled().await;
    assert!(g.fine(&in_a, "other", shared_name).await.hit());
}

#[tokio::test]
async fn sharing_between_tenants_has_to_be_asked_for() {
    let db = database!();
    let g = Gw::start(Some(&db.url), "cache: {enabled: true, shared_namespace: true}\n").await;
    let (a, b) = (g.team("A").await, g.team("B").await);
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);
    let first = g.fine(&in_a, "other", json!({})).await;
    assert!(first.header("x-llmvega-cache-key").unwrap().starts_with("shared/"));
    g.settled().await;
    assert!(g.fine(&in_b, "other", json!({})).await.hit());
}

#[tokio::test]
async fn a_teams_own_model_is_never_shared() {
    let db = database!();
    let own = MockProvider::start("team-key").await;
    let top = format!(
        "cache: {{enabled: true, shared_namespace: true}}\nteam_models: {{allowed_api_bases: [\"{}\"]}}\n",
        own.openai_base()
    );
    let g = Gw::start(Some(&db.url), &top).await;
    let (a, b) = (g.team("A").await, g.team("B").await);
    let model = |api: &str| json!({"name": "ours", "provider": "openai", "model": "up", "api_base": api, "api_key": "team-key"});
    g.make(&format!("/admin/v1/teams/{a}/models"), MASTER, model(&own.openai_base())).await;
    g.make(&format!("/admin/v1/teams/{b}/models"), MASTER, model(&own.openai_base())).await;
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);

    let first = g.fine(&in_a, "ours", json!({})).await;
    assert!(first.header("x-llmvega-cache-key").unwrap().starts_with(&format!("team-{a}/")));
    g.settled().await;
    // The same name in another team is another model, however shared the rest is.
    assert!(!g.fine(&in_b, "ours", json!({})).await.hit());
    assert_eq!(own.state.request_count(), 2);
}

#[tokio::test]
async fn what_a_name_means_to_a_caller_is_part_of_the_question() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let team = g.team("A").await;
    let to_pricey = g.key(json!({"team_id": team, "aliases": {"mine": "pricey"}})).await;
    let to_other = g.key(json!({"team_id": team, "aliases": {"mine": "other"}})).await;
    let first = g.fine(&to_pricey, "mine", json!({})).await;
    g.settled().await;
    let second = g.fine(&to_other, "mine", json!({})).await;
    assert!(!second.hit(), "the same words, sent to another model");
    assert_eq!(first.header("x-llmvega-model-group"), Some("pricey"));
    assert_eq!(second.header("x-llmvega-model-group"), Some("other"));
}

#[tokio::test]
async fn a_region_limit_is_not_got_around_by_a_cached_answer() {
    let db = database!();
    let g = Gw::start_with(Some(&db.url), ON, "").await;
    g.make("/admin/v1/customers", MASTER, json!({"external_id": "eu-customer", "allowed_regions": ["eu-*"]})).await;
    let key = g.key(json!({})).await;
    // Keyed apart even where the rest of the request is alike: the header names the customer, not the body.
    let ask = async |headers: &[(&str, &str)]| {
        g.send(Method::POST, "/v1/chat/completions", &key, Some(Gw::body("eu-only", json!({}))), headers).await
    };
    let anyone = ask(&[]).await;
    assert_eq!(anyone.status, StatusCode::OK, "{}", anyone.text);
    g.settled().await;
    assert!(ask(&[]).await.hit());
    let customer = ask(&[("x-llmvega-end-user-id", "eu-customer")]).await;
    assert_eq!(customer.status, StatusCode::OK, "{}", customer.text);
    assert!(!customer.hit(), "limited to regions, so not served what was answered without that limit");
}

// ---------------------------------------------------------------------------------------------
// A hit passes every check a request does
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_cached_answer_is_no_way_past_a_check() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let team = g.team("A").await;
    let allowed = g.key(json!({"team_id": team, "models": ["other"]})).await;
    let elsewhere = g.key(json!({"team_id": team, "models": ["pricey"]})).await;
    g.fine(&allowed, "other", json!({})).await;
    g.settled().await;
    assert!(g.fine(&allowed, "other", json!({})).await.hit());

    // A model this key may not use.
    assert_eq!(g.ask(&elsewhere, "other", json!({})).await.status, StatusCode::FORBIDDEN);

    // A rate limit counts hits like anything else.
    let limited = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    let (limited_key, limited_id) = (limited["key"].as_str().unwrap(), limited["id"].as_str().unwrap());
    g.make("/admin/v1/rate_limits", MASTER, json!({"entity_type": "key", "entity_id": limited_id, "rpm": 2})).await;
    assert!(g.fine(limited_key, "other", json!({})).await.hit());
    assert!(g.fine(limited_key, "other", json!({})).await.hit());
    assert_eq!(g.ask(limited_key, "other", json!({})).await.status, StatusCode::TOO_MANY_REQUESTS);

    // A blocked key.
    let blocked = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    let id = blocked["id"].as_str().unwrap();
    let blocked_key = blocked["key"].as_str().unwrap();
    assert!(g.fine(blocked_key, "other", json!({})).await.hit());
    let (s, v) = g.admin(Method::PATCH, &format!("/admin/v1/keys/{id}"), MASTER, Some(json!({"blocked": true}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.ask(blocked_key, "other", json!({})).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_cached_answer_is_no_way_past_a_budget() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let made = g.make("/admin/v1/keys", MASTER, json!({})).await;
    let (key, id) = (made["key"].as_str().unwrap(), made["id"].as_str().unwrap());
    let budget = g.make("/admin/v1/budgets", MASTER, json!({"name": "b", "max_budget": "5"})).await;
    let path = format!("/admin/v1/budgets/{}/assignments", budget["id"].as_str().unwrap());
    g.make(&path, MASTER, json!({"entity_type": "key", "entity_id": id})).await;

    // Four tokens at a dollar each.
    g.fine(key, "pricey", json!({})).await;
    g.settled().await;
    // A hit costs nothing, however many there are.
    for _ in 0..3 {
        assert!(g.fine(key, "pricey", json!({})).await.hit());
    }
    assert_eq!(g.calls(), 1);
    // Spending the rest closes the budget, for what is cached as well.
    g.fine(key, "pricey", json!({"temperature": 0.1})).await;
    for _ in 0..50 {
        let (status, _) = (g.ask(key, "pricey", json!({})).await.status, ());
        if status != StatusCode::OK {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the budget was spent and a cached answer still came back");
}

#[tokio::test]
async fn a_hit_gives_back_its_parallel_slot() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let made = g.make("/admin/v1/keys", MASTER, json!({})).await;
    let (key, id) = (made["key"].as_str().unwrap(), made["id"].as_str().unwrap());
    g.make("/admin/v1/rate_limits", MASTER, json!({"entity_type": "key", "entity_id": id, "max_parallel": 1})).await;
    g.fine(key, "other", json!({})).await;
    g.fine(key, "other", json!({"stream": true})).await;
    g.settled().await;
    for _ in 0..5 {
        assert!(g.fine(key, "other", json!({})).await.hit());
        assert!(g.fine(key, "other", json!({"stream": true})).await.hit());
    }
}

// ---------------------------------------------------------------------------------------------
// What it did, on the record
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn hits_cost_nothing_and_say_what_they_saved() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let team = g.team("A").await;
    let key = g.key(json!({"team_id": team})).await;
    let first = g.fine(&key, "pricey", json!({})).await;
    assert_eq!(first.header("x-llmvega-response-cost"), Some("4"));
    g.settled().await;
    g.fine(&key, "pricey", json!({})).await;
    let streamed_first = g.fine(&key, "pricey", json!({"stream": true})).await;
    assert!(!streamed_first.hit());
    g.settled().await;
    assert!(g.fine(&key, "pricey", json!({"stream": true})).await.hit());

    let rows = g.recorded(4).await;
    let hits: Vec<&Value> = rows.iter().filter(|r| r["cache_hit"] == true).collect();
    assert_eq!(hits.len(), 2, "{rows:?}");
    for hit in &hits {
        assert!(hit["cost"].is_null(), "{hit}");
        assert_eq!(hit["prompt_tokens"], 0, "{hit}");
        assert!(hit["saved_tokens"].as_i64().unwrap() > 0, "{hit}");
        assert_eq!(money(&hit["saved_cost"]), 4.0, "{hit}");
        assert!(hit["deployment_id"].is_null(), "no deployment did anything: {hit}");
        assert_eq!(hit["status"], "success");
    }
    for miss in rows.iter().filter(|r| r["cache_hit"] == false) {
        assert_eq!(miss["saved_tokens"], 0, "{miss}");
        assert_eq!(money(&miss["cost"]), 4.0, "{miss}");
    }

    let stats = g.get("/admin/v1/metrics/cache", MASTER).await;
    let row = &stats["data"][0];
    assert_eq!(row["model_group"], "pricey", "{stats}");
    assert_eq!(row["requests"], 4);
    assert_eq!(row["hits"], 2);
    assert_eq!(row["hit_rate"], 0.5);
    assert_eq!(money(&row["saved_cost"]), 8.0);
    assert!(row["saved_tokens"].as_i64().unwrap() > 0);
    // And in the day's usage, beside what was spent.
    let today = chrono::Utc::now().date_naive();
    let (s, usage) = g
        .admin(
            Method::POST,
            "/admin/v1/usage:query",
            MASTER,
            Some(json!({"from": today, "to": today, "metrics": ["spend", "cache_savings"]})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{usage}");
    assert_eq!(money(&usage["data"][0]["cache_savings"]), 8.0, "{usage}");
    assert_eq!(money(&usage["data"][0]["spend"]), 8.0, "{usage}");

    // A deployment's latency is its own, without the answers it had no part in.
    let models = g.get("/admin/v1/metrics/models", MASTER).await;
    let models = models["data"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{models:?}");
    assert_eq!(models[0]["deployment_id"], "pricey-1");
    assert_eq!(models[0]["requests"], 2);

    let metrics = g.scrape().await;
    assert!(metrics.contains("llmvega_cache_requests_total{result=\"hit\"} 2"), "{metrics}");
    assert!(metrics.contains("llmvega_cache_requests_total{result=\"miss\"} 2"), "{metrics}");
    assert!(metrics.contains("llmvega_cache_saved_spend_total{model=\"pricey\"} 8"), "{metrics}");
    assert!(metrics.contains("llmvega_cache_saved_tokens_total{model=\"pricey\"}"), "{metrics}");
}

#[tokio::test]
async fn someone_sees_only_what_the_cache_did_for_them() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let team_in = |name: &'static str| g.make("/admin/v1/teams", MASTER, json!({"name": name, "organization_id": org}));
    let (a, b) = (team_in("A").await, team_in("B").await);
    let (a, b) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);
    g.fine(&in_a, "pricey", json!({})).await;
    g.fine(&in_b, "other", json!({})).await;
    g.settled().await;
    g.fine(&in_b, "other", json!({})).await;
    g.recorded(3).await;

    let reader = g.make("/admin/v1/users", MASTER, json!({"email": "r@a.test", "organization_id": org})).await;
    let reader = reader["id"].as_str().unwrap();
    let path = format!("/admin/v1/teams/{a}/members");
    let (s, v) = g.admin(Method::POST, &path, MASTER, Some(json!({"user_id": reader}))).await;
    assert!(s.is_success(), "{v}");
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": reader, "role": "viewer", "scope_type": "team", "scope_id": a}),
    )
    .await;
    let scoped = g.key(json!({"user_id": reader, "scopes": ["admin"]})).await;
    let mine = g.get("/admin/v1/metrics/cache", &scoped).await;
    let rows = mine["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{mine}");
    assert_eq!(rows[0]["model_group"], "pricey");

    // A role in the same organization for something else opens nothing.
    g.make("/admin/v1/roles", MASTER, json!({"id": "key-keeper", "name": "K", "permissions": ["keys:read"]})).await;
    let keeper = g.make("/admin/v1/users", MASTER, json!({"email": "k@a.test", "organization_id": org})).await;
    let keeper = keeper["id"].as_str().unwrap();
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": keeper, "role": "key-keeper", "scope_type": "organization", "scope_id": org}),
    )
    .await;
    let other = g.key(json!({"user_id": keeper, "scopes": ["admin"]})).await;
    assert!(g.get("/admin/v1/metrics/cache", &other).await["data"].as_array().unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Controls
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn requests_can_say_what_they_want_of_the_cache() {
    let g = Gw::start(None, ON).await;
    g.fine(MASTER, "other", json!({})).await;
    g.settled().await;

    // no-cache: a fresh answer, which then replaces the old one.
    let fresh = g.fine(MASTER, "other", json!({"cache": {"no-cache": true}})).await;
    assert!(!fresh.hit());
    assert_eq!(g.calls(), 2);
    g.settled().await;
    let again = g.fine(MASTER, "other", json!({})).await;
    assert_eq!(again.text, fresh.text);

    // no-store: leaves nothing behind.
    g.fine(MASTER, "other", json!({"seed": 1, "cache": {"no-store": true}})).await;
    g.settled().await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 1})).await.hit());

    // ttl: lasts as long as it says.
    g.fine(MASTER, "other", json!({"seed": 2, "cache": {"ttl": 1}})).await;
    g.settled().await;
    assert!(g.fine(MASTER, "other", json!({"seed": 2})).await.hit());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 2})).await.hit());

    // ttl of nothing: keeps nothing.
    g.fine(MASTER, "other", json!({"seed": 3, "cache": {"ttl": 0}})).await;
    g.settled().await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 3})).await.hit());

    // s-maxage: not an answer older than this.
    g.fine(MASTER, "other", json!({"seed": 4})).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 4, "cache": {"s-maxage": 1}})).await.hit());
    assert!(g.fine(MASTER, "other", json!({"seed": 4, "cache": {"s-maxage": 100}})).await.hit());

    // use-cache false: as if it were not there, either way.
    assert!(!g.fine(MASTER, "other", json!({"seed": 4, "cache": {"use-cache": false}})).await.hit());
    g.fine(MASTER, "other", json!({"seed": 5, "cache": {"use-cache": false}})).await;
    g.settled().await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 5})).await.hit());

    // The same by header, where a client cannot add to the body.
    let body = Gw::body("other", json!({"seed": 6}));
    let send = async |value: &str| {
        g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[("x-llmvega-cache", value)]).await
    };
    send("no-store").await;
    g.settled().await;
    assert!(!g.fine(MASTER, "other", json!({"seed": 6})).await.hit());
    g.settled().await;
    assert!(!send("no-cache, ttl=60").await.hit());
    assert_eq!(send("whatever").await.status, StatusCode::BAD_REQUEST);
}

/// Memory forgets an entry with no time left at once, so only a backend with files shows it was never written.
#[tokio::test]
async fn a_ttl_of_nothing_writes_nothing_at_all() {
    let directory = temporary("no-ttl");
    std::fs::create_dir_all(&directory).unwrap();
    let top = format!(
        "cache: {{enabled: true, backend: disk, lookup_timeout_ms: 5000, disk_path: \"{}\"}}\n",
        directory.display()
    );
    let g = Gw::start(None, &top).await;
    let embed = async |cache: Value| {
        let body = json!({"model": "embedder", "input": ["alpha"], "cache": cache});
        let answer = g.send(Method::POST, "/v1/embeddings", MASTER, Some(body), &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    };

    g.fine(MASTER, "other", json!({"cache": {"ttl": 0}})).await;
    embed(json!({"ttl": 0})).await;
    g.settled().await;
    assert_eq!(files_under(&directory).len(), 0);

    // And the same requests are kept when nothing says otherwise, so the above means something.
    g.fine(MASTER, "other", json!({})).await;
    embed(json!({})).await;
    assert_eq!(files_written(&directory, 2).await.len(), 2);
}

#[tokio::test]
async fn nonsense_in_a_control_is_refused_before_it_costs_anything() {
    let g = Gw::start(None, ON).await;
    for bad in [json!("no-cache"), json!({"ttl": "soon"}), json!({"nocache": true}), json!({"namespace": ""})] {
        let answer = g.ask(MASTER, "other", json!({"cache": bad})).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{bad}: {}", answer.text);
    }
    assert_eq!(g.calls(), 0);
}

#[tokio::test]
async fn no_request_keeps_an_answer_past_the_limit() {
    let g = Gw::start(None, "cache: {enabled: true, ttl_secs: 1, max_ttl_secs: 1}\n").await;
    g.fine(MASTER, "other", json!({"cache": {"ttl": 86400}})).await;
    g.settled().await;
    assert!(g.fine(MASTER, "other", json!({})).await.hit());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!g.fine(MASTER, "other", json!({})).await.hit(), "held to max_ttl_secs");
}

#[tokio::test]
async fn opting_in_works_when_caching_is_off_by_default() {
    let g = Gw::start(None, "cache: {enabled: true, mode: default_off}\n").await;
    let first = g.fine(MASTER, "other", json!({})).await;
    assert_eq!(first.header("x-llmvega-cache-hit"), None);
    g.settled().await;
    assert_eq!(g.fine(MASTER, "other", json!({})).await.header("x-llmvega-cache-hit"), None);
    let opted = json!({"cache": {"use-cache": true}});
    assert!(!g.fine(MASTER, "other", opted.clone()).await.hit());
    g.settled().await;
    assert!(g.fine(MASTER, "other", opted).await.hit());
    assert_eq!(g.calls(), 3);
}

#[tokio::test]
async fn a_key_can_be_held_to_certain_controls() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let made = g.make("/admin/v1/keys", MASTER, json!({"allowed_cache_controls": ["no-store"]})).await;
    assert_eq!(made["allowed_cache_controls"], json!(["no-store"]));
    let key = made["key"].as_str().unwrap();
    let id = made["id"].as_str().unwrap();

    assert_eq!(g.ask(key, "other", json!({"cache": {"no-store": true}})).await.status, StatusCode::OK);
    let refused = g.ask(key, "other", json!({"cache": {"no-cache": true}})).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text);
    assert!(refused.text.contains("no-cache"), "{}", refused.text);
    let by_header = g
        .send(
            Method::POST,
            "/v1/chat/completions",
            key,
            Some(Gw::body("other", json!({}))),
            &[("x-llmvega-cache", "ttl=5")],
        )
        .await;
    assert_eq!(by_header.status, StatusCode::FORBIDDEN);
    assert_eq!(g.ask(key, "other", json!({})).await.status, StatusCode::OK, "and using none is fine");

    // None at all.
    let path = format!("/admin/v1/keys/{id}");
    let (s, v) = g.admin(Method::PATCH, &path, MASTER, Some(json!({"allowed_cache_controls": []}))).await;
    assert_eq!((s, v["allowed_cache_controls"].clone()), (StatusCode::OK, json!([])));
    assert_eq!(g.ask(key, "other", json!({"cache": {"no-store": true}})).await.status, StatusCode::FORBIDDEN);

    // Only real ones can be listed.
    let (s, _) =
        g.admin(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"allowed_cache_controls": ["nope"]}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = g.admin(Method::PATCH, &path, MASTER, Some(json!({"allowed_cache_controls": ["nope"]}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---------------------------------------------------------------------------------------------
// When the backend is in trouble, or not to be trusted
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_broken_backend_only_means_no_cache() {
    // The path of the cache is a file, so every read and write fails.
    let file = temporary("not-a-directory");
    std::fs::write(&file, b"in the way").unwrap();
    let top = format!("cache: {{enabled: true, backend: disk, disk_path: \"{}\"}}\n", file.display());
    let g = Gw::start(None, &top).await;
    for _ in 0..2 {
        assert!(!g.fine(MASTER, "other", json!({})).await.hit());
        assert!(!g.fine(MASTER, "other", json!({"stream": true})).await.hit());
        g.settled().await;
    }
    assert_eq!(g.calls(), 4);
    let metrics = g.scrape().await;
    assert!(metrics.contains("llmvega_cache_errors_total{kind=\"read\"}"), "{metrics}");
    assert!(metrics.contains("llmvega_cache_errors_total{kind=\"write\"}"), "{metrics}");
    let (s, v) = g.admin(Method::GET, "/admin/v1/cache/ping", MASTER, None).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    let _ = std::fs::remove_file(&file);
}

fn files_under(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = vec![];
    let Ok(namespaces) = std::fs::read_dir(directory) else {
        return found;
    };
    for namespace in namespaces.flatten() {
        for file in std::fs::read_dir(namespace.path()).unwrap().flatten() {
            // Not a write still under way, which is a hidden file until it is renamed into place.
            if file.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            found.push(file.path());
        }
    }
    found
}

/// A write to disk can take longer than `settled` when many tests run at once, so these wait for the file.
async fn written(path: &std::path::Path) {
    for _ in 0..250 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} was never written", path.display());
}

async fn files_written(directory: &std::path::Path, count: usize) -> Vec<std::path::PathBuf> {
    for _ in 0..250 {
        let files = files_under(directory);
        if files.len() >= count {
            return files;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("fewer than {count} files written");
}

#[tokio::test]
async fn what_leaves_the_process_cannot_be_read_or_altered() {
    let directory = temporary("sealed");
    let top = format!(
        "cache: {{enabled: true, backend: disk, lookup_timeout_ms: 5000, disk_path: \"{}\"}}\n",
        directory.display()
    );
    let g = Gw::start(None, &top).await;
    let body = json!({"model": "other", "messages": [{"role": "user", "content": "the-launch-code-is-swordfish"}]});
    let first = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    assert!(first.text.contains("swordfish"), "the mock echoes the prompt: {}", first.text);
    written(&directory.join(first.header("x-llmvega-cache-key").unwrap())).await;
    let again = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    assert!(again.hit());
    assert_eq!(again.text, first.text);

    let files = files_under(&directory);
    assert_eq!(files.len(), 1);
    let stored = std::fs::read(&files[0]).unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("swordfish"));
    assert!(!files[0].to_string_lossy().contains("swordfish"));

    // Altered, it is not an answer.
    let mut altered = stored.clone();
    let last = altered.len() - 1;
    altered[last] ^= 1;
    std::fs::write(&files[0], &altered).unwrap();
    let after = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    assert!(!after.hit());
    assert_eq!(after.status, StatusCode::OK);
    // The miss writes a good entry back in place of the altered one.
    let mut good = altered.clone();
    for _ in 0..250 {
        good = std::fs::read(&files[0]).unwrap_or_default();
        if good != altered && !good.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_ne!(good, altered, "the good entry was never written back");

    // Nor is an entry moved from where it belongs to answer another question.
    let other_body = json!({"model": "other", "messages": [{"role": "user", "content": "something else"}]});
    let other = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(other_body.clone()), &[]).await;
    let other_key = other.header("x-llmvega-cache-key").unwrap().to_string();
    written(&directory.join(&other_key)).await;
    std::fs::write(directory.join(&other_key), &good).unwrap();
    let swapped = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(other_body), &[]).await;
    assert!(!swapped.hit());
    assert!(!swapped.text.contains("swordfish"), "{}", swapped.text);
    let metrics = g.scrape().await;
    let cache_lines: Vec<&str> = metrics.lines().filter(|l| l.starts_with("llmvega_cache")).collect();
    assert!(metrics.contains("llmvega_cache_errors_total{kind=\"unreadable\"} 2"), "{cache_lines:#?}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn encryption_can_be_declined_and_then_entries_are_plain() {
    let directory = temporary("plain");
    let top = format!(
        "cache: {{enabled: true, backend: disk, lookup_timeout_ms: 5000, encrypt: false, disk_path: \"{}\"}}\n",
        directory.display()
    );
    let g = Gw::start(None, &top).await;
    let body = json!({"model": "other", "messages": [{"role": "user", "content": "the-launch-code-is-swordfish"}]});
    g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    let files = files_written(&directory, 1).await;
    assert!(g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body), &[]).await.hit());
    let stored = std::fs::read(&files[0]).unwrap();
    assert!(String::from_utf8_lossy(&stored).contains("swordfish"), "which shows the other test finds what is there");
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn instances_share_answers_through_redis() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("LV_TEST_REDIS_URL not set; skipping");
        return;
    };
    let namespace = format!("cache{}", Uuid::new_v4().simple());
    let top =
        format!("redis: {{url: \"{url}\", namespace: \"{namespace}\"}}\ncache: {{enabled: true, backend: redis}}\n");
    let (one, two) = (Gw::start(None, &top).await, Gw::start(None, &top).await);
    let first = one.fine(MASTER, "other", json!({})).await;
    one.settled().await;
    let second = two.fine(MASTER, "other", json!({})).await;
    assert!(second.hit());
    assert_eq!(second.text, first.text);
    assert_eq!(two.calls(), 0);

    let info = one.get("/admin/v1/cache/redis/info", MASTER).await;
    assert!(info.get("used_memory").is_some(), "{info}");
    // Flushing takes only cached answers, in this namespace.
    let (s, v) = one.admin(Method::POST, "/admin/v1/cache/flushall", MASTER, None).await;
    assert_eq!((s, v["removed"].clone()), (StatusCode::OK, json!(1)));
    assert!(!two.fine(MASTER, "other", json!({})).await.hit());
}

// ---------------------------------------------------------------------------------------------
// Embeddings, an input at a time
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn only_the_embeddings_the_cache_lacks_are_asked_for() {
    let g = Gw::start(None, ON).await;
    let embed = async |input: Value, extra: Value| {
        let mut body = json!({"model": "embedder", "input": input});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let answer = g.send(Method::POST, "/v1/embeddings", MASTER, Some(body), &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        answer
    };
    let vector = |answer: &Answer, index: usize| answer.json()["data"][index]["embedding"].clone();

    let first = embed(json!(["alpha", "beta beta"]), json!({})).await;
    assert_eq!(
        first.header("x-llmvega-response-cost"),
        Some(first.json()["usage"]["prompt_tokens"].to_string().as_str())
    );
    g.settled().await;
    let last_input = |g: &Gw| g.mock.state.requests().last().unwrap().body["input"].clone();
    assert_eq!(last_input(&g), json!(["alpha", "beta beta"]));
    assert_eq!(g.calls(), 1);

    // One old, one new, in between: only the new one goes, and each lands where it was asked for.
    let mixed = embed(json!(["beta beta", "gamma", "alpha"]), json!({})).await;
    assert_eq!(g.calls(), 2);
    assert_eq!(last_input(&g), json!(["gamma"]));
    let doc = mixed.json();
    let indexes: Vec<i64> = doc["data"].as_array().unwrap().iter().map(|d| d["index"].as_i64().unwrap()).collect();
    assert_eq!(indexes, [0, 1, 2]);
    assert_eq!(vector(&mixed, 0), vector(&first, 1));
    assert_eq!(vector(&mixed, 2), vector(&first, 0));
    assert_ne!(vector(&mixed, 1), vector(&first, 0));
    assert_eq!(mixed.header("x-llmvega-cache-hit"), None, "a provider was called");
    let billed = g.mock.state.requests().len();
    assert_eq!(billed, 2);
    g.settled().await;

    // All of them cached: no provider, nothing to pay.
    let all = embed(json!(["alpha", "gamma", "beta beta"]), json!({})).await;
    assert!(all.hit());
    assert_eq!(g.calls(), 2);
    assert_eq!(all.header("x-llmvega-response-cost"), Some("0"));
    assert_eq!(vector(&all, 1), vector(&mixed, 1));
    assert_eq!(all.json()["model"], "embedder");
    // What it says it took is what it took to make, as with any other answer.
    assert!(all.json()["usage"]["prompt_tokens"].as_i64().unwrap() > 0);

    // One input by itself is the same input.
    assert!(embed(json!("alpha"), json!({})).await.hit());

    // Settings change the vector, so these are other questions.
    assert!(!embed(json!("alpha"), json!({"dimensions": 8})).await.hit());
    assert!(!embed(json!("alpha"), json!({"encoding_format": "base64"})).await.hit());
    assert!(!embed(json!("alpha"), json!({"user": "someone"})).await.hit());
    // And so does a list of tokens.
    assert!(!embed(json!([1, 2, 3]), json!({})).await.hit());
}

#[tokio::test]
async fn embedding_controls_apply_to_each_input() {
    let g = Gw::start(None, ON).await;
    let embed = async |input: Value, cache: Value| {
        let body = json!({"model": "embedder", "input": input, "cache": cache});
        let answer = g.send(Method::POST, "/v1/embeddings", MASTER, Some(body), &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        answer
    };
    embed(json!(["a", "b"]), json!({})).await;
    g.settled().await;
    assert_eq!(g.calls(), 1);
    // no-cache sends them all again.
    embed(json!(["a", "b"]), json!({"no-cache": true})).await;
    assert_eq!(g.calls(), 2);
    assert_eq!(g.mock.state.requests()[1].body["input"], json!(["a", "b"]));
    assert!(g.mock.state.requests()[1].body.get("cache").is_none());
    // no-store leaves nothing.
    embed(json!(["c"]), json!({"no-store": true})).await;
    g.settled().await;
    assert!(!embed(json!(["c"]), json!({})).await.hit());
    // A namespace is its own.
    g.settled().await;
    assert!(!embed(json!(["a"]), json!({"namespace": "mine"})).await.hit());
}

#[tokio::test]
async fn embedding_savings_are_on_the_record_and_keys_are_kept_apart() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let (a, b) = (g.team("A").await, g.team("B").await);
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);
    let embed = async |key: &str, input: Value| {
        let body = json!({"model": "embedder", "input": input});
        let answer = g.send(Method::POST, "/v1/embeddings", key, Some(body), &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        answer
    };
    let first = embed(&in_a, json!(["one", "two"])).await;
    let tokens = first.json()["usage"]["prompt_tokens"].as_i64().unwrap();
    assert!(tokens >= 2);
    g.settled().await;

    // Another team starts from nothing.
    assert!(!embed(&in_b, json!(["one"])).await.hit());
    let calls = g.calls();
    assert_eq!(calls, 2);

    // Part from the cache: only what was sent is paid for, and the rest is what was saved.
    let part = embed(&in_a, json!(["one", "three"])).await;
    assert_eq!(g.calls(), 3);
    let part_cost: f64 = part.header("x-llmvega-response-cost").unwrap().parse().unwrap();
    let billed = g.mock.state.requests().last().unwrap().body["input"].clone();
    assert_eq!(billed, json!(["three"]));
    assert_eq!(part_cost, 1.0, "one token sent at a dollar a token, and nothing for the one already held");
    g.settled().await;
    assert!(embed(&in_a, json!(["two", "three"])).await.hit());

    let rows = g.recorded(4).await;
    let row_of = |cost: Option<&str>, hit: bool| {
        rows.iter().find(|r| {
            r["cache_hit"] == hit
                && r["saved_tokens"].as_i64().unwrap() > 0
                && (cost.is_none() || r["cost"] == cost.unwrap())
        })
    };
    let partial = row_of(None, false).expect("a request helped along by the cache");
    assert!(part_cost > 0.0);
    assert_eq!(partial["cost"].as_str().unwrap().parse::<f64>().unwrap(), part_cost, "{partial}");
    assert!(partial["saved_cost"].as_str().unwrap().parse::<f64>().unwrap() > 0.0, "{partial}");
    let full = row_of(None, true).expect("a request answered by the cache");
    assert!(full["cost"].is_null(), "{full}");
    assert!(full["saved_cost"].as_str().unwrap().parse::<f64>().unwrap() > 0.0, "{full}");
}

#[tokio::test]
async fn embeddings_are_kept_apart_by_route_and_region() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let team = g.team("A").await;
    let to_embedder = g.key(json!({"team_id": team, "aliases": {"mine": "embedder"}})).await;
    let to_other = g.key(json!({"team_id": team, "aliases": {"mine": "other"}})).await;
    let embed = async |key: &str, model: &str, headers: &[(&str, &str)]| {
        let body = json!({"model": model, "input": ["alpha"]});
        let answer = g.send(Method::POST, "/v1/embeddings", key, Some(body), headers).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
        answer
    };

    embed(&to_embedder, "mine", &[]).await;
    g.settled().await;
    assert!(embed(&to_embedder, "mine", &[]).await.hit());
    assert!(!embed(&to_other, "mine", &[]).await.hit(), "the same words, sent to another model");

    g.make("/admin/v1/customers", MASTER, json!({"external_id": "eu-customer", "allowed_regions": ["eu-*"]})).await;
    let key = g.key(json!({})).await;
    embed(&key, "eu-only", &[]).await;
    g.settled().await;
    assert!(embed(&key, "eu-only", &[]).await.hit());
    assert!(!embed(&key, "eu-only", &[("x-llmvega-end-user-id", "eu-customer")]).await.hit());
}

/// Were the shorter list taken at its word, vectors would be matched to the wrong inputs and kept that way.
#[tokio::test]
async fn too_few_embeddings_from_a_provider_is_a_failure_and_nothing_is_kept() {
    let bases = MockProvider::start("mock-key").await;
    let groups = format!(
        "  - name: short\n    deployments:\n      - {{id: short-1, provider: openai, model: mock-shortlist, api_base: \"{}\", api_key: mock-key}}\n",
        bases.openai_base()
    );
    let g = Gw::start_with(None, ON, &groups).await;
    let body = json!({"model": "short", "input": ["alpha", "beta"]});
    let answer = g.send(Method::POST, "/v1/embeddings", MASTER, Some(body.clone()), &[]).await;
    assert!(answer.status.is_server_error(), "{}: {}", answer.status, answer.text);
    g.settled().await;
    let again = g.send(Method::POST, "/v1/embeddings", MASTER, Some(body), &[]).await;
    assert!(again.status.is_server_error() && !again.hit(), "{}", again.text);
    assert_eq!(bases.state.request_count(), 2);
}

// ---------------------------------------------------------------------------------------------
// Policies
// ---------------------------------------------------------------------------------------------

/// The instance a change is made on acts on it at once, without waiting to be told by the database.
#[tokio::test]
async fn a_changed_policy_applies_at_once_where_it_was_changed() {
    let db = database!();
    let g = Gw::start_full(Some(&db.url), ON, "", false).await;
    let team = g.team("A").await;
    let key = g.key(json!({"team_id": team})).await;
    let path = format!("/admin/v1/cache/policies/team/{team}");

    // Remembers that this team has no policy.
    g.fine(&key, "other", json!({})).await;
    g.settled().await;
    assert!(g.fine(&key, "other", json!({})).await.hit());

    let (s, v) = g.admin(Method::PUT, &path, MASTER, Some(json!({"enabled": false}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!g.fine(&key, "other", json!({})).await.hit(), "turned off");

    let (s, _) = g.admin(Method::DELETE, &path, MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(g.fine(&key, "other", json!({})).await.hit(), "and back on");
}

#[tokio::test]
async fn a_model_can_have_its_own_treatment() {
    let groups = "  - name: never\n    cache: {enabled: false}\n    deployments:\n      - {id: never-1, provider: openai, model: mock-n, api_base: \"BASE\", api_key: mock-key}\n  - name: brief\n    cache: {ttl_secs: 1}\n    deployments:\n      - {id: brief-1, provider: openai, model: mock-q, api_base: \"BASE\", api_key: mock-key}\n";
    let bases = MockProvider::start("mock-key").await;
    let groups = groups.replace("BASE", &bases.openai_base());
    let g = Gw::start_with(None, ON, &groups).await;
    g.fine(MASTER, "never", json!({})).await;
    g.settled().await;
    assert_eq!(g.fine(MASTER, "never", json!({})).await.header("x-llmvega-cache-hit"), None);
    g.fine(MASTER, "brief", json!({})).await;
    g.settled().await;
    assert!(g.fine(MASTER, "brief", json!({})).await.hit());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!g.fine(MASTER, "brief", json!({})).await.hit());
}

#[tokio::test]
async fn a_project_has_the_last_word_then_a_team_then_a_model() {
    let db = database!();
    let bases = MockProvider::start("mock-key").await;
    let groups = format!(
        "  - name: never\n    cache: {{enabled: false}}\n    deployments:\n      - {{id: never-1, provider: openai, model: mock-n, api_base: \"{}\", api_key: mock-key}}\n",
        bases.openai_base()
    );
    let g = Gw::start_with(Some(&db.url), ON, &groups).await;
    let team = g.team("A").await;
    let project = g.make("/admin/v1/projects", MASTER, json!({"name": "P", "team_id": team})).await;
    let project = project["id"].as_str().unwrap().to_string();
    let in_team = g.key(json!({"team_id": team})).await;
    let in_project = g.key(json!({"team_id": team, "project_id": project})).await;
    let put = async |path: String, body: Value| {
        let (s, v) = g.admin(Method::PUT, &path, MASTER, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v
    };
    // Whether a cached answer comes back, tried with a question not yet asked.
    let mut seed = 0;
    let mut caches = async |key: &str, model: &str| {
        seed += 1;
        g.fine(key, model, json!({"seed": seed})).await;
        g.settled().await;
        g.fine(key, model, json!({"seed": seed})).await.hit()
    };
    let (team_path, project_path) =
        (format!("/admin/v1/cache/policies/team/{team}"), format!("/admin/v1/cache/policies/project/{project}"));

    assert!(!caches(&in_team, "never").await, "the model says no");
    assert!(caches(&in_team, "other").await, "and nothing says no here");

    // The team overrides the model, and the gateway.
    let row = put(team_path.clone(), json!({"enabled": true})).await;
    assert_eq!(row["team_id"], json!(team));
    assert!(caches(&in_team, "never").await);
    put(team_path.clone(), json!({"enabled": false})).await;
    assert!(!caches(&in_team, "other").await);

    // The project overrides the team, for its own keys.
    put(project_path.clone(), json!({"enabled": true})).await;
    assert!(caches(&in_project, "other").await);
    assert!(!caches(&in_team, "other").await);
    put(project_path.clone(), json!({"mode": "default_off"})).await;
    assert!(!caches(&in_project, "other").await, "leaving `enabled` out leaves the team's, which is off");

    // Removing them goes back to how it was.
    let (s, _) = g.admin(Method::DELETE, &project_path, MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = g.admin(Method::DELETE, &team_path, MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(caches(&in_project, "other").await);
    let (s, _) = g.admin(Method::DELETE, &team_path, MASTER, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // A policy can say how long, within the limit.
    put(team_path.clone(), json!({"ttl_secs": 1})).await;
    assert!(caches(&in_team, "other").await);
    g.fine(&in_team, "other", json!({"seed": 900})).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!g.fine(&in_team, "other", json!({"seed": 900})).await.hit());
    // And that only what asks is cached.
    put(team_path.clone(), json!({"mode": "default_off"})).await;
    assert_eq!(g.fine(&in_team, "other", json!({"seed": 901})).await.header("x-llmvega-cache-hit"), None);
    assert_eq!(
        g.fine(&in_team, "other", json!({"seed": 901, "cache": {"use-cache": true}}))
            .await
            .header("x-llmvega-cache-hit"),
        Some("false")
    );

    // Nonsense is refused.
    for bad in [json!({"mode": "sometimes"}), json!({"ttl_secs": 0}), json!({"ttl_secs": 1_000_000})] {
        let (s, _) = g.admin(Method::PUT, &team_path, MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let (s, _) = g.admin(Method::PUT, &format!("/admin/v1/cache/policies/org/{team}"), MASTER, Some(json!({}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let list = g.get("/admin/v1/cache/policies", MASTER).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    let one = g.get(&team_path, MASTER).await;
    assert_eq!(one["mode"], "default_off");
}

#[tokio::test]
async fn policies_are_for_those_who_answer_for_the_team() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let team_in = |name: &'static str| g.make("/admin/v1/teams", MASTER, json!({"name": name, "organization_id": org}));
    let (a, b) = (team_in("A").await, team_in("B").await);
    let (a, b) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
    let person = |email: &'static str, role: &'static str, scope_type: &'static str, scope_id: String| {
        let org = org.clone();
        let g = &g;
        async move {
            let user = g.make("/admin/v1/users", MASTER, json!({"email": email, "organization_id": org})).await;
            let user = user["id"].as_str().unwrap().to_string();
            if scope_type == "team" {
                let (s, v) = g
                    .admin(
                        Method::POST,
                        &format!("/admin/v1/teams/{scope_id}/members"),
                        MASTER,
                        Some(json!({"user_id": user})),
                    )
                    .await;
                assert!(s.is_success(), "{v}");
            }
            g.make(
                "/admin/v1/role_bindings",
                MASTER,
                json!({"user_id": user, "role": role, "scope_type": scope_type, "scope_id": scope_id}),
            )
            .await;
            g.key(json!({"user_id": user, "scopes": ["admin"]})).await
        }
    };
    let org_admin = person("o@a.test", "admin", "organization", org.clone()).await;
    let team_admin = person("t@a.test", "admin", "team", a.clone()).await;
    let viewer = person("v@a.test", "viewer", "team", a.clone()).await;
    let path = |team: &str| format!("/admin/v1/cache/policies/team/{team}");

    // Whoever answers for the organization sets its teams' policies.
    let (s, v) = g.admin(Method::PUT, &path(&a), &org_admin, Some(json!({"enabled": false}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // A team's own admin does not decide it for themselves, as with its budget.
    let (s, _) = g.admin(Method::PUT, &path(&a), &team_admin, Some(json!({"enabled": true}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(g.admin(Method::DELETE, &path(&a), &team_admin, None).await.0, StatusCode::FORBIDDEN);
    // But can see it, as can its viewers.
    assert_eq!(g.get(&path(&a), &team_admin).await["enabled"], false);
    assert_eq!(g.get(&path(&a), &viewer).await["enabled"], false);
    assert_eq!(g.get("/admin/v1/cache/policies", &viewer).await["data"].as_array().unwrap().len(), 1);
    // Another team's is not there as far as they know.
    g.admin(Method::PUT, &path(&b), MASTER, Some(json!({"enabled": false}))).await;
    assert_eq!(g.admin(Method::GET, &path(&b), &team_admin, None).await.0, StatusCode::NOT_FOUND);
    let seen = g.get("/admin/v1/cache/policies", &team_admin).await;
    assert!(!seen.to_string().contains(&b), "{seen}");
    assert_eq!(g.admin(Method::PUT, &path(&b), &team_admin, Some(json!({}))).await.0, StatusCode::NOT_FOUND);

    // Seeing the team is not seeing what it caches: that takes `cache:read`.
    g.make("/admin/v1/roles", MASTER, json!({"id": "team-reader", "name": "R", "permissions": ["teams:read"]})).await;
    let reader = person("r@a.test", "team-reader", "team", a.clone()).await;
    assert_eq!(g.admin(Method::GET, &path(&a), &reader, None).await.0, StatusCode::NOT_FOUND);
    let listed = g.get("/admin/v1/cache/policies", &reader).await;
    assert_eq!(listed["data"], json!([]), "{listed}");

    // It is on the record.
    let audit = g.get("/admin/v1/audit", MASTER).await;
    assert!(audit.to_string().contains("cache_policies.put"), "{audit}");
}

// ---------------------------------------------------------------------------------------------
// Looking after it
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn operators_can_see_how_it_is_set_up_without_secrets() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("LV_TEST_REDIS_URL not set; skipping");
        return;
    };
    let namespace = format!("cache{}", Uuid::new_v4().simple());
    // A password the server takes from anyone, so that one can be in the URL.
    let with_password = url.replacen("redis://", "redis://default:hunter2-secret@", 1);
    let top = format!(
        "cache: {{enabled: true, backend: redis, redis_url: \"{with_password}\", mode: default_off, ttl_secs: 77}}\nredis: {{url: \"{url}\", namespace: \"{namespace}\"}}\n"
    );
    let g = Gw::start(None, &top).await;
    let settings = g.get("/admin/v1/cache/settings", MASTER).await;
    assert_eq!(settings["backend"], "redis");
    assert_eq!(settings["mode"], "default_off");
    assert_eq!(settings["ttl_secs"], 77);
    assert_eq!(settings["source"], "file");
    assert!(!settings.to_string().contains("hunter2-secret"), "{settings}");
    assert!(settings["redis_url"].as_str().unwrap().contains("credentials hidden"), "{settings}");
    let test = g.admin(Method::POST, "/admin/v1/cache/settings/test", MASTER, None).await;
    assert_eq!((test.0, test.1["ok"].clone()), (StatusCode::OK, json!(true)), "{:?}", test.1);
    assert_eq!(g.get("/admin/v1/cache/ping", MASTER).await["ok"], true);
}

#[tokio::test]
async fn with_the_cache_off_the_routes_say_so() {
    let g = Gw::start(None, "").await;
    assert_eq!(g.get("/admin/v1/cache/settings", MASTER).await["enabled"], false);
    for (method, path) in [
        (Method::GET, "/admin/v1/cache/ping"),
        (Method::GET, "/admin/v1/cache/redis/info"),
        (Method::POST, "/admin/v1/cache/settings/test"),
        (Method::POST, "/admin/v1/cache/flushall"),
    ] {
        assert_eq!(g.admin(method, path, MASTER, None).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    }
    // And a memory cache has no Redis to report on.
    let g = Gw::start(None, ON).await;
    assert_eq!(
        g.admin(Method::GET, "/admin/v1/cache/redis/info", MASTER, None).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn answers_can_be_thrown_away_by_those_they_belong_to() {
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let team_in = |name: &'static str| g.make("/admin/v1/teams", MASTER, json!({"name": name, "organization_id": org}));
    let (a, b) = (team_in("A").await, team_in("B").await);
    let (a, b) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
    let (in_a, in_b) = (g.key(json!({"team_id": a})).await, g.key(json!({"team_id": b})).await);

    let user = g.make("/admin/v1/users", MASTER, json!({"email": "t@a.test", "organization_id": org})).await;
    let user = user["id"].as_str().unwrap().to_string();
    let (s, v) =
        g.admin(Method::POST, &format!("/admin/v1/teams/{a}/members"), MASTER, Some(json!({"user_id": user}))).await;
    assert!(s.is_success(), "{v}");
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": user, "role": "admin", "scope_type": "team", "scope_id": a}),
    )
    .await;
    let team_admin = g.key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let watcher = g.make("/admin/v1/users", MASTER, json!({"email": "v@a.test", "organization_id": org})).await;
    let watcher = watcher["id"].as_str().unwrap().to_string();
    let (s, v) =
        g.admin(Method::POST, &format!("/admin/v1/teams/{a}/members"), MASTER, Some(json!({"user_id": watcher}))).await;
    assert!(s.is_success(), "{v}");
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": watcher, "role": "viewer", "scope_type": "team", "scope_id": a}),
    )
    .await;
    let viewer = g.key(json!({"user_id": watcher, "scopes": ["admin"]})).await;
    let delete = async |key: &str, body: Value| g.admin(Method::POST, "/admin/v1/cache/delete", key, Some(body)).await;

    let first_a = g.fine(&in_a, "other", json!({})).await;
    let key_a = first_a.header("x-llmvega-cache-key").unwrap().to_string();
    let first_b = g.fine(&in_b, "other", json!({})).await;
    let key_b = first_b.header("x-llmvega-cache-key").unwrap().to_string();
    g.fine(&in_a, "other", json!({"seed": 1})).await;
    g.settled().await;

    // Not someone else's, by key or by namespace, and it does not say whether there is such a thing.
    assert_eq!(delete(&team_admin, json!({"keys": [key_b.clone()]})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(delete(&team_admin, json!({"namespace": format!("team-{b}")})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(delete(&team_admin, json!({"keys": [key_a.clone(), key_b.clone()]})).await.0, StatusCode::NOT_FOUND);
    // Being able to look is not being able to throw away, even in one's own team.
    assert_eq!(delete(&viewer, json!({"keys": [key_a.clone()]})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(delete(&viewer, json!({"namespace": format!("team-{a}")})).await.0, StatusCode::FORBIDDEN);
    assert!(g.fine(&in_a, "other", json!({})).await.hit(), "refused as a whole, so that one stays");
    assert!(g.fine(&in_b, "other", json!({})).await.hit());
    // Nor what is everyone's.
    assert_eq!(delete(&team_admin, json!({"keys": ["shared/abc"]})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(delete(&team_admin, json!({"namespace": "shared"})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(delete(&team_admin, json!({"namespace": "master"})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.admin(Method::POST, "/admin/v1/cache/flushall", &team_admin, None).await.0, StatusCode::FORBIDDEN);
    // Nor is it a way to get at anything else.
    for bad in [
        json!({"keys": ["../x/abc"]}),
        json!({"namespace": "../x"}),
        json!({"namespace": ""}),
        json!({"namespace": "team-x.sub-y"}),
        json!({}),
        json!({"keys": [], "namespace": "x"}),
    ] {
        assert_eq!(delete(&team_admin, bad.clone()).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    // One of its own goes.
    let (s, v) = delete(&team_admin, json!({"keys": [key_a]})).await;
    assert_eq!((s, v["removed"].clone()), (StatusCode::OK, json!(1)), "{v}");
    assert!(!g.fine(&in_a, "other", json!({})).await.hit());
    assert!(g.fine(&in_a, "other", json!({"seed": 1})).await.hit());
    g.settled().await;
    // All of its own go, and nothing of anyone else's.
    let (s, v) = delete(&team_admin, json!({"namespace": format!("team-{a}")})).await;
    assert_eq!((s, v["removed"].clone()), (StatusCode::OK, json!(2)), "{v}");
    assert!(!g.fine(&in_a, "other", json!({"seed": 1})).await.hit());
    assert!(g.fine(&in_b, "other", json!({})).await.hit());
    g.settled().await;

    // The whole of it is for the instance's own.
    let (s, v) = g.admin(Method::POST, "/admin/v1/cache/flushall", MASTER, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!g.fine(&in_b, "other", json!({})).await.hit());

    let audit = g.get("/admin/v1/audit", MASTER).await.to_string();
    assert!(audit.contains("cache.delete") && audit.contains("everything"), "{audit}");
}

#[test]
fn the_configuration_is_checked() {
    let check = |cache: &str, rest: &str| {
        let yaml = format!(
            "auth: {{master_key: {MASTER}{rest}}}\ncache: {cache}\nmodel_groups: [{{name: m, deployments: [{{provider: openai, model: m, api_key: k}}]}}]\n"
        );
        Config::from_yaml(&yaml, &|_| None).map(|_| ()).map_err(|e| e.to_string())
    };
    assert!(check("{enabled: true}", "").is_ok());
    assert!(check("{enabled: true, call_types: [image]}", "").unwrap_err().contains("cannot be cached"));
    assert!(check("{enabled: true, call_types: [speech]}", "").unwrap_err().contains("cannot be cached"));
    assert!(check("{ttl_secs: 0}", "").is_err());
    assert!(check("{ttl_secs: 100, max_ttl_secs: 10}", "").is_err());
    assert!(check("{enabled: true, backend: disk}", "").unwrap_err().contains("disk_path"));
    assert!(check("{enabled: true, backend: redis}", "").unwrap_err().contains("redis_url"));
    let redis = |more: &str| check(&format!("{{enabled: true, encrypt: false, backend: redis, {more}}}"), "");
    assert!(
        redis("redis_url: \"redis://h\", redis: {urls: [\"redis://h\"]}").unwrap_err().contains("one or the other")
    );
    assert!(redis("redis: {urls: [\"redis://a\", \"redis://b\"]}").unwrap_err().contains("standalone takes one"));
    assert!(redis("redis: {mode: sentinel, urls: [\"redis://s\"]}").unwrap_err().contains("master_name"));
    assert!(redis("redis: {mode: sentinel, urls: [\"redis://s\"], master_name: m}").is_ok());
    assert!(redis("redis: {mode: cluster, urls: []}").unwrap_err().contains("at least one"));
    assert!(redis("redis: {mode: cluster, urls: [\"http://n\"]}").unwrap_err().contains("redis:// or rediss://"));
    assert!(redis("redis: {mode: cluster, urls: [\"redis://n\"], password: p}").unwrap_err().contains("for sentinel"));
    assert!(redis("redis: {mode: sentinel, urls: [\"redis://s\"], master_name: m, ca_file: /x}").is_err());
    let object =
        |kind: &str, more: &str| check(&format!("{{enabled: true, encrypt: false, backend: {kind}{more}}}"), "");
    assert!(object("s3", "").unwrap_err().contains("cache.s3"));
    assert!(object("s3", ", s3: {bucket: b}").unwrap_err().contains("region"));
    assert!(object("s3", ", s3: {bucket: b, region: r, access_key_id: a}").unwrap_err().contains("together"));
    assert!(object("s3", ", s3: {bucket: b, region: r, endpoint: \"ftp://x\"}").unwrap_err().contains("http(s)"));
    assert!(object("s3", ", s3: {bucket: b, region: r}").is_ok());
    assert!(object("azure", "").unwrap_err().contains("cache.azure"));
    assert!(object("azure", ", azure: {account: a, container: c}").unwrap_err().contains("one of"));
    assert!(
        object("azure", ", azure: {account: a, container: c, access_key: k, sas_token: t}")
            .unwrap_err()
            .contains("one of")
    );
    assert!(object("azure", ", azure: {account: a, container: c, sas_token: t}").is_ok());
    // Answers leaving the process are encrypted, and that takes a key, or saying they need not be.
    let sealed = "{enabled: true, backend: disk, disk_path: /tmp/x}";
    assert!(check(sealed, "").unwrap_err().contains("key_pepper"));
    assert!(check(sealed, &format!(", key_pepper: {PEPPER}")).is_ok());
    assert!(check("{enabled: true, backend: disk, disk_path: /tmp/x, encrypt: false}", "").is_ok());
    assert!(check("{enabled: true, unknown: 1}", "").is_err());
    let group = "auth: {master_key: x}\nmodel_groups: [{name: m, cache: {ttl_secs: 999999999}, deployments: [{provider: openai, model: m, api_key: k}]}]\n";
    assert!(Config::from_yaml(group, &|_| None).is_err());
}

// ---------------------------------------------------------------------------------------------
// Settings changed while running, and the other backends
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn settings_changed_while_running_apply_on_every_instance() {
    let db = database!();
    // The first hears of no change but its own, so what it does it does itself.
    let one = Gw::start_full(Some(&db.url), ON, "", false).await;
    let two = Gw::start(Some(&db.url), ON).await;
    let directory = temporary("runtime");
    std::fs::create_dir_all(&directory).unwrap();
    // A loaded machine can take longer than the usual 100 ms to read an entry, which would count as
    // a miss; this is about where the settings apply, so reading is given all the time it needs.
    let settings =
        json!({"enabled": true, "backend": "disk", "disk_path": directory, "ttl_secs": 60, "lookup_timeout_ms": 10000});

    let (s, v) = one.admin(Method::PUT, "/admin/v1/cache/settings", MASTER, Some(settings.clone())).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["backend"].clone(), v["source"].clone()), (json!("disk"), json!("runtime")), "{v}");
    let seen = one.get("/admin/v1/cache/settings", MASTER).await;
    assert_eq!((seen["source"].clone(), seen["ttl_secs"].clone()), (json!("runtime"), json!(60)), "{seen}");
    assert!(seen["updated_by"].is_string(), "{seen}");

    // In use here at once: what is answered lands in the directory.
    one.fine(MASTER, "other", json!({})).await;
    files_written(&directory, 1).await;
    // And on the other instance once it hears of it, which then answers from the same files.
    // Up to a minute: a loaded machine can be slow to pass the change on.
    let mut heard = false;
    for _ in 0..1200 {
        if two.get("/admin/v1/cache/settings", MASTER).await["source"] == "runtime" {
            heard = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(heard, "the other instance never took up the settings");
    assert!(two.fine(MASTER, "other", json!({})).await.hit());
    assert_eq!(one.calls() + two.calls(), 1);

    // Settings that cannot work change nothing.
    for bad in [
        json!({"enabled": true, "backend": "s3"}),
        json!({"enabled": true, "unknown": 1}),
        json!({"enabled": true, "ttl_secs": 0}),
        json!({"enabled": true, "backend": "redis", "redis_url": "redis://127.0.0.1:1"}),
        // Opens, but an entry cannot be written there.
        json!({"enabled": true, "backend": "disk", "disk_path": "/dev/null/cache"}),
    ] {
        let (s, v) = one.admin(Method::PUT, "/admin/v1/cache/settings", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }
    assert_eq!(one.get("/admin/v1/cache/settings", MASTER).await["backend"], "disk");

    // Settings can be tried without being used.
    let (s, v) = one.admin(Method::POST, "/admin/v1/cache/settings/test", MASTER, Some(json!({"enabled": true}))).await;
    assert_eq!((s, v["backend"].clone(), v["ok"].clone()), (StatusCode::OK, json!("memory"), json!(true)), "{v}");
    let unreachable = json!({"enabled": true, "backend": "redis", "redis_url": "redis://127.0.0.1:1"});
    assert_eq!(
        one.admin(Method::POST, "/admin/v1/cache/settings/test", MASTER, Some(unreachable)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(one.get("/admin/v1/cache/settings", MASTER).await["backend"], "disk");

    // Removed, the configuration file's apply again, here and there.
    let (s, _) = one.admin(Method::DELETE, "/admin/v1/cache/settings", MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let back = one.get("/admin/v1/cache/settings", MASTER).await;
    assert_eq!((back["backend"].clone(), back["source"].clone()), (json!("memory"), json!("file")), "{back}");
    assert_eq!(one.admin(Method::DELETE, "/admin/v1/cache/settings", MASTER, None).await.0, StatusCode::NOT_FOUND);
    let mut back_there = false;
    for _ in 0..400 {
        if two.get("/admin/v1/cache/settings", MASTER).await["source"] == "file" {
            back_there = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(back_there);
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn settings_keep_their_secrets() {
    let Ok(url) = std::env::var("LV_TEST_REDIS_URL") else {
        eprintln!("LV_TEST_REDIS_URL not set; skipping");
        return;
    };
    let db = database!();
    let g = Gw::start(Some(&db.url), ON).await;
    // A password the server takes from anyone, so that one can be in the URL.
    let secret = "hunter2-secret";
    let with_password = url.replacen("redis://", &format!("redis://default:{secret}@"), 1);
    let settings = json!({"enabled": true, "backend": "redis", "redis_url": with_password});
    let (s, v) = g.admin(Method::PUT, "/admin/v1/cache/settings", MASTER, Some(settings)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!v.to_string().contains(secret), "{v}");
    assert!(!g.get("/admin/v1/cache/settings", MASTER).await.to_string().contains(secret));
    let audit = g.get("/admin/v1/audit", MASTER).await.to_string();
    assert!(audit.contains("cache_settings.put") && !audit.contains(secret), "{audit}");
    let saved = db.store.cache_settings().await.unwrap().expect("saved");
    assert!(!String::from_utf8_lossy(&saved.sealed).contains(secret), "sealed, not plain");
    assert!(!String::from_utf8_lossy(&saved.sealed).contains("redis_url"));

    // Only the instance's own decide them.
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await["id"].as_str().unwrap().to_string();
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "o@a.test", "organization_id": org})).await;
    let user = user["id"].as_str().unwrap().to_string();
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": user, "role": "admin", "scope_type": "organization", "scope_id": org}),
    )
    .await;
    let org_admin = g.key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let (s, _) = g.admin(Method::PUT, "/admin/v1/cache/settings", &org_admin, Some(json!({"enabled": false}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(g.admin(Method::DELETE, "/admin/v1/cache/settings", &org_admin, None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.get("/admin/v1/cache/settings", MASTER).await["backend"], "redis");
}

fn listed(variable: &str) -> Option<Vec<String>> {
    Some(std::env::var(variable).ok()?.split(',').map(str::to_string).collect())
}

/// Through Sentinel and through a cluster, from `scripts/redis-topologies.sh`.
#[tokio::test]
async fn the_gateway_caches_through_sentinel_and_a_cluster() {
    let (Some(sentinels), Some(nodes)) = (listed("LV_TEST_REDIS_SENTINELS"), listed("LV_TEST_REDIS_CLUSTER")) else {
        eprintln!("skipping: LV_TEST_REDIS_SENTINELS and LV_TEST_REDIS_CLUSTER are not set");
        return;
    };
    let quoted = |urls: &[String]| urls.iter().map(|u| format!("\"{u}\"")).collect::<Vec<_>>().join(", ");
    for redis in [
        format!("{{mode: sentinel, urls: [{}], master_name: mymaster}}", quoted(&sentinels)),
        format!("{{mode: cluster, urls: [{}]}}", quoted(&nodes)),
    ] {
        let top = format!("cache: {{enabled: true, backend: redis, redis: {redis}}}\n");
        let g = Gw::start(None, &top).await;
        let seed = Uuid::new_v4().to_string();
        g.fine(MASTER, "other", json!({"user": seed})).await;
        g.settled().await;
        assert!(g.fine(MASTER, "other", json!({"user": seed})).await.hit(), "{redis}");
        assert_eq!(g.calls(), 1, "{redis}");
        let info = g.get("/admin/v1/cache/redis/info", MASTER).await;
        assert!(info.get("used_memory").is_some(), "{info}");
    }
}

#[tokio::test]
async fn the_gateway_caches_in_azure_blob_storage() {
    let (Ok(endpoint), Ok(account), Ok(key)) = (
        std::env::var("LV_TEST_AZURE_ENDPOINT"),
        std::env::var("LV_TEST_AZURE_ACCOUNT"),
        std::env::var("LV_TEST_AZURE_KEY"),
    ) else {
        eprintln!("skipping: LV_TEST_AZURE_ENDPOINT is not set (scripts/object-stores.sh up)");
        return;
    };
    let container = format!("gateway{}", Uuid::new_v4().simple());
    let target = lv_cache::AzureTarget {
        account: account.clone(),
        container: container.clone(),
        endpoint: Some(endpoint.clone()),
        auth: lv_cache::AzureAuth::SharedKey(key.clone()),
        prefix: String::new(),
    };
    lv_cache::azure_create_container(&target).await.unwrap();
    let top = format!(
        "cache: {{enabled: true, backend: azure, azure: {{account: {account}, container: {container}, endpoint: \"{endpoint}\", access_key: \"{key}\"}}}}\n"
    );
    let g = Gw::start(None, &top).await;
    let body = json!({"model": "other", "messages": [{"role": "user", "content": "the-launch-code-is-swordfish"}]});
    let first = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let mut again = None;
    for _ in 0..50 {
        g.settled().await;
        let answer = g.send(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone()), &[]).await;
        if answer.hit() {
            again = Some(answer);
            break;
        }
    }
    let again = again.expect("never answered from Azure");
    assert_eq!(again.text, first.text);
    let test = g.admin(Method::POST, "/admin/v1/cache/settings/test", MASTER, None).await;
    assert_eq!((test.1["backend"].clone(), test.1["ok"].clone()), (json!("azure"), json!(true)), "{:?}", test.1);
    // What is stored there is sealed.
    let backend = lv_cache::azure_cache(&target, 1 << 30, Duration::from_secs(3600)).unwrap();
    let key = first.header("x-llmvega-cache-key").unwrap();
    let stored = backend.get(key).await.unwrap().expect("stored under its key");
    assert!(!String::from_utf8_lossy(&stored).contains("swordfish"));
}
