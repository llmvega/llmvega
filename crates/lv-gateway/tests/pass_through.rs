//! Pass-through routes from the outside: each provider's own API goes through as it was sent, with
//! the provider's credentials in place of the gateway's key (Bedrock's signed afresh), comes back
//! as the provider gave it, streamed, and is recorded with what it used and cost. Routes need their
//! scope. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_providers::sigv4;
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

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: Arc<MockProvider>,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str, top: &str) -> Self {
        let mock = Arc::new(MockProvider::start("mock-key").await);
        let oa = mock.openai_base();
        let root = mock.anthropic_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
pass_through:
  routes:
    - {{name: openai, path: /openai, provider: openai, deployment: gpt-1}}
    - {{name: anthropic, path: /anthropic, provider: anthropic}}
    - {{name: gemini, path: /gemini, provider: gemini}}
    - {{name: vertex, path: /vertex_ai, provider: vertex_ai}}
    - {{name: bedrock, path: /bedrock, provider: bedrock}}
    - {{name: cohere, path: /cohere, provider: cohere}}
    - {{name: azure, path: /azure, provider: azure}}
    - {{name: tools, path: /svc/tools, target: "{root}/echo", headers: {{X-Service-Key: svc-secret}}}}
    - {{name: nowhere, path: /nowhere, target: "http://127.0.0.1:9", timeout_ms: 3000}}
{top}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.01", output_cost_per_token: "0.02"}}}}
  - name: claude
    deployments:
      - {{id: claude-1, provider: anthropic, model: mock-claude, api_base: "{root}", api_key: mock-key, prices: {{input_cost_per_token: "0.001", output_cost_per_token: "0.002"}}}}
  - name: gemini
    deployments:
      - {{id: gem-1, provider: gemini, model: mock-gemini, api_base: "{root}", api_key: mock-key}}
  - name: vertex
    deployments:
      - provider: vertex_ai
        id: vx-1
        model: gemini-2.5-flash
        api_base: "{root}"
        region: us-central1
        credentials: {{access_token: ya29.mock-static, vertex_project: proj-1}}
  - name: bedrock
    deployments:
      - provider: bedrock
        id: br-1
        model: "anthropic.mock-v1:0"
        api_base: "{root}"
        region: us-east-1
        credentials: {{aws_access_key_id: AKIDTEST, aws_secret_access_key: secret}}
        prices: {{input_cost_per_token: "0.003", output_cost_per_token: "0.004"}}
  - name: cohere
    deployments:
      - {{id: co-1, provider: cohere, model: mock-command, api_base: "{root}", api_key: mock-key}}
  - name: az
    deployments:
      - {{id: az-1, provider: azure, model: my-deployment, api_base: "{root}", api_key: mock-key, api_version: "2024-10-21"}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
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
        Self { base, client: reqwest::Client::new(), mock, _state: state, _shutdown: tx }
    }

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Value {
        let mut r = self.client.request(method.clone(), format!("{}{path}", self.base)).bearer_auth(MASTER);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        assert!(status.is_success(), "{method} {path}: {status} {v}");
        v
    }

    async fn key(&self, scopes: &[&str]) -> String {
        let v = self.ok(Method::POST, "/admin/v1/keys", Some(json!({"scopes": scopes}))).await;
        v["key"].as_str().unwrap().to_string()
    }

    /// A raw request, with headers and a body as given.
    async fn raw(&self, method: Method, path: &str, headers: &[(&str, &str)], body: &[u8]) -> reqwest::Response {
        let mut r = self.client.request(method, format!("{}{path}", self.base));
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.body(body.to_vec()).send().await.unwrap()
    }

    /// What the mock last received at `path`.
    fn received(&self, path: &str) -> lv_mock_provider::RecordedRequest {
        self.mock
            .state
            .requests()
            .into_iter()
            .rev()
            .find(|r| r.path == path)
            .unwrap_or_else(|| panic!("nothing at {path}"))
    }

    /// The request log's pass-through records, once `n` have arrived.
    async fn logged(&self, n: usize) -> Vec<Value> {
        for _ in 0..100 {
            let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", None).await;
            let rows: Vec<Value> =
                v["data"].as_array().unwrap().iter().filter(|r| r["call_type"] == "pass_through").cloned().collect();
            if rows.len() >= n {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("fewer than {n} pass-through requests were recorded");
    }
}

fn tagged<'a>(rows: &'a [Value], route: &str) -> Vec<&'a Value> {
    let tag = format!("pass_through:{route}");
    rows.iter().filter(|r| r["tags"].as_array().is_some_and(|t| t.iter().any(|x| x == tag.as_str()))).collect()
}

