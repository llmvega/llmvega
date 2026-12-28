//! Models and named credentials added at run time, end to
//! end against the mock provider. Skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";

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

struct Gw {
    base: String,
    client: reqwest::Client,
    mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    /// A gateway on `db` whose config file has one group, `gpt`, at the mock.
    async fn start(db: &TestDb, mock: MockProvider) -> Self {
        Self::start_with(db, mock, "").await
    }

    /// The same, with more of the config file.
    async fn start_with(db: &TestDb, mock: MockProvider, more: &str) -> Self {
        let oa = mock.openai_base();
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
model_groups:
  - name: gpt
    description: the file's
    deployments:
      - {{id: gpt-file, provider: openai, model: mock-file, api_base: "{oa}", api_key: mock-key}}
routing: {{retry_backoff_ms: 1, num_retries: 0}}
{more}"#,
            url = db.url,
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

    async fn make(&self, path: &str, body: Value) -> Value {
        let (status, made) = self.call(Method::POST, path, MASTER, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{path}: {made}");
        made
    }

    async fn refused(&self, path: &str, body: Value) -> String {
        let (status, answer) = self.call(Method::POST, path, MASTER, Some(body.clone())).await;
        assert!(status.is_client_error(), "{body} was accepted: {answer}");
        answer["detail"].as_str().unwrap_or_default().to_string()
    }

    async fn chat(&self, model: &str) -> (StatusCode, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        self.call(Method::POST, "/v1/chat/completions", MASTER, Some(body)).await
    }

    /// The upstream model each call to the mock asked for, in order.
    fn upstream(&self) -> Vec<String> {
        self.mock.state.requests().iter().filter_map(|r| r.body["model"].as_str().map(String::from)).collect()
    }
}

#[tokio::test]
async fn models_added_here_are_routed_to_at_once() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();

    // A group of its own, using a named credential.
    let credential = g
        .make(
            "/admin/v1/credentials",
            json!({"name": "mock", "provider": "openai", "api_key": "mock-key", "description": "the mock"}),
        )
        .await;
    assert_eq!((credential["has_api_key"].as_bool(), credential["models"].as_i64()), (Some(true), Some(0)));
    assert!(!credential.to_string().contains("mock-key\""), "values never come back: {credential}");
    let made = g
        .make("/admin/v1/stored_models", json!({"model_group": "added", "provider": "openai", "model": "mock-added", "api_base": oa, "credential": "mock", "tags": ["fast"]}))
        .await;
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["deployment_id"], format!("model:{id}"));
    assert_eq!(made["credential_id"], credential["id"]);
    assert_eq!(g.chat("added").await.0, StatusCode::OK);
    assert_eq!(g.upstream().last().unwrap(), "mock-added");

    // Joining the file's group: both its deployments take requests.
    g.make("/admin/v1/stored_models", json!({"model_group": "gpt", "provider": "openai", "model": "mock-joined", "api_base": oa, "api_key": "mock-key"}))
        .await;
    for _ in 0..30 {
        assert_eq!(g.chat("gpt").await.0, StatusCode::OK);
    }
    let upstream = g.upstream();
    assert!(upstream.iter().any(|m| m == "mock-file") && upstream.iter().any(|m| m == "mock-joined"), "{upstream:?}");

    // The providers a model can use, and what each needs.
    let (_, providers) = g.call(Method::GET, "/admin/v1/providers", MASTER, None).await;
    let find = |id: &str| providers["data"].as_array().unwrap().iter().find(|p| p["id"] == id).cloned().unwrap();
    assert_eq!(find("openai")["requires_credentials"], true);
    assert_eq!(find("ollama")["requires_credentials"], false);
    assert_eq!(find("ollama")["default_address_is_public"], false);

    // Listed with the file's, saying which is which.
    let (_, listed) = g.call(Method::GET, "/admin/v1/models", MASTER, None).await;
    let rows = listed["data"].as_array().unwrap();
    let file = rows.iter().find(|m| m["id"] == "gpt-file").unwrap();
    assert_eq!((file["source"].as_str(), file["stored_id"].is_null()), (Some("file"), true));
    let added = rows.iter().find(|m| m["model_group"] == "added").unwrap();
    assert_eq!((added["source"].as_str(), added["stored_id"].as_str()), (Some("stored"), Some(id.as_str())));
    assert_eq!(added["tags"], json!(["fast"]));

