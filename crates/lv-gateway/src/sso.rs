//! Single sign-on with OpenID Connect: the authorization-code flow with PKCE.
//!
//! The values a callback must match (state, nonce, PKCE verifier, where to return) travel in a
//! short-lived signed cookie, so any instance can finish a flow another one started.

use std::sync::Arc;

use axum::{
    Extension,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use lv_config::OidcConfig;
use lv_store::keys;
use lv_types::{ErrorKind, LvError};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tokio::sync::OnceCell;

use crate::{
    AppState,
    admin::Problem,
    external::{Jwks, claim_list, discover, group_access, resolve_user, verify_jwt},
    session::{cookie_value, pepper, set_cookie, start_session},
};

const FLOW_COOKIE: &str = "lv_sso";
const FLOW_LIFETIME_SECS: i64 = 600;

pub(crate) struct OidcProvider {
    pub(crate) cfg: OidcConfig,
    discovery: OnceCell<Endpoints>,
    keys: Jwks,
}

impl OidcProvider {
    pub(crate) fn new(cfg: OidcConfig) -> Self {
        Self { cfg, discovery: OnceCell::new(), keys: Jwks::default() }
    }
}

struct Endpoints {
    authorization: String,
    token: String,
    jwks: String,
}

async fn endpoints<'a>(http: &reqwest::Client, p: &'a OidcProvider) -> Result<&'a Endpoints, Problem> {
    p.discovery
        .get_or_try_init(|| async {
            let doc = discover(http, &p.cfg.issuer).await?;
            let field = |name: &str| {
                doc.get(name).and_then(Value::as_str).map(String::from).ok_or_else(|| {
                    LvError::new(
                        ErrorKind::ServiceUnavailable,
                        format!("the provider's discovery document has no {name}"),
                    )
                })
            };
            Ok::<_, LvError>(Endpoints {
                authorization: field("authorization_endpoint")?,
                token: field("token_endpoint")?,
                jwks: field("jwks_uri")?,
            })
        })
        .await
        .map_err(|e| Problem::new(StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable", e.message))
}

#[derive(Serialize, Deserialize)]
struct Flow {
    provider: String,
    state: String,
    nonce: String,
    verifier: String,
    return_to: String,
    expires: i64,
}

fn sign(pepper: &[u8], payload: &str) -> String {
    hex::encode(keys::hash(pepper, &format!("sso-flow:{payload}")))
}

fn seal_flow(pepper: &[u8], flow: &Flow) -> Option<String> {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(flow).ok()?);
    let signature = sign(pepper, &payload);
    Some(format!("{payload}.{signature}"))
}

fn open_flow(pepper: &[u8], value: &str) -> Option<Flow> {
    let (payload, signature) = value.split_once('.')?;
    if !crate::auth::constant_time_eq(signature.as_bytes(), sign(pepper, payload).as_bytes()) {
        return None;
    }
    let flow: Flow = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (flow.expires > chrono::Utc::now().timestamp()).then_some(flow)
}

fn random() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Whether an identity token was issued to this client. Its audience has already been checked to
/// include our client id, but a token for several audiences may have been obtained by another of
/// them, so OpenID Connect has `azp` name the party it was issued to: it must be us when present,
/// and must be present when there is more than one audience.
fn issued_to_this_client(claims: &Value, client_id: &str) -> bool {
    let several_audiences = claims.get("aud").and_then(Value::as_array).is_some_and(|a| a.len() > 1);
    match claims.get("azp") {
        Some(azp) => azp.as_str() == Some(client_id),
        None => !several_audiences,
    }
}

/// Only a path on this site: anything else would make the sign-in page an open redirect.
fn safe_return_to(requested: Option<String>) -> String {
    requested
        .filter(|p| p.starts_with('/') && !p.starts_with("//") && !p.contains('\\') && !p.contains(['\r', '\n']))
        .unwrap_or_else(|| "/".to_string())
}

/// A provider from the config file, or one added at runtime.
fn provider(state: &AppState, id: &str) -> Result<Arc<OidcProvider>, Problem> {
    state
        .oidc
        .iter()
        .find(|o| o.cfg.id == id)
        .cloned()
        .or_else(|| state.runtime_oidc.read().unwrap().get(id).cloned())
        .ok_or_else(Problem::not_found)
}

