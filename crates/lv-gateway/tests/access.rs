//! The rest of identity and access, end to end: key aliases and schedules, limits on users and
//! customers, redaction, mail, shared key caching, and the models teams bring themselves.
//! Skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const SIGNING: &str = "rotation-signing-secret-0123456789abcdef";

struct Gw {
    base: String,
    client: reqwest::Client,
    url: String,
    mock: MockProvider,
    state: Arc<AppState>,
    db: lv_store::Store,
    _keep: Option<TestDb>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

struct Options<'a> {
    auth: &'a str,
    top: &'a str,
    background: bool,
}

macro_rules! gateway {
    () => {
        gateway!("", "")
    };
    ($auth:expr, $top:expr) => {
        match TestDb::new().await {
            Some(db) => Gw::start(db, Options { auth: $auth, top: $top, background: false }).await,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

impl Gw {
    async fn start(db: TestDb, o: Options<'_>) -> Self {
        let mut g = Self::on_database(&db.url, db.store.clone(), o).await;
        g._keep = Some(db);
        g
    }

    async fn on_database(url: &str, store: lv_store::Store, o: Options<'_>) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let yaml = format!(
            r#"
auth:
  master_key: {MASTER}
  key_pepper: {PEPPER}
  key_cache_ttl_secs: 300
{auth}
database:
  url: "{url}"
  max_connections: 5
{top}
model_groups:
  - name: gpt
    access_groups: [everyday]
    deployments:
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    access_groups: [everyday]
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: eu-only
    deployments:
      - {{provider: openai, model: mock-eu, api_base: "{oa}", api_key: mock-key, region: eu-west-1}}
  - name: us-only
    deployments:
      - {{provider: openai, model: mock-us, api_base: "{oa}", api_key: mock-key, region: us-east-1}}
  - name: nowhere
    deployments:
      - {{provider: openai, model: mock-any, api_base: "{oa}", api_key: mock-key}}
routing:
  retry_backoff_ms: 1
  num_retries: 0
"#,
            auth = o.auth,
            top = o.top,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
        if o.background {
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
        Self {
            base,
            client: reqwest::Client::new(),
            url: url.to_string(),
            mock,
            state,
            db: store,
            _keep: None,
            _shutdown: tx,
        }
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

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.call(Method::POST, path, key, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    async fn new_key(&self, body: Value) -> String {
        self.make("/admin/v1/keys", MASTER, body).await["key"].as_str().unwrap().to_string()
    }

    async fn chat(&self, key: &str, model: &str) -> (StatusCode, Value) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        self.call(Method::POST, "/v1/chat/completions", key, Some(body)).await
    }

    fn upstream_model(&self) -> String {
        let requests = self.mock.state.requests();
        requests.last().unwrap().body["model"].as_str().unwrap().to_string()
    }

    /// Runs SQL over every tenant's rows, behind the gateway's back.
    async fn as_system(&self, sql: &str) {
        let mut tx = self.db.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn aliases_translate_names_within_the_allow_list() {
    let g = gateway!();
    let key = g.new_key(json!({"models": ["gpt"], "aliases": {"fast": "gpt"}})).await;
    assert_eq!(g.chat(&key, "fast").await.0, StatusCode::OK);
    assert_eq!(g.upstream_model(), "mock-gpt", "the alias reached the model it names");

    // Refused at creation rather than failing later on every request.
    let (s, v) = g
        .call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["gpt"], "aliases": {"x": "claude"}})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let (s, v) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"aliases": {"x": "no-such-model"}}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // Narrowing the list afterwards stops the alias too, even for a name it shadows.
    let made = g.make("/admin/v1/keys", MASTER, json!({"aliases": {"gpt": "claude"}})).await;
    let shadow = made["key"].as_str().unwrap();
    assert_eq!(g.chat(shadow, "gpt").await.0, StatusCode::OK);
    assert_eq!(g.upstream_model(), "mock-claude");
    let (s, _) =
        g.call(Method::PATCH, &format!("/admin/v1/keys/{}", id(&made)), MASTER, Some(json!({"models": ["gpt"]}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(g.chat(shadow, "gpt").await.0, StatusCode::FORBIDDEN, "it still leads to claude");

    // /v1/models lists what can be asked for.
    let listing = g.call(Method::GET, "/v1/models", &key, None).await.1;
    let names: Vec<&str> = listing["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(names.contains(&"gpt") && names.contains(&"fast"), "{names:?}");
    assert!(!names.contains(&"claude"));
}

#[tokio::test]
async fn keys_can_be_found_sorted_and_named() {
    let g = gateway!();
    for name in ["bravo", "Alpha", "charlie"] {
        g.new_key(json!({"name": name, "expires_in": "30d"})).await;
    }
    let forever = g.make("/admin/v1/keys", MASTER, json!({"name": "delta"})).await;
    let names = |v: &Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|k| k["name"].as_str().unwrap().to_string()).collect()
    };
    let list = |query: &'static str| g.call(Method::GET, query, MASTER, None);

    let (_, by_name) = list("/admin/v1/keys?sort=name").await;
    assert_eq!(names(&by_name), ["Alpha", "bravo", "charlie", "delta"], "ignoring case");
    let (_, reversed) = list("/admin/v1/keys?sort=name&order=desc").await;
    assert_eq!(names(&reversed), ["delta", "charlie", "bravo", "Alpha"]);

    // Pages continue from the cursor's place in the order, both ways.
    let (_, first) = list("/admin/v1/keys?sort=name&limit=2").await;
    assert_eq!(names(&first), ["Alpha", "bravo"]);
    let path = format!("/admin/v1/keys?sort=name&limit=2&cursor={}", first["next_cursor"].as_str().unwrap());
    assert_eq!(names(&g.call(Method::GET, &path, MASTER, None).await.1), ["charlie", "delta"]);
    let (_, first) = list("/admin/v1/keys?sort=name&order=desc&limit=3").await;
    let path = format!("/admin/v1/keys?sort=name&order=desc&limit=3&cursor={}", first["next_cursor"].as_str().unwrap());
    assert_eq!(names(&g.call(Method::GET, &path, MASTER, None).await.1), ["Alpha"]);

    // A key with no expiry counts as expiring last, however the list is paged.
    let (_, by_expiry) = list("/admin/v1/keys?sort=expires_at&limit=3").await;
    let path = format!("/admin/v1/keys?sort=expires_at&limit=3&cursor={}", by_expiry["next_cursor"].as_str().unwrap());
    assert_eq!(names(&g.call(Method::GET, &path, MASTER, None).await.1), ["delta"]);

    assert_eq!(names(&list("/admin/v1/keys?name=ALPHA").await.1), ["Alpha"]);
    // Part of a name, ignoring case; `%` and `_` are only themselves.
    assert_eq!(names(&list("/admin/v1/keys?q=HAR&sort=name").await.1), ["charlie"]);
    assert_eq!(names(&list("/admin/v1/keys?q=a&sort=name").await.1), ["Alpha", "bravo", "charlie", "delta"]);
    assert!(names(&list("/admin/v1/keys?q=%25").await.1).is_empty());
    assert!(names(&list("/admin/v1/keys?q=br_vo").await.1).is_empty());
    let prefix = forever["key_prefix"].as_str().unwrap();
    let path = format!("/admin/v1/keys?prefix={prefix}");
    assert_eq!(names(&g.call(Method::GET, &path, MASTER, None).await.1), ["delta"]);
    assert_eq!(list("/admin/v1/keys?sort=key_hash").await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(list("/admin/v1/keys?order=sideways").await.0, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, all) = list("/admin/v1/keys/names").await;
    assert_eq!(all["data"], json!(["Alpha", "bravo", "charlie", "delta"]));

    // Someone seeing only their own keys sees only those names.
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test"})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user}))).await;
    let own = g.new_key(json!({"user_id": user, "scopes": ["admin"], "name": "mine"})).await;
    assert_eq!(g.call(Method::GET, "/admin/v1/keys/names", &own, None).await.1["data"], json!(["mine"]));
}

#[tokio::test]
async fn expiry_can_be_given_as_a_duration() {
    let g = gateway!();
    let made = g.make("/admin/v1/keys", MASTER, json!({"expires_in": "2h"})).await;
    let expires: chrono::DateTime<chrono::Utc> = made["expires_at"].as_str().unwrap().parse().unwrap();
    let left = expires - chrono::Utc::now();
    assert!(left > chrono::Duration::minutes(115) && left <= chrono::Duration::hours(2), "{left}");

    let path = format!("/admin/v1/keys/{}", id(&made));
    let (s, v) = g.call(Method::PATCH, &path, MASTER, Some(json!({"expires_in": "1d"}))).await;
    assert_eq!(s, StatusCode::OK);
    let expires: chrono::DateTime<chrono::Utc> = v["expires_at"].as_str().unwrap().parse().unwrap();
    assert!(expires - chrono::Utc::now() > chrono::Duration::hours(23));

    for bad in [json!({"expires_in": "soon"}), json!({"expires_in": "1d", "expires_in_secs": 60})] {
        assert_eq!(g.call(Method::POST, "/admin/v1/keys", MASTER, Some(bad)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[tokio::test]
async fn existing_secrets_can_be_brought_in() {
    let g = gateway!();
    let secret = lv_store::keys::generate().plaintext;
    let made = g.make("/admin/v1/keys", MASTER, json!({"key": secret})).await;
    assert_eq!(made["key"], secret.as_str());
    assert_eq!(g.chat(&secret, "gpt").await.0, StatusCode::OK);
    let (s, v) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"key": "sk-lv-weak"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!v.to_string().contains("sk-lv-weak"), "a rejected secret is not repeated");
    assert_eq!(
        g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"key": secret}))).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn keys_can_arrive_in_a_configured_header() {
    let g = gateway!("  key_headers: [X-Internal-Key]\n", "");
    let key = g.new_key(json!({})).await;
    let body = json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]});
    let send = |header: &'static str, key: String, body: Value| {
        g.client.post(format!("{}/v1/chat/completions", g.base)).header(header, key).json(&body).send()
    };
    assert_eq!(send("x-internal-key", key.clone(), body.clone()).await.unwrap().status(), StatusCode::OK);
    assert_eq!(send("x-other-key", key, body).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------------------------
// Users, customers, teams and the audit log
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn access_groups_from_the_config_file_work_in_allow_lists() {
    let g = gateway!();
    let (s, groups) = g.call(Method::GET, "/admin/v1/model_access_groups", MASTER, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(groups["data"], json!([{"name": "everyday", "models": ["gpt", "claude"]}]));
    let (_, models) = g.call(Method::GET, "/admin/v1/models", MASTER, None).await;
    let gpt = models["data"].as_array().unwrap().iter().find(|m| m["model_group"] == "gpt").unwrap();
    assert_eq!((gpt["provider"].as_str(), gpt["access_groups"].clone()), (Some("openai"), json!(["everyday"])));
    assert!(!models.to_string().contains("mock-key"), "settings without credentials");

    let key = g.new_key(json!({"models": ["group:everyday"]})).await;
    assert_eq!(g.chat(&key, "gpt").await.0, StatusCode::OK);
    assert_eq!(g.chat(&key, "claude").await.0, StatusCode::OK);
    assert_eq!(g.chat(&key, "us-only").await.0, StatusCode::FORBIDDEN);
    let (s, _) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["group:unheard-of"]}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // A group within a team's ceiling can be used under it; one beyond it cannot.
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "models": ["gpt"]})).await);
    let (s, _) = g
        .call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"team_id": team, "models": ["group:everyday"]})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_users_model_list_limits_all_their_keys() {
    let g = gateway!();
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test"})).await);
    let key = g.new_key(json!({"user_id": user})).await;
    assert_eq!(g.chat(&key, "claude").await.0, StatusCode::OK);
    let path = format!("/admin/v1/users/{user}");
    let (s, v) = g.call(Method::PATCH, &path, MASTER, Some(json!({"models": ["gpt"]}))).await;
    assert_eq!((s, v["models"].clone()), (StatusCode::OK, json!(["gpt"])));
    assert_eq!(g.chat(&key, "claude").await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.chat(&key, "gpt").await.0, StatusCode::OK);

    // People can be found by part of a name or address, within what the caller sees.
    g.make("/admin/v1/users", MASTER, json!({"email": "someone@other.test", "name": "Rosalind"})).await;
    let found = |q: &'static str| g.call(Method::GET, q, MASTER, None);
    assert_eq!(found("/admin/v1/users?q=OTHER.test").await.1["data"].as_array().unwrap().len(), 1);
    assert_eq!(found("/admin/v1/users?q=rosal").await.1["data"].as_array().unwrap().len(), 1);
    assert_eq!(found("/admin/v1/users?q=nobody").await.1["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn new_users_start_with_the_configured_defaults() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let actor = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let team = db.store.create_team(&actor, None, "Everyone", vec![], json!({})).await.unwrap();
    let auth = format!(
        "  default_user:\n    models: [gpt]\n    teams: [\"{}\"]\n    grants:\n      - {{role: viewer, scope_type: team, scope_id: \"{}\"}}\n",
        team.id, team.id
    );
    let g = Gw::start(db, Options { auth: &auth, top: "", background: false }).await;
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "new@a.test"})).await;
    assert_eq!(user["models"], json!(["gpt"]));
    let uid = id(&user);
    let (_, members) = g.call(Method::GET, &format!("/admin/v1/teams/{}/members", team.id), MASTER, None).await;
    assert_eq!(members["data"][0]["id"].as_str(), Some(uid.as_str()));
    let (_, bindings) = g.call(Method::GET, &format!("/admin/v1/role_bindings?user_id={uid}"), MASTER, None).await;
    assert_eq!(bindings["data"][0]["role_id"], "viewer");
}

