//! Sign-in end to end: passwords, sessions, CSRF, invitations, access groups, JWTs, token
//! introspection, trusted headers and SSO, against PostgreSQL and a mock identity provider.
//! Skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Form, Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode as AxStatus},
    routing::{get, post},
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use lv_config::Config;
use lv_gateway::AppState;
use lv_mock_provider::MockProvider;
use lv_store::testing::TestDb;
use reqwest::{Method, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use uuid::Uuid;

const MASTER: &str = "sk-master-0123456789abcdef";
const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const PASSWORD: &str = "correct horse battery staple";

/// Signs tokens for the mock identity provider. Generated for these tests; it protects nothing.
const TEST_EC_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgxitYjC0zJVxVQuAc
nuEqxaJ5GlKYQ1RymvJDtMF6kzKhRANCAATA44/s0fKOIH8hh6/6BTlTjaprujTj
iOlwF4TUT1Qc8pFLfmwZsNofBvksoHsqNBM4eRhSroi3UMh57jaVmfWh
-----END PRIVATE KEY-----";
const TEST_X: &str = "wOOP7NHyjiB_IYev-gU5U42qa7o044jpcBeE1E9UHPI";
const TEST_Y: &str = "kUt-bBmw2h8G-Sygeyo0Ezh5GFKuiLdQyHnuNpWZ9aE";
const KID: &str = "test-key";
const CLIENT_ID: &str = "llmvega-client";

#[derive(Default)]
struct Idp {
    issuer: Mutex<String>,
    /// Claims the next token response will carry.
    id_claims: Mutex<Value>,
    last_token_form: Mutex<HashMap<String, String>>,
    jwks_hits: AtomicUsize,
    introspection_hits: AtomicUsize,
    active_tokens: Mutex<HashMap<String, Value>>,
}

fn sign(claims: &Value) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(KID.into());
    encode(&header, claims, &EncodingKey::from_ec_pem(TEST_EC_KEY.as_bytes()).unwrap()).unwrap()
}

async fn discovery(State(idp): State<Arc<Idp>>) -> Json<Value> {
    let issuer = idp.issuer.lock().unwrap().clone();
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
    }))
}

async fn jwks(State(idp): State<Arc<Idp>>) -> Json<Value> {
    idp.jwks_hits.fetch_add(1, Ordering::SeqCst);
    Json(
        json!({"keys": [{"kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": KID, "x": TEST_X, "y": TEST_Y}]}),
    )
}

async fn token(State(idp): State<Arc<Idp>>, Form(form): Form<HashMap<String, String>>) -> Json<Value> {
    *idp.last_token_form.lock().unwrap() = form;
    let claims = idp.id_claims.lock().unwrap().clone();
    Json(json!({"access_token": "opaque", "token_type": "Bearer", "id_token": sign(&claims)}))
}

async fn introspect(
    State(idp): State<Arc<Idp>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> (AxStatus, Json<Value>) {
    idp.introspection_hits.fetch_add(1, Ordering::SeqCst);
    // base64 of `rs:rs-secret`
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Basic cnM6cnMtc2VjcmV0") {
        return (AxStatus::UNAUTHORIZED, Json(json!({})));
    }
    let tokens = idp.active_tokens.lock().unwrap();
    let body = form.get("token").and_then(|t| tokens.get(t)).cloned().unwrap_or(json!({"active": false}));
    (AxStatus::OK, Json(body))
}

async fn authorize(Query(_q): Query<HashMap<String, String>>) -> &'static str {
    "the test reads the redirect instead"
}