fn decimal(v: &Value) -> f64 {
    v.as_str().map(|s| s.parse().unwrap()).or_else(|| v.as_f64()).unwrap_or_else(|| panic!("not a number: {v}"))
}

#[tokio::test]
async fn each_providers_own_api_goes_through_with_its_credentials_and_is_costed() {
    let db = database!();
    let g = Gw::start(&db.url, "").await;
    let key = g.key(&["pass_through"]).await;
    let bearer = format!("Bearer {key}");
    let json_ct = ("content-type", "application/json");

    // OpenAI, as its SDK sends it with `base_url` set to `<gateway>/openai/v1`.
    let sent = br#"{"model": "mock-a",   "messages": [{"role": "user", "content": "one two"}]}"#;
    let resp = g.raw(Method::POST, "/openai/v1/chat/completions", &[("authorization", &bearer), json_ct], sent).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cost_header = resp.headers().get("x-llmvega-response-cost").map(|v| v.to_str().unwrap().to_string());
    let answer: Value = resp.json().await.unwrap();
    assert_eq!(answer["choices"][0]["message"]["content"], "Echo: one two", "{answer}");
    let got = g.received("/v1/chat/completions");
    assert_eq!(got.headers["authorization"], "Bearer mock-key", "the provider's key, not the gateway's");
    let (p, c) =
        (answer["usage"]["prompt_tokens"].as_f64().unwrap(), answer["usage"]["completion_tokens"].as_f64().unwrap());
    let expected = p * 0.01 + c * 0.02;
    assert!((decimal(&json!(cost_header.unwrap())) - expected).abs() < 1e-9);

    // Anthropic, with its own version header kept and the key sent as Anthropic's clients do.
    let sent = br#"{"model":"mock-claude","max_tokens":20,"messages":[{"role":"user","content":"hello there"}]}"#;
    let resp = g
        .raw(
            Method::POST,
            "/anthropic/v1/messages",
            &[("x-api-key", &key), ("anthropic-version", "2023-06-01"), json_ct],
            sent,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());
    let got = g.received("/v1/messages");
    assert_eq!(got.headers["x-api-key"], "mock-key");
    assert_eq!(got.headers["anthropic-version"], "2023-06-01");

    // Gemini, with the gateway's key as a query parameter, which does not go on.
    let sent = br#"{"contents":[{"role":"user","parts":[{"text":"hi gemini"}]}]}"#;
    let path = format!("/gemini/v1beta/models/mock-gemini:generateContent?key={key}");
    let resp = g.raw(Method::POST, &path, &[json_ct], sent).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());
    let got = g.received("/v1beta/models/mock-gemini:generateContent");
    assert_eq!(got.headers["x-goog-api-key"], "mock-key");

    // Vertex AI, with the deployment's Google token.
    let path =
        "/vertex_ai/v1/projects/proj-1/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent";
    let resp = g.raw(Method::POST, path, &[("authorization", &bearer), json_ct], sent).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());

    // Cohere.
    let sent = br#"{"model":"mock-command","messages":[{"role":"user","content":"hi cohere"}]}"#;
    let resp = g.raw(Method::POST, "/cohere/v2/chat", &[("authorization", &bearer), json_ct], sent).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());
    assert_eq!(g.received("/v2/chat").headers["authorization"], "Bearer mock-key");

    // Azure OpenAI, with the key in Azure's header and the caller's api-version.
    let sent = br#"{"messages":[{"role":"user","content":"hi azure"}]}"#;
    let path = "/azure/openai/deployments/my-deployment/chat/completions?api-version=2024-10-21";
    let resp = g.raw(Method::POST, path, &[("api-key", &key), json_ct], sent).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());
    // The mock answers Azure as OpenAI, once Azure's key and api-version are right.
    let got = g.received("/v1/chat/completions");
    assert_eq!((got.headers["api-key"].as_str(), got.body["model"].as_str()), ("mock-key", Some("my-deployment")));

    // Bedrock, from a client that signs with the gateway's key as its access key: the request is
    // signed again with the deployment's credentials, over exactly what is sent.
    let sent = br#"{"messages":[{"role":"user","content":[{"text":"hi bedrock"}]}]}"#;
    let aws = format!(
        "AWS4-HMAC-SHA256 Credential={key}/20260101/us-east-1/bedrock/aws4_request, SignedHeaders=host;x-amz-date, Signature=00"
    );
    let path = "/model/anthropic.mock-v1%3A0/converse";
    let resp = g
        .raw(
            Method::POST,
            &format!("/bedrock{path}"),
            &[("authorization", &aws), ("x-amz-date", "20260101T000000Z"), json_ct],
            sent,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text().await.unwrap());
    let got = g.received("/model/anthropic.mock-v1:0/converse");
    let date = got.headers["x-amz-date"].clone();
    assert_ne!(date, "20260101T000000Z", "signed now, not with the client's date");
    let host = g.mock.anthropic_base().trim_start_matches("http://").to_string();
    let creds = sigv4::AwsCredentials {
        access_key_id: "AKIDTEST".into(),
        secret_access_key: "secret".into(),
        session_token: None,
    };
    let expected = sigv4::compute(
        &sigv4::SigningInput {
            method: "POST",
            canonical_uri: &sigv4::uri_encode(path, true),
            canonical_query: "",
            headers: &[("host".to_string(), host), ("x-amz-date".to_string(), date.clone())],
            payload: sent,
            region: "us-east-1",
            service: "bedrock",
            amz_date: &date,
        },
        &creds,
    );
    let authorization = &got.headers["authorization"];
    assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/"), "{authorization}");
    assert!(
        authorization.ends_with(&format!("Signature={}", expected.signature)),
        "a valid signature: {authorization}"
    );

    // Bedrock's stream, an AWS event stream, passes through as it is, and its usage is read.
    let resp = g
        .raw(
            Method::POST,
            "/bedrock/model/anthropic.mock-v1%3A0/converse-stream",
            &[("authorization", &aws), json_ct],
            sent,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "application/vnd.amazon.eventstream");
    let mut decoder = lv_providers::EventStreamDecoder::new();
    let messages = decoder.push(&resp.bytes().await.unwrap()).unwrap();
    assert!(messages.iter().any(|m| m.header(":event-type") == Some("metadata")), "the stream arrived whole");

    // Everything is recorded, with its usage, and costed where the deployment has a price.
    let rows = g.logged(8).await;
    for route in ["openai", "anthropic", "gemini", "vertex", "cohere", "azure", "bedrock"] {
        let mine = tagged(&rows, route);
        assert!(!mine.is_empty(), "{route} was recorded");
        for r in &mine {
            assert_eq!(r["status"], "success", "{route}: {r}");
            assert!(r["prompt_tokens"].as_i64() > Some(0) && r["completion_tokens"].as_i64() > Some(0), "{route}: {r}");
            assert_eq!(r["usage_estimated"], false, "{route}: usage was read, not guessed: {r}");
        }
    }
    let openai = tagged(&rows, "openai")[0];
    assert_eq!((openai["provider"].as_str(), openai["upstream_model"].as_str()), (Some("openai"), Some("mock-a")));
    assert_eq!(openai["deployment_id"], "gpt-1");
    assert!((decimal(&openai["cost"]) - expected_cost(openai, 0.01, 0.02)).abs() < 1e-9, "{openai}");
    let claude = tagged(&rows, "anthropic")[0];
    assert!((decimal(&claude["cost"]) - expected_cost(claude, 0.001, 0.002)).abs() < 1e-9, "{claude}");
    let bedrock = tagged(&rows, "bedrock");
    assert_eq!(bedrock.len(), 2);
    assert!(bedrock.iter().any(|r| r["stream"] == true), "the stream is recorded as one");
    for r in bedrock {
        assert_eq!(r["upstream_model"], "anthropic.mock-v1:0");
        assert!((decimal(&r["cost"]) - expected_cost(r, 0.003, 0.004)).abs() < 1e-9, "{r}");
    }
    let azure = tagged(&rows, "azure")[0];
    assert_eq!(azure["upstream_model"], "my-deployment", "named by the path: {azure}");
}

