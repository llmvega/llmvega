//! Routing end to end: cost-based routing by the prices requests are charged at (runtime price
//! overrides included), global aliases, the whole-request time limit and made-up answers for
//! testing; and the endpoints that tell callers about requests and models.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use reqwest::StatusCode;
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

struct Gw {
    base: String,
    client: reqwest::Client,
    _mock: MockProvider,
    state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    /// A gateway whose `{oa}` in `rest` is the mock provider's OpenAI address.
    async fn start(rest: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let rest = rest.replace("{oa}", &mock.openai_base());
        let yaml = format!("auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}\n{rest}");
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
        Self { base, client: reqwest::Client::new(), _mock: mock, state, _shutdown: tx }
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, reqwest::header::HeaderMap, Value) {
        let resp =
            self.client.post(format!("{}{path}", self.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let text = resp.text().await.unwrap();
        (status, headers, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// The deployment a chat to `model` went to.
    async fn deployment(&self, model: &str) -> String {
        let (status, headers, body) = self
            .post("/v1/chat/completions", json!({"model": model, "messages": [{"role": "user", "content": "hi"}]}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        headers["x-llmvega-deployment-id"].to_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn cost_based_routing_goes_to_the_cheapest_deployment() {
    let g = Gw::start(
        r#"routing: {strategy: cost-based, retry_backoff_ms: 1}
model_groups:
  - name: m
    deployments:
      - {id: dear, provider: openai, model: house-dear, api_base: "{oa}", api_key: mock-key, prices: {input_cost_per_token: "0.00003", output_cost_per_token: "0.00006"}}
      - {id: cheap, provider: openai, model: house-cheap, api_base: "{oa}", api_key: mock-key, prices: {input_cost_per_token: "0.000001", output_cost_per_token: "0.000002"}}
      - {id: unpriced, provider: openai, model: house-unknown, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    for _ in 0..5 {
        assert_eq!(g.deployment("m").await, "cheap");
    }
}

fn prices(rows: &[(&str, &str)]) -> lv_core::PriceOverrides {
    rows.iter()
        .map(|(model, input)| {
            (
                ("openai".to_string(), model.to_string()),
                [("input_cost_per_token".to_string(), input.parse().unwrap())].into(),
            )
        })
        .collect()
}

#[tokio::test]
async fn cost_based_routing_follows_prices_changed_while_running() {
    let g = Gw::start(
        r#"routing: {strategy: cost-based, retry_backoff_ms: 1}
model_groups:
  - name: m
    deployments:
      - {id: a, provider: openai, model: house-a, api_base: "{oa}", api_key: mock-key}
      - {id: b, provider: openai, model: house-b, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    g.state.engine.set_price_overrides(prices(&[("house-a", "0.000001"), ("house-b", "0.00001")]));
    for _ in 0..5 {
        assert_eq!(g.deployment("m").await, "a");
    }
    g.state.engine.set_price_overrides(prices(&[("house-a", "0.0001"), ("house-b", "0.00001")]));
    for _ in 0..5 {
        assert_eq!(g.deployment("m").await, "b");
    }
}

#[tokio::test]
async fn an_alias_stands_for_its_model_group() {
    let g = Gw::start(
        r#"routing:
  model_group_alias:
    old-name: m
    quiet: {model: m, hidden: true}
model_groups:
  - name: m
    deployments:
      - {id: m-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    for name in ["old-name", "quiet"] {
        let (status, headers, body) = g
            .post("/v1/chat/completions", json!({"model": name, "messages": [{"role": "user", "content": "hi"}]}))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["x-llmvega-model-group"], "m");
    }
    let listed: Value =
        g.client.get(format!("{}/v1/models", g.base)).bearer_auth(MASTER).send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = listed["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"old-name") && ids.contains(&"m"), "{ids:?}");
    assert!(!ids.contains(&"quiet"), "a hidden alias is not listed: {ids:?}");
}

#[test]
fn aliases_are_checked_when_the_file_is_read() {
    let base = format!(
        "auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}\nmodel_groups:\n  - name: m\n    deployments: [{{provider: openai, model: x, api_key: k}}]\n"
    );
    for (alias, want) in [
        ("{m: m}", "a model group has this name already"),
        ("{a: nowhere}", "unknown model group `nowhere`"),
        ("{a: {model: m, hiden: true}}", "a model group's name, or {model, hidden}"),
    ] {
        let err = Config::from_yaml(&format!("{base}routing: {{model_group_alias: {alias}}}\n"), &|_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(want), "{alias}: {err}");
    }
}

#[tokio::test]
async fn a_request_stops_at_its_total_time_limit() {
    let g = Gw::start(
        r#"routing: {timeout_ms: 300, total_timeout_ms: 500, num_retries: 5, retry_backoff_ms: 1, allowed_fails: 100}
model_groups:
  - name: m
    deployments:
      - {id: a, provider: openai, model: mock-slow-2000, api_base: "{oa}", api_key: mock-key}
      - {id: b, provider: openai, model: mock-slow-2000, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    let started = std::time::Instant::now();
    let (status, _, body) =
        g.post("/v1/chat/completions", json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})).await;
    let took = started.elapsed();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("retries and fallbacks included"), "{body}");
    // Six tries of 300 ms would take 1.8 s.
    assert!(took >= Duration::from_millis(450) && took < Duration::from_millis(1500), "{took:?}");
}

#[tokio::test]
async fn mock_responses_answer_and_fail_without_a_provider() {
    let g = Gw::start(
        r#"routing: {retry_backoff_ms: 1, allowed_fails: 1, fallbacks: {m: [backup]}}
model_groups:
  - name: m
    deployments:
      - {id: m-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}
  - name: backup
    deployments:
      - {id: backup-1, provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    let ask = |extra: Value| {
        let mut body = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    let (status, headers, body) = g.post("/v1/chat/completions", ask(json!({"mock_response": "made up"}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "made up");
    assert_eq!(headers["x-llmvega-model-group"], "m");
    assert_eq!(g._mock.state.requests().len(), 0, "no provider was called");

    // The same, streamed.
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .json(&ask(json!({"mock_response": "streamed", "stream": true})))
        .send()
        .await
        .unwrap();
    let text = resp.text().await.unwrap();
    assert!(text.contains("streamed") && text.contains("[DONE]"), "{text}");

    // A made-up failure goes to the fallbacks, and never rests the deployment it stood for.
    for _ in 0..3 {
        let (status, headers, body) =
            g.post("/v1/chat/completions", ask(json!({"mock_testing_fallbacks": true}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["x-llmvega-model-group"], "backup");
    }
    let (status, headers, _) = g.post("/v1/chat/completions", ask(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-llmvega-model-group"], "m", "the deployment was not put to rest");

    // An error to answer with, and checked parameters.
    let (status, _, body) =
        g.post("/v1/chat/completions", ask(json!({"mock_response": {"error": {"code": "bad_request"}}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _, body) = g.post("/v1/chat/completions", ask(json!({"mock_timeout": "soon"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn callers_can_count_tokens_and_read_model_info() {
    let g = Gw::start(
        r#"routing: {model_group_alias: {old: m}}
model_groups:
  - name: m
    deployments:
      - {id: m-1, provider: openai, model: gpt-4o-mini, api_base: "{oa}", api_key: mock-key}
  - name: house
    deployments:
      - {id: h-1, provider: openai, model: house-model, api_base: "{oa}", api_key: mock-key, max_input_tokens: 1000, prices: {input_cost_per_token: "0.000002", output_cost_per_token: "0.000008"}}
"#,
    )
    .await;
    let (status, _, body) = g
        .post(
            "/utils/token_counter",
            json!({"model": "old", "messages": [{"role": "user", "content": "abcdefgh abcdefgh"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["model_used"], "m");
    assert_eq!(body["tokenizer_type"], "estimate");
    assert!(body["total_tokens"].as_u64().unwrap() >= 4, "{body}");
    let (status, _, body) = g.post("/utils/token_counter", json!({"model": "m", "prompt": "abcd"})).await;
    assert_eq!((status, body["total_tokens"].as_u64()), (StatusCode::OK, Some(1)));
    let (status, _, _) = g.post("/utils/token_counter", json!({"model": "nowhere", "prompt": "abcd"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = g.post("/utils/token_counter", json!({"model": "m"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for path in ["/v1/model/info", "/model/info?model=house"] {
        let info: Value =
            g.client.get(format!("{}{path}", g.base)).bearer_auth(MASTER).send().await.unwrap().json().await.unwrap();
        let house = info["data"].as_array().unwrap().iter().find(|m| m["model_name"] == "house").expect("house");
        assert_eq!(house["model_info"]["mode"], "chat");
        assert_eq!(house["model_info"]["max_input_tokens"], 1000);
        assert_eq!(house["model_info"]["input_cost_per_token"], "0.000002");
        assert_eq!(house["model_info"]["output_cost_per_token"], "0.000008");
        assert!(house["model_info"].get("deployments").is_none() && house["model_info"].get("api_base").is_none());
    }
    let one: Value = g
        .client
        .get(format!("{}/v1/model/info?model=m", g.base))
        .bearer_auth(MASTER)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(one["data"].as_array().unwrap().len(), 1);
    assert_eq!(one["data"][0]["model_info"]["supports_function_calling"], true, "{one}");
}

#[tokio::test]
async fn past_its_limit_the_gateway_turns_requests_away_at_once() {
    let g = Gw::start(
        r#"server: {max_in_flight: 1}
model_groups:
  - name: m
    deployments:
      - {id: m-1, provider: openai, model: mock-drip-200, api_base: "{oa}", api_key: mock-key}
"#,
    )
    .await;
    // A stream holds its slot until it ends.
    let stream = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(MASTER)
        .json(&json!({"model": "m", "stream": true, "messages": [{"role": "user", "content": "one two three"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let (status, headers, body) =
        g.post("/v1/chat/completions", json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers["retry-after"], "1");
    stream.text().await.unwrap();
    // Once it has ended there is room again.
    let mut status = StatusCode::SERVICE_UNAVAILABLE;
    for _ in 0..50 {
        status = g
            .post("/v1/chat/completions", json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}))
            .await
            .0;
        if status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, StatusCode::OK);
    assert!(
        Config::from_yaml(
            &format!("auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}\nserver: {{max_in_flight: 0}}\n"),
            &|_| None
        )
        .is_err()
    );
}