/// Every provider someone can sign in with.
pub(crate) fn provider_ids(state: &AppState) -> Vec<String> {
    let mut ids: Vec<String> = state.oidc.iter().map(|o| o.cfg.id.clone()).collect();
    ids.extend(state.runtime_oidc.read().unwrap().keys().cloned());
    ids.sort();
    ids
}

#[derive(Deserialize)]
pub(crate) struct StartQuery {
    return_to: Option<String>,
}

pub(crate) async fn start(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<StartQuery>,
) -> Result<Response, Problem> {
    let p = provider(&state, &id)?;
    let ends = endpoints(&state.http, &p).await?;
    let flow = Flow {
        provider: id,
        state: random(),
        nonce: random(),
        verifier: random(),
        return_to: safe_return_to(q.return_to),
        expires: chrono::Utc::now().timestamp() + FLOW_LIFETIME_SECS,
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(flow.verifier.as_bytes()));
    let scope = p.cfg.scopes.join(" ");
    let params = [
        ("response_type", "code"),
        ("client_id", p.cfg.client_id.as_str()),
        ("redirect_uri", p.cfg.redirect_uri.as_str()),
        ("scope", scope.as_str()),
        ("state", flow.state.as_str()),
        ("nonce", flow.nonce.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    let url = reqwest::Url::parse_with_params(&ends.authorization, &params)
        .map_err(|e| Problem::new(StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable", e.to_string()))?;
    let sealed = seal_flow(pepper(&state)?, &flow).ok_or_else(Problem::internal)?;
    let mut resp = StatusCode::SEE_OTHER.into_response();
    resp.headers_mut().insert(header::LOCATION, url.as_str().parse().map_err(|_| Problem::internal())?);
    // Lax: the provider's redirect back is a top-level navigation, which still carries it.
    resp.headers_mut().append(header::SET_COOKIE, set_cookie(&state, FLOW_COOKIE, &sealed, FLOW_LIFETIME_SECS, "Lax"));
    Ok(resp)
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn sso_failed(detail: impl Into<String>) -> Problem {
    Problem::new(StatusCode::BAD_REQUEST, "sso_failed", detail)
}

pub(crate) async fn callback(
    State(state): State<Arc<AppState>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
    Query(q): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let p = provider(&state, &id)?;
    let pep = pepper(&state)?;
    let flow = cookie_value(&headers, FLOW_COOKIE)
        .and_then(|v| open_flow(pep, &v))
        .filter(|f| f.provider == id)
        .ok_or_else(|| sso_failed("this sign-in has expired or was not started here"))?;
    // Ties the response to the browser that started the flow, stopping login CSRF.
    let state_ok =
        q.state.as_deref().is_some_and(|s| crate::auth::constant_time_eq(s.as_bytes(), flow.state.as_bytes()));
    if !state_ok {
        return Err(sso_failed("the sign-in response does not match this browser"));
    }
    if let Some(error) = q.error {
        return Err(sso_failed(format!("the provider refused the sign-in: {error}")));
    }
    let code = q.code.ok_or_else(|| sso_failed("the provider sent no authorization code"))?;
    let ends = endpoints(&state.http, &p).await?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", p.cfg.redirect_uri.as_str()),
        ("client_id", p.cfg.client_id.as_str()),
        ("client_secret", p.cfg.client_secret.as_str()),
        ("code_verifier", flow.verifier.as_str()),
    ];
    let unavailable = |e: String| {
        tracing::warn!(error = %e, provider = %p.cfg.id, "token exchange failed");
        Problem::new(
            StatusCode::BAD_GATEWAY,
            "provider_unavailable",
            "the identity provider did not complete the sign-in",
        )
    };
    let resp = state.http.post(&ends.token).form(&form).send().await.map_err(|e| unavailable(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(unavailable(format!("status {}", resp.status())));
    }
    let tokens: Value = resp.json().await.map_err(|e| unavailable(e.to_string()))?;
    let id_token = tokens.get("id_token").and_then(Value::as_str).ok_or_else(|| unavailable("no id_token".into()))?;
    let claims = verify_jwt(&state.http, &p.keys, &ends.jwks, id_token, &p.cfg.issuer, &p.cfg.client_id)
        .await
        .map_err(|e| sso_failed(e.message))?;
    let nonce_ok = claims
        .get("nonce")
        .and_then(Value::as_str)
        .is_some_and(|n| crate::auth::constant_time_eq(n.as_bytes(), flow.nonce.as_bytes()));
    if !nonce_ok {
        return Err(sso_failed("the identity token does not belong to this sign-in"));
    }
    if !issued_to_this_client(&claims, &p.cfg.client_id) {
        return Err(sso_failed("the identity token was issued to another application"));
    }
    let subject =
        claims.get("sub").and_then(Value::as_str).ok_or_else(|| sso_failed("the identity token has no subject"))?;
    let user = resolve_user(&state, &p.cfg.issuer, subject, &claims, &p.cfg.identity)
        .await
        .map_err(|e| Problem::new(StatusCode::FORBIDDEN, "no_account", e.message))?;
    let groups = claim_list(&claims, &p.cfg.identity.groups_claim);
    let grants = group_access(&state, &p.cfg.issuer, &p.cfg.identity, user.id, &groups, None)
        .await
        .map_err(|e| Problem::new(StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable", e.message))?;
    let ip = crate::auth::request_ip(&state, connect.map(|c| c.0.0.ip()), &headers).map(|i| i.to_string());
    let (cookie, _csrf) = start_session(&state, user.id, &p.cfg.issuer, &grants, &headers, ip).await?;
    let mut out = StatusCode::SEE_OTHER.into_response();
    out.headers_mut().insert(header::LOCATION, flow.return_to.parse().map_err(|_| Problem::internal())?);
    out.headers_mut().append(header::SET_COOKIE, cookie);
    out.headers_mut().append(header::SET_COOKIE, set_cookie(&state, FLOW_COOKIE, "", 0, "Lax"));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_paths_stay_on_this_site() {
        let check = |p: &str| safe_return_to(Some(p.to_string()));
        assert_eq!(check("/dashboard?x=1"), "/dashboard?x=1");
        for bad in ["https://evil.test", "//evil.test", "/\\evil.test", "evil", "/a\r\nSet-Cookie: x=1"] {
            assert_eq!(check(bad), "/", "{bad:?}");
        }
        assert_eq!(safe_return_to(None), "/");
    }

    #[test]
    fn identity_tokens_must_have_been_issued_to_this_client() {
        let ok = |claims: Value| issued_to_this_client(&claims, "llmvega");
        assert!(ok(serde_json::json!({"aud": "llmvega"})));
        assert!(ok(serde_json::json!({"aud": ["llmvega"]})));
        assert!(ok(serde_json::json!({"aud": ["llmvega", "other"], "azp": "llmvega"})));
        assert!(ok(serde_json::json!({"aud": "llmvega", "azp": "llmvega"})));
        assert!(!ok(serde_json::json!({"aud": ["llmvega", "other"]})), "several audiences and no azp");
        assert!(!ok(serde_json::json!({"aud": ["llmvega", "other"], "azp": "other"})), "issued to the other one");
        assert!(!ok(serde_json::json!({"aud": "llmvega", "azp": "other"})), "azp names someone else");
        assert!(!ok(serde_json::json!({"aud": "llmvega", "azp": 7})), "azp that is not text");
    }

    #[test]
    fn flow_cookies_cannot_be_forged_or_reused_late() {
        let flow = |expires| Flow {
            provider: "p".into(),
            state: "s".into(),
            nonce: "n".into(),
            verifier: "v".into(),
            return_to: "/".into(),
            expires,
        };
        let later = chrono::Utc::now().timestamp() + 60;
        let sealed = seal_flow(b"pepper", &flow(later)).unwrap();
        assert_eq!(open_flow(b"pepper", &sealed).unwrap().state, "s");
        assert!(open_flow(b"other", &sealed).is_none(), "another key");
        let (payload, signature) = sealed.split_once('.').unwrap();
        let forged = format!("{}x.{signature}", payload);
        assert!(open_flow(b"pepper", &forged).is_none(), "changed content");
        let late = seal_flow(b"pepper", &flow(chrono::Utc::now().timestamp() - 1)).unwrap();
        assert!(open_flow(b"pepper", &late).is_none(), "expired");
    }
}
