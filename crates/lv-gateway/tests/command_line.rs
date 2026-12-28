//! The management commands against a running gateway: made from the OpenAPI document, they create,
//! list, page and fetch as the API does, report its errors, and sign in through the browser flow.
//! Tests need a database and are skipped when `LV_TEST_DATABASE_URL` is unset.

use std::{sync::Arc, time::Duration};

use lv_config::Config;
use lv_gateway::{
    AppState,
    command_line::{self, Answer, Target},
};
use lv_store::testing::TestDb;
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
    spec: Value,
    _state: Arc<AppState>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Gw {
    async fn start(url: &str) -> Self {
        let wal = std::env::temp_dir().join(format!("lv-wal-{}", Uuid::new_v4().simple()));
        let yaml = format!(
            r#"
auth: {{master_key: {MASTER}, key_pepper: {PEPPER}, key_cache_ttl_secs: 300}}
database: {{url: "{url}", max_connections: 5}}
usage: {{flush_ms: 10, wal_dir: "{wal}"}}
model_groups:
  - name: gpt
    deployments:
      - {{provider: openai, model: gpt-4o, api_base: "http://127.0.0.1:9", api_key: k}}
"#,
            wal = wal.display()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        let state = AppState::from_config(&cfg).await.unwrap();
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
        let spec = serde_json::to_value(lv_gateway::openapi()).unwrap();
        Self { base, spec, _state: state, _shutdown: tx }
    }

    fn target(&self, key: Option<&str>) -> Target {
        Target { url: self.base.clone(), key: key.map(str::to_string) }
    }

    async fn run_as(&self, key: Option<&str>, args: &[&str]) -> Result<Answer, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        command_line::run(&self.spec, &args, self.target(key)).await
    }

    async fn json(&self, args: &[&str]) -> Value {
        match self.run_as(Some(MASTER), args).await {
            Ok(Answer::Json(v)) => v,
            other => panic!("{args:?}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn resources_are_made_listed_and_fetched_from_the_command_line() {
    let db = database!();
    let g = Gw::start(&db.url).await;

    let team = g.json(&["teams", "create", "--name", "Platform", "--models", "gpt"]).await;
    let team_id = team["id"].as_str().unwrap().to_string();
    assert_eq!(team["models"], json!(["gpt"]));

    // `get` may be left out, and a body field called `key` is not taken for the gateway's key.
    assert_eq!(g.json(&["teams", &team_id]).await["name"], "Platform");
    for i in 0..3 {
        let made = g.json(&["keys", "create", "--name", &format!("ci-{i}"), "--team-id", &team_id]).await;
        assert!(made["key"].as_str().unwrap().starts_with("sk-"), "{made}");
    }

    // One page, then every page.
    let page = g.json(&["keys", "list", "--team-id", &team_id, "--limit", "2"]).await;
    assert_eq!((page["data"].as_array().unwrap().len(), &page["has_more"]), (2, &json!(true)));
    let all = g.json(&["keys", "list", "--team-id", &team_id, "--limit", "2", "--all"]).await;
    let names: Vec<&str> = all.as_array().unwrap().iter().map(|k| k["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 3, "{names:?}");

    // A change with the whole body given as JSON, and an option replacing one of its fields.
    let changed = g
        .json(&["teams", "update", &team_id, "--data", r#"{"name": "Ignored", "models": ["gpt"]}"#, "--name", "Core"])
        .await;
    assert_eq!(changed["name"], "Core");

    // The gateway's errors come back as they were given.
    let missing = Uuid::new_v4().to_string();
    let err = g.run_as(Some(MASTER), &["teams", "get", &missing]).await.unwrap_err();
    assert!(err.starts_with("404"), "{err}");
    let err = g.run_as(None, &["teams", "list"]).await.unwrap_err();
    assert!(err.starts_with("401") && err.contains("llmvega login"), "{err}");
    let err = g.run_as(Some(MASTER), &["teams", "create", "--nmae", "x"]).await.unwrap_err();
    assert!(err.contains("no option --nmae"), "{err}");

    // A delete answers with nothing.
    let doomed = g.json(&["keys", "create", "--name", "doomed"]).await;
    let doomed_id = doomed["id"].as_str().unwrap();
    assert!(matches!(g.run_as(Some(MASTER), &["keys", "delete", doomed_id]).await, Ok(Answer::Nothing)));

    // Help describes the route and the options without calling anything.
    let Ok(Answer::Help(text)) = g.run_as(None, &["teams", "members", "add", "--help"]).await else { panic!() };
    assert!(text.contains("POST /admin/v1/teams/{id}/members") && text.contains("--user-id"), "{text}");
}

#[tokio::test]
async fn login_signs_in_through_the_browser_and_logout_deletes_the_key() {
    let db = database!();
    let g = Gw::start(&db.url).await;
    let team = g.json(&["teams", "create", "--name", "T", "--models", "gpt"]).await;
    let team_id = team["id"].as_str().unwrap().to_string();
    let invitation = g
        .json(&[
            "invitations",
            "create",
            "--email",
            "a@a.test",
            "--team-id",
            &team_id,
            "--role",
            "viewer",
            "--send-email",
            "false",
        ])
        .await;

    // The person accepts the invitation in their browser and so has a session there.
    let browser = reqwest::Client::new();
    let accepted = browser
        .post(format!("{}/auth/invitations/{}/accept", g.base, invitation["token"].as_str().unwrap()))
        .json(&json!({"password": "a long enough password 1", "name": "A"}))
        .send()
        .await
        .unwrap();
    assert!(accepted.status().is_success(), "{}", accepted.status());
    let cookie = accepted
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|c| c.to_str().unwrap())
        .find(|c| c.starts_with("lv_session=") && !c.starts_with("lv_session=;"))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // The command shows a page and a code; the person opens it, sees the code and approves.
    let (tx, rx) = tokio::sync::oneshot::channel::<(String, String)>();
    let tx = std::sync::Mutex::new(Some(tx));
    let show = move |page: &str, code: &str| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send((page.to_string(), code.to_string()));
        }
    };
    let base = g.base.clone();
    let signing_in = tokio::spawn(async move { command_line::login(&base, &show).await });
    let (page, code) = rx.await.unwrap();
    assert!(page.starts_with(&format!("{}/auth/cli/verify?user_code=", g.base)), "{page}");
    let html = browser.get(&page).header("cookie", &cookie).send().await.unwrap().text().await.unwrap();
    assert!(html.contains(&code), "{html}");
    let marker = "name=\"csrf_token\" value=\"";
    let csrf = html[html.find(marker).unwrap() + marker.len()..].split('"').next().unwrap().to_string();
    let approved = browser
        .post(format!("{}/auth/cli/approve", g.base))
        .header("cookie", &cookie)
        .form(&[("user_code", code.as_str()), ("csrf_token", csrf.as_str()), ("team_id", team_id.as_str())])
        .send()
        .await
        .unwrap();
    assert!(approved.status().is_success(), "{}", approved.status());
    let creds = tokio::time::timeout(Duration::from_secs(30), signing_in).await.unwrap().unwrap().unwrap();
    assert_eq!(creds.url, g.base);
    assert!(creds.key_id.is_some() && creds.expires_at.is_some());

    // The key it kept works for the commands, as that person.
    let dir = std::env::temp_dir().join(format!("lv-login-{}", Uuid::new_v4().simple()));
    let path = dir.join("credentials.json");
    command_line::save_credentials(&path, &creds).unwrap();
    let kept = command_line::load_credentials(&path).unwrap();
    let seen = match g.run_as(Some(&kept.key), &["teams", "get", &team_id]).await {
        Ok(Answer::Json(v)) => v,
        other => panic!("a member reads their team: {other:?}"),
    };
    assert_eq!(seen["name"], "T");

    // Signing out deletes the key itself, not only the file.
    assert!(command_line::logout(&path).await.unwrap());
    assert!(!path.exists());
    let err = g.run_as(Some(&kept.key), &["teams", "get", &team_id]).await.unwrap_err();
    assert!(err.starts_with("401"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}
