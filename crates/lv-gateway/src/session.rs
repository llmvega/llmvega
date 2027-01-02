//! Dashboard sign-in: passwords, sessions, invitations and resets, under `/auth`.
//!
//! The cookie holds a random token; only its HMAC is stored. Sessions authenticate the management
//! API only, never model calls, and any state-changing request also needs the CSRF token, which a
//! third-party page cannot read. Passwords are hashed with Argon2id.

use std::sync::{Arc, LazyLock};

use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use lv_store::{Actor, MappedGrant, Session, Store, StoreError, keys};
use rand::Rng;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::SocketAddr;

use crate::{AppState, admin::Problem, cli, sso};

pub(crate) const COOKIE: &str = "lv_session";
const FREE_FAILURES_PER_EMAIL: i32 = 5;
const FREE_FAILURES_PER_IP: i32 = 50;
const RESET_LIFETIME_SECS: i64 = 3600;
const FREE_FORGOTTEN_PER_EMAIL: i32 = 3;
const FREE_FORGOTTEN_PER_IP: i32 = 20;

/// Verified when there is no such user, so a response time does not reveal which emails exist.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| hash_now("not a real password"));

const COMMON_PASSWORDS: [&str; 12] = [
    "password1234",
    "123456789012",
    "qwertyuiop12",
    "administrator",
    "letmeinletmein",
    "passwordpassword",
    "welcome12345",
    "changeme1234",
    "iloveyou1234",
    "adminadmin12",
    "qwerty123456",
    "1234567890123",
];

fn hash_now(password: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).unwrap_or_default()
}

/// Hashing is slow on purpose, so it runs off the async threads, a few at a time.
pub(crate) async fn hash_password(state: &AppState, password: String) -> Result<String, Problem> {
    let _permit = state.hash_gate.acquire().await.map_err(|_| Problem::internal())?;
    tokio::task::spawn_blocking(move || hash_now(&password)).await.map_err(|_| Problem::internal())
}

async fn verify_password(state: &AppState, password: String, hash: String) -> Result<bool, Problem> {
    let _permit = state.hash_gate.acquire().await.map_err(|_| Problem::internal())?;
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
    })
    .await
    .map_err(|_| Problem::internal())
}

/// Length and blocklist rather than composition rules, which push people toward predictable patterns.
pub(crate) fn check_password_policy(password: &str, email: &str) -> Result<(), Problem> {
    let chars = password.chars().count();
    if !(12..=256).contains(&chars) {
        return Err(Problem::invalid("a password must be 12 to 256 characters"));
    }
    let lower = password.to_lowercase();
    if COMMON_PASSWORDS.contains(&lower.as_str()) {
        return Err(Problem::invalid("this password is too common"));
    }
    if password.chars().collect::<std::collections::HashSet<_>>().len() < 5 {
        return Err(Problem::invalid("this password is too repetitive"));
    }
    let local = email.split('@').next().unwrap_or_default().to_lowercase();
    if local.len() >= 4 && lower.contains(&local) {
        return Err(Problem::invalid("a password must not contain your email address"));
    }
    Ok(())
}

fn random_token(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::rng().random();
    format!("{prefix}{}", hex::encode(bytes))
}

pub(crate) fn pepper(state: &AppState) -> Result<&[u8], Problem> {
    state.key_pepper.as_deref().ok_or_else(no_store)
}

fn no_store() -> Problem {
    Problem::new(StatusCode::NOT_IMPLEMENTED, "no_database", "sign-in needs a database (configure `database`)")
}

pub(crate) fn system(state: &AppState) -> Result<&Store, Problem> {
    state.store.as_ref().ok_or_else(no_store)
}

pub(crate) fn session_hash(pepper: &[u8], token: &str) -> Vec<u8> {
    keys::hash(pepper, &format!("session:{token}"))
}

pub(crate) fn csrf_token(pepper: &[u8], token: &str) -> String {
    hex::encode(keys::hash(pepper, &format!("csrf:{token}")))
}

pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

