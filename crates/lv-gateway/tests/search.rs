//! Web search and OCR from the outside: `/v1/search` reaches each search service in its own terms
//! for those granted the tool, and is charged per query; tools added through the API keep their keys
//! sealed; `/v1/ocr` reads uploaded documents, paid by the page; vector stores read PDFs through it.
//! Tests need a database and are skipped when `LV_TEST_DATABASE_URL` is unset.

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
    /// A gateway whose organizations may reach the mock servers on the loopback address.
    async fn start(url: &str) -> Self {
        Self::start_with(url, "127.0.0.0/8").await
    }

    async fn start_with(url: &str, networks: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let s = format!("http://{}/search", mock.addr);
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
server: {{tenant_networks: [{networks}]}}
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
vector_stores: {{embedding_model: embed, ocr_model: ocr}}
search_tools:
  - {{name: web, provider: perplexity, api_key: mock-key, api_base: "{s}/perplexity", cost_per_query: "0.01"}}
  - {{name: tavily, provider: tavily, api_key: mock-key, api_base: "{s}/tavily", available_to_all: true}}
  - {{name: exa, provider: exa, api_key: mock-key, api_base: "{s}/exa", available_to_all: true}}
  - {{name: brave, provider: brave, api_key: mock-key, api_base: "{s}/brave", available_to_all: true}}
  - {{name: google, provider: google_pse, api_key: mock-key, engine_id: cx-1, api_base: "{s}/google_pse", available_to_all: true}}
  - {{name: serper, provider: serper, api_key: mock-key, api_base: "{s}/serper", available_to_all: true}}
  - {{name: searx, provider: searxng, api_base: "{s}/searxng", available_to_all: true}}
  - {{name: broken, provider: tavily, api_key: wrong-key-123, api_base: "{s}/tavily", available_to_all: true}}
model_groups:
  - name: ocr
    deployments:
      - {{id: ocr-1, provider: mistral, model: mistral-ocr-latest, api_base: "{oa}", api_key: mock-key, prices: {{ocr_cost_per_page: "0.002"}}}}
  - name: embed
    deployments:
      - {{id: embed-1, provider: openai, model: mock-words, api_base: "{oa}", api_key: mock-key}}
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

    async fn upload(&self, key: &str, name: &str, data: &[u8]) -> String {
        let form = multipart::Form::new()
            .text("purpose", "assistants")
            .part("file", multipart::Part::bytes(data.to_vec()).file_name(name.to_string()));
        let response =
            self.client.post(format!("{}/v1/files", self.base)).bearer_auth(key).multipart(form).send().await.unwrap();
        assert!(response.status().is_success());
        response.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string()
    }

    async fn tool_names(&self, key: &str) -> Vec<String> {
        let (s, v) = self.send(Method::GET, "/v1/search/tools", key, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["data"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    /// What has been spent on one kind of call today, once it is recorded.
    /// Waits for the spend on `call_type` to reach `want`, since usage rows are written in batches.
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

fn key_of(v: &Value) -> String {
    v["key"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn searches_reach_each_service_in_its_own_terms_for_those_granted_the_tool() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "research", "organization_id": org})).await);
    let teamed = key_of(&g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await);
    let loner = key_of(&g.make("/admin/v1/keys", MASTER, json!({})).await);

    // `web` is granted to nobody yet: not listed, and not found.
    let open = ["tavily", "exa", "brave", "google", "serper", "searx", "broken"];
    assert_eq!(g.tool_names(&loner).await, open);
    let ask = json!({"search_tool_name": "web", "query": "rust"});
    let (s, v) = g.send(Method::POST, "/v1/search", &teamed, Some(ask.clone())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    // Granted to the team, its keys search with it and pay for each search.
    g.make(
        "/admin/v1/object_permissions",
        MASTER,
        json!({"subject_type": "team", "subject_id": team, "object_type": "search_tool", "object_id": "web"}),
    )
    .await;
    assert!(g.tool_names(&teamed).await.contains(&"web".to_string()));
    assert!(!g.tool_names(&loner).await.contains(&"web".to_string()));
    let (s, headers, v) = g.send_full(Method::POST, "/v1/search", &teamed, Some(ask)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["object"], "search");
    assert_eq!(v["results"].as_array().unwrap().len(), 3);
    assert_eq!(
        v["results"][0],
        json!({"title": "Result 1 for rust", "url": "https://example.com/1", "snippet": "What page 1 says about rust.", "date": "2026-11-01"})
    );
    assert_eq!(headers["x-llmvega-response-cost"], "0.01");
    assert_eq!(
        g.send(Method::POST, "/v1/search/web", &loner, Some(json!({"query": "x"}))).await.0,
        StatusCode::NOT_FOUND
    );

    // Every service answers in the same shape, asked in its own terms.
    for tool in ["tavily", "exa", "brave", "google", "serper", "searx"] {
        let body = json!({"query": "rust", "max_results": 2, "search_domain_filter": ["example.com"], "country": "gb"});
        let (s, v) = g.send(Method::POST, &format!("/v1/search/{tool}"), &loner, Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{tool}: {v}");
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 2, "{tool}: {v}");
        assert_eq!(results[1]["url"], "https://example.com/2", "{tool}");
        assert!(!results[0]["snippet"].as_str().unwrap().contains('<'), "{tool}: markup is taken out");
    }
    let asked = |path: &str| {
        g.mock.state.requests().into_iter().rev().find(|r| r.path == path).map(|r| r.body).unwrap_or_default()
    };
    assert_eq!(asked("/search/tavily")["include_domains"], json!(["example.com"]));
    assert_eq!(asked("/search/exa")["numResults"], 2);
    assert_eq!(asked("/search/brave")["_query"]["q"], "rust site:example.com");
    assert_eq!(asked("/search/google_pse")["_query"]["cx"], "cx-1");
    assert_eq!(asked("/search/serper")["gl"], "gb");

    // What a service says when it fails is passed on, without the tool's key.
    let (s, v) = g.send(Method::POST, "/v1/search/broken", &loner, Some(json!({"query": "rust"}))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert!(!v.to_string().contains("wrong-key-123") && v.to_string().contains("(hidden)"), "{v}");
    let (s, _) = g.send(Method::POST, "/v1/search/tavily", &loner, Some(json!({"query": "fail"}))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);

    // Requests are checked.
    for (body, needle) in [
        (json!({"query": "x"}), "search_tool_name"),
        (json!({"search_tool_name": "tavily"}), "`query` is required"),
        (json!({"search_tool_name": "tavily", "query": "x", "max_results": 50}), "from 1 to 20"),
    ] {
        let (s, v) = g.send(Method::POST, "/v1/search", &loner, Some(body.clone())).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert!(v.to_string().contains(needle), "{body}: {v}");
    }

    // A key that may not call models may not search either.
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "reader@search.test"})).await;
    let admin_only =
        key_of(&g.make("/admin/v1/keys", MASTER, json!({"user_id": id(&user), "scopes": ["admin:read"]})).await);
    assert_eq!(g.send(Method::GET, "/v1/search/tools", &admin_only, None).await.0, StatusCode::FORBIDDEN);

    // Searches are recorded as such, at their price.
    assert!((g.spent_on("search", 0.01).await - 0.01).abs() < 1e-9);
}

