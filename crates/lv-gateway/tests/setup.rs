//! A first run: an instance with a database and no master key gets its first owner through
//! `llmvega setup owner`, once, and is then administered by people who sign in.
//! Tests need a database and are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::AppState;
use lv_store::testing::TestDb;
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

const PEPPER: &str = "test-pepper-0123456789abcdef-0123456789";
const PASSWORD: &str = "a long enough passphrase 42";

async fn start(url: &str) -> (String, Arc<AppState>, tokio::sync::oneshot::Sender<()>) {
    let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
    let yaml = format!(
        r#"
server: {{public_url: "https://llmvega.example.test/"}}
auth: {{key_pepper: {PEPPER}, session: {{secure_cookie: false}}}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: gpt-4o, api_base: "http://127.0.0.1:9", api_key: k}}
"#,
        wal = wal.display()
    );
    // No master key: with a database, people's sign-ins and keys are enough.
    let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
    let state = AppState::from_config(&cfg).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(lv_gateway::serve_with_shutdown(listener, state.clone(), 4 << 20, Duration::from_secs(1), async {
        rx.await.ok();
    }));
    (base, state, tx)
}

#[tokio::test]
async fn the_first_owner_is_made_once_and_then_runs_the_instance_without_a_master_key() {
    let Some(db) = TestDb::new().await else {
        eprintln!("LV_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let (base, state, _stop) = start(&db.url).await;
    let http = reqwest::Client::new();

    // Nobody can administer it yet, which `llmvega serve` refuses to start with.
    assert!(!lv_gateway::setup::has_administrator(&state).await.unwrap());
    assert!(lv_gateway::setup::first_owner(&state, "not an address").await.unwrap_err().contains("not an email"));

    let (token, link, expires) = lv_gateway::setup::first_owner(&state, "owner@setup.test").await.unwrap();
    assert_eq!(link.as_deref(), Some(format!("https://llmvega.example.test/accept-invitation?token={token}").as_str()));
    assert!(expires > chrono::Utc::now() + chrono::Duration::days(6));

    let accepted = http
        .post(format!("{base}/auth/invitations/{token}/accept"))
        .json(&json!({"password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::CREATED, "{}", accepted.text().await.unwrap());
    assert!(lv_gateway::setup::has_administrator(&state).await.unwrap());

    // Never a second time: further people are invited by an owner.
    let again = lv_gateway::setup::first_owner(&state, "someone@setup.test").await.unwrap_err();
    assert!(again.contains("already has an owner"), "{again}");

    // The owner signs in and administers the whole instance.
    let signed_in = http
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": "owner@setup.test", "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert!(signed_in.status().is_success(), "{}", signed_in.status());
    let cookie = signed_in
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next().map(str::to_string))
        .collect::<Vec<_>>()
        .join("; ");
    let orgs = http.get(format!("{base}/admin/v1/organizations")).header("cookie", cookie).send().await.unwrap();
    assert_eq!(orgs.status(), StatusCode::OK);

    // And there is no master key to present.
    let models = http.get(format!("{base}/v1/models")).bearer_auth("sk-anything-at-all-1234567").send().await.unwrap();
    assert_eq!(models.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_first_owner_makes_a_signed_up_owner_once() {
    let Some(db) = TestDb::new().await else {
        eprintln!("LV_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let (base, state, _stop) = start(&db.url).await;
    let http = reqwest::Client::new();

    // A weak password is refused before anything is made.
    let weak = lv_gateway::setup::make_first_owner(&state, "owner@setup.test", "short").await.unwrap_err();
    assert!(weak.starts_with("auth.first_owner.password"), "{weak}");
    assert!(!lv_gateway::setup::has_administrator(&state).await.unwrap());

    assert!(lv_gateway::setup::make_first_owner(&state, " owner@setup.test ", PASSWORD).await.unwrap());
    assert!(lv_gateway::setup::has_administrator(&state).await.unwrap());
    // The next start leaves it alone, whatever the settings say now.
    assert!(!lv_gateway::setup::make_first_owner(&state, "someone@setup.test", PASSWORD).await.unwrap());

    let signed_in = http
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": "owner@setup.test", "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert!(signed_in.status().is_success(), "{}", signed_in.status());
    let nobody = http
        .post(format!("{base}/auth/login"))
        .json(&json!({"email": "someone@setup.test", "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    assert!(!nobody.status().is_success());
}

#[test]
fn a_database_config_needs_no_model_groups_and_checks_first_owner() {
    let base = |auth: &str, db: bool| {
        let db = if db { "database: {url: \"postgres://u@h/d\"}\n" } else { "" };
        format!("auth: {{key_pepper: {PEPPER}{auth}}}\n{db}")
    };
    let env = |_: &str| None;
    assert!(Config::from_yaml(&base("", true), &env).is_ok());
    let none = Config::from_yaml(&base("", false), &env).unwrap_err().to_string();
    assert!(none.contains("model_groups must define"), "{none}");
    // Empty email leaves it off, as `${env:LV_OWNER_EMAIL:-}` gives when unset.
    assert!(
        Config::from_yaml(&base(", first_owner: {email: \"\", password: \"\"}", true), &env)
            .unwrap()
            .first_owner()
            .is_none()
    );
    let bad =
        Config::from_yaml(&base(", first_owner: {email: nope, password: \"\"}", true), &env).unwrap_err().to_string();
    assert!(bad.contains("not an email address") && bad.contains("password is empty"), "{bad}");
}

#[test]
fn the_built_in_container_config_reads_the_environment() {
    let yaml =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/container/llmvega.yaml")).unwrap();
    let vars = |extra: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            let base = [
                ("LV_DATABASE_URL", "postgres://llmvega@postgres/llmvega"),
                ("LV_MASTER_KEY", "sk-0123456789abcdef0123456789abcdef"),
                ("LV_KEY_PEPPER", "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ("LV_SECRETS_KEY", "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"),
            ];
            base.iter().chain(extra).find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
        }
    };
    let plain = Config::from_yaml(&yaml, &vars(&[])).unwrap();
    assert!(plain.first_owner().is_none());
    assert!(plain.auth.session.secure_cookie);
    let home = Config::from_yaml(
        &yaml,
        &vars(&[
            ("LV_OWNER_EMAIL", "you@example.test"),
            ("LV_OWNER_PASSWORD", PASSWORD),
            ("LV_SECURE_COOKIE", "false"),
        ]),
    )
    .unwrap();
    assert_eq!(home.first_owner().unwrap().email, "you@example.test");
    assert!(!home.auth.session.secure_cookie);
    let wrong = Config::from_yaml(&yaml, &vars(&[("LV_SECURE_COOKIE", "nah")])).unwrap_err().to_string();
    assert!(wrong.contains("true or false"), "{wrong}");
}
