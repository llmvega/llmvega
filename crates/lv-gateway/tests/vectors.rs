//! Vector stores and retrieval from the outside: files added to a store are cut, embedded through
//! the gateway and searched; stores belong to whoever made them; a retrieval query gives the model
//! what was found. The mock's `words` embedding model puts texts that share words near each other.
//! Tests need a database with pgvector and are skipped when `LV_TEST_DATABASE_URL` is unset.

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
vector_stores: {{embedding_model: embed}}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
  - name: embed
    deployments:
      - {{id: embed-1, provider: openai, model: mock-words, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001"}}}}
  - name: other-embed
    deployments:
      - {{id: embed-2, provider: openai, model: mock-words-2, api_base: "{oa}", api_key: mock-key}}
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

    async fn ok(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> Value {
        let (s, v) = self.send(method, path, key, body).await;
        assert!(s.is_success(), "{path}: {s} {v}");
        v
    }

    async fn key(&self, body: Value) -> String {
        self.ok(Method::POST, "/admin/v1/keys", MASTER, Some(body)).await["key"].as_str().unwrap().to_string()
    }

    async fn upload(&self, key: &str, name: &str, data: &[u8]) -> String {
        let form = multipart::Form::new()
            .text("purpose", "assistants")
            .part("file", multipart::Part::bytes(data.to_vec()).file_name(name.to_string()));
        let response =
            self.client.post(format!("{}/v1/files", self.base)).bearer_auth(key).multipart(form).send().await.unwrap();
        assert!(response.status().is_success());
        response.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string()
    }

    /// Waits for a file in a store to stop being in progress, and answers it.
    async fn settled(&self, key: &str, store: &str, file: &str) -> Value {
        for _ in 0..200 {
            let v = self.ok(Method::GET, &format!("/v1/vector_stores/{store}/files/{file}"), key, None).await;
            if v["status"] != "in_progress" {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{file} never settled");
    }

    async fn search(&self, key: &str, store: &str, body: Value) -> Vec<Value> {
        let v = self.ok(Method::POST, &format!("/v1/vector_stores/{store}/search"), key, Some(body)).await;
        v["data"].as_array().unwrap().clone()
    }
}

fn names(hits: &[Value]) -> Vec<&str> {
    hits.iter().map(|h| h["filename"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn files_added_to_a_store_are_embedded_and_found_by_what_they_say() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let key = g.key(json!({})).await;

    let refunds = g.upload(&key, "refunds.md", b"Refunds are paid within fourteen days of a returned order.").await;
    let shipping = g.upload(&key, "shipping.txt", b"Shipping takes three days by courier to most addresses.").await;
    let image = g.upload(&key, "photo.png", &[0x89, 0x50, 0x4e, 0x47, 0xff, 0xfe, 0x00]).await;

    let vs = g
        .ok(
            Method::POST,
            "/v1/vector_stores",
            &key,
            Some(json!({"name": "support", "metadata": {"team": "care"}, "expires_after": {"anchor": "last_active_at", "days": 7}})),
        )
        .await;
    let store = vs["id"].as_str().unwrap().to_string();
    assert_eq!((vs["object"].as_str(), vs["embedding_model"].as_str()), (Some("vector_store"), Some("embed")));
    assert!(vs["expires_at"].is_i64());

    let embeds_before = g.mock.state.requests().iter().filter(|r| r.path == "/v1/embeddings").count();
    for (file, attrs) in
        [(&refunds, json!({"topic": "money", "year": 2024})), (&shipping, json!({"topic": "delivery", "year": 2021}))]
    {
        let added = g
            .ok(
                Method::POST,
                &format!("/v1/vector_stores/{store}/files"),
                &key,
                Some(json!({"file_id": file, "attributes": attrs})),
            )
            .await;
        assert_eq!(added["object"], "vector_store.file");
        let settled = g.settled(&key, &store, file).await;
        assert_eq!(settled["status"], "completed", "{settled}");
        assert!(settled["usage_bytes"].as_i64().unwrap() > 0);
    }
    // Text that is not UTF-8 is refused, and said why.
    g.ok(Method::POST, &format!("/v1/vector_stores/{store}/files"), &key, Some(json!({"file_id": image}))).await;
    let failed = g.settled(&key, &store, &image).await;
    assert_eq!(
        (failed["status"].as_str(), failed["last_error"]["code"].as_str()),
        (Some("failed"), Some("unsupported_file"))
    );
    // The chunks were embedded by the store's model, through the gateway.
    let embeds = g.mock.state.requests().into_iter().filter(|r| r.path == "/v1/embeddings").collect::<Vec<_>>();
    assert!(embeds.len() >= embeds_before + 2);
    assert_eq!(embeds.last().unwrap().body["model"], "mock-words");

    let vs = g.ok(Method::GET, &format!("/v1/vector_stores/{store}"), &key, None).await;
    assert_eq!(vs["file_counts"], json!({"in_progress": 0, "completed": 2, "failed": 1, "cancelled": 0, "total": 3}));

    // Found by what they say.
    let hits = g.search(&key, &store, json!({"query": "when are refunds paid for a returned order"})).await;
    assert_eq!(names(&hits)[0], "refunds.md");
    assert!(hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap());
    assert_eq!(hits[0]["content"][0]["text"], "Refunds are paid within fourteen days of a returned order.");
    assert_eq!(hits[0]["attributes"]["topic"], "money");
    let hits = g.search(&key, &store, json!({"query": "courier shipping days", "max_num_results": 1})).await;
    assert_eq!(names(&hits), vec!["shipping.txt"]);
    // Filters on attributes, and a score threshold.
    let hits = g
        .search(
            &key,
            &store,
            json!({"query": "refunds", "filters": {"type": "eq", "key": "topic", "value": "delivery"}}),
        )
        .await;
    assert_eq!(names(&hits), vec!["shipping.txt"]);
    let hits = g
        .search(
            &key,
            &store,
            json!({"query": "refunds", "filters": {"type": "or", "filters": [
                {"type": "gte", "key": "year", "value": 2023}, {"type": "eq", "key": "topic", "value": "nothing"}]}}),
        )
        .await;
    assert_eq!(names(&hits), vec!["refunds.md"]);
    let hits = g
        .search(&key, &store, json!({"query": "refunds returned order", "ranking_options": {"score_threshold": 0.5}}))
        .await;
    assert_eq!(names(&hits), vec!["refunds.md"]);
    for bad in [
        json!({}),
        json!({"query": "x", "max_num_results": 99}),
        json!({"query": "x", "filters": {"type": "gt", "key": "a", "value": "b"}}),
    ] {
        let (s, _) = g.send(Method::POST, &format!("/v1/vector_stores/{store}/search"), &key, Some(bad)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    // Its chunks can be read; files listed, filtered by status; one removed is no longer found.
    let content = g.ok(Method::GET, &format!("/v1/vector_stores/{store}/files/{shipping}/content"), &key, None).await;
    assert_eq!(content["content"][0]["text"], "Shipping takes three days by courier to most addresses.");
    let listed = g.ok(Method::GET, &format!("/v1/vector_stores/{store}/files?filter=completed"), &key, None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 2);
    let gone = g.ok(Method::DELETE, &format!("/v1/vector_stores/{store}/files/{shipping}"), &key, None).await;
    assert_eq!(gone["deleted"], true);
    let hits = g.search(&key, &store, json!({"query": "courier shipping days"})).await;
    assert_eq!(names(&hits), vec!["refunds.md"]);

    // What embedding cost is recorded against the key, as embedding.
    let today = chrono::Utc::now().date_naive().to_string();
    let mut spent = 0.0;
    for _ in 0..100 {
        let usage = g
            .ok(
                Method::POST,
                "/admin/v1/usage:query",
                MASTER,
                Some(json!({"from": today, "to": today, "group_by": ["call_type"], "metrics": ["spend"]})),
            )
            .await;
        let row = usage["data"].as_array().unwrap().iter().find(|r| r["call_type"] == "embedding").cloned();
        spent = row
            .map(|r| r["spend"].as_str().map_or_else(|| r["spend"].as_f64().unwrap_or(0.0), |s| s.parse().unwrap()))
            .unwrap_or(0.0);
        if spent > 0.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(spent > 0.0, "embedding was charged");

    // Renamed, then deleted.
    let renamed = g.ok(Method::POST, &format!("/v1/vector_stores/{store}"), &key, Some(json!({"name": "help"}))).await;
    assert_eq!(renamed["name"], "help");
    let deleted = g.ok(Method::DELETE, &format!("/v1/vector_stores/{store}"), &key, None).await;
    assert_eq!(deleted["deleted"], true);
    let (s, _) = g.send(Method::GET, &format!("/v1/vector_stores/{store}"), &key, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_store_is_its_owners_and_follows_the_keys_model_access() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let ours = g.key(json!({})).await;
    let theirs = g.key(json!({})).await;
    let no_embedding = g.key(json!({"models": ["gpt"]})).await;

    let file = g.upload(&ours, "a.txt", b"apples and pears").await;
    let store = g.ok(Method::POST, "/v1/vector_stores", &ours, Some(json!({"file_ids": [file]}))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    g.settled(&ours, &store, &file).await;

    // Another key sees nothing of it, and cannot add its own file to it or ours to its own.
    for (method, path) in [
        (Method::GET, format!("/v1/vector_stores/{store}")),
        (Method::POST, format!("/v1/vector_stores/{store}/search")),
        (Method::GET, format!("/v1/vector_stores/{store}/files")),
        (Method::DELETE, format!("/v1/vector_stores/{store}")),
    ] {
        let (s, _) = g.send(method.clone(), &path, &theirs, Some(json!({"query": "apples"}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let listed = g.ok(Method::GET, "/v1/vector_stores", &theirs, None).await;
    assert!(listed["data"].as_array().unwrap().is_empty());
    let theirs_store =
        g.ok(Method::POST, "/v1/vector_stores", &theirs, Some(json!({}))).await["id"].as_str().unwrap().to_string();
    let (s, _) = g
        .send(Method::POST, &format!("/v1/vector_stores/{theirs_store}/files"), &theirs, Some(json!({"file_id": file})))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "another key's file");

    // A key that may not use the embedding model can make neither a store nor a search with it.
    let (s, v) = g.send(Method::POST, "/v1/vector_stores", &no_embedding, Some(json!({}))).await;
    assert!(s == StatusCode::FORBIDDEN || s == StatusCode::BAD_REQUEST || s == StatusCode::NOT_FOUND, "{s} {v}");

    // Stores searched together share an embedding model.
    let other =
        g.ok(Method::POST, "/v1/vector_stores", &ours, Some(json!({"embedding_model": "other-embed"}))).await["id"]
            .as_str()
            .unwrap()
            .to_string();
    let (s, v) = g
        .send(
            Method::POST,
            "/v1/rag/query",
            &ours,
            Some(json!({"model": "gpt", "messages": [{"role": "user", "content": "apples"}], "retrieval_config": {"vector_store_ids": [store, other]}})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, _) = g
        .send(
            Method::POST,
            "/v1/vector_stores",
            &ours,
            Some(json!({"chunking_strategy": {"type": "static", "static": {"max_chunk_size_tokens": 10}}})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_retrieval_query_gives_the_model_what_the_stores_hold() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let key = g.key(json!({})).await;

    // Text ingested straight into a new store, and waited for.
    let first = g
        .ok(
            Method::POST,
            "/v1/rag/ingest",
            &key,
            Some(json!({"text": "The office cat is called Biscuit and sleeps on the printer.", "filename": "cat.txt", "vector_store_name": "office"})),
        )
        .await;
    assert_eq!((first["status"].as_str(), first["chunks"].as_i64()), (Some("completed"), Some(1)), "{first}");
    let store = first["vector_store_id"].as_str().unwrap().to_string();
    let second = g
        .ok(
            Method::POST,
            "/v1/rag/ingest",
            &key,
            Some(json!({"text": "Parking is free on weekends behind the building.", "filename": "parking.txt", "vector_store_id": store})),
        )
        .await;
    assert_eq!(second["vector_store_id"], store.as_str());

    let before = g.mock.state.request_count();
    let (s, h, answer) = g
        .send_full(
            Method::POST,
            "/v1/rag/query",
            &key,
            Some(json!({
                "model": "gpt",
                "messages": [{"role": "system", "content": "Be brief."}, {"role": "user", "content": "What is the office cat called?"}],
                "retrieval_config": {"vector_store_ids": [store], "top_k": 1},
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{answer}");
    assert_eq!(h["x-llmvega-retrieved"], "1");
    assert_eq!(answer["search_results"][0]["filename"], "cat.txt");
    let chat = g.mock.state.requests()[before..].iter().find(|r| r.path.contains("chat")).unwrap().body.clone();
    // The passages follow the request's own system message (the provider gets them as one).
    let messages = chat["messages"].as_array().unwrap();
    let system: String =
        messages.iter().filter(|m| m["role"] == "system").map(|m| m["content"].as_str().unwrap().to_string()).collect();
    assert!(system.starts_with("Be brief."), "{system}");
    assert!(system.contains("Biscuit") && system.contains("(cat.txt)") && !system.contains("Parking"), "{system}");
    assert_eq!(messages.last().unwrap()["content"], "What is the office cat called?");
    assert!(chat.get("retrieval_config").is_none());

    // Without a user message, or stores, there is nothing to search with.
    let (s, _) = g
        .send(
            Method::POST,
            "/v1/rag/query",
            &key,
            Some(json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = g
        .send(
            Method::POST,
            "/v1/rag/query",
            &key,
            Some(json!({"model": "gpt", "messages": [{"role": "system", "content": "x"}], "retrieval_config": {"vector_store_ids": [store]}})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// A user with a role at a scope, and an admin key of theirs that, like a dashboard session, may
/// not call models itself, and is not allowed the stores' embedding model either.
async fn admin_of(g: &Gw, role: &str, scope: (&str, &str), org: &str) -> String {
    let email = format!("{}@vectors.test", Uuid::new_v4().simple());
    let user = g.ok(Method::POST, "/admin/v1/users", MASTER, Some(json!({"email": email}))).await;
    let uid = user["id"].as_str().unwrap();
    g.ok(Method::POST, &format!("/admin/v1/organizations/{org}/members"), MASTER, Some(json!({"user_id": uid}))).await;
    g.ok(
        Method::POST,
        "/admin/v1/role_bindings",
        MASTER,
        Some(json!({"user_id": uid, "role": role, "scope_type": scope.0, "scope_id": scope.1})),
    )
    .await;
    g.key(json!({"user_id": uid, "scopes": ["admin"], "models": ["gpt"]})).await
}

#[tokio::test]
async fn administrators_see_search_rename_and_delete_the_stores_made_within_their_scope() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let mut stores = Vec::new();
    let mut teams = Vec::new();
    let mut orgs = Vec::new();
    for (name, text) in [("Acme", "apples and pears grow here"), ("Other", "the other company's plans")] {
        let org = g.ok(Method::POST, "/admin/v1/organizations", MASTER, Some(json!({"name": name}))).await;
        let org = org["id"].as_str().unwrap().to_string();
        let team =
            g.ok(Method::POST, "/admin/v1/teams", MASTER, Some(json!({"name": name, "organization_id": org}))).await;
        let team = team["id"].as_str().unwrap().to_string();
        let key = g.key(json!({"team_id": team})).await;
        let file = g.upload(&key, &format!("{name}.txt"), text.as_bytes()).await;
        let store =
            g.ok(Method::POST, "/v1/vector_stores", &key, Some(json!({"name": name, "file_ids": [file]}))).await;
        let store = store["id"].as_str().unwrap().to_string();
        g.settled(&key, &store, &file).await;
        stores.push(store);
        teams.push(team);
        orgs.push(org);
    }
    let (ours, theirs) = (&stores[0], &stores[1]);
    let admin = admin_of(&g, "admin", ("organization", &orgs[0]), &orgs[0]).await;
    let viewer = admin_of(&g, "viewer", ("organization", &orgs[0]), &orgs[0]).await;

    // An organization's administrators and viewers see its teams' stores, and only those.
    for who in [&admin, &viewer] {
        let listed = g.ok(Method::GET, "/admin/v1/vector_stores", who, None).await;
        let ids: Vec<&str> = listed["data"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![ours.as_str()], "{listed}");
        assert_eq!(listed["data"][0]["team_id"], teams[0].as_str());
        assert_eq!(listed["data"][0]["files_completed"], 1);
        let (s, _) = g.send(Method::GET, &format!("/admin/v1/vector_stores/{theirs}"), who, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }
    let files = g.ok(Method::GET, &format!("/admin/v1/vector_stores/{ours}/files"), &viewer, None).await;
    assert_eq!((files["data"][0]["status"].as_str(), &files["has_more"]), (Some("completed"), &json!(false)));
    let (s, v) = g.send(Method::GET, &format!("/admin/v1/vector_stores/{ours}/files?status=done"), &viewer, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // Instance administrators see every store, narrowed to one owner when they ask.
    let all = g.ok(Method::GET, "/admin/v1/vector_stores", MASTER, None).await;
    assert_eq!(all["data"].as_array().unwrap().len(), 2);
    let one = g.ok(Method::GET, &format!("/admin/v1/vector_stores?team_id={}", teams[1]), MASTER, None).await;
    assert_eq!(one["data"][0]["id"], theirs.as_str());
    let page = g.ok(Method::GET, "/admin/v1/vector_stores?limit=1", MASTER, None).await;
    assert_eq!((page["data"].as_array().unwrap().len(), &page["has_more"]), (1, &json!(true)));
    let cursor = page["next_cursor"].as_str().unwrap();
    let rest = g.ok(Method::GET, &format!("/admin/v1/vector_stores?limit=1&cursor={cursor}"), MASTER, None).await;
    assert_eq!((rest["data"].as_array().unwrap().len(), &rest["has_more"]), (1, &json!(false)));

    // Administrators search, rename and delete; viewers only look.
    let search = json!({"query": "apples"});
    let (s, _) =
        g.send(Method::POST, &format!("/admin/v1/vector_stores/{ours}/search"), &viewer, Some(search.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let found = g.ok(Method::POST, &format!("/admin/v1/vector_stores/{ours}/search"), &admin, Some(search)).await;
    assert_eq!(found["data"][0]["filename"], "Acme.txt", "{found}");
    let renamed =
        g.ok(Method::PATCH, &format!("/admin/v1/vector_stores/{ours}"), &admin, Some(json!({"name": "Fruit"}))).await;
    assert_eq!(renamed["name"], "Fruit");
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/vector_stores/{ours}"), &viewer, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/vector_stores/{theirs}"), &admin, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/vector_stores/{ours}"), &admin, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let left = g.ok(Method::GET, "/admin/v1/vector_stores", MASTER, None).await;
    assert_eq!(left["data"].as_array().unwrap().len(), 1);
}