async fn start_idp() -> (String, Arc<Idp>) {
    let idp = Arc::new(Idp::default());
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/token", post(token))
        .route("/introspect", post(introspect))
        .route("/authorize", get(authorize))
        .with_state(idp.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    *idp.issuer.lock().unwrap() = issuer.clone();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (issuer, idp)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

struct Gw {
    base: String,
    client: reqwest::Client,
    url: String,
    db: lv_store::Store,
    _mock: MockProvider,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

/// A browser: a cookie jar, and the CSRF token its page was given.
#[derive(Default, Clone)]
struct Browser {
    cookie: String,
    csrf: String,
}

fn cookies_from(resp: &Response) -> Vec<String> {
    resp.headers().get_all("set-cookie").iter().map(|v| v.to_str().unwrap().to_string()).collect()
}

fn session_cookie(resp: &Response) -> String {
    let all = cookies_from(resp);
    let found =
        all.iter().find(|c| c.starts_with("lv_session=") && !c.starts_with("lv_session=;")).expect("a session cookie");
    found.split(';').next().unwrap().to_string()
}

macro_rules! gateway {
    ($auth:expr) => {
        gateway!($auth, "")
    };
    ($auth:expr, $server:expr) => {
        match TestDb::new().await {
            Some(db) => Gw::start(db, $auth, $server).await,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

impl Gw {
    async fn start(db: TestDb, auth_extra: &str, server_extra: &str) -> Self {
        let mock = MockProvider::start("mock-key").await;
        let yaml = format!(
            r#"
server:
  {server_extra}
  debug_headers: false
auth:
  master_key: {MASTER}
  key_pepper: {PEPPER}
  key_cache_ttl_secs: 300
  session: {{secure_cookie: false}}
{auth_extra}
database:
  url: "{url}"
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: mock-gpt, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
"#,
            url = db.url,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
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
        let client = reqwest::Client::builder().redirect(Policy::none()).build().unwrap();
        Self { base, client, url: db.url.clone(), db: db.store.clone(), _mock: mock, _state: state, _shutdown: tx }
    }

    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client.request(method, format!("{}{path}", self.base))
    }

    async fn key(&self, method: Method, path: &str, key: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.req(method, path).bearer_auth(key);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn make(&self, path: &str, key: &str, body: Value) -> Value {
        let (s, v) = self.key(Method::POST, path, key, Some(body)).await;
        assert_eq!(s, StatusCode::CREATED, "POST {path}: {v}");
        v
    }

    /// A browser's request: sends its cookie, and its CSRF token unless told not to.
    async fn browse(&self, b: &Browser, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.req(method, path).header("cookie", &b.cookie).header("x-csrf-token", &b.csrf);
        if let Some(body) = body {
            r = r.json(&body);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    #[allow(clippy::result_large_err)]
    async fn login(&self, email: &str, password: &str) -> Result<Browser, (StatusCode, Value, HeaderMap)> {
        let resp = self
            .req(Method::POST, "/auth/login")
            .json(&json!({"email": email, "password": password}))
            .send()
            .await
            .unwrap();
        if resp.status() != StatusCode::OK {
            let (status, headers) = (resp.status(), resp.headers().clone());
            return Err((status, resp.json().await.unwrap(), headers));
        }
        let cookie = session_cookie(&resp);
        let body: Value = resp.json().await.unwrap();
        Ok(Browser { cookie, csrf: body["csrf_token"].as_str().unwrap().to_string() })
    }

    /// Invites someone new and accepts, returning their signed-in browser and user id.
    async fn sign_up(&self, email: &str, invite: Value) -> (Browser, String) {
        let mut body = invite;
        body["email"] = json!(email);
        let inv = self.make("/admin/v1/invitations", MASTER, body).await;
        let resp = self
            .req(Method::POST, &format!("/auth/invitations/{}/accept", inv["token"].as_str().unwrap()))
            .json(&json!({"password": PASSWORD, "name": "New Person"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let cookie = session_cookie(&resp);
        let out: Value = resp.json().await.unwrap();
        (
            Browser { cookie, csrf: out["csrf_token"].as_str().unwrap().to_string() },
            out["user"]["id"].as_str().unwrap().to_string(),
        )
    }

    async fn chat(&self, key: &str, model: &str) -> StatusCode {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        self.key(Method::POST, "/v1/chat/completions", key, Some(body)).await.0
    }
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------------------------
// Passwords and sessions
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn sessions_reach_only_the_management_api_and_need_csrf() {
    let g = gateway!("");
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (browser, uid) = g.sign_up("a@a.test", json!({"organization_id": org, "role": "admin"})).await;

    let (s, me) = g.browse(&browser, Method::GET, "/admin/v1/me", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["user"]["id"], json!(uid));
    assert_eq!(me["grants"][0]["role_id"], "admin");
    let (s, session) = g.browse(&browser, Method::GET, "/auth/session", None).await;
    assert_eq!((s, session["provider"].as_str()), (StatusCode::OK, Some("password")));
    assert_eq!(session["csrf_token"], json!(browser.csrf));

    // A write needs the CSRF token; a read does not.
    let no_csrf = Browser { csrf: "wrong".into(), ..browser.clone() };
    let team = json!({"name": "T", "organization_id": org});
    assert_eq!(g.browse(&no_csrf, Method::POST, "/admin/v1/teams", Some(team.clone())).await.0, StatusCode::FORBIDDEN);
    let missing =
        g.req(Method::POST, "/admin/v1/teams").header("cookie", &browser.cookie).json(&team).send().await.unwrap();
    assert_eq!(missing.status(), StatusCode::FORBIDDEN);
    assert_eq!(g.browse(&no_csrf, Method::GET, "/admin/v1/teams", None).await.0, StatusCode::OK);
    let (s, made) = g.browse(&browser, Method::POST, "/admin/v1/teams", Some(team)).await;
    assert_eq!(s, StatusCode::CREATED, "{made}");

    // Sessions do not call models, and roles still bound what they can do.
    let chat = g
        .req(Method::POST, "/v1/chat/completions")
        .header("cookie", &browser.cookie)
        .json(&json!({"model": "gpt", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), StatusCode::UNAUTHORIZED);
    let other = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    assert_eq!(
        g.browse(&browser, Method::GET, &format!("/admin/v1/organizations/{other}"), None).await.0,
        StatusCode::NOT_FOUND
    );

    // Each actor's idempotency keys are its own, including signed-in users'.
    let idem = |b: &Browser, key: &str| {
        g.req(Method::POST, "/admin/v1/teams")
            .header("cookie", &b.cookie)
            .header("x-csrf-token", &b.csrf)
            .header("idempotency-key", key)
            .json(&json!({"name": "Same", "organization_id": org}))
            .send()
    };
    assert_eq!(idem(&browser, "k").await.unwrap().status(), StatusCode::CREATED);
    assert_eq!(idem(&browser, "k").await.unwrap().headers()["idempotency-replayed"], "true");

    // Signing out ends it.
    assert_eq!(g.browse(&browser, Method::POST, "/auth/logout", None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(g.browse(&browser, Method::GET, "/admin/v1/me", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(g.browse(&browser, Method::GET, "/auth/session", None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookies_are_protected() {
    let g = gateway!("");
    let inv = g.make("/admin/v1/invitations", MASTER, json!({"email": "a@a.test"})).await;
    let resp = g
        .req(Method::POST, &format!("/auth/invitations/{}/accept", inv["token"].as_str().unwrap()))
        .json(&json!({"password": PASSWORD}))
        .send()
        .await
        .unwrap();
    let cookie = cookies_from(&resp).remove(0);
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax") && cookie.contains("Path=/"), "{cookie}");

    // Only the hash of the token is stored.
    let token = cookie.split(';').next().unwrap().trim_start_matches("lv_session=").to_string();
    let hashes: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT token_hash FROM sessions").fetch_all(g.db.pool()).await.unwrap();
    assert_eq!(hashes.len(), 1);
    assert!(!String::from_utf8_lossy(&hashes[0]).contains(&token));
    let _ = &g.url;
}

/// Guesses made all at once get no more tries than guesses made one at a time.
#[tokio::test]
async fn a_burst_of_guesses_gets_only_the_tries_allowed() {
    let g = gateway!("");
    g.sign_up("real@a.test", json!({})).await;
    let guesses = (0..25).map(|n| {
        let guess = format!("wrong password number {n}");
        let g = &g;
        async move { g.login("real@a.test", &guess).await.err().unwrap().0 }
    });
    let answers = futures::future::join_all(guesses).await;
    let tried = answers.iter().filter(|s| **s == StatusCode::UNAUTHORIZED).count();
    let refused = answers.iter().filter(|s| **s == StatusCode::TOO_MANY_REQUESTS).count();
    assert_eq!((tried, refused), (5, 20), "{answers:?}");
}

/// Signing in correctly is not a failure, and leaves nothing counted against where it came from.
#[tokio::test]
async fn correct_sign_ins_are_not_counted_against_an_address() {
    let g = gateway!("");
    g.sign_up("real@a.test", json!({})).await;
    let counted = || async {
        sqlx::query_scalar::<_, i32>("SELECT failures FROM login_attempts WHERE key = 'ip:127.0.0.1'")
            .fetch_optional(g.db.pool())
            .await
            .unwrap()
            .unwrap_or(0)
    };
    assert!(g.login("real@a.test", PASSWORD).await.is_ok());
    assert_eq!(counted().await, 0);
    assert!(g.login("real@a.test", "not the right password").await.is_err());
    assert_eq!(counted().await, 1, "a failure is");

    // One short of the limit, the correct sign-in that reaches it does not lock everyone there out.
    sqlx::query("UPDATE login_attempts SET failures = 49 WHERE key = 'ip:127.0.0.1'")
        .execute(g.db.pool())
        .await
        .unwrap();
    assert!(g.login("real@a.test", PASSWORD).await.is_ok());
    assert!(g.login("real@a.test", PASSWORD).await.is_ok());
    assert_eq!(counted().await, 49);
}

#[tokio::test]
async fn logins_fail_alike_and_are_throttled() {
    let g = gateway!("");
    g.sign_up("real@a.test", json!({})).await;
    assert!(g.login("REAL@a.test", PASSWORD).await.is_ok(), "email is case-insensitive");

    // A wrong password, an unknown email and a blocked account are indistinguishable.
    let (s1, wrong, _) = g.login("real@a.test", "not the right password").await.err().unwrap();
    let (s2, unknown, _) = g.login("nobody@a.test", PASSWORD).await.err().unwrap();
    assert_eq!((s1, s2), (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED));
    assert_eq!(wrong, unknown);
    let blocked = g.make("/admin/v1/users", MASTER, json!({"email": "noauth@a.test"})).await;
    let (s3, no_password, _) = g.login("noauth@a.test", "whatever this is here").await.err().unwrap();
    assert_eq!((s3, &no_password), (StatusCode::UNAUTHORIZED, &wrong), "an account with no password");
    let _ = blocked;
    assert!(!wrong.to_string().to_lowercase().contains("exist"));

    // Five failures lock the email, even for the right password, for everyone.
    for _ in 0..4 {
        let (s, _, _) = g.login("real@a.test", "still the wrong one").await.err().unwrap();
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    let (s, body, headers) = g.login("real@a.test", PASSWORD).await.err().unwrap();
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));
    // An unknown email locks the same way, so locking does not reveal which accounts exist.
    for _ in 0..5 {
        let _ = g.login("ghost@a.test", "some wrong password").await;
    }
    assert_eq!(g.login("ghost@a.test", "some wrong password").await.err().unwrap().0, StatusCode::TOO_MANY_REQUESTS);

    // The lock is per email: others are unaffected, and it lifts on its own.
    g.sign_up("other@a.test", json!({})).await;
    assert!(g.login("other@a.test", PASSWORD).await.is_ok());
    sqlx::query("UPDATE login_attempts SET locked_until = now() - interval '1 second'")
        .execute(g.db.pool())
        .await
        .unwrap();
    assert!(g.login("real@a.test", PASSWORD).await.is_ok());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM login_attempts WHERE key = 'email:real@a.test'")
        .fetch_one(g.db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0, "success clears the count");

    // Blocking a user ends their sessions' effect, and their logins.
    let (browser, uid) = g.sign_up("gone@a.test", json!({})).await;
    g.key(Method::PATCH, &format!("/admin/v1/users/{uid}"), MASTER, Some(json!({"blocked": true}))).await;
    assert_eq!(g.browse(&browser, Method::GET, "/admin/v1/me", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(g.login("gone@a.test", PASSWORD).await.err().unwrap().0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn changing_a_password_needs_the_old_one_and_ends_other_sessions() {
    let g = gateway!("");
    let (browser, _) = g.sign_up("a@a.test", json!({})).await;
    let other_device = g.login("a@a.test", PASSWORD).await.unwrap();
    let new = "a completely different secret";

    let wrong = json!({"current_password": "not my password here", "new_password": new});
    assert_eq!(g.browse(&browser, Method::POST, "/auth/password", Some(wrong)).await.0, StatusCode::FORBIDDEN);
    let absent = json!({"new_password": new});
    assert_eq!(
        g.browse(&browser, Method::POST, "/auth/password", Some(absent)).await.0,
        StatusCode::FORBIDDEN,
        "a stolen session is not enough"
    );
    let weak = json!({"current_password": PASSWORD, "new_password": "short"});
    assert_eq!(
        g.browse(&browser, Method::POST, "/auth/password", Some(weak)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let good = json!({"current_password": PASSWORD, "new_password": new});
    let csrfless = Browser { csrf: "x".into(), ..browser.clone() };
    assert_eq!(g.browse(&csrfless, Method::POST, "/auth/password", Some(good.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.browse(&browser, Method::POST, "/auth/password", Some(good)).await.0, StatusCode::NO_CONTENT);

    assert_eq!(g.browse(&browser, Method::GET, "/admin/v1/me", None).await.0, StatusCode::OK, "this session stays");
    assert_eq!(
        g.browse(&other_device, Method::GET, "/admin/v1/me", None).await.0,
        StatusCode::UNAUTHORIZED,
        "others end"
    );
    assert!(g.login("a@a.test", PASSWORD).await.is_err());
    assert!(g.login("a@a.test", new).await.is_ok());

    // The hash never appears anywhere the API can reach.
    let (_, users) = g.key(Method::GET, "/admin/v1/users?limit=200", MASTER, None).await;
    let (_, audit) = g.key(Method::GET, "/admin/v1/audit?limit=500", MASTER, None).await;
    assert!(!users.to_string().contains("argon2") && !audit.to_string().contains("argon2"));
    assert!(!users.to_string().contains("password_hash"));
}

#[tokio::test]
async fn sessions_expire() {
    let g = gateway!("");
    let (browser, _) = g.sign_up("a@a.test", json!({})).await;
    sqlx::query("UPDATE sessions SET expires_at = now() - interval '1 second'").execute(g.db.pool()).await.unwrap();
    assert_eq!(g.browse(&browser, Method::GET, "/admin/v1/me", None).await.0, StatusCode::UNAUTHORIZED);

    // Activity extends a session, but never past its absolute limit.
    let again = g.login("a@a.test", PASSWORD).await.unwrap();
    sqlx::query("UPDATE sessions SET created_at = now() - interval '7 days' + interval '30 seconds', expires_at = now() + interval '30 seconds'").execute(g.db.pool()).await.unwrap();
    assert_eq!(g.browse(&again, Method::GET, "/admin/v1/me", None).await.0, StatusCode::OK);
    let left: f64 = sqlx::query_scalar("SELECT extract(epoch FROM max(expires_at) - now())::float8 FROM sessions")
        .fetch_one(g.db.pool())
        .await
        .unwrap();
    assert!(left < 60.0, "{left}");
}

#[tokio::test]
async fn password_resets_are_owner_only_and_single_use() {
    let g = gateway!("");
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (victim, victim_id) = g.sign_up("v@a.test", json!({"organization_id": org})).await;
    let (admin, _) = g.sign_up("admin@a.test", json!({"organization_id": org, "role": "admin"})).await;

    // An organization's admin must not be able to take over a member, who may be an admin elsewhere.
    let path = format!("/admin/v1/users/{victim_id}/password_resets");
    assert_eq!(g.browse(&admin, Method::POST, &path, None).await.0, StatusCode::FORBIDDEN);

    let reset = g.make(&path, MASTER, json!({})).await;
    let token = reset["token"].as_str().unwrap();
    let new = "a brand new secret value";
    let redeem = |t: &str, p: &str| {
        g.req(Method::POST, "/auth/password/reset").json(&json!({"token": t, "new_password": p})).send()
    };
    assert_eq!(redeem("lvr_wrong", new).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(redeem(token, "short").await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY, "does not use it up");
    assert_eq!(redeem(token, new).await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(redeem(token, "yet another new secret").await.unwrap().status(), StatusCode::BAD_REQUEST, "only once");
    assert_eq!(
        g.browse(&victim, Method::GET, "/admin/v1/me", None).await.0,
        StatusCode::UNAUTHORIZED,
        "every session ends"
    );
    assert!(g.login("v@a.test", new).await.is_ok());

    let late = g.make(&path, MASTER, json!({})).await;
    sqlx::query("UPDATE password_resets SET expires_at = now() - interval '1 second'")
        .execute(g.db.pool())
        .await
        .unwrap();
    assert_eq!(
        redeem(late["token"].as_str().unwrap(), "too late for this one").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
}

// ---------------------------------------------------------------------------------------------
// Invitations
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn invitations_cannot_exceed_the_inviter_or_be_reused() {
    let g = gateway!("");
    let a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": a})).await);
    let (admin, _) = g.sign_up("admin@a.test", json!({"organization_id": a, "role": "admin"})).await;
    let invite = |body: Value| g.browse(&admin, Method::POST, "/admin/v1/invitations", Some(body));

    assert_eq!(
        invite(json!({"email": "x@a.test", "organization_id": a, "role": "owner"})).await.0,
        StatusCode::FORBIDDEN,
        "owner exceeds admin"
    );
    assert_eq!(
        invite(json!({"email": "x@a.test", "organization_id": b})).await.0,
        StatusCode::NOT_FOUND,
        "another tenant"
    );
    assert_eq!(invite(json!({"email": "x@a.test"})).await.0, StatusCode::FORBIDDEN, "instance-wide");
    assert_eq!(invite(json!({"email": "bad", "organization_id": a})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        invite(json!({"email": "x@a.test", "organization_id": a, "role": "nope"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        invite(json!({"email": "x@a.test", "organization_id": a, "expires_in_secs": 99999999})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Into a team: membership of the team and its organization, and the role at the team.
    let (s, made) = invite(json!({"email": "dev@a.test", "team_id": team, "role": "developer"})).await;
    assert_eq!(s, StatusCode::CREATED, "{made}");
    assert_eq!(made["organization_id"], json!(a));
    let token = made["token"].as_str().unwrap().to_string();
    let s = g.req(Method::GET, &format!("/auth/invitations/{token}")).send().await.unwrap().status();
    assert_eq!(s, StatusCode::OK);
    let (_, listed) = g.browse(&admin, Method::GET, "/admin/v1/invitations", None).await;
    assert!(!listed.to_string().contains(&token), "the token is shown once");
    let (_, audit) = g.key(Method::GET, "/admin/v1/audit?object_type=invitation", MASTER, None).await;
    assert!(!audit.to_string().contains(&token));

    let accept =
        |t: String, body: Value| g.req(Method::POST, &format!("/auth/invitations/{t}/accept")).json(&body).send();
    assert_eq!(
        accept(token.clone(), json!({})).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "needs a password"
    );
    assert_eq!(
        accept(token.clone(), json!({"password": "short"})).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let accepted = accept(token.clone(), json!({"password": PASSWORD})).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::CREATED);
    let dev = Browser {
        cookie: session_cookie(&accepted),
        csrf: accepted.json::<Value>().await.unwrap()["csrf_token"].as_str().unwrap().to_string(),
    };
    let (_, me) = g.browse(&dev, Method::GET, "/admin/v1/me", None).await;
    assert_eq!(
        (me["grants"][0]["role_id"].as_str(), me["grants"][0]["scope_id"].as_str()),
        (Some("developer"), Some(team.as_str()))
    );
    let (_, members) = g.key(Method::GET, &format!("/admin/v1/teams/{team}/members"), MASTER, None).await;
    assert_eq!(members["data"].as_array().unwrap().len(), 1);
    let (_, org_members) = g.key(Method::GET, &format!("/admin/v1/organizations/{a}/members"), MASTER, None).await;
    assert_eq!(org_members["data"].as_array().unwrap().len(), 2);

    // Used, revoked and expired invitations are all dead.
    assert_eq!(accept(token.clone(), json!({"password": PASSWORD})).await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(
        g.req(Method::GET, &format!("/auth/invitations/{token}")).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let (_, revoked) = invite(json!({"email": "r@a.test", "organization_id": a})).await;
    assert_eq!(
        g.browse(&admin, Method::DELETE, &format!("/admin/v1/invitations/{}", id(&revoked)), None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        accept(revoked["token"].as_str().unwrap().to_string(), json!({"password": PASSWORD})).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let (_, late) = invite(json!({"email": "l@a.test", "organization_id": a})).await;
    let mut tx = g.db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let changed = sqlx::query("UPDATE invitations SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(Uuid::parse_str(&id(&late)).unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    tx.commit().await.unwrap();
    assert_eq!(
        accept(late["token"].as_str().unwrap().to_string(), json!({"password": PASSWORD})).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    // Another organization's admin cannot see or revoke them.
    let (other, _) = g.sign_up("admin@b.test", json!({"organization_id": b, "role": "admin"})).await;
    let (_, theirs) = invite(json!({"email": "z@a.test", "organization_id": a})).await;
    assert_eq!(
        g.browse(&other, Method::GET, &format!("/admin/v1/invitations/{}", id(&theirs)), None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        g.browse(&other, Method::DELETE, &format!("/admin/v1/invitations/{}", id(&theirs)), None).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, visible) = g.browse(&other, Method::GET, "/admin/v1/invitations", None).await;
    let visible = visible["data"].as_array().unwrap();
    assert!(!visible.is_empty() && visible.iter().all(|i| i["organization_id"] == json!(b)), "{visible:?}");
}

/// An invitation to an address that already has an account must not become a way into that account.
#[tokio::test]
async fn invitations_cannot_take_over_an_existing_account() {
    let g = gateway!("");
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (victim, victim_id) = g.sign_up("victim@a.test", json!({})).await;
    let inv = g
        .make(
            "/admin/v1/invitations",
            MASTER,
            json!({"email": "VICTIM@a.test", "organization_id": org, "role": "viewer"}),
        )
        .await;
    let token = inv["token"].as_str().unwrap();
    let path = format!("/auth/invitations/{token}/accept");

    // Whoever holds the link cannot set the account's password.
    let attacker = "the attackers new password";
    let resp = g.req(Method::POST, &path).json(&json!({"password": attacker})).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(g.login("victim@a.test", attacker).await.is_err());
    assert!(g.login("victim@a.test", PASSWORD).await.is_ok());

    // Signed in as someone else: refused, and the invitation is not spent.
    let (other, _) = g.sign_up("other@a.test", json!({})).await;
    assert_eq!(g.browse(&other, Method::POST, &path, Some(json!({}))).await.0, StatusCode::CONFLICT);

    // The owner of the address, signed in, needs the CSRF token, then joins.
    let forged = Browser { csrf: "x".into(), ..victim.clone() };
    assert_eq!(g.browse(&forged, Method::POST, &path, Some(json!({}))).await.0, StatusCode::FORBIDDEN);
    let (s, out) = g.browse(&victim, Method::POST, &path, Some(json!({}))).await;
    assert_eq!((s, out["user"]["id"].as_str()), (StatusCode::OK, Some(victim_id.as_str())));
    let (_, me) = g.browse(&victim, Method::GET, "/admin/v1/me", None).await;
    assert_eq!(me["grants"][0]["role_id"], "viewer");
}

// ---------------------------------------------------------------------------------------------
// Access groups
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn access_groups_name_sets_of_models() {
    let g = gateway!("");
    let a = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A", "models": ["gpt", "claude"]})).await);
    let b = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let group = g
        .make("/admin/v1/access_groups", MASTER, json!({"name": "Fast", "organization_id": a, "models": ["gpt"]}))
        .await;
    let reference = format!("group:{}", id(&group));

    // A key limited to the group reaches its models, and changes to the group apply at once.
    let k = g.make("/admin/v1/keys", MASTER, json!({"organization_id": a, "models": [reference]})).await;
    let key = k["key"].as_str().unwrap();
    assert_eq!(g.chat(key, "gpt").await, StatusCode::OK);
    assert_eq!(g.chat(key, "claude").await, StatusCode::FORBIDDEN);
    let (_, models) = g.key(Method::GET, "/v1/models", key, None).await;
    assert_eq!(
        models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(),
        vec!["gpt"]
    );
    let path = format!("/admin/v1/access_groups/{}", id(&group));
    assert_eq!(g.key(Method::PATCH, &path, MASTER, Some(json!({"models": ["claude"]}))).await.0, StatusCode::OK);
    assert_eq!(g.chat(key, "claude").await, StatusCode::OK);
    assert_eq!(g.chat(key, "gpt").await, StatusCode::FORBIDDEN);

    // An empty group allows nothing: it must not read as "no restriction".
    assert_eq!(g.key(Method::PATCH, &path, MASTER, Some(json!({"models": []}))).await.0, StatusCode::OK);
    assert_eq!(g.chat(key, "gpt").await, StatusCode::FORBIDDEN);
    assert_eq!(g.chat(key, "claude").await, StatusCode::FORBIDDEN);

    // Groups work as a team's ceiling, and for customers.
    assert_eq!(g.key(Method::PATCH, &path, MASTER, Some(json!({"models": ["gpt"]}))).await.0, StatusCode::OK);
    let team = id(&g
        .make(
            "/admin/v1/teams",
            MASTER,
            json!({"name": "T", "organization_id": a, "models": [format!("group:{}", id(&group))]}),
        )
        .await);
    let ok_key = g.make("/admin/v1/keys", MASTER, json!({"team_id": team, "models": ["gpt"]})).await;
    assert_eq!(g.chat(ok_key["key"].as_str().unwrap(), "gpt").await, StatusCode::OK);
    assert_eq!(
        g.key(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"team_id": team, "models": ["claude"]}))).await.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "outside the team's group"
    );
    g.make(
        "/admin/v1/customers",
        MASTER,
        json!({"external_id": "c", "organization_id": a, "models": [format!("group:{}", id(&group))]}),
    )
    .await;
    let open = g.make("/admin/v1/keys", MASTER, json!({"organization_id": a})).await;
    let as_c = |m: &str| json!({"model": m, "user": "c", "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(
        g.key(Method::POST, "/v1/chat/completions", open["key"].as_str().unwrap(), Some(as_c("gpt"))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        g.key(Method::POST, "/v1/chat/completions", open["key"].as_str().unwrap(), Some(as_c("claude"))).await.0,
        StatusCode::FORBIDDEN
    );

    // Validation: a group fits its organization, holds no groups, and references must resolve.
    assert_eq!(
        g.key(
            Method::POST,
            "/admin/v1/access_groups",
            MASTER,
            Some(json!({"name": "X", "organization_id": b, "models": [format!("group:{}", id(&group))]}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.key(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": ["group:nope"]}))).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.key(Method::POST, "/admin/v1/keys", MASTER, Some(json!({"models": [format!("group:{}", Uuid::now_v7())]})))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.key(Method::POST, "/admin/v1/access_groups", MASTER, Some(json!({"name": "FAST", "organization_id": a})))
            .await
            .0,
        StatusCode::CONFLICT
    );

    // Tenancy: another organization cannot read, change or point at this group.
    let (other, _) = g.sign_up("b@b.test", json!({"organization_id": b, "role": "admin"})).await;
    assert_eq!(g.browse(&other, Method::GET, &path, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.browse(&other, Method::PATCH, &path, Some(json!({"models": ["claude"]}))).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.browse(&other, Method::DELETE, &path, None).await.0, StatusCode::NOT_FOUND);
    let foreign = json!({"organization_id": b, "models": [format!("group:{}", id(&group))]});
    assert_eq!(
        g.browse(&other, Method::POST, "/admin/v1/keys", Some(foreign)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g.browse(&other, Method::GET, "/admin/v1/access_groups", None).await.1["data"].as_array().unwrap().len(),
        0
    );
    // A shared group is usable by anyone.
    let shared = g.make("/admin/v1/access_groups", MASTER, json!({"name": "Shared", "models": ["gpt"]})).await;
    assert_eq!(
        g.browse(&other, Method::GET, "/admin/v1/access_groups", None).await.1["data"].as_array().unwrap().len(),
        1
    );
    let mine = g
        .browse(
            &other,
            Method::POST,
            "/admin/v1/keys",
            Some(json!({"organization_id": b, "models": [format!("group:{}", id(&shared))]})),
        )
        .await;
    assert_eq!(mine.0, StatusCode::CREATED, "{}", mine.1);

    // A group in use cannot be deleted.
    assert_eq!(g.key(Method::DELETE, &path, MASTER, None).await.0, StatusCode::CONFLICT);
}

// ---------------------------------------------------------------------------------------------
// JWTs
// ---------------------------------------------------------------------------------------------

fn jwt_config(issuer: &str, extra: &str) -> String {
    format!(
        "  jwt:\n    issuer: \"{issuer}\"\n    audience: llmvega\n    jwks_url: \"{issuer}/jwks\"\n    team_claim: team\n{extra}"
    )
}

fn claims(issuer: &str, subject: &str, email: &str) -> Value {
    json!({"iss": issuer, "aud": "llmvega", "sub": subject, "exp": now() + 600, "email": email, "email_verified": true})
}

#[tokio::test]
async fn jwts_are_verified_strictly() {
    let (issuer, idp) = start_idp().await;
    let g = gateway!(&jwt_config(&issuer, ""));
    g.sign_up("a@a.test", json!({})).await;
    let good = claims(&issuer, "sub-1", "a@a.test");
    let call = |t: String| {
        let g = &g;
        async move { g.key(Method::GET, "/v1/models", &t, None).await.0 }
    };
    assert_eq!(call(sign(&good)).await, StatusCode::OK);

    let with = |k: &str, v: Value| {
        let mut c = good.clone();
        c[k] = v;
        sign(&c)
    };
    assert_eq!(call(with("iss", json!("https://other.test"))).await, StatusCode::UNAUTHORIZED, "issuer");
    assert_eq!(call(with("aud", json!("someone-else"))).await, StatusCode::UNAUTHORIZED, "audience");
    assert_eq!(call(with("exp", json!(now() - 300))).await, StatusCode::UNAUTHORIZED, "expired");
    assert_eq!(call(with("nbf", json!(now() + 300))).await, StatusCode::UNAUTHORIZED, "not yet valid");
    let mut no_exp = good.clone();
    no_exp.as_object_mut().unwrap().remove("exp");
    assert_eq!(call(sign(&no_exp)).await, StatusCode::UNAUTHORIZED, "no expiry");
    let mut no_sub = good.clone();
    no_sub.as_object_mut().unwrap().remove("sub");
    assert_eq!(call(sign(&no_sub)).await, StatusCode::UNAUTHORIZED, "no subject");

    // Tampering, and the classic forgery: signing with the provider's public key as a shared secret.
    let token = sign(&good);
    let mut parts: Vec<&str> = token.split('.').collect();
    let other = sign(&claims(&issuer, "sub-2", "a@a.test"));
    let other_body = other.split('.').nth(1).unwrap().to_string();
    parts[1] = &other_body;
    assert_eq!(call(parts.join(".")).await, StatusCode::UNAUTHORIZED, "swapped body");
    let mut hs = Header::new(Algorithm::HS256);
    hs.kid = Some(KID.into());
    let forged = encode(&hs, &good, &EncodingKey::from_secret(TEST_X.as_bytes())).unwrap();
    assert_eq!(call(forged).await, StatusCode::UNAUTHORIZED, "shared-secret algorithm");

    // Junk key ids cannot make us hammer the provider.
    let before = idp.jwks_hits.load(Ordering::SeqCst);
    for i in 0..5 {
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some(format!("unknown-{i}"));
        let t = encode(&h, &good, &EncodingKey::from_ec_pem(TEST_EC_KEY.as_bytes()).unwrap()).unwrap();
        assert_eq!(call(t).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(idp.jwks_hits.load(Ordering::SeqCst), before, "the keys were fetched recently");

    // Things that look like our keys never go near the provider's code paths.
    assert_eq!(call("sk-lv-notarealkey".to_string()).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call("garbage".to_string()).await, StatusCode::UNAUTHORIZED);
}

/// The takeover attempt: registering someone's address at the provider without verifying it.
#[tokio::test]
async fn unverified_emails_cannot_claim_an_account() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&jwt_config(
        &issuer,
        "    identity: {auto_provision: true, allowed_email_domains: [a.test, b.test]}\n"
    ));
    let (_, victim_id) = g.sign_up("victim@a.test", json!({})).await;

    let mut forged = claims(&issuer, "attacker", "victim@a.test");
    forged["email_verified"] = json!(false);
    assert_eq!(g.key(Method::GET, "/v1/models", &sign(&forged), None).await.0, StatusCode::UNAUTHORIZED);
    let mut silent = claims(&issuer, "attacker", "victim@a.test");
    silent.as_object_mut().unwrap().remove("email_verified");
    assert_eq!(g.key(Method::GET, "/v1/models", &sign(&silent), None).await.0, StatusCode::UNAUTHORIZED);

    // Verified: links, and from then on the subject decides, whatever the email says later.
    let linked = claims(&issuer, "real-sub", "victim@a.test");
    assert_eq!(g.key(Method::GET, "/v1/models", &sign(&linked), None).await.0, StatusCode::OK);
    let moved = claims(&issuer, "real-sub", "new-address@b.test");
    assert_eq!(g.key(Method::GET, "/v1/models", &sign(&moved), None).await.0, StatusCode::OK);
    let admin_view = json!({"sub": "real-sub", "iss": issuer, "aud": "llmvega", "exp": now() + 600, "scope": "admin"});
    let (s, me) = g.key(Method::GET, "/admin/v1/me", &sign(&admin_view), None).await;
    assert_eq!((s, me["user"]["id"].as_str()), (StatusCode::OK, Some(victim_id.as_str())));

    // New users: provisioned when allowed, limited to the allowed domains.
    assert_eq!(
        g.key(Method::GET, "/v1/models", &sign(&claims(&issuer, "new", "new@a.test")), None).await.0,
        StatusCode::OK
    );
    let (_, users) = g.key(Method::GET, "/admin/v1/users?limit=200", MASTER, None).await;
    assert!(users.to_string().contains("new@a.test"));
    assert_eq!(
        g.key(Method::GET, "/v1/models", &sign(&claims(&issuer, "evil", "x@evil.test")), None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn jwt_callers_use_models_through_their_team() {
    let (issuer, _idp) = start_idp().await;
    let org_id = Uuid::now_v7();
    let g = gateway!(&jwt_config(
        &issuer,
        &format!(
            "    identity:\n      role_mappings:\n        - {{group: platform-admins, role: owner, scope_type: instance}}\n        - {{group: bad-mapping, role: owner, scope_type: organization, scope_id: \"{org_id}\"}}\n"
        )
    ));
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let team =
        id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org, "models": ["gpt"]})).await);
    let other_team = id(&g
        .make("/admin/v1/teams", MASTER, json!({"name": "U", "organization_id": org, "models": ["claude"]}))
        .await);
    let (_, uid) = g.sign_up("a@a.test", json!({"team_id": team})).await;
    let token = |extra: Value| {
        let mut c = claims(&issuer, "sub-1", "a@a.test");
        for (k, v) in extra.as_object().unwrap() {
            c[k] = v.clone();
        }
        sign(&c)
    };

    // No team named: authenticated, but no models.
    assert_eq!(g.chat(&token(json!({})), "gpt").await, StatusCode::FORBIDDEN);
    assert_eq!(g.key(Method::GET, "/v1/models", &token(json!({})), None).await.1["data"].as_array().unwrap().len(), 0);
    // Their team: its models and no others.
    let member = token(json!({"team": team}));
    assert_eq!(g.chat(&member, "gpt").await, StatusCode::OK);
    assert_eq!(g.chat(&member, "claude").await, StatusCode::FORBIDDEN);
    // A team they are not in: the claim alone gets nothing.
    let outsider = token(json!({"team": other_team}));
    assert_eq!(g.chat(&outsider, "claude").await, StatusCode::FORBIDDEN);
    // A blocked team refuses them; so does a blocked user, even with a cached token.
    g.key(Method::PATCH, &format!("/admin/v1/teams/{team}"), MASTER, Some(json!({"blocked": true}))).await;
    assert_eq!(g.chat(&member, "gpt").await, StatusCode::UNAUTHORIZED);
    g.key(Method::PATCH, &format!("/admin/v1/teams/{team}"), MASTER, Some(json!({"blocked": false}))).await;
    assert_eq!(g.chat(&member, "gpt").await, StatusCode::OK);

    // Scopes: unrelated ones are ignored; admin needs asking for, and only grants what roles do.
    assert_eq!(
        g.key(Method::GET, "/admin/v1/me", &member, None).await.0,
        StatusCode::FORBIDDEN,
        "inference by default"
    );
    let openid_only = token(json!({"team": team, "scope": "openid profile"}));
    assert_eq!(g.chat(&openid_only, "gpt").await, StatusCode::OK);
    let admin_scope = token(json!({"scope": "admin"}));
    let (s, me) = g.key(Method::GET, "/admin/v1/me", &admin_scope, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["grants"].as_array().unwrap().len(), 0);
    assert_eq!(
        g.key(Method::GET, &format!("/admin/v1/organizations/{org}"), &admin_scope, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(g.chat(&admin_scope, "gpt").await, StatusCode::FORBIDDEN, "an admin scope does not call models");

    // Groups map to roles for as long as the token says so.
    let mapped = token(json!({"scope": "admin", "groups": ["platform-admins"]}));
    let (_, me) = g.key(Method::GET, "/admin/v1/me", &mapped, None).await;
    assert_eq!(me["grants"][0]["role_id"], "owner");
    assert_eq!(g.key(Method::GET, &format!("/admin/v1/organizations/{org}"), &mapped, None).await.0, StatusCode::OK);
    let (_, audit_me) = g.key(Method::GET, &format!("/admin/v1/users/{uid}"), &mapped, None).await;
    assert_eq!(audit_me["id"], json!(uid));
    let (s, bindings) = g.key(Method::GET, &format!("/admin/v1/role_bindings?user_id={uid}"), MASTER, None).await;
    assert_eq!(
        (s, bindings["data"].as_array().unwrap().len()),
        (StatusCode::OK, 0),
        "nothing stored: it lasts as long as the claim"
    );

    // Blocking the user: the cached token stops at once.
    assert_eq!(g.chat(&member, "gpt").await, StatusCode::OK);
    g.key(Method::PATCH, &format!("/admin/v1/users/{uid}"), MASTER, Some(json!({"blocked": true}))).await;
    assert_eq!(g.chat(&member, "gpt").await, StatusCode::UNAUTHORIZED);
}

/// A cached token stops working at its expiry, not when its 300-second cache entry ages out.
#[tokio::test]
async fn cached_tokens_stop_at_their_expiry() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&jwt_config(&issuer, ""));
    g.sign_up("a@a.test", json!({})).await;
    // Expired, but inside the 60 seconds allowed for clock skew, so it is accepted today...
    let mut c = claims(&issuer, "sub-1", "a@a.test");
    c["exp"] = json!(now() - 58);
    let token = sign(&c);
    assert_eq!(g.key(Method::GET, "/v1/models", &token, None).await.0, StatusCode::OK);
    // ...and refused once past it, which a stale cache entry would have hidden.
    tokio::time::sleep(Duration::from_millis(3100)).await;
    assert_eq!(g.key(Method::GET, "/v1/models", &token, None).await.0, StatusCode::UNAUTHORIZED);

    // An unexpired token is served from the cache, without verifying again.
    let lasting = sign(&claims(&issuer, "sub-1", "a@a.test"));
    assert_eq!(g.key(Method::GET, "/v1/models", &lasting, None).await.0, StatusCode::OK);
    assert_eq!(g.key(Method::GET, "/v1/models", &lasting, None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn jwks_location_comes_from_discovery_when_not_configured() {
    let (issuer, idp) = start_idp().await;
    let auth = format!("  jwt:\n    issuer: \"{issuer}\"\n    audience: llmvega\n");
    let g = gateway!(&auth);
    g.sign_up("a@a.test", json!({})).await;
    assert_eq!(
        g.key(Method::GET, "/v1/models", &sign(&claims(&issuer, "s", "a@a.test")), None).await.0,
        StatusCode::OK
    );
    assert_eq!(idp.jwks_hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------------------------
// Introspection and trusted headers
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn opaque_tokens_are_checked_with_the_provider() {
    let (issuer, idp) = start_idp().await;
    let auth = format!(
        "  introspection:\n    url: \"{issuer}/introspect\"\n    client_id: rs\n    client_secret: rs-secret\n    team_claim: team\n"
    );
    let g = gateway!(&auth);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "models": ["gpt"]})).await);
    g.sign_up("a@a.test", json!({"team_id": team})).await;
    idp.active_tokens.lock().unwrap().insert("good".into(), json!({"active": true, "sub": "s1", "email": "a@a.test", "email_verified": true, "team": team, "exp": now() + 600}));
    idp.active_tokens
        .lock()
        .unwrap()
        .insert("stale".into(), json!({"active": false, "sub": "s1", "email": "a@a.test", "email_verified": true}));

    assert_eq!(g.chat("good", "gpt").await, StatusCode::OK);
    assert_eq!(g.chat("good", "claude").await, StatusCode::FORBIDDEN);
    assert_eq!(g.chat("stale", "gpt").await, StatusCode::UNAUTHORIZED);
    assert_eq!(g.chat("unknown", "gpt").await, StatusCode::UNAUTHORIZED);

    // A good answer is cached; a key of ours is never shown to the provider.
    let hits = idp.introspection_hits.load(Ordering::SeqCst);
    assert_eq!(g.chat("good", "gpt").await, StatusCode::OK);
    assert_eq!(g.chat("sk-lv-someone-elses-key", "gpt").await, StatusCode::UNAUTHORIZED);
    assert_eq!(g.chat("sk-another-secret", "gpt").await, StatusCode::UNAUTHORIZED);
    assert_eq!(idp.introspection_hits.load(Ordering::SeqCst), hits);
}

#[tokio::test]
async fn introspection_outages_are_not_mistaken_for_bad_tokens() {
    let auth = "  introspection:\n    url: \"http://127.0.0.1:9/introspect\"\n    client_id: rs\n    client_secret: rs-secret\n";
    let g = gateway!(auth);
    assert_eq!(g.chat("anything", "gpt").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(g.chat(MASTER, "gpt").await, StatusCode::OK, "the master key and keys need no provider");
}

const PROXY_AUTH: &str = "  trusted_header:\n    user_header: x-forwarded-user\n    email_header: x-forwarded-email\n    groups_header: x-forwarded-groups\n    team_header: x-forwarded-team\n    default_scopes: [inference, admin]\n    identity:\n      role_mappings:\n        - {group: ops, role: owner, scope_type: instance}\n";

#[tokio::test]
async fn proxy_headers_count_only_from_a_trusted_proxy() {
    let trusted = gateway!(PROXY_AUTH, "trusted_proxies: [\"127.0.0.1\"]");
    let team = id(&trusted.make("/admin/v1/teams", MASTER, json!({"name": "T", "models": ["gpt"]})).await);
    trusted.sign_up("a@a.test", json!({"team_id": team})).await;
    let send = |g: &Gw, user: &str, groups: &str, team: &str| {
        g.req(Method::POST, "/v1/chat/completions")
            .header("x-forwarded-user", user)
            .header("x-forwarded-email", "a@a.test")
            .header("x-forwarded-groups", groups)
            .header("x-forwarded-team", team)
            .json(&json!({"model": "gpt", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
    };
    assert_eq!(send(&trusted, "alice", "", &team).await.unwrap().status(), StatusCode::OK);
    assert_eq!(send(&trusted, "alice", "", "").await.unwrap().status(), StatusCode::FORBIDDEN, "no team");
    let as_ops = trusted
        .req(Method::GET, "/admin/v1/me")
        .header("x-forwarded-user", "alice")
        .header("x-forwarded-groups", "ops")
        .send()
        .await
        .unwrap();
    let me: Value = as_ops.json().await.unwrap();
    assert_eq!(me["grants"][0]["role_id"], "owner");

    // The same headers from anyone else do nothing. A real key still wins over them.
    let other_proxy = gateway!(PROXY_AUTH, "trusted_proxies: [\"10.0.0.1\"]");
    assert_eq!(send(&other_proxy, "alice", "ops", "").await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let spoof = other_proxy
        .req(Method::GET, "/admin/v1/me")
        .bearer_auth(MASTER)
        .header("x-forwarded-user", "alice")
        .send()
        .await
        .unwrap();
    assert_eq!(spoof.json::<Value>().await.unwrap()["is_master"], true);
}

#[test]
fn trusted_headers_need_trusted_proxies_in_the_config() {
    let yaml = format!(
        "auth:\n  master_key: {MASTER}\n  key_pepper: {PEPPER}\n{PROXY_AUTH}database:\n  url: postgres://x/y\nmodel_groups:\n  - name: g\n    deployments:\n      - {{provider: openai, model: m, api_key: k}}\n"
    );
    let err = Config::from_yaml(&yaml, &|_| None).unwrap_err().to_string();
    assert!(err.contains("trusted_proxies"), "{err}");
    let insecure = format!(
        "auth:\n  master_key: {MASTER}\n  key_pepper: {PEPPER}\n  jwt: {{issuer: \"http://idp.example.test\", audience: a}}\ndatabase:\n  url: postgres://x/y\nmodel_groups:\n  - name: g\n    deployments:\n      - {{provider: openai, model: m, api_key: k}}\n"
    );
    let err = Config::from_yaml(&insecure, &|_| None).unwrap_err().to_string();
    assert!(err.contains("https"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// Single sign-on
// ---------------------------------------------------------------------------------------------

fn oidc_config(issuer: &str, identity: &str) -> String {
    format!(
        "  oidc:\n    - id: corp\n      issuer: \"{issuer}\"\n      client_id: {CLIENT_ID}\n      client_secret: top-secret\n      redirect_uri: \"https://gw.test/auth/sso/corp/callback\"\n{identity}"
    )
}

struct Flow {
    cookie: String,
    state: String,
    nonce: String,
    challenge: String,
}

async fn begin_sso(g: &Gw, return_to: &str) -> Flow {
    let resp = g.req(Method::GET, &format!("/auth/sso/corp/start?return_to={return_to}")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = reqwest::Url::parse(resp.headers()["location"].to_str().unwrap()).unwrap();
    let q: HashMap<String, String> = location.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["scope"].contains("openid"));
    assert!(!location.as_str().contains("top-secret"), "the client secret stays server-side");
    let cookie =
        cookies_from(&resp).iter().find(|c| c.starts_with("lv_sso=")).unwrap().split(';').next().unwrap().to_string();
    Flow { cookie, state: q["state"].clone(), nonce: q["nonce"].clone(), challenge: q["code_challenge"].clone() }
}

fn id_claims(issuer: &str, nonce: &str, email: &str) -> Value {
    json!({"iss": issuer, "aud": CLIENT_ID, "sub": format!("sso-{email}"), "exp": now() + 600, "nonce": nonce, "email": email, "email_verified": true, "name": "Corp User"})
}

async fn finish_sso(g: &Gw, flow: &Flow, state: &str) -> Response {
    g.req(Method::GET, &format!("/auth/sso/corp/callback?code=abc&state={state}"))
        .header("cookie", &flow.cookie)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn sso_signs_in_through_the_full_flow() {
    let (issuer, idp) = start_idp().await;
    let g = gateway!(&oidc_config(
        &issuer,
        "      identity:\n        role_mappings:\n          - {group: lv-admins, role: owner, scope_type: instance}\n"
    ));
    let (_, uid) = g.sign_up("a@a.test", json!({})).await;
    let (s, providers) =
        (StatusCode::OK, g.req(Method::GET, "/auth/providers").send().await.unwrap().json::<Value>().await.unwrap());
    assert_eq!((s, providers["oidc"].clone()), (StatusCode::OK, json!(["corp"])));

    let flow = begin_sso(&g, "/dashboard").await;
    let mut claims = id_claims(&issuer, &flow.nonce, "a@a.test");
    claims["groups"] = json!(["lv-admins"]);
    *idp.id_claims.lock().unwrap() = claims;
    let resp = finish_sso(&g, &flow, &flow.state).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/dashboard");

    // The exchange proved possession: secret and PKCE verifier reach the token endpoint.
    let form = idp.last_token_form.lock().unwrap().clone();
    assert_eq!(
        (form["client_secret"].as_str(), form["code"].as_str(), form["grant_type"].as_str()),
        ("top-secret", "abc", "authorization_code")
    );
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())), flow.challenge);

    // Signed in as the existing account, with the mapped role for this session only.
    let cookie = session_cookie(&resp);
    let info: Value =
        g.req(Method::GET, "/auth/session").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!((info["user"]["id"].as_str(), info["provider"].as_str()), (Some(uid.as_str()), Some(issuer.as_str())));
    let me: Value =
        g.req(Method::GET, "/admin/v1/me").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["grants"][0]["role_id"], "owner");
    assert_eq!(
        g.key(Method::GET, &format!("/admin/v1/role_bindings?user_id={uid}"), MASTER, None).await.1["data"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // And a sign-in without the group has no such role.
    let flow = begin_sso(&g, "/").await;
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "a@a.test");
    let resp = finish_sso(&g, &flow, &flow.state).await;
    let cookie = session_cookie(&resp);
    let me: Value =
        g.req(Method::GET, "/admin/v1/me").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["grants"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn sso_rejects_anything_that_does_not_match() {
    let (issuer, idp) = start_idp().await;
    let g =
        gateway!(&oidc_config(&issuer, "      identity: {auto_provision: true, allowed_email_domains: [a.test]}\n"));
    g.sign_up("a@a.test", json!({})).await;
    let code = |r: Response| async move {
        (r.status(), r.json::<Value>().await.unwrap()["code"].as_str().unwrap().to_string())
    };

    // No flow cookie, a forged one, a wrong state: another browser's response is refused (login CSRF).
    let flow = begin_sso(&g, "/").await;
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "a@a.test");
    let no_cookie =
        g.req(Method::GET, &format!("/auth/sso/corp/callback?code=abc&state={}", flow.state)).send().await.unwrap();
    assert_eq!(code(no_cookie).await, (StatusCode::BAD_REQUEST, "sso_failed".to_string()));
    let forged = Flow {
        cookie: format!("{}x", flow.cookie),
        state: flow.state.clone(),
        nonce: String::new(),
        challenge: String::new(),
    };
    assert_eq!(code(finish_sso(&g, &forged, &flow.state).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(finish_sso(&g, &flow, "wrong-state").await).await.0, StatusCode::BAD_REQUEST);

    // A replayed identity token from an earlier sign-in carries the wrong nonce.
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, "an-old-nonce", "a@a.test");
    assert_eq!(code(finish_sso(&g, &flow, &flow.state).await).await.0, StatusCode::BAD_REQUEST);
    // A token for another application, or from another issuer.
    let mut other_aud = id_claims(&issuer, &flow.nonce, "a@a.test");
    other_aud["aud"] = json!("another-app");
    *idp.id_claims.lock().unwrap() = other_aud;
    assert_eq!(code(finish_sso(&g, &flow, &flow.state).await).await.0, StatusCode::BAD_REQUEST);
    let mut other_iss = id_claims(&issuer, &flow.nonce, "a@a.test");
    other_iss["iss"] = json!("https://other.test");
    *idp.id_claims.lock().unwrap() = other_iss;
    assert_eq!(code(finish_sso(&g, &flow, &flow.state).await).await.0, StatusCode::BAD_REQUEST);

    // An unverified address cannot claim an account; a domain outside the list cannot sign in.
    let mut unverified = id_claims(&issuer, &flow.nonce, "a@a.test");
    unverified["email_verified"] = json!(false);
    unverified["sub"] = json!("attacker");
    *idp.id_claims.lock().unwrap() = unverified;
    assert_eq!(code(finish_sso(&g, &flow, &flow.state).await).await, (StatusCode::FORBIDDEN, "no_account".to_string()));
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "x@evil.test");
    assert_eq!(code(finish_sso(&g, &flow, &flow.state).await).await.0, StatusCode::FORBIDDEN);

    // A new user in an allowed domain is created, and a blocked user is refused.
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "new@a.test");
    let resp = finish_sso(&g, &flow, &flow.state).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let cookie = session_cookie(&resp);
    let info: Value =
        g.req(Method::GET, "/auth/session").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    let new_id = info["user"]["id"].as_str().unwrap().to_string();
    g.key(Method::PATCH, &format!("/admin/v1/users/{new_id}"), MASTER, Some(json!({"blocked": true}))).await;
    assert_eq!(finish_sso(&g, &flow, &flow.state).await.status(), StatusCode::FORBIDDEN);

    // An unknown provider, and an open redirect through return_to.
    assert_eq!(g.req(Method::GET, "/auth/sso/nope/start").send().await.unwrap().status(), StatusCode::NOT_FOUND);
    let evil = begin_sso(&g, "https://evil.test/phish").await;
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &evil.nonce, "a@a.test");
    let resp = finish_sso(&g, &evil, &evil.state).await;
    assert_eq!(resp.headers()["location"], "/");
}

#[tokio::test]
async fn sso_without_provisioning_needs_an_existing_account() {
    let (issuer, idp) = start_idp().await;
    let g = gateway!(&oidc_config(&issuer, ""));
    let flow = begin_sso(&g, "/").await;
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "stranger@a.test");
    assert_eq!(finish_sso(&g, &flow, &flow.state).await.status(), StatusCode::FORBIDDEN);
    let (_, users) = g.key(Method::GET, "/admin/v1/users", MASTER, None).await;
    assert_eq!(users["data"].as_array().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------------------------
// What a provider's groups mean here
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn groups_grant_roles_and_teams_for_as_long_as_the_provider_says() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&jwt_config(&issuer, ""));
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let team =
        id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org, "models": ["gpt"]})).await);
    let manual = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "Manual", "organization_id": org})).await);
    let (_, uid) = g.sign_up("a@a.test", json!({"team_id": manual})).await;

    let binding = g
        .make(
            "/admin/v1/group_bindings",
            MASTER,
            json!({"group": "eng", "role": "viewer", "scope_type": "team", "scope_id": team, "team_member": true, "provider": issuer}),
        )
        .await;
    let token = |groups: Value, marker: &str, team_claim: Option<&str>| {
        let mut c = claims(&issuer, "sub-1", "a@a.test");
        c["groups"] = groups;
        c["jti"] = json!(marker);
        if let Some(t) = team_claim {
            c["team"] = json!(t);
        }
        sign(&c)
    };
    let members = |team: String| {
        let g = &g;
        async move {
            let (_, v) = g.key(Method::GET, &format!("/admin/v1/teams/{team}/members"), MASTER, None).await;
            v["data"].as_array().unwrap().iter().map(id).collect::<Vec<_>>()
        }
    };

    // In the group: the role for as long as the token says, and membership of the team.
    let inside = token(json!(["eng"]), "1", Some(&team));
    assert_eq!(g.chat(&inside, "gpt").await, StatusCode::OK);
    assert_eq!(members(team.clone()).await, vec![uid.clone()]);
    let mine = g.key(Method::POST, "/admin/v1/keys", &inside, Some(json!({"team_id": team}))).await;
    assert_eq!(mine.0, StatusCode::FORBIDDEN, "viewer cannot make keys");
    let (s, read) = g.key(Method::GET, &format!("/admin/v1/teams/{team}"), &inside, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{read}");
    let scoped = {
        let mut c = claims(&issuer, "sub-1", "a@a.test");
        c["groups"] = json!(["eng"]);
        c["scope"] = json!("inference admin");
        c["team"] = json!(team);
        sign(&c)
    };
    let (s, read) = g.key(Method::GET, &format!("/admin/v1/teams/{team}"), &scoped, None).await;
    assert_eq!(s, StatusCode::OK, "{read}");
    // No binding is stored: the role lives and dies with the token.
    let (_, bound) = g.key(Method::GET, &format!("/admin/v1/role_bindings?user_id={uid}"), MASTER, None).await;
    assert_eq!(bound["data"].as_array().unwrap().len(), 0);

    // Out of the group: membership from the provider ends. A membership added by hand stays.
    let outside = token(json!([]), "2", Some(&team));
    assert_eq!(g.chat(&outside, "gpt").await, StatusCode::FORBIDDEN);
    assert!(members(team.clone()).await.is_empty());
    assert_eq!(members(manual.clone()).await, vec![uid.clone()]);

    // Removing the binding ends what it gave, for the next token as for this one.
    let path = format!("/admin/v1/group_bindings/{}", id(&binding));
    assert_eq!(g.key(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    let again = token(json!(["eng"]), "3", Some(&team));
    assert_eq!(g.chat(&again, "gpt").await, StatusCode::FORBIDDEN);
    assert!(members(team.clone()).await.is_empty());

    // A binding for any provider applies; one for another provider does not.
    let any = json!({"group": "eng", "scope_type": "team", "scope_id": team, "team_member": true});
    g.make("/admin/v1/group_bindings", MASTER, any).await;
    assert_eq!(g.chat(&token(json!(["eng"]), "4", Some(&team)), "gpt").await, StatusCode::OK);
}

#[tokio::test]
async fn group_bindings_are_checked_on_the_way_in() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&jwt_config(&issuer, ""));
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let other_org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "B"})).await);
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "organization_id": org})).await);
    let post = |key: String, body: Value| {
        let g = &g;
        async move { g.key(Method::POST, "/admin/v1/group_bindings", &key, Some(body)).await.0 }
    };
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let m = || MASTER.to_string();
    assert_eq!(
        post(m(), json!({"group": "g", "scope_type": "team", "scope_id": team})).await,
        invalid,
        "nothing to grant"
    );
    assert_eq!(post(m(), json!({"group": "g", "role": "nope", "scope_type": "team", "scope_id": team})).await, invalid);
    assert_eq!(
        post(m(), json!({"group": "g", "team_member": true, "scope_type": "organization", "scope_id": org})).await,
        invalid
    );
    assert_eq!(
        post(m(), json!({"group": "", "role": "viewer", "scope_type": "team", "scope_id": team})).await,
        invalid
    );
    assert_eq!(
        post(m(), json!({"group": "g", "role": "viewer", "provider": "https://typo.example", "scope_type": "team", "scope_id": team})).await,
        invalid,
        "a provider this gateway has never heard of would silently never apply"
    );

    // An organization's admin may bind within it, and not elsewhere, and not at instance level.
    let (_, uid) = g.sign_up("admin@a.test", json!({"organization_id": org, "role": "owner"})).await;
    let admin_key = g.make("/admin/v1/keys", MASTER, json!({"user_id": uid, "scopes": ["admin"]})).await;
    let admin = admin_key["key"].as_str().unwrap().to_string();
    let good = json!({"group": "g", "role": "viewer", "scope_type": "team", "scope_id": team});
    assert_eq!(post(admin.clone(), good).await, StatusCode::CREATED);
    assert_eq!(
        post(
            admin.clone(),
            json!({"group": "g", "role": "viewer", "scope_type": "organization", "scope_id": other_org})
        )
        .await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(admin.clone(), json!({"group": "g", "role": "owner", "scope_type": "instance"})).await,
        StatusCode::FORBIDDEN
    );

    // Everyone sees only the bindings in their scope.
    assert_eq!(
        post(m(), json!({"group": "h", "role": "viewer", "scope_type": "organization", "scope_id": other_org})).await,
        StatusCode::CREATED
    );
    let (_, mine) = g.key(Method::GET, "/admin/v1/group_bindings", &admin, None).await;
    let groups: Vec<&str> =
        mine["data"].as_array().unwrap().iter().map(|b| b["group_name"].as_str().unwrap()).collect();
    assert_eq!(groups, ["g"]);
    let (_, all) = g.key(Method::GET, "/admin/v1/group_bindings", MASTER, None).await;
    assert_eq!(all["data"].as_array().unwrap().len(), 2);
    let hidden = all["data"].as_array().unwrap().iter().find(|b| b["group_name"] == "h").unwrap();
    let path = format!("/admin/v1/group_bindings/{}", id(hidden));
    assert_eq!(g.key(Method::DELETE, &path, &admin, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(g.key(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn config_files_can_assign_teams_from_groups_too() {
    let (issuer, _idp) = start_idp().await;
    let Some(db) = TestDb::new().await else {
        return;
    };
    let actor = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let team = db.store.create_team(&actor, None, "From config", vec![], json!({})).await.unwrap();
    let extra = format!("    identity:\n      team_mappings:\n        - {{group: eng, team_id: \"{}\"}}\n", team.id);
    let g = Gw::start(db, &jwt_config(&issuer, &extra), "").await;
    g.sign_up("a@a.test", json!({})).await;
    let mut c = claims(&issuer, "sub-1", "a@a.test");
    c["groups"] = json!(["eng"]);
    c["team"] = json!(team.id);
    assert_eq!(g.chat(&sign(&c), "gpt").await, StatusCode::OK);
}

#[tokio::test]
async fn tokens_can_name_teams_and_create_them() {
    let (issuer, _idp) = start_idp().await;
    let Some(db) = TestDb::new().await else {
        return;
    };
    let actor = lv_store::Actor { kind: "master_key", id: "t".into(), request_id: None, if_match: None };
    let org = db.store.create_org(&actor, "Org", vec![], json!({})).await.unwrap();
    let extra = format!(
        "    team_name_claim: team_name\n    auto_create_teams: true\n    team_organization_id: \"{}\"\n    organization_claim: org\n",
        org.id
    );
    let g = Gw::start(db, &jwt_config(&issuer, &extra), "").await;
    g.sign_up("a@a.test", json!({"organization_id": org.id})).await;
    let token = |team: Option<&str>, org_claim: Option<String>| {
        let mut c = claims(&issuer, "sub-1", "a@a.test");
        if let Some(t) = team {
            c["team_name"] = json!(t);
        }
        if let Some(o) = org_claim {
            c["org"] = json!(o);
        }
        sign(&c)
    };

    // A new name makes a team inside the configured organization, and its holder a member.
    assert_eq!(g.chat(&token(Some("Search"), None), "gpt").await, StatusCode::OK);
    let (_, teams) = g.key(Method::GET, &format!("/admin/v1/teams?organization_id={}", org.id), MASTER, None).await;
    assert_eq!(teams["data"].as_array().unwrap().len(), 1);
    assert_eq!(teams["data"][0]["name"], "Search");
    // The same name, however written, is the same team.
    assert_eq!(g.chat(&token(Some("SEARCH"), None), "gpt").await, StatusCode::OK);
    let (_, teams) = g.key(Method::GET, &format!("/admin/v1/teams?organization_id={}", org.id), MASTER, None).await;
    assert_eq!(teams["data"].as_array().unwrap().len(), 1);

    // An organization named outright: the holder must already belong to it.
    assert_eq!(g.chat(&token(None, Some(org.id.to_string())), "gpt").await, StatusCode::OK);
    let elsewhere = g.make("/admin/v1/organizations", MASTER, json!({"name": "Elsewhere"})).await;
    assert_eq!(g.chat(&token(None, Some(id(&elsewhere))), "gpt").await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_verified_token_can_act_as_a_key() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&jwt_config(&issuer, ""));
    let key = g.make("/admin/v1/keys", MASTER, json!({"models": ["claude"], "name": "for ci"})).await;
    let (s, mapping) = g
        .key(
            Method::POST,
            "/admin/v1/jwt_key_mappings",
            MASTER,
            Some(json!({"subject": "ci-runner", "key_id": id(&key)})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{mapping}");
    assert_eq!(mapping["issuer"].as_str(), Some(issuer.as_str()));

    // No such user is needed, or created: the token acts as the key, with the key's limits.
    let token = sign(&json!({"iss": issuer, "aud": "llmvega", "sub": "ci-runner", "exp": now() + 600, "jti": "a"}));
    assert_eq!(g.chat(&token, "claude").await, StatusCode::OK);
    assert_eq!(g.chat(&token, "gpt").await, StatusCode::FORBIDDEN);
    let (_, users) = g.key(Method::GET, "/admin/v1/users", MASTER, None).await;
    assert_eq!(users["data"].as_array().unwrap().len(), 0);

    // Only a verified token counts. Same subject, wrong signature or issuer: no.
    let forged = format!("{}x", &token[..token.len() - 1]);
    assert_eq!(g.chat(&forged, "claude").await, StatusCode::UNAUTHORIZED);
    let wrong =
        sign(&json!({"iss": "https://other.example", "aud": "llmvega", "sub": "ci-runner", "exp": now() + 600}));
    assert_eq!(g.chat(&wrong, "claude").await, StatusCode::UNAUTHORIZED);

    // The key's fate is the token's: blocking it stops the token at once.
    g.key(Method::POST, &format!("/admin/v1/keys/{}:block", id(&key)), MASTER, None).await;
    assert_eq!(g.chat(&token, "claude").await, StatusCode::UNAUTHORIZED);
    g.key(Method::POST, &format!("/admin/v1/keys/{}:unblock", id(&key)), MASTER, None).await;
    assert_eq!(g.chat(&token, "claude").await, StatusCode::OK);

    // One subject maps to one key, and only those who hold the key can map to it.
    let dup = g
        .key(
            Method::POST,
            "/admin/v1/jwt_key_mappings",
            MASTER,
            Some(json!({"subject": "ci-runner", "key_id": id(&key)})),
        )
        .await;
    assert_eq!(dup.0, StatusCode::CONFLICT);
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (_, outsider_id) = g.sign_up("o@a.test", json!({"organization_id": org, "role": "admin"})).await;
    let outsider = g.make("/admin/v1/keys", MASTER, json!({"user_id": outsider_id, "scopes": ["admin"]})).await;
    let outsider = outsider["key"].as_str().unwrap();
    let body = json!({"subject": "mine-now", "key_id": id(&key)});
    assert_eq!(g.key(Method::POST, "/admin/v1/jwt_key_mappings", outsider, Some(body)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        g.key(Method::GET, "/admin/v1/jwt_key_mappings", outsider, None).await.1["data"].as_array().unwrap().len(),
        0
    );
    let path = format!("/admin/v1/jwt_key_mappings/{}", id(&mapping));
    assert_eq!(g.key(Method::DELETE, &path, outsider, None).await.0, StatusCode::NOT_FOUND);

    // Another person's admin key cannot be borrowed this way: it would act as them.
    let (_, owner_id) = g.sign_up("owner@a.test", json!({"role": "owner"})).await;
    let their_admin_key = g.make("/admin/v1/keys", MASTER, json!({"user_id": owner_id, "scopes": ["admin"]})).await;
    let (_, instance_admin_id) = g.sign_up("second@a.test", json!({"role": "owner"})).await;
    let second = g.make("/admin/v1/keys", MASTER, json!({"user_id": instance_admin_id, "scopes": ["admin"]})).await;
    let body = json!({"subject": "borrow", "key_id": id(&their_admin_key)});
    let (s, v) = g.key(Method::POST, "/admin/v1/jwt_key_mappings", second["key"].as_str().unwrap(), Some(body)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // A deleted key takes its mapping with it, and removal works.
    assert_eq!(g.key(Method::DELETE, &path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    let fresh = sign(&json!({"iss": issuer, "aud": "llmvega", "sub": "ci-runner", "exp": now() + 600, "jti": "b"}));
    assert_eq!(g.chat(&fresh, "claude").await, StatusCode::UNAUTHORIZED, "an unmapped subject has no account");
}

// ---------------------------------------------------------------------------------------------
// Providers configured at runtime, and command-line sign-in
// ---------------------------------------------------------------------------------------------

/// Signs in through a provider added at runtime, returning the session cookie.
async fn runtime_sso(
    g: &Gw,
    idp: &Arc<Idp>,
    issuer: &str,
    provider: &str,
    email: &str,
    return_to: &str,
) -> (String, String) {
    let path = format!("/auth/sso/{provider}/start?return_to={return_to}");
    let resp = g.req(Method::GET, &path).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
    let location = reqwest::Url::parse(resp.headers()["location"].to_str().unwrap()).unwrap();
    let q: HashMap<String, String> = location.query_pairs().into_owned().collect();
    let flow =
        cookies_from(&resp).iter().find(|c| c.starts_with("lv_sso=")).unwrap().split(';').next().unwrap().to_string();
    *idp.id_claims.lock().unwrap() = id_claims(issuer, &q["nonce"], email);
    let done = g
        .req(Method::GET, &format!("/auth/sso/{provider}/callback?code=abc&state={}", q["state"]))
        .header("cookie", &flow)
        .send()
        .await
        .unwrap();
    assert_eq!(done.status(), StatusCode::SEE_OTHER);
    let target = done.headers()["location"].to_str().unwrap().to_string();
    (session_cookie(&done), target)
}

#[tokio::test]
async fn passwords_can_be_turned_off_once_single_sign_on_is_set_up() {
    let (issuer, idp) = start_idp().await;
    let g = gateway!("  disable_password_login: true");
    // With no provider yet the setting does nothing, so nobody is locked out.
    let (browser, uid) = g.sign_up("first@a.test", json!({})).await;
    assert!(g.login("first@a.test", PASSWORD).await.is_ok());
    let options: Value = g.req(Method::GET, "/auth/providers").send().await.unwrap().json().await.unwrap();
    assert_eq!(options["password"], true);

    let provider = json!({
        "id": "okta", "issuer": issuer, "client_id": CLIENT_ID, "client_secret": "runtime-secret",
        "redirect_uri": "https://gw.test/auth/sso/okta/callback",
        "identity": {"auto_provision": true, "allowed_email_domains": ["a.test"]},
    });
    let (s, made) = g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(provider)).await;
    assert_eq!(s, StatusCode::CREATED, "{made}");
    let options: Value = g.req(Method::GET, "/auth/providers").send().await.unwrap().json().await.unwrap();
    assert_eq!((options["password"].clone(), options["oidc"].clone()), (json!(false), json!(["okta"])));

    // Signing in, changing, resetting and choosing a password are all refused.
    let (s, body, _) = g.login("first@a.test", PASSWORD).await.err().unwrap();
    assert_eq!((s, body["code"].clone()), (StatusCode::FORBIDDEN, json!("password_login_disabled")), "{body}");
    let change = json!({"current_password": PASSWORD, "new_password": "a brand new secret value"});
    assert_eq!(g.browse(&browser, Method::POST, "/auth/password", Some(change)).await.0, StatusCode::FORBIDDEN);
    let reset = g.make(&format!("/admin/v1/users/{uid}/password_resets"), MASTER, json!({})).await;
    let redeem = json!({"token": reset["token"], "new_password": "a brand new secret value"});
    let s = g.req(Method::POST, "/auth/password/reset").json(&redeem).send().await.unwrap().status();
    assert_eq!(s, StatusCode::FORBIDDEN);
    let inv = g.make("/admin/v1/invitations", MASTER, json!({"email": "new@a.test"})).await;
    let accept = format!("/auth/invitations/{}/accept", inv["token"].as_str().unwrap());
    let s = g.req(Method::POST, &accept).json(&json!({"password": PASSWORD})).send().await.unwrap().status();
    assert_eq!(s, StatusCode::FORBIDDEN, "a new account cannot choose a password");

    // Someone invited signs in with the provider, then accepts for that account.
    let (cookie, _) = runtime_sso(&g, &idp, &issuer, "okta", "new@a.test", "/").await;
    let info: Value =
        g.req(Method::GET, "/auth/session").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    let sso = Browser { cookie, csrf: info["csrf_token"].as_str().unwrap().to_string() };
    assert_eq!(g.browse(&sso, Method::POST, &accept, Some(json!({}))).await.0, StatusCode::OK);

    // Without a provider, passwords work again.
    assert_eq!(g.key(Method::DELETE, "/admin/v1/sso_providers/okta", MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert!(g.login("first@a.test", PASSWORD).await.is_ok());
}

#[tokio::test]
async fn sign_on_providers_can_be_added_at_runtime() {
    let (issuer, idp) = start_idp().await;
    let g = gateway!("");
    let body = |id: &str| {
        json!({
            "id": id, "issuer": issuer, "client_id": CLIENT_ID, "client_secret": "runtime-secret",
            "redirect_uri": format!("https://gw.test/auth/sso/{id}/callback"),
            "identity": {"auto_provision": true, "allowed_email_domains": ["a.test"]},
        })
    };
    // Nothing yet.
    assert_eq!(g.req(Method::GET, "/auth/sso/okta/start").send().await.unwrap().status(), StatusCode::NOT_FOUND);

    let (s, made) = g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(body("okta"))).await;
    assert_eq!(s, StatusCode::CREATED, "{made}");
    assert!(!made.to_string().contains("runtime-secret"), "the secret is never returned");
    let providers: Value = g.req(Method::GET, "/auth/providers").send().await.unwrap().json().await.unwrap();
    assert_eq!(providers["oidc"], json!(["okta"]));

    // People can sign in straight away, with the identity settings it was given.
    let (cookie, _) = runtime_sso(&g, &idp, &issuer, "okta", "new@a.test", "/").await;
    let info: Value =
        g.req(Method::GET, "/auth/session").header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
    assert_eq!(info["user"]["email"], "new@a.test");
    assert_eq!(idp.last_token_form.lock().unwrap()["client_secret"], "runtime-secret");

    // The secret is unreadable in the database and absent from the audit log.
    let mut tx = g.db.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let stored: Vec<u8> =
        sqlx::query_scalar("SELECT client_secret FROM sso_providers").fetch_one(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(!stored.windows(14).any(|w| w == b"runtime-secret"));
    let (_, audit) = g.key(Method::GET, "/admin/v1/audit?object_type=sso_provider", MASTER, None).await;
    assert!(audit.to_string().contains("sso_providers.create") && !audit.to_string().contains("runtime-secret"));

    // Disabling or deleting takes effect at once.
    let path = "/admin/v1/sso_providers/okta";
    assert_eq!(g.key(Method::PATCH, path, MASTER, Some(json!({"enabled": false}))).await.0, StatusCode::OK);
    assert_eq!(g.req(Method::GET, "/auth/sso/okta/start").send().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(
        g.key(Method::PATCH, path, MASTER, Some(json!({"enabled": true, "client_secret": "rotated"}))).await.0,
        StatusCode::OK
    );
    runtime_sso(&g, &idp, &issuer, "okta", "new@a.test", "/").await;
    assert_eq!(idp.last_token_form.lock().unwrap()["client_secret"], "rotated");
    assert_eq!(g.key(Method::DELETE, path, MASTER, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(g.req(Method::GET, "/auth/sso/okta/start").send().await.unwrap().status(), StatusCode::NOT_FOUND);

    // Bad settings are refused.
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let mut plain = body("x");
    plain["issuer"] = json!("http://idp.example");
    assert_eq!(g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(plain)).await.0, invalid);
    let mut unknown = body("y");
    unknown["identity"] = json!({"auto_provisio": true});
    assert_eq!(g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(unknown)).await.0, invalid);
    assert_eq!(g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(body("../x"))).await.0, invalid);

    // Whoever controls a provider can sign in as anyone it vouches for: instance owners only.
    let org = id(&g.make("/admin/v1/organizations", MASTER, json!({"name": "A"})).await);
    let (_, org_owner) = g.sign_up("o@a.test", json!({"organization_id": org, "role": "owner"})).await;
    let key = g.make("/admin/v1/keys", MASTER, json!({"user_id": org_owner, "scopes": ["admin"]})).await;
    let key = key["key"].as_str().unwrap();
    assert_eq!(g.key(Method::POST, "/admin/v1/sso_providers", key, Some(body("z"))).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g.key(Method::GET, "/admin/v1/sso_providers", key, None).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn config_file_providers_keep_their_names() {
    let (issuer, _idp) = start_idp().await;
    let g = gateway!(&oidc_config(&issuer, ""));
    let body = json!({"id": "corp", "issuer": issuer, "client_id": "c", "client_secret": "s", "redirect_uri": "https://gw.test/cb"});
    assert_eq!(g.key(Method::POST, "/admin/v1/sso_providers", MASTER, Some(body)).await.0, StatusCode::CONFLICT);
}

fn form_value(html: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let at = html.find(&marker).unwrap_or_else(|| panic!("no {name} in {html}")) + marker.len();
    html[at..].split('"').next().unwrap().to_string()
}

#[tokio::test]
async fn command_line_tools_sign_in_through_a_browser() {
    let (issuer, idp) = start_idp().await;
    let identity = "      identity: {auto_provision: true}\n";
    let g = gateway!(
        &format!("{}  cli_login: {{key_lifetime_secs: 3600}}\n", oidc_config(&issuer, identity)),
        "public_url: \"https://gw.test\""
    );
    let team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "T", "models": ["gpt"]})).await);
    let other_team = id(&g.make("/admin/v1/teams", MASTER, json!({"name": "Not yours"})).await);
    let (_, uid) = g.sign_up("a@a.test", json!({"team_id": team})).await;

    // The tool starts, and is told where to send the person.
    let started: Value = g.req(Method::POST, "/auth/cli/start").send().await.unwrap().json().await.unwrap();
    let (device, code) =
        (started["device_code"].as_str().unwrap().to_string(), started["user_code"].as_str().unwrap().to_string());
    let page_url = started["verification_uri"].as_str().unwrap().to_string();
    assert!(page_url.starts_with("https://gw.test/auth/cli/verify?user_code="), "{page_url}");
    let path = page_url.trim_start_matches("https://gw.test").to_string();
    let poll = |device: String| {
        let g = &g;
        async move {
            let resp =
                g.req(Method::POST, "/auth/cli/token").json(&json!({"device_code": device})).send().await.unwrap();
            (resp.status(), resp.json::<Value>().await.unwrap())
        }
    };
    // Polling again within the 5 s interval is told to slow down; a loaded machine can take longer
    // than that between two polls, and then it is told, rightly, to keep waiting.
    let too_soon = |since: Instant| {
        let waited = since.elapsed();
        if waited < Duration::from_secs(4) {
            Some("slow_down")
        } else if waited > Duration::from_secs(6) {
            Some("authorization_pending")
        } else {
            None // too close to the interval to say which
        }
    };
    let mut polled = Instant::now();
    let (s, pending) = poll(device.clone()).await;
    assert_eq!((s, pending["code"].as_str()), (StatusCode::BAD_REQUEST, Some("authorization_pending")));
    let expected = too_soon(polled);
    polled = Instant::now();
    let answer = poll(device.clone()).await.1["code"].clone();
    if let Some(expected) = expected {
        assert_eq!(answer, expected);
    }
    assert_eq!(poll("lvd_wrong".into()).await.1["code"], "expired_token");

    // Not signed in: the page offers sign-in and comes back. Opening it changes nothing.
    let resp = g.req(Method::GET, &path).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp.headers()["content-security-policy"].to_str().unwrap().to_string();
    assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'none'"), "{csp}");
    assert_eq!(resp.headers()["x-frame-options"], "DENY");
    let html = resp.text().await.unwrap();
    assert!(html.contains("/auth/sso/corp/start?return_to="), "{html}");
    assert!(!html.contains("Approve"));

    // Signed in: it shows who and which code, and asks.
    let flow = begin_sso(&g, &path.replace('?', "%3F").replace('=', "%3D")).await;
    *idp.id_claims.lock().unwrap() = id_claims(&issuer, &flow.nonce, "a@a.test");
    let done = finish_sso(&g, &flow, &flow.state).await;
    assert_eq!(done.headers()["location"].to_str().unwrap(), path, "back to the page");
    let cookie = session_cookie(&done);
    let html = g.req(Method::GET, &path).header("cookie", &cookie).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("a@a.test") && html.contains(&code) && html.contains("Approve"), "{html}");
    assert!(html.contains(">T<"), "their team is offered: {html}");
    assert!(!html.contains("Not yours"));
    let csrf = form_value(&html, "csrf_token");

    let approve = |form: Vec<(&'static str, String)>, cookie: Option<String>| {
        let g = &g;
        async move {
            let mut r = g.req(Method::POST, "/auth/cli/approve").form(&form);
            if let Some(c) = cookie {
                r = r.header("cookie", c);
            }
            r.send().await.unwrap().status()
        }
    };
    let good =
        |team: &str| vec![("user_code", code.clone()), ("csrf_token", csrf.clone()), ("team_id", team.to_string())];

    // Refused: no session, no CSRF token, someone else's team, a wrong code.
    assert_eq!(approve(good(&team), None).await, StatusCode::UNAUTHORIZED);
    let no_csrf = vec![("user_code", code.clone()), ("csrf_token", "wrong".to_string())];
    assert_eq!(approve(no_csrf, Some(cookie.clone())).await, StatusCode::FORBIDDEN);
    assert_eq!(approve(good(&other_team), Some(cookie.clone())).await, StatusCode::UNPROCESSABLE_ENTITY);
    let wrong = vec![("user_code", "BBBB-BBBB".to_string()), ("csrf_token", csrf.clone())];
    assert_eq!(approve(wrong, Some(cookie.clone())).await, StatusCode::NOT_FOUND);
    let expected = too_soon(polled);
    let answer = poll(device.clone()).await.1["code"].clone();
    assert!(answer == "slow_down" || answer == "authorization_pending", "none of those approved it: {answer}");
    if let Some(expected) = expected {
        assert_eq!(answer, expected, "none of those approved it");
    }

    // Approved, and collected once.
    assert_eq!(approve(good(&team), Some(cookie.clone())).await, StatusCode::OK);
    let (s, got) = poll(device.clone()).await;
    assert_eq!(s, StatusCode::OK, "{got}");
    assert_eq!(got["user_id"].as_str(), Some(uid.as_str()));
    assert_eq!(got["team_id"].as_str(), Some(team.as_str()));
    assert_eq!(poll(device.clone()).await.1["code"], "expired_token", "only once");
    assert_eq!(approve(good(&team), Some(cookie.clone())).await, StatusCode::NOT_FOUND, "nor approved twice");

    // Codes tried all at once get no more tries than codes tried one at a time.
    let wrong = vec![("user_code", "BBBB-BBBB".to_string()), ("csrf_token", csrf.clone())];
    let tries = (0..40).map(|_| approve(wrong.clone(), Some(cookie.clone())));
    let answers = futures::future::join_all(tries).await;
    let tried = answers.iter().filter(|s| **s == StatusCode::NOT_FOUND).count();
    assert!(tried < 40, "nothing was refused");
    assert_eq!(answers.iter().filter(|s| **s == StatusCode::TOO_MANY_REQUESTS).count(), 40 - tried);
    let allowed: i32 =
        sqlx::query_scalar(&format!("SELECT failures FROM login_attempts WHERE key = 'cli-approve:{uid}'"))
            .fetch_one(g.db.pool())
            .await
            .unwrap();
    assert_eq!(tried as i32 + 2, allowed, "each counted, with the two wrong above; the correct one given back");
    sqlx::query("DELETE FROM login_attempts WHERE key LIKE 'cli-approve:%'").execute(g.db.pool()).await.unwrap();

    // The key has this person's team and limits, and a short life.
    let key = got["key"].as_str().unwrap();
    assert_eq!(g.chat(key, "gpt").await, StatusCode::OK);
    assert_eq!(g.chat(key, "claude").await, StatusCode::FORBIDDEN);
    let expires: chrono::DateTime<chrono::Utc> = got["expires_at"].as_str().unwrap().parse().unwrap();
    assert!(expires - chrono::Utc::now() <= chrono::Duration::hours(1));
    let (_, me) = g.key(Method::GET, "/admin/v1/me", key, None).await;
    assert_eq!(me["user"]["id"].as_str(), Some(uid.as_str()));

    // Approved with no team, the key reaches the management API but no model.
    let started: Value = g.req(Method::POST, "/auth/cli/start").send().await.unwrap().json().await.unwrap();
    let second = vec![
        ("user_code", started["user_code"].as_str().unwrap().to_string()),
        ("csrf_token", csrf.clone()),
        ("team_id", String::new()),
    ];
    assert_eq!(approve(second, Some(cookie.clone())).await, StatusCode::OK);
    let (s, got) = poll(started["device_code"].as_str().unwrap().to_string()).await;
    assert_eq!(s, StatusCode::OK, "{got}");
    assert_eq!(g.chat(got["key"].as_str().unwrap(), "gpt").await, StatusCode::FORBIDDEN);

    // Codes on the page are escaped, and a bad one gets no form.
    let resp =
        g.req(Method::GET, "/auth/cli/verify?user_code=%3Cscript%3E").header("cookie", &cookie).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(!resp.text().await.unwrap().contains("<script>"));

    // Starting over and over is limited per address.
    let mut limited = false;
    for _ in 0..80 {
        if g.req(Method::POST, "/auth/cli/start").send().await.unwrap().status() == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
    }
    assert!(limited, "starts are limited per address");
}
