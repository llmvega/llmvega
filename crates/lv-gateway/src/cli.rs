//! Signing in from a command-line tool, modelled on the device flow (RFC 8628).
//!
//! The tool asks for a code, the person opens a page here, signs in, sees the code and approves it,
//! and the tool then collects a short-lived key. The person must compare the code themselves, or
//! someone could send them a link and collect a key for their account. A key is minted only when
//! collected, so its secret is never stored, and it can be collected once.

use std::sync::Arc;

use axum::{
    Extension, Form, Json,
    extract::{ConnectInfo, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{Duration, Utc};
use lv_store::{Actor, NewCliLogin, NewKeyRow, keys};
use rand::Rng;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::SocketAddr;
use uuid::Uuid;

use crate::{
    AppState,
    admin::Problem,
    session::{check_csrf_value, csrf_token, current, pepper, system},
};

const LIFETIME_SECS: i64 = 600;
const POLL_INTERVAL_SECS: i64 = 5;
const FREE_STARTS_PER_IP: i32 = 30;
const FREE_WRONG_CODES: i32 = 5;
/// No vowels or lookalikes, so codes cannot spell anything and are easy to read out (RFC 8628 §6.1).
const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";

fn device_hash(pepper: &[u8], code: &str) -> Vec<u8> {
    keys::hash(pepper, &format!("cli-device:{code}"))
}

fn new_user_code() -> String {
    let mut rng = rand::rng();
    let letter =
        |rng: &mut rand::rngs::ThreadRng| USER_CODE_ALPHABET[rng.random_range(0..USER_CODE_ALPHABET.len())] as char;
    let first: String = (0..4).map(|_| letter(&mut rng)).collect();
    let second: String = (0..4).map(|_| letter(&mut rng)).collect();
    format!("{first}-{second}")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A page that cannot run scripts or be framed: framing would let another site trick someone into
/// clicking Approve.
fn page(status: StatusCode, title: &str, content: String) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title}</title>\
         <style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:3rem auto;padding:0 1rem}}code{{font-size:1.5rem;letter-spacing:.1em}}button,select{{font:inherit;padding:.4rem .8rem}}</style></head>\
         <body><h1>{title}</h1>{content}</body></html>"
    );
    let mut response = (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct CliStarted {
    /// The tool's secret. Send it to `POST /auth/cli/token`.
    device_code: String,
    /// What the person compares on the page.
    user_code: String,
    verification_uri: String,
    expires_in: i64,
    /// Seconds to wait between polls.
    interval: i64,
}

pub(crate) async fn start(
    State(state): State<Arc<AppState>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let store = system(&state)?;
    let ip = crate::auth::request_ip(&state, connect.map(|c| c.0.0.ip()), &headers);
    // Unauthenticated, and each call adds a row.
    let throttle = ip.map(|ip| format!("cli-start:{ip}"));
    if let Some(key) = &throttle
        && !store.claim_attempt(key, FREE_STARTS_PER_IP).await?
    {
        return Err(Problem::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", "try again later"));
    }
    let bytes: [u8; 32] = rand::rng().random();
    let device_code = format!("lvd_{}", hex::encode(bytes));
    let user_code = new_user_code();
    store
        .create_cli_login(NewCliLogin {
            device_hash: device_hash(pepper(&state)?, &device_code),
            user_code: user_code.clone(),
            expires_at: Utc::now() + Duration::seconds(LIFETIME_SECS),
        })
        .await?;
    let base = state.public_url.as_deref().unwrap_or("").trim_end_matches('/');
    Ok(Json(CliStarted {
        device_code,
        verification_uri: format!("{base}/auth/cli/verify?user_code={user_code}"),
        user_code,
        expires_in: LIFETIME_SECS,
        interval: POLL_INTERVAL_SECS,
    })
    .into_response())
}

#[derive(Deserialize)]
pub(crate) struct VerifyQuery {
    user_code: Option<String>,
}

fn sign_in_links(state: &AppState, code: &str) -> String {
    let back = format!("/auth/cli/verify?user_code={code}");
    let links: Vec<String> = crate::sso::provider_ids(state)
        .iter()
        .map(|id| {
            let target = reqwest::Url::parse_with_params(
                &format!("http://x/auth/sso/{id}/start"),
                &[("return_to", back.as_str())],
            )
            .map(|u| format!("{}?{}", u.path(), u.query().unwrap_or_default()))
            .unwrap_or_default();
            format!("<li><a href=\"{}\">Sign in with {}</a></li>", escape(&target), escape(id))
        })
        .collect();
    if links.is_empty() {
        return "<p>No single sign-on provider is configured, so this tool cannot sign in here. Ask your administrator for an API key.</p>".into();
    }
    format!("<p>Sign in to continue.</p><ul>{}</ul>", links.join(""))
}

/// The page a person opens. It changes nothing: that takes the form it shows.
pub(crate) async fn verify(
    State(state): State<Arc<AppState>>,
    Query(q): Query<VerifyQuery>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let store = system(&state)?;
    let code = q.user_code.unwrap_or_default();
    let pending = store.pending_cli_login(&code).await?;
    if pending.is_none() {
        return Ok(page(
            StatusCode::NOT_FOUND,
            "Code not found",
            "<p>This code is wrong or has expired. Start again from your terminal.</p>".into(),
        ));
    }
    let Some((token, session)) = current(&state, &headers).await? else {
        return Ok(page(StatusCode::OK, "Sign in to your tool", sign_in_links(&state, &code)));
    };
    let user = store.get_user(session.user_id).await?;
    let teams = store.teams_of_user(user.id).await?;
    let mut options = String::from("<option value=\"\">No team (management API only)</option>");
    for team in &teams {
        options.push_str(&format!("<option value=\"{}\">{}</option>", team.id, escape(&team.name)));
    }
    let csrf = csrf_token(pepper(&state)?, &token);
    let content = format!(
        "<p>A command-line tool is asking to sign in as <strong>{email}</strong>.</p>\
         <p>Your terminal must show this code:</p><p><code>{shown}</code></p>\
         <p>If it does not, or you did not start this, close this page.</p>\
         <form method=\"post\" action=\"/auth/cli/approve\">\
         <input type=\"hidden\" name=\"user_code\" value=\"{shown}\"><input type=\"hidden\" name=\"csrf_token\" value=\"{csrf}\">\
         <p><label>Calls models as <select name=\"team_id\">{options}</select></label></p>\
         <p><button type=\"submit\">Approve</button></p></form>",
        email = escape(&user.email),
        shown = escape(&code),
    );
    Ok(page(StatusCode::OK, "Approve this sign-in?", content))
}

#[derive(Deserialize)]
pub(crate) struct ApproveForm {
    user_code: String,
    csrf_token: String,
    team_id: Option<String>,
}

pub(crate) async fn approve(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<ApproveForm>,
) -> Result<Response, Problem> {
    let store = system(&state)?;
    let Some((token, session)) = current(&state, &headers).await? else {
        return Err(Problem::new(StatusCode::UNAUTHORIZED, "unauthenticated", "not signed in"));
    };
    check_csrf_value(&state, &form.csrf_token, &token)?;
    let throttle = format!("cli-approve:{}", session.user_id);
    let team = match form.team_id.as_deref().filter(|t| !t.is_empty()) {
        Some(raw) => {
            let id: Uuid = raw.parse().map_err(|_| Problem::invalid("`team_id` is not an id"))?;
            let member = store.team_for_member(id, session.user_id).await?;
            if member.is_none() {
                return Err(Problem::invalid("you are not a member of that team"));
            }
            Some(id)
        }
        None => None,
    };
    // Counted before the code is tried, so codes tried all at once count like any others.
    if !store.claim_attempt(&throttle, FREE_WRONG_CODES).await? {
        return Err(Problem::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", "try again later"));
    }
    let actor = Actor { kind: "user", id: session.user_id.to_string(), request_id: None, if_match: None };
    match store.approve_cli_login(&actor, &form.user_code, session.user_id, team).await {
        Ok(()) => {
            store.release_attempt(&throttle, FREE_WRONG_CODES).await?;
            Ok(page(StatusCode::OK, "Signed in", "<p>You can close this page and return to your terminal.</p>".into()))
        }
        Err(lv_store::StoreError::NotFound) => {
            Ok(page(StatusCode::NOT_FOUND, "Code not found", "<p>This code is wrong or has expired.</p>".into()))
        }
        Err(e) => {
            store.release_attempt(&throttle, FREE_WRONG_CODES).await?;
            Err(e.into())
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TokenRequest {
    device_code: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct CliKey {
    /// Shown once; it cannot be retrieved again.
    key: String,
    key_id: Uuid,
    expires_at: chrono::DateTime<Utc>,
    user_id: Uuid,
    team_id: Option<Uuid>,
}

/// The tool's poll. Answers 400 with a code saying what to do next (RFC 8628 §3.5).
pub(crate) async fn token(
    State(state): State<Arc<AppState>>,
    Json(b): Json<TokenRequest>,
) -> Result<Response, Problem> {
    let (store, pep) = (system(&state)?, pepper(&state)?);
    let answer = |code, detail: &str| Problem::new(StatusCode::BAD_REQUEST, code, detail);
    let Some((login, claimed)) = store.poll_cli_login(&device_hash(pep, &b.device_code)).await? else {
        return Err(answer("expired_token", "this sign-in has expired or was already collected; start again"));
    };
    if !claimed {
        let too_soon = login.last_poll_at.is_some_and(|at| (Utc::now() - at).num_seconds() < POLL_INTERVAL_SECS);
        return Err(if too_soon {
            answer("slow_down", "polling too often")
        } else {
            answer("authorization_pending", "not approved yet")
        });
    }
    let user_id = login.user_id.ok_or_else(Problem::internal)?;
    let user = store.get_user(user_id).await?;
    if user.blocked {
        return Err(answer("access_denied", "this account is blocked"));
    }
    // Team membership may have ended since the approval a few minutes ago.
    let team = match login.team_id {
        Some(id) => match store.team_for_member(id, user_id).await? {
            Some((team, _)) => Some(team),
            None => return Err(answer("access_denied", "you are no longer a member of that team")),
        },
        None => None,
    };
    // Without a team there is nothing that says which models this person may use, so it cannot
    // call any: the same rule as a token that names no team.
    let scopes =
        if team.is_some() { vec!["inference".to_string(), "admin".to_string()] } else { vec!["admin".to_string()] };
    let secret = keys::generate();
    let expires_at = Utc::now() + Duration::seconds(state.cli_key_lifetime_secs);
    let actor = Actor { kind: "cli_login", id: user_id.to_string(), request_id: None, if_match: None };
    let key = store
        .create_key(
            &actor,
            NewKeyRow {
                key_hash: keys::hash(pep, &secret.plaintext),
                key_prefix: secret.display_prefix.clone(),
                key_last4: secret.last4.clone(),
                name: Some("Command-line sign-in".into()),
                user_id: Some(user_id),
                team_id: team.as_ref().map(|t| t.id),
                project_id: None,
                organization_id: team.as_ref().and_then(|t| t.organization_id),
                models: vec![],
                scopes,
                allowed_ips: vec![],
                enforced_params: vec![],
                allowed_cache_controls: None,
                store_bodies: None,
                aliases: json!({}),
                metadata: json!({"source": "cli_login"}),
                expires_at: Some(expires_at),
                rotation: None,
            },
        )
        .await?;
    Ok(Json(CliKey { key: secret.plaintext, key_id: key.id, expires_at, user_id, team_id: key.team_id })
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_codes_are_readable_and_varied() {
        let code = new_user_code();
        assert_eq!(code.len(), 9);
        assert!(code.chars().filter(|c| *c != '-').all(|c| USER_CODE_ALPHABET.contains(&(c as u8))));
        assert_ne!(new_user_code(), new_user_code());
    }

    #[test]
    fn pages_escape_what_they_show() {
        assert_eq!(escape("<a href=\"x\">'&"), "&lt;a href=&quot;x&quot;&gt;&#39;&amp;");
    }
}
