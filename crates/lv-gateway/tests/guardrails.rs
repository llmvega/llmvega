//! Guardrails from the outside: a guardrail service run here answers by what it is shown, and the
//! gateway blocks, masks and records accordingly, before, alongside and after the model call, in
//! each API style, within each guardrail's time limit, without calling one that keeps failing, and
//! only for the requests it applies to. Tests needing a database are skipped when
//! `LV_TEST_DATABASE_URL` is unset.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SCRAPER: &str = "scrape-token-0123456789";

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

// ---------------------------------------------------------------------------------------------
// A guardrail service
// ---------------------------------------------------------------------------------------------

/// Answers by what it is shown: `forbidden` is blocked, `SECRET` is masked, `slowcheck` takes
/// five seconds, `breakme` fails, an answer `Echo: bad` is blocked and one with `three` in a stream too.
/// How long the guard takes over `slowcheck`: far beyond the 150 ms limits below, so a request that
/// comes back well before it was not kept waiting, however loaded the machine is.
// Long enough that finishing well within it shows the guard was not waited out, even on a loaded machine.
const SLOW_GUARD: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Guard {
    seen: Mutex<Vec<(HeaderMap, Value)>>,
    /// Added to every answer.
    delay_ms: Mutex<u64>,
}

async fn judge(State(g): State<Arc<Guard>>, headers: HeaderMap, Json(check): Json<Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    g.seen.lock().unwrap().push((headers, check.clone()));
    let delay = *g.delay_ms.lock().unwrap();
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let texts: Vec<String> =
        check["texts"].as_array().unwrap().iter().map(|t| t["text"].as_str().unwrap().to_string()).collect();
    let any = |word: &str| texts.iter().any(|t| t.contains(word));
    if any("breakme") {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if any("slowcheck") {
        tokio::time::sleep(SLOW_GUARD).await;
    }
    let verdict = if any("forbidden") || any("Echo: bad") {
        json!({"action": "block", "reason": "a forbidden word"})
    } else if check["streaming"] == true && any("three") {
        json!({"action": "block", "reason": "it said three"})
    } else if any("SECRET") || any("Echo: mask") {
        json!({"action": "mask", "texts": texts.iter().map(|t| {
            if t.contains("SECRET") || t.contains("Echo: mask") { Value::String(t.replace("SECRET", "[MASKED]").replace("Echo: mask", "Echo: [MASKED]")) } else { Value::Null }
        }).collect::<Vec<_>>()})
    } else {
        json!({"action": "allow"})
    };
    Json(verdict).into_response()
}

async fn guard() -> (Arc<Guard>, String) {
    let g = Arc::new(Guard::default());
    let app = Router::new().route("/check", post(judge)).with_state(g.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/check", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (g, address)
}

impl Guard {
    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn phases(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|(_, c)| c["phase"].as_str().unwrap().to_string()).collect()
    }
}

// ---------------------------------------------------------------------------------------------
// A gateway
// ---------------------------------------------------------------------------------------------

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: Option<&str>, top: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let database = match url {
            Some(url) => format!(
                "database: {{url: \"{url}\", max_connections: 5}}\nusage: {{flush_ms: 10, wal_dir: \"{}\"}}",
                wal.display()
            ),
            None => String::new(),
        };
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
metrics: {{enabled: true, bearer_token: {SCRAPER}}}
{database}
{top}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{id: slow-1, provider: openai, model: m-slow-1500, api_base: "{oa}", api_key: mock-key}}
  - name: steady
    deployments:
      - {{id: steady-1, provider: openai, model: m-slow-400, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#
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

    async fn post(
        &self,
        path: &str,
        key: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, String) {
        let mut request = self.client.post(format!("{}{path}", self.base)).bearer_auth(key).json(&body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        (status, headers, response.text().await.unwrap())
    }

    async fn chat(&self, key: &str, model: &str, text: &str) -> (StatusCode, HeaderMap, Value) {
        self.chat_with(key, model, text, &[]).await
    }

    async fn chat_with(
        &self,
        key: &str,
        model: &str,
        text: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": text}]});
        let (s, h, text) = self.post("/v1/chat/completions", key, body, headers).await;
        (s, h, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn send(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn ok(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> Value {
        let (s, v) = self.send(method.clone(), path, key, body).await;
        assert!(s.is_success(), "{method} {path}: {s} {v}");
        v
    }

    async fn key(&self, body: Value) -> (String, String) {
        let v = self.ok(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await;
        (v["key"].as_str().unwrap().to_string(), v["id"].as_str().unwrap().to_string())
    }

    async fn id_of(&self, path: &str, body: Value) -> String {
        self.ok(Method::POST, path, MASTER, Some(body)).await["id"].as_str().unwrap().to_string()
    }

    async fn person(&self, email: &str, role: &str, scope_type: &str, scope_id: &str, org: &str) -> String {
        let user = self.id_of("/admin/v1/users", json!({"email": email, "organization_id": org})).await;
        if scope_type == "team" {
            self.ok(
                Method::POST,
                &format!("/admin/v1/teams/{scope_id}/members"),
                MASTER,
                Some(json!({"user_id": user})),
            )
            .await;
        }
        let binding = json!({"user_id": user, "role": role, "scope_type": scope_type, "scope_id": scope_id});
        self.ok(Method::POST, "/admin/v1/role_bindings", MASTER, Some(binding)).await;
        self.key(json!({"user_id": user, "scopes": ["admin"]})).await.0
    }

    /// The request log, newest first, once `count` are there.
    async fn logged(&self, count: usize) -> Vec<Value> {
        for _ in 0..400 {
            let v = self.ok(Method::GET, "/admin/v1/requests?limit=200", MASTER, None).await;
            let data = v["data"].as_array().unwrap().clone();
            if data.len() >= count {
                return data;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("fewer than {count} requests recorded");
    }

    async fn scrape(&self) -> String {
        let response = self.client.get(format!("{}/metrics", self.base)).bearer_auth(SCRAPER).send().await.unwrap();
        response.text().await.unwrap()
    }

    /// The text each request the provider got said last.
    fn provider_saw(&self) -> Vec<String> {
        self.mock
            .state
            .requests()
            .iter()
            .filter_map(|r| r.body["messages"].as_array()?.last()?["content"].as_str().map(String::from))
            .collect()
    }
}

fn guardrail(name: &str, url: &str, extra: &str) -> String {
    format!("{{name: {name}, url: \"{url}\", signing_secret: \"0123456789abcdef\"{extra}}}")
}

fn answer(v: &Value) -> &str {
    v["choices"][0]["message"]["content"].as_str().unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Before the call
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn requests_no_guardrail_applies_to_pass_untouched() {
    let (g, url) = guard().await;
    let gw = Gw::start(None, &format!("guardrails: [{}]", guardrail("pii", &url, ""))).await;
    let (s, headers, v) = gw.chat(MASTER, "gpt", "hello SECRET forbidden").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(answer(&v), "Echo: hello SECRET forbidden");
    assert!(headers.get("x-llmvega-guardrails").is_none());
    assert_eq!(g.calls(), 0, "nothing applies, so nothing is asked");
}

#[tokio::test]
async fn a_guardrail_on_for_everything_blocks_masks_and_says_so() {
    let db = database!();
    let (g, url) = guard().await;
    let gw = Gw::start(Some(&db.url), &format!("guardrails: [{}]", guardrail("pii", &url, ", default_on: true"))).await;
    let (key, _) = gw.key(json!({})).await;

    let (s, headers, v) = gw.chat(&key, "gpt", "hello there").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(headers["x-llmvega-guardrails"], "pii:pre_call:allowed");

    let (s, _, v) = gw.chat(&key, "gpt", "say something forbidden").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "content_policy_violation", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("guardrail pii: a forbidden word"), "{v}");
    assert_eq!(v["error"]["param"], "guardrail:pii");

    let (s, headers, v) = gw.chat(&key, "gpt", "my SECRET is safe").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-llmvega-guardrails"], "pii:pre_call:masked");
    assert_eq!(answer(&v), "Echo: my [MASKED] is safe");
    assert!(!gw.provider_saw().iter().any(|t| t.contains("SECRET")), "the provider never saw it");
    assert_eq!(gw.provider_saw().len(), 2, "the blocked request reached no provider");

    // Each check is signed and says who asked.
    let (headers, check) = g.seen.lock().unwrap()[0].clone();
    let sig = headers["x-llmvega-signature"].to_str().unwrap();
    assert!(sig.starts_with("t=") && sig.contains(",v1="), "{sig}");
    assert_eq!(check["schema"], "llmvega.guardrail.v1");
    assert_eq!(check["context"]["call_type"], "chat");
    assert_eq!(check["context"]["model"], "gpt");
    assert_eq!(check["texts"][0], json!({"role": "user", "text": "hello there"}));

    // Recorded on the request log and in the metrics.
    let log = gw.logged(3).await;
    let blocked = log.iter().find(|r| r["http_status"] == 400).unwrap();
    assert_eq!(blocked["guardrails"][0]["result"], "blocked");
    assert_eq!(blocked["guardrails"][0]["reason"], "a forbidden word");
    let metrics = gw.scrape().await;
    assert!(
        metrics.contains("llmvega_guardrail_checks_total{guardrail=\"pii\",phase=\"pre_call\",result=\"blocked\"} 1"),
        "{metrics}"
    );
    assert!(metrics.contains("llmvega_guardrail_seconds_count{guardrail=\"pii\",phase=\"pre_call\"} 3"));
}

#[tokio::test]
async fn every_api_style_is_looked_at_the_same_way() {
    let (_g, url) = guard().await;
    let gw = Gw::start(None, &format!("guardrails: [{}]", guardrail("pii", &url, ", default_on: true"))).await;
    // Anthropic Messages, translated for an OpenAI deployment.
    let (s, _, text) = gw
        .post(
            "/v1/messages",
            MASTER,
            json!({"model": "gpt", "max_tokens": 50, "messages": [{"role": "user", "content": [{"type": "text", "text": "my SECRET"}]}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{text}");
    assert!(text.contains("[MASKED]") && !text.contains("SECRET"), "{text}");
    let (s, _, text) = gw
        .post(
            "/v1/messages",
            MASTER,
            json!({"model": "gpt", "max_tokens": 50, "messages": [{"role": "user", "content": "forbidden"}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["type"], "error", "in Anthropic's own error format: {v}");
    // Gemini.
    let (s, _, text) = gw
        .post(
            "/v1beta/models/gpt:generateContent",
            MASTER,
            json!({"contents": [{"role": "user", "parts": [{"text": "forbidden"}]}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{text}");
    // Embeddings.
    let (s, _, text) =
        gw.post("/v1/embeddings", MASTER, json!({"model": "gpt", "input": ["fine", "forbidden"]}), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{text}");
}

// ---------------------------------------------------------------------------------------------
// Speed
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_guardrail_alongside_the_call_adds_nothing_when_it_passes_and_cancels_the_call_when_it_blocks() {
    let (g, url) = guard().await;
    *g.delay_ms.lock().unwrap() = 200;
    let gw = Gw::start(
        None,
        &format!(
            "guardrails: [{}]",
            guardrail("watch", &url, ", default_on: true, phases: [during_call], cache_ttl_secs: 0")
        ),
    )
    .await;
    // Connections to the model and the guardrail are opened first, so that the time measured is
    // the calls' alone.
    assert_eq!(gw.chat(MASTER, "steady", "warm up").await.0, StatusCode::OK);
    // The model takes 400 ms and the guardrail 200 ms, at the same time.
    let started = Instant::now();
    let (s, headers, v) = gw.chat(MASTER, "steady", "hello").await;
    let took = started.elapsed();
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(headers["x-llmvega-guardrails"], "watch:during_call:allowed");
    assert!(took < Duration::from_millis(550), "the checks ran alongside the call: {took:?}");
    // The model would take 1.5 s; the guardrail blocks after 200 ms and the call is dropped.
    let started = Instant::now();
    let (s, _, v) = gw.chat(MASTER, "slow", "forbidden").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(started.elapsed() < Duration::from_millis(1000), "it did not wait for the model: {:?}", started.elapsed());
    // What was already sent cannot be masked, so a guardrail asking to is taken to object.
    let (s, headers, v) = gw.chat(MASTER, "steady", "my SECRET").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("asked to mask what can no longer be changed"), "{v}");
    assert_eq!(headers["x-llmvega-guardrails"], "watch:during_call:blocked");
}

#[tokio::test]
async fn a_slow_or_failing_guardrail_is_given_up_on_as_it_says_and_then_skipped() {
    let (g, url) = guard().await;
    let gw = Gw::start(
        None,
        &format!(
            "guardrails: [{}, {}]",
            guardrail(
                "lenient",
                &url,
                ", default_on: true, timeout_ms: 150, breaker_failures: 2, breaker_cooldown_secs: 60"
            ),
            guardrail("strict", &url, ", models: [steady], timeout_ms: 150, on_error: block")
        ),
    )
    .await;
    // No answer within 150 ms: the lenient one lets it through, without waiting the guard out.
    let started = Instant::now();
    let (s, headers, _) = gw.chat(MASTER, "gpt", "slowcheck please").await;
    assert_eq!(s, StatusCode::OK);
    assert!(started.elapsed() < SLOW_GUARD / 2, "{:?}", started.elapsed());
    assert_eq!(headers["x-llmvega-guardrails"], "lenient:pre_call:failed");
    // The strict one refuses.
    let (s, _, v) = gw.chat(MASTER, "steady", "slowcheck please").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"]["message"].as_str().unwrap().contains("strict: it failed: no answer within its time limit"),
        "{v}"
    );
    // A second failure opens the lenient one's breaker: it is no longer called.
    let (s, _, _) = gw.chat(MASTER, "gpt", "breakme").await;
    assert_eq!(s, StatusCode::OK);
    let calls = g.calls();
    let started = Instant::now();
    let (s, headers, _) = gw.chat(MASTER, "gpt", "slowcheck again").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-llmvega-guardrails"], "lenient:pre_call:skipped");
    assert_eq!(g.calls(), calls, "skipped, not called");
    assert!(started.elapsed() < SLOW_GUARD / 2, "{:?}", started.elapsed());
}

#[tokio::test]
async fn the_same_text_from_the_same_caller_is_checked_once_while_its_verdict_lasts() {
    let (g, url) = guard().await;
    let gw = Gw::start(None, &format!("guardrails: [{}]", guardrail("pii", &url, ", default_on: true"))).await;
    for _ in 0..3 {
        assert_eq!(gw.chat(MASTER, "gpt", "the same words").await.0, StatusCode::OK);
    }
    assert_eq!(gw.chat(MASTER, "gpt", "other words").await.0, StatusCode::OK);
    assert_eq!(g.calls(), 2, "one per distinct text");
    // A blocked text is remembered as blocked.
    assert_eq!(gw.chat(MASTER, "gpt", "forbidden").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(gw.chat(MASTER, "gpt", "forbidden").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(g.calls(), 3);
}

// ---------------------------------------------------------------------------------------------
// The answer
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_answer_is_blocked_or_masked_before_it_is_returned() {
    let (g, url) = guard().await;
    let gw = Gw::start(
        None,
        &format!("guardrails: [{}]", guardrail("out", &url, ", default_on: true, phases: [post_call]")),
    )
    .await;
    let (s, headers, v) = gw.chat(MASTER, "gpt", "bad").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().starts_with("The answer was blocked by the guardrail out"), "{v}");
    assert!(headers.get("x-llmvega-call-id").is_some(), "what the call was stays known");
    let (s, _, v) = gw.chat(MASTER, "gpt", "mask this").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(answer(&v), "Echo: [MASKED] this");
    assert_eq!(g.phases(), vec!["post_call", "post_call"], "only the answer was looked at");
}

async fn stream(gw: &Gw, text: &str) -> String {
    let (s, _, body) = gw
        .post(
            "/v1/chat/completions",
            MASTER,
            json!({"model": "gpt", "stream": true, "messages": [{"role": "user", "content": text}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    body
}

#[tokio::test]
async fn a_stream_is_cut_off_where_it_goes_wrong_and_held_back_when_asked() {
    let (_g, url) = guard().await;
    let gw = Gw::start(
        None,
        &format!(
            "guardrails: [{}, {}]",
            guardrail("cut", &url, ", models: [gpt], phases: [post_call], stream_window_chars: 4"),
            guardrail(
                "held",
                &url,
                ", models: [steady], phases: [post_call], stream_window_chars: 4, stream_mode: hold"
            )
        ),
    )
    .await;
    // Cut off: what came before goes out, then the stream ends with an error.
    let body = stream(&gw, "one two three four five six").await;
    assert!(body.contains("one"), "{body}");
    assert!(body.contains("it said three"), "it ends with the guardrail's reason: {body}");
    assert!(!body.contains("six") && !body.contains("[DONE]"), "and goes no further: {body}");
    // A stream that passes arrives whole.
    let body = stream(&gw, "one two").await;
    assert!(body.contains("[DONE]") && !body.contains("error"), "{body}");
    // Held: nothing of a window that fails is sent.
    let (s, _, body) = gw
        .post(
            "/v1/chat/completions",
            MASTER,
            json!({"model": "steady", "stream": true, "messages": [{"role": "user", "content": "one two three"}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(!body.contains(r#""content":"three""#), "the window with it never went out: {body}");
    assert!(body.contains(r#""content":"two ""#), "earlier windows did: {body}");
    assert!(body.contains("it said three"), "{body}");
}

// ---------------------------------------------------------------------------------------------
// Which requests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn guardrails_apply_where_they_are_attached_and_tenants_attach_only_to_what_is_theirs() {
    let db = database!();
    let (g, url) = guard().await;
    let gw = Gw::start(Some(&db.url), &format!("guardrails: [{}]", guardrail("pii", &url, ""))).await;
    let org = gw.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team_a = gw.id_of("/admin/v1/teams", json!({"name": "A", "organization_id": org})).await;
    let team_b = gw.id_of("/admin/v1/teams", json!({"name": "B", "organization_id": org})).await;
    let admin_a = gw.person("a@o.test", "admin", "team", &team_a, &org).await;
    let (key_a, _) = gw.key(json!({"team_id": team_a})).await;
    let (key_b, key_b_id) = gw.key(json!({"team_id": team_b})).await;

    let attach = |kind: &str, id: &str| json!({"guardrail": "pii", "target_type": kind, "target_id": id});
    let (s, _) =
        gw.send(Method::POST, "/admin/v1/guardrail_attachments", &admin_a, Some(attach("team", &team_b))).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "not their team, which they cannot see");
    let (s, _) = gw.send(Method::POST, "/admin/v1/guardrail_attachments", &admin_a, Some(attach("model", "gpt"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "models are the instance's");
    let (s, v) = gw
        .send(
            Method::POST,
            "/admin/v1/guardrail_attachments",
            &admin_a,
            Some(json!({"guardrail": "nope", "target_type": "team", "target_id": team_a})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let attached =
        gw.ok(Method::POST, "/admin/v1/guardrail_attachments", &admin_a, Some(attach("team", &team_a))).await;
    let (s, _) =
        gw.send(Method::POST, "/admin/v1/guardrail_attachments", &admin_a, Some(attach("team", &team_a))).await;
    assert_eq!(s, StatusCode::CONFLICT, "once is enough");

    assert_eq!(gw.chat(&key_a, "gpt", "forbidden").await.0, StatusCode::BAD_REQUEST, "team A's requests are looked at");
    assert_eq!(gw.chat(&key_b, "gpt", "forbidden").await.0, StatusCode::OK, "team B's are not");
    // An instance administrator attaches to a key, and to a tag.
    gw.ok(Method::POST, "/admin/v1/guardrail_attachments", MASTER, Some(attach("key", &key_b_id))).await;
    assert_eq!(gw.chat(&key_b, "gpt", "forbidden").await.0, StatusCode::BAD_REQUEST);
    gw.ok(Method::POST, "/admin/v1/guardrail_attachments", MASTER, Some(attach("tag", "public"))).await;
    assert_eq!(
        gw.chat_with(MASTER, "gpt", "forbidden", &[("x-llmvega-tags", "public")]).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(gw.chat(MASTER, "gpt", "forbidden").await.0, StatusCode::OK, "untagged");

    // A tenant sees only attachments it may.
    let theirs = gw.ok(Method::GET, "/admin/v1/guardrail_attachments", &admin_a, None).await;
    assert_eq!(theirs["data"].as_array().unwrap().len(), 1, "{theirs}");
    // Detached, it no longer applies.
    let id = attached["id"].as_str().unwrap();
    gw.ok(Method::DELETE, &format!("/admin/v1/guardrail_attachments/{id}"), &admin_a, None).await;
    assert_eq!(gw.chat(&key_a, "gpt", "forbidden").await.0, StatusCode::OK);
    let _ = g;
}

#[tokio::test]
async fn a_request_can_ask_for_more_guardrails_but_not_for_ones_that_do_not_exist() {
    let (_g, url) = guard().await;
    let gw = Gw::start(None, &format!("guardrails: [{}]", guardrail("pii", &url, ""))).await;
    let (s, headers, _) = gw.chat_with(MASTER, "gpt", "forbidden", &[("x-llmvega-guardrails", "pii")]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(headers["x-llmvega-guardrails"], "pii:pre_call:blocked");
    let (s, _, text) = gw
        .post(
            "/v1/chat/completions",
            MASTER,
            json!({"model": "gpt", "guardrails": ["pii"], "messages": [{"role": "user", "content": "fine"}]}),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{text}");
    assert!(
        gw.mock.state.requests().last().unwrap().body.get("guardrails").is_none(),
        "the provider is not sent the field"
    );
    let (s, _, v) = gw.chat_with(MASTER, "gpt", "fine", &[("x-llmvega-guardrails", "nope")]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"]["message"].as_str().unwrap().contains("no guardrail named `nope`"), "{v}");
}

// ---------------------------------------------------------------------------------------------
// Management
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn guardrails_added_while_running_apply_on_every_instance_with_secrets_kept_hidden() {
    let db = database!();
    let (g, url) = guard().await;
    let gw = Gw::start(Some(&db.url), "").await;
    let other = Gw::start(Some(&db.url), "").await;
    let org = gw.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team = gw.id_of("/admin/v1/teams", json!({"name": "T", "organization_id": org})).await;
    let team_admin = gw.person("t@o.test", "admin", "team", &team, &org).await;

    let body = json!({"name": "vendor", "url": format!("{url}?token=abc"), "headers": {"authorization": "Bearer s3cret"}, "default_on": true});
    let (s, _) = gw.send(Method::POST, "/admin/v1/guardrails", &team_admin, Some(body.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "only instance administrators add guardrails");
    let (s, v) =
        gw.send(Method::POST, "/admin/v1/guardrails", MASTER, Some(json!({"name": "bad", "url": "ftp://x"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let made = gw.ok(Method::POST, "/admin/v1/guardrails", MASTER, Some(body)).await;
    let id = made["id"].as_str().unwrap().to_string();
    let shown = made.to_string();
    assert!(!shown.contains("s3cret") && !shown.contains("token=abc"), "{shown}");

    // A tenant administrator sees that it exists, not its secrets.
    let listed = gw.ok(Method::GET, "/admin/v1/guardrails", &team_admin, None).await;
    assert_eq!(listed["data"][0]["name"], "vendor");
    assert!(!listed.to_string().contains("s3cret"));

    // Both instances use it, the other once told.
    assert_eq!(gw.chat(MASTER, "gpt", "forbidden").await.0, StatusCode::BAD_REQUEST);
    let mut applied = false;
    for _ in 0..100 {
        if other.chat(MASTER, "gpt", "forbidden").await.0 == StatusCode::BAD_REQUEST {
            applied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(applied, "the other instance took it up");
    let (headers, _) = g.seen.lock().unwrap()[0].clone();
    assert_eq!(headers["authorization"], "Bearer s3cret", "its headers are sent");

    // Tried on demand.
    let tested = gw
        .ok(Method::POST, &format!("/admin/v1/guardrails/{id}/test"), MASTER, Some(json!({"text": "my SECRET"})))
        .await;
    assert_eq!(tested["verdict"]["action"], "mask", "{tested}");
    // Its name stays; removing it removes its attachments and it stops applying.
    let (s, _) = gw
        .send(Method::PUT, &format!("/admin/v1/guardrails/{id}"), MASTER, Some(json!({"name": "renamed", "url": url})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    gw.ok(
        Method::POST,
        "/admin/v1/guardrail_attachments",
        MASTER,
        Some(json!({"guardrail": "vendor", "target_type": "tag", "target_id": "x"})),
    )
    .await;
    gw.ok(Method::DELETE, &format!("/admin/v1/guardrails/{id}"), MASTER, None).await;
    assert_eq!(gw.chat(MASTER, "gpt", "forbidden").await.0, StatusCode::OK);
    let attachments = gw.ok(Method::GET, "/admin/v1/guardrail_attachments", MASTER, None).await;
    assert_eq!(attachments["data"], json!([]));
}

// ---------------------------------------------------------------------------------------------
// Built in
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn built_in_guardrails_mask_and_block_inside_the_gateway() {
    let gw = Gw::start(
        None,
        "guardrails:\n  - {name: data, kind: builtin, default_on: true, builtin: {pii: {action: mask}, secrets: {action: block}, tools: {deny: [shell]}}}\n  - {name: words, kind: builtin, models: [steady], phases: [post_call], builtin: {keywords: {words: [Echo], action: mask}}}",
    )
    .await;
    let (s, headers, v) = gw.chat(MASTER, "gpt", "mail me at jane@example.com or call 415-555-0100").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(answer(&v), "Echo: mail me at [EMAIL] or call [PHONE]");
    assert_eq!(headers["x-llmvega-guardrails"], "data:pre_call:masked");
    assert!(gw.provider_saw().iter().all(|t| !t.contains("jane@")), "the provider never saw it");

    let (s, _, v) = gw.chat(MASTER, "gpt", "my key is AKIAIOSFODNN7EXAMPLE").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"]["message"].as_str().unwrap().contains("data: it contains what looks like a secret"), "{v}");

    let body = json!({"model": "gpt", "messages": [{"role": "user", "content": "run it"}],
        "tools": [{"type": "function", "function": {"name": "shell", "parameters": {"type": "object"}}}]});
    let (s, _, text) = gw.post("/v1/chat/completions", MASTER, body, &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(text.contains("the tool `shell` is not allowed"), "{text}");

    // On the answer too.
    let (s, headers, v) = gw.chat(MASTER, "steady", "hello").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(answer(&v), "[REDACTED]: hello");
    assert_eq!(headers["x-llmvega-guardrails"], "data:pre_call:allowed,words:post_call:masked");
}

#[tokio::test]
async fn the_kinds_of_guardrail_are_listed_for_choosing_one() {
    let db = database!();
    let gw = Gw::start(Some(&db.url), "").await;
    let catalog = gw.ok(Method::GET, "/admin/v1/guardrails/catalog", MASTER, None).await;
    let kinds: Vec<&str> = catalog["kinds"].as_array().unwrap().iter().map(|k| k["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["builtin", "webhook"]);
    assert_eq!(catalog["kinds"][0]["settings"]["builtin"]["pii"]["entities"][2], "credit_card");
    assert_eq!(catalog["kinds"][1]["contract"]["request"]["schema"], "llmvega.guardrail.v1");
    // A built-in one can be added while running, and takes no address.
    let (s, v) = gw
        .send(
            Method::POST,
            "/admin/v1/guardrails",
            MASTER,
            Some(json!({"name": "b", "kind": "builtin", "url": "https://x.test", "builtin": {"secrets": {}}})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let (s, v) = gw
        .send(
            Method::POST,
            "/admin/v1/guardrails",
            MASTER,
            Some(json!({"name": "b", "kind": "builtin", "builtin": {}})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    gw.ok(
        Method::POST,
        "/admin/v1/guardrails",
        MASTER,
        Some(json!({"name": "b", "kind": "builtin", "default_on": true, "builtin": {"keywords": {"words": ["project x"], "action": "block"}}})),
    )
    .await;
    let (s, _, _) = gw.chat(MASTER, "gpt", "tell me about Project X").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let tested = gw
        .ok(
            Method::POST,
            &format!(
                "/admin/v1/guardrails/{}/test",
                gw.ok(Method::GET, "/admin/v1/guardrails", MASTER, None).await["data"][0]["id"].as_str().unwrap()
            ),
            MASTER,
            Some(json!({"text": "project x"})),
        )
        .await;
    assert_eq!(tested["verdict"]["action"], "block", "{tested}");
}

// ---------------------------------------------------------------------------------------------
// Policies
// ---------------------------------------------------------------------------------------------

const FRUIT: &str = "guardrails:\n  - {name: banana, kind: builtin, builtin: {keywords: {words: [banana], action: block}}}\n  - {name: cherry, kind: builtin, builtin: {keywords: {words: [cherry], action: block}}}";

#[tokio::test]
async fn policies_bundle_guardrails_by_version_inherit_and_apply_where_attached_under_their_conditions() {
    let db = database!();
    let gw = Gw::start(Some(&db.url), FRUIT).await;
    let org = gw.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team = gw.id_of("/admin/v1/teams", json!({"name": "A", "organization_id": org})).await;
    let other_team = gw.id_of("/admin/v1/teams", json!({"name": "B", "organization_id": org})).await;
    let team_admin = gw.person("a@o.test", "admin", "team", &team, &org).await;
    let (key, key_id) = gw.key(json!({"team_id": team})).await;
    let (other_key, _) = gw.key(json!({"team_id": other_team})).await;

    // Only instance administrators make policies, from guardrails there are.
    let base = json!({"name": "base", "guardrails": ["banana", "cherry"], "note": "fruit"});
    let (s, _) = gw.send(Method::POST, "/admin/v1/policies", &team_admin, Some(base.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) =
        gw.send(Method::POST, "/admin/v1/policies", MASTER, Some(json!({"name": "x", "guardrails": ["nope"]}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let base = gw.ok(Method::POST, "/admin/v1/policies", MASTER, Some(base)).await;
    let base_id = base["id"].as_str().unwrap().to_string();
    assert_eq!((base["live_version"].as_i64(), base["latest_version"].as_i64()), (Some(1), Some(1)));

    // A policy built on it leaves cherry out, and applies to one model only.
    let (s, v) = gw
        .send(
            Method::POST,
            "/admin/v1/policies",
            MASTER,
            Some(json!({"name": "child", "parent_id": base_id, "exempt": ["apple"]})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "only what is inherited can be exempted: {v}");
    let child = gw
        .ok(
            Method::POST,
            "/admin/v1/policies",
            MASTER,
            Some(
                json!({"name": "child", "parent_id": base_id, "exempt": ["cherry"], "conditions": {"models": ["gpt"]}}),
            ),
        )
        .await;
    let child_id = child["id"].as_str().unwrap().to_string();
    assert_eq!(child["guardrails"], json!(["banana"]), "{child}");
    let (s, _) = gw
        .send(Method::PATCH, &format!("/admin/v1/policies/{base_id}"), MASTER, Some(json!({"parent_id": child_id})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "no loops");

    // A team's administrator attaches it to their team, not to another or to the instance.
    let attach = |kind: &str, id: &str| json!({"policy_id": child_id, "target_type": kind, "target_id": id});
    let (s, _) =
        gw.send(Method::POST, "/admin/v1/policy_attachments", &team_admin, Some(attach("team", &other_team))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) =
        gw.send(Method::POST, "/admin/v1/policy_attachments", &team_admin, Some(attach("instance", "*"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    gw.ok(Method::POST, "/admin/v1/policy_attachments", &team_admin, Some(attach("team", &team))).await;

    assert_eq!(gw.chat(&key, "gpt", "a banana").await.0, StatusCode::BAD_REQUEST, "the team's requests");
    assert_eq!(gw.chat(&key, "gpt", "a cherry").await.0, StatusCode::OK, "exempted");
    assert_eq!(gw.chat(&key, "steady", "a banana").await.0, StatusCode::OK, "another model");
    assert_eq!(gw.chat(&other_key, "gpt", "a banana").await.0, StatusCode::OK, "another team");

    // Why, and a try of the text, without sending anything.
    let why = gw
        .ok(
            Method::POST,
            "/admin/v1/policies:resolve",
            MASTER,
            Some(json!({"key_id": key_id, "model": "gpt", "text": "one banana please"})),
        )
        .await;
    assert_eq!(why["guardrails"], json!(["banana"]), "{why}");
    assert_eq!(why["reasons"][0]["source"], "policy");
    assert_eq!(why["reasons"][0]["policy"], "child");
    assert_eq!(why["reasons"][0]["target_type"], "team");
    assert_eq!((why["trial"][0]["result"].as_str(), why["allowed"].as_bool()), (Some("blocked"), Some(false)));

    // A new version waits until published, and can be compared and rolled back.
    let path = format!("/admin/v1/policies/{child_id}/versions");
    gw.ok(
        Method::POST,
        &path,
        MASTER,
        Some(json!({"exempt": ["cherry"], "conditions": {"models": ["gpt"], "call_types": ["embedding"]}, "note": "embeddings only"})),
    )
    .await;
    assert_eq!(gw.chat(&key, "gpt", "a banana").await.0, StatusCode::BAD_REQUEST, "not live yet");
    let compared =
        gw.ok(Method::GET, &format!("/admin/v1/policies/{child_id}/compare?from=1&to=2"), MASTER, None).await;
    assert_eq!(compared["conditions"], json!([{"field": "call_types", "added": ["embedding"], "removed": []}]));
    let live = format!("/admin/v1/policies/{child_id}/live_version");
    gw.ok(Method::PUT, &live, MASTER, Some(json!({"version": 2}))).await;
    assert_eq!(gw.chat(&key, "gpt", "a banana").await.0, StatusCode::OK, "chat is no longer covered");
    gw.ok(Method::PUT, &live, MASTER, Some(json!({"version": 1}))).await;
    assert_eq!(gw.chat(&key, "gpt", "a banana").await.0, StatusCode::BAD_REQUEST, "rolled back");
    let versions = gw.ok(Method::GET, &path, MASTER, None).await;
    assert_eq!(versions["data"].as_array().unwrap().len(), 2);

    // On the instance, for tagged requests only.
    let everyone = gw
        .ok(
            Method::POST,
            "/admin/v1/policies",
            MASTER,
            Some(json!({"name": "public", "guardrails": ["cherry"], "conditions": {"tags": ["public"]}})),
        )
        .await;
    let everyone_id = everyone["id"].as_str().unwrap();
    gw.ok(
        Method::POST,
        "/admin/v1/policy_attachments",
        MASTER,
        Some(json!({"policy_id": everyone_id, "target_type": "instance", "target_id": "anything"})),
    )
    .await;
    assert_eq!(
        gw.chat_with(&other_key, "gpt", "a cherry", &[("x-llmvega-tags", "public")]).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(gw.chat(&other_key, "gpt", "a cherry").await.0, StatusCode::OK, "untagged");

    // What it would have reached, and what the guardrails did.
    // Nine requests were made.
    let logged = gw.logged(9).await;
    assert!(
        logged.iter().filter(|r| r["status"] == "error").all(|r| r["requested_model"] == "gpt"),
        "blocked requests show the model they asked for"
    );
    let impact = gw.ok(Method::GET, &format!("/admin/v1/policies/{child_id}/impact?days=1"), MASTER, None).await;
    assert!(impact["requests"].as_i64().unwrap() >= 4, "the team's gpt requests: {impact}");
    assert_eq!(impact["keys"], 1, "{impact}");
    assert_eq!(impact["guardrails"], json!(["banana"]));
    let (s, _) = gw.send(Method::GET, &format!("/admin/v1/policies/{child_id}/impact"), &team_admin, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "it reads every request");
    let report = gw.ok(Method::GET, "/admin/v1/metrics/guardrails", MASTER, None).await;
    let banana = report["data"].as_array().unwrap().iter().find(|r| r["guardrail"] == "banana").cloned().unwrap();
    assert!(banana["blocked"].as_i64().unwrap() >= 3 && banana["allowed"].as_i64().unwrap() >= 1, "{banana}");

    // A policy others build on stays until they no longer do; removing one removes its attachments.
    let (s, _) = gw.send(Method::DELETE, &format!("/admin/v1/policies/{base_id}"), MASTER, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    gw.ok(Method::DELETE, &format!("/admin/v1/policies/{child_id}"), MASTER, None).await;
    assert_eq!(gw.chat(&key, "gpt", "a banana").await.0, StatusCode::OK);
    let attached = gw.ok(Method::GET, "/admin/v1/policy_attachments", MASTER, None).await;
    assert_eq!(attached["data"].as_array().unwrap().len(), 1, "the instance one: {attached}");
    // The team's administrator sees only theirs: none now.
    let theirs = gw.ok(Method::GET, "/admin/v1/policy_attachments", &team_admin, None).await;
    assert_eq!(theirs["data"], json!([]));
    gw.ok(Method::DELETE, &format!("/admin/v1/policies/{base_id}"), MASTER, None).await;
}

#[tokio::test]
async fn a_team_asks_for_a_guardrail_of_its_own_and_an_instance_administrator_decides() {
    let db = database!();
    let gw = Gw::start(Some(&db.url), "").await;
    let org = gw.id_of("/admin/v1/organizations", json!({"name": "O"})).await;
    let team = gw.id_of("/admin/v1/teams", json!({"name": "A", "organization_id": org})).await;
    let other = gw.id_of("/admin/v1/teams", json!({"name": "B", "organization_id": org})).await;
    let team_admin = gw.person("a@o.test", "admin", "team", &team, &org).await;
    let other_admin = gw.person("b@o.test", "admin", "team", &other, &org).await;
    let (key, _) = gw.key(json!({"team_id": team})).await;
    let (other_key, _) = gw.key(json!({"team_id": other})).await;
    let fruit =
        json!({"name": "no-kiwi", "kind": "builtin", "builtin": {"keywords": {"words": ["kiwi"], "action": "block"}}});

    // Only for their own team, and never reaching others.
    let ask =
        |team: &str, guardrail: Value| json!({"team_id": team, "guardrail": guardrail, "note": "we sell no kiwis"});
    let (s, _) =
        gw.send(Method::POST, "/admin/v1/guardrail_submissions", &team_admin, Some(ask(&other, fruit.clone()))).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "not their team");
    let mut everywhere = fruit.clone();
    everywhere["default_on"] = json!(true);
    let (s, v) =
        gw.send(Method::POST, "/admin/v1/guardrail_submissions", &team_admin, Some(ask(&team, everywhere))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let made =
        gw.ok(Method::POST, "/admin/v1/guardrail_submissions", &team_admin, Some(ask(&team, fruit.clone()))).await;
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["status"], "pending");
    assert_eq!(gw.chat(&key, "gpt", "a kiwi").await.0, StatusCode::OK, "nothing applies while it waits");

    // Seen by the team and by instance administrators, not by another team.
    let theirs = gw.ok(Method::GET, "/admin/v1/guardrail_submissions", &team_admin, None).await;
    assert_eq!(theirs["data"].as_array().unwrap().len(), 1);
    let others = gw.ok(Method::GET, "/admin/v1/guardrail_submissions", &other_admin, None).await;
    assert_eq!(others["data"], json!([]));
    let waiting = gw.ok(Method::GET, "/admin/v1/guardrail_submissions?pending=true", MASTER, None).await;
    assert_eq!(waiting["data"][0]["summary"]["builtin"]["keywords"]["words"], json!(["kiwi"]));

    // The team cannot approve its own; an instance administrator does.
    let approve = format!("/admin/v1/guardrail_submissions/{id}/approve");
    let (s, _) = gw.send(Method::POST, &approve, &team_admin, Some(json!({}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let approved = gw.ok(Method::POST, &approve, MASTER, Some(json!({"note": "fine"}))).await;
    assert_eq!(approved["status"], "approved");
    assert!(approved["guardrail_id"].is_string());
    let (s, _) = gw.send(Method::POST, &approve, MASTER, Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "decided once");
    assert_eq!(gw.chat(&key, "gpt", "a kiwi").await.0, StatusCode::BAD_REQUEST, "the team's requests");
    assert_eq!(gw.chat(&other_key, "gpt", "a kiwi").await.0, StatusCode::OK, "not another team's");

    // Declining needs a reason; withdrawing is the team's.
    let mut second = fruit.clone();
    second["name"] = json!("no-lime");
    let second = gw.ok(Method::POST, "/admin/v1/guardrail_submissions", &team_admin, Some(ask(&team, second))).await;
    let decline = format!("/admin/v1/guardrail_submissions/{}/decline", second["id"].as_str().unwrap());
    let (s, _) = gw.send(Method::POST, &decline, MASTER, Some(json!({}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let declined = gw.ok(Method::POST, &decline, MASTER, Some(json!({"note": "use the shared one"}))).await;
    assert_eq!(
        (declined["status"].as_str(), declined["decision_note"].as_str()),
        (Some("declined"), Some("use the shared one"))
    );
    let mut third = fruit;
    third["name"] = json!("no-date");
    let third = gw.ok(Method::POST, "/admin/v1/guardrail_submissions", &team_admin, Some(ask(&team, third))).await;
    let path = format!("/admin/v1/guardrail_submissions/{}", third["id"].as_str().unwrap());
    let (s, _) = gw.send(Method::DELETE, &path, &other_admin, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    gw.ok(Method::DELETE, &path, &team_admin, None).await;
    assert_eq!(gw.ok(Method::GET, &path, MASTER, None).await["status"], "withdrawn");
    let audit = gw.ok(Method::GET, "/admin/v1/audit?action=guardrail_submissions", MASTER, None).await;
    assert_eq!(audit["data"].as_array().unwrap().len(), 6, "three asked, one approved, one declined, one withdrawn");
}
