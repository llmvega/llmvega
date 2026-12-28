//! Identities from outside: signed JWTs, opaque tokens checked by introspection, and headers from
//! a trusted proxy. Each resolves to a user here, then to the same [`AuthContext`] a key would
//! produce. A token that names no team can call no model: the provider says who someone is, and
//! their team decides what they may use.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use lv_config::{IdentityConfig, IntrospectionConfig, JwtConfig, TrustedHeaderConfig};
use lv_store::{Actor, MappedGrant, Store, StoreError, User, keys};
use lv_types::{ErrorKind, LvError};
use serde_json::Value;
use uuid::Uuid;

use crate::{AppState, AuthContext};

const JWKS_MAX_AGE: Duration = Duration::from_secs(3600);
/// How soon an unknown signing key may trigger another fetch, so junk tokens cannot hammer the provider.
const JWKS_MIN_REFETCH: Duration = Duration::from_secs(30);
const CLOCK_SKEW_SECS: u64 = 60;

fn unauthorized(message: &str) -> LvError {
    LvError::new(ErrorKind::Authentication, message)
}

fn provider_down(what: &str, e: impl std::fmt::Display) -> LvError {
    tracing::warn!(error = %e, "{what}");
    LvError::new(ErrorKind::ServiceUnavailable, "the identity provider is unavailable")
}

fn store_down(e: StoreError) -> LvError {
    tracing::error!(error = %e, "identity lookup failed");
    LvError::new(ErrorKind::ServiceUnavailable, "authentication is temporarily unavailable")
}

/// A provider's signing keys, fetched on demand and kept for an hour.
#[derive(Default)]
pub(crate) struct Jwks {
    cache: Mutex<Option<(JwkSet, Instant)>>,
}

impl Jwks {
    fn lookup(&self, kid: Option<&str>) -> Option<DecodingKey> {
        let cache = self.cache.lock().unwrap();
        let (set, _) = cache.as_ref()?;
        let jwk = match kid {
            Some(kid) => set.find(kid)?,
            // Without a key id, only an unambiguous set will do.
            None if set.keys.len() == 1 => &set.keys[0],
            None => return None,
        };
        DecodingKey::from_jwk(jwk).ok()
    }

    fn age(&self) -> Option<Duration> {
        self.cache.lock().unwrap().as_ref().map(|(_, at)| at.elapsed())
    }

    async fn key(&self, http: &reqwest::Client, url: &str, kid: Option<&str>) -> Result<DecodingKey, LvError> {
        let age = self.age();
        let known = self.lookup(kid);
        let may_refetch = age.is_none_or(|a| a >= JWKS_MIN_REFETCH);
        let stale = age.is_none_or(|a| a >= JWKS_MAX_AGE);
        if (known.is_none() && may_refetch) || stale {
            let fetched = async {
                let resp = http.get(url).send().await.map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    return Err(format!("status {}", resp.status()));
                }
                resp.json::<JwkSet>().await.map_err(|e| e.to_string())
            }
            .await;
            match fetched {
                Ok(set) => *self.cache.lock().unwrap() = Some((set, Instant::now())),
                // During a provider outage, keys already held still verify tokens.
                Err(e) if known.is_some() => tracing::warn!(error = %e, "cannot refresh signing keys"),
                Err(e) => return Err(provider_down("cannot fetch signing keys", e)),
            }
        }
        self.lookup(kid).ok_or_else(|| unauthorized("the token was signed by an unknown key"))
    }
}

/// Verifies signature, issuer, audience and times. Only asymmetric algorithms are accepted: with a
/// shared-secret algorithm, the provider's public key could be used to forge tokens.
pub(crate) async fn verify_jwt(
    http: &reqwest::Client,
    jwks: &Jwks,
    jwks_url: &str,
    token: &str,
    issuer: &str,
    audience: &str,
) -> Result<Value, LvError> {
    let header = decode_header(token).map_err(|_| unauthorized("invalid token"))?;
    let asymmetric = matches!(
        header.alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512
            | Algorithm::ES256
            | Algorithm::ES384
            | Algorithm::EdDSA
    );
    if !asymmetric {
        return Err(unauthorized("the token's signing algorithm is not accepted"));
    }
    let key = jwks.key(http, jwks_url, header.kid.as_deref()).await?;
    let mut validation = Validation::new(header.alg);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    validation.leeway = CLOCK_SKEW_SECS;
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    decode::<Value>(token, &key, &validation).map(|data| data.claims).map_err(|e| {
        tracing::debug!(error = %e, "token rejected");
        unauthorized("invalid token")
    })
}