pub(crate) fn set_cookie(state: &AppState, name: &str, value: &str, max_age: i64, same_site: &str) -> HeaderValue {
    let secure = if state.session.secure_cookie { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{name}={value}; Path=/; HttpOnly; SameSite={same_site}; Max-Age={max_age}{secure}"))
        .unwrap_or_else(|_| HeaderValue::from_static(""))
}

pub(crate) fn limits(state: &AppState) -> lv_store::SessionLimits {
    lv_store::SessionLimits { idle_secs: state.session.idle_secs, absolute_secs: state.session.absolute_secs }
}

/// Starts a session, returning the cookie to set and the CSRF token to hand the page.
pub(crate) async fn start_session(
    state: &AppState,
    user: uuid::Uuid,
    provider: &str,
    grants: &[MappedGrant],
    headers: &HeaderMap,
    ip: Option<String>,
) -> Result<(HeaderValue, String), Problem> {
    let (store, pepper) = (system(state)?, pepper(state)?);
    let token = random_token("lvs_");
    let actor = Actor { kind: "user", id: user.to_string(), request_id: None, if_match: None };
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).map(|v| v.chars().take(300).collect());
    store
        .create_session(&actor, &session_hash(pepper, &token), user, provider, grants, ip, agent, limits(state))
        .await?;
    Ok((set_cookie(state, COOKIE, &token, state.session.absolute_secs, "Lax"), csrf_token(pepper, &token)))
}

/// The session a request's cookie names, if it is live and its user is not blocked.
pub(crate) async fn current(state: &AppState, headers: &HeaderMap) -> Result<Option<(String, Session)>, Problem> {
    let Some(token) = cookie_value(headers, COOKIE) else {
        return Ok(None);
    };
    let (store, pepper) = (system(state)?, pepper(state)?);
    let found = store.use_session(&session_hash(pepper, &token), limits(state)).await?;
    Ok(found.filter(|s| !s.user_blocked).map(|s| (token, s)))
}

/// A signed-in request that changes something must prove it came from our own page.
pub(crate) fn check_csrf(state: &AppState, headers: &HeaderMap, token: &str) -> Result<(), Problem> {
    let sent = headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).unwrap_or_default();
    check_csrf_value(state, sent, token)
}

/// The same check, for a plain form, which cannot set a header.
pub(crate) fn check_csrf_value(state: &AppState, sent: &str, token: &str) -> Result<(), Problem> {
    let expected = csrf_token(pepper(state)?, token);
    if crate::auth::constant_time_eq(sent.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(Problem::new(StatusCode::FORBIDDEN, "csrf_failed", "missing or wrong `x-csrf-token`"))
    }
}

fn client_ip(state: &AppState, req_ip: Option<SocketAddr>, headers: &HeaderMap) -> Option<std::net::IpAddr> {
    crate::auth::request_ip(state, req_ip.map(|a| a.ip()), headers)
}

pub(crate) fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/auth/providers", get(providers))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/auth/session", get(session_info))
        .route("/auth/password", post(change_password))
        .route("/auth/password/reset", post(reset_password))
        .route("/auth/password/forgot", post(forgot_password))
        .route("/auth/cli/start", post(cli::start))
        .route("/auth/cli/verify", get(cli::verify))
        .route("/auth/cli/approve", post(cli::approve))
        .route("/auth/cli/token", post(cli::token))
        .route("/auth/invitations/{token}", get(invitation_info))
        .route("/auth/invitations/{token}/accept", post(accept_invitation))
        .route("/auth/sso/{id}/start", get(sso::start))
        .route("/auth/sso/{id}/callback", get(sso::callback))
        .route_layer(middleware::from_fn_with_state(state, ip_gate))
        .route_layer(middleware::from_fn(crate::admin::problems_only))
}

/// The instance-wide address allow-list covers sign-in as well.
async fn ip_gate(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    if crate::auth::ip_allowed(&state.allowed_ips, crate::auth::request_ip(&state, peer, req.headers())) {
        next.run(req).await
    } else {
        Problem::new(StatusCode::FORBIDDEN, "permission_denied", "requests from this address are not allowed")
            .into_response()
    }
}