#[tokio::test]
async fn customers_can_be_limited_to_regions() {
    let g = gateway!();
    let eu =
        g.make("/admin/v1/customers", MASTER, json!({"external_id": "eu-customer", "allowed_regions": ["eu-*"]})).await;
    let key = g.new_key(json!({})).await;
    let ask = |model: &'static str, user: &'static str| {
        let body = json!({"model": model, "user": user, "messages": [{"role": "user", "content": "hi"}]});
        g.call(Method::POST, "/v1/chat/completions", &key, Some(body))
    };
    assert_eq!(ask("eu-only", "eu-customer").await.0, StatusCode::OK);
    let (s, v) = ask("us-only", "eu-customer").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(v.to_string().contains("region"), "{v}");
    // A deployment that states no region could be anywhere, so it does not qualify.
    assert_eq!(ask("nowhere", "eu-customer").await.0, StatusCode::SERVICE_UNAVAILABLE);
    // Others are not limited.
    assert_eq!(ask("us-only", "someone-else").await.0, StatusCode::OK);
    // The limit can be lifted, and applies only to customers.
    let (s, _) = g
        .call(Method::PATCH, &format!("/admin/v1/customers/{}", id(&eu)), MASTER, Some(json!({"allowed_regions": []})))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ask("us-only", "eu-customer").await.0, StatusCode::OK);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let (s, _) = g
        .call(Method::PATCH, &format!("/admin/v1/organizations/{org}"), MASTER, Some(json!({"allowed_regions": ["x"]})))
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn unknown_customers_are_recorded_when_asked() {
    let g = gateway!("  customers: {auto_create: true, default_models: [gpt], default_regions: []}\n", "");
    let key = g.new_key(json!({})).await;
    let ask = |model: &'static str| {
        let body = json!({"model": model, "user": "first-seen", "messages": [{"role": "user", "content": "hi"}]});
        g.call(Method::POST, "/v1/chat/completions", &key, Some(body))
    };
    assert_eq!(ask("gpt").await.0, StatusCode::OK);
    let (_, list) = g.call(Method::GET, "/admin/v1/customers", MASTER, None).await;
    assert_eq!(list["data"][0]["external_id"], "first-seen");
    assert_eq!(ask("claude").await.0, StatusCode::FORBIDDEN, "the defaults apply straight away");
    // Without the setting nothing is recorded.
    let plain = gateway!();
    let key = plain.new_key(json!({})).await;
    let body = json!({"model": "gpt", "user": "x", "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(plain.call(Method::POST, "/v1/chat/completions", &key, Some(body)).await.0, StatusCode::OK);
    let (_, list) = plain.call(Method::GET, "/admin/v1/customers", MASTER, None).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn people_can_join_only_open_teams_in_their_organizations() {
    let g = gateway!();
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Mine"})).await);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "Other"})).await);
    let open =
        |name: &str, org: &str, self_join: bool| json!({"name": name, "organization_id": org, "self_join": self_join});
    let lobby = id(&g.make("/admin/v1/teams", MASTER, open("Lobby", &org, true)).await);
    let closed = id(&g.make("/admin/v1/teams", MASTER, open("Closed", &org, false)).await);
    let foreign = id(&g.make("/admin/v1/teams", MASTER, open("Foreign", &other, true)).await);
    let user = g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test", "organization_id": org})).await;
    let key = g.new_key(json!({"user_id": id(&user), "scopes": ["admin"]})).await;

    let (s, available) = g.call(Method::GET, "/admin/v1/teams/available", &key, None).await;
    assert_eq!(s, StatusCode::OK);
    let names: Vec<&str> = available["data"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Lobby"]);
    assert!(!available.to_string().contains("models"), "joining shows no more than it must");

    let join = |team: &str| format!("/admin/v1/teams/{team}/members:join");
    assert_eq!(g.call(Method::POST, &join(&closed), &key, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::POST, &join(&foreign), &key, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::POST, &join(&lobby), &key, None).await.0, StatusCode::NO_CONTENT);
    let (_, members) = g.call(Method::GET, &format!("/admin/v1/teams/{lobby}/members"), MASTER, None).await;
    assert_eq!(members["data"].as_array().unwrap().len(), 1);
    // Membership alone brings no authority over the team.
    assert_eq!(g.call(Method::GET, &format!("/admin/v1/teams/{lobby}"), &key, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.call(Method::GET, "/admin/v1/teams/available", &key, None).await.1["data"].as_array().unwrap().len(),
        0
    );
    // Opening a team is the organization's call, not the team's own admin's.
    let team_admin = id(&g.make("/admin/v1/users", MASTER, json!({"email": "t@a.test", "organization_id": org})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{closed}/members"), MASTER, Some(json!({"user_id": team_admin})))
        .await;
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": team_admin, "role": "admin", "scope_type": "team", "scope_id": closed}),
    )
    .await;
    let admin_key = g.new_key(json!({"user_id": team_admin, "scopes": ["admin"]})).await;
    let open_it = json!({"self_join": true});
    let path = format!("/admin/v1/teams/{closed}");
    assert_eq!(g.call(Method::PATCH, &path, &admin_key, Some(open_it.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.call(Method::PATCH, &path, MASTER, Some(open_it)).await.1["self_join"], true);
}

#[tokio::test]
async fn audit_entries_hold_no_secrets() {
    let g = gateway!("", "audit: {redact_fields: [internal_ref]}\n");
    let made = g
        .make(
            "/admin/v1/organizations",
            MASTER,
            json!({"name": "O", "metadata": {
                "api_key": "plain-value-1", "nested": {"client_secret": "plain-value-2", "access_token": "plain-value-3"},
                "internal_ref": "plain-value-4", "max_input_tokens": 12, "contact": "kept"
            }}),
        )
        .await;
    let (_, audit) = g
        .call(Method::GET, &format!("/admin/v1/audit?object_type=organization&object_id={}", id(&made)), MASTER, None)
        .await;
    let entry = &audit["data"][0];
    let text = entry.to_string();
    for secret in ["plain-value-1", "plain-value-2", "plain-value-3", "plain-value-4"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let metadata = &entry["after"]["metadata"];
    assert_eq!(metadata["api_key"], "[redacted]");
    assert_eq!(metadata["nested"]["access_token"], "[redacted]");
    assert_eq!(metadata["internal_ref"], "[redacted]");
    assert_eq!(metadata["max_input_tokens"], 12, "only whole words count");
    assert_eq!(metadata["contact"], "kept");

    // One entry by id, within what the caller may see.
    let entry_id = entry["id"].as_i64().unwrap();
    let (s, one) = g.call(Method::GET, &format!("/admin/v1/audit/{entry_id}"), MASTER, None).await;
    assert_eq!((s, one["action"].as_str()), (StatusCode::OK, Some("organizations.create")));
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "P"})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test", "organization_id": other_org})).await);
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": user, "role": "admin", "scope_type": "organization", "scope_id": other_org}),
    )
    .await;
    let outsider = g.new_key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let (s, _) = g.call(Method::GET, &format!("/admin/v1/audit/{entry_id}"), &outsider, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------------------------
// Mail
// ---------------------------------------------------------------------------------------------

/// Enough of an SMTP server to receive what the gateway sends.
#[derive(Clone, Default)]
struct Inbox(Arc<Mutex<Vec<String>>>);

impl Inbox {
    fn messages(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    async fn wait_for(&self, count: usize) -> Vec<String> {
        for _ in 0..200 {
            let messages = self.messages();
            if messages.len() >= count {
                return messages;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("expected {count} messages, got {:?}", self.messages());
    }
}

async fn start_smtp() -> (u16, Inbox) {
    let inbox = Inbox::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = inbox.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let shared = shared.clone();
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 test ESMTP\r\n").await.unwrap();
                let mut in_data = false;
                let mut message = String::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    if in_data {
                        if line == "." {
                            in_data = false;
                            shared.0.lock().unwrap().push(std::mem::take(&mut message));
                            write.write_all(b"250 ok\r\n").await.unwrap();
                        } else {
                            message.push_str(&line);
                            message.push('\n');
                        }
                        continue;
                    }
                    let upper = line.to_uppercase();
                    if upper.starts_with("DATA") {
                        in_data = true;
                        write.write_all(b"354 go\r\n").await.unwrap();
                    } else if upper.starts_with("QUIT") {
                        write.write_all(b"221 bye\r\n").await.unwrap();
                        break;
                    } else {
                        write.write_all(b"250 ok\r\n").await.unwrap();
                    }
                }
            });
        }
    });
    (port, inbox)
}

fn mail_config(port: u16) -> String {
    format!(
        "server: {{public_url: \"https://gw.test\"}}\nemail: {{host: 127.0.0.1, port: {port}, tls: none, from: \"LLMVega <lv@gw.test>\"}}\n"
    )
}

/// Quoted-printable bodies wrap long lines; this reads a token back out of one.
fn unwrapped(message: &str) -> String {
    message.replace("=\n", "").replace("=3D", "=")
}

fn token_after(message: &str, marker: &str) -> String {
    let text = unwrapped(message);
    let at = text.find(marker).unwrap_or_else(|| panic!("no {marker} in {text}"));
    text[at + marker.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect()
}

#[tokio::test]
async fn invitations_can_be_mailed() {
    let (port, inbox) = start_smtp().await;
    let g = gateway!("", &mail_config(port));
    let made = g.make("/admin/v1/invitations", MASTER, json!({"email": "new@a.test"})).await;
    assert_eq!(made["email_sent"], true);
    let mail = inbox.wait_for(1).await;
    assert!(mail[0].contains("new@a.test") && mail[0].contains("You have been invited"), "{}", mail[0]);
    let token = token_after(&mail[0], "accept-invitation?token=");
    assert_eq!(token, made["token"].as_str().unwrap(), "the mailed link is the real one");
    assert!(unwrapped(&mail[0]).contains("https://gw.test/accept-invitation"));

    let unsent = g.make("/admin/v1/invitations", MASTER, json!({"email": "b@a.test", "send_email": false})).await;
    assert_eq!(unsent["email_sent"], false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(inbox.messages().len(), 1);
}

#[tokio::test]
async fn the_configuration_is_shown_without_its_secrets_and_mail_can_be_tried() {
    let (port, inbox) = start_smtp().await;
    let g = gateway!("", &mail_config(port));
    let (status, v) = g.call(Method::GET, "/admin/v1/config", MASTER, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(!text.contains(MASTER) && !text.contains(PEPPER), "no secret written into the file is shown: {text}");
    assert_eq!(v["file"]["auth"]["master_key"], "(hidden)");
    assert_eq!(v["file"]["auth"]["key_cache_ttl_secs"], 300, "and everything else is as written");
    assert_eq!(v["file"]["model_groups"][0]["name"], "gpt");
    assert_eq!(v["file"]["model_groups"][0]["deployments"][0]["api_key"], "(hidden)");
    let password =
        g.url.split_once("://").and_then(|(_, rest)| rest.split_once('@')).and_then(|(user, _)| user.split_once(':'));
    if let Some((_, password)) = password {
        assert!(!text.contains(&format!(":{password}@")), "nor the database's password");
        assert!(v["file"]["database"]["url"].as_str().unwrap().contains(":(hidden)@"));
    }
    assert_eq!(v["email_configured"], true);
    assert_eq!(v["changed_while_running"], json!([]));

    // What is saved while running, which the file does not show, is listed with it.
    let (status, _) = g
        .call(
            Method::PUT,
            "/admin/v1/pricing/overrides",
            MASTER,
            Some(json!({"provider": "openai", "model": "mock-gpt", "prices": {"input_cost_per_token": "0.000001"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = g.call(Method::GET, "/admin/v1/config", MASTER, None).await;
    assert_eq!(v["changed_while_running"][0]["area"], "prices");
    assert_eq!(v["changed_while_running"][0]["count"], 1);
    assert_eq!(v["changed_while_running"][0]["replaces_file"], false);

    // Only for those who may read the instance's audit log.
    let key = g.new_key(json!({})).await;
    let (status, _) = g.call(Method::GET, "/admin/v1/config", &key, None).await;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status}");

    // A test message goes to the address given, and only there.
    let (status, sent) = g.call(Method::POST, "/admin/v1/email/test", MASTER, Some(json!({"to": "ops@a.test"}))).await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    assert_eq!(sent["sent"], true);
    let mail = inbox.wait_for(1).await;
    assert!(mail[0].contains("ops@a.test") && mail[0].contains("Test message"), "{}", mail[0]);
    let (status, _) = g.call(Method::POST, "/admin/v1/email/test", MASTER, Some(json!({"to": "not an address"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = g.call(Method::POST, "/admin/v1/email/test", &key, Some(json!({"to": "ops@a.test"}))).await;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status}");
    assert_eq!(inbox.messages().len(), 1);

    // Without mail, it says so.
    let plain = gateway!();
    let (status, _) = plain.call(Method::POST, "/admin/v1/email/test", MASTER, Some(json!({"to": "ops@a.test"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, v) = plain.call(Method::GET, "/admin/v1/config", MASTER, None).await;
    assert_eq!(v["email_configured"], false);
}

#[tokio::test]
async fn the_debugger_shows_each_provider_request_without_sending_it_or_its_credentials() {
    let g = gateway!();
    let request = json!({
        "model": "claude",
        "messages": [{"role": "system", "content": "Be brief."}, {"role": "user", "content": "Hello"}],
        "response_format": {"type": "json_object"},
        "tags": ["routing-hint"],
        "stream": true,
    });
    let before = g.mock.state.requests().len();
    let (status, v) =
        g.call(Method::POST, "/admin/v1/debug/transform", MASTER, Some(json!({"request": request}))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(g.mock.state.requests().len(), before, "nothing is sent");
    let text = v.to_string();
    assert!(!text.contains("mock-key"), "no credential is shown: {text}");
    let d = &v["deployments"][0];
    assert_eq!(d["provider"], "anthropic");
    assert_eq!(d["model"], "mock-claude");
    assert_eq!(d["method"], "POST");
    assert!(d["url"].as_str().unwrap().ends_with("/v1/messages"), "{d}");
    let headers: Vec<(String, String)> = serde_json::from_value(d["headers"].clone()).unwrap();
    let key = headers.iter().find(|(k, _)| k == "x-api-key").expect("the key's header is listed");
    assert_eq!(key.1, "(hidden)");
    assert!(headers.iter().any(|(k, v)| k == "anthropic-version" && v != "(hidden)"), "plain headers are shown");
    // As the provider takes it: the system prompt apart, the routing hint gone, streaming kept.
    assert_eq!(d["body"]["model"], "mock-claude");
    assert_eq!(d["body"]["system"], "Be brief.");
    assert_eq!(d["body"]["stream"], true);
    assert!(d["body"].get("tags").is_none(), "{d}");
    assert!(d["dropped"].as_array().unwrap().iter().any(|x| x == "response_format.json_object"), "{d}");

    let (status, _) = g
        .call(
            Method::POST,
            "/admin/v1/debug/transform",
            MASTER,
            Some(json!({"request": {"model": "no-such", "messages": []}})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) =
        g.call(Method::POST, "/admin/v1/debug/transform", MASTER, Some(json!({"request": "not a request"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let key = g.new_key(json!({})).await;
    let (status, _) = g.call(Method::POST, "/admin/v1/debug/transform", &key, Some(json!({"request": request}))).await;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status}");
}

#[tokio::test]
async fn the_model_hub_lists_what_models_can_do_and_cost_and_may_be_public() {
    let Some(db) = TestDb::new().await else { return };
    let (g, _mock) =
        priced_gateway(&db, "pricing: {margins: {openai: \"0.1\"}}\nmodel_hub: {public: true, hide: [\"unl*\"]}").await;
    let (status, v) = g.call(Method::GET, "/admin/v1/model_hub", MASTER, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["public"], true);
    let model = |v: &Value, name: &str| v["data"].as_array().unwrap().iter().find(|m| m["name"] == name).cloned();
    let mini = model(&v, "mini").unwrap();
    assert_eq!(mini["mode"], "chat");
    assert_eq!(mini["providers"], json!(["openai"]));
    assert_eq!(mini["deployments"], 1);
    assert_eq!(mini["max_input_tokens"], 128000);
    // The catalog's price, with the margin added: what a caller is charged.
    assert_eq!(mini["input_per_million"], "0.165");
    assert_eq!(mini["output_per_million"], "0.66");
    assert!(mini["supports"].as_array().unwrap().iter().any(|s| s == "vision"));
    // A base model's price and capabilities serve a tuned model named after it.
    assert_eq!(model(&v, "mine").unwrap()["input_per_million"], "0.165");
    assert_eq!(model(&v, "custom").unwrap()["input_per_million"], "1100");
    let unlisted = model(&v, "unlisted").unwrap();
    assert!(unlisted["input_per_million"].is_null() && unlisted["supports"] == json!([]));

    // Anyone may read the public one, without what it hides or how the gateway is arranged.
    let resp = g.client.get(format!("{}/public/model_hub", g.base)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let public: Value = resp.json().await.unwrap();
    assert!(model(&public, "unlisted").is_none());
    assert_eq!(model(&public, "mini").unwrap()["input_per_million"], "0.165");
    assert_eq!(model(&public, "mini").unwrap()["deployments"], 0);

    // A key for calling models only cannot read it at the admin address.
    let key = g.new_key(json!({})).await;
    let (status, _) = g.call(Method::GET, "/admin/v1/model_hub", &key, None).await;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status}");

    // Not public unless the file says so.
    let plain = gateway!();
    let resp = plain.client.get(format!("{}/public/model_hub", plain.base)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let (_, v) = plain.call(Method::GET, "/admin/v1/model_hub", MASTER, None).await;
    assert_eq!(v["public"], false);
}

#[tokio::test]
async fn a_dead_mail_server_does_not_lose_the_invitation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let g = gateway!("", &mail_config(port));
    let made = g.make("/admin/v1/invitations", MASTER, json!({"email": "new@a.test"})).await;
    assert_eq!(made["email_sent"], false);
    assert!(made["token"].is_string(), "the inviter can still pass it on");
}

#[tokio::test]
async fn forgotten_passwords_are_mailed_without_revealing_accounts() {
    let (port, inbox) = start_smtp().await;
    let g = gateway!("  session: {secure_cookie: false}\n", &mail_config(port));
    let invite = g.make("/admin/v1/invitations", MASTER, json!({"email": "a@a.test", "send_email": false})).await;
    let accept = format!("/auth/invitations/{}/accept", invite["token"].as_str().unwrap());
    let old_password = "correct horse battery staple";
    let resp =
        g.client.post(format!("{}{accept}", g.base)).json(&json!({"password": old_password})).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let forgot = |email: &'static str| {
        g.client.post(format!("{}/auth/password/forgot", g.base)).json(&json!({"email": email})).send()
    };
    // An account, and no such account, get the same answer.
    assert_eq!(forgot("nobody@a.test").await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(forgot("a@a.test").await.unwrap().status(), StatusCode::ACCEPTED);
    let mail = inbox.wait_for(1).await;
    assert!(mail[0].contains("a@a.test"), "only the real account gets mail: {}", mail[0]);
    let token = token_after(&mail[0], "reset-password?token=");

    let new_password = "another long passphrase here";
    let reset = |token: String, password: &'static str| {
        g.client
            .post(format!("{}/auth/password/reset", g.base))
            .json(&json!({"token": token, "new_password": password}))
            .send()
    };
    assert_eq!(reset(token.clone(), new_password).await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(reset(token, "yet another long passphrase").await.unwrap().status(), StatusCode::BAD_REQUEST);
    let login = |password: &'static str| {
        g.client.post(format!("{}/auth/login", g.base)).json(&json!({"email": "a@a.test", "password": password})).send()
    };
    assert_eq!(login(new_password).await.unwrap().status(), StatusCode::OK);
    assert_eq!(login(old_password).await.unwrap().status(), StatusCode::UNAUTHORIZED);

    // It cannot be used to flood someone's inbox.
    // Not by asking all at once either. One was sent above, and the limit is three.
    futures::future::join_all((0..20).map(|_| forgot("a@a.test"))).await;
    // Everything here shares one thread with the mail server, and other tests the disk, so this can take a while.
    let started = std::time::Instant::now();
    while inbox.messages().len() < 3 && started.elapsed() < Duration::from_secs(45) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(inbox.messages().len(), 3, "as many as are allowed");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(inbox.messages().len(), 3, "and no more than that");

    // Without mail configured, it says so rather than pretending.
    let plain = gateway!();
    let resp = plain
        .client
        .post(format!("{}/auth/password/forgot", plain.base))
        .json(&json!({"email": "a@a.test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn owners_are_warned_once_before_a_key_expires() {
    let (port, inbox) = start_smtp().await;
    let g = gateway!("  key_expiry_alert_days: 7\n", &mail_config(port));
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "owner@a.test"})).await);
    let soon = g.make("/admin/v1/keys", MASTER, json!({"name": "soon", "user_id": user, "expires_in": "3d"})).await;
    g.make("/admin/v1/keys", MASTER, json!({"name": "later", "user_id": user, "expires_in": "30d"})).await;
    g.make("/admin/v1/keys", MASTER, json!({"name": "never", "user_id": user})).await;
    lv_gateway::run_key_maintenance(&g.state).await;
    let mail = inbox.wait_for(1).await;
    assert!(mail[0].contains("owner@a.test") && mail[0].contains("soon"), "{}", mail[0]);
    let prefix = soon["key_prefix"].as_str().unwrap();
    assert!(mail[0].contains(prefix), "{}", mail[0]);
    assert!(!mail[0].contains("later") && !mail[0].contains("never"), "{}", mail[0]);

    lv_gateway::run_key_maintenance(&g.state).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(inbox.messages().len(), 1, "once per key");

    // Giving it a new date starts over.
    let path = format!("/admin/v1/keys/{}", id(&soon));
    g.call(Method::PATCH, &path, MASTER, Some(json!({"expires_in": "2d"}))).await;
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(inbox.wait_for(2).await.len(), 2);
}

// ---------------------------------------------------------------------------------------------
// Scheduled rotation
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Receiver {
    events: Mutex<Vec<(HeaderMap, String)>>,
    refuse: std::sync::atomic::AtomicBool,
}

async fn receive(
    State(r): State<Arc<Receiver>>,
    headers: HeaderMap,
    body: String,
) -> (axum::http::StatusCode, Json<Value>) {
    r.events.lock().unwrap().push((headers, body));
    if r.refuse.load(std::sync::atomic::Ordering::SeqCst) {
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})))
    } else {
        (axum::http::StatusCode::OK, Json(json!({})))
    }
}

async fn start_receiver() -> (String, Arc<Receiver>) {
    let receiver = Arc::new(Receiver::default());
    let app = Router::new().route("/keys", post(receive)).with_state(receiver.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/keys", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, receiver)
}

#[tokio::test]
async fn keys_rotate_on_schedule_and_only_once_delivered() {
    let (url, receiver) = start_receiver().await;
    let auth = format!("  key_rotation: {{webhook_url: \"{url}\", signing_secret: {SIGNING}}}\n");
    let g = gateway!(&auth, "");
    let made = g
        .make("/admin/v1/keys", MASTER, json!({"name": "svc", "rotation_interval": "30d", "rotation_grace": "1h"}))
        .await;
    let (key_id, old) = (id(&made), made["key"].as_str().unwrap().to_string());
    assert_eq!(made["rotation_interval_secs"], 30 * 86_400);
    assert!(made["next_rotation_at"].is_string());

    // Not due yet: nothing happens.
    lv_gateway::run_key_maintenance(&g.state).await;
    assert!(receiver.events.lock().unwrap().is_empty());

    // Due, but the receiver refuses: the old secret keeps working and the key is not rotated.
    g.as_system(&format!("UPDATE api_keys SET next_rotation_at = now() - interval '1 minute' WHERE id = '{key_id}'"))
        .await;
    receiver.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(receiver.events.lock().unwrap().len(), 1);
    let (_, after) = g.call(Method::GET, &format!("/admin/v1/keys/{key_id}"), MASTER, None).await;
    assert_eq!(after["rotation_count"], 0);
    assert_eq!(g.chat(&old, "gpt").await.0, StatusCode::OK);
    // Nor is it retried at once: other instances, and the receiver, get a pause.
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(receiver.events.lock().unwrap().len(), 1);

    // Accepted: the new secret works, the old one lasts the grace period, and the next is scheduled.
    g.as_system(&format!("UPDATE api_keys SET next_rotation_at = now() - interval '1 minute' WHERE id = '{key_id}'"))
        .await;
    receiver.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    // A claim skips rows locked at that moment, as the row is while its first use is being noted, and
    // the next pass picks it up. So as the scheduler would, this goes round again.
    for _ in 0..100 {
        lv_gateway::run_key_maintenance(&g.state).await;
        if receiver.events.lock().unwrap().len() > 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (headers, body) = receiver.events.lock().unwrap().last().unwrap().clone();
    let event: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(event["key_id"].as_str(), Some(key_id.as_str()));
    let new = event["key"].as_str().unwrap().to_string();
    assert_ne!(new, old);
    assert!(event["previous_key_valid_until"].is_string());
    assert_eq!(g.chat(&new, "gpt").await.0, StatusCode::OK);
    assert_eq!(g.chat(&old, "gpt").await.0, StatusCode::OK, "still in its grace period");
    let (_, after) = g.call(Method::GET, &format!("/admin/v1/keys/{key_id}"), MASTER, None).await;
    assert_eq!(after["rotation_count"], 1);
    let next: chrono::DateTime<chrono::Utc> = after["next_rotation_at"].as_str().unwrap().parse().unwrap();
    assert!(next - chrono::Utc::now() > chrono::Duration::days(29));

    // The receiver can tell it came from here.
    let timestamp: i64 = headers["x-llmvega-timestamp"].to_str().unwrap().parse().unwrap();
    let signed = hex::encode(lv_store::keys::hash(SIGNING.as_bytes(), &format!("{timestamp}.{body}")));
    assert_eq!(headers["x-llmvega-signature"], signed.as_str());

    // The secret goes to the receiver and nowhere else.
    let (_, audit) = g.call(Method::GET, &format!("/admin/v1/audit?object_id={key_id}"), MASTER, None).await;
    assert!(!audit.to_string().contains(&new));
    assert!(audit.to_string().contains("keys.rotate"));

    // A schedule can be stopped; a blocked key is left alone.
    let path = format!("/admin/v1/keys/{key_id}");
    let (s, stopped) = g.call(Method::PATCH, &path, MASTER, Some(json!({"rotation_interval": null}))).await;
    assert_eq!((s, stopped["next_rotation_at"].clone()), (StatusCode::OK, Value::Null));
    let blocked = g.make("/admin/v1/keys", MASTER, json!({"rotation_interval": "1h"})).await;
    g.call(Method::POST, &format!("/admin/v1/keys/{}:block", id(&blocked)), MASTER, None).await;
    g.as_system(
        "UPDATE api_keys SET next_rotation_at = now() - interval '1 minute' WHERE next_rotation_at IS NOT NULL",
    )
    .await;
    let before = receiver.events.lock().unwrap().len();
    lv_gateway::run_key_maintenance(&g.state).await;
    assert_eq!(receiver.events.lock().unwrap().len(), before);
}

#[tokio::test]
async fn schedules_need_somewhere_to_send_the_secret() {
    let g = gateway!();
    let (s, v) = g.call(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"rotation_interval": "30d"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["detail"].as_str().unwrap().contains("auth.key_rotation"));
    let (url, _) = start_receiver().await;
    let auth = format!("  key_rotation: {{webhook_url: \"{url}\", signing_secret: {SIGNING}}}\n");
    let g = gateway!(&auth, "");
    for bad in [
        json!({"rotation_interval": "5m"}),
        json!({"rotation_interval": "2h", "rotation_grace": "3h"}),
        json!({"rotation_grace": "1h"}),
    ] {
        assert_eq!(g.call(Method::POST, "/admin/v1/keys", MASTER, Some(bad)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // Owners may not set one on their own key; it changes how the key is delivered.
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test"})).await);
    let own = g
        .make("/admin/v1/keys", MASTER, json!({"user_id": user, "scopes": ["admin:keys:write", "admin:keys:read"]}))
        .await;
    let path = format!("/admin/v1/keys/{}", id(&own));
    let (s, _) =
        g.call(Method::PATCH, &path, own["key"].as_str().unwrap(), Some(json!({"rotation_interval": "30d"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------------------------
// Models teams bring themselves
// ---------------------------------------------------------------------------------------------

struct Teams {
    a: String,
    b: String,
    key_a: String,
    key_b: String,
}

async fn two_teams(g: &Gw) -> Teams {
    let a = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "A"})).await);
    let b = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "B"})).await);
    let key_a = g.new_key(json!({"team_id": a})).await;
    let key_b = g.new_key(json!({"team_id": b})).await;
    Teams { a, b, key_a, key_b }
}

fn allow_mock(g_base: &str) -> String {
    format!("team_models: {{allowed_api_bases: [\"{g_base}\"]}}\n")
}

#[tokio::test]
async fn team_models_are_isolated_to_their_team() {
    // The mock is started before the gateway it is allow-listed in, so the gateway gets its own.
    let own_mock = MockProvider::start("team-secret-key").await;
    let top = allow_mock(&own_mock.openai_base());
    let g = gateway!("", &top);
    let t = two_teams(&g).await;
    let body = json!({"name": "our-model", "provider": "openai", "model": "upstream-name", "api_base": own_mock.openai_base(), "api_key": "team-secret-key"});
    let model = g.make(&format!("/admin/v1/teams/{}/models", t.a), MASTER, body).await;
    assert_eq!(model["has_api_key"], true);
    assert!(!model.to_string().contains("team-secret-key"), "credentials are never returned");

    // The team reaches it, on its own credentials.
    let (s, v) = g.chat(&t.key_a, "our-model").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let last = own_mock.state.requests().last().unwrap().clone();
    assert_eq!(last.body["model"], "upstream-name");

    // Nobody else does, under any name: not the other team, not a key with no team, not the master key.
    let private = format!("team:{}/our-model", t.a);
    let no_team = g.new_key(json!({})).await;
    for key in [t.key_b.as_str(), no_team.as_str(), MASTER] {
        assert_eq!(g.chat(key, "our-model").await.0, StatusCode::NOT_FOUND, "the plain name");
    }
    for key in [t.key_a.as_str(), t.key_b.as_str(), no_team.as_str(), MASTER] {
        let (s, v) = g.chat(key, &private).await;
        assert!(matches!(s, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND), "{s}: {v}");
    }
    assert_eq!(own_mock.state.requests().len(), 1, "none of those reached the team's provider");
    // Named as a fallback, it is out of reach as well.
    let body = json!({"model": "gpt", "fallbacks": [private], "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(g.call(Method::POST, "/v1/chat/completions", &t.key_b, Some(body)).await.0, StatusCode::FORBIDDEN);

    // It shows in the team's list of models, and only there.
    let listed = |v: Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect()
    };
    let in_a_list = listed(g.call(Method::GET, "/v1/models", &t.key_a, None).await.1);
    assert!(in_a_list.contains(&"our-model".to_string()), "{in_a_list:?}");
    let in_b_list = listed(g.call(Method::GET, "/v1/models", &t.key_b, None).await.1);
    assert!(!in_b_list.contains(&"our-model".to_string()), "{in_b_list:?}");
    let (_, health) = g.call(Method::GET, "/admin/v1/deployments/health", MASTER, None).await;
    assert!(!health.to_string().contains("our-model"), "nor among the deployment's own");

    // The other team cannot read or change it through the API.
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "admin-b@a.test"})).await);
    g.call(Method::POST, &format!("/admin/v1/teams/{}/members", t.b), MASTER, Some(json!({"user_id": user}))).await;
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": user, "role": "admin", "scope_type": "team", "scope_id": t.b}),
    )
    .await;
    let admin_b = g.new_key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let in_a = format!("/admin/v1/teams/{}/models/{}", t.a, id(&model));
    assert_eq!(g.call(Method::GET, &in_a, &admin_b, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::DELETE, &in_a, &admin_b, None).await.0, StatusCode::NOT_FOUND);
    // Asking for it through their own team does not find it either.
    let through_b = format!("/admin/v1/teams/{}/models/{}", t.b, id(&model));
    assert_eq!(g.call(Method::GET, &through_b, &admin_b, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::GET, &in_a, MASTER, None).await.0, StatusCode::OK);

    // Credentials are unreadable in the database, and absent from the audit log.
    let mut tx = g.db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secrets FROM team_models").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(!stored.windows(15).any(|w| w == b"team-secret-key"));
    let (_, audit) = g.call(Method::GET, &format!("/admin/v1/audit?object_id={}", id(&model)), MASTER, None).await;
    assert!(audit.to_string().contains("team_models.create") && !audit.to_string().contains("team-secret-key"));

    // A replaced key takes effect, and removal ends access.
    let (s, _) = g.call(Method::PATCH, &in_a, MASTER, Some(json!({"api_key": "wrong-now"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(g.chat(&t.key_a, "our-model").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(g.call(Method::DELETE, &in_a, MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(g.chat(&t.key_a, "our-model").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn teams_cannot_aim_the_gateway_anywhere_or_borrow_its_credentials() {
    let g = gateway!();
    let t = two_teams(&g).await;
    let path = format!("/admin/v1/teams/{}/models", t.a);
    let attempt = |body: Value| g.call(Method::POST, &path, MASTER, Some(body));
    let refused = |what: &'static str, resp: (StatusCode, Value)| {
        assert!(
            matches!(resp.0, StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT),
            "{what}: {} {}",
            resp.0,
            resp.1
        );
    };
    let base = |extra: Value| {
        let mut b = json!({"name": "m", "provider": "openai", "model": "x", "api_key": "k"});
        b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        b
    };
    for target in ["http://169.254.169.254/latest", "http://localhost:5432", "https://internal.corp", "http://10.0.0.1"]
    {
        refused("an address not allowed", attempt(base(json!({"api_base": target}))).await);
    }
    refused("no credentials of its own", attempt(json!({"name": "m", "provider": "openai", "model": "x"})).await);
    refused(
        "the machine's AWS role",
        attempt(json!({"name": "m", "provider": "bedrock", "model": "x", "region": "us-east-1"})).await,
    );
    refused(
        "the machine's Google identity",
        attempt(json!({"name": "m", "provider": "vertex_ai", "model": "x", "api_key": "k"})).await,
    );
    for name in ["aws_profile_name", "aws_shared_credentials_file", "aws_web_identity_token_file", "vertex_credentials"]
    {
        refused("a file or profile on the gateway", attempt(base(json!({"credentials": {name: "/etc/passwd"}}))).await);
    }
    refused(
        "a provider listening on this machine",
        attempt(json!({"name": "m", "provider": "ollama", "model": "x", "api_key": "k"})).await,
    );
    refused("no such provider", attempt(json!({"name": "m", "provider": "nope", "model": "x", "api_key": "k"})).await);
    refused("a host smuggled in a region", attempt(base(json!({"region": "evil.example/#"}))).await);
    refused("a path smuggled in a model", attempt(base(json!({"model": "../../v1/keys"}))).await);
    refused("taking over a model everyone uses", attempt(base(json!({"name": "gpt"}))).await);
    refused("an internal name", attempt(base(json!({"name": "team:x/y"}))).await);
    refused("a pattern", attempt(base(json!({"name": "all*"}))).await);
    refused("an unknown field", attempt(base(json!({"headers": {"x": "y"}}))).await);
    let (s, _) = attempt(base(json!({"name": "fine"}))).await;
    assert_eq!(s, StatusCode::CREATED);
    refused("the same model twice", attempt(base(json!({"name": "fine"}))).await);

    // The allow-lists above a team still bind: a team model cannot sit outside them.
    let limited = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "L", "models": ["gpt"]})).await);
    let (s, _) = g
        .call(
            Method::POST,
            &format!("/admin/v1/teams/{limited}/models"),
            MASTER,
            Some(base(json!({"name": "outside"}))),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // The operator can turn all of this off, or limit providers.
    let off = gateway!("", "team_models: {enabled: false}\n");
    let t = two_teams(&off).await;
    let (s, _) =
        off.call(Method::POST, &format!("/admin/v1/teams/{}/models", t.a), MASTER, Some(base(json!({})))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let only = gateway!("", "team_models: {allowed_providers: [anthropic]}\n");
    let t = two_teams(&only).await;
    let (s, _) =
        only.call(Method::POST, &format!("/admin/v1/teams/{}/models", t.a), MASTER, Some(base(json!({})))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn only_those_allowed_manage_a_teams_models() {
    let own_mock = MockProvider::start("team-key").await;
    let g = gateway!("", &allow_mock(&own_mock.openai_base()));
    let t = two_teams(&g).await;
    let user_with = |email: &'static str, role: &'static str| {
        let team = t.a.clone();
        let g = &g;
        async move {
            let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": email})).await);
            g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user})))
                .await;
            g.make(
                "/admin/v1/role_bindings",
                MASTER,
                json!({"user_id": user, "role": role, "scope_type": "team", "scope_id": team}),
            )
            .await;
            g.new_key(json!({"user_id": user, "scopes": ["admin"]})).await
        }
    };
    let admin = user_with("admin@a.test", "admin").await;
    let developer = user_with("dev@a.test", "developer").await;
    let path = format!("/admin/v1/teams/{}/models", t.a);
    let body = json!({"name": "ours", "provider": "openai", "model": "x", "api_base": own_mock.openai_base(), "api_key": "team-key"});
    assert_eq!(g.call(Method::POST, &path, &developer, Some(body.clone())).await.0, StatusCode::FORBIDDEN);
    let (s, listed) = g.call(Method::GET, &path, &developer, None).await;
    assert_eq!((s, listed["data"].as_array().unwrap().len()), (StatusCode::OK, 0));
    let made = g.make(&path, &admin, body).await;
    // ETags hold here as on every resource.
    let item = format!("{path}/{}", id(&made));
    let resp = g.client.get(format!("{}{item}", g.base)).bearer_auth(&admin).send().await.unwrap();
    let etag = resp.headers()["etag"].to_str().unwrap().to_string();
    g.call(Method::PATCH, &item, &admin, Some(json!({"weight": 2}))).await;
    let stale =
        g.client.delete(format!("{}{item}", g.base)).bearer_auth(&admin).header("if-match", etag).send().await.unwrap();
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(g.chat(&t.key_a, "ours").await.0, StatusCode::OK, "still there");
}

#[tokio::test]
async fn team_models_reach_other_instances() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let own_mock = MockProvider::start("team-key").await;
    let top = allow_mock(&own_mock.openai_base());
    let options = || Options { auth: "", top: &top, background: true };
    let first = Gw::on_database(&db.url, db.store.clone(), options()).await;
    let second = Gw::on_database(&db.url, db.store.clone(), options()).await;
    let t = two_teams(&first).await;
    // Warm the other instance's cache first, so this also tests that it is cleared.
    assert_eq!(second.chat(&t.key_a, "gpt").await.0, StatusCode::OK);
    let path = format!("/admin/v1/teams/{}/models", t.a);
    let body = json!({"name": "ours", "provider": "openai", "model": "x", "api_base": own_mock.openai_base(), "api_key": "team-key"});
    let made = first.make(&path, MASTER, body).await;
    let mut status = StatusCode::NOT_FOUND;
    for _ in 0..100 {
        status = second.chat(&t.key_a, "ours").await.0;
        if status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, StatusCode::OK, "the other instance serves it without a restart");
    first.call(Method::DELETE, &format!("{path}/{}", id(&made)), MASTER, None).await;
    for _ in 0..100 {
        status = second.chat(&t.key_a, "ours").await.0;
        if status == StatusCode::NOT_FOUND {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, StatusCode::NOT_FOUND);
    // And a new instance starts with what is in the database.
    let again = json!({"name": "again", "provider": "openai", "model": "x", "api_base": own_mock.openai_base(), "api_key": "team-key"});
    first.make(&path, MASTER, again).await;
    let third = Gw::on_database(&first.url, db.store.clone(), Options { auth: "", top: &top, background: false }).await;
    assert_eq!(third.chat(&t.key_a, "again").await.0, StatusCode::OK);
}

/// Someone holding roles on two teams must not reach one team's model through the other's URL. Row
/// security allows both here, so this is the application's check alone.
#[tokio::test]
async fn a_teams_url_reaches_only_that_teams_models() {
    let own_mock = MockProvider::start("team-key").await;
    let g = gateway!("", &allow_mock(&own_mock.openai_base()));
    let t = two_teams(&g).await;
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "both@a.test"})).await);
    for (team, role) in [(&t.a, "viewer"), (&t.b, "admin")] {
        g.call(Method::POST, &format!("/admin/v1/teams/{team}/members"), MASTER, Some(json!({"user_id": user}))).await;
        let binding = json!({"user_id": user, "role": role, "scope_type": "team", "scope_id": team});
        g.make("/admin/v1/role_bindings", MASTER, binding).await;
    }
    let key = g.new_key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let body = json!({"name": "ours", "provider": "openai", "model": "x", "api_base": own_mock.openai_base(), "api_key": "team-key"});
    let made = g.make(&format!("/admin/v1/teams/{}/models", t.a), MASTER, body).await;

    // Admin on B, viewer on A: A's model can be read through A, and changed through neither.
    let through_a = format!("/admin/v1/teams/{}/models/{}", t.a, id(&made));
    let through_b = format!("/admin/v1/teams/{}/models/{}", t.b, id(&made));
    assert_eq!(g.call(Method::GET, &through_a, &key, None).await.0, StatusCode::OK);
    assert_eq!(g.call(Method::GET, &through_b, &key, None).await.0, StatusCode::NOT_FOUND);
    let change = json!({"api_key": "stolen"});
    assert_eq!(g.call(Method::PATCH, &through_b, &key, Some(change.clone())).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::DELETE, &through_b, &key, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.call(Method::PATCH, &through_a, &key, Some(change)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.chat(&t.key_a, "ours").await.0, StatusCode::OK, "its credentials are unchanged");
}

// ---------------------------------------------------------------------------------------------
// Keys protecting stored secrets
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn stored_secrets_can_move_to_a_new_key() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    const K1: &str = "first-key-material-0123456789abcdefgh";
    const K2: &str = "second-key-material-0123456789abcdefg";
    let own_mock = MockProvider::start("team-key").await;
    let allow = allow_mock(&own_mock.openai_base());
    let with = |secrets: String| format!("{allow}{secrets}\n");
    let only_first = with(format!("secrets: {{active: k1, keys: {{k1: {K1}}}}}"));
    let both = with(format!("secrets: {{active: k2, keys: {{k1: {K1}, k2: {K2}}}}}"));
    let only_second = with(format!("secrets: {{active: k2, keys: {{k2: {K2}}}}}"));
    let options = |top: &'static str| Options { auth: "", top, background: false };
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let (only_first, both, only_second) = (leak(only_first), leak(both), leak(only_second));

    let first = Gw::on_database(&db.url, db.store.clone(), options(only_first)).await;
    let t = two_teams(&first).await;
    let path = format!("/admin/v1/teams/{}/models", t.a);
    let body = json!({"name": "ours", "provider": "openai", "model": "x", "api_base": own_mock.openai_base(), "api_key": "team-key"});
    let made = first.make(&path, MASTER, body).await;
    let sso = json!({"id": "corp", "issuer": "https://idp.test", "client_id": "c", "client_secret": "sso-secret", "redirect_uri": "https://gw.test/cb"});
    first.make("/admin/v1/sso_providers", MASTER, sso).await;
    let cache = json!({"enabled": true, "ttl_secs": 77});
    let (status, body) = first.call(Method::PUT, "/admin/v1/cache/settings", MASTER, Some(cache)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let destination = json!({"destination": {"name": "logs", "kind": "webhook", "webhook": {"url": "http://127.0.0.1:9/hook", "headers": {"authorization": "Bearer log-secret"}}}});
    let destination = first.make("/admin/v1/log_destinations", MASTER, destination).await;
    let destination = format!("/admin/v1/log_destinations/{}", destination["id"].as_str().unwrap());
    // A named credential, and a model added at run time with credentials of its own.
    let credential = json!({"name": "shared", "provider": "openai", "api_key": "team-key"});
    first.make("/admin/v1/credentials", MASTER, credential).await;
    let base = own_mock.openai_base();
    first.make("/admin/v1/stored_models", MASTER, json!({"model_group": "via-credential", "provider": "openai", "model": "x", "api_base": base, "credential": "shared"})).await;
    first.make("/admin/v1/stored_models", MASTER, json!({"model_group": "own-secrets", "provider": "openai", "model": "x", "api_base": base, "api_key": "team-key"})).await;
    // A guardrail added here, and one a team asked for that is still waiting.
    let guard =
        json!({"name": "kept", "url": "http://127.0.0.1:9/check", "headers": {"authorization": "Bearer guard-secret"}});
    first.make("/admin/v1/guardrails", MASTER, guard).await;
    let submitted = json!({"team_id": t.a, "guardrail": {"name": "asked", "url": "http://127.0.0.1:9/check", "headers": {"authorization": "Bearer asked-secret"}}});
    let submitted = first.make("/admin/v1/guardrail_submissions", MASTER, submitted).await;
    let stored = || async {
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let v: Vec<u8> = sqlx::query_scalar("SELECT secrets FROM team_models").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    };
    let before = stored().await;
    assert!(before.windows(2).any(|w| w == b"k1"), "a value names the key that opens it");

    // A gateway holding only the new key cannot read them yet, and moving them stops rather than
    // destroying anything.
    let too_early = Gw::on_database(&db.url, db.store.clone(), options(only_second)).await;
    assert_eq!(too_early.chat(&t.key_a, "ours").await.0, StatusCode::NOT_FOUND);
    assert!(lv_gateway::rotate_stored_secrets(&too_early.state).await.is_err());
    assert_eq!(stored().await, before);

    // With both keys it works, and changes nothing a client would see.
    let (_, etag_before) = first.call(Method::GET, &format!("{path}/{}", id(&made)), MASTER, None).await;
    let middle = Gw::on_database(&db.url, db.store.clone(), options(both)).await;
    assert_eq!(middle.chat(&t.key_a, "ours").await.0, StatusCode::OK, "new key active, old one still reads");
    assert_eq!(lv_gateway::rotate_stored_secrets(&middle.state).await.unwrap(), 8);
    assert_ne!(stored().await, before);
    let (_, etag_after) = first.call(Method::GET, &format!("{path}/{}", id(&made)), MASTER, None).await;
    assert_eq!(etag_before["updated_at"], etag_after["updated_at"]);

    // Now the old key can go, and the secrets it protected are out of its reach.
    let after = Gw::on_database(&db.url, db.store.clone(), options(only_second)).await;
    assert_eq!(after.chat(&t.key_a, "ours").await.0, StatusCode::OK);
    assert_eq!(after.chat(MASTER, "via-credential").await.0, StatusCode::OK);
    assert_eq!(after.chat(MASTER, "own-secrets").await.0, StatusCode::OK);
    let providers: Value =
        after.client.get(format!("{}/auth/providers", after.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(providers["oidc"], json!(["corp"]));
    let cache = after.call(Method::GET, "/admin/v1/cache/settings", MASTER, None).await.1;
    assert_eq!((cache["source"].clone(), cache["ttl_secs"].clone()), (json!("runtime"), json!(77)), "{cache}");
    let old = Gw::on_database(&db.url, db.store.clone(), options(only_first)).await;
    assert_eq!(old.chat(&t.key_a, "ours").await.0, StatusCode::NOT_FOUND);
    assert_eq!(old.chat(MASTER, "via-credential").await.0, StatusCode::NOT_FOUND);
    assert_eq!(old.chat(MASTER, "own-secrets").await.0, StatusCode::NOT_FOUND);
    let unreadable = old.call(Method::GET, "/admin/v1/cache/settings", MASTER, None).await.1;
    assert_eq!(unreadable["source"], "file", "settings it cannot open leave the file's in use: {unreadable}");
    let readable = after.call(Method::GET, &destination, MASTER, None).await.1;
    assert_eq!(readable["settings"]["webhook"]["headers"]["authorization"], "(hidden)", "{readable}");
    let sealed_away = old.call(Method::GET, &destination, MASTER, None).await.1;
    assert!(sealed_away["settings"].is_null(), "the old key cannot open it: {sealed_away}");
    let guardrails = after.call(Method::GET, "/admin/v1/guardrails", MASTER, None).await.1;
    assert_eq!(guardrails["data"][0]["headers"]["authorization"], "(hidden)", "{guardrails}");
    let guardrails = old.call(Method::GET, "/admin/v1/guardrails", MASTER, None).await.1;
    assert!(guardrails["data"][0]["error"].is_string(), "the old key cannot open it: {guardrails}");
    let approve = format!("/admin/v1/guardrail_submissions/{}/approve", id(&submitted));
    assert_eq!(old.call(Method::POST, &approve, MASTER, Some(json!({}))).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        after.call(Method::POST, &approve, MASTER, Some(json!({}))).await.0,
        StatusCode::OK,
        "the new key opens what waits"
    );

    // A wrong value in the store fails the whole move.
    let audit = after.call(Method::GET, "/admin/v1/audit?object_type=instance", MASTER, None).await.1;
    assert_eq!(audit["data"][0]["action"], "auth.secrets_rewrapped");
    after.as_system("UPDATE team_models SET secrets = 'junk'").await;
    let unchanged: Vec<u8> = {
        let mut tx = db.store.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        let v = sqlx::query_scalar("SELECT client_secret FROM sso_providers").fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    };
    assert!(lv_gateway::rotate_stored_secrets(&after.state).await.is_err());
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let now: Vec<u8> = sqlx::query_scalar("SELECT client_secret FROM sso_providers").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(now, unchanged);
}

// ---------------------------------------------------------------------------------------------
// The shared key cache
// ---------------------------------------------------------------------------------------------

async fn redis_connection(url: &str) -> redis::aio::MultiplexedConnection {
    redis::Client::open(url).unwrap().get_multiplexed_async_connection().await.unwrap()
}

#[tokio::test]
async fn instances_share_resolved_keys_until_anything_changes() {
    let (Some(db), Ok(redis_url)) = (TestDb::new().await, std::env::var("LV_TEST_REDIS_URL")) else {
        eprintln!("skipping: needs LV_TEST_DATABASE_URL and LV_TEST_REDIS_URL");
        return;
    };
    let namespace = format!("t{}", uuid::Uuid::new_v4().simple());
    let top = format!("redis: {{url: \"{redis_url}\", namespace: {namespace}}}\n");
    let options = |background: bool| Options { auth: "  key_cache_redis: true\n", top: &top, background };
    // The listener runs here as in production: it is what turns a committed change into a new epoch.
    let first = Gw::on_database(&db.url, db.store.clone(), options(true)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let key = first.new_key(json!({"models": ["gpt"]})).await;
    let settle = || tokio::time::sleep(Duration::from_millis(200));
    settle().await;

    // One instance's lookup fills the cache.
    let warm = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(warm.chat(&key, "gpt").await.0, StatusCode::OK);
    let mut conn = redis_connection(&redis_url).await;
    let mut found: Vec<String> = vec![];
    for _ in 0..50 {
        found = redis::cmd("KEYS").arg(format!("{namespace}:auth:key:*")).query_async(&mut conn).await.unwrap();
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found.len(), 1, "the key is cached under its hash");
    assert!(!found[0].contains(&key));
    let stored: Vec<u8> = redis::cmd("GET").arg(&found[0]).query_async(&mut conn).await.unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("gpt"), "entries are encrypted");

    // Prove a new instance reads Redis: the database now says otherwise, and it does not look.
    first.as_system("UPDATE api_keys SET models = '{claude}'").await;
    let cold = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(cold.chat(&key, "gpt").await.0, StatusCode::OK, "served from the shared cache");

    // A forged entry is ignored, and the database answers.
    let _: () = redis::cmd("SET").arg(&found[0]).arg(b"forged".as_slice()).query_async(&mut conn).await.unwrap();
    let after_forgery = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(after_forgery.chat(&key, "claude").await.0, StatusCode::OK);
    assert_eq!(after_forgery.chat(&key, "gpt").await.0, StatusCode::FORBIDDEN);
    settle().await;

    // Any management change retires every entry, without touching them. Here the entry says
    // `claude` and the database says `gpt`, so which one answered is plain to see.
    first.as_system("UPDATE api_keys SET models = '{gpt}'").await;
    let still_cached = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(still_cached.chat(&key, "claude").await.0, StatusCode::OK, "nothing has announced a change");
    let org = first.make("/admin/v1/organizations", MASTER, json!({"name": "Any change"})).await;
    assert!(org["id"].is_string());
    settle().await;
    let retired = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(retired.chat(&key, "gpt").await.0, StatusCode::OK, "the old entry is not used");
    assert_eq!(retired.chat(&key, "claude").await.0, StatusCode::FORBIDDEN);

    // Blocking a key stops it on an instance holding it, with the listener running as in production.
    let live = Gw::on_database(&db.url, db.store.clone(), options(true)).await;
    let other = Gw::on_database(&db.url, db.store.clone(), options(true)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let blockable = live.new_key(json!({})).await;
    assert_eq!(other.chat(&blockable, "gpt").await.0, StatusCode::OK);
    let made = live.call(Method::GET, "/admin/v1/keys?sort=created_at&order=desc&limit=1", MASTER, None).await.1;
    let blockable_id = id(&made["data"][0]);
    live.call(Method::POST, &format!("/admin/v1/keys/{blockable_id}:block"), MASTER, None).await;
    let mut status = StatusCode::OK;
    for _ in 0..100 {
        status = other.chat(&blockable, "gpt").await.0;
        if status == StatusCode::UNAUTHORIZED {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // And a brand-new instance cannot get the old answer out of Redis.
    let fresh = Gw::on_database(&db.url, db.store.clone(), options(false)).await;
    assert_eq!(fresh.chat(&blockable, "gpt").await.0, StatusCode::UNAUTHORIZED);

    let leftovers: Vec<String> = redis::cmd("KEYS").arg(format!("{namespace}:*")).query_async(&mut conn).await.unwrap();
    if !leftovers.is_empty() {
        let _: () = redis::cmd("DEL").arg(&leftovers).query_async(&mut conn).await.unwrap();
    }
}

#[tokio::test]
async fn a_dead_redis_only_means_the_database_answers() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let Ok(redis_url) = std::env::var("LV_TEST_REDIS_URL") else {
        return;
    };
    let top = format!("redis: {{url: \"{redis_url}\", namespace: t{}}}\n", uuid::Uuid::new_v4().simple());
    let g = Gw::on_database(
        &db.url,
        db.store.clone(),
        Options { auth: "  key_cache_redis: true\n", top: &top, background: false },
    )
    .await;
    let key = g.new_key(json!({})).await;
    assert_eq!(g.chat(&key, "gpt").await.0, StatusCode::OK);
    // What a failed lookup must not do is let a blocked key through or lock a good one out.
    let (_, keys) = g.call(Method::GET, "/admin/v1/keys", MASTER, None).await;
    let path = format!("/admin/v1/keys/{}:block", id(&keys["data"][0]));
    g.call(Method::POST, &path, MASTER, None).await;
    assert_eq!(g.chat(&key, "gpt").await.0, StatusCode::UNAUTHORIZED, "at once, on this instance");
}

// ---------------------------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------------------------

/// A gateway whose deployments are named after real catalog entries.
async fn priced_gateway(db: &TestDb, top: &str) -> (Gw, MockProvider) {
    let mock = MockProvider::start("mock-key").await;
    let oa = mock.openai_base();
    let yaml = format!(
        r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}
database: {{url: "{url}", max_connections: 5}}
{top}
model_groups:
  - name: mini
    deployments:
      - {{provider: openai, model: gpt-4o-mini, api_base: "{oa}", api_key: mock-key}}
  - name: mine
    deployments:
      - {{provider: openai, model: my-tuned-model, base_model: gpt-4o-mini, api_base: "{oa}", api_key: mock-key}}
  - name: custom
    deployments:
      - {{provider: openai, model: house-model, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001", output_cost_per_token: 0}}}}
  - name: unlisted
    deployments:
      - {{provider: openai, model: no-price-anywhere, api_base: "{oa}", api_key: mock-key}}
"#,
        url = db.url
    );
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(listener, state.clone(), 1 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));
    let inner = MockProvider::start("mock-key").await;
    let g = Gw {
        base,
        client: reqwest::Client::new(),
        url: db.url.clone(),
        mock: inner,
        state,
        db: db.store.clone(),
        _keep: None,
        _shutdown: tx,
    };
    (g, mock)
}

async fn charged(g: &Gw, model: &str) -> (StatusCode, Option<String>) {
    let body = json!({"model": model, "messages": [{"role": "user", "content": "one two three four"}]});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
    let cost = resp.headers().get("x-llmvega-response-cost").map(|v| v.to_str().unwrap().to_string());
    (resp.status(), cost)
}

#[tokio::test]
async fn responses_state_what_they_cost() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock) = priced_gateway(&db, "").await;
    let (s, listed) = charged(&g, "mini").await;
    assert_eq!(s, StatusCode::OK);
    let listed: f64 = listed.expect("a price").parse().unwrap();
    assert!(listed > 0.0 && listed < 0.001, "{listed}");

    // Under another name it is priced as what it is.
    let (_, mine) = charged(&g, "mine").await;
    assert_eq!(mine.unwrap().parse::<f64>().unwrap(), listed);
    // Its own prices beat the catalog.
    let (_, custom) = charged(&g, "custom").await;
    assert!(custom.unwrap().parse::<f64>().unwrap() > listed * 100.0);
    // No price is stated rather than guessed, and the operator can see which those are.
    let (s, none) = charged(&g, "unlisted").await;
    assert_eq!((s, none), (StatusCode::OK, None));
    let (_, summary) = g.call(Method::GET, "/admin/v1/pricing", MASTER, None).await;
    assert_eq!(summary["unpriced_deployments"].as_array().unwrap().len(), 1, "{summary}");
    assert!(summary["catalog_entries"].as_u64().unwrap() > 4000);
    assert_eq!(summary["catalog_commit"].as_str().unwrap().len(), 40);

    // An override takes effect at once, can be seen, and can be taken back.
    let set = json!({"provider": "openai", "model": "gpt-4o-mini", "prices": {"input_cost_per_token": "0.01", "output_cost_per_token": "0"}});
    let (s, saved) = g.call(Method::PUT, "/admin/v1/pricing/overrides", MASTER, Some(set)).await;
    assert_eq!(s, StatusCode::OK, "{saved}");
    let (_, raised) = charged(&g, "mini").await;
    assert!(raised.unwrap().parse::<f64>().unwrap() > listed * 100.0);
    let (_, price) =
        g.call(Method::GET, "/admin/v1/pricing/lookup?provider=openai&model=gpt-4o-mini", MASTER, None).await;
    assert_eq!(price["price"]["prices"]["input_cost_per_token"], "0.01");
    let (_, audit) = g.call(Method::GET, "/admin/v1/audit?object_type=price_override", MASTER, None).await;
    assert_eq!(audit["data"][0]["action"], "price_overrides.set");
    let del = "/admin/v1/pricing/overrides?provider=openai&model=gpt-4o-mini";
    assert_eq!(g.call(Method::DELETE, del, MASTER, None).await.0, StatusCode::NO_CONTENT);
    let (_, back) = charged(&g, "mini").await;
    assert_eq!(back.unwrap().parse::<f64>().unwrap(), listed);

    // The calculator shows the list price of any usage, at the exact value.
    let calc =
        json!({"provider": "openai", "model": "gpt-4o-mini", "prompt_tokens": 1000000, "completion_tokens": 1000000});
    let (s, out) = g.call(Method::POST, "/admin/v1/pricing/calculate", MASTER, Some(calc)).await;
    assert_eq!((s, out["cost"]["total"].as_str()), (StatusCode::OK, Some("0.75")), "{out}");

    // Bad overrides are refused, and only instance administrators can set them.
    for bad in [
        json!({"provider": "openai", "model": "m", "prices": {}}),
        json!({"provider": "openai", "model": "m", "prices": {"input_cost_per_token": "-1"}}),
        json!({"provider": "openai", "model": "m", "prices": {"nonsense": "1"}}),
        json!({"provider": "nope", "model": "m", "prices": {"input_cost_per_token": "1"}}),
    ] {
        assert_eq!(
            g.call(Method::PUT, "/admin/v1/pricing/overrides", MASTER, Some(bad)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "O"})).await);
    let user = id(&g.make("/admin/v1/users", MASTER, json!({"email": "a@a.test", "organization_id": org})).await);
    g.make(
        "/admin/v1/role_bindings",
        MASTER,
        json!({"user_id": user, "role": "admin", "scope_type": "organization", "scope_id": org}),
    )
    .await;
    let admin = g.new_key(json!({"user_id": user, "scopes": ["admin"]})).await;
    let set = json!({"provider": "openai", "model": "gpt-4o-mini", "prices": {"input_cost_per_token": "0"}});
    assert_eq!(g.call(Method::PUT, "/admin/v1/pricing/overrides", &admin, Some(set)).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn discounts_margins_and_refusing_unpriced_models() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (plain, _a) = priced_gateway(&db, "").await;
    let base: f64 = charged(&plain, "mini").await.1.unwrap().parse().unwrap();
    let (g, _b) =
        priced_gateway(&db, "pricing: {block_unpriced: true, discounts: {openai: \"0.5\"}, margins: {\"*\": \"1\"}}\n")
            .await;
    assert_eq!(charged(&g, "mini").await.1.unwrap().parse::<f64>().unwrap(), base, "half off, then doubled");
    let (s, cost) = charged(&g, "unlisted").await;
    assert_eq!((s, cost), (StatusCode::BAD_REQUEST, None));
    assert_eq!(charged(&g, "custom").await.0, StatusCode::OK, "it has prices of its own");
}

#[tokio::test]
async fn discounts_and_margins_set_while_running_take_the_files_place() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock) = priced_gateway(&db, "pricing: {discounts: {openai: \"0.5\"}}\n").await;
    let cost = |c: Option<String>| c.unwrap().parse::<f64>().unwrap();
    let half = cost(charged(&g, "mini").await.1);
    let (_, shown) = g.call(Method::GET, "/admin/v1/pricing/adjustments", MASTER, None).await;
    assert_eq!(shown["configured_discounts"]["openai"], "0.5", "{shown}");
    assert_eq!(shown["data"].as_array().unwrap().len(), 0);

    // No discount for the provider, set here, takes the file's place at once.
    let set = json!({"provider": "openai", "discount": "0"});
    let (s, saved) = g.call(Method::PUT, "/admin/v1/pricing/adjustments", MASTER, Some(set)).await;
    assert_eq!(s, StatusCode::OK, "{saved}");
    let full = cost(charged(&g, "mini").await.1);
    assert!((full - half * 2.0).abs() < 1e-12, "{full} {half}");
    // Discounts and margins fall back to `*` each on their own: with no margin of its own, the
    // provider takes the one for every provider; its own then takes that one's place.
    let other = json!({"provider": "*", "margin": "3"});
    assert_eq!(g.call(Method::PUT, "/admin/v1/pricing/adjustments", MASTER, Some(other)).await.0, StatusCode::OK);
    assert!((cost(charged(&g, "mini").await.1) - full * 4.0).abs() < 1e-12);
    let doubled = json!({"provider": "openai", "discount": "0", "margin": "1"});
    assert_eq!(g.call(Method::PUT, "/admin/v1/pricing/adjustments", MASTER, Some(doubled)).await.0, StatusCode::OK);
    assert!((cost(charged(&g, "mini").await.1) - full * 2.0).abs() < 1e-12);
    let (_, audit) = g.call(Method::GET, "/admin/v1/audit?object_type=price_adjustment", MASTER, None).await;
    assert_eq!(audit["data"][0]["action"], "price_adjustments.set", "{audit}");

    // Taken back, the file's discount applies again.
    for del in ["/admin/v1/pricing/adjustments?provider=openai", "/admin/v1/pricing/adjustments?provider=*"] {
        assert_eq!(g.call(Method::DELETE, del, MASTER, None).await.0, StatusCode::NO_CONTENT);
    }
    assert!((cost(charged(&g, "mini").await.1) - half).abs() < 1e-12);

    for bad in [
        json!({"provider": "openai"}),
        json!({"provider": "openai", "discount": "1.5"}),
        json!({"provider": "openai", "margin": "-1"}),
        json!({"provider": "openai", "margin": "101"}),
        json!({"provider": "nope", "discount": "0.1"}),
    ] {
        assert_eq!(
            g.call(Method::PUT, "/admin/v1/pricing/adjustments", MASTER, Some(bad.clone())).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn responses_state_what_each_part_of_their_cost_came_to() {
    use rust_decimal::Decimal;
    use std::str::FromStr;
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock) = priced_gateway(&db, "pricing: {discounts: {openai: \"0.5\"}}\n").await;
    let body = json!({"model": "mini", "messages": [{"role": "user", "content": "one two three four"}]});
    let resp =
        g.client.post(format!("{}/v1/chat/completions", g.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let h = |n: &str| resp.headers().get(n).map(|v| Decimal::from_str(v.to_str().unwrap()).unwrap());
    let total = h("x-llmvega-response-cost").expect("a price");
    let input = h("x-llmvega-response-cost-input").unwrap();
    let output = h("x-llmvega-response-cost-output").unwrap();
    assert!(input > Decimal::ZERO && output > Decimal::ZERO, "{input} {output}");
    // Before the discount, the parts add up; the discount took half of that off.
    let original = h("x-llmvega-response-cost-original").unwrap();
    assert_eq!(original, input + output);
    assert_eq!(total * Decimal::TWO, original);
    assert_eq!(h("x-llmvega-response-cost-adjustment").unwrap(), total - original);
    // Parts that cost nothing are left out.
    for part in ["cache-read", "cache-write", "reasoning", "media", "tools"] {
        assert!(h(&format!("x-llmvega-response-cost-{part}")).is_none(), "{part}");
    }

    // Without a discount or margin there is nothing before it to state.
    let (plain, _b) = priced_gateway(&db, "").await;
    let resp = plain
        .client
        .post(format!("{}/v1/chat/completions", plain.base))
        .bearer_auth(MASTER)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(resp.headers().contains_key("x-llmvega-response-cost-input"));
    assert!(!resp.headers().contains_key("x-llmvega-response-cost-original"));
    assert!(!resp.headers().contains_key("x-llmvega-response-cost-adjustment"));
}

// ---------------------------------------------------------------------------------------------
// Recording usage
// ---------------------------------------------------------------------------------------------

#[derive(sqlx::FromRow, Debug)]
struct Logged {
    call_type: String,
    status: String,
    http_status: i32,
    error_code: Option<String>,
    requested_model: Option<String>,
    model_group: Option<String>,
    provider: Option<String>,
    upstream_model: Option<String>,
    prompt_tokens: i64,
    completion_tokens: i64,
    usage_estimated: bool,
    cost: Option<rust_decimal::Decimal>,
    stream: bool,
    tags: Vec<String>,
    session_id: Option<String>,
    end_user: Option<String>,
    api_key_id: Option<uuid::Uuid>,
    team_id: Option<uuid::Uuid>,
    first_token_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A gateway on a mock with real catalog names, with the pipeline running.
async fn metered_gateway(db: &TestDb, top: &str) -> (Gw, MockProvider, Config) {
    metered_gateway_with(db, top, |_| String::new()).await
}

/// As [`metered_gateway`], with more model groups, written given the mock's address.
async fn metered_gateway_with(db: &TestDb, top: &str, groups: impl Fn(&str) -> String) -> (Gw, MockProvider, Config) {
    let mock = MockProvider::start("mock-key").await;
    let more = groups(&format!("http://{}", mock.addr));
    let wal = std::env::temp_dir().join(format!("lv-wal-{}", uuid::Uuid::new_v4().simple()));
    let yaml = format!(
        r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 20, wal_dir: "{wal}"}}
{top}
model_groups:
  - name: mini
    deployments:
      - {{provider: openai, model: gpt-4o-mini, api_base: "{oa}", api_key: mock-key}}
  - name: haiku
    deployments:
      - {{provider: anthropic, model: claude-haiku-4-5, api_base: "{an}", api_key: mock-key}}
  - name: failing
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: dripping
    deployments:
      - {{provider: openai, model: mock-drip-300, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001", output_cost_per_token: "0.001"}}}}
  - name: breaking
    deployments:
      - {{provider: openai, model: mock-midfail, api_base: "{oa}", api_key: mock-key, prices: {{input_cost_per_token: "0.001"}}}}
{more}routing: {{retry_backoff_ms: 1, num_retries: 0}}
"#,
        url = db.url,
        wal = wal.display(),
        oa = mock.openai_base(),
        an = mock.anthropic_base()
    );
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    lv_gateway::spawn_background_tasks(&state, &cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(listener, state.clone(), 1 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));
    let g = Gw {
        base,
        client: reqwest::Client::new(),
        url: db.url.clone(),
        mock: MockProvider::start("mock-key").await,
        state,
        db: db.store.clone(),
        _keep: None,
        _shutdown: tx,
    };
    (g, mock, cfg)
}

const LOG_FIELDS: &str = "call_type, status, http_status, error_code, requested_model, model_group, provider, upstream_model, \
     prompt_tokens, completion_tokens, usage_estimated, cost, stream, tags, session_id, end_user, api_key_id, team_id, first_token_at";

async fn logs(db: &lv_store::Store, count: usize) -> Vec<Logged> {
    let mut rows = vec![];
    for _ in 0..200 {
        let mut tx = db.pool().begin().await.unwrap();
        sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
        rows = sqlx::query_as::<_, Logged>(&format!(
            "SELECT {LOG_FIELDS} FROM request_logs ORDER BY started_at, request_id"
        ))
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        if rows.len() >= count {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("expected {count} request logs, have {rows:?}");
}

async fn spend_of(db: &lv_store::Store, dimension: &str, id: &str) -> rust_decimal::Decimal {
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let out = sqlx::query_scalar(
        "SELECT coalesce(sum(spend), 0) FROM usage_daily WHERE dimension_type = $1 AND dimension_id = $2",
    )
    .bind(dimension)
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    out
}

#[tokio::test]
async fn native_image_and_audio_providers_are_costed_as_openais() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock, _) = metered_gateway_with(&db, "", |mock| {
        format!(
            r#"  - name: drawn
    deployments:
      - {{provider: stability, model: sd3.5-large, api_base: "{mock}/media/stability", api_key: mock-key, prices: {{output_cost_per_image: "0.04"}}}}
  - name: heard
    deployments:
      - {{provider: deepgram, model: nova-3, api_base: "{mock}/media/deepgram", api_key: mock-key, prices: {{input_cost_per_second: "0.01"}}}}
  - name: spoken
    deployments:
      - {{provider: elevenlabs, model: eleven_multilingual_v2, api_base: "{mock}/media/elevenlabs", api_key: mock-key, prices: {{input_cost_per_character: "0.001"}}}}
"#
        )
    })
    .await;
    let key = g.new_key(json!({"name": "k"})).await;
    let (status, body) = g
        .call(Method::POST, "/v1/images/generations", &key, Some(json!({"model": "drawn", "prompt": "a kite", "n": 2})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    let form = reqwest::multipart::Form::new()
        .text("model", "heard")
        .part("file", reqwest::multipart::Part::bytes(vec![7u8; 64]).file_name("a.wav").mime_str("audio/wav").unwrap());
    let resp = g
        .client
        .post(format!("{}/v1/audio/transcriptions", g.base))
        .bearer_auth(&key)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let heard: Value = resp.json().await.unwrap();
    assert_eq!(heard["usage"]["seconds"], 3.25);
    let resp = g
        .client
        .post(format!("{}/v1/audio/speech", g.base))
        .bearer_auth(&key)
        .json(&json!({"model": "spoken", "input": "hello", "voice": "v1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "audio/mpeg");

    let rows = logs(&g.db, 3).await;
    let cost = |call: &str| {
        let row = rows.iter().find(|r| r.call_type == call).unwrap_or_else(|| panic!("no {call} in {rows:?}"));
        assert_eq!(row.status, "success", "{row:?}");
        row.cost.unwrap().normalize().to_string()
    };
    assert_eq!(cost("image"), "0.08", "two images");
    assert_eq!(cost("transcription"), "0.0325", "3.25 seconds of audio");
    assert_eq!(cost("speech"), "0.005", "five characters");
    let providers: Vec<_> = rows.iter().filter_map(|r| r.provider.as_deref()).collect();
    assert!(["stability", "deepgram", "elevenlabs"].iter().all(|p| providers.contains(p)), "{providers:?}");
}

#[tokio::test]
async fn rerank_and_embeddings_priced_by_token_are_costed() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock, _) = metered_gateway_with(&db, "", |mock| {
        format!(
            r#"  - name: ranked
    deployments:
      - {{provider: voyage, model: rerank-2.5, api_base: "{mock}/retrieval/voyage", api_key: mock-key, prices: {{input_cost_per_token: "0.001"}}}}
  - name: embedded
    deployments:
      - {{provider: voyage, model: voyage-3.5, api_base: "{mock}/retrieval/voyage", api_key: mock-key, prices: {{input_cost_per_token: "0.001"}}}}
"#
        )
    })
    .await;
    let key = g.new_key(json!({"name": "k"})).await;
    let (status, body) = g
        .call(
            Method::POST,
            "/v1/rerank",
            &key,
            Some(json!({"model": "ranked", "query": "red apples", "documents": ["green pears", "red apples", "apples"], "top_n": 2})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"].as_array().unwrap().len(), 2);
    assert_eq!(body["results"][0]["index"], 1);
    assert_eq!(body["meta"]["billed_units"]["input_tokens"], 7);
    let (status, body) = g
        .call(
            Method::POST,
            "/v1/embeddings",
            &key,
            Some(json!({"model": "embedded", "input": ["one two", "three"], "dimensions": 2})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"][0]["embedding"], json!([7.0, 7.0]));

    let rows = logs(&g.db, 2).await;
    let cost = |call: &str| {
        let row = rows.iter().find(|r| r.call_type == call).unwrap_or_else(|| panic!("no {call} in {rows:?}"));
        assert_eq!(row.status, "success", "{row:?}");
        row.cost.unwrap().normalize().to_string()
    };
    assert_eq!(cost("rerank"), "0.007", "seven tokens read");
    assert_eq!(cost("embedding"), "0.003", "three tokens embedded");
}

#[tokio::test]
async fn every_kind_of_request_is_recorded_and_costed() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock, _) = metered_gateway(&db, "").await;
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T"})).await);
    let key = g.new_key(json!({"team_id": team, "name": "k"})).await;
    let chat = |model: &str, stream: bool| json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "one two three"}], "metadata": {"tags": ["ci"], "session_id": "s1"}, "user": "end-user-1"});
    let post = |path: &'static str, body: Value| g.call(Method::POST, path, &key, Some(body));

    // Chat, whole and streamed; the stream's usage is read as it goes by, whichever client format.
    assert_eq!(post("/v1/chat/completions", chat("mini", false)).await.0, StatusCode::OK);
    assert_eq!(post("/v1/chat/completions", chat("mini", true)).await.0, StatusCode::OK);
    assert_eq!(
        post(
            "/v1/messages",
            json!({"model": "haiku", "max_tokens": 10, "messages": [{"role": "user", "content": "one two"}]})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(post("/v1/messages", json!({"model": "haiku", "max_tokens": 10, "stream": true, "messages": [{"role": "user", "content": "one two"}]})).await.0, StatusCode::OK);
    assert_eq!(post("/v1/messages", json!({"model": "mini", "max_tokens": 10, "stream": true, "messages": [{"role": "user", "content": "translated"}]})).await.0, StatusCode::OK);
    assert_eq!(post("/v1/responses", json!({"model": "mini", "input": "one two"})).await.0, StatusCode::OK);
    assert_eq!(
        post("/v1/responses", json!({"model": "haiku", "input": "one two", "stream": true})).await.0,
        StatusCode::OK
    );
    assert_eq!(post("/v1/embeddings", json!({"model": "mini", "input": "one two"})).await.0, StatusCode::OK);
    // Failures are recorded, and cost nothing.
    assert_eq!(post("/v1/chat/completions", chat("failing", false)).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(post("/v1/chat/completions", chat("no-such-model", false)).await.0, StatusCode::NOT_FOUND);
    // Not model calls: not recorded.
    assert_eq!(g.call(Method::GET, "/v1/models", &key, None).await.0, StatusCode::OK);
    assert_eq!(
        post("/v1/messages/count_tokens", json!({"model": "haiku", "messages": [{"role": "user", "content": "x"}]}))
            .await
            .0,
        StatusCode::OK
    );

    let rows = logs(&g.db, 10).await;
    assert_eq!(rows.len(), 10, "{rows:#?}");
    let successes: Vec<&Logged> = rows.iter().filter(|r| r.status == "success").collect();
    assert_eq!(successes.len(), 8, "{rows:#?}");
    for row in &successes {
        assert!(row.prompt_tokens > 0, "{row:?}");
        assert!(row.cost.is_some_and(|c| c > rust_decimal::Decimal::ZERO), "{row:?}");
        assert!(!row.usage_estimated || row.call_type == "embedding", "real usage was available: {row:?}");
        assert_eq!(row.team_id.map(|t| t.to_string()).as_deref(), Some(team.as_str()));
        assert!(row.api_key_id.is_some());
    }
    let whole = &rows[0];
    assert_eq!((whole.call_type.as_str(), whole.stream, whole.http_status), ("chat", false, 200));
    assert_eq!((whole.requested_model.as_deref(), whole.model_group.as_deref()), (Some("mini"), Some("mini")));
    assert_eq!((whole.provider.as_deref(), whole.upstream_model.as_deref()), (Some("openai"), Some("gpt-4o-mini")));
    assert_eq!(whole.tags, ["ci"]);
    assert_eq!(whole.session_id.as_deref(), Some("s1"));
    assert_eq!(whole.end_user.as_deref(), Some("end-user-1"));
    let streamed = &rows[1];
    assert!(streamed.stream && streamed.completion_tokens > 0 && streamed.first_token_at.is_some(), "{streamed:?}");
    let failed = rows.iter().find(|r| r.requested_model.as_deref() == Some("failing")).unwrap();
    assert_eq!((failed.status.as_str(), failed.http_status, failed.cost), ("error", 503, None));
    assert!(failed.error_code.is_some(), "{failed:?}");
    let missing = rows.iter().find(|r| r.requested_model.as_deref() == Some("no-such-model")).unwrap();
    assert_eq!(missing.http_status, 404);

    // Daily totals agree with the logs to the last digit, on every dimension.
    let logged: rust_decimal::Decimal = rows.iter().filter_map(|r| r.cost).sum();
    assert_eq!(spend_of(&g.db, "global", "").await, logged);
    assert_eq!(spend_of(&g.db, "team", &team).await, logged);
    let tagged: rust_decimal::Decimal =
        rows.iter().filter(|r| r.tags.contains(&"ci".to_string())).filter_map(|r| r.cost).sum();
    assert_eq!(spend_of(&g.db, "tag", "ci").await, tagged);
    assert_eq!(spend_of(&g.db, "customer", "end-user-1").await, tagged);
}

#[tokio::test]
async fn a_stream_the_client_abandons_is_still_recorded() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock, _) = metered_gateway(&db, "").await;
    let body = json!({"model": "dripping", "stream": true, "messages": [{"role": "user", "content": "please respond at some length"}]});
    let url = format!("{}/v1/chat/completions", g.base);
    let mut resp = g.client.post(&url).bearer_auth(MASTER).json(&body).send().await.unwrap();
    let _first = resp.chunk().await.unwrap().expect("the stream has started");
    drop(resp);
    let rows = logs(&g.db, 1).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "client_disconnected", "{:?}", rows[0]);
    // The provider may well charge for this, so it counts, marked as an estimate.
    assert!(rows[0].stream && rows[0].usage_estimated, "{:?}", rows[0]);
    assert!(rows[0].prompt_tokens > 0, "{:?}", rows[0]);
    assert!(rows[0].cost.is_some_and(|c| c > rust_decimal::Decimal::ZERO), "{:?}", rows[0]);

    // A stream that breaks part-way counts as failed.
    let broken = json!({"model": "breaking", "stream": true, "messages": [{"role": "user", "content": "go"}]});
    let resp = g.client.post(&url).bearer_auth(MASTER).json(&broken).send().await.unwrap();
    let _ = resp.text().await;
    let rows = logs(&g.db, 2).await;
    let row = rows.iter().find(|r| r.requested_model.as_deref() == Some("breaking")).unwrap();
    assert_eq!(row.status, "error", "{row:?}");
    assert!(row.error_code.is_some(), "{row:?}");
}

/// The cost header applies to every route whose usage shows in a whole response.
#[tokio::test]
async fn forwarded_responses_state_their_cost() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (g, _mock, _) = metered_gateway(&db, "").await;
    for (path, body) in [
        (
            "/v1/messages",
            json!({"model": "haiku", "max_tokens": 10, "messages": [{"role": "user", "content": "one two"}]}),
        ),
        ("/v1/responses", json!({"model": "mini", "input": "one two"})),
        ("/v1/embeddings", json!({"model": "mini", "input": "one two"})),
    ] {
        let resp = g.client.post(format!("{}{path}", g.base)).bearer_auth(MASTER).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert!(resp.headers().contains_key("x-llmvega-response-cost"), "{path}");
    }
    // A stream's cost isn't known when its headers go out.
    let stream = json!({"model": "mini", "stream": true, "messages": [{"role": "user", "content": "x"}]});
    let url = format!("{}/v1/chat/completions", g.base);
    let resp = g.client.post(&url).bearer_auth(MASTER).json(&stream).send().await.unwrap();
    assert!(!resp.headers().contains_key("x-llmvega-response-cost"));
}

#[tokio::test]
async fn usage_flows_through_redis_too() {
    let (Some(db), Ok(url)) = (TestDb::new().await, std::env::var("LV_TEST_REDIS_URL")) else {
        return;
    };
    let top = format!("redis: {{url: \"{url}\", namespace: t{}}}\n", uuid::Uuid::new_v4().simple());
    let (g, _mock, _) = metered_gateway(&db, &top).await;
    let body = json!({"model": "mini", "messages": [{"role": "user", "content": "hello"}]});
    for _ in 0..5 {
        assert_eq!(g.call(Method::POST, "/v1/chat/completions", MASTER, Some(body.clone())).await.0, StatusCode::OK);
    }
    let rows = logs(&g.db, 5).await;
    assert_eq!(rows.len(), 5);
    assert_eq!(spend_of(&g.db, "global", "").await, rows.iter().filter_map(|r| r.cost).sum());
}

#[tokio::test]
async fn nobody_reads_another_tenants_usage() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let s = &db.store;
    let a = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let org_a = s.create_org(&a, "A", vec![], json!({})).await.unwrap();
    let org_b = s.create_org(&a, "B", vec![], json!({})).await.unwrap();
    let event = |org: uuid::Uuid| lv_store::UsageEvent {
        request_id: uuid::Uuid::now_v7(),
        started_at: chrono::Utc::now(),
        ended_at: chrono::Utc::now(),
        call_type: "chat".into(),
        status: "success".into(),
        organization_id: Some(org),
        cost: Some(rust_decimal::Decimal::ONE),
        ..Default::default()
    };
    assert_eq!(s.record_usage(&[event(org_a.id), event(org_b.id)]).await.unwrap(), 2);
    let count = |scope: Option<String>, table: &'static str| {
        let pool = db.raw.pool().clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            if let Some(orgs) = scope {
                sqlx::query("SELECT set_config('lv.scope_orgs', $1, true)").bind(orgs).execute(&mut *tx).await.unwrap();
            }
            let n: i64 =
                sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            n
        }
    };
    // With no scope at all, nothing shows, in either table or in a partition read directly.
    assert_eq!(count(None, "request_logs").await, 0);
    assert_eq!(count(None, "request_logs_default").await, 0);
    assert_eq!(count(None, "usage_daily").await, 0);
    // One organization's scope sees its own: one log, and its own totals, not the global row's.
    let mine = Some(org_a.id.to_string());
    assert_eq!(count(mine.clone(), "request_logs").await, 1);
    assert!(count(mine.clone(), "usage_daily").await >= 1);
    let other = uuid::Uuid::now_v7().to_string();
    assert_eq!(count(Some(other), "usage_daily").await, 0);
    // Read through its partition, a scoped caller gets nothing rather than everyone's rows.
    assert_eq!(count(mine, "request_logs_default").await, 0);
}