/// The `jwks_uri` from an issuer's discovery document, after checking the document is the issuer's.
pub(crate) async fn discover(http: &reqwest::Client, issuer: &str) -> Result<Value, LvError> {
    let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
    let resp = http.get(&url).send().await.map_err(|e| provider_down("cannot read discovery document", e))?;
    if !resp.status().is_success() {
        return Err(provider_down("cannot read discovery document", resp.status()));
    }
    let doc: Value = resp.json().await.map_err(|e| provider_down("cannot parse discovery document", e))?;
    if doc.get("issuer").and_then(Value::as_str) != Some(issuer) {
        return Err(provider_down("discovery document", "it names a different issuer"));
    }
    Ok(doc)
}

fn claim<'a>(claims: &'a Value, name: &str) -> Option<&'a str> {
    claims.get(name).and_then(Value::as_str).filter(|v| !v.is_empty())
}

/// A claim that may be a list or a space- or comma-separated string.
pub(crate) fn claim_list(claims: &Value, name: &str) -> Vec<String> {
    match claims.get(name) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(String::from).collect(),
        Some(Value::String(s)) => s.split([' ', ',']).filter(|v| !v.is_empty()).map(String::from).collect(),
        _ => vec![],
    }
}

fn email_verified(claims: &Value) -> bool {
    match claims.get("email_verified") {
        Some(Value::Bool(v)) => *v,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

fn domain_allowed(identity: &IdentityConfig, email: &str) -> bool {
    identity.allowed_email_domains.is_empty()
        || email
            .rsplit_once('@')
            .is_some_and(|(_, domain)| identity.allowed_email_domains.iter().any(|d| d.eq_ignore_ascii_case(domain)))
}

/// The user behind an external identity. An identity seen before is that user. A new one links to
/// an existing account only through an email the provider vouches for, because anyone can
/// register an unverified address at a provider and would otherwise take over that account.
pub(crate) async fn resolve_user(
    state: &AppState,
    provider: &str,
    subject: &str,
    claims: &Value,
    identity: &IdentityConfig,
) -> Result<User, LvError> {
    let store = state.store.as_ref().ok_or_else(|| unauthorized("no account matches this identity"))?;
    let denied = || unauthorized("no account matches this identity");
    let email = claim(claims, &identity.email_claim);
    if let Some(user) = store.find_identity(provider, subject).await.map_err(store_down)? {
        return active(user);
    }
    let Some(email) = email.filter(|e| domain_allowed(identity, e)) else {
        return Err(denied());
    };
    if !(email_verified(claims) || identity.trust_unverified_email) {
        return Err(denied());
    }
    let actor = Actor { kind: "provider", id: provider.to_string(), request_id: None, if_match: None };
    let user = match store.find_user_by_email(email).await.map_err(store_down)? {
        Some(user) => user,
        None if identity.auto_provision => {
            match store.create_user(&actor, email, claim(claims, "name").map(String::from), serde_json::json!({})).await
            {
                Ok(user) => {
                    crate::runtime::apply_user_defaults(state, &actor, user.id).await;
                    // Read back: the defaults may have set the user's limits.
                    store.get_user(user.id).await.map_err(store_down)?
                }
                // Another request for the same new user got there first.
                Err(StoreError::Conflict(_)) => {
                    store.find_user_by_email(email).await.map_err(store_down)?.ok_or_else(denied)?
                }
                Err(e) => return Err(store_down(e)),
            }
        }
        None => return Err(denied()),
    };
    match store.link_identity(&actor, provider, subject, user.id).await {
        Ok(()) | Err(StoreError::Conflict(_)) => active(user),
        Err(e) => Err(store_down(e)),
    }
}

fn active(user: User) -> Result<User, LvError> {
    if user.blocked { Err(unauthorized("this account is blocked")) } else { Ok(user) }
}

fn scope_id(raw: &Option<String>) -> Option<Option<Uuid>> {
    match raw {
        Some(id) => Some(Some(id.parse().ok()?)),
        None => Some(None),
    }
}

/// What a provider's groups mean here, from the config file and from `group_bindings`: the roles
/// they map to, held for as long as the provider says so, and the teams they belong to, which
/// are kept in step here. A group that no longer maps to a team ends that membership.
pub(crate) async fn group_access(
    state: &AppState,
    provider: &str,
    identity: &IdentityConfig,
    user: Uuid,
    groups: &[String],
    named_team: Option<Uuid>,
) -> Result<Vec<MappedGrant>, LvError> {
    let store = state.store.as_ref().ok_or_else(|| unauthorized("no account matches this identity"))?;
    let in_group = |group: &str| groups.iter().any(|g| g == group);
    let mut grants: Vec<MappedGrant> = identity
        .role_mappings
        .iter()
        .filter(|m| in_group(&m.group))
        .filter_map(|m| {
            Some(MappedGrant {
                role_id: m.role.clone(),
                scope_type: m.scope_type.clone(),
                scope_id: scope_id(&m.scope_id)?,
            })
        })
        .collect();
    let mut teams: Vec<Uuid> =
        identity.team_mappings.iter().filter(|m| in_group(&m.group)).filter_map(|m| m.team_id.parse().ok()).collect();
    teams.extend(named_team);
    for binding in store.bindings_for_groups(provider, groups).await.map_err(store_down)? {
        if let Some(role) = binding.role_id {
            grants.push(MappedGrant {
                role_id: role,
                scope_type: binding.scope_type.clone(),
                scope_id: binding.scope_id,
            });
        }
        if binding.team_member {
            teams.extend(binding.scope_id);
        }
    }
    grants.sort_by(|a, b| (&a.role_id, &a.scope_type, a.scope_id).cmp(&(&b.role_id, &b.scope_type, b.scope_id)));
    grants.dedup();
    teams.sort();
    teams.dedup();
    let actor = Actor { kind: "provider", id: provider.to_string(), request_id: None, if_match: None };
    if store.sync_provider_teams(&actor, provider, user, &teams).await.map_err(store_down)? {
        state.auth_cache.clear();
    }
    Ok(grants)
}

/// A token's scopes, keeping only ones we know: a provider's unrelated scopes (`openid`, ...) mean
/// nothing here, and must not be confused for ours.
fn token_scopes(requested: Vec<String>, defaults: &[String]) -> Vec<String> {
    let known: Vec<String> = requested
        .into_iter()
        .filter(|s| {
            matches!(s.as_str(), "inference" | "admin" | "admin:read" | "pass_through")
                || s.strip_prefix("admin:").is_some_and(|p| lv_store::PERMISSIONS.contains(&p))
                || crate::pass_through::route_scope(s)
        })
        .collect();
    if known.is_empty() { defaults.to_vec() } else { known }
}

struct Resolved<'a> {
    provider: &'a str,
    subject: &'a str,
    claims: &'a Value,
    identity: &'a IdentityConfig,
    team_id: Option<&'a str>,
    /// A team named rather than identified, and where to find it.
    team_name: Option<&'a str>,
    team_org: Option<Uuid>,
    create_team: bool,
    organization_id: Option<&'a str>,
    scopes: Vec<String>,
    groups: Vec<String>,
    valid_until: Option<DateTime<Utc>>,
}

async fn context(state: &AppState, store: &Store, r: Resolved<'_>) -> Result<AuthContext, LvError> {
    let user = resolve_user(state, r.provider, r.subject, r.claims, r.identity).await?;
    let actor = Actor { kind: "provider", id: r.provider.to_string(), request_id: None, if_match: None };
    let named = match r.team_name.filter(|n| !n.trim().is_empty() && n.len() <= 200) {
        Some(name) => {
            store.team_by_name(&actor, r.team_org, name.trim(), r.create_team).await.map_err(store_down)?.map(|t| t.id)
        }
        None => None,
    };
    let mapped_grants = group_access(state, r.provider, r.identity, user.id, &r.groups, named).await?;
    let (mut team_id, mut organization_id, mut allowed_models) = (None, None, Some(vec![]));
    let mut team_models = Default::default();
    let requested = r.team_id.and_then(|t| t.parse::<Uuid>().ok()).or(named);
    if let Some(team) = requested {
        // Membership is decided here. A token naming a team its holder is not in is not refused
        // outright, because it still identifies them, but it gets nothing from that team.
        if let Some((team, org)) = store.team_for_member(team, user.id).await.map_err(store_down)? {
            if team.blocked || org.as_ref().is_some_and(|o| o.blocked) {
                return Err(unauthorized("this team is blocked"));
            }
            let org_models = org.as_ref().map(|o| o.models.clone()).unwrap_or_default();
            allowed_models = crate::auth::allowed_for_lists(store, &[&user.models, &team.models, &org_models]).await?;
            team_models = store.team_model_names(team.id).await.map_err(store_down)?.into_iter().collect();
            team_id = Some(team.id);
            organization_id = team.organization_id;
        }
    } else if let Some(org) = r.organization_id.and_then(|o| o.parse::<Uuid>().ok())
        && store.is_org_member(org, user.id).await.map_err(store_down)?
    {
        let org = store.get_org(org).await.map_err(store_down)?;
        if org.blocked {
            return Err(unauthorized("this organization is blocked"));
        }
        allowed_models = crate::auth::allowed_for_lists(store, &[&user.models, &org.models]).await?;
        organization_id = Some(org.id);
    }
    Ok(AuthContext {
        is_master: false,
        key_id: None,
        user_id: Some(user.id),
        team_id,
        project_id: None,
        organization_id,
        allowed_models,
        scopes: r.scopes,
        allowed_ips: vec![],
        enforced_params: vec![],
        allowed_cache_controls: None,
        store_bodies: None,
        valid_until: r.valid_until,
        end_user: None,
        mapped_grants,
        aliases: Default::default(),
        team_models: std::sync::Arc::new(team_models),
        note: Default::default(),
    })
}

fn expiry(claims: &Value) -> Option<DateTime<Utc>> {
    claims.get("exp").and_then(Value::as_i64).and_then(|e| DateTime::from_timestamp(e, 0))
}

async fn from_jwt(state: &AppState, store: &Store, cfg: &JwtConfig, token: &str) -> Result<AuthContext, LvError> {
    let jwks_url = match &cfg.jwks_url {
        Some(url) => url.clone(),
        None => discover(&state.http, &cfg.issuer)
            .await?
            .get("jwks_uri")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| provider_down("discovery document", "it has no jwks_uri"))?,
    };
    let claims = verify_jwt(&state.http, &state.jwt_keys, &jwks_url, token, &cfg.issuer, &cfg.audience).await?;
    let subject = claim(&claims, &cfg.subject_claim).ok_or_else(|| unauthorized("the token has no subject"))?;
    // A mapped token acts as the key: its limits, its scopes, and nothing of the token's own but
    // the time it stops being valid.
    if let Some(row) = store.find_mapped_key(&cfg.issuer, subject).await.map_err(store_down)? {
        let mut ctx = crate::auth::context_from_row(crate::auth::expand_row(store, row).await?)?;
        ctx.valid_until = match (ctx.valid_until, expiry(&claims)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        return Ok(ctx);
    }
    let team_id = cfg.team_claim.as_deref().and_then(|c| claim(&claims, c));
    let resolved = Resolved {
        provider: &cfg.issuer,
        subject,
        claims: &claims,
        identity: &cfg.identity,
        team_id,
        team_name: cfg.team_name_claim.as_deref().and_then(|c| claim(&claims, c)),
        team_org: cfg.team_organization_id.as_deref().and_then(|o| o.parse().ok()),
        create_team: cfg.auto_create_teams,
        organization_id: cfg.organization_claim.as_deref().and_then(|c| claim(&claims, c)),
        scopes: token_scopes(claim_list(&claims, &cfg.scopes_claim), &cfg.default_scopes),
        groups: claim_list(&claims, &cfg.identity.groups_claim),
        valid_until: expiry(&claims),
    };
    context(state, store, resolved).await
}

async fn from_introspection(
    state: &AppState,
    store: &Store,
    cfg: &IntrospectionConfig,
    token: &str,
) -> Result<AuthContext, LvError> {
    let resp = state
        .http
        .post(&cfg.url)
        .basic_auth(&cfg.client_id, Some(&cfg.client_secret))
        .form(&[("token", token)])
        .send()
        .await
        .map_err(|e| provider_down("cannot reach the introspection endpoint", e))?;
    if !resp.status().is_success() {
        return Err(provider_down("introspection failed", resp.status()));
    }
    let claims: Value = resp.json().await.map_err(|e| provider_down("cannot parse introspection response", e))?;
    if claims.get("active").and_then(Value::as_bool) != Some(true) {
        return Err(unauthorized("invalid token"));
    }
    let subject = claim(&claims, &cfg.subject_claim).ok_or_else(|| unauthorized("the token has no subject"))?;
    let team_id = cfg.team_claim.as_deref().and_then(|c| claim(&claims, c));
    let resolved = Resolved {
        provider: &cfg.url,
        subject,
        claims: &claims,
        identity: &cfg.identity,
        team_id,
        team_name: None,
        team_org: None,
        create_team: false,
        organization_id: None,
        scopes: token_scopes(claim_list(&claims, &cfg.scopes_claim), &cfg.default_scopes),
        groups: claim_list(&claims, &cfg.identity.groups_claim),
        valid_until: expiry(&claims),
    };
    context(state, store, resolved).await
}

/// The context for a user an auth plugin names (`user`: `id`, `email`, `email_verified`, `name`,
/// `groups`), with the team, organization, scopes and groups its answer gives.
pub(crate) async fn from_plugin(
    state: &AppState,
    store: &Store,
    plugin: &crate::plugins::Plugin,
    user: &Value,
    answer: &Value,
) -> Result<AuthContext, LvError> {
    let cfg = &plugin.config;
    let subject = user
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| provider_down("an auth plugin's answer", "its `user` has no `id`"))?;
    let identity = &cfg.identity;
    let groups = answer.get("groups").or_else(|| user.get("groups")).cloned().unwrap_or(Value::Null);
    let claims = serde_json::json!({
        identity.email_claim.clone(): user.get("email"),
        "email_verified": user.get("email_verified").and_then(Value::as_bool).unwrap_or(false),
        "name": user.get("name"),
        identity.groups_claim.clone(): groups,
    });
    let provider = format!("plugin:{}", cfg.name);
    let text = |k: &str| answer.get(k).and_then(Value::as_str);
    let resolved = Resolved {
        provider: &provider,
        subject,
        claims: &claims,
        identity,
        team_id: text("team_id"),
        team_name: text("team_name"),
        team_org: text("organization_id").and_then(|o| o.parse().ok()),
        create_team: answer.get("create_team").and_then(Value::as_bool).unwrap_or(false),
        organization_id: text("organization_id"),
        scopes: token_scopes(claim_list(answer, "scopes"), &cfg.default_scopes),
        groups: claim_list(&claims, &identity.groups_claim),
        valid_until: None,
    };
    context(state, store, resolved).await
}