#[tokio::test]
async fn search_tools_added_here_keep_their_keys_sealed_and_are_reached_by_grant() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let exa = format!("http://{}/search/exa", g.mock.addr);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Other"})).await);
    let ours = key_of(&g.make("/admin/v1/keys", MASTER, json!({"organization_id": org})).await);
    let theirs = key_of(&g.make("/admin/v1/keys", MASTER, json!({"organization_id": other})).await);

    // Checked before it is stored.
    for (bad, why) in [
        (json!({"name": "x", "provider": "bing", "api_key": "k"}), "provider is one of"),
        (json!({"name": "x", "provider": "exa"}), "needs an api_key"),
        (json!({"name": "web", "provider": "exa", "api_key": "k"}), "configuration file"),
        (json!({"name": "a b", "provider": "exa", "api_key": "k"}), "name"),
        (json!({"name": "x", "provider": "exa", "api_key": "k", "api_base": "http://169.254.169.254"}), "metadata"),
        (json!({"name": "x", "provider": "google_pse", "api_key": "k"}), "engine_id"),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/search_tools", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert!(v.to_string().contains(why), "{bad}: {v}");
    }

    // An organization's own tool, its key sealed; nobody is granted it yet.
    let made = g
        .make(
            "/admin/v1/search_tools",
            MASTER,
            json!({"name": "news", "provider": "exa", "api_key": "mock-key", "api_base": exa, "organization_id": org, "cost_per_query": "0.005"}),
        )
        .await;
    assert_eq!((made["has_api_key"].clone(), made["cost_per_query"].clone()), (json!(true), json!("0.005")));
    assert!(!g.tool_names(&ours).await.contains(&"news".to_string()));

    // Granted to the organization: its keys search with it, another organization's cannot be.
    let (s, v) = g
        .send(
            Method::POST,
            "/admin/v1/object_permissions",
            MASTER,
            Some(json!({"subject_type": "organization", "subject_id": other, "object_type": "search_tool", "object_id": "news"})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let grant = g
        .make(
            "/admin/v1/object_permissions",
            MASTER,
            json!({"subject_type": "organization", "subject_id": org, "object_type": "search_tool", "object_id": "news"}),
        )
        .await;
    let (s, v) = g.send(Method::POST, "/v1/search/news", &ours, Some(json!({"query": "markets"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["results"][0]["title"], "Result 1 for markets");
    assert_eq!(
        g.send(Method::POST, "/v1/search/news", &theirs, Some(json!({"query": "x"}))).await.0,
        StatusCode::NOT_FOUND
    );

    // A change that leaves the key out keeps it; renaming takes the grant along.
    let path = format!("/admin/v1/search_tools/{}", id(&made));
    let (s, v) = g
        .send(
            Method::PUT,
            &path,
            MASTER,
            Some(json!({"name": "headlines", "provider": "exa", "api_base": exa, "organization_id": org})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["has_api_key"], true);
    let (s, v) = g.send(Method::POST, "/v1/search/headlines", &ours, Some(json!({"query": "y"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Tried by its administrators, unrecorded.
    let (s, v) =
        g.send(Method::POST, "/admin/v1/search_tools/headlines/search", MASTER, Some(json!({"query": "z"}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["results"].as_array().unwrap().len(), 3);

    // The key is never shown or recorded.
    let (_, list) = g.send(Method::GET, "/admin/v1/search_tools", MASTER, None).await;
    let (_, audit) = g.send(Method::GET, "/admin/v1/audit?action=search_tools", MASTER, None).await;
    for shown in [&list, &audit] {
        assert!(!shown.to_string().contains("mock-key"), "{shown}");
        assert!(!shown.to_string().contains("wrong-key-123"), "{shown}");
    }
    let rows = list["data"].as_array().unwrap();
    assert_eq!(rows.len(), 9, "the file's eight, then this one");
    assert_eq!((rows[0]["source"].clone(), rows[8]["name"].clone()), (json!("file"), json!("headlines")));

    // Deleting a tool takes its grants with it.
    assert_eq!(g.send(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/object_permissions/{}", id(&grant)), MASTER, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn documents_are_read_by_the_page_and_pdfs_can_be_added_to_vector_stores() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let key = key_of(&g.make("/admin/v1/keys", MASTER, json!({})).await);

    // An uploaded PDF, named by its file id, is sent to the OCR model as a document.
    let pdf = g.upload(&key, "report.pdf", "Quarterly revenue grew.\u{c}Costs fell sharply.".as_bytes()).await;
    let (s, headers, v) = g
        .send_full(
            Method::POST,
            "/v1/ocr",
            &key,
            Some(json!({"model": "ocr", "document": {"type": "file", "file_id": pdf}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let pages: Vec<&str> = v["pages"].as_array().unwrap().iter().map(|p| p["markdown"].as_str().unwrap()).collect();
    assert_eq!(pages, ["Quarterly revenue grew.", "Costs fell sharply."]);
    assert_eq!(v["model"], "mistral-ocr-latest");
    assert_eq!(headers["x-llmvega-response-cost"], "0.004", "two pages");
    let sent = g.mock.state.requests().into_iter().rev().find(|r| r.path == "/v1/ocr").unwrap();
    assert_eq!(sent.body["document"]["type"], "document_url");

    // An image as a data URL goes as it is; a file of another kind, or another's, is refused.
    let (s, v) = g
        .send(
            Method::POST,
            "/v1/ocr",
            &key,
            Some(json!({"model": "ocr", "document": {"type": "image_url", "image_url": "data:image/png;base64,c2lnbg=="}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["pages"][0]["markdown"], "sign");
    let text = g.upload(&key, "notes.txt", b"plain").await;
    let (s, v) = g
        .send(
            Method::POST,
            "/v1/ocr",
            &key,
            Some(json!({"model": "ocr", "document": {"type": "file", "file_id": text}})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let stranger = key_of(&g.make("/admin/v1/keys", MASTER, json!({})).await);
    let (s, _) = g
        .send(
            Method::POST,
            "/v1/ocr",
            &stranger,
            Some(json!({"model": "ocr", "document": {"type": "file", "file_id": pdf}})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = g.send(Method::POST, "/v1/ocr", &key, Some(json!({"model": "ocr"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // A PDF added to a vector store is read through the OCR model, then cut and embedded.
    let store = g.make("/v1/vector_stores", &key, json!({"name": "reports"})).await;
    let added = g.make(&format!("/v1/vector_stores/{}/files", id(&store)), &key, json!({"file_id": pdf})).await;
    let mut file = added;
    for _ in 0..200 {
        if file["status"] != "in_progress" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        file = g.send(Method::GET, &format!("/v1/vector_stores/{}/files/{pdf}", id(&store)), &key, None).await.1;
    }
    assert_eq!(file["status"], "completed", "{file}");
    let (_, found) = g
        .send(
            Method::POST,
            &format!("/v1/vector_stores/{}/search", id(&store)),
            &key,
            Some(json!({"query": "costs fell"})),
        )
        .await;
    let content = found["data"][0]["content"][0]["text"].as_str().unwrap_or_default().to_string();
    assert!(content.contains("Costs fell sharply."), "{found}");

    // Reading is recorded as such, by the page.
    assert!((g.spent_on("ocr", 0.01).await - 0.01).abs() < 1e-9, "two documents of two pages and an image of one");
}

#[tokio::test]
async fn an_organizations_search_tool_must_be_on_the_public_internet_unless_its_network_is_allowed() {
    let db = database!();
    let g = Gw::start_with(&db.url, "").await;
    let exa = format!("http://{}/search/exa", g.mock.addr);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    for api_base in [exa.as_str(), "http://127.0.0.1:8080/", "http://searx.internal/", "http://[fd00::1]/"] {
        let body =
            json!({"name": "inside", "provider": "exa", "api_key": "k", "api_base": api_base, "organization_id": org});
        let (s, v) = g.send(Method::POST, "/admin/v1/search_tools", MASTER, Some(body)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{api_base}: {v}");
        assert!(v.to_string().contains("public internet"), "{api_base}: {v}");
    }
    // The instance's own tools may be on its network.
    g.make(
        "/admin/v1/search_tools",
        MASTER,
        json!({"name": "inside", "provider": "exa", "api_key": "k", "api_base": exa}),
    )
    .await;
}
