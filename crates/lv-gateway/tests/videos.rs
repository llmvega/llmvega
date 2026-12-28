//! Videos from the outside: `/v1/videos` makes them through a deployment, they are followed until
//! they end and are then paid for by the second, once, against the caller's budgets; they belong to
//! whoever made them; failed ones cost nothing. Tests need a database and are skipped when
//! `LV_TEST_DATABASE_URL` is unset.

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
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
files: {{batch_poll_secs: 1}}
model_groups:
  - name: sora-2
    deployments:
      - {{id: sora-1, provider: openai, model: sora-2-2025, api_base: "{oa}", api_key: mock-key, prices: {{output_cost_per_second: "0.1"}}}}
"#,
            wal = wal.display()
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
            4 << 20,
            Duration::from_secs(1),
            async {
                rx.await.ok();
            },
        ));
        Self { base, client: reqwest::Client::new(), mock, _state: state, _shutdown: tx }
    }

    async fn send_full(
        &self,
        method: Method,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (StatusCode, reqwest::header::HeaderMap, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let text = response.text().await.unwrap();
        (status, headers, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn send(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (s, _, v) = self.send_full(method, path, key, body).await;
        (s, v)
    }

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.send(Method::POST, path, key, Some(body)).await;
        assert!(s.is_success(), "{path}: {s} {v}");
        v
    }

    /// Looks at a video until it has ended.
    async fn ended(&self, key: &str, id: &str) -> Value {
        for _ in 0..50 {
            let (s, v) = self.send(Method::GET, &format!("/v1/videos/{id}"), key, None).await;
            assert_eq!(s, StatusCode::OK, "{v}");
            if v["status"] == "completed" || v["status"] == "failed" {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("video {id} never ended");
    }

    async fn content(&self, key: &str, id: &str, variant: &str) -> (StatusCode, String, String) {
        let url = format!("{}/v1/videos/{id}/content?variant={variant}", self.base);
        let response = self.client.get(url).bearer_auth(key).send().await.unwrap();
        let status = response.status();
        let content_type =
            response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        (status, content_type, response.text().await.unwrap())
    }

    /// What has been spent on one kind of call today, waiting for it to reach `want`.
    async fn spent_on(&self, call_type: &str, want: f64) -> f64 {
        let mut spent = 0.0;
        let today = chrono::Utc::now().date_naive().to_string();
        for _ in 0..100 {
            let (_, usage) = self
                .send(
                    Method::POST,
                    "/admin/v1/usage:query",
                    MASTER,
                    Some(json!({"from": today, "to": today, "group_by": ["call_type"], "metrics": ["spend"]})),
                )
                .await;
            spent = usage["data"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["call_type"] == call_type)
                .map(|r| r["spend"].as_str().map_or_else(|| r["spend"].as_f64().unwrap_or(0.0), |s| s.parse().unwrap()))
                .unwrap_or(0.0);
            if (spent - want).abs() < 1e-9 {
                return spent;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        spent
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn videos_are_made_followed_and_paid_for_by_the_second_against_budgets() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let made = g.make("/admin/v1/keys", MASTER, json!({})).await;
    let (maker, maker_id) = (made["key"].as_str().unwrap().to_string(), id(&made));
    let other = g.make("/admin/v1/keys", MASTER, json!({})).await["key"].as_str().unwrap().to_string();
    let budget = g.make("/admin/v1/budgets", MASTER, json!({"name": "videos", "max_budget": "1"})).await;
    let path = format!("/admin/v1/budgets/{}/assignments", id(&budget));
    g.make(&path, MASTER, json!({"entity_type": "key", "entity_id": maker_id})).await;

    // Made through the deployment, with its own model's name.
    let v = g.make("/v1/videos", &maker, json!({"model": "sora-2", "prompt": "a cat on a boat", "seconds": "8"})).await;
    let video = id(&v);
    assert!(video.starts_with("video_lv_"), "{v}");
    assert_eq!(
        (v["object"].as_str(), v["model"].as_str(), v["status"].as_str()),
        (Some("video"), Some("sora-2"), Some("queued"))
    );
    assert_eq!(v["seconds"], "8");
    let sent = g.mock.state.requests().into_iter().find(|r| r.path == "/v1/videos").unwrap();
    assert_eq!(sent.body["model"], "sora-2-2025");

    // Another key cannot see it; its maker cannot download it before it is done.
    let (s, _) = g.send(Method::GET, &format!("/v1/videos/{video}"), &other, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, listed) = g.send(Method::GET, "/v1/videos", &other, None).await;
    assert_eq!((s, listed["data"].as_array().unwrap().len()), (StatusCode::OK, 0));

    let done = g.ended(&maker, &video).await;
    assert_eq!((done["status"].as_str(), done["progress"].as_i64()), (Some("completed"), Some(100)));
    assert_eq!(done["cost"], "0.8");
    let (s, content_type, body) = g.content(&maker, &video, "video").await;
    assert_eq!((s, content_type.as_str(), body.as_str()), (StatusCode::OK, "video/mp4", "MOCKVIDEO video_mock1 video"));
    let (s, content_type, _) = g.content(&maker, &video, "thumbnail").await;
    assert_eq!((s, content_type.as_str()), (StatusCode::OK, "image/webp"));
    let (s, _, _) = g.content(&maker, &video, "poster").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = g.content(&other, &video, "video").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!((g.spent_on("video", 0.8).await - 0.8).abs() < 1e-9);

    // A remix is made by the same deployment and paid for in its turn, once.
    let r = g.make(&format!("/v1/videos/{video}/remix"), &maker, json!({"prompt": "now at night"})).await;
    let remixed = id(&r);
    assert_eq!((r["remixed_from_video_id"].as_str(), r["seconds"].as_str()), (Some(video.as_str()), Some("8")));
    assert_eq!(g.ended(&maker, &remixed).await["cost"], "0.8");
    assert_eq!(g.ended(&maker, &remixed).await["cost"], "0.8");
    let (s, listed) = g.send(Method::GET, "/v1/videos?order=asc", &maker, None).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<String> = listed["data"].as_array().unwrap().iter().map(id).collect();
    assert_eq!(ids, [video.clone(), remixed.clone()]);
    assert!((g.spent_on("video", 1.6).await - 1.6).abs() < 1e-9);

    // The budget is spent, so no more videos.
    let mut refused = None;
    for _ in 0..50 {
        let (s, v) =
            g.send(Method::POST, "/v1/videos", &maker, Some(json!({"model": "sora-2", "prompt": "more"}))).await;
        if !s.is_success() {
            refused = Some(v);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(refused.expect("the budget was spent and videos were still made").to_string().contains("budget"));

    // Deleted there and here.
    let (s, v) = g.send(Method::DELETE, &format!("/v1/videos/{remixed}"), &maker, None).await;
    assert_eq!((s, v["deleted"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let (s, _) = g.send(Method::GET, &format!("/v1/videos/{remixed}"), &maker, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = g.send(Method::DELETE, &format!("/v1/videos/{remixed}"), &other, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_video_made_from_a_form_that_fails_costs_nothing() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let key = g.make("/admin/v1/keys", MASTER, json!({})).await["key"].as_str().unwrap().to_string();

    // No prompt, no video.
    let (s, v) = g.send(Method::POST, "/v1/videos", &key, Some(json!({"model": "sora-2"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // A model this gateway does not have.
    let (s, _) = g.send(Method::POST, "/v1/videos", &key, Some(json!({"model": "veo", "prompt": "x"}))).await;
    assert!(s.is_client_error());

    // As a form with a reference image, and the model left to its default.
    let form = multipart::Form::new().text("prompt", "this one will fail").text("seconds", "4").part(
        "input_reference",
        multipart::Part::bytes(b"PNG".to_vec()).file_name("first.png").mime_str("image/png").unwrap(),
    );
    let response =
        g.client.post(format!("{}/v1/videos", g.base)).bearer_auth(&key).multipart(form).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let v: Value = response.json().await.unwrap();
    assert_eq!(v["model"], "sora-2");
    let sent = g.mock.state.requests().into_iter().find(|r| r.path == "/v1/videos").unwrap();
    assert_eq!(sent.body["model"], "sora-2-2025");
    assert_eq!(sent.body["input_reference"]["filename"], "first.png");

    let ended = g.ended(&key, &id(&v)).await;
    assert_eq!(ended["status"], "failed");
    assert_eq!(ended["error"]["code"], "moderation_blocked");
    assert_eq!(ended["cost"], "0");
    let (s, _, _) = g.content(&key, &id(&v), "video").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) =
        g.send(Method::POST, &format!("/v1/videos/{}/remix", id(&v)), &key, Some(json!({"prompt": "again"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}