fn expected_cost(row: &Value, input: f64, output: f64) -> f64 {
    row["prompt_tokens"].as_f64().unwrap() * input + row["completion_tokens"].as_f64().unwrap() * output
}

#[tokio::test]
async fn any_service_gets_the_request_byte_for_byte_with_its_own_credentials() {
    let db = database!();
    let g = Gw::start(&db.url, "").await;
    let key = g.key(&["pass_through:tools"]).await;
    let bearer = format!("Bearer {key}");
    // Odd spacing, a field the gateway knows nothing of, and a query, all as sent.
    let sent = b"{ \"anything\" :  [1, 2,3],\n \"model\": \"tool-model\" }";
    let resp = g
        .raw(
            Method::PUT,
            "/svc/tools/a/b%20c?x=1&key=gone&y=two",
            &[
                ("authorization", &bearer),
                ("content-type", "application/json"),
                ("x-custom", "kept"),
                ("x-service-key", "the caller's, replaced"),
                ("x-llmvega-tags", "team-a"),
                ("cookie", "s=1"),
            ],
            sent,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-echo"], "yes", "the service's own headers come back");
    assert!(resp.headers().get("set-cookie").is_none(), "but not its cookies");
    let echoed: Value = resp.json().await.unwrap();
    assert_eq!(echoed["method"], "PUT");
    assert_eq!(echoed["path"], "/echo/a/b%20c");
    assert_eq!(echoed["query"], "x=1&y=two", "the gateway's `key` taken out");
    assert_eq!(echoed["body"].as_str().unwrap().as_bytes(), sent, "byte for byte");
    let h = &echoed["headers"];
    assert_eq!(h["x-custom"], "kept");
    assert_eq!(h["x-service-key"], "svc-secret", "the route's credential, not the caller's");
    assert_eq!(h["content-type"], "application/json");
    for gone in ["authorization", "cookie", "x-llmvega-tags"] {
        assert!(h.get(gone).is_none(), "{gone} stays at the gateway: {h}");
    }
    assert!(!h.to_string().contains(&key), "the gateway's key goes nowhere");

    // A stream comes back as it is sent, and its usage is read.
    let resp = g.raw(Method::POST, "/svc/tools/x/stream", &[("authorization", &bearer)], b"{}").await;
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let text = resp.text().await.unwrap();
    assert!(text.contains("\"a b\"") && text.ends_with("data: [DONE]\n\n"), "{text}");

    // The service's own errors come back as it gave them.
    let resp = g.raw(Method::POST, "/svc/tools/status-418", &[("authorization", &bearer)], b"{}").await;
    assert_eq!(resp.status(), StatusCode::IM_A_TEAPOT);
    assert_eq!(resp.json::<Value>().await.unwrap()["error"]["code"], "said_no");

    let rows = g.logged(3).await;
    let tools = tagged(&rows, "tools");
    assert_eq!(tools.len(), 3);
    let streamed = tools.iter().find(|r| r["stream"] == true).expect("the stream was recorded");
    assert_eq!((streamed["prompt_tokens"].as_i64(), streamed["completion_tokens"].as_i64()), (Some(4), Some(6)));
    let plain = tools.iter().find(|r| r["stream"] == false && r["status"] == "success").unwrap();
    assert_eq!(plain["requested_model"], "tool-model");
    assert_eq!((plain["prompt_tokens"].as_i64(), plain["completion_tokens"].as_i64()), (Some(2), Some(3)));
    assert!(plain["cost"].is_null(), "no price is known for another service: {plain}");
    let failed = tools.iter().find(|r| r["status"] == "error").unwrap();
    assert_eq!((failed["http_status"].as_i64(), failed["error_code"].as_str()), (Some(418), Some("said_no")));
}

#[tokio::test]
async fn routes_need_their_scope_and_fail_plainly() {
    let db = database!();
    let g = Gw::start(&db.url, "").await;
    let models_only = g.key(&["inference"]).await;
    let one_route = g.key(&["pass_through:anthropic"]).await;
    let body = br#"{"model":"mock-claude","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#;
    let call = |key: String, path: &'static str| {
        let g = &g;
        async move {
            g.raw(
                Method::POST,
                path,
                &[("x-api-key", &key), ("anthropic-version", "2023-06-01"), ("content-type", "application/json")],
                body,
            )
            .await
            .status()
        }
    };
    assert_eq!(call(models_only.clone(), "/anthropic/v1/messages").await, StatusCode::FORBIDDEN);
    assert_eq!(call(one_route.clone(), "/anthropic/v1/messages").await, StatusCode::OK);
    assert_eq!(call(one_route.clone(), "/openai/v1/chat/completions").await, StatusCode::FORBIDDEN);
    assert_eq!(call(String::new(), "/anthropic/v1/messages").await, StatusCode::UNAUTHORIZED);
    // A key cannot be given scopes that are not scopes.
    let resp = g
        .client
        .post(format!("{}/admin/v1/keys", g.base))
        .bearer_auth(MASTER)
        .json(&json!({"scopes": ["pass_through:no such route!"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // A service that cannot be reached is a gateway error, recorded as one.
    let master = format!("Bearer {MASTER}");
    let resp = g.raw(Method::GET, "/nowhere/x", &[("authorization", &master)], b"").await;
    assert!(resp.status().is_server_error(), "{}", resp.status());
}

#[tokio::test]
async fn routes_are_refused_where_guardrails_apply() {
    let db = database!();
    let top = r#"
guardrails:
  - {name: pii, kind: builtin, builtin: {pii: {action: block}}, default_on: true}
"#;
    let g = Gw::start(&db.url, top).await;
    let key = g.key(&["pass_through"]).await;
    let resp = g
        .raw(
            Method::POST,
            "/cohere/v2/chat",
            &[("authorization", &format!("Bearer {key}")), ("content-type", "application/json")],
            br#"{"model":"mock-command","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(resp.text().await.unwrap().contains("guardrails"));
}

#[tokio::test]
async fn rate_limits_count_pass_through_requests() {
    let db = database!();
    let g = Gw::start(&db.url, "").await;
    let made = g.ok(Method::POST, "/admin/v1/keys", Some(json!({"scopes": ["pass_through"]}))).await;
    let key = made["key"].as_str().unwrap().to_string();
    g.ok(Method::POST, "/admin/v1/rate_limits", Some(json!({"entity_type": "key", "entity_id": made["id"], "rpm": 2})))
        .await;
    let body = br#"{"model":"mock-claude","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#;
    let headers =
        [("x-api-key", key.as_str()), ("anthropic-version", "2023-06-01"), ("content-type", "application/json")];
    let mut statuses = vec![];
    for _ in 0..3 {
        statuses.push(g.raw(Method::POST, "/anthropic/v1/messages", &headers, body).await.status());
    }
    assert_eq!(statuses, [StatusCode::OK, StatusCode::OK, StatusCode::TOO_MANY_REQUESTS]);
}