    // Blocked, it takes no requests; unblocked, it does again.
    let path = format!("/admin/v1/stored_models/{id}");
    let (status, blocked) = g.call(Method::POST, &format!("{path}:block"), MASTER, None).await;
    assert_eq!((status, blocked["blocked"].as_bool()), (StatusCode::OK, Some(true)));
    assert_ne!(g.chat("added").await.0, StatusCode::OK);
    g.call(Method::POST, &format!("{path}:unblock"), MASTER, None).await;
    assert_eq!(g.chat("added").await.0, StatusCode::OK);

    // Changed, and then gone.
    let (status, changed) =
        g.call(Method::PATCH, &path, MASTER, Some(json!({"model": "mock-renamed", "rpm": 100}))).await;
    assert_eq!((status, changed["rpm"].as_i64()), (StatusCode::OK, Some(100)), "{changed}");
    assert_eq!(g.chat("added").await.0, StatusCode::OK);
    assert_eq!(g.upstream().last().unwrap(), "mock-renamed");
    let (status, _) = g.call(Method::PATCH, &path, MASTER, Some(json!({"rpm": null}))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(g.call(Method::GET, &path, MASTER, None).await.1["rpm"].is_null(), "null clears it");
    assert_eq!(g.call(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert_ne!(g.chat("added").await.0, StatusCode::OK);

    // Every change is in the audit log, with no secret in it.
    let (_, audit) = g.call(Method::GET, "/admin/v1/audit?object_type=model", MASTER, None).await;
    let actions: Vec<&str> = audit["data"].as_array().unwrap().iter().filter_map(|e| e["action"].as_str()).collect();
    for action in ["models.create", "models.block", "models.unblock", "models.update", "models.delete"] {
        assert!(actions.contains(&action), "{action} in {actions:?}");
    }
    let (_, all) = g.call(Method::GET, "/admin/v1/audit?limit=200", MASTER, None).await;
    assert!(!all.to_string().contains("mock-key"), "a secret reached the audit log");
}

#[tokio::test]
async fn changing_a_credential_changes_every_model_that_uses_it() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();
    let credential = g.make("/admin/v1/credentials", json!({"name": "rotating", "api_key": "old-wrong-key"})).await;
    let cid = credential["id"].as_str().unwrap();
    for group in ["one", "two"] {
        g.make(
            "/admin/v1/stored_models",
            json!({"model_group": group, "provider": "openai", "model": "m", "api_base": oa, "credential": cid}),
        )
        .await;
    }
    assert_ne!(g.chat("one").await.0, StatusCode::OK, "the provider refuses the old key");
    let path = format!("/admin/v1/credentials/{cid}");
    let (_, listed) = g.call(Method::GET, "/admin/v1/credentials", MASTER, None).await;
    assert_eq!(listed["data"][0]["models"], 2, "lists say how many models use each: {listed}");
    let (status, updated) = g.call(Method::PATCH, &path, MASTER, Some(json!({"api_key": "mock-key"}))).await;
    assert_eq!((status, updated["models"].as_i64()), (StatusCode::OK, Some(2)), "{updated}");
    assert_eq!(g.chat("one").await.0, StatusCode::OK);
    assert_eq!(g.chat("two").await.0, StatusCode::OK);

    // In use, it cannot go, nor be narrowed to another provider.
    let (status, answer) = g.call(Method::DELETE, &path, MASTER, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert!(answer["detail"].as_str().unwrap().contains("2 models still use"), "{answer}");
    let (status, answer) = g.call(Method::PATCH, &path, MASTER, Some(json!({"provider": "anthropic"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");

    // Once nothing uses it, it can.
    let (_, page) = g.call(Method::GET, "/admin/v1/stored_models", MASTER, None).await;
    for m in page["data"].as_array().unwrap() {
        g.call(Method::DELETE, &format!("/admin/v1/stored_models/{}", m["id"].as_str().unwrap()), MASTER, None).await;
    }
    assert_eq!(g.call(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn what_a_model_may_hold_is_limited() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();
    let model = |extra: Value| {
        let mut body = json!({"model_group": "x", "provider": "openai", "model": "m", "api_base": oa, "api_key": "k"});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    let path = "/admin/v1/stored_models";
    // Never the gateway's own files, profiles, roles or the metadata service.
    for (name, value) in [
        ("aws_profile_name", "default"),
        ("aws_shared_credentials_file", "/root/.aws/credentials"),
        ("aws_role_name", "arn:aws:iam::1:role/r"),
        ("vertex_credentials", "/etc/gcp.json"),
        ("gcp_metadata_host", "169.254.169.254"),
    ] {
        let why = g.refused(path, model(json!({"credentials": {name: value}}))).await;
        assert!(why.contains("not accepted") || why.contains("not a path"), "{name}: {why}");
    }
    let why = g.refused(path, model(json!({"api_base": "http://169.254.169.254/latest/"}))).await;
    assert!(why.contains("metadata"), "{why}");
    // Credentials must be stated, so nothing falls back on the gateway's own.
    let mut keyless = model(json!({}));
    keyless.as_object_mut().unwrap().remove("api_key");
    assert!(g.refused(path, keyless).await.contains("needs credentials"));
    let why = g
        .refused(
            path,
            json!({"model_group": "x", "provider": "bedrock", "model": "m", "credentials": {"aws_access_key_id": "a"}}),
        )
        .await;
    assert!(why.contains("needs credentials"), "{why}");
    // A local server needs none.
    g.make(
        path,
        json!({"model_group": "local", "provider": "ollama", "model": "llama3", "api_base": "http://127.0.0.1:11434"}),
    )
    .await;
    // Other mistakes.
    assert!(g.refused(path, model(json!({"provider": "nope"}))).await.contains("unknown provider"));
    assert!(g.refused(path, model(json!({"model_group": "team:x/y"}))).await.contains("team"));
    assert!(g.refused(path, model(json!({"model": "../../x"}))).await.contains("`model`"));
    assert!(g.refused(path, model(json!({"weight": 0}))).await.contains("positive"));
    assert!(g.refused(path, model(json!({"mode": "image"}))).await.contains("mode"));
    assert!(g.refused(path, model(json!({"credential": "missing"}))).await.contains("not both"));
    let mut unknown = model(json!({"credential": "missing"}));
    unknown.as_object_mut().unwrap().remove("api_key");
    assert!(g.refused(path, unknown).await.contains("no credential is named"));
    let anthropic = g
        .make("/admin/v1/credentials", json!({"name": "for-anthropic", "provider": "anthropic", "api_key": "k"}))
        .await;
    let mut mismatched = model(json!({"credential": anthropic["name"]}));
    mismatched.as_object_mut().unwrap().remove("api_key");
    assert!(g.refused(path, mismatched).await.contains("is for provider"));
    assert!(g.refused("/admin/v1/credentials", json!({"name": "bad name", "api_key": "k"})).await.contains("`name`"));
    assert!(g.refused("/admin/v1/credentials", json!({"name": "empty"})).await.contains("needs `api_key`"));
    let (status, _) = g
        .call(Method::POST, "/admin/v1/credentials", MASTER, Some(json!({"name": "for-anthropic", "api_key": "k"})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "names are unique");
}

#[tokio::test]
async fn settings_can_be_tested_before_and_after_saving() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();
    let body = |key: &str| json!({"model_group": "t", "provider": "openai", "model": "mock-test", "api_base": oa, "api_key": key});
    let (status, good) = g.call(Method::POST, "/admin/v1/stored_models:test", MASTER, Some(body("mock-key"))).await;
    assert_eq!((status, good["ok"].as_bool()), (StatusCode::OK, Some(true)), "{good}");
    assert!(good["latency_ms"].as_f64().is_some());
    let (_, bad) = g.call(Method::POST, "/admin/v1/stored_models:test", MASTER, Some(body("wrong"))).await;
    assert_eq!(bad["ok"], false);
    assert!(!bad["error"].as_str().unwrap().is_empty());
    // Testing saves nothing and routes nothing.
    assert_eq!(g.call(Method::GET, "/admin/v1/stored_models", MASTER, None).await.1["data"], json!([]));
    assert_ne!(g.chat("t").await.0, StatusCode::OK);

    // A saved model, even a blocked one, can be tested.
    let made = g.make("/admin/v1/stored_models", json!({"model_group": "t", "provider": "openai", "model": "mock-test", "api_base": oa, "api_key": "mock-key", "blocked": true})).await;
    let (status, tested) = g
        .call(Method::POST, &format!("/admin/v1/stored_models/{}:test", made["id"].as_str().unwrap()), MASTER, None)
        .await;
    assert_eq!((status, tested["ok"].as_bool()), (StatusCode::OK, Some(true)), "{tested}");
    // And with a named credential instead of a key.
    g.make("/admin/v1/credentials", json!({"name": "good", "api_key": "mock-key"})).await;
    let mut with_credential = body("x");
    with_credential.as_object_mut().unwrap().remove("api_key");
    with_credential["credential"] = json!("good");
    let (_, tested) = g.call(Method::POST, "/admin/v1/stored_models:test", MASTER, Some(with_credential)).await;
    assert_eq!(tested["ok"], true, "{tested}");
}

#[tokio::test]
async fn only_instance_administrators_manage_them() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let (_, team) = g.call(Method::POST, "/admin/v1/teams", MASTER, Some(json!({"name": "T"}))).await;
    let (_, user) = g.call(Method::POST, "/admin/v1/users", MASTER, Some(json!({"email": "lead@t.test"}))).await;
    let team_id = team["id"].as_str().unwrap();
    let user_id = user["id"].as_str().unwrap();
    g.call(Method::POST, &format!("/admin/v1/teams/{team_id}/members"), MASTER, Some(json!({"user_id": user_id})))
        .await;
    let binding = json!({"user_id": user_id, "role": "admin", "scope_type": "team", "scope_id": team_id});
    assert!(g.call(Method::POST, "/admin/v1/role_bindings", MASTER, Some(binding)).await.0.is_success());
    let (_, key) = g
        .call(
            Method::POST,
            "/admin/v1/keys",
            MASTER,
            Some(json!({"user_id": user_id, "team_id": team_id, "scopes": ["admin"]})),
        )
        .await;
    let team_admin = key["key"].as_str().unwrap();
    for (method, path, body) in [
        (Method::GET, "/admin/v1/credentials", None),
        (Method::POST, "/admin/v1/credentials", Some(json!({"name": "n", "api_key": "k"}))),
        (Method::GET, "/admin/v1/stored_models", None),
        (
            Method::POST,
            "/admin/v1/stored_models",
            Some(json!({"model_group": "g", "provider": "openai", "model": "m", "api_key": "k"})),
        ),
        (
            Method::POST,
            "/admin/v1/stored_models:test",
            Some(json!({"model_group": "g", "provider": "openai", "model": "m", "api_key": "k"})),
        ),
    ] {
        let (status, body) = g.call(method.clone(), path, team_admin, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
    }
}

#[tokio::test]
async fn every_instance_follows_at_once() {
    let db = database!();
    let first = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let second = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = first.mock.openai_base();
    assert_ne!(second.chat("shared").await.0, StatusCode::OK);
    let credential = first.make("/admin/v1/credentials", json!({"name": "c", "api_key": "wrong"})).await;
    let made = first
        .make(
            "/admin/v1/stored_models",
            json!({"model_group": "shared", "provider": "openai", "model": "m", "api_base": oa, "credential": "c"}),
        )
        .await;
    let second = &second;
    let until = |want: bool| async move {
        for _ in 0..100 {
            if (second.chat("shared").await.0 == StatusCode::OK) == want {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    };
    // Known there, though refused upstream for now: the credential is wrong.
    let mut known = false;
    for _ in 0..100 {
        let (status, _) = second.chat("shared").await;
        if status != StatusCode::NOT_FOUND && status != StatusCode::BAD_REQUEST {
            known = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(known, "the other instance never learned of the model");
    let path = format!("/admin/v1/credentials/{}", credential["id"].as_str().unwrap());
    first.call(Method::PATCH, &path, MASTER, Some(json!({"api_key": "mock-key"}))).await;
    assert!(until(true).await, "the other instance uses the new credential without a restart");
    first
        .call(Method::POST, &format!("/admin/v1/stored_models/{}:block", made["id"].as_str().unwrap()), MASTER, None)
        .await;
    assert!(until(false).await, "and stops routing to a blocked model");
}

#[tokio::test]
async fn models_added_here_are_priced_as_a_catalog_model_or_by_their_own_prices() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();
    let made = g
        .make("/admin/v1/stored_models", json!({"model_group": "own", "provider": "openai", "model": "my-name", "api_base": oa, "api_key": "mock-key"}))
        .await;
    assert_eq!((made["base_model"].is_null(), made["prices"].clone()), (true, json!({})));
    let path = format!("/admin/v1/stored_models/{}", made["id"].as_str().unwrap());
    // The cost a request states, and how many prompt tokens it used.
    let charged = || async {
        let body = json!({"model": "own", "messages": [{"role": "user", "content": "one two three four"}]});
        let resp = g
            .client
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(MASTER)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cost = resp.headers().get("x-llmvega-response-cost").map(|v| v.to_str().unwrap().parse::<f64>().unwrap());
        let answer: Value = resp.json().await.unwrap();
        (cost, answer["usage"]["prompt_tokens"].as_f64().unwrap())
    };
    assert_eq!(charged().await.0, None, "a name of its own has no price");

    // Priced as a catalog model.
    let (s, priced) = g.call(Method::PATCH, &path, MASTER, Some(json!({"base_model": "gpt-4o-mini"}))).await;
    assert_eq!((s, priced["base_model"].as_str()), (StatusCode::OK, Some("gpt-4o-mini")), "{priced}");
    assert!(charged().await.0.is_some_and(|c| c > 0.0), "priced as gpt-4o-mini");

    // Its own prices come first.
    let (s, _) = g
        .call(
            Method::PATCH,
            &path,
            MASTER,
            Some(json!({"prices": {"input_cost_per_token": "1", "output_cost_per_token": "0"}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (cost, prompt) = charged().await;
    assert_eq!(cost, Some(prompt), "a dollar a prompt token, nothing for the answer");

    // Checked as the file's are.
    for (bad, why) in [
        (json!({"prices": {"input_cost_per_token": "-1"}}), "non-negative"),
        (json!({"prices": {"speed": "1"}}), "not a price field"),
        (json!({"base_model": "two words"}), "without spaces"),
    ] {
        let (s, answer) = g.call(Method::PATCH, &path, MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {answer}");
        assert!(answer["detail"].as_str().unwrap().contains(why), "{answer}");
    }
    assert!(
        g.refused("/admin/v1/stored_models", json!({"model_group": "x", "provider": "openai", "model": "m", "api_key": "k", "prices": {"input_cost_per_token": "free"}}))
            .await
            .contains("non-negative")
    );

    // Taken back, it has no price again.
    let (s, cleared) = g.call(Method::PATCH, &path, MASTER, Some(json!({"base_model": null, "prices": {}}))).await;
    assert_eq!((s, cleared["prices"].clone(), cleared["base_model"].is_null()), (StatusCode::OK, json!({}), true));
    assert_eq!(charged().await.0, None);
}

#[tokio::test]
async fn a_group_added_here_with_a_star_answers_every_name_it_matches() {
    let db = database!();
    let g = Gw::start(&db, MockProvider::start("mock-key").await).await;
    let oa = g.mock.openai_base();
    let path = "/admin/v1/stored_models";
    let made = g
        .make(
            path,
            json!({"model_group": "wild/*", "provider": "openai", "model": "*", "api_base": oa, "api_key": "mock-key"}),
        )
        .await;
    for name in ["mock-one", "mock-two"] {
        assert_eq!(g.chat(&format!("wild/{name}")).await.0, StatusCode::OK);
        assert_eq!(g.upstream().last().unwrap(), name, "the part the `*` stood for is sent");
    }
    // The file's own group still answers by its exact name, and other names find nothing.
    assert_eq!(g.chat("gpt").await.0, StatusCode::OK);
    assert_eq!(g.upstream().last().unwrap(), "mock-file");
    assert!(!g.chat("other/mock-one").await.0.is_success());
    assert!(!g.chat("wild/").await.0.is_success(), "the `*` stands for something");
    // Mistakes.
    let body = |group: &str, model: &str| json!({"model_group": group, "provider": "openai", "model": model, "api_base": oa, "api_key": "k"});
    assert!(g.refused(path, body("a*b*", "*")).await.contains("one `*`"));
    assert!(g.refused(path, body("plain", "*")).await.contains("`*`"));
    assert!(g.refused(path, body("wild2/*", "gpt-*")).await.contains("`*`"));
    // A change that would leave `*` in a group without one is refused too.
    let id = made["id"].as_str().unwrap();
    let (status, _) =
        g.call(Method::PATCH, &format!("{path}/{id}"), MASTER, Some(json!({"model_group": "tame"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn groups_added_here_have_a_description_and_a_cache_policy() {
    let db = database!();
    let g = Gw::start_with(&db, MockProvider::start("mock-key").await, "cache: {enabled: true}\n").await;
    let oa = g.mock.openai_base();
    let model = |group: &str, model: &str| json!({"model_group": group, "provider": "openai", "model": model, "api_base": oa, "api_key": "mock-key"});
    g.make("/admin/v1/stored_models", model("described", "mock-added")).await;
    g.make("/admin/v1/stored_models", model("wild/*", "*")).await;
    let path = "/admin/v1/model_group_settings";
    let g = &g;
    let set = |body: Value| g.call(Method::PUT, path, MASTER, Some(body));
    let description = |name: &'static str| async move {
        let (_, hub) = g.call(Method::GET, "/admin/v1/model_hub", MASTER, None).await;
        hub["data"].as_array().unwrap().iter().find(|m| m["name"] == name).unwrap()["description"].clone()
    };
    // Sent through a fresh client each time, so the cache is the only reason for a hit.
    let hit = |model: &'static str| async move {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "the same question"}]});
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(MASTER)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        resp.headers().get("x-llmvega-cache-hit").map(|v| v.to_str().unwrap().to_string())
    };

    assert_eq!(description("gpt").await, "the file's");
    assert_eq!(description("described").await, Value::Null);
    // The gateway's cache applies until a group says otherwise.
    hit("described").await;
    assert_eq!(hit("described").await.as_deref(), Some("true"));

    let (status, saved) = set(json!({"name": "described", "description": "For tests", "cache_enabled": false})).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(description("described").await, "For tests");
    assert_eq!(hit("described").await, None, "not cached any more");
    let (_, list) = g.call(Method::GET, path, MASTER, None).await;
    assert_eq!(list["configured"], json!(["gpt"]));
    assert_eq!(list["data"][0]["name"], "described");

    // A group with a `*` covers every name it answers.
    let (status, _) = set(json!({"name": "wild/*", "cache_enabled": false})).await;
    assert_eq!(status, StatusCode::OK);
    hit("wild/mock-one").await;
    assert_eq!(hit("wild/mock-one").await, None);

    // Mistakes.
    for (body, why) in [
        (json!({"name": "gpt", "description": "x"}), "configuration file"),
        (json!({"name": "a*b*"}), "one `*`"),
        (json!({"name": "described", "cache_mode": "sometimes"}), "cache_mode"),
        (json!({"name": "described", "cache_ttl_secs": 0}), "positive"),
        (json!({"name": "described", "description": "x".repeat(501)}), "500"),
    ] {
        let (status, answer) = set(body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(answer["detail"].as_str().unwrap().contains(why), "{body}: {answer}");
    }

    // Removed, the gateway's cache applies again.
    let gone = format!("{path}?name=described");
    assert_eq!(g.call(Method::DELETE, &gone, MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(g.call(Method::DELETE, &gone, MASTER, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(description("described").await, Value::Null);
    assert_eq!(hit("described").await.as_deref(), Some("true"));
}
