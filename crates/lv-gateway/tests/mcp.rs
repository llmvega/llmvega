//! The MCP gateway from the outside: tools from MCP servers (the mock provider's, at `/mcp`) offered
//! to those granted them, over MCP itself and over plain JSON, with each server's credentials added
//! by the gateway and never shown; servers added and granted through the management API by those
//! allowed to. Tests needing a database are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::{StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig},
};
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
        Self::start_full(url, networks, "").await
    }

    /// With `extra` added to the configuration file.
    async fn start_full(url: &str, networks: &str, extra: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let oa = mock.openai_base();
        let mcp = format!("http://{}/mcp", mock.addr);
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
server: {{tenant_networks: [{networks}]}}
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
model_groups:
  - name: gpt
    deployments:
      - {{id: gpt-1, provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
mcp_servers:
  - name: files
    url: "{mcp}"
    description: The file's own server
    headers: {{authorization: "Bearer file-token"}}
    allowed_tools: [echo, add, whoami, fail, slow]
    timeout_ms: 400
    cost_per_call: "0.002"
    tool_costs: {{add: "0.01"}}
  - name: gone
    url: "http://127.0.0.1:9/mcp"
    available_to_all: true
{extra}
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
        let mut request = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.send(Method::POST, path, key, Some(body)).await;
        assert!(s.is_success(), "{path}: {s} {v}");
        v
    }

    /// Tool names this key is offered over plain JSON.
    async fn tool_names(&self, key: &str) -> Vec<String> {
        let (s, v) = self.send(Method::GET, "/mcp-rest/tools/list", key, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let mut names: Vec<String> =
            v["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        names
    }

    async fn call(&self, key: &str, name: &str, arguments: Value) -> (StatusCode, Value) {
        self.send(Method::POST, "/mcp-rest/tools/call", key, Some(json!({"name": name, "arguments": arguments}))).await
    }

    /// A user with a role at a scope, and an admin key of theirs.
    async fn admin_of(&self, role: &str, scope: (&str, Option<&str>), orgs: &[&str]) -> String {
        let email = format!("{}@mcp.test", Uuid::new_v4().simple());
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
        let key = self.make("/admin/v1/keys", MASTER, json!({"user_id": uid, "scopes": ["admin", "inference"]})).await;
        key["key"].as_str().unwrap().to_string()
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn text_of(result: &Value) -> String {
    result["content"][0]["text"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn tools_are_offered_to_those_granted_them_with_the_servers_credentials_added_by_the_gateway() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "research", "organization_id": org})).await);
    let teamed = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await["key"].as_str().unwrap().to_string();
    let loner = g.make("/admin/v1/keys", MASTER, json!({})).await["key"].as_str().unwrap().to_string();

    // Nothing is granted yet; the server that cannot be reached, though open to all, offers nothing.
    assert!(g.tool_names(&teamed).await.is_empty());
    let (s, v) = g.call(&teamed, "files__echo", json!({"text": "hi"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");

    // The team is granted two of the server's tools; its keys see them, others do not.
    g.make(
        "/admin/v1/object_permissions",
        MASTER,
        json!({"subject_type": "team", "subject_id": team, "object_type": "mcp_server", "object_id": "files", "tools": ["echo", "whoami"]}),
    )
    .await;
    assert_eq!(g.tool_names(&teamed).await, vec!["files__echo", "files__whoami"]);
    assert!(g.tool_names(&loner).await.is_empty());

    let (s, v) = g.call(&teamed, "files__echo", json!({"text": "hello there"})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(text_of(&v), "hello there");
    assert_eq!(g.call(&teamed, "files__add", json!({"a": 1, "b": 2})).await.0, StatusCode::NOT_FOUND, "not granted");
    assert_eq!(g.call(&loner, "files__echo", json!({"text": "x"})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(&teamed, "echo", json!({})).await.0, StatusCode::NOT_FOUND, "unprefixed names are not known");

    // The server is sent its own credentials, which the caller never held.
    let (_, v) = g.call(&teamed, "files__whoami", json!({})).await;
    let seen: Value = serde_json::from_str(&text_of(&v)).unwrap();
    assert_eq!(seen["authorization"], "Bearer file-token");

    // Over MCP itself: every server's tools at /mcp, prefixed; one server's at /mcp/{server}.
    let connect = |path: &str| {
        let mut config = StreamableHttpClientTransportConfig::with_uri(format!("{}{path}", g.base));
        config.auth_header = Some(teamed.clone());
        ().serve(StreamableHttpClientTransport::from_config(config))
    };
    let client = connect("/mcp").await.expect("connects to the gateway over MCP");
    let mut names: Vec<String> =
        client.peer().list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(names, vec!["files__echo", "files__whoami"]);
    let mut call = CallToolRequestParams::new("files__echo");
    call.arguments = json!({"text": "over mcp"}).as_object().cloned();
    let result = client.peer().call_tool_once(call).await.unwrap();
    let rmcp::model::CallToolResponse::Complete(result) = result else { panic!("not complete") };
    assert_eq!(serde_json::to_value(&result).unwrap()["content"][0]["text"], "over mcp");
    client.cancel().await.ok();

    let one = connect("/mcp/files").await.unwrap();
    let names: Vec<String> =
        one.peer().list_all_tools().await.unwrap().into_iter().map(|t| t.name.to_string()).collect();
    assert!(names.contains(&"echo".to_string()) && names.len() == 2, "{names:?}");
    one.cancel().await.ok();
    // A server the key may not use is not found, whether or not it exists.
    let (s, _) = g.send(Method::GET, "/mcp-rest/tools/list", &loner, None).await;
    assert_eq!(s, StatusCode::OK);
    let refused = connect("/mcp/nonexistent").await.unwrap();
    assert!(refused.peer().list_all_tools().await.is_err());
    refused.cancel().await.ok();

    // A key that may not call models may not call tools either.
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "reader@mcp.test"})).await;
    let admin_only = g.make("/admin/v1/keys", MASTER, json!({"user_id": id(&user), "scopes": ["admin:read"]})).await;
    let (s, _) = g.send(Method::GET, "/mcp-rest/tools/list", admin_only["key"].as_str().unwrap(), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn servers_added_here_keep_their_headers_sealed_and_are_reached_by_grant_or_by_everyone() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let mcp = format!("http://{}/mcp", g.mock.addr);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Other"})).await);
    let ours =
        g.make("/admin/v1/keys", MASTER, json!({"organization_id": org})).await["key"].as_str().unwrap().to_string();
    let theirs =
        g.make("/admin/v1/keys", MASTER, json!({"organization_id": other})).await["key"].as_str().unwrap().to_string();

    // Checked before it is stored.
    for (bad, why) in [
        (json!({"name": "a__b", "url": mcp}), "name"),
        (json!({"name": "files", "url": mcp}), "configuration file"),
        (json!({"name": "x", "url": "ftp://h/mcp"}), "url"),
        (json!({"name": "x", "url": "http://169.254.169.254/mcp"}), "metadata"),
        (json!({"name": "x", "url": mcp, "headers": {"host": "evil"}}), "set by the gateway"),
        (json!({"name": "x", "url": mcp, "timeout_ms": 0}), "timeout_ms"),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/mcp_servers", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert!(v.to_string().contains(why), "{bad}: {v}");
    }

    // A shared server with a secret header; nobody is granted it yet.
    let shared = g
        .make(
            "/admin/v1/mcp_servers",
            MASTER,
            json!({"name": "tenant", "url": mcp, "headers": {"X-Tenant": "acme-secret-value"}, "allowed_tools": ["whoami", "echo"]}),
        )
        .await;
    assert_eq!(shared["header_names"], json!(["x-tenant"]));
    assert!(g.tool_names(&ours).await.is_empty());

    // Open to everyone: every key now sees it, and the server is sent the header.
    let mut body = json!({"name": "tenant", "url": mcp, "allowed_tools": ["whoami", "echo"], "available_to_all": true});
    let (s, v) =
        g.send(Method::PUT, &format!("/admin/v1/mcp_servers/{}", id(&shared)), MASTER, Some(body.clone())).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["header_names"], json!(["x-tenant"]), "headers left out are kept");
    assert_eq!(g.tool_names(&theirs).await, vec!["tenant__echo", "tenant__whoami"]);
    let (_, v) = g.call(&ours, "tenant__whoami", json!({})).await;
    let seen: Value = serde_json::from_str(&text_of(&v)).unwrap();
    assert_eq!(seen["x-tenant"], "acme-secret-value");

    // The header's value is never shown or recorded.
    let (_, list) = g.send(Method::GET, "/admin/v1/mcp_servers", MASTER, None).await;
    let (_, audit) = g.send(Method::GET, "/admin/v1/audit?action=mcp_servers", MASTER, None).await;
    for shown in [&list, &audit] {
        assert!(!shown.to_string().contains("acme-secret-value"), "{shown}");
        assert!(!shown.to_string().contains("file-token"), "{shown}");
    }
    let names: Vec<&str> = list["data"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["files", "gone", "tenant"], "the file's first");
    assert_eq!(list["data"][0]["source"], "file");
    assert_eq!(list["data"][0]["header_names"], json!(["authorization"]));

    // `{}` removes the headers.
    body["headers"] = json!({});
    let (_, v) = g.send(Method::PUT, &format!("/admin/v1/mcp_servers/{}", id(&shared)), MASTER, Some(body)).await;
    assert_eq!(v["header_names"], json!([]));
    let (_, v) = g.call(&ours, "tenant__whoami", json!({})).await;
    assert_eq!(serde_json::from_str::<Value>(&text_of(&v)).unwrap()["x-tenant"], "");

    // An organization's own server, open to all of it, is not for another organization's keys.
    let org_admin = g.admin_of("admin", ("organization", Some(&org)), &[&org]).await;
    let own = g
        .make(
            "/admin/v1/mcp_servers",
            &org_admin,
            json!({"name": "acme-tools", "url": mcp, "organization_id": org, "available_to_all": true, "allowed_tools": ["add"]}),
        )
        .await;
    assert!(g.tool_names(&ours).await.contains(&"acme-tools__add".to_string()));
    assert!(!g.tool_names(&theirs).await.contains(&"acme-tools__add".to_string()));
    let (s, v) = g.call(&ours, "acme-tools__add", json!({"a": 2, "b": 3})).await;
    assert_eq!((s, text_of(&v)), (StatusCode::OK, "5".to_string()));
    // Their administrators cannot make shared servers, nor grant their server outside the organization.
    let (s, _) =
        g.send(Method::POST, "/admin/v1/mcp_servers", &org_admin, Some(json!({"name": "y", "url": mcp}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = g
        .send(
            Method::POST,
            "/admin/v1/object_permissions",
            MASTER,
            Some(json!({"subject_type": "organization", "subject_id": other, "object_type": "mcp_server", "object_id": "acme-tools"})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // Tools listed and tried by its administrators.
    let (s, v) = g.send(Method::GET, "/admin/v1/mcp_servers/acme-tools/tools", &org_admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 1, "only the tools it is allowed to offer");
    let (s, v) = g
        .send(
            Method::POST,
            &format!("/admin/v1/mcp_servers/{}/tools/call", id(&own)),
            &org_admin,
            Some(json!({"tool": "add", "arguments": {"a": 40, "b": 2}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "42");

    // Deleting a server takes its grants with it.
    let key = g.make("/admin/v1/keys", MASTER, json!({})).await;
    g.make(
        "/admin/v1/object_permissions",
        MASTER,
        json!({"subject_type": "key", "subject_id": id(&key), "object_type": "mcp_server", "object_id": "tenant"}),
    )
    .await;
    assert_eq!(
        g.send(Method::DELETE, &format!("/admin/v1/mcp_servers/{}", id(&shared)), MASTER, None).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, grants) = g.send(Method::GET, "/admin/v1/object_permissions?object_id=tenant", MASTER, None).await;
    assert_eq!(grants["data"], json!([]));
}

#[tokio::test]
async fn grants_are_made_by_the_subjects_administrators_and_failures_reach_the_caller_as_tool_errors() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Other"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "a", "organization_id": org})).await);
    let other_team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "b", "organization_id": other})).await);
    let org_admin = g.admin_of("admin", ("organization", Some(&org)), &[&org]).await;
    let developer = g.admin_of("developer", ("organization", Some(&org)), &[&org]).await;
    let grant = |subject_type: &str, subject: &str| json!({"subject_type": subject_type, "subject_id": subject, "object_type": "mcp_server", "object_id": "files"});

    // Within the organization, its administrator grants; elsewhere, or to a person, not.
    let made = g.make("/admin/v1/object_permissions", &org_admin, grant("team", &team)).await;
    for (key, body, status) in [
        // Another organization's team is not even visible to them.
        (&org_admin, grant("team", &other_team), StatusCode::NOT_FOUND),
        (&developer, grant("team", &team), StatusCode::FORBIDDEN),
        (&org_admin, grant("user", &Uuid::new_v4().to_string()), StatusCode::NOT_FOUND),
        (&org_admin, grant("team", &team), StatusCode::CONFLICT),
        (
            &org_admin,
            json!({"subject_type": "team", "subject_id": team, "object_type": "mcp_server", "object_id": "nope"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/object_permissions", key, Some(body.clone())).await;
        assert_eq!(s, status, "{body}: {v}");
    }
    // Each sees only the grants within their reach.
    let (_, mine) = g.send(Method::GET, "/admin/v1/object_permissions", &developer, None).await;
    assert_eq!(mine["data"].as_array().unwrap().len(), 1, "{mine}");

    // A tool that fails, and one that takes too long, come back as tool errors the caller can read.
    let key = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await["key"].as_str().unwrap().to_string();
    let (s, v) = g.call(&key, "files__fail", json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["isError"].as_bool(), text_of(&v).as_str()), (Some(true), "it failed, as asked"));
    let (s, v) = g.call(&key, "files__slow", json!({"ms": 2000})).await;
    assert_eq!(s, StatusCode::REQUEST_TIMEOUT, "{v}");
    assert!(v.to_string().contains("did not finish within 400 ms"), "{v}");
    // The server still answers afterwards.
    assert_eq!(text_of(&g.call(&key, "files__echo", json!({"text": "still here"})).await.1), "still here");

    // Taken back, by the same administrator.
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/object_permissions/{}", id(&made)), &developer, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = g.send(Method::DELETE, &format!("/admin/v1/object_permissions/{}", id(&made)), &org_admin, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(g.tool_names(&key).await.is_empty());
}

#[tokio::test]
async fn an_access_group_grants_its_mcp_servers_together_and_follows_them_when_renamed_or_deleted() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let mcp = format!("http://{}/mcp", g.mock.addr);
    let tenant = g
        .make(
            "/admin/v1/mcp_servers",
            MASTER,
            json!({"name": "tenant", "url": mcp, "allowed_tools": ["whoami", "echo"]}),
        )
        .await;
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    g.make(
        "/admin/v1/mcp_servers",
        MASTER,
        json!({"name": "acme-tools", "url": mcp, "organization_id": org, "allowed_tools": ["add"]}),
    )
    .await;

    // Each server must exist, once, and an organization's own only in its groups.
    for (bad, why) in [
        (json!({"name": "g", "mcp_servers": ["nope"]}), "no MCP server"),
        (json!({"name": "g", "mcp_servers": ["tenant", "tenant"]}), "twice"),
        (json!({"name": "g", "mcp_servers": ["acme-tools"]}), "organization"),
    ] {
        let (s, v) = g.send(Method::POST, "/admin/v1/access_groups", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
        assert!(v.to_string().contains(why), "{bad}: {v}");
    }
    let group =
        g.make("/admin/v1/access_groups", MASTER, json!({"name": "toolbox", "mcp_servers": ["tenant", "files"]})).await;
    assert_eq!(group["mcp_servers"], json!(["tenant", "files"]));
    let group_path = format!("/admin/v1/access_groups/{}", id(&group));
    let reference = format!("group:{}", id(&group));

    // One grant of the group reaches every tool of each server in it; it cannot be narrowed to tools.
    let key = g.make("/admin/v1/keys", MASTER, json!({})).await;
    let secret = key["key"].as_str().unwrap().to_string();
    assert!(g.tool_names(&secret).await.is_empty());
    let grant =
        json!({"subject_type": "key", "subject_id": id(&key), "object_type": "mcp_server", "object_id": reference});
    let mut narrowed = grant.clone();
    narrowed["tools"] = json!(["echo"]);
    let (s, v) = g.send(Method::POST, "/admin/v1/object_permissions", MASTER, Some(narrowed)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let made = g.make("/admin/v1/object_permissions", MASTER, grant).await;
    assert_eq!(
        g.tool_names(&secret).await,
        vec![
            "files__add",
            "files__echo",
            "files__fail",
            "files__slow",
            "files__whoami",
            "tenant__echo",
            "tenant__whoami"
        ]
    );
    let (s, v) = g.call(&secret, "files__add", json!({"a": 2, "b": 3})).await;
    assert_eq!((s, text_of(&v)), (StatusCode::OK, "5".to_string()));

    // Changing the group changes what the grant reaches.
    let (s, v) = g.send(Method::PATCH, &group_path, MASTER, Some(json!({"mcp_servers": ["tenant"]}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.tool_names(&secret).await, vec!["tenant__echo", "tenant__whoami"]);

    // A renamed server stays in the group under its new name.
    let (s, v) = g
        .send(
            Method::PUT,
            &format!("/admin/v1/mcp_servers/{}", id(&tenant)),
            MASTER,
            Some(json!({"name": "renamed", "url": mcp, "allowed_tools": ["whoami", "echo"]})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(g.send(Method::GET, &group_path, MASTER, None).await.1["mcp_servers"], json!(["renamed"]));
    assert_eq!(g.tool_names(&secret).await, vec!["renamed__echo", "renamed__whoami"]);

    // A granted group cannot be deleted until the grant is taken back.
    let (s, v) = g.send(Method::DELETE, &group_path, MASTER, None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let other = g.make("/admin/v1/access_groups", MASTER, json!({"name": "other", "mcp_servers": ["renamed"]})).await;

    // A deleted server leaves every group.
    assert_eq!(
        g.send(Method::DELETE, &format!("/admin/v1/mcp_servers/{}", id(&tenant)), MASTER, None).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, v) = g.send(Method::GET, &format!("/admin/v1/access_groups/{}", id(&other)), MASTER, None).await;
    assert_eq!(v["mcp_servers"], json!([]));
    assert!(g.tool_names(&secret).await.is_empty());
    assert_eq!(
        g.send(Method::DELETE, &format!("/admin/v1/object_permissions/{}", id(&made)), MASTER, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(g.send(Method::DELETE, &group_path, MASTER, None).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_organizations_server_must_be_on_the_public_internet_unless_its_network_is_allowed() {
    let db = database!();
    // No `server.tenant_networks`: an organization's servers are on the public internet only.
    let g = Gw::start_with(&db.url, "").await;
    let mcp = format!("http://{}/mcp", g.mock.addr);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme"})).await);
    for url in [
        mcp.as_str(),
        "http://localhost:4000/mcp",
        "http://10.0.0.5/mcp",
        "http://redis:6379/",
        "http://169.254.169.254/",
    ] {
        let body = json!({"name": "inside", "url": url, "organization_id": org});
        let (s, v) = g.send(Method::POST, "/admin/v1/mcp_servers", MASTER, Some(body)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {v}");
    }
    let body = json!({"name": "inside", "url": &mcp, "organization_id": org});
    let (_, v) = g.send(Method::POST, "/admin/v1/mcp_servers", MASTER, Some(body)).await;
    assert!(v.to_string().contains("server.tenant_networks"), "{v}");
    // The instance's own servers may be on its network, but never the metadata service.
    g.make("/admin/v1/mcp_servers", MASTER, json!({"name": "shared", "url": &mcp})).await;
    let body = json!({"name": "meta", "url": "http://169.254.169.254/latest"});
    let (s, _) = g.send(Method::POST, "/admin/v1/mcp_servers", MASTER, Some(body)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Guardrails for tool calls: one on every tool's arguments, one on one tool's result.
const TOOL_GUARDRAILS: &str = "guardrails:\n  - {name: no-codes, kind: builtin, models: [\"mcp/*\"], builtin: {keywords: {words: [launch-code], action: block}}}\n  - {name: no-names, kind: builtin, models: [mcp/files/echo], phases: [post_call], builtin: {keywords: {words: [Alice], action: mask}}}";

impl Gw {
    /// What has been spent on tool calls today, once it reaches `want` (rows are written in batches).
    async fn spent_on_tools(&self, want: f64) -> f64 {
        let today = chrono::Utc::now().date_naive().to_string();
        let mut spent = 0.0;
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
                .find(|r| r["call_type"] == "mcp_call")
                .map(|r| r["spend"].as_str().map_or_else(|| r["spend"].as_f64().unwrap_or(0.0), |s| s.parse().unwrap()))
                .unwrap_or(0.0);
            if (spent - want).abs() < 1e-9 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        spent
    }
}

#[tokio::test]
async fn tool_calls_are_charged_limited_and_guarded_as_model_calls_are() {
    let db = database!();
    let g = Gw::start_full(&db.url, "127.0.0.0/8", TOOL_GUARDRAILS).await;
    let made = g.make("/admin/v1/keys", MASTER, json!({})).await;
    let (key, key_id) = (made["key"].as_str().unwrap().to_string(), id(&made));
    g.make(
        "/admin/v1/object_permissions",
        MASTER,
        json!({"subject_type": "key", "subject_id": key_id, "object_type": "mcp_server", "object_id": "files"}),
    )
    .await;
    // Three calls a minute of this server's tools, made before the key is first used.
    g.make(
        "/admin/v1/rate_limits",
        MASTER,
        json!({"entity_type": "key", "entity_id": key_id, "model": "mcp/files/*", "rpm": 3}),
    )
    .await;

    // The server's prices are shown with it.
    let (_, listed) = g.send(Method::GET, "/admin/v1/mcp_servers", MASTER, None).await;
    let files = listed["data"].as_array().unwrap().iter().find(|s| s["name"] == "files").unwrap().clone();
    assert_eq!((files["cost_per_call"].clone(), files["tool_costs"].clone()), (json!("0.002"), json!({"add": "0.01"})));

    let call = |name: &str, arguments: Value| {
        g.client
            .post(format!("{}/mcp-rest/tools/call", g.base))
            .bearer_auth(&key)
            .json(&json!({"name": name, "arguments": arguments}))
            .send()
    };
    // A tool's result is masked where a guardrail asks; the call is charged the server's price.
    let resp = call("files__echo", json!({"text": "hello Alice"})).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-llmvega-response-cost"], "0.002");
    let text = text_of(&resp.json::<Value>().await.unwrap());
    assert!(text.starts_with("hello ") && !text.contains("Alice"), "{text}");
    // A tool with a price of its own.
    let resp = call("files__add", json!({"a": 1, "b": 2})).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-llmvega-response-cost"], "0.01");
    // Arguments a guardrail objects to never reach the server.
    let resp = call("files__echo", json!({"text": "the launch-code is 0000"})).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert!(body["error"]["message"].as_str().unwrap().contains("no-codes"), "{body}");
    // The fourth call in the minute is refused, with when to try again.
    let resp = call("files__add", json!({"a": 2, "b": 2})).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key("retry-after"));

    // Over MCP itself, with another key, the same: a blocked call comes back as a tool error.
    let other = g.make("/admin/v1/keys", MASTER, json!({})).await;
    g.make(
        "/admin/v1/object_permissions",
        MASTER,
        json!({"subject_type": "key", "subject_id": id(&other), "object_type": "mcp_server", "object_id": "files"}),
    )
    .await;
    let mut config = StreamableHttpClientTransportConfig::with_uri(format!("{}/mcp", g.base));
    config.auth_header = Some(other["key"].as_str().unwrap().to_string());
    let client = ().serve(StreamableHttpClientTransport::from_config(config)).await.unwrap();
    let mut add = CallToolRequestParams::new("files__add");
    add.arguments = json!({"a": 3, "b": 4}).as_object().cloned();
    let rmcp::model::CallToolResponse::Complete(done) = client.peer().call_tool_once(add).await.unwrap() else {
        panic!("not complete")
    };
    assert_ne!(done.is_error, Some(true));
    let mut blocked = CallToolRequestParams::new("files__echo");
    blocked.arguments = json!({"text": "launch-code"}).as_object().cloned();
    let rmcp::model::CallToolResponse::Complete(refused) = client.peer().call_tool_once(blocked).await.unwrap() else {
        panic!("not complete")
    };
    assert_eq!(refused.is_error, Some(true));
    client.cancel().await.ok();

    // Recorded as requests of their own type: 0.002 + 0.01 + 0.01, nothing for what was refused.
    let spent = g.spent_on_tools(0.022).await;
    assert!((spent - 0.022).abs() < 1e-9, "spent {spent}");
}

#[tokio::test]
async fn a_tool_call_larger_than_the_request_limit_is_refused_before_it_is_read_whole() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    // The gateway here takes bodies of up to 1 MiB.
    let (s, v) = g.call(MASTER, "anything", json!({"text": "x".repeat(2 << 20)})).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    let (s, _) = g.call(MASTER, "anything", json!({"text": "x"})).await;
    assert_ne!(s, StatusCode::PAYLOAD_TOO_LARGE);
}
