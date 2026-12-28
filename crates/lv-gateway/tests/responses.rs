//! The stateful Responses API end to end: gateway → PostgreSQL → mock providers.
//! Skipped when `LV_TEST_DATABASE_URL` is unset.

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
    db: TestDb,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

macro_rules! gateway {
    () => {
        gateway!("responses: {store: true}")
    };
    ($top:expr) => {
        match TestDb::new().await {
            Some(db) => Gw::start(db, $top).await,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

impl Gw {
    async fn start(db: TestDb, top: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let yaml = format!(
            r#"
auth:
  master_key: {MASTER}
  key_pepper: {PEPPER}
database:
  url: "{url}"
{top}
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: tools
    deployments:
      - {{provider: anthropic, model: mock-tool, api_base: "{an}", api_key: mock-key}}
  - name: failing
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{provider: openai, model: m-slow-4000, api_base: "{oa}", api_key: mock-key}}
routing:
  retry_backoff_ms: 1
  num_retries: 0
  fallbacks:
    failing: [claude]
"#,
            url = db.url,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
        // Recording usage needs the pipeline running; most tests here do not look at it.
        if top.contains("usage:") {
            lv_gateway::spawn_background_tasks(&state, &cfg);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(lv_gateway::serve_with_shutdown(
            listener,
            state.clone(),
            1 << 22,
            Duration::from_secs(1),
            async {
                rx.await.ok();
            },
        ));
        Self { base, client: reqwest::Client::new(), mock, db, _state: state, _shutdown: tx }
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

    async fn respond(&self, key: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, "/v1/responses", key, Some(body)).await
    }

    /// A response that must succeed.
    async fn turn(&self, key: &str, body: Value) -> Value {
        let (s, v) = self.respond(key, body).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v
    }

    async fn make_key(&self, body: Value) -> String {
        let (s, v) = self.call(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["key"].as_str().unwrap().to_string()
    }

    async fn make(&self, path: &str, body: Value) -> String {
        let (s, v) = self.call(Method::POST, path, MASTER, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["id"].as_str().unwrap().to_string()
    }

    /// The body of the last request a mock received on `path`.
    fn upstream(&self, path: &str) -> Value {
        self.mock.state.requests().into_iter().rev().find(|r| r.path == path).expect("a recorded request").body
    }

    /// Runs SQL over every tenant's rows, as an operator would.
    async fn as_system(&self, sql: &str) {
        let mut tx = self.db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn stored_count(&self) -> i64 {
        let mut tx = self.db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let n = sqlx::query_scalar("SELECT count(*) FROM stored_responses").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        n
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn text_of(v: &Value) -> String {
    v["output"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|i| i["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|c| c["text"].as_str().map(String::from))
        .collect()
}

const OPENAI_PATH: &str = "/v1/responses";
const ANTHROPIC_PATH: &str = "/v1/messages";

#[tokio::test]
async fn a_chain_replays_history_to_a_native_deployment() {
    let g = gateway!();
    let first =
        g.turn(MASTER, json!({"model": "gpt", "input": "my number is seven", "instructions": "be brief"})).await;
    assert!(id(&first).starts_with("resp_") && id(&first) != "resp_mock1", "our id, not the provider's");
    assert_eq!((first["store"].as_bool(), first["previous_response_id"].is_null()), (Some(true), true));
    let sent = g.upstream(OPENAI_PATH);
    assert_eq!(sent["store"], false, "the provider keeps nothing");
    assert_eq!(sent["instructions"], "be brief");

    let second = g
        .turn(MASTER, json!({"model": "gpt", "input": "what is my number?", "previous_response_id": id(&first)}))
        .await;
    assert_eq!(second["previous_response_id"], first["id"]);
    assert_ne!(second["id"], first["id"]);
    let sent = g.upstream(OPENAI_PATH);
    assert!(sent.get("previous_response_id").is_none(), "resolved here");
    assert!(sent.get("instructions").is_none(), "instructions are not inherited");
    let items = sent["input"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!((items[0]["role"].as_str(), items[0]["content"].as_str()), (Some("user"), Some("my number is seven")));
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[2]["content"], "what is my number?");
    assert!(items.iter().all(|i| i.get("id").is_none()), "nothing upstream could resolve: {items:?}");

    // A third turn, with items as input, keeps the order.
    let third = g.turn(MASTER, json!({"model": "gpt", "input": [{"role": "user", "content": "and again"}], "previous_response_id": id(&second)})).await;
    let items = g.upstream(OPENAI_PATH)["input"].as_array().unwrap().clone();
    assert_eq!(items.len(), 5);
    assert_eq!(items[4]["content"], "and again");
    assert_eq!(third["store"], true);
}

#[tokio::test]
async fn chains_work_on_bridged_providers_and_across_them() {
    let g = gateway!();
    let first = g.turn(MASTER, json!({"model": "claude", "input": "alpha"})).await;
    let second = g.turn(MASTER, json!({"model": "claude", "input": "beta", "previous_response_id": id(&first)})).await;
    assert_eq!(second["previous_response_id"], first["id"]);
    let messages = g.upstream(ANTHROPIC_PATH)["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(
        (messages[0]["role"].as_str(), messages[1]["role"].as_str(), messages[2]["role"].as_str()),
        (Some("user"), Some("assistant"), Some("user"))
    );
    assert!(messages[1].to_string().contains(&text_of(&first)));

    // A conversation can move between providers: the history is ours, not theirs.
    let third = g.turn(MASTER, json!({"model": "gpt", "input": "gamma", "previous_response_id": id(&second)})).await;
    let items = g.upstream(OPENAI_PATH)["input"].as_array().unwrap().clone();
    assert_eq!(items.len(), 5);
    assert!(items[0].to_string().contains("alpha") && items[4].to_string().contains("gamma"));
    let fourth = g.turn(MASTER, json!({"model": "claude", "input": "delta", "previous_response_id": id(&third)})).await;
    assert_eq!(g.upstream(ANTHROPIC_PATH)["messages"].as_array().unwrap().len(), 7);
    assert_eq!(fourth["store"], true);

    // Failover mid-conversation: the fallback gets the whole history too.
    let survived =
        g.turn(MASTER, json!({"model": "failing", "input": "epsilon", "previous_response_id": id(&fourth)})).await;
    assert_eq!(survived["previous_response_id"], fourth["id"]);
    assert_eq!(g.upstream(ANTHROPIC_PATH)["messages"].as_array().unwrap().len(), 9);
}

/// The usual agent loop: the model calls a tool, the client answers with only the tool's output.
#[tokio::test]
async fn tool_calls_continue_through_a_chain() {
    let g = gateway!();
    let tools =
        json!([{"type": "function", "name": "get_weather", "parameters": {"type": "object", "properties": {}}}]);
    let call = g.turn(MASTER, json!({"model": "tools", "input": "weather?", "tools": tools})).await;
    let item = call["output"].as_array().unwrap().iter().find(|i| i["type"] == "function_call").expect("a tool call");
    let call_id = item["call_id"].as_str().unwrap();
    let answer = json!({"type": "function_call_output", "call_id": call_id, "output": "sunny"});
    g.turn(MASTER, json!({"model": "tools", "input": [answer], "tools": tools, "previous_response_id": id(&call)}))
        .await;
    let messages = g.upstream(ANTHROPIC_PATH)["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[1].to_string().contains("tool_use") && messages[1].to_string().contains(call_id), "{messages:?}");
    assert!(
        messages[2].to_string().contains("tool_result") && messages[2].to_string().contains("sunny"),
        "{messages:?}"
    );
}

async fn stream_events(g: &Gw, key: &str, body: Value) -> Vec<Value> {
    let resp = g.client.post(format!("{}/v1/responses", g.base)).bearer_auth(key).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    let text = resp.text().await.unwrap();
    text.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect()
}

#[tokio::test]
async fn streams_carry_our_ids_and_are_stored_before_they_finish() {
    let g = gateway!();
    for model in ["gpt", "claude"] {
        let events = stream_events(&g, MASTER, json!({"model": model, "input": "stream this", "stream": true})).await;
        let with_response: Vec<&Value> = events.iter().filter(|e| e.get("response").is_some()).collect();
        assert!(with_response.len() >= 2, "{model}: {events:?}");
        let rid = with_response[0]["response"]["id"].as_str().unwrap().to_string();
        assert!(rid.starts_with("resp_") && rid != "resp_mock1");
        assert!(
            with_response.iter().all(|e| e["response"]["id"] == json!(rid) && e["response"]["store"] == true),
            "{model}: every event the same id"
        );
        assert!(events.iter().any(|e| e["type"] == "response.output_text.delta"), "{model}: deltas pass through");
        let last = with_response.last().unwrap();
        assert_eq!(last["response"]["status"], "completed");

        // Available at once, and identical to what the stream ended with.
        let (s, stored) = g.call(Method::GET, &format!("/v1/responses/{rid}"), MASTER, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(stored, last["response"]);

        // A stream can continue a chain, and be continued.
        let events = stream_events(
            &g,
            MASTER,
            json!({"model": model, "input": "next", "stream": true, "previous_response_id": rid}),
        )
        .await;
        let done = events.iter().rev().find(|e| e.get("response").is_some()).unwrap();
        assert_eq!(done["response"]["previous_response_id"], json!(rid));
        let follow = g
            .turn(MASTER, json!({"model": model, "input": "after", "previous_response_id": done["response"]["id"]}))
            .await;
        assert_eq!(follow["previous_response_id"], done["response"]["id"]);
    }
}

#[tokio::test]
async fn store_false_keeps_nothing() {
    let g = gateway!();
    let unstored = g.turn(MASTER, json!({"model": "gpt", "input": "secret", "store": false})).await;
    assert_eq!(g.stored_count().await, 0);
    assert_eq!(unstored["id"], "resp_mock1", "plain passthrough: nothing here to rewrite");
    assert_eq!(g.call(Method::GET, "/v1/responses/resp_mock1", MASTER, None).await.0, StatusCode::NOT_FOUND);

    // It may still read a chain, without adding to it.
    let first = g.turn(MASTER, json!({"model": "gpt", "input": "kept"})).await;
    let branch = g
        .turn(
            MASTER,
            json!({"model": "gpt", "input": "off the record", "store": false, "previous_response_id": id(&first)}),
        )
        .await;
    assert_eq!(branch["store"], false);
    assert_eq!(g.upstream(OPENAI_PATH)["input"].as_array().unwrap().len(), 3);
    assert_eq!(g.stored_count().await, 1);
    assert_eq!(
        g.call(Method::GET, &format!("/v1/responses/{}", id(&branch)), MASTER, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn retrieve_list_and_delete() {
    let g = gateway!();
    let items: Vec<Value> = (0..5).map(|i| json!({"role": "user", "content": format!("m{i}")})).collect();
    let r = g.turn(MASTER, json!({"model": "gpt", "input": items})).await;
    let path = format!("/v1/responses/{}", id(&r));

    let (s, got) = g.call(Method::GET, &path, MASTER, None).await;
    assert_eq!((s, &got), (StatusCode::OK, &r));

    // Input items: newest first by default, paged.
    let (_, page) = g.call(Method::GET, &format!("{path}/input_items?limit=2"), MASTER, None).await;
    assert_eq!(page["object"], "list");
    assert_eq!(
        page["data"].as_array().unwrap().iter().map(|i| i["content"].as_str().unwrap()).collect::<Vec<_>>(),
        vec!["m4", "m3"]
    );
    assert_eq!(page["has_more"], true);
    let (_, next) = g
        .call(
            Method::GET,
            &format!("{path}/input_items?limit=2&after={}", page["last_id"].as_str().unwrap()),
            MASTER,
            None,
        )
        .await;
    assert_eq!(next["data"][0]["content"], "m2");
    let (_, asc) = g.call(Method::GET, &format!("{path}/input_items?order=asc&limit=100"), MASTER, None).await;
    assert_eq!(
        (asc["data"][0]["content"].as_str(), asc["has_more"].as_bool(), asc["data"].as_array().unwrap().len()),
        (Some("m0"), Some(false), 5)
    );
    assert_eq!(
        g.call(Method::GET, &format!("{path}/input_items?order=sideways"), MASTER, None).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        g.call(Method::GET, &format!("{path}/input_items?after=nope"), MASTER, None).await.0,
        StatusCode::BAD_REQUEST
    );

    // Only background responses can be cancelled.
    assert_eq!(g.call(Method::POST, &format!("{path}/cancel"), MASTER, None).await.0, StatusCode::BAD_REQUEST);

    // Deleting removes it. What followed can be read but not continued, rather than quietly
    // continuing with part of the conversation missing.
    let child = g.turn(MASTER, json!({"model": "gpt", "input": "child", "previous_response_id": id(&r)})).await;
    let (s, deleted) = g.call(Method::DELETE, &path, MASTER, None).await;
    assert_eq!(
        (s, deleted["deleted"].as_bool(), deleted["object"].as_str()),
        (StatusCode::OK, Some(true), Some("response.deleted"))
    );
    assert_eq!(g.call(Method::GET, &path, MASTER, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": id(&r)})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.call(Method::GET, &format!("/v1/responses/{}", id(&child)), MASTER, None).await.0, StatusCode::OK);
    let (s, gap) = g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": id(&child)})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(gap.to_string().contains("cannot be continued"), "{gap}");

    // Bad references.
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": "resp_nope"})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": 7})).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(g.respond(MASTER, json!({"model": "gpt", "input": 7})).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(g.respond(MASTER, json!({"model": "nope", "input": "x"})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.stored_count().await, 1, "the failures stored nothing");
}

#[tokio::test]
async fn expired_responses_are_gone() {
    let g = gateway!();
    let first = g.turn(MASTER, json!({"model": "gpt", "input": "old"})).await;
    let second = g.turn(MASTER, json!({"model": "gpt", "input": "new", "previous_response_id": id(&first)})).await;
    g.as_system(&format!(
        "UPDATE stored_responses SET expires_at = now() - interval '1 second' WHERE id = '{}'",
        id(&first)
    ))
    .await;
    assert_eq!(
        g.call(Method::GET, &format!("/v1/responses/{}", id(&first)), MASTER, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": id(&first)})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": id(&second)})).await.0,
        StatusCode::BAD_REQUEST,
        "a gap, not a shorter conversation"
    );
    assert_eq!(g.db.store.sweep_responses().await.unwrap(), 1);
    assert_eq!(g.stored_count().await, 1);
}

/// Conversations stay with their owner on every route.
#[tokio::test]
async fn responses_are_bound_to_their_owner() {
    let g = gateway!();
    let org = g.make("/admin/v1/organizations", json!({"name": "A"})).await;
    let team = g.make("/admin/v1/teams", json!({"name": "T", "organization_id": org})).await;
    let other_team = g.make("/admin/v1/teams", json!({"name": "U", "organization_id": org})).await;
    let project = g.make("/admin/v1/projects", json!({"name": "P", "team_id": team})).await;
    let sibling = g.make("/admin/v1/projects", json!({"name": "Q", "team_id": team})).await;

    let team_a = g.make_key(json!({"team_id": team})).await;
    let team_b = g.make_key(json!({"team_id": team})).await;
    let other = g.make_key(json!({"team_id": other_team})).await;
    let project_a = g.make_key(json!({"project_id": project})).await;
    let project_b = g.make_key(json!({"project_id": project})).await;
    let sibling_key = g.make_key(json!({"project_id": sibling})).await;
    let org_key = g.make_key(json!({"organization_id": org})).await;
    let lone = g.make_key(json!({"name": "lone"})).await;
    let lone_2 = g.make_key(json!({"name": "lone 2"})).await;

    async fn sees(g: &Gw, key: &str, rid: &str) -> bool {
        let path = format!("/v1/responses/{rid}");
        let read = g.call(Method::GET, &path, key, None).await.0;
        let items = g.call(Method::GET, &format!("{path}/input_items"), key, None).await.0;
        let cancel = g.call(Method::POST, &format!("{path}/cancel"), key, None).await.0;
        let chain =
            g.respond(key, json!({"model": "gpt", "input": "x", "store": false, "previous_response_id": rid})).await.0;
        let answers = [read, items, chain];
        if answers.iter().all(|s| *s == StatusCode::OK) {
            assert_eq!(cancel, StatusCode::BAD_REQUEST);
            return true;
        }
        assert!(answers.iter().all(|s| *s == StatusCode::NOT_FOUND), "all or nothing: {answers:?}");
        assert_eq!(cancel, StatusCode::NOT_FOUND);
        false
    }

    // A team's response: the team's keys, nobody else, and not the keys of a project within it.
    let in_team = id(&g.turn(&team_a, json!({"model": "gpt", "input": "team"})).await);
    assert!(sees(&g, &team_a, &in_team).await);
    assert!(sees(&g, &team_b, &in_team).await);
    assert!(sees(&g, MASTER, &in_team).await);
    for outsider in [&other, &project_a, &org_key, &lone] {
        assert!(!sees(&g, outsider, &in_team).await);
    }
    // A project's: the project only, not the wider team or a sibling project.
    let in_project = id(&g.turn(&project_a, json!({"model": "gpt", "input": "project"})).await);
    assert!(sees(&g, &project_b, &in_project).await);
    for outsider in [&team_a, &sibling_key, &other, &org_key] {
        assert!(!sees(&g, outsider, &in_project).await);
    }
    // No team: the key alone.
    let alone = id(&g.turn(&lone, json!({"model": "gpt", "input": "alone"})).await);
    assert!(sees(&g, &lone, &alone).await);
    assert!(!sees(&g, &lone_2, &alone).await);
    let by_org = id(&g.turn(&org_key, json!({"model": "gpt", "input": "org"})).await);
    assert!(sees(&g, &org_key, &by_org).await);
    assert!(!sees(&g, &team_a, &by_org).await);

    // Someone else's cannot be deleted, and is not disturbed by trying.
    assert_eq!(
        g.call(Method::DELETE, &format!("/v1/responses/{in_team}"), &other, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert!(sees(&g, &team_a, &in_team).await);
    // A key's own survive its rotation.
    let rotating = g.make_key(json!({"name": "rot"})).await;
    let mine = id(&g.turn(&rotating, json!({"model": "gpt", "input": "mine"})).await);
    let (_, keys) = g.call(Method::GET, "/admin/v1/keys?limit=200", MASTER, None).await;
    let key_id = keys["data"].as_array().unwrap().iter().find(|k| k["name"] == "rot").map(id).unwrap();
    let (_, rotated) = g.call(Method::POST, &format!("/admin/v1/keys/{key_id}:rotate"), MASTER, Some(json!({}))).await;
    assert!(sees(&g, rotated["key"].as_str().unwrap(), &mine).await);

    // Reading needs the inference scope; a key's model limits still apply to a follow-up.
    let (uid_s, user) = g.call(Method::POST, "/admin/v1/users", MASTER, Some(json!({"email": "a@a.test"}))).await;
    assert_eq!(uid_s, StatusCode::CREATED);
    let admin_only = g.make_key(json!({"user_id": user["id"], "scopes": ["admin"]})).await;
    assert_eq!(g.call(Method::GET, &format!("/v1/responses/{mine}"), &admin_only, None).await.0, StatusCode::FORBIDDEN);
    let limited = g.make_key(json!({"models": ["claude"]})).await;
    let started = id(&g.turn(&limited, json!({"model": "claude", "input": "x"})).await);
    assert_eq!(
        g.respond(&limited, json!({"model": "gpt", "input": "y", "previous_response_id": started})).await.0,
        StatusCode::FORBIDDEN
    );
}

/// The database enforces the binding by itself, even if the application asked for everything.
#[tokio::test]
async fn the_database_keeps_conversations_with_their_owner() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    use lv_store::{NewStoredResponse, Scope, StoreError};
    let s = db.store.clone();
    let a = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let t1 = s.create_team(&a, None, "T1", vec![], json!({})).await.unwrap();
    let t2 = s.create_team(&a, None, "T2", vec![], json!({})).await.unwrap();
    let row = |id: &str, team: Option<uuid::Uuid>| NewStoredResponse {
        id: id.to_string(),
        key_id: None,
        user_id: None,
        team_id: team,
        project_id: None,
        organization_id: None,
        previous_id: None,
        model: "m".into(),
        status: "completed".into(),
        input: json!([]),
        response: json!({}),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
    };
    s.create_stored_response(row("resp_t1", Some(t1.id))).await.unwrap();
    s.create_stored_response(row("resp_t2", Some(t2.id))).await.unwrap();

    let scoped = s.scoped(Scope { teams: vec![t1.id], ..Default::default() });
    assert!(scoped.get_stored_response("resp_t1").await.is_ok());
    assert!(matches!(scoped.get_stored_response("resp_t2").await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.response_chain("resp_t2").await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.delete_stored_response("resp_t2").await, Err(StoreError::NotFound)));
    assert!(
        scoped.create_stored_response(row("resp_planted", Some(t2.id))).await.is_err(),
        "cannot plant one in another team"
    );
    assert!(s.get_stored_response("resp_t2").await.is_ok());
    assert!(matches!(db.raw.get_stored_response("resp_t1").await, Err(StoreError::NotFound)), "no scope, no rows");

    // A chain crossing owners stops at the boundary, as a gap rather than a leak.
    let mut child = row("resp_child", Some(t1.id));
    child.previous_id = Some("resp_t2".into());
    s.create_stored_response(child).await.unwrap();
    assert!(matches!(scoped.response_chain("resp_child").await, Err(StoreError::Invalid(_))));
}

#[tokio::test]
async fn nothing_is_stored_unless_enabled() {
    let g = gateway!("responses: {store: false}");
    let r = g.turn(MASTER, json!({"model": "gpt", "input": "hello"})).await;
    assert_eq!(r["id"], "resp_mock1", "plain passthrough");
    assert_eq!(g.stored_count().await, 0);
    let (s, body) = g.call(Method::GET, "/v1/responses/resp_mock1", MASTER, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(body.to_string().contains("not enabled"), "{body}");
    // A native deployment can still use its own state; a bridged one says what would help.
    assert_eq!(
        g.respond(MASTER, json!({"model": "gpt", "input": "x", "previous_response_id": "resp_upstream"})).await.0,
        StatusCode::OK
    );
    assert_eq!(g.upstream(OPENAI_PATH)["previous_response_id"], "resp_upstream");
    let (s, body) = g.respond(MASTER, json!({"model": "claude", "input": "x", "previous_response_id": "resp_1"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("responses: {store: true}"), "{body}");
}

#[test]
fn storing_needs_a_database() {
    let yaml = format!(
        "auth: {{master_key: {MASTER}}}\nresponses: {{store: true}}\nmodel_groups:\n  - name: g\n    deployments:\n      - {{provider: openai, model: m, api_key: k}}\n"
    );
    assert!(Config::from_yaml(&yaml, &|_| None).unwrap_err().to_string().contains("responses.store"));
}

// ---------------------------------------------------------------------------------------------
// Replaying, compacting and WebSocket mode
// ---------------------------------------------------------------------------------------------

fn sse_events(text: &str) -> Vec<Value> {
    text.lines().filter_map(|l| l.strip_prefix("data: ")).filter_map(|d| serde_json::from_str(d).ok()).collect()
}

#[tokio::test]
async fn stored_responses_replay_as_a_stream() {
    let g = gateway!();
    let key = g.make_key(json!({})).await;
    let done = g.turn(&key, json!({"model": "claude", "input": "hello"})).await;
    let id = done["id"].as_str().unwrap();
    let url = format!("{}/v1/responses/{id}?stream=true", g.base);
    let resp = g.client.get(&url).bearer_auth(&key).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    let events = sse_events(&resp.text().await.unwrap());
    assert_eq!(events.first().unwrap()["type"], "response.created");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(last["response"], done, "it ends with exactly what was stored");
    let text: String = events
        .iter()
        .filter(|e| e["type"] == "response.output_text.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect();
    assert_eq!(text, done["output"][0]["content"][0]["text"].as_str().unwrap());

    // A dropped client resumes from where it got to.
    let resume = events[2]["sequence_number"].as_i64().unwrap();
    let resp = g.client.get(format!("{url}&starting_after={resume}")).bearer_auth(&key).send().await.unwrap();
    let rest = sse_events(&resp.text().await.unwrap());
    assert_eq!(rest.len(), events.len() - 3);
    assert_eq!(rest[0]["sequence_number"].as_i64().unwrap(), resume + 1);

    // Someone else's response replays no more than it reads.
    let other = g.make_key(json!({"user_id": g.make("/admin/v1/users", json!({"email": "b@b.test"})).await})).await;
    let resp = g.client.get(&url).bearer_auth(&other).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn conversations_compact_on_every_provider() {
    let g = gateway!();
    let key = g.make_key(json!({})).await;
    let compact = |body: Value| g.call(Method::POST, "/v1/responses/compact", &key, Some(body));

    // A provider with no compaction is asked to write a summary, usable as input anywhere.
    let input = json!([{"role": "user", "content": "the code word is heron"}]);
    let (s, out) = compact(json!({"model": "claude", "input": input})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["object"], "response.compaction");
    let item = &out["output"][0];
    assert_eq!((item["type"].as_str(), item["role"].as_str()), (Some("message"), Some("user")));
    assert!(item["content"][0]["text"].as_str().unwrap().contains("Summary"));
    let sent = g.upstream("/v1/messages");
    assert!(sent.to_string().contains("heron"), "the conversation was what it summarised");
    let next = g.turn(&key, json!({"model": "gpt", "input": out["output"].clone(), "store": false})).await;
    assert_eq!(next["status"], "completed", "it goes back in as input, on another provider");

    // A deployment with the real thing does it itself.
    let (s, native) = compact(json!({"model": "gpt", "input": "hello"})).await;
    assert_eq!(s, StatusCode::OK, "{native}");
    assert_eq!(native["output"][0]["type"], "compaction");
    assert_eq!(g.upstream("/v1/responses/compact")["model"], "mock-gpt");

    // A stored conversation is compacted whole, wherever it started.
    let first = g.turn(&key, json!({"model": "gpt", "input": "the code word is marigold"})).await;
    let (s, out) =
        compact(json!({"model": "claude", "previous_response_id": first["id"], "input": "and keep going"})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let sent = g.upstream("/v1/messages").to_string();
    assert!(sent.contains("marigold") && sent.contains("keep going"), "{sent}");
    let (s, native) = compact(json!({"model": "gpt", "previous_response_id": first["id"]})).await;
    assert_eq!(s, StatusCode::OK, "{native}");
    let sent = g.upstream("/v1/responses/compact");
    assert!(sent.get("previous_response_id").is_none(), "the provider holds nothing it could refer to");
    assert!(sent["input"].to_string().contains("marigold"));

    // The same limits as any request.
    let limited = g.make_key(json!({"models": ["gpt"]})).await;
    let (s, _) =
        g.call(Method::POST, "/v1/responses/compact", &limited, Some(json!({"model": "claude", "input": "x"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = compact(json!({"model": "claude"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = compact(json!({"model": "gpt", "previous_response_id": "resp_nope"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let other = g.make_key(json!({"user_id": g.make("/admin/v1/users", json!({"email": "c@c.test"})).await})).await;
    let (s, _) = g
        .call(
            Method::POST,
            "/v1/responses/compact",
            &other,
            Some(json!({"model": "gpt", "previous_response_id": first["id"]})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "someone else's conversation");
}

#[tokio::test]
async fn compaction_without_storage_works_from_input_alone() {
    let g = gateway!("");
    let key = g.make_key(json!({})).await;
    let body = json!({"model": "claude", "input": "hello"});
    let (s, out) = g.call(Method::POST, "/v1/responses/compact", &key, Some(body)).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let chain = json!({"model": "claude", "previous_response_id": "resp_1"});
    let (s, v) = g.call(Method::POST, "/v1/responses/compact", &key, Some(chain)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let native = json!({"model": "gpt", "previous_response_id": "resp_1"});
    let (s, v) = g.call(Method::POST, "/v1/responses/compact", &key, Some(native)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.upstream("/v1/responses/compact")["previous_response_id"], "resp_1", "the provider holds it");
}

mod websocket {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };

    use super::*;

    type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    #[allow(clippy::result_large_err)]
    async fn connect(g: &Gw, key: Option<&str>) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
        let url = g.base.replace("http://", "ws://") + "/v1/responses";
        let mut request = url.into_client_request().unwrap();
        if let Some(key) = key {
            request.headers_mut().insert("authorization", format!("Bearer {key}").parse().unwrap());
        }
        connect_async(request).await.map(|(socket, _)| socket)
    }

    async fn send(socket: &mut Socket, body: Value) {
        socket.send(Message::Text(body.to_string().into())).await.unwrap();
    }

    async fn next(socket: &mut Socket) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
                .await
                .expect("an event in time")
                .expect("an open socket")
                .unwrap();
            if let Message::Text(text) = message {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }

    /// Everything up to the event that ends a response.
    async fn until_done(socket: &mut Socket) -> Vec<Value> {
        let mut events = vec![];
        loop {
            let event = next(socket).await;
            let kind = event["type"].as_str().unwrap_or_default().to_string();
            events.push(event);
            if matches!(kind.as_str(), "response.completed" | "response.failed" | "response.incomplete" | "error") {
                return events;
            }
        }
    }

    #[tokio::test]
    async fn events_arrive_as_they_would_on_a_stream() {
        let g = gateway!();
        let key = g.make_key(json!({})).await;
        let mut socket = connect(&g, Some(&key)).await.unwrap();

        // A provider served natively, then one bridged, on one connection; a chain across them.
        send(&mut socket, json!({"type": "response.create", "model": "gpt", "input": "the code word is heron"})).await;
        let first = until_done(&mut socket).await;
        let done = first.last().unwrap();
        assert_eq!(done["type"], "response.completed", "{done}");
        let id = done["response"]["id"].as_str().unwrap().to_string();
        assert!(first.iter().any(|e| e["type"] == "response.output_text.delta"));

        send(
            &mut socket,
            json!({"type": "response.create", "model": "claude", "previous_response_id": id, "input": "and now?"}),
        )
        .await;
        let second = until_done(&mut socket).await;
        assert_eq!(second.last().unwrap()["type"], "response.completed", "{:?}", second.last());
        let sent = g.upstream("/v1/messages").to_string();
        assert!(sent.contains("heron"), "the chain carried over: {sent}");

        // A request-level failure is an event, and the connection carries on.
        send(&mut socket, json!({"type": "response.create", "model": "no-such-model", "input": "x"})).await;
        let error = next(&mut socket).await;
        assert_eq!((error["type"].as_str(), error["status"].as_u64()), (Some("error"), Some(404)), "{error}");
        send(&mut socket, json!({"type": "nonsense"})).await;
        assert_eq!(next(&mut socket).await["type"], "error");
        socket.send(Message::Text("not json".into())).await.unwrap();
        assert_eq!(next(&mut socket).await["type"], "error");
        send(&mut socket, json!({"type": "response.create", "model": "gpt", "input": "still here"})).await;
        assert_eq!(until_done(&mut socket).await.last().unwrap()["type"], "response.completed");
    }

    #[tokio::test]
    async fn it_answers_to_the_same_rules_as_http() {
        let g = gateway!();
        assert!(connect(&g, None).await.is_err(), "no credential, no connection");
        assert!(connect(&g, Some("sk-lv-wrong")).await.is_err());

        let made = {
            let (s, v) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["gpt"]}))).await;
            assert_eq!(s, StatusCode::CREATED);
            v
        };
        let key = made["key"].as_str().unwrap();
        let mut socket = connect(&g, Some(key)).await.unwrap();
        send(&mut socket, json!({"type": "response.create", "model": "claude", "input": "x"})).await;
        let refused = next(&mut socket).await;
        assert_eq!((refused["type"].as_str(), refused["status"].as_u64()), (Some("error"), Some(403)), "{refused}");
        send(&mut socket, json!({"type": "response.create", "model": "gpt", "input": "x"})).await;
        assert_eq!(until_done(&mut socket).await.last().unwrap()["type"], "response.completed");

        // Blocking the key stops an open connection at its next message.
        let path = format!("/admin/v1/keys/{}:block", made["id"].as_str().unwrap());
        assert_eq!(g.call(Method::POST, &path, MASTER, None).await.0, StatusCode::OK);
        send(&mut socket, json!({"type": "response.create", "model": "gpt", "input": "x"})).await;
        let stopped = next(&mut socket).await;
        assert_eq!((stopped["type"].as_str(), stopped["status"].as_u64()), (Some("error"), Some(401)), "{stopped}");
        let closed = tokio::time::timeout(Duration::from_secs(5), socket.next()).await.unwrap();
        assert!(matches!(closed, Some(Ok(Message::Close(_))) | None), "{closed:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Background responses
// ---------------------------------------------------------------------------------------------

fn with_usage() -> String {
    let wal = std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()));
    format!("responses: {{store: true}}\nusage: {{flush_ms: 10, wal_dir: \"{}\"}}", wal.display())
}

/// Polls a response until its status is one of `wanted`.
async fn until_status(g: &Gw, key: &str, rid: &str, wanted: &[&str]) -> Value {
    for _ in 0..200 {
        let (s, v) = g.call(Method::GET, &format!("/v1/responses/{rid}"), key, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        if wanted.contains(&v["status"].as_str().unwrap_or_default()) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{rid} never reached {wanted:?}");
}

#[tokio::test]
async fn background_responses_answer_at_once_and_finish_later_counted_once() {
    let g = gateway!(&with_usage());
    let key = g.make_key(json!({})).await;
    let queued = g.turn(&key, json!({"model": "gpt", "input": "hello there", "background": true})).await;
    assert_eq!(queued["status"], "queued", "{queued}");
    assert_eq!(queued["background"], true);
    let rid = id(&queued);
    assert!(rid.starts_with("resp_"));
    let done = until_status(&g, &key, &rid, &["completed", "failed"]).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(text_of(&done).contains("hello there"), "{done}");
    assert_eq!(done["id"], rid.as_str(), "our id, not the provider's");
    assert_eq!(
        g.upstream(OPENAI_PATH).get("background"),
        None,
        "the provider is not asked to run it in the background"
    );
    // One request on the record, with the run's usage; the queued answer is not recorded.
    let mut logged = Value::Null;
    for _ in 0..200 {
        let (_, v) = g.call(Method::GET, "/admin/v1/requests", MASTER, None).await;
        if v["data"].as_array().is_some_and(|d| !d.is_empty()) {
            logged = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, logged_again) = g.call(Method::GET, "/admin/v1/requests", MASTER, None).await;
    let rows = logged_again["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{logged}");
    assert_eq!(rows[0]["call_type"], "responses");
    assert!(rows[0]["prompt_tokens"].as_i64().unwrap() > 0, "{}", rows[0]);
    // It continues like any other.
    let next = g.turn(&key, json!({"model": "gpt", "input": "and more", "previous_response_id": rid})).await;
    assert_eq!(next["previous_response_id"], rid.as_str());
    // What cannot run in the background says so.
    let (s, v) = g.respond(&key, json!({"model": "gpt", "input": "x", "background": true, "stream": true})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = g.respond(&key, json!({"model": "gpt", "input": "x", "background": true, "store": false})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

#[tokio::test]
async fn a_background_response_can_be_cancelled_and_then_cannot_be_continued() {
    let g = gateway!();
    let key = g.make_key(json!({})).await;
    let queued = g.turn(&key, json!({"model": "slow", "input": "take your time", "background": true})).await;
    let rid = id(&queued);
    until_status(&g, &key, &rid, &["in_progress"]).await;
    // Continuing one that has not finished is refused.
    let (s, v) = g.respond(&key, json!({"model": "gpt", "input": "next", "previous_response_id": rid})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("has not finished yet"), "{v}");
    let (s, cancelled) = g.call(Method::POST, &format!("/v1/responses/{rid}/cancel"), &key, None).await;
    assert_eq!(s, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    // Well past when the model would have answered, it is still cancelled.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let (_, after) = g.call(Method::GET, &format!("/v1/responses/{rid}"), &key, None).await;
    assert_eq!(after["status"], "cancelled", "{after}");
    let (s, v) = g.respond(&key, json!({"model": "gpt", "input": "next", "previous_response_id": rid})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("was cancelled"), "{v}");
    // Cancelling it again returns it as it is; a response made in the foreground cannot be.
    let (s, again) = g.call(Method::POST, &format!("/v1/responses/{rid}/cancel"), &key, None).await;
    assert_eq!((s, again["status"].as_str()), (StatusCode::OK, Some("cancelled")));
    let fg = g.turn(&key, json!({"model": "gpt", "input": "now"})).await;
    let (s, v) = g.call(Method::POST, &format!("/v1/responses/{}/cancel", id(&fg)), &key, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // Someone else's is not theirs to cancel.
    let other = g.make_key(json!({})).await;
    let queued = g.turn(&key, json!({"model": "slow", "input": "mine", "background": true})).await;
    let (s, _) = g.call(Method::POST, &format!("/v1/responses/{}/cancel", id(&queued)), &other, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_background_response_whose_instance_stopped_is_marked_failed() {
    let g = gateway!();
    let key = g.make_key(json!({})).await;
    let queued = g.turn(&key, json!({"model": "gpt", "input": "hi", "background": true})).await;
    until_status(&g, &key, &id(&queued), &["completed"]).await;
    // As an instance that stopped mid-run would leave it.
    g.as_system(
        "INSERT INTO stored_responses (id, model, status, input, response, expires_at, background, lease_until) \
         VALUES ('resp_orphan', 'gpt', 'in_progress', '[]', '{\"id\": \"resp_orphan\", \"status\": \"in_progress\"}', now() + interval '1 day', true, now() - interval '1 minute')",
    )
    .await;
    assert_eq!(g.db.store.reap_background_responses().await.unwrap(), 1, "only the one whose lease ran out");
    let (_, v) = g.call(Method::GET, "/v1/responses/resp_orphan", MASTER, None).await;
    assert_eq!(v["status"], "failed", "{v}");
    assert_eq!(v["error"]["code"], "interrupted");
    assert_eq!(g.db.store.reap_background_responses().await.unwrap(), 0);
}

#[tokio::test]
async fn background_is_refused_where_guardrails_look_at_the_answer() {
    let g = gateway!(
        "responses: {store: true}\nguardrails: [{name: out, kind: builtin, default_on: true, phases: [post_call], builtin: {secrets: {}}}]"
    );
    let key = g.make_key(json!({})).await;
    let (s, v) = g.respond(&key, json!({"model": "gpt", "input": "x", "background": true})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("guardrails that look at the answer"), "{v}");
    assert_eq!(g.stored_count().await, 0);
}