/// Resolves a bearer token that is not one of our keys. The result is cached like a key's, under a
/// hash of the token, and stops at the token's expiry. Failures are not cached.
pub(crate) async fn authenticate(state: &AppState, token: &str) -> Result<AuthContext, LvError> {
    let invalid = || unauthorized("invalid API key");
    let (Some(store), Some(pepper)) = (&state.store, &state.key_pepper) else {
        return Err(invalid());
    };
    let looks_like_jwt = token.split('.').count() == 3;
    let use_jwt = state.jwt.as_ref().filter(|_| looks_like_jwt);
    if use_jwt.is_none() && state.introspection.is_none() {
        return Err(invalid());
    }
    let hash = keys::hash(pepper, &format!("external:{token}"));
    let generation = state.auth_cache.generation();
    if let Some(cached) = state.auth_cache.get(&hash, state.key_cache_ttl) {
        return cached;
    }
    let ctx = match (use_jwt, &state.introspection) {
        (Some(cfg), _) => from_jwt(state, store, cfg, token).await?,
        (None, Some(cfg)) => from_introspection(state, store, cfg, token).await?,
        (None, None) => return Err(invalid()),
    };
    state.auth_cache.put(generation, hash, Ok(ctx.clone()));
    Ok(ctx)
}

/// Builds a context from headers a trusted proxy set. The caller has checked the peer.
pub(crate) async fn from_headers(
    state: &AppState,
    cfg: &TrustedHeaderConfig,
    headers: &axum::http::HeaderMap,
) -> Option<Result<AuthContext, LvError>> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    let subject = get(&cfg.user_header)?;
    let store = state.store.as_ref()?;
    let email = cfg.email_header.as_deref().and_then(get);
    let groups = cfg.groups_header.as_deref().and_then(get);
    let claims = serde_json::json!({
        cfg.identity.email_claim.clone(): email,
        "email_verified": true,
        cfg.identity.groups_claim.clone(): groups,
    });
    let resolved = Resolved {
        provider: "trusted-header",
        subject,
        claims: &claims,
        identity: &cfg.identity,
        team_id: cfg.team_header.as_deref().and_then(get),
        team_name: None,
        team_org: None,
        create_team: false,
        organization_id: None,
        scopes: cfg.default_scopes.clone(),
        groups: claim_list(&claims, &cfg.identity.groups_claim),
        valid_until: None,
    };
    Some(context(state, store, resolved).await)
}