/// How people can sign in here.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SignInOptions {
    /// With an email and a password.
    pub(crate) password: bool,
    /// The ids of the single sign-on providers, each started at `/auth/sso/{id}/start`.
    pub(crate) oidc: Vec<String>,
    /// Whether a forgotten password can be reset by mail.
    pub(crate) forgot_password: bool,
    /// The dashboard's name, logo and colour, when they have been changed.
    pub(crate) branding: crate::admin::branding::Branding,
}

/// Whether passwords are out of use: turned off, with a sign-on provider to use instead.
pub(crate) fn passwords_off(state: &AppState) -> bool {
    state.disable_password_login && !sso::provider_ids(state).is_empty()
}

fn sso_only() -> Problem {
    Problem::new(
        StatusCode::FORBIDDEN,
        "password_login_disabled",
        "sign in with single sign-on; passwords are turned off",
    )
}

fn refuse_passwords(state: &AppState) -> Result<(), Problem> {
    if passwords_off(state) { Err(sso_only()) } else { Ok(()) }
}

async fn providers(State(state): State<Arc<AppState>>) -> Response {
    let off = passwords_off(&state);
    Json(SignInOptions {
        password: state.store.is_some() && !off,
        oidc: sso::provider_ids(&state),
        forgot_password: state.mailer.is_some() && !off,
        branding: crate::admin::branding::current(&state).await,
    })
    .into_response()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoginBody {
    pub(crate) email: String,
    pub(crate) password: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SignedIn {
    pub(crate) user: lv_store::User,
    /// Send this as `x-csrf-token` on every request that changes something.
    pub(crate) csrf_token: String,
}

fn with_cookie(mut resp: Response, cookie: HeaderValue) -> Response {
    resp.headers_mut().append(header::SET_COOKIE, cookie);
    resp
}

async fn login(
    State(state): State<Arc<AppState>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(b): Json<LoginBody>,
) -> Result<Response, Problem> {
    let store = system(&state)?;
    refuse_passwords(&state)?;
    let ip = client_ip(&state, connect.map(|c| c.0.0), &headers);
    let email = b.email.trim().to_lowercase();
    let email_key = format!("email:{email}");
    let ip_key = ip.map(|ip| format!("ip:{ip}"));
    let mut throttle_keys = vec![email_key.clone()];
    throttle_keys.extend(ip_key.clone());
    let mut claims: Vec<(&str, i32)> = ip_key.iter().map(|k| (k.as_str(), FREE_FAILURES_PER_IP)).collect();
    claims.push((&email_key, FREE_FAILURES_PER_EMAIL));
    // Counted before the password is looked at, so guesses made all at once count like any others.
    if !store.claim_attempts(&claims).await? {
        let until = store.login_locked_until(&throttle_keys).await?;
        let wait = until.map_or(1, |until| (until - chrono::Utc::now()).num_seconds().max(1));
        let mut resp = Problem::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many failed sign-ins; try again later",
        )
        .into_response();
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return Ok(resp);
    }
    let found = store.credentials(&email).await?;
    let hash = found.as_ref().and_then(|(_, h)| h.clone()).unwrap_or_else(|| DUMMY_HASH.clone());
    let password_ok = verify_password(&state, b.password, hash).await?;
    // An account with no password, or a blocked one, fails exactly like a wrong password.
    let user = found.filter(|(u, h)| password_ok && h.is_some() && !u.blocked).map(|(u, _)| u);
    let Some(user) = user else {
        return Err(Problem::new(StatusCode::UNAUTHORIZED, "invalid_credentials", "wrong email or password"));
    };
    store.clear_login_failures(&email_key).await?;
    if let Some(key) = &ip_key {
        store.release_attempt(key, FREE_FAILURES_PER_IP).await?;
    }
    let (cookie, csrf_token) =
        start_session(&state, user.id, "password", &[], &headers, ip.map(|i| i.to_string())).await?;
    Ok(with_cookie(Json(SignedIn { user, csrf_token }).into_response(), cookie))
}

fn signed_out() -> Problem {
    Problem::new(StatusCode::UNAUTHORIZED, "unauthenticated", "not signed in")
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Result<Response, Problem> {
    let Some((token, _)) = current(&state, &headers).await? else {
        return Err(signed_out());
    };
    check_csrf(&state, &headers, &token)?;
    system(&state)?.end_session(&session_hash(pepper(&state)?, &token)).await?;
    Ok(with_cookie(StatusCode::NO_CONTENT.into_response(), set_cookie(&state, COOKIE, "", 0, "Lax")))
}

async fn session_info(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Result<Response, Problem> {
    let Some((token, session)) = current(&state, &headers).await? else {
        return Err(signed_out());
    };
    let user = system(&state)?.get_user(session.user_id).await?;
    Ok(Json(SessionInfo {
        user,
        provider: session.provider,
        expires_at: session.expires_at,
        csrf_token: csrf_token(pepper(&state)?, &token),
    })
    .into_response())
}

/// The current session.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SessionInfo {
    pub(crate) user: lv_store::User,
    /// How the person signed in: `password`, or the issuer of the sign-on provider used.
    pub(crate) provider: String,
    /// When the session ends at the latest; it ends sooner after a period without use.
    pub(crate) expires_at: chrono::DateTime<chrono::Utc>,
    /// Send this as `x-csrf-token` on every request that changes something.
    pub(crate) csrf_token: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PasswordChange {
    pub(crate) current_password: Option<String>,
    pub(crate) new_password: String,
}

async fn change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<PasswordChange>,
) -> Result<Response, Problem> {
    let Some((token, session)) = current(&state, &headers).await? else {
        return Err(signed_out());
    };
    check_csrf(&state, &headers, &token)?;
    refuse_passwords(&state)?;
    let store = system(&state)?;
    let user = store.get_user(session.user_id).await?;
    // A stolen session alone must not be able to change the password.
    if let Some(hash) = store.password_hash(user.id).await? {
        let current = b.current_password.unwrap_or_default();
        if !verify_password(&state, current, hash).await? {
            return Err(Problem::new(StatusCode::FORBIDDEN, "invalid_credentials", "the current password is wrong"));
        }
    }
    check_password_policy(&b.new_password, &user.email)?;
    let hash = hash_password(&state, b.new_password).await?;
    let actor = Actor { kind: "user", id: user.id.to_string(), request_id: None, if_match: None };
    store.set_password(&actor, user.id, &hash, Some(&session_hash(pepper(&state)?, &token))).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PasswordReset {
    pub(crate) token: String,
    pub(crate) new_password: String,
}

/// A reset token is handed out by an instance owner (`/admin/v1/users/{id}/password_resets`).
async fn reset_password(State(state): State<Arc<AppState>>, Json(b): Json<PasswordReset>) -> Result<Response, Problem> {
    let store = system(&state)?;
    refuse_passwords(&state)?;
    let hash_key = reset_hash(pepper(&state)?, &b.token);
    let Some(email) = store.reset_target_email(&hash_key).await? else {
        return Err(Problem::new(StatusCode::BAD_REQUEST, "invalid_token", "this link is invalid or has expired"));
    };
    check_password_policy(&b.new_password, &email)?;
    let hash = hash_password(&state, b.new_password).await?;
    let actor = Actor { kind: "password_reset", id: email, request_id: None, if_match: None };
    match store.redeem_password_reset(&actor, &hash_key, &hash).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(StoreError::NotFound) => {
            Err(Problem::new(StatusCode::BAD_REQUEST, "invalid_token", "this link is invalid or has expired"))
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForgotPassword {
    pub(crate) email: String,
}

/// Mails a reset link to an account with a password. Always answers the same, and does the work
/// after answering, so neither the reply nor its timing says whether an address has an account.
async fn forgot_password(
    State(state): State<Arc<AppState>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(b): Json<ForgotPassword>,
) -> Result<Response, Problem> {
    if state.mailer.is_none() {
        return Err(Problem::new(
            StatusCode::NOT_IMPLEMENTED,
            "no_email",
            "password resets by email need `email` to be configured; ask an administrator",
        ));
    }
    refuse_passwords(&state)?;
    let email = b.email.trim().to_lowercase();
    let ip = client_ip(&state, connect.map(|c| c.0.0), &headers);
    let task_state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = send_reset(&task_state, &email, ip).await {
            tracing::warn!(error = %e, "cannot send a password reset");
        }
    });
    Ok(StatusCode::ACCEPTED.into_response())
}

async fn send_reset(state: &AppState, email: &str, ip: Option<std::net::IpAddr>) -> Result<(), String> {
    let store = state.store.as_ref().ok_or("no database")?;
    let mailer = state.mailer.as_ref().ok_or("no mailer")?;
    // Limits how much mail anyone can make this send to someone else's address.
    let email_key = format!("forgot:{email}");
    let ip_key = ip.map(|ip| format!("forgot-ip:{ip}"));
    let mut claims: Vec<(&str, i32)> = ip_key.iter().map(|k| (k.as_str(), FREE_FORGOTTEN_PER_IP)).collect();
    claims.push((&email_key, FREE_FORGOTTEN_PER_EMAIL));
    if !store.claim_attempts(&claims).await.map_err(|e| e.to_string())? {
        return Ok(());
    }
    let Some((user, Some(_))) = store.credentials(email).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if user.blocked {
        return Ok(());
    }
    let actor = Actor { kind: "password_reset", id: user.id.to_string(), request_id: None, if_match: None };
    let (token, _) = issue_reset(state, &actor, user.id).await.map_err(|_| "cannot issue a reset")?;
    let link = mailer.link(&format!("/reset-password?token={token}"));
    let body = format!(
        "Someone asked to reset the password for this account.\n\nTo choose a new one, open this link within an hour:\n{link}\n\nThe reset token, if your tool asks for it:\n{token}\n\nIf this was not you, ignore this message: your password has not changed.\n"
    );
    mailer.send(&user.email, "Reset your password", body).await
}

fn reset_hash(pepper: &[u8], token: &str) -> Vec<u8> {
    keys::hash(pepper, &format!("reset:{token}"))
}

/// Issues a single-use reset token.
pub(crate) async fn issue_reset(
    state: &AppState,
    actor: &Actor,
    user: uuid::Uuid,
) -> Result<(String, chrono::DateTime<chrono::Utc>), Problem> {
    let token = random_token("lvr_");
    let expires = chrono::Utc::now() + chrono::Duration::seconds(RESET_LIFETIME_SECS);
    system(state)?.create_password_reset(actor, user, &reset_hash(pepper(state)?, &token), expires).await?;
    Ok((token, expires))
}

pub(crate) fn invitation_hash(pepper: &[u8], token: &str) -> Vec<u8> {
    keys::hash(pepper, &format!("invitation:{token}"))
}

pub(crate) fn new_invitation_token() -> String {
    random_token("lvi_")
}

fn invalid_invitation() -> Problem {
    Problem::new(StatusCode::NOT_FOUND, "invalid_invitation", "this invitation is invalid, used or expired")
}

/// What the invitation page needs; the token itself is the credential for reading it.
async fn invitation_info(State(state): State<Arc<AppState>>, Path(token): Path<String>) -> Result<Response, Problem> {
    let store = system(&state)?;
    let inv = store.open_invitation(&invitation_hash(pepper(&state)?, &token)).await.map_err(|e| match e {
        StoreError::NotFound => invalid_invitation(),
        e => e.into(),
    })?;
    let organization = match inv.organization_id {
        Some(org) => Some(store.get_org(org).await?.name),
        None => None,
    };
    Ok(Json(InvitationInfo { email: inv.email, organization, role: inv.role_id, expires_at: inv.expires_at })
        .into_response())
}

/// What an invitation offers.
#[derive(Serialize, JsonSchema)]
pub(crate) struct InvitationInfo {
    /// Whom it was sent to.
    pub(crate) email: String,
    /// The name of the organization it joins, if any.
    pub(crate) organization: Option<String>,
    /// The role it grants, if any.
    pub(crate) role: Option<String>,
    pub(crate) expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptInvitation {
    pub(crate) password: Option<String>,
    pub(crate) name: Option<String>,
}

/// Someone new sets a password and is signed in. Someone with an account must be signed in to it.
async fn accept_invitation(
    State(state): State<Arc<AppState>>,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Json(b): Json<AcceptInvitation>,
) -> Result<Response, Problem> {
    let store = system(&state)?;
    let hash_key = invitation_hash(pepper(&state)?, &token);
    let inv = store.open_invitation(&hash_key).await.map_err(|e| match e {
        StoreError::NotFound => invalid_invitation(),
        e => e.into(),
    })?;
    let session = current(&state, &headers).await?;
    if let Some((session_token, _)) = &session {
        check_csrf(&state, &headers, session_token)?;
    }
    let existing = session.as_ref().map(|(_, s)| s.user_id);
    let password_hash = match (existing, b.password) {
        (Some(_), _) => None,
        (None, _) if passwords_off(&state) => {
            return Err(Problem::new(
                StatusCode::FORBIDDEN,
                "password_login_disabled",
                "sign in with single sign-on first, then open this invitation again",
            ));
        }
        (None, Some(password)) => {
            check_password_policy(&password, &inv.email)?;
            Some(hash_password(&state, password).await?)
        }
        (None, None) => return Err(Problem::invalid("`password` is required for a new account")),
    };
    let name = b.name.as_deref().map(crate::admin::valid_name).transpose()?;
    let actor = Actor { kind: "invitation", id: inv.id.to_string(), request_id: None, if_match: None };
    let (user, _) = store
        .accept_invitation(&actor, &hash_key, existing, name, password_hash.as_deref())
        .await
        .map_err(|e| match e {
            StoreError::NotFound => invalid_invitation(),
            e => e.into(),
        })?;
    state.auth_cache.clear();
    if existing.is_some() {
        return Ok(Json(json!({"user": user})).into_response());
    }
    crate::runtime::apply_user_defaults(&state, &actor, user.id).await;
    let ip = client_ip(&state, connect.map(|c| c.0.0), &headers);
    let (cookie, csrf_token) =
        start_session(&state, user.id, "password", &[], &headers, ip.map(|i| i.to_string())).await?;
    Ok(with_cookie((StatusCode::CREATED, Json(SignedIn { user, csrf_token })).into_response(), cookie))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_policy() {
        let email = "alice@example.test";
        assert!(check_password_policy("correct horse battery", email).is_ok());
        assert!(check_password_policy("short", email).is_err());
        assert!(check_password_policy(&"x".repeat(257), email).is_err());
        assert!(check_password_policy("PasswordPassword", email).is_err(), "common, in any case");
        assert!(check_password_policy("aaaaaaaaaaaaaaaa", email).is_err());
        assert!(check_password_policy("my-Alice-password-9", email).is_err(), "contains the email's name");
    }

    #[test]
    fn hashes_are_salted_and_verify() {
        let (a, b) = (hash_now("the same password"), hash_now("the same password"));
        assert_ne!(a, b);
        assert!(a.starts_with("$argon2id$"));
        let parsed = PasswordHash::new(&a).unwrap();
        assert!(Argon2::default().verify_password(b"the same password", &parsed).is_ok());
        assert!(Argon2::default().verify_password(b"another password", &parsed).is_err());
    }

    #[test]
    fn cookies_are_found_among_others() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "a=1; lv_session=abc; b=2".parse().unwrap());
        assert_eq!(cookie_value(&h, COOKIE).as_deref(), Some("abc"));
        assert_eq!(cookie_value(&h, "missing"), None);
    }
}
