//! Prompts from the outside: a request names a prompt and gets its messages, filled with its
//! variables, its model and its parameters; versions are added, made live and gone back to; a
//! team's prompt comes before its organization's, which comes before a shared one, and none is seen
//! outside where it belongs. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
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
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
  - name: other
    deployments:
      - {{id: other-1, provider: openai, model: mock-b, api_base: "{oa}", api_key: mock-key}}
prompts:
  - name: greet
    description: From the file
    model: other
    messages:
      - {{role: system, content: "Greet {{{{who}}}} warmly."}}
    parameters: {{max_tokens: 20}}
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
            1 << 20,
            Duration::from_secs(1),
            async {
                rx.await.ok();
            },
        ));
        Self { base, client: reqwest::Client::new(), mock, _state: state, _shutdown: tx }
    }

    async fn send(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (s, _, v) = self.send_full(method, path, key, body).await;
        (s, v)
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

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.send(Method::POST, path, key, Some(body)).await;
        assert!(s.is_success(), "{path}: {s} {v}");
        v
    }

    async fn key(&self, body: Value) -> String {
        self.make("/admin/v1/keys", MASTER, body).await["key"].as_str().unwrap().to_string()
    }

    /// A chat completion naming a prompt: the status, the prompt it got, and what the provider was sent.
    async fn chat(&self, key: &str, body: Value) -> (StatusCode, Option<String>, Value) {
        let before = self.mock.state.request_count();
        let (s, h, v) = self.send_full(Method::POST, "/v1/chat/completions", key, Some(body)).await;
        let prompt = h.get("x-llmvega-prompt").map(|v| v.to_str().unwrap().to_string());
        let requests = self.mock.state.requests();
        let sent = if requests.len() > before { requests.last().unwrap().body.clone() } else { v };
        (s, prompt, sent)
    }

    /// What the system message the provider was sent says, for a prompt asked for by `key`.
    async fn system_text(&self, key: &str, name: &str) -> String {
        let (s, _, sent) = self
            .chat(key, json!({"model": "gpt", "prompt_id": name, "messages": [{"role": "user", "content": "hi"}]}))
            .await;
        assert_eq!(s, StatusCode::OK, "{sent}");
        sent["messages"][0]["content"].as_str().unwrap().to_string()
    }

    /// A user with a role at a scope, and an admin key of theirs.
    async fn admin_of(&self, role: &str, scope: (&str, Option<&str>), orgs: &[&str]) -> String {
        let email = format!("{}@prompts.test", Uuid::new_v4().simple());
        let user = self.make("/admin/v1/users", MASTER, json!({"email": email})).await;
        let uid = user["id"].as_str().unwrap();
        for o in orgs {
            self.make(&format!("/admin/v1/organizations/{o}/members"), MASTER, json!({"user_id": uid})).await;
        }
        self.make(
            "/admin/v1/role_bindings",
            MASTER,
            json!({"user_id": uid, "role": role, "scope_type": scope.0, "scope_id": scope.1}),
        )
        .await;
        self.key(json!({"user_id": uid, "scopes": ["admin", "inference"]})).await
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

/// The output limit a provider was sent, under either of its names.
fn limit(sent: &Value) -> Option<i64> {
    sent.get("max_completion_tokens").or_else(|| sent.get("max_tokens")).and_then(Value::as_i64)
}

fn system(text: &str) -> Value {
    json!([{"role": "system", "content": text}])
}

#[tokio::test]
async fn a_request_gets_the_prompts_messages_model_and_parameters_and_versions_are_made_live_and_gone_back_to() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let key = g.key(json!({})).await;
    let made = g
        .make(
            "/admin/v1/prompts",
            MASTER,
            json!({
                "name": "support", "description": "Answers customers",
                "messages": [{"role": "system", "content": "You help with {{product}}, in {{ language }}."}],
                "model": "gpt", "parameters": {"temperature": 0.3, "max_tokens": 64},
            }),
        )
        .await;
    assert_eq!((made["live_version"].as_i64(), made["latest_version"].as_i64()), (Some(1), Some(1)));
    assert_eq!(made["live"]["variables"], json!(["product", "language"]));
    let pid = id(&made);

    // No model named: the prompt's is used; its parameters fill what the request leaves out.
    let (s, prompt, sent) = g
        .chat(
            &key,
            json!({
                "prompt_id": "support", "prompt_variables": {"product": "LLMVega", "language": "French"},
                "messages": [{"role": "user", "content": "hi"}], "max_tokens": 10,
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{sent}");
    assert_eq!(prompt.as_deref(), Some("support@1"));
    assert_eq!(sent["model"], "mock-a");
    assert_eq!(sent["messages"][0], json!({"role": "system", "content": "You help with LLMVega, in French."}));
    assert_eq!(sent["messages"][1]["content"], "hi");
    assert_eq!(sent["temperature"], 0.3);
    assert_eq!(limit(&sent), Some(10), "what the request sets itself wins");
    for field in ["prompt_id", "prompt_variables", "prompt_version"] {
        assert!(sent.get(field).is_none(), "{field} is not passed on: {sent}");
    }

    // A missing variable, an unknown prompt and a version that does not exist are each said.
    let before = g.mock.state.request_count();
    let (s, _, v) = g.chat(&key, json!({"prompt_id": "support", "prompt_variables": {"product": "x"}})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("`language`"), "{v}");
    let (s, _, v) = g.chat(&key, json!({"model": "gpt", "prompt_id": "nope"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, _, _) = g.chat(&key, json!({"prompt_id": "support", "prompt_version": 9})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(g.mock.state.request_count(), before, "none of them reached the provider");

    // A second version, not yet live: asked for by number only.
    let v2 = g
        .make(
            &format!("/admin/v1/prompts/{pid}/versions"),
            MASTER,
            json!({"messages": system("Version two."), "note": "shorter", "live": false}),
        )
        .await;
    assert_eq!((v2["live_version"].as_i64(), v2["latest_version"].as_i64()), (Some(1), Some(2)));
    let vars = json!({"product": "p", "language": "l"});
    let (_, prompt, sent) = g.chat(&key, json!({"prompt_id": "support", "prompt_variables": vars})).await;
    assert_eq!(
        (prompt.as_deref(), sent["messages"][0]["content"].as_str()),
        (Some("support@1"), Some("You help with p, in l."))
    );
    let (_, prompt, sent) = g.chat(&key, json!({"model": "gpt", "prompt_id": "support", "prompt_version": 2})).await;
    assert_eq!((prompt.as_deref(), sent["messages"][0]["content"].as_str()), (Some("support@2"), Some("Version two.")));
    // Version two has no model of its own, so a request must name one.
    let (s, _, _) = g.chat(&key, json!({"prompt_id": "support", "prompt_version": 2})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Made live, then gone back from.
    g.make(&format!("/admin/v1/prompts/{pid}/live"), MASTER, json!({"version": 2})).await;
    assert_eq!(g.system_text(&key, "support").await, "Version two.");
    let back = g.make(&format!("/admin/v1/prompts/{pid}/live"), MASTER, json!({"version": 1})).await;
    assert_eq!(back["live_version"], 1);
    let (_, prompt, _) = g.chat(&key, json!({"prompt_id": "support", "prompt_variables": vars})).await;
    assert_eq!(prompt.as_deref(), Some("support@1"));
    let (s, _) =
        g.send(Method::POST, &format!("/admin/v1/prompts/{pid}/live"), MASTER, Some(json!({"version": 7}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, versions) = g.send(Method::GET, &format!("/admin/v1/prompts/{pid}/versions"), MASTER, None).await;
    let numbers: Vec<i64> =
        versions["data"].as_array().unwrap().iter().map(|v| v["version"].as_i64().unwrap()).collect();
    assert_eq!(numbers, vec![2, 1]);
    assert_eq!(versions["data"][0]["note"], "shorter");

    // Filled to try, without calling a model.
    let (s, r) = g
        .send(
            Method::POST,
            &format!("/admin/v1/prompts/{pid}/render"),
            MASTER,
            Some(json!({"variables": {"product": "x"}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((r["messages"].clone(), r["missing"].clone()), (Value::Null, json!(["language"])));
    let (_, r) = g
        .send(
            Method::POST,
            &format!("/admin/v1/prompts/{pid}/render"),
            MASTER,
            Some(json!({"variables": {"product": "x", "language": "y"}})),
        )
        .await;
    assert_eq!(r["messages"][0]["content"], "You help with x, in y.");

    // The configuration file's prompt: listed, used, and changed only there.
    let (_, list) = g.send(Method::GET, "/admin/v1/prompts", MASTER, None).await;
    let greet = list["data"].as_array().unwrap().iter().find(|p| p["name"] == "greet").unwrap().clone();
    assert_eq!((greet["source"].as_str(), greet["description"].as_str()), (Some("file"), Some("From the file")));
    let (s, _, sent) = g.chat(&key, json!({"prompt_id": "greet", "prompt_variables": {"who": "Ana"}})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((sent["model"].as_str(), limit(&sent)), (Some("mock-b"), Some(20)));
    assert_eq!(sent["messages"], system("Greet Ana warmly."), "a prompt alone needs no messages of the request's");
    let (s, _) =
        g.send(Method::POST, "/admin/v1/prompts/greet/versions", MASTER, Some(json!({"messages": system("x")}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = g
        .send(Method::POST, "/admin/v1/prompts", MASTER, Some(json!({"name": "greet", "messages": system("x")})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a shared prompt cannot take the file's name");

    // Templates are checked when made.
    for bad in [
        json!({"name": "b", "messages": []}),
        json!({"name": "b", "messages": [{"role": "robot", "content": "x"}]}),
        json!({"name": "b", "messages": system("{{#if x}}")}),
        json!({"name": "b", "messages": system("x"), "parameters": {"messages": []}}),
        json!({"name": "b c", "messages": system("x")}),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/prompts", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }

    // The Responses API takes a prompt too, before its input.
    let before = g.mock.state.request_count();
    let (s, h, v) = g
        .send_full(
            Method::POST,
            "/v1/responses",
            &key,
            Some(json!({"prompt_id": "greet", "prompt_variables": {"who": "Bo"}, "input": "and you?"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(h["x-llmvega-prompt"], "greet");
    let sent = g.mock.state.requests()[before].body.to_string();
    assert!(sent.contains("Greet Bo warmly.") && sent.contains("and you?"), "{sent}");

    // Deleted, it is gone.
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/prompts/{pid}"), MASTER, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = g.chat(&key, json!({"model": "gpt", "prompt_id": "support", "prompt_variables": vars})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_teams_prompt_comes_before_its_organizations_and_a_shared_one_and_none_is_seen_elsewhere() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Other"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "research", "organization_id": org})).await);
    let teamed = g.key(json!({"team_id": team})).await;
    let in_org = g.key(json!({"organization_id": org})).await;
    let in_other = g.key(json!({"organization_id": other})).await;
    let loner = g.key(json!({})).await;

    let shared = g.make("/admin/v1/prompts", MASTER, json!({"name": "p", "messages": system("shared")})).await;
    g.make("/admin/v1/prompts", MASTER, json!({"name": "p", "organization_id": org, "messages": system("org")})).await;
    let team_prompt =
        g.make("/admin/v1/prompts", MASTER, json!({"name": "p", "team_id": team, "messages": system("team")})).await;
    assert_eq!(team_prompt["organization_id"], org.as_str(), "a team's prompt is placed in its organization");
    let (s, _) = g
        .send(
            Method::POST,
            "/admin/v1/prompts",
            MASTER,
            Some(json!({"name": "p", "team_id": team, "messages": system("x")})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "one name once in each place");
    let (s, _) = g
        .send(
            Method::POST,
            "/admin/v1/prompts",
            MASTER,
            Some(json!({"name": "q", "team_id": team, "organization_id": other, "messages": system("x")})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a team's prompt is in the team's organization");

    assert_eq!(g.system_text(&teamed, "p").await, "team");
    assert_eq!(g.system_text(&in_org, "p").await, "org");
    assert_eq!(g.system_text(&in_other, "p").await, "shared");
    assert_eq!(g.system_text(&loner, "p").await, "shared");

    // Another organization's prompt is not found by name, even when it is the only one.
    g.make("/admin/v1/prompts", MASTER, json!({"name": "secret", "organization_id": other, "messages": system("x")}))
        .await;
    let (s, _, _) = g.chat(&in_org, json!({"model": "gpt", "prompt_id": "secret"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // An organization's administrator: makes and changes its prompts, reads shared ones, and sees
    // nothing of another organization's.
    let admin = g.admin_of("admin", ("organization", Some(&org)), &[&org]).await;
    let (s, _) =
        g.send(Method::POST, "/admin/v1/prompts", &admin, Some(json!({"name": "mine", "messages": system("x")}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a shared prompt is an instance administrator's");
    let (s, _) = g
        .send(
            Method::POST,
            "/admin/v1/prompts",
            &admin,
            Some(json!({"name": "mine", "organization_id": other, "messages": system("x")})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let mine = g
        .make("/admin/v1/prompts", &admin, json!({"name": "mine", "organization_id": org, "messages": system("x")}))
        .await;
    g.make(&format!("/admin/v1/prompts/{}/versions", id(&mine)), &admin, json!({"messages": system("y")})).await;
    let (s, v) = g.send(Method::GET, &format!("/admin/v1/prompts/{}", id(&shared)), &admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["live"]["messages"], system("shared"));
    let (s, _) = g
        .send(
            Method::POST,
            &format!("/admin/v1/prompts/{}/versions", id(&shared)),
            &admin,
            Some(json!({"messages": system("z")})),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, list) = g.send(Method::GET, "/admin/v1/prompts", &admin, None).await;
    let mut seen: Vec<String> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| format!("{}:{}", p["name"].as_str().unwrap(), p["source"].as_str().unwrap()))
        .collect();
    seen.sort();
    assert_eq!(seen, vec!["greet:file", "mine:runtime", "p:runtime", "p:runtime", "p:runtime"]);
    let (_, other_list) = g.send(Method::GET, "/admin/v1/prompts", MASTER, None).await;
    let secret = other_list["data"].as_array().unwrap().iter().find(|p| p["name"] == "secret").unwrap().clone();
    let (s, _) = g.send(Method::GET, &format!("/admin/v1/prompts/{}", id(&secret)), &admin, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // A changed description; the team's prompt deleted, its key falls back to the organization's.
    let (s, v) = g
        .send(Method::PATCH, &format!("/admin/v1/prompts/{}", id(&mine)), &admin, Some(json!({"description": "ours"})))
        .await;
    assert_eq!((s, v["description"].as_str()), (StatusCode::OK, Some("ours")));
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/prompts/{}", id(&team_prompt)), &admin, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(g.system_text(&teamed, "p").await, "org");
}
