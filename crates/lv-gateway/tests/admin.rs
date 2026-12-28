//! Management API end-to-end tests: HTTP client → gateway → PostgreSQL (+ mock provider for
//! data-plane checks). Skipped when `LV_TEST_DATABASE_URL` is unset.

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
    _mock: MockProvider,
    _shutdown: tokio::sync::oneshot::Sender<()>,
    _state: Arc<AppState>,
}

macro_rules! gateway {
    () => {
        match Gw::start().await {
            Some(g) => g,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

impl Gw {
    async fn start() -> Option<Self> {
        let db = TestDb::new().await?;
        Some(Self::on_database(&db.url, "", "", false).await)
    }

    /// A gateway on an existing database. `background` starts its cache-invalidation listener.
    async fn on_database(url: &str, auth_extra: &str, trusted_proxies: &str, background: bool) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let yaml = format!(
            r#"
server:
  trusted_proxies: [{trusted_proxies}]
auth:
  master_key: {MASTER}
  key_pepper: {PEPPER}
  key_cache_ttl_secs: 300
{auth_extra}
database:
  url: "{url}"
  max_connections: 5
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: failing
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: failing-rerank
    deployments:
      - {{provider: cohere, model: mock-fail-503, api_base: "{an}", api_key: mock-key}}
  - name: good-rerank
    deployments:
      - {{provider: cohere, model: mock-rerank, api_base: "{an}", api_key: mock-key}}
  - name: slow
    deployments:
      - {{provider: openai, model: m-slow-1500, api_base: "{oa}", api_key: mock-key}}
routing:
  retry_backoff_ms: 1
  num_retries: 0
  fallbacks:
    failing: [claude, gpt]
    failing-rerank: [good-rerank]
"#,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
        if background {
            lv_gateway::spawn_background_tasks(&state, &cfg);
        }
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
        Self { base, client: reqwest::Client::new(), _mock: mock, _shutdown: tx, _state: state }
    }

    async fn call(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self.client.request(method, format!("{}{path}", self.base)).bearer_auth(key);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn get(&self, path: &str, key: &str) -> (StatusCode, Value) {
        self.call(Method::GET, path, key, None).await
    }

    async fn post(&self, path: &str, key: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, path, key, Some(body)).await
    }

    async fn patch(&self, path: &str, key: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, path, key, Some(body)).await
    }

    async fn delete(&self, path: &str, key: &str) -> StatusCode {
        self.call(Method::DELETE, path, key, None).await.0
    }

    /// Creates a resource as `key`, asserting 201, and returns it.
    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.post(path, key, body).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    async fn chat(&self, key: &str, model: &str) -> StatusCode {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        self.post("/v1/chat/completions", key, body).await.0
    }

    /// A user, bound to `role` at the scope, with an admin-scoped key (all made by the master key).
    async fn identity(
        &self,
        email: &str,
        role: &str,
        scope: (&str, Option<&str>),
        orgs: &[&str],
        teams: &[&str],
        admin_scope: &str,
    ) -> (String, String) {
        let user = self.make("/admin/v1/users", MASTER, json!({"email": email})).await;
        let uid = user["id"].as_str().unwrap().to_string();
        for o in orgs {
            assert_eq!(
                self.post(&format!("/admin/v1/organizations/{o}/members"), MASTER, json!({"user_id": uid})).await.0,
                StatusCode::NO_CONTENT
            );
        }
        for t in teams {
            assert_eq!(
                self.post(&format!("/admin/v1/teams/{t}/members"), MASTER, json!({"user_id": uid})).await.0,
                StatusCode::NO_CONTENT
            );
        }
        self.make(
            "/admin/v1/role_bindings",
            MASTER,
            json!({"user_id": uid, "role": role, "scope_type": scope.0, "scope_id": scope.1}),
        )
        .await;
        let key = self
            .make(
                "/admin/v1/keys",
                MASTER,
                json!({"user_id": uid, "scopes": [admin_scope, "inference"], "name": email}),
            )
            .await;
        (uid, key["key"].as_str().unwrap().to_string())
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn ids(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v["data"].as_array().unwrap().iter().map(id).collect();
    out.sort();
    out
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[tokio::test]
async fn key_lifecycle_controls_data_plane_access() {
    let g = gateway!();
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme", "models": ["gpt", "claude"]})).await;
    let team = g
        .make("/admin/v1/teams", MASTER, json!({"name": "Search", "organization_id": id(&org), "models": ["gpt"]}))
        .await;
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "dev@acme.test", "organization_id": id(&org)})).await;
    assert_eq!(
        g.post(&format!("/admin/v1/teams/{}/members", id(&team)), MASTER, json!({"user_id": id(&user)})).await.0,
        StatusCode::NO_CONTENT
    );

    let created =
        g.make("/admin/v1/keys", MASTER, json!({"team_id": id(&team), "user_id": id(&user), "name": "ci"})).await;
    let secret = created["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("sk-lv-") && secret.starts_with(created["key_prefix"].as_str().unwrap()));
    assert_eq!(created["organization_id"], org["id"], "the organization is derived from the team");
    let (_, fetched) = g.get(&format!("/admin/v1/keys/{}", id(&created)), MASTER).await;
    assert!(fetched.get("key").is_none() && !fetched.to_string().contains(&secret), "the secret is shown once");

    // The team's allow-list applies to the key; /v1/models shows only what the key can use.
    assert_eq!(g.chat(&secret, "gpt").await, StatusCode::OK);
    assert_eq!(g.chat(&secret, "claude").await, StatusCode::FORBIDDEN);
    let (_, models) = g.get("/v1/models", &secret).await;
    assert_eq!(ids(&models), vec!["gpt"]);
    // Inference keys cannot use the management API.
    assert_eq!(g.get("/admin/v1/me", &secret).await.0, StatusCode::FORBIDDEN);

    // Block / unblock take effect at once (the auth cache is invalidated by admin changes).
    let kid = id(&created);
    assert_eq!(g.post(&format!("/admin/v1/keys/{kid}:block"), MASTER, json!({})).await.0, StatusCode::OK);
    assert_eq!(g.chat(&secret, "gpt").await, StatusCode::UNAUTHORIZED);
    assert_eq!(g.post(&format!("/admin/v1/keys/{kid}:unblock"), MASTER, json!({})).await.0, StatusCode::OK);
    assert_eq!(g.chat(&secret, "gpt").await, StatusCode::OK);

    // Blocking the team blocks its keys.
    assert_eq!(
        g.patch(&format!("/admin/v1/teams/{}", id(&team)), MASTER, json!({"blocked": true})).await.0,
        StatusCode::OK
    );
    assert_eq!(g.chat(&secret, "gpt").await, StatusCode::UNAUTHORIZED);
    g.patch(&format!("/admin/v1/teams/{}", id(&team)), MASTER, json!({"blocked": false})).await;

    // Rotation with a grace period keeps the old secret working; without one it stops at once.
    let (s, rotated) = g.post(&format!("/admin/v1/keys/{kid}:rotate"), MASTER, json!({"grace_period_secs": 60})).await;
    assert_eq!(s, StatusCode::OK);
    let second = rotated["key"].as_str().unwrap().to_string();
    assert_ne!(second, secret);
    assert_eq!((g.chat(&secret, "gpt").await, g.chat(&second, "gpt").await), (StatusCode::OK, StatusCode::OK));
    let (_, rotated) = g.post(&format!("/admin/v1/keys/{kid}:rotate"), MASTER, json!({})).await;
    let third = rotated["key"].as_str().unwrap().to_string();
    assert_eq!(rotated["rotation_count"], 2);
    assert_eq!((g.chat(&second, "gpt").await, g.chat(&third, "gpt").await), (StatusCode::UNAUTHORIZED, StatusCode::OK));

    // Narrowing the key's models; expiry in the past is rejected; null clears expiry.
    let (s, k) = g
        .patch(
            &format!("/admin/v1/keys/{kid}"),
            MASTER,
            json!({"models": ["gpt"], "expires_at": "2099-01-01T00:00:00Z"}),
        )
        .await;
    assert_eq!((s, k["models"].clone()), (StatusCode::OK, json!(["gpt"])));
    assert_eq!(
        g.patch(&format!("/admin/v1/keys/{kid}"), MASTER, json!({"expires_at": "2001-01-01T00:00:00Z"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, k) = g.patch(&format!("/admin/v1/keys/{kid}"), MASTER, json!({"expires_at": null})).await;
    assert!(k["expires_at"].is_null());

    // An already-expired key (expires_in_secs) fails authentication.
    let short = g.make("/admin/v1/keys", MASTER, json!({"team_id": id(&team), "expires_in_secs": 1})).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(g.chat(short["key"].as_str().unwrap(), "gpt").await, StatusCode::UNAUTHORIZED);

    assert_eq!(g.delete(&format!("/admin/v1/keys/{kid}"), MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(g.chat(&third, "gpt").await, StatusCode::UNAUTHORIZED);
    assert_eq!(g.get(&format!("/admin/v1/keys/{kid}"), MASTER).await.0, StatusCode::NOT_FOUND);

    // Every change is in the audit log, newest first, filterable by object.
    let (_, log) = g.get(&format!("/admin/v1/audit?object_id={kid}"), MASTER).await;
    let actions: Vec<&str> = log["data"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert_eq!(
        actions,
        vec![
            "keys.delete",
            "keys.update",
            "keys.update",
            "keys.rotate",
            "keys.rotate",
            "keys.unblock",
            "keys.block",
            "keys.create"
        ]
    );
    assert!(log["data"].as_array().unwrap().iter().all(|e| e["actor_type"] == "master_key"));
    assert!(!log.to_string().contains(&third));
}

#[tokio::test]
async fn validation_ceilings_guards_and_problem_details() {
    let g = gateway!();
    let org = g.make("/admin/v1/organizations", MASTER, json!({"name": "Acme", "models": ["gpt"]})).await;
    let o = id(&org);

    // Problem details for errors.
    let resp = g
        .client
        .get(format!("{}/admin/v1/teams/{}", g.base, uuid::Uuid::now_v7()))
        .bearer_auth(MASTER)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(resp.headers()["content-type"], "application/problem+json");
    let body: Value = resp.json().await.unwrap();
    assert_eq!((body["status"].as_u64(), body["code"].as_str()), (Some(404), Some("not_found")));

    // Names are unique (case-insensitively) and validated; unknown fields are rejected.
    assert_eq!(g.post("/admin/v1/organizations", MASTER, json!({"name": "ACME"})).await.0, StatusCode::CONFLICT);
    assert_eq!(
        g.post("/admin/v1/organizations", MASTER, json!({"name": "  "})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post("/admin/v1/organizations", MASTER, json!({"name": "X", "budget": 1})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(g.post("/admin/v1/users", MASTER, json!({"email": "nope"})).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    // Model allow-lists nest: team ⊆ org, project ⊆ team, key ⊆ all.
    assert_eq!(
        g.post("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": o, "models": ["claude"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let team = g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": o})).await;
    let project =
        g.make("/admin/v1/projects", MASTER, json!({"name": "P", "team_id": id(&team), "models": ["gpt"]})).await;
    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"project_id": id(&project), "models": ["claude"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let pk = g.make("/admin/v1/keys", MASTER, json!({"project_id": id(&project)})).await;
    assert_eq!((pk["team_id"].clone(), pk["organization_id"].clone()), (team["id"].clone(), org["id"].clone()));
    assert_eq!(g.chat(pk["key"].as_str().unwrap(), "claude").await, StatusCode::FORBIDDEN);
    // Mismatched ids are rejected.
    let other = g.make("/admin/v1/teams", MASTER, json!({"name": "Other", "organization_id": o})).await;
    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"project_id": id(&project), "team_id": id(&other)})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"team_id": id(&team), "scopes": ["root"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"team_id": id(&team), "scopes": ["admin"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "admin keys need a user"
    );

    // Deletion guards: a project with keys, a team with projects, an org with teams.
    assert_eq!(g.delete(&format!("/admin/v1/projects/{}", id(&project)), MASTER).await, StatusCode::CONFLICT);
    assert_eq!(g.delete(&format!("/admin/v1/teams/{}", id(&team)), MASTER).await, StatusCode::CONFLICT);
    assert_eq!(g.delete(&format!("/admin/v1/organizations/{o}"), MASTER).await, StatusCode::CONFLICT);
    assert_eq!(g.delete(&format!("/admin/v1/keys/{}", id(&pk)), MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(g.delete(&format!("/admin/v1/projects/{}", id(&project)), MASTER).await, StatusCode::NO_CONTENT);

    // Team members must belong to the organization; bindings need membership.
    let stranger = g.make("/admin/v1/users", MASTER, json!({"email": "s@x.test"})).await;
    assert_eq!(
        g.post(&format!("/admin/v1/teams/{}/members", id(&team)), MASTER, json!({"user_id": id(&stranger)})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post(
            "/admin/v1/role_bindings",
            MASTER,
            json!({"user_id": id(&stranger), "role": "admin", "scope_type": "organization", "scope_id": o})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post(
            "/admin/v1/role_bindings",
            MASTER,
            json!({"user_id": id(&stranger), "role": "god", "scope_type": "instance"})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Cursor pagination over keys.
    for i in 0..5 {
        g.make("/admin/v1/keys", MASTER, json!({"team_id": id(&team), "name": format!("k{i}")})).await;
    }
    let (mut seen, mut cursor) = (vec![], None::<String>);
    loop {
        let path = match &cursor {
            Some(c) => format!("/admin/v1/keys?limit=2&cursor={c}"),
            None => "/admin/v1/keys?limit=2".into(),
        };
        let (_, page) = g.get(&path, MASTER).await;
        seen.extend(page["data"].as_array().unwrap().iter().map(id));
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(seen.len(), 5);

    // The roles catalogue.
    let (_, roles) = g.get("/admin/v1/roles", MASTER).await;
    assert_eq!(ids(&roles), vec!["admin", "developer", "owner", "viewer"]);
}

/// Two organizations × two teams; every identity tries routes inside and outside its scope.
#[tokio::test]
async fn tenant_isolation() {
    let g = gateway!();
    let org_a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A", "models": ["gpt", "claude"]})).await);
    let org_b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let mut teams = vec![];
    for (org, name) in [(&org_a, "A1"), (&org_a, "A2"), (&org_b, "B1"), (&org_b, "B2")] {
        teams.push(id(&g.make("/admin/v1/teams", MASTER, json!({"name": name, "organization_id": org})).await));
    }
    let (a1, a2, b1, b2) = (teams[0].clone(), teams[1].clone(), teams[2].clone(), teams[3].clone());
    let proj_b1 = id(&g.make("/admin/v1/projects", MASTER, json!({"name": "pb", "team_id": b1})).await);
    let key_b1 = id(&g.make("/admin/v1/keys", MASTER, json!({"team_id": b1})).await);
    let key_a2 = id(&g.make("/admin/v1/keys", MASTER, json!({"team_id": a2})).await);

    let (owner_id, owner) = g.identity("owner@x.test", "owner", ("instance", None), &[], &[], "admin").await;
    let (admin_a_id, admin_a) =
        g.identity("admin@a.test", "admin", ("organization", Some(&org_a)), &[&org_a], &[], "admin").await;
    let (_, admin_a_ro) = {
        let k = g.make("/admin/v1/keys", MASTER, json!({"user_id": admin_a_id, "scopes": ["admin:read"]})).await;
        (admin_a_id.clone(), k["key"].as_str().unwrap().to_string())
    };
    let (dev_id, dev) = g.identity("dev@a.test", "developer", ("team", Some(&a1)), &[&org_a], &[&a1], "admin").await;
    let (_, viewer) = g.identity("viewer@a.test", "viewer", ("team", Some(&a1)), &[&org_a], &[&a1], "admin").await;
    let (admin_b_id, admin_b) =
        g.identity("admin@b.test", "admin", ("organization", Some(&org_b)), &[&org_b], &[], "admin").await;
    let b_member = g.make("/admin/v1/users", MASTER, json!({"email": "member@b.test", "organization_id": org_b})).await;

    // --- What each identity can see ---------------------------------------------------------
    let (_, t) = g.get("/admin/v1/teams", &owner).await;
    assert_eq!(ids(&t), sorted(teams.clone()), "an instance owner sees everything");
    let (_, t) = g.get("/admin/v1/teams", &admin_a).await;
    assert_eq!(ids(&t), sorted(vec![a1.clone(), a2.clone()]));
    let (_, t) = g.get("/admin/v1/teams", &dev).await;
    assert_eq!(ids(&t), vec![a1.clone()]);
    let (_, t) = g.get("/admin/v1/teams", &admin_b).await;
    assert_eq!(ids(&t), sorted(vec![b1.clone(), b2.clone()]));
    let (_, o) = g.get("/admin/v1/organizations", &admin_a).await;
    assert_eq!(ids(&o), vec![org_a.clone()]);

    let (_, k) = g.get("/admin/v1/keys", &admin_a).await;
    let visible: Vec<String> = ids(&k);
    assert!(visible.contains(&key_a2) && !visible.contains(&key_b1));
    let (_, k) = g.get("/admin/v1/keys", &dev).await;
    assert!(!ids(&k).contains(&key_a2), "a team developer does not see a sibling team's keys");

    let (_, u) = g.get("/admin/v1/users", &admin_b).await;
    let users = ids(&u);
    assert!(
        users.contains(&admin_b_id)
            && users.contains(&id(&b_member))
            && !users.contains(&dev_id)
            && !users.contains(&owner_id)
    );

    let (_, log) = g.get("/admin/v1/audit?limit=500", &admin_a).await;
    let entries = log["data"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(entries.iter().all(|e| e["organization_id"] == json!(org_a)), "org A's admin sees only org A's audit rows");
    assert_eq!(
        g.get("/admin/v1/audit", &dev).await.1["data"].as_array().unwrap().len(),
        0,
        "developers have no audit:read"
    );

    // --- Other tenants' resources are invisible (404), on every route -------------------------
    for key in [&admin_a, &dev, &viewer] {
        for path in [
            format!("/admin/v1/organizations/{org_b}"),
            format!("/admin/v1/organizations/{org_b}/members"),
            format!("/admin/v1/teams/{b1}"),
            format!("/admin/v1/teams/{b1}/members"),
            format!("/admin/v1/projects/{proj_b1}"),
            format!("/admin/v1/keys/{key_b1}"),
            format!("/admin/v1/users/{admin_b_id}"),
        ] {
            assert_eq!(g.get(&path, key).await.0, StatusCode::NOT_FOUND, "GET {path}");
        }
        for (path, body) in [
            (format!("/admin/v1/teams/{b1}"), json!({"name": "pwned"})),
            (format!("/admin/v1/organizations/{org_b}"), json!({"name": "pwned"})),
            (format!("/admin/v1/projects/{proj_b1}"), json!({"name": "pwned"})),
            (format!("/admin/v1/keys/{key_b1}"), json!({"name": "pwned"})),
        ] {
            assert_eq!(g.patch(&path, key, body).await.0, StatusCode::NOT_FOUND, "PATCH {path}");
        }
        assert_eq!(g.post("/admin/v1/keys", key, json!({"team_id": b1})).await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            g.post("/admin/v1/teams", key, json!({"name": "x", "organization_id": org_b})).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            g.post("/admin/v1/projects", key, json!({"name": "x", "team_id": b1})).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(g.post(&format!("/admin/v1/keys/{key_b1}:block"), key, json!({})).await.0, StatusCode::NOT_FOUND);
        assert_eq!(g.post(&format!("/admin/v1/keys/{key_b1}:rotate"), key, json!({})).await.0, StatusCode::NOT_FOUND);
        assert_eq!(g.delete(&format!("/admin/v1/keys/{key_b1}"), key).await, StatusCode::NOT_FOUND);
        assert_eq!(g.delete(&format!("/admin/v1/teams/{b1}"), key).await, StatusCode::NOT_FOUND);
        assert_eq!(
            g.post(&format!("/admin/v1/teams/{b1}/members"), key, json!({"user_id": dev_id})).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            g.post(
                "/admin/v1/role_bindings",
                key,
                json!({"user_id": admin_b_id, "role": "owner", "scope_type": "organization", "scope_id": org_b})
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        // Instance-level actions are refused outright.
        assert_eq!(g.post("/admin/v1/organizations", key, json!({"name": "new"})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(g.post("/admin/v1/users", key, json!({"email": "new@x.test"})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(g.post("/admin/v1/deployments/health:check", key, json!({})).await.0, StatusCode::FORBIDDEN);
    }

    // --- Within a tenant, roles decide ----------------------------------------------------
    // Org admin: manages teams, members and keys in the org, but not the org's own ceiling.
    let a3 =
        g.make("/admin/v1/teams", &admin_a, json!({"name": "A3", "organization_id": org_a, "models": ["gpt"]})).await;
    assert_eq!(
        g.patch(&format!("/admin/v1/organizations/{org_a}"), &admin_a, json!({"name": "A!"})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        g.patch(&format!("/admin/v1/organizations/{org_a}"), &admin_a, json!({"models": []})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g.patch(&format!("/admin/v1/organizations/{org_a}"), &admin_a, json!({"blocked": true})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(g.delete(&format!("/admin/v1/organizations/{org_a}"), &admin_a).await, StatusCode::FORBIDDEN);
    assert_eq!(
        g.patch(&format!("/admin/v1/teams/{}", id(&a3)), &admin_a, json!({"models": ["gpt", "claude"]})).await.0,
        StatusCode::OK
    );
    let new_user = g.make("/admin/v1/users", &admin_a, json!({"email": "hire@a.test", "organization_id": org_a})).await;
    assert_eq!(
        g.post(&format!("/admin/v1/teams/{a1}/members"), &admin_a, json!({"user_id": id(&new_user)})).await.0,
        StatusCode::NO_CONTENT
    );
    let k = g.make("/admin/v1/keys", &admin_a, json!({"team_id": a1, "user_id": id(&new_user)})).await;
    assert_eq!(g.chat(k["key"].as_str().unwrap(), "gpt").await, StatusCode::OK);
    // ...but only the owner role binds roles, and only the user's own admin keys can be minted.
    assert_eq!(
        g.post(
            "/admin/v1/role_bindings",
            &admin_a,
            json!({"user_id": id(&new_user), "role": "admin", "scope_type": "team", "scope_id": a1})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g.post("/admin/v1/keys", &admin_a, json!({"team_id": a1, "user_id": id(&new_user), "scopes": ["admin"]}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g.post("/admin/v1/keys", &admin_a, json!({"team_id": a1, "user_id": admin_b_id})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "not a member"
    );

    // Read-only admin key: reads work, writes do not.
    assert_eq!(g.get(&format!("/admin/v1/teams/{a1}"), &admin_a_ro).await.0, StatusCode::OK);
    assert_eq!(
        g.post("/admin/v1/teams", &admin_a_ro, json!({"name": "ro", "organization_id": org_a})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g.patch(&format!("/admin/v1/teams/{a1}"), &admin_a_ro, json!({"name": "ro"})).await.0,
        StatusCode::FORBIDDEN
    );

    // Developer: creates keys in their team only; sees sibling teams' existence as 404.
    let dk = g.make("/admin/v1/keys", &dev, json!({"team_id": a1, "name": "mine"})).await;
    assert_eq!(dk["user_id"], json!(dev_id), "defaults to the caller");
    assert_eq!(g.post("/admin/v1/keys", &dev, json!({"team_id": a2})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.get(&format!("/admin/v1/keys/{key_a2}"), &dev).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.patch(&format!("/admin/v1/teams/{a1}"), &dev, json!({"name": "x"})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.post("/admin/v1/projects", &dev, json!({"name": "x", "team_id": a1})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        g.post("/admin/v1/keys", &dev, json!({})).await.0,
        StatusCode::FORBIDDEN,
        "instance keys need instance rights"
    );

    // Viewer: reads its team, cannot create or change keys.
    assert_eq!(g.get(&format!("/admin/v1/teams/{a1}"), &viewer).await.0, StatusCode::OK);
    assert_eq!(g.post("/admin/v1/keys", &viewer, json!({"team_id": a1})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.post(&format!("/admin/v1/keys/{}:block", id(&dk)), &viewer, json!({})).await.0, StatusCode::FORBIDDEN);

    // Owners of a key may block it but not unblock it (an admin may have blocked it on purpose).
    let (_, me) = g.get("/admin/v1/me", &viewer).await;
    let viewer_key_id = me["key_id"].as_str().unwrap().to_string();
    let own = g.make("/admin/v1/keys", MASTER, json!({"team_id": a1, "user_id": me["user"]["id"]})).await;
    assert_eq!(g.post(&format!("/admin/v1/keys/{}:block", id(&own)), &viewer, json!({})).await.0, StatusCode::OK);
    assert_eq!(
        g.post(&format!("/admin/v1/keys/{}:unblock", id(&own)), &viewer, json!({})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g.patch(&format!("/admin/v1/keys/{}", id(&own)), &viewer, json!({"name": "renamed"})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        g.patch(&format!("/admin/v1/keys/{}", id(&own)), &viewer, json!({"models": []})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_ne!(viewer_key_id, id(&own));

    // Owner: binds roles; the new grant applies on the next request.
    assert_eq!(
        g.post(&format!("/admin/v1/teams/{a2}/members"), &owner, json!({"user_id": dev_id})).await.0,
        StatusCode::NO_CONTENT
    );
    let binding = g
        .make(
            "/admin/v1/role_bindings",
            &owner,
            json!({"user_id": dev_id, "role": "developer", "scope_type": "team", "scope_id": a2}),
        )
        .await;
    assert_eq!(g.post("/admin/v1/keys", &dev, json!({"team_id": a2})).await.0, StatusCode::CREATED);
    let (_, bindings) = g.get(&format!("/admin/v1/role_bindings?user_id={dev_id}"), &dev).await;
    assert_eq!(bindings["data"].as_array().unwrap().len(), 2, "users see their own bindings");
    assert_eq!(g.delete(&format!("/admin/v1/role_bindings/{}", id(&binding)), &owner).await, StatusCode::NO_CONTENT);
    assert_eq!(g.post("/admin/v1/keys", &dev, json!({"team_id": a2})).await.0, StatusCode::NOT_FOUND);

    // Blocking a user (instance permission) locks out all of their keys at once.
    assert_eq!(
        g.patch(&format!("/admin/v1/users/{dev_id}"), &admin_a, json!({"blocked": true})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(g.patch(&format!("/admin/v1/users/{dev_id}"), &owner, json!({"blocked": true})).await.0, StatusCode::OK);
    assert_eq!(g.get("/admin/v1/me", &dev).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(g.chat(dk["key"].as_str().unwrap(), "gpt").await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_users_memberships_show_only_what_the_caller_may_read() {
    let g = gateway!();
    let org_a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let org_b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let org_c = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "C"})).await);
    let a1 = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "A1", "organization_id": org_a})).await);
    let b1 = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "B1", "organization_id": org_b})).await);
    // Someone in both organizations, and a team in each.
    let (both, _) =
        g.identity("both@x.test", "viewer", ("team", Some(&a1)), &[&org_a, &org_b], &[&a1, &b1], "admin").await;
    let (_, admin_a) =
        g.identity("admin@a.test", "admin", ("organization", Some(&org_a)), &[&org_a], &[], "admin").await;
    let (_, admin_c) =
        g.identity("admin@c.test", "admin", ("organization", Some(&org_c)), &[&org_c], &[], "admin").await;
    let path = format!("/admin/v1/users/{both}/memberships");
    let names = |v: &Value, k: &str| -> Vec<String> {
        v[k].as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap().to_string()).collect()
    };

    let (s, all) = g.get(&path, MASTER).await;
    assert_eq!(s, StatusCode::OK, "{all}");
    assert_eq!(names(&all, "organizations"), vec!["A", "B"]);
    assert_eq!(names(&all, "teams"), vec!["A1", "B1"]);

    // An organization's admin sees the person, but only their own organization's side of them.
    let (s, mine) = g.get(&path, &admin_a).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(names(&mine, "organizations"), vec!["A"]);
    assert_eq!(names(&mine, "teams"), vec!["A1"]);

    // Someone who cannot see the person learns nothing, not even that they exist.
    assert_eq!(g.get(&path, &admin_c).await.0, StatusCode::NOT_FOUND);
    let nobody = format!("/admin/v1/users/{}/memberships", uuid::Uuid::now_v7());
    assert_eq!(g.get(&nobody, MASTER).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_audit_log_is_read_by_kind_of_action_and_by_time() {
    let g = gateway!();
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "Audited"})).await);
    let key = id(&g.make("/admin/v1/keys", MASTER, json!({"team_id": team, "name": "audited"})).await);
    assert_eq!(g.post(&format!("/admin/v1/keys/{key}:rotate"), MASTER, json!({})).await.0, StatusCode::OK);
    let actions = |v: &Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap().to_string()).collect()
    };

    // A start of actions covers each of them, and only whole parts of a name.
    let (s, keys) = g.get("/admin/v1/audit?action=keys&limit=500", MASTER).await;
    assert_eq!(s, StatusCode::OK, "{keys}");
    assert_eq!(sorted(actions(&keys)), vec!["keys.create", "keys.rotate"]);
    let (_, exact) = g.get("/admin/v1/audit?action=keys.rotate", MASTER).await;
    assert_eq!(actions(&exact), vec!["keys.rotate"]);
    assert!(actions(&g.get("/admin/v1/audit?action=key", MASTER).await.1).is_empty(), "not a part of a word");
    // Underscores are not wildcards.
    assert!(actions(&g.get("/admin/v1/audit?action=team_", MASTER).await.1).is_empty());

    // By time: nothing yet in the future, and everything since a moment ago.
    let soon = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let earlier = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let q = |from: &str| format!("/admin/v1/audit?action=keys&from={}", urlencode(from));
    assert!(actions(&g.get(&q(&soon), MASTER).await.1).is_empty());
    assert_eq!(actions(&g.get(&q(&earlier), MASTER).await.1).len(), 2);
    let backwards = format!("/admin/v1/audit?from={}&to={}", urlencode(&soon), urlencode(&earlier));
    assert_eq!(g.get(&backwards, MASTER).await.0, StatusCode::UNPROCESSABLE_ENTITY);
}

fn urlencode(s: &str) -> String {
    s.replace('+', "%2B").replace(':', "%3A")
}

#[tokio::test]
async fn the_instance_reports_how_it_is_doing_to_those_who_run_it() {
    let g = gateway!();
    let (s, status) = g.get("/admin/v1/status", MASTER).await;
    assert_eq!(s, StatusCode::OK, "{status}");
    assert_eq!(status["ready"], json!(true));
    assert_eq!(status["version"], json!(env!("CARGO_PKG_VERSION")));
    let services: Vec<(&str, bool)> = status["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["up"].as_bool().unwrap()))
        .collect();
    assert_eq!(services, vec![("database", true), ("routing_state", true)], "counted per instance: no shared counters");
    assert!(status["usage_records"]["lost"].is_u64());
    assert!(status["log_destinations"].is_array());

    let (_, health) = g.get("/admin/v1/deployments/health", MASTER).await;
    let gpt = health["data"].as_array().unwrap().iter().find(|d| d["model_group"] == "gpt").unwrap();
    assert_eq!((gpt["breaker"].as_str(), gpt["in_flight"].as_u64()), (Some("closed"), Some(0)));
    assert!(gpt["health"].is_null(), "not checked yet");

    // An organization's admin runs no instance.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (_, admin) = g.identity("a@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    assert_eq!(g.get("/admin/v1/status", &admin).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn instances_are_listed_and_health_checks_kept_as_history() {
    let g = gateway!();
    let (s, list) = g.get("/admin/v1/instances", MASTER).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let me = &list["data"][0];
    assert_eq!((me["this"].as_bool(), me["state"].as_str()), (Some(true), Some("up")), "{list}");
    assert_eq!(me["version"], json!(env!("CARGO_PKG_VERSION")));
    assert!(!me["name"].as_str().unwrap().is_empty());
    assert_eq!(list["data"].as_array().unwrap().len(), 1, "{list}");

    // Each round of checks is kept, the failures with what went wrong.
    for _ in 0..2 {
        assert_eq!(g.post("/admin/v1/deployments/health:check", MASTER, json!({})).await.0, StatusCode::OK);
    }
    let (_, health) = g.get("/admin/v1/deployments/health", MASTER).await;
    let of = |group: &str| {
        health["data"].as_array().unwrap().iter().find(|d| d["model_group"] == group).unwrap()["id"]
            .as_str()
            .unwrap()
            .replace('/', "%2F")
            .replace('#', "%23")
    };
    let (s, history) = g.get(&format!("/admin/v1/deployments/health/history?deployment={}", of("gpt")), MASTER).await;
    assert_eq!(s, StatusCode::OK, "{history}");
    assert_eq!((history["checks"].as_u64(), history["failures"].as_u64()), (Some(2), Some(0)), "{history}");
    assert_eq!(history["data"][0]["healthy"], json!(true));
    assert!(history["data"][0]["latency_ms"].as_f64().is_some());
    let (_, failing) =
        g.get(&format!("/admin/v1/deployments/health/history?deployment={}&hours=1", of("failing")), MASTER).await;
    assert_eq!(failing["failures"].as_u64(), Some(2), "{failing}");
    assert!(failing["data"][0]["error"].as_str().is_some_and(|e| !e.is_empty()), "{failing}");
    let (_, none) = g.get("/admin/v1/deployments/health/history?deployment=nowhere", MASTER).await;
    assert_eq!(none["checks"].as_u64(), Some(0));
    for bad in ["deployment=x&hours=0", "deployment=x&hours=169", "deployment="] {
        let (s, _) = g.get(&format!("/admin/v1/deployments/health/history?{bad}"), MASTER).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (_, admin) = g.identity("a@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    assert_eq!(g.get("/admin/v1/instances", &admin).await.0, StatusCode::FORBIDDEN);
    let path = format!("/admin/v1/deployments/health/history?deployment={}", of("gpt"));
    assert_eq!(g.get(&path, &admin).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_instance_is_drained_and_resumed_through_the_api() {
    let g = gateway!();
    let (s, ready) = g.get("/readyz?verbose", MASTER).await;
    assert_eq!(s, StatusCode::OK, "{ready}");
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["checks"], json!({"routing_state": "up", "database": "up"}), "{ready}");
    assert_eq!(ready["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(g.get("/readyz", MASTER).await.1, json!({"status": "ready"}), "no detail unless asked");

    let (_, list) = g.get("/admin/v1/instances", MASTER).await;
    let me = list["data"][0]["id"].as_str().unwrap().to_string();
    let (s, drained) = g.post(&format!("/admin/v1/instances/{me}:drain"), MASTER, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{drained}");
    assert_eq!((drained["drain_requested"].as_bool(), drained["state"].as_str()), (Some(true), Some("draining")));
    let (s, ready) = g.get("/readyz?verbose", MASTER).await;
    assert_eq!((s, ready["status"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("draining")), "{ready}");
    // Drained, it still answers what reaches it.
    let (s, out) = g
        .post("/v1/chat/completions", MASTER, json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]}))
        .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let (_, list) = g.get("/admin/v1/instances", MASTER).await;
    assert_eq!(list["data"][0]["state"], "draining", "{list}");

    let (s, resumed) = g.post(&format!("/admin/v1/instances/{me}:resume"), MASTER, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{resumed}");
    assert_eq!((resumed["drain_requested"].as_bool(), resumed["state"].as_str()), (Some(false), Some("up")));
    assert_eq!(g.get("/readyz", MASTER).await.0, StatusCode::OK);

    let (_, audit) = g.get("/admin/v1/audit?object_type=instance", MASTER).await;
    let actions: Vec<&str> = audit["data"].as_array().unwrap().iter().filter_map(|e| e["action"].as_str()).collect();
    assert!(actions.contains(&"instances.drain") && actions.contains(&"instances.resume"), "{audit}");

    let nobody = uuid::Uuid::new_v4();
    assert_eq!(
        g.post(&format!("/admin/v1/instances/{nobody}:drain"), MASTER, json!({})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.post(&format!("/admin/v1/instances/{me}:pause"), MASTER, json!({})).await.0, StatusCode::NOT_FOUND);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (_, admin) = g.identity("a@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    assert_eq!(g.post(&format!("/admin/v1/instances/{me}:drain"), &admin, json!({})).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn me_reports_the_principal() {
    let g = gateway!();
    let (_, me) = g.get("/admin/v1/me", MASTER).await;
    assert_eq!((me["is_master"].as_bool(), me["user"].is_null()), (Some(true), true));
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (uid, key) = g.identity("a@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    let (s, me) = g.get("/admin/v1/me", &key).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["user"]["id"], json!(uid));
    assert_eq!(me["grants"][0]["role_id"], "admin");
    assert_eq!(me["grants"][0]["scope_id"], json!(org));
}

async fn chat_body(g: &Gw, key: &str, body: Value) -> StatusCode {
    g.post("/v1/chat/completions", key, body).await.0
}

fn hello(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
}

fn with(mut base: Value, field: &str, value: Value) -> Value {
    base[field] = value;
    base
}

/// A key's allow-list also covers models named as per-request fallbacks, on every client format.
#[tokio::test]
async fn request_fallbacks_cannot_escape_the_allow_list() {
    let g = gateway!();
    let k = g.make("/admin/v1/keys", MASTER, json!({"models": ["failing", "gpt"]})).await;
    let key = k["key"].as_str().unwrap();

    let allowed = with(hello("failing"), "fallbacks", json!(["gpt"]));
    assert_eq!(chat_body(&g, key, allowed).await, StatusCode::OK, "an allowed fallback serves the request");

    let escape = with(hello("failing"), "fallbacks", json!(["claude"]));
    let (status, body) = g.post("/v1/chat/completions", key, escape.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("claude"));
    let responses = json!({"model": "failing", "input": "hi", "fallbacks": ["claude"]});
    assert_eq!(g.post("/v1/responses", key, responses).await.0, StatusCode::FORBIDDEN);
    let messages = json!({"model": "failing", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}], "fallbacks": ["claude"]});
    assert_eq!(g.post("/v1/messages", key, messages).await.0, StatusCode::FORBIDDEN);
    assert_eq!(chat_body(&g, MASTER, escape).await, StatusCode::OK, "unrestricted callers may still use it");
}

#[tokio::test]
async fn keys_can_require_parameters() {
    let g = gateway!();
    let k = g.make("/admin/v1/keys", MASTER, json!({"enforced_params": ["user", "metadata.trace_id"]})).await;
    let key = k["key"].as_str().unwrap();
    let (status, body) = g.post("/v1/chat/completions", key, hello("gpt")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("`user`"), "{body}");
    assert_eq!(
        chat_body(&g, key, with(hello("gpt"), "user", json!("u1"))).await,
        StatusCode::BAD_REQUEST,
        "metadata.trace_id still missing"
    );
    let complete = with(with(hello("gpt"), "user", json!("u1")), "metadata", json!({"trace_id": "t"}));
    assert_eq!(chat_body(&g, key, complete).await, StatusCode::OK);

    // The end-user header satisfies a required `user`.
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(key)
        .header("x-llmvega-end-user-id", "u2")
        .json(&with(hello("gpt"), "metadata", json!({"trace_id": "t"})))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"enforced_params": ["a..b"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (s, updated) = g.patch(&format!("/admin/v1/keys/{}", id(&k)), MASTER, json!({"enforced_params": []})).await;
    assert_eq!((s, updated["enforced_params"].clone()), (StatusCode::OK, json!([])));
    assert_eq!(chat_body(&g, key, hello("gpt")).await, StatusCode::OK, "takes effect at once");
}

#[tokio::test]
async fn customers_are_scoped_to_their_organization_and_enforced() {
    let g = gateway!();
    let a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let key_a =
        g.make("/admin/v1/keys", MASTER, json!({"organization_id": a})).await["key"].as_str().unwrap().to_string();
    let key_b =
        g.make("/admin/v1/keys", MASTER, json!({"organization_id": b})).await["key"].as_str().unwrap().to_string();
    let as_user = |user: &str| with(hello("gpt"), "user", json!(user));

    // Unknown end users pass; the same external id can exist in two organizations.
    assert_eq!(chat_body(&g, &key_a, as_user("acct-1")).await, StatusCode::OK);
    let c = g
        .make("/admin/v1/customers", MASTER, json!({"external_id": "acct-1", "organization_id": a, "name": "One"}))
        .await;
    let cid = id(&c);
    g.make("/admin/v1/customers", MASTER, json!({"external_id": "acct-1", "organization_id": b})).await;
    assert_eq!(
        g.post("/admin/v1/customers", MASTER, json!({"external_id": "acct-1", "organization_id": a})).await.0,
        StatusCode::CONFLICT
    );

    // Blocking applies at once, through the body or the header, and only within the organization.
    let (s, blocked) = g.patch(&format!("/admin/v1/customers/{cid}"), MASTER, json!({"blocked": true})).await;
    assert_eq!((s, blocked["blocked"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(chat_body(&g, &key_a, as_user("acct-1")).await, StatusCode::FORBIDDEN);
    let header = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&key_a)
        .header("x-llmvega-end-user-id", "acct-1")
        .json(&hello("gpt"))
        .send()
        .await
        .unwrap();
    assert_eq!(header.status(), StatusCode::FORBIDDEN);
    let anthropic = json!({"model": "claude", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}], "metadata": {"user_id": "acct-1"}});
    assert_eq!(g.post("/v1/messages", &key_a, anthropic).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        chat_body(&g, &key_b, as_user("acct-1")).await,
        StatusCode::OK,
        "another tenant's customer of the same id"
    );
    assert_eq!(chat_body(&g, &key_a, hello("gpt")).await, StatusCode::OK, "no end user named");

    // A customer's own model list narrows what it may use.
    g.patch(&format!("/admin/v1/customers/{cid}"), MASTER, json!({"blocked": false, "models": ["claude"]})).await;
    assert_eq!(chat_body(&g, &key_a, as_user("acct-1")).await, StatusCode::FORBIDDEN);
    let claude = with(hello("claude"), "user", json!("acct-1"));
    assert_eq!(chat_body(&g, &key_a, claude).await, StatusCode::OK);

    // Tenancy on the management side.
    let (_, admin_b) = g.identity("admin@b.test", "admin", ("organization", Some(&b)), &[&b], &[], "admin").await;
    let (_, list) = g.get("/admin/v1/customers", &admin_b).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"][0]["organization_id"], json!(b));
    assert_eq!(g.get(&format!("/admin/v1/customers/{cid}"), &admin_b).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.patch(&format!("/admin/v1/customers/{cid}"), &admin_b, json!({"blocked": true})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.delete(&format!("/admin/v1/customers/{cid}"), &admin_b).await, StatusCode::NOT_FOUND);
    assert_eq!(
        g.post("/admin/v1/customers", &admin_b, json!({"external_id": "x", "organization_id": a})).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        g.post("/admin/v1/customers", &admin_b, json!({"external_id": "x", "organization_id": b})).await.0,
        StatusCode::CREATED
    );

    // An organization with customers cannot be deleted; deleting the customer lifts its limits.
    assert_eq!(g.delete(&format!("/admin/v1/organizations/{a}"), MASTER).await, StatusCode::CONFLICT);
    assert_eq!(g.delete(&format!("/admin/v1/customers/{cid}"), MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(chat_body(&g, &key_a, as_user("acct-1")).await, StatusCode::OK);
}

#[tokio::test]
async fn ip_allow_lists_and_trusted_proxies() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let g = Gw::on_database(&db.url, "", "", false).await;
    let spoof = |g: &Gw, key: String| {
        g.client
            .post(format!("{}/v1/chat/completions", g.base))
            .bearer_auth(key)
            .header("x-forwarded-for", "10.1.2.3")
            .json(&hello("gpt"))
            .send()
    };
    // Per-key lists: tests connect from 127.0.0.1.
    let office = g.make("/admin/v1/keys", MASTER, json!({"allowed_ips": ["10.0.0.0/8"]})).await;
    let office_key = office["key"].as_str().unwrap().to_string();
    assert_eq!(g.chat(&office_key, "gpt").await, StatusCode::FORBIDDEN);
    assert_eq!(
        spoof(&g, office_key.clone()).await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "the proxy is not trusted, so the header is ignored"
    );
    let local = g.make("/admin/v1/keys", MASTER, json!({"allowed_ips": ["127.0.0.1"]})).await;
    assert_eq!(g.chat(local["key"].as_str().unwrap(), "gpt").await, StatusCode::OK);
    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"allowed_ips": ["nope"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    g.patch(&format!("/admin/v1/keys/{}", id(&office)), MASTER, json!({"allowed_ips": []})).await;
    assert_eq!(g.chat(&office_key, "gpt").await, StatusCode::OK, "takes effect at once");

    // Instance-wide list behind a trusted proxy.
    let behind = Gw::on_database(&db.url, "  allowed_ips: [\"203.0.113.0/24\"]", "\"127.0.0.1\"", false).await;
    let via = |xff: Option<&'static str>| {
        let mut r = behind.client.get(format!("{}/v1/models", behind.base)).bearer_auth(MASTER);
        if let Some(x) = xff {
            r = r.header("x-forwarded-for", x);
        }
        r.send()
    };
    assert_eq!(via(None).await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(via(Some("203.0.113.9")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        via(Some("203.0.113.9, 8.8.8.8")).await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "the proxy appended the real client on the right"
    );
    let health = behind.client.get(format!("{}/healthz", behind.base)).send().await.unwrap();
    assert_eq!(health.status(), StatusCode::OK, "probes are not subject to the list");
}

/// Two instances on one database: a change on either is enforced by the other without waiting
/// for its 300-second key cache to expire.
#[tokio::test]
async fn changes_reach_other_instances_at_once() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let a = Gw::on_database(&db.url, "", "", true).await;
    let b = Gw::on_database(&db.url, "", "", true).await;
    tokio::time::sleep(Duration::from_millis(300)).await; // both listeners connected

    async fn until(g: &Gw, key: &str, want: StatusCode) -> bool {
        for _ in 0..50 {
            if g.chat(key, "gpt").await == want {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    let team = id(&a.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let k = a.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    let (kid, secret) = (id(&k), k["key"].as_str().unwrap().to_string());
    assert_eq!(b.chat(&secret, "gpt").await, StatusCode::OK, "now cached on b");

    assert_eq!(a.post(&format!("/admin/v1/keys/{kid}:block"), MASTER, json!({})).await.0, StatusCode::OK);
    assert!(until(&b, &secret, StatusCode::UNAUTHORIZED).await, "a block reaches the other instance");
    assert_eq!(b.post(&format!("/admin/v1/keys/{kid}:unblock"), MASTER, json!({})).await.0, StatusCode::OK);
    assert!(until(&a, &secret, StatusCode::OK).await, "and back the other way");

    // Parents and rotation too.
    assert!(until(&b, &secret, StatusCode::OK).await);
    a.patch(&format!("/admin/v1/teams/{team}"), MASTER, json!({"blocked": true})).await;
    assert!(until(&b, &secret, StatusCode::UNAUTHORIZED).await, "blocking the team");
    a.patch(&format!("/admin/v1/teams/{team}"), MASTER, json!({"blocked": false})).await;
    assert!(until(&b, &secret, StatusCode::OK).await);
    a.post(&format!("/admin/v1/keys/{kid}:rotate"), MASTER, json!({})).await;
    assert!(until(&b, &secret, StatusCode::UNAUTHORIZED).await, "rotating the key");
}

/// A cached previous secret stops working when its grace period ends, not when the cache expires.
#[tokio::test]
async fn rotation_grace_ends_on_time_despite_the_cache() {
    let g = gateway!();
    let k = g.make("/admin/v1/keys", MASTER, json!({"name": "k"})).await;
    let old = k["key"].as_str().unwrap().to_string();
    g.post(&format!("/admin/v1/keys/{}:rotate", id(&k)), MASTER, json!({"grace_period_secs": 1})).await;
    assert_eq!(g.chat(&old, "gpt").await, StatusCode::OK, "cached during the grace period");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(g.chat(&old, "gpt").await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn narrow_key_scopes_and_service_accounts() {
    let g = gateway!();
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let (uid, full) = g.identity("admin@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;

    assert_eq!(
        g.post("/admin/v1/keys", MASTER, json!({"user_id": uid, "scopes": ["admin:nonsense"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let narrow = g.make("/admin/v1/keys", &full, json!({"scopes": ["admin:keys:write"], "organization_id": org})).await;
    let narrow = narrow["key"].as_str().unwrap().to_string();

    // It can do its one job, and nothing else its user's role would allow.
    let minted = g.make("/admin/v1/keys", &narrow, json!({"team_id": team})).await;
    assert_eq!(g.chat(minted["key"].as_str().unwrap(), "gpt").await, StatusCode::OK);
    assert_eq!(g.get(&format!("/admin/v1/teams/{team}"), &narrow).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.get("/admin/v1/teams", &narrow).await.1["data"].as_array().unwrap().len(), 0);
    assert_eq!(g.get(&format!("/admin/v1/keys/{}", id(&minted)), &narrow).await.0, StatusCode::OK, "its own key");
    // A narrow key cannot mint itself anything broader.
    for scope in ["admin", "admin:read", "admin:teams:write"] {
        assert_eq!(
            g.post("/admin/v1/keys", &narrow, json!({"team_id": team, "scopes": [scope]})).await.0,
            StatusCode::FORBIDDEN,
            "{scope}"
        );
    }
    assert_eq!(
        g.post("/admin/v1/keys", &narrow, json!({"team_id": team, "scopes": ["admin:keys:write"]})).await.0,
        StatusCode::CREATED
    );
    // A key without inference scope cannot call models.
    assert_eq!(g.chat(&narrow, "gpt").await, StatusCode::FORBIDDEN);

    // Service accounts belong to the scope, not to a person.
    let sa = g.make("/admin/v1/keys", &full, json!({"team_id": team, "service_account": true})).await;
    assert!(sa["user_id"].is_null());
    assert_eq!(g.chat(sa["key"].as_str().unwrap(), "gpt").await, StatusCode::OK);
    assert_eq!(
        g.post("/admin/v1/keys", &full, json!({"team_id": team, "service_account": true, "user_id": uid})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post("/admin/v1/keys", &full, json!({"team_id": team, "service_account": true, "scopes": ["admin"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(g.delete(&format!("/admin/v1/keys/{}", id(&sa)), &full).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn custom_roles() {
    let g = gateway!();
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let (_, org_admin) = g.identity("admin@a.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;

    let body = json!({"id": "key-auditor", "name": "Key auditor", "permissions": ["keys:read", "teams:read"]});
    assert_eq!(
        g.post("/admin/v1/roles", &org_admin, body.clone()).await.0,
        StatusCode::FORBIDDEN,
        "defining roles is instance-wide"
    );
    assert_eq!(
        g.post("/admin/v1/roles", MASTER, json!({"id": "x", "name": "X", "permissions": ["teams:delete"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.post("/admin/v1/roles", MASTER, json!({"id": "x", "name": "X", "permissions": ["*"]})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "custom roles name their permissions"
    );
    assert_eq!(
        g.post("/admin/v1/roles", MASTER, json!({"id": "Bad Id", "name": "X", "permissions": []})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    g.make("/admin/v1/roles", MASTER, body.clone()).await;
    assert_eq!(g.post("/admin/v1/roles", MASTER, body).await.0, StatusCode::CONFLICT);
    assert_eq!(
        g.get("/admin/v1/permissions", MASTER).await.1["data"].as_array().unwrap().len(),
        lv_store::PERMISSIONS.len()
    );

    // Bound to a team: the holder gets those permissions, there.
    let (uid, holder) =
        g.identity("aud@a.test", "key-auditor", ("team", Some(&team)), &[&org], &[&team], "admin").await;
    assert_eq!(g.get(&format!("/admin/v1/teams/{team}"), &holder).await.0, StatusCode::OK);
    assert_eq!(g.post("/admin/v1/keys", &holder, json!({"team_id": team})).await.0, StatusCode::FORBIDDEN);

    // Changing the role changes what holders can do on their next request.
    let (s, role) = g
        .patch("/admin/v1/roles/key-auditor", MASTER, json!({"permissions": ["keys:read", "keys:write", "teams:read"]}))
        .await;
    assert_eq!((s, role["builtin"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(g.post("/admin/v1/keys", &holder, json!({"team_id": team})).await.0, StatusCode::CREATED);

    // Built-in roles are fixed; bound roles cannot be deleted.
    assert_eq!(g.patch("/admin/v1/roles/admin", MASTER, json!({"permissions": []})).await.0, StatusCode::CONFLICT);
    assert_eq!(g.delete("/admin/v1/roles/owner", MASTER).await, StatusCode::CONFLICT);
    assert_eq!(g.delete("/admin/v1/roles/key-auditor", MASTER).await, StatusCode::CONFLICT);
    let (_, bindings) = g.get(&format!("/admin/v1/role_bindings?user_id={uid}"), MASTER).await;
    assert_eq!(
        g.delete(&format!("/admin/v1/role_bindings/{}", id(&bindings["data"][0])), MASTER).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(g.delete("/admin/v1/roles/key-auditor", MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(g.patch("/admin/v1/roles/key-auditor", MASTER, json!({"name": "Gone"})).await.0, StatusCode::NOT_FOUND);
}

async fn get_with(g: &Gw, path: &str, header: (&str, &str)) -> reqwest::Response {
    g.client.get(format!("{}{path}", g.base)).bearer_auth(MASTER).header(header.0, header.1).send().await.unwrap()
}

/// Sends with `If-Match`, returning the status and the new `ETag`.
async fn send_if_match(
    g: &Gw,
    method: Method,
    path: &str,
    tag: &str,
    body: Option<Value>,
) -> (StatusCode, Option<String>) {
    let mut req = g.client.request(method, format!("{}{path}", g.base)).bearer_auth(MASTER).header("if-match", tag);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    (resp.status(), resp.headers().get("etag").map(|v| v.to_str().unwrap().to_string()))
}

#[tokio::test]
async fn etags_prevent_lost_updates() {
    let g = gateway!();
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let path = format!("/admin/v1/teams/{team}");

    // Reads carry a version, and a client that already has it gets 304.
    let first = g.client.get(format!("{}{path}", g.base)).bearer_auth(MASTER).send().await.unwrap();
    let v1 = first.headers()["etag"].to_str().unwrap().to_string();
    let cached = get_with(&g, &path, ("if-none-match", &v1)).await;
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(get_with(&g, &path, ("if-none-match", "\"1\"")).await.status(), StatusCode::OK);

    // Two admins read v1. The first write wins; the second is refused and changes nothing.
    let (s, v2) = send_if_match(&g, Method::PATCH, &path, &v1, Some(json!({"name": "first"}))).await;
    assert_eq!(s, StatusCode::OK);
    let v2 = v2.expect("a new version");
    assert_ne!(v1, v2);
    let (s, _) = send_if_match(&g, Method::PATCH, &path, &v1, Some(json!({"name": "second"}))).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED);
    assert_eq!(g.get(&path, MASTER).await.1["name"], "first");
    let (_, log) = g.get(&format!("/admin/v1/audit?object_id={team}"), MASTER).await;
    assert_eq!(log["data"].as_array().unwrap().len(), 2, "a refused write leaves no audit row");

    // Forms of If-Match: a list, `*`, and values that can never match.
    let list = format!("\"1\", {v2}");
    assert_eq!(send_if_match(&g, Method::PATCH, &path, &list, Some(json!({"name": "listed"}))).await.0, StatusCode::OK);
    assert_eq!(send_if_match(&g, Method::PATCH, &path, "*", Some(json!({"name": "any"}))).await.0, StatusCode::OK);
    assert_eq!(
        send_if_match(&g, Method::PATCH, &path, "junk", Some(json!({"name": "x"}))).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        send_if_match(&g, Method::PATCH, &path, &format!("W/{v2}"), Some(json!({"name": "x"}))).await.0,
        StatusCode::PRECONDITION_FAILED
    );

    // Deletes and key actions honour it too, and a missing resource is still 404.
    assert_eq!(send_if_match(&g, Method::DELETE, &path, "\"1\"", None).await.0, StatusCode::PRECONDITION_FAILED);
    assert_eq!(g.get(&path, MASTER).await.0, StatusCode::OK);
    let k = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    let kid = id(&k);
    let key_path = format!("/admin/v1/keys/{kid}");
    assert_eq!(
        send_if_match(&g, Method::POST, &format!("{key_path}:rotate"), "\"1\"", None).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        send_if_match(&g, Method::POST, &format!("{key_path}:block"), "\"1\"", None).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(g.chat(k["key"].as_str().unwrap(), "gpt").await, StatusCode::OK, "still works: neither action happened");
    assert_eq!(send_if_match(&g, Method::DELETE, &key_path, "\"1\"", None).await.0, StatusCode::PRECONDITION_FAILED);
    let missing = format!("/admin/v1/teams/{}", uuid::Uuid::now_v7());
    assert_eq!(
        send_if_match(&g, Method::PATCH, &missing, "\"1\"", Some(json!({"name": "x"}))).await.0,
        StatusCode::NOT_FOUND
    );

    // Every mutable resource type has a version.
    for (create, body) in [
        ("/admin/v1/organizations", json!({"name": "O"})),
        ("/admin/v1/projects", json!({"name": "P", "team_id": team})),
        ("/admin/v1/users", json!({"email": "e@x.test"})),
        ("/admin/v1/customers", json!({"external_id": "c"})),
        ("/admin/v1/keys", json!({"team_id": team})),
        ("/admin/v1/roles", json!({"id": "r", "name": "R", "permissions": []})),
    ] {
        let resp = g.client.post(format!("{}{create}", g.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "{create}");
        assert!(resp.headers().contains_key("etag"), "{create} has an ETag");
    }
}

async fn post_idem(g: &Gw, path: &str, key: &str, idem: &str, body: &Value) -> reqwest::Response {
    g.client
        .post(format!("{}{path}", g.base))
        .bearer_auth(key)
        .header("idempotency-key", idem)
        .json(body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn idempotency_keys_replay_without_repeating() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let g = Gw::on_database(&db.url, "", "", false).await;
    let name = "name-of-an-idempotent-key";
    let body = json!({"name": name});

    // A retry returns the same key, secret included, without creating another.
    let first = post_idem(&g, "/admin/v1/keys", MASTER, "retry-1", &body).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    assert!(!first.headers().contains_key("idempotency-replayed"));
    let etag = first.headers()["etag"].clone();
    let first: Value = first.json().await.unwrap();
    let secret = first["key"].as_str().unwrap();
    let again = post_idem(&g, "/admin/v1/keys", MASTER, "retry-1", &body).await;
    assert_eq!(again.status(), StatusCode::CREATED);
    assert_eq!(again.headers()["idempotency-replayed"], "true");
    assert_eq!(again.headers()["etag"], etag);
    assert_eq!(again.headers()["content-type"], "application/json");
    let again: Value = again.json().await.unwrap();
    assert_eq!(again, first);
    assert_eq!(g.chat(secret, "gpt").await, StatusCode::OK);
    let (_, list) = g.get("/admin/v1/keys", MASTER).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);

    // The database holds neither the secret nor the client's key in readable form.
    let (stored_hash, stored): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT key_hash, response FROM idempotency_keys").fetch_one(db.store.pool()).await.unwrap();
    let readable = String::from_utf8_lossy(&stored);
    assert!(!readable.contains(secret) && !readable.contains("sk-lv-") && !readable.contains(name));
    assert!(!String::from_utf8_lossy(&stored_hash).contains("retry-1"));

    // The same key on a different request is an error, and changes nothing.
    let other = post_idem(&g, "/admin/v1/keys", MASTER, "retry-1", &json!({"name": "other"})).await;
    assert_eq!(other.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let other: Value = other.json().await.unwrap();
    assert_eq!(other["code"], "idempotency_key_reused");
    assert_eq!(
        post_idem(&g, "/admin/v1/teams", MASTER, "retry-1", &body).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "another path"
    );

    // A failure changed nothing, so the key is free to try again.
    let team = json!({"name": "T", "organization_id": uuid::Uuid::now_v7()});
    assert_eq!(post_idem(&g, "/admin/v1/teams", MASTER, "fails", &team).await.status(), StatusCode::NOT_FOUND);
    let fixed = json!({"name": "T"});
    assert_eq!(post_idem(&g, "/admin/v1/teams", MASTER, "fails", &fixed).await.status(), StatusCode::CREATED);

    // Keys belong to the caller: two callers can use the same one, and cannot read each other's.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let (_, admin) = g.identity("a@x.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    let mine = json!({"organization_id": org, "name": "same"});
    let theirs = post_idem(&g, "/admin/v1/keys", &admin, "retry-1", &mine).await;
    assert_eq!(theirs.status(), StatusCode::CREATED);
    assert!(!theirs.headers().contains_key("idempotency-replayed"));

    // Concurrent duplicates: one does the work, and the rest wait or replay; never a second key.
    let dup = json!({"name": "concurrent"});
    let (before, _) = (g.get("/admin/v1/keys?limit=200", MASTER).await.1["data"].as_array().unwrap().len(), ());
    let url = format!("{}/admin/v1/keys", g.base);
    let sends: Vec<_> = (0..8)
        .map(|_| {
            let request = g.client.post(&url).bearer_auth(MASTER).header("idempotency-key", "race").json(&dup).send();
            tokio::spawn(request)
        })
        .collect();
    let mut statuses = vec![];
    for send in sends {
        statuses.push(send.await.unwrap().unwrap().status());
    }
    assert!(statuses.iter().all(|s| *s == StatusCode::CREATED || *s == StatusCode::CONFLICT), "{statuses:?}");
    assert!(statuses.contains(&StatusCode::CREATED));
    let after = g.get("/admin/v1/keys?limit=200", MASTER).await.1["data"].as_array().unwrap().len();
    assert_eq!(after, before + 1);

    // Validation, and requests without the header are unaffected.
    let long = "x".repeat(256);
    assert_eq!(post_idem(&g, "/admin/v1/keys", MASTER, &long, &body).await.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(g.post("/admin/v1/keys", MASTER, body.clone()).await.0, StatusCode::CREATED);
    assert_eq!(g.post("/admin/v1/keys", MASTER, body).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn batches_report_each_item() {
    let g = gateway!();
    let org_a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let org_b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org_a})).await);
    let mine = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    let foreign = id(&g.make("/admin/v1/keys", MASTER, json!({"organization_id": org_b})).await);
    let (_, admin) = g.identity("a@a.test", "admin", ("organization", Some(&org_a)), &[&org_a], &[], "admin").await;

    // One good, one in another tenant, one missing, one invalid: each is reported, and the good one sticks.
    let items = json!({"items": [
        {"id": id(&mine), "update": {"blocked": true}},
        {"id": foreign, "update": {"blocked": true}},
        {"id": uuid::Uuid::now_v7(), "update": {"name": "x"}},
        {"id": id(&mine), "update": {"nonsense": 1}},
    ]});
    let (s, out) = g.post("/admin/v1/keys:batchUpdate", &admin, items).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((out["succeeded"].as_u64(), out["failed"].as_u64()), (Some(1), Some(3)));
    let statuses: Vec<u64> = out["results"].as_array().unwrap().iter().map(|r| r["status"].as_u64().unwrap()).collect();
    assert_eq!(statuses, vec![200, 404, 404, 422]);
    assert_eq!(out["results"][0]["data"]["blocked"], true);
    assert_eq!(g.chat(mine["key"].as_str().unwrap(), "gpt").await, StatusCode::UNAUTHORIZED, "takes effect at once");
    assert_eq!(
        g.get(&format!("/admin/v1/keys/{foreign}"), MASTER).await.1["blocked"],
        false,
        "the other tenant's key is untouched"
    );

    // Sizes are bounded.
    assert_eq!(
        g.post("/admin/v1/keys:batchUpdate", &admin, json!({"items": []})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let many: Vec<Value> = (0..101).map(|_| json!({"id": foreign, "update": {}})).collect();
    assert_eq!(
        g.post("/admin/v1/keys:batchUpdate", &admin, json!({"items": many})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Users, into the admin's organization.
    let users = json!({"items": [
        {"email": "one@a.test", "organization_id": org_a},
        {"email": "ONE@a.test", "organization_id": org_a},
        {"email": "three@a.test", "organization_id": org_b},
        {"email": "bad", "organization_id": org_a},
    ]});
    let (_, out) = g.post("/admin/v1/users:batchCreate", &admin, users).await;
    let statuses: Vec<u64> = out["results"].as_array().unwrap().iter().map(|r| r["status"].as_u64().unwrap()).collect();
    assert_eq!(statuses, vec![200, 409, 404, 422]);

    // Team members.
    let one = out["results"][0]["data"]["id"].as_str().unwrap().to_string();
    let outsider = id(&g.make("/admin/v1/users", MASTER, json!({"email": "out@x.test"})).await);
    let body = json!({"user_ids": [one, outsider]});
    let (_, out) = g.post(&format!("/admin/v1/teams/{team}/members:batchAdd"), &admin, body.clone()).await;
    let statuses: Vec<u64> = out["results"].as_array().unwrap().iter().map(|r| r["status"].as_u64().unwrap()).collect();
    assert_eq!(statuses, vec![200, 422]);
    assert_eq!(g.get(&format!("/admin/v1/teams/{team}/members"), &admin).await.1["data"].as_array().unwrap().len(), 1);
    let (_, other) = g.identity("b@b.test", "admin", ("organization", Some(&org_b)), &[&org_b], &[], "admin").await;
    assert_eq!(
        g.post(&format!("/admin/v1/teams/{team}/members:batchAdd"), &other, body).await.0,
        StatusCode::NOT_FOUND
    );
}

/// Router and extractor rejections have the same shape as every other error.
#[tokio::test]
async fn every_error_is_a_problem_document() {
    let g = gateway!();
    let check = |resp: reqwest::Response, want: StatusCode, code: &'static str| async move {
        assert_eq!(resp.status(), want);
        assert_eq!(resp.headers()["content-type"], "application/problem+json");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            (body["code"].as_str(), body["status"].as_u64()),
            (Some(code), Some(u64::from(want.as_u16()))),
            "{body}"
        );
        assert!(!body["detail"].as_str().unwrap().is_empty());
    };
    let post = |path: &str| g.client.post(format!("{}{path}", g.base)).bearer_auth(MASTER);
    let bad_json =
        post("/admin/v1/teams").header("content-type", "application/json").body("{not json").send().await.unwrap();
    check(bad_json, StatusCode::BAD_REQUEST, "invalid_request").await;
    check(
        post("/admin/v1/teams").json(&json!({"name": "T", "nope": 1})).send().await.unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    check(
        post("/admin/v1/teams").body("x").send().await.unwrap(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "invalid_request",
    )
    .await;
    let bad_id =
        g.client.get(format!("{}/admin/v1/teams/not-a-uuid", g.base)).bearer_auth(MASTER).send().await.unwrap();
    check(bad_id, StatusCode::BAD_REQUEST, "invalid_request").await;
    let wrong_method = g.client.put(format!("{}/admin/v1/teams", g.base)).bearer_auth(MASTER).send().await.unwrap();
    check(wrong_method, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed").await;
}

/// Everything the document promises is really served, by the method it states.
#[tokio::test]
async fn openapi_document_matches_the_router() {
    let g = gateway!();
    let (s, doc) = g.get("/admin/v1/openapi.json", MASTER).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["openapi"], "3.1.0");
    let some_id = uuid::Uuid::now_v7().to_string();
    let mut operations = 0;
    for (path, methods) in doc["paths"].as_object().unwrap() {
        let url = path
            .replace("{id}", &some_id)
            .replace("{user_id}", &some_id)
            .replace("{model_id}", &some_id)
            .replace("{token}", "nope");
        for (method, op) in methods.as_object().unwrap() {
            assert!(op["x-llmvega-permission"].is_string(), "{method} {path} states its permission");
            let m = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
            let resp = g
                .client
                .request(m, format!("{}{url}", g.base))
                .bearer_auth(MASTER)
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let is_problem = resp.headers().get("content-type").is_some_and(|v| v == "application/problem+json");
            assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
            // The router's own 404 has no body; a handler's 404 is a problem document.
            assert!(status != StatusCode::NOT_FOUND || is_problem, "{method} {path} is not routed");
            operations += 1;
        }
    }
    assert!(operations > 50, "{operations}");
    // An inference key cannot read it; any admin key can.
    let k = g.make("/admin/v1/keys", MASTER, json!({"name": "k"})).await;
    assert_eq!(g.get("/admin/v1/openapi.json", k["key"].as_str().unwrap()).await.0, StatusCode::FORBIDDEN);
}

/// Fallbacks the operator configured do not reach models a caller may not use: the caller gets the
/// original error, on every route, and a caller who is allowed the model still gets the fallback.
#[tokio::test]
async fn configured_fallbacks_respect_the_allow_list() {
    let g = gateway!();
    let make = |models: Value| {
        let g = &g;
        async move { g.make("/admin/v1/keys", MASTER, json!({"models": models})).await["key"].as_str().unwrap().to_string() }
    };
    let only_failing = make(json!(["failing"])).await;
    let with_gpt = make(json!(["failing", "gpt"])).await;

    let (status, body) = g.post("/v1/chat/completions", MASTER, hello("failing")).await;
    assert_eq!(status, StatusCode::OK, "unrestricted callers still fall back: {body}");
    let (status, body) = g.post("/v1/chat/completions", &only_failing, hello("failing")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "the original error, not another model: {body}");
    let resp = g
        .client
        .post(format!("{}/v1/chat/completions", g.base))
        .bearer_auth(&with_gpt)
        .json(&hello("failing"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "`claude` is skipped, and the allowed `gpt` is reached");
    assert_eq!(resp.headers()["x-llmvega-model-group"], "gpt");

    // Every other way of reaching a model.
    let streaming = with(hello("failing"), "stream", json!(true));
    assert_ne!(chat_body(&g, &only_failing, streaming.clone()).await, StatusCode::OK);
    assert_eq!(chat_body(&g, MASTER, streaming).await, StatusCode::OK);
    for (path, body) in [
        ("/v1/embeddings", json!({"model": "failing", "input": "hi"})),
        ("/v1/completions", json!({"model": "failing", "prompt": "hi"})),
        ("/v1/responses", json!({"model": "failing", "input": "hi"})),
        ("/v1/messages", json!({"model": "failing", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]})),
        ("/v1beta/models/failing:generateContent", json!({"contents": [{"parts": [{"text": "hi"}]}]})),
    ] {
        let (status, out) = g.post(path, &only_failing, body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {out}");
    }

    let rerank = json!({"model": "failing-rerank", "query": "q", "documents": ["d"]});
    let only_failing_rerank = make(json!(["failing-rerank"])).await;
    assert_eq!(g.post("/v1/rerank", MASTER, rerank.clone()).await.0, StatusCode::OK);
    assert_eq!(g.post("/v1/rerank", &only_failing_rerank, rerank).await.0, StatusCode::SERVICE_UNAVAILABLE);

    // A team's list limits its keys the same way.
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "models": ["failing"]})).await);
    let team_key = g.make("/admin/v1/keys", MASTER, json!({"team_id": team})).await;
    assert_eq!(g.chat(team_key["key"].as_str().unwrap(), "failing").await, StatusCode::SERVICE_UNAVAILABLE);

    // So does a customer's, for configured fallbacks and ones named in the request.
    g.make("/admin/v1/customers", MASTER, json!({"external_id": "acct", "models": ["failing"]})).await;
    let open_key = g.make("/admin/v1/keys", MASTER, json!({"name": "open"})).await;
    let open_key = open_key["key"].as_str().unwrap();
    let as_customer = with(hello("failing"), "user", json!("acct"));
    assert_eq!(chat_body(&g, open_key, as_customer.clone()).await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(chat_body(&g, open_key, with(as_customer, "fallbacks", json!(["gpt"]))).await, StatusCode::FORBIDDEN);
    assert_eq!(chat_body(&g, open_key, with(hello("failing"), "user", json!("someone-else"))).await, StatusCode::OK);

    // count_tokens goes through the same checks as every other route.
    let gone = g.make("/admin/v1/customers", MASTER, json!({"external_id": "gone"})).await;
    g.patch(&format!("/admin/v1/customers/{}", id(&gone)), MASTER, json!({"blocked": true})).await;
    let count =
        json!({"model": "claude", "messages": [{"role": "user", "content": "hi"}], "metadata": {"user_id": "gone"}});
    assert_eq!(g.post("/v1/messages/count_tokens", open_key, count).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn branding_is_set_by_instance_administrators_and_shown_before_sign_in() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let g = Gw::on_database(&db.url, "", "", false).await;
    let signin = || async {
        let v: Value = g.client.get(format!("{}/auth/providers", g.base)).send().await.unwrap().json().await.unwrap();
        v["branding"].clone()
    };
    assert_eq!(signin().await, json!({}), "the default look");

    // Only instance administrators change it.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let (_, org_admin) = g.identity("o@o.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let brand = json!({"name": " Acme AI ", "logo": png, "primary_color": "#0a7d4f"});
    assert_eq!(
        g.call(Method::PUT, "/admin/v1/branding", &org_admin, Some(brand.clone())).await.0,
        StatusCode::FORBIDDEN
    );

    for bad in [
        json!({"primary_color": "green"}),
        json!({"logo": "data:image/svg+xml;base64,PHN2Zy8+"}),
        json!({"logo": "https://example.test/logo.png"}),
        json!({"name": ""}),
        json!({"title": "x"}),
    ] {
        let (s, v) = g.call(Method::PUT, "/admin/v1/branding", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }

    let (s, v) = g.call(Method::PUT, "/admin/v1/branding", MASTER, Some(brand)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["name"].as_str(), v["primary_color"].as_str()), (Some("Acme AI"), Some("#0a7d4f")));
    assert!(v["updated_by"].is_string());
    let shown = signin().await;
    assert_eq!((shown["name"].as_str(), shown["logo"].as_str()), (Some("Acme AI"), Some(png)));

    // The audit log says there is a logo without keeping the image.
    let (_, audit) = g.get("/admin/v1/audit?action=branding", MASTER).await;
    assert_eq!(audit["data"][0]["action"], "branding.put", "{audit}");
    assert_eq!(audit["data"][0]["after"]["logo"], "(image)");
    let (_, config) = g.get("/admin/v1/config", MASTER).await;
    assert!(config["changed_while_running"].as_array().unwrap().iter().any(|c| c["area"] == "branding"), "{config}");

    assert_eq!(g.delete("/admin/v1/branding", &org_admin).await, StatusCode::FORBIDDEN);
    assert_eq!(g.delete("/admin/v1/branding", MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(g.delete("/admin/v1/branding", MASTER).await, StatusCode::NOT_FOUND);
    assert_eq!(signin().await, json!({}));
}

#[tokio::test]
async fn routing_settings_changed_while_running_apply_on_every_instance_and_can_be_undone() {
    let Some(db) = TestDb::new().await else {
        eprintln!("skipping: LV_TEST_DATABASE_URL not set");
        return;
    };
    let a = Gw::on_database(&db.url, "", "", true).await;
    let b = Gw::on_database(&db.url, "", "", true).await;
    tokio::time::sleep(Duration::from_millis(300)).await; // both listeners connected

    let (s, v) = a.get("/admin/v1/router/settings", MASTER).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "file");
    assert_eq!(v["settings"]["fallbacks"]["failing"], json!(["claude", "gpt"]));
    assert!(v["groups"].as_array().unwrap().iter().any(|g| g == "slow"), "{v}");
    assert!(v["error_codes"].as_array().unwrap().iter().any(|c| c == "rate_limited"));
    let file = v["settings"].clone();

    // Only instance administrators change them.
    let org = id(&a.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let (_, org_admin) = a.identity("o@o.test", "admin", ("organization", Some(&org)), &[&org], &[], "admin").await;
    assert_eq!(a.get("/admin/v1/router/settings", &org_admin).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        a.call(Method::PUT, "/admin/v1/router/settings", &org_admin, Some(file.clone())).await.0,
        StatusCode::FORBIDDEN
    );

    // Checked as the file's are.
    let with = |field: &str, value: Value| {
        let mut s = file.clone();
        s[field] = value;
        s
    };
    for bad in [
        with("fallbacks", json!({"failing": ["nowhere"]})),
        with("fallbacks", json!({"failing": ["failing"]})),
        with("retry_policy", json!({"bad_request": 2})),
        with("max_backoff_ms", json!(0)),
        with("strategy", json!("fastest")),
    ] {
        let (s, v) = a.call(Method::PUT, "/admin/v1/router/settings", MASTER, Some(bad.clone())).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {v}");
    }

    // No fallbacks, and a short default timeout: on both instances.
    assert_eq!(a.chat(MASTER, "failing").await, StatusCode::OK, "falls back to start with");
    assert_eq!(a.chat(MASTER, "slow").await, StatusCode::OK);
    let mut changed = with("fallbacks", json!({}));
    changed["timeout_ms"] = json!(300);
    let (s, v) = a.call(Method::PUT, "/admin/v1/router/settings", MASTER, Some(changed)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["source"].as_str(), v["settings"]["timeout_ms"].as_i64()), (Some("runtime"), Some(300)));
    assert_eq!(v["file"]["timeout_ms"], file["timeout_ms"], "the file's are kept to go back to");
    assert_eq!(a.chat(MASTER, "failing").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(a.chat(MASTER, "slow").await, StatusCode::REQUEST_TIMEOUT, "the default timeout applies");
    let mut reached = false;
    for _ in 0..60 {
        if b.chat(MASTER, "failing").await == StatusCode::SERVICE_UNAVAILABLE {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(reached, "the other instance took them up");

    // Recorded whole, before and after.
    let (_, audit) = a.get("/admin/v1/audit?action=router_settings", MASTER).await;
    assert_eq!(audit["data"][0]["action"], "router_settings.put", "{audit}");
    assert_eq!(audit["data"][0]["after"]["timeout_ms"], 300);
    assert_eq!(audit["data"][0]["before"]["fallbacks"]["failing"], json!(["claude", "gpt"]));

    // Back to the file's.
    assert_eq!(a.delete("/admin/v1/router/settings", MASTER).await, StatusCode::NO_CONTENT);
    assert_eq!(a.delete("/admin/v1/router/settings", MASTER).await, StatusCode::NOT_FOUND);
    assert_eq!(a.chat(MASTER, "failing").await, StatusCode::OK);
    assert_eq!(a.get("/admin/v1/router/settings", MASTER).await.1["source"], "file");
    let mut back = false;
    for _ in 0..60 {
        if b.chat(MASTER, "failing").await == StatusCode::OK {
            back = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(back, "and on the other instance");
}
