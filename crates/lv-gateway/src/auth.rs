//! Authentication: the master key and virtual keys (ARCHITECTURE.md §5.1 step 2).
//!
//! Every authenticated request carries an [`AuthContext`] in its extensions. Virtual keys are
//! looked up by `HMAC-SHA256(pepper, key)` through a short-lived in-process cache, so the
//! database is not consulted on every request. Every committed management change clears the
//! cache on all instances through a PostgreSQL notification (`spawn_background_tasks`); if a
//! notification is missed the entry still expires after `auth.key_cache_ttl_secs`. With
//! `auth.key_cache_redis`, instances also share resolved keys through Redis ([`crate::auth_l2`]).

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use lv_config::Cidr;
pub(crate) use lv_router::model_matches;
use lv_router::{ModelAccess, PRIVATE_GROUP_PREFIX};
use lv_store::{KeyAuthRow, MappedGrant, Store, keys};
use lv_types::{ErrorKind, LvError};
use serde_json::Value;
use tracing::Instrument;
use uuid::Uuid;

use crate::{AppState, handlers::ApiError};

/// Who is calling, and what they may use.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub is_master: bool,
    pub key_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub organization_id: Option<Uuid>,
    /// `None` means every model; otherwise the intersection of the key, project, team and
    /// organization allow-lists (entries may end in `*`).
    pub allowed_models: Option<Vec<String>>,
    pub scopes: Vec<String>,
    /// Addresses this key may be used from; empty allows all.
    pub allowed_ips: Vec<Cidr>,
    /// Dotted paths every request made with this key must carry.
    pub enforced_params: Vec<String>,
    /// Which cache controls this key's requests may use; `None` allows them all.
    pub allowed_cache_controls: Option<Vec<String>>,
    /// Whether this caller's requests keep their bodies: `Some(false)` never, `Some(true)` always
    /// (unless a request asks not to), `None` as `usage.store_bodies` says.
    pub store_bodies: Option<bool>,
    /// When this credential stops working (key expiry, or the end of a rotation grace period).
    pub valid_until: Option<DateTime<Utc>>,
    /// The end user named by a request header, set per request.
    pub end_user: Option<String>,
    /// Roles an external provider's groups map to, on top of the user's own bindings.
    pub mapped_grants: Vec<MappedGrant>,
    /// Model a client names, and the model it gets.
    pub aliases: Arc<HashMap<String, String>>,
    /// Names of the models this caller's team brought itself.
    pub team_models: Arc<HashSet<String>>,
    /// What this one request has said about itself, for recording it. Replaced for each request:
    /// the rest of this context can come from a cache.
    pub(crate) note: Arc<crate::metering::RequestNote>,
}

impl AuthContext {
    pub fn master() -> Self {
        Self {
            is_master: true,
            key_id: None,
            user_id: None,
            team_id: None,
            project_id: None,
            organization_id: None,
            allowed_models: None,
            scopes: vec!["inference".into(), "admin".into()],
            allowed_ips: vec![],
            enforced_params: vec![],
            allowed_cache_controls: None,
            store_bodies: None,
            valid_until: None,
            end_user: None,
            mapped_grants: vec![],
            aliases: Arc::default(),
            team_models: Arc::default(),
            note: Arc::default(),
        }
    }

    pub fn can_infer(&self) -> bool {
        self.scopes.iter().any(|s| s == "inference")
    }

    /// Whether this caller may use a model, by the name a client would ask for. A team's own model
    /// is reached only by its plain name, through [`AuthContext::model_access`].
    pub fn can_use_model(&self, model: &str) -> bool {
        let public = self.aliases.get(model).map_or(model, String::as_str);
        if public.starts_with(PRIVATE_GROUP_PREFIX) {
            return false;
        }
        match &self.allowed_models {
            None => true,
            Some(list) => list.iter().any(|m| model_matches(m, public)),
        }
    }

    /// The models this key may reach, including through fallbacks.
    pub fn model_access(&self) -> ModelAccess {
        let mut access = ModelAccess::unrestricted().with_aliases(self.aliases.clone());
        if let Some(team) = self.team_id {
            access = access.in_team(team, self.team_models.clone());
        }
        match &self.allowed_models {
            None => access,
            Some(list) => access.exactly(list.clone()),
        }
    }

    /// Checks model access for a data-plane request.
    pub fn check_model(&self, model: &str) -> Result<(), LvError> {
        if !self.can_infer() {
            return Err(LvError::new(
                ErrorKind::PermissionDenied,
                "this key is not allowed to call models (missing the `inference` scope)",
            ));
        }
        if self.can_use_model(model) {
            Ok(())
        } else {
            Err(LvError::new(ErrorKind::PermissionDenied, format!("this key is not allowed to use model `{model}`"))
                .with_param("model"))
        }
    }
}

/// Intersects allow-lists; empty lists mean "no restriction".
fn intersect(lists: &[&[String]]) -> Option<Vec<String>> {
    let mut acc: Option<Vec<String>> = None;
    for list in lists.iter().filter(|l| !l.is_empty()) {
        acc = Some(match acc {
            None => list.to_vec(),
            // Keep entries of each side allowed by the other, so wildcards narrow correctly.
            Some(prev) => {
                let mut out: Vec<String> =
                    list.iter().filter(|m| prev.iter().any(|p| model_matches(p, m))).cloned().collect();
                out.extend(prev.iter().filter(|p| list.iter().any(|m| model_matches(m, p))).cloned());
                out.sort();
                out.dedup();
                out
            }
        });
    }
    acc
}

pub(crate) fn context_from_row(row: KeyAuthRow) -> Result<AuthContext, LvError> {
    let denied = |what: &str| LvError::new(ErrorKind::Authentication, format!("{what} is blocked"));
    if row.blocked {
        return Err(denied("this key"));
    }
    if row.expires_at.is_some_and(|e| e <= Utc::now()) {
        return Err(LvError::new(ErrorKind::Authentication, "this key has expired"));
    }
    if row.user_blocked == Some(true) {
        return Err(denied("the key's user"));
    }
    if row.team_blocked == Some(true) {
        return Err(denied("the key's team"));
    }
    if row.project_blocked == Some(true) {
        return Err(denied("the key's project"));
    }
    if row.org_blocked == Some(true) {
        return Err(denied("the key's organization"));
    }
    let empty = Vec::new();
    let aliases: HashMap<String, String> = serde_json::from_value(row.aliases).unwrap_or_default();
    let allowed = intersect(&[
        &row.models,
        row.user_models.as_ref().unwrap_or(&empty),
        row.project_models.as_ref().unwrap_or(&empty),
        row.team_models.as_ref().unwrap_or(&empty),
        row.org_models.as_ref().unwrap_or(&empty),
    ]);
    Ok(AuthContext {
        is_master: false,
        key_id: Some(row.id),
        user_id: row.user_id,
        team_id: row.team_id,
        project_id: row.project_id,
        organization_id: row.organization_id,
        allowed_models: allowed,
        scopes: row.scopes,
        // Validated on the way in; a range that no longer parses must not widen access.
        allowed_ips: if row.allowed_ips.iter().all(|c| c.parse::<Cidr>().is_ok()) {
            row.allowed_ips.iter().filter_map(|c| c.parse().ok()).collect()
        } else {
            return Err(LvError::new(ErrorKind::Authentication, "this key has an invalid IP allow-list"));
        },
        enforced_params: row.enforced_params,
        allowed_cache_controls: row.allowed_cache_controls,
        store_bodies: bodies_setting(row.store_bodies.as_deref(), row.team_store_bodies.as_deref()),
        valid_until: match (row.expires_at, row.grace_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        },
        end_user: None,
        mapped_grants: vec![],
        aliases: Arc::new(aliases),
        team_models: Arc::new(row.team_model_names.unwrap_or_default().into_iter().collect()),
        note: Arc::default(),
    })
}

/// Expands access-group references, then intersects, for one identity's model lists.
pub(crate) async fn allowed_for_lists(store: &Store, lists: &[&Vec<String>]) -> Result<Option<Vec<String>>, LvError> {
    let mut expanded = Vec::with_capacity(lists.len());
    for list in lists {
        expanded.push(store.expand_model_list(list).await.map_err(lookup_failed)?);
    }
    let views: Vec<&[String]> = expanded.iter().map(Vec::as_slice).collect();
    Ok(intersect(&views))
}

fn lookup_failed(e: lv_store::StoreError) -> LvError {
    tracing::error!(error = %e, "key lookup failed");
    // Not cached: a database blip must not lock keys out for the cache TTL.
    LvError::new(ErrorKind::ServiceUnavailable, "authentication is temporarily unavailable")
}

/// A key's lists with their access-group references expanded.
pub(crate) async fn expand_row(store: &Store, mut row: KeyAuthRow) -> Result<KeyAuthRow, LvError> {
    row.models = store.expand_model_list(&row.models).await.map_err(lookup_failed)?;
    for list in
        [&mut row.user_models, &mut row.project_models, &mut row.team_models, &mut row.org_models].into_iter().flatten()
    {
        *list = store.expand_model_list(list).await.map_err(lookup_failed)?;
    }
    Ok(row)
}

type CacheEntry = (Result<AuthContext, LvError>, Instant);

/// What the data plane needs to know about a customer.
#[derive(Debug, Clone)]
struct CustomerGate {
    blocked: bool,
    models: Vec<String>,
    regions: Vec<String>,
}

type CustomerKey = (Option<Uuid>, String);

/// Short-lived cache of resolved keys (by key hash) and customers.
#[derive(Default)]
pub struct AuthCache {
    entries: Mutex<HashMap<Vec<u8>, CacheEntry>>,
    customers: Mutex<HashMap<CustomerKey, (Option<CustomerGate>, Instant)>>,
    /// Bumped by [`AuthCache::clear`], so a lookup that started before a change cannot store
    /// its now-stale result afterwards.
    generation: AtomicU64,
    /// Told of every clear, so entries shared with other instances stop being used too.
    shared: Option<Arc<crate::auth_l2::SharedCache>>,
}

const CACHE_CAPACITY: usize = 50_000;

impl AuthCache {
    pub(crate) fn with_shared(shared: Option<Arc<crate::auth_l2::SharedCache>>) -> Self {
        Self { shared, ..Self::default() }
    }

    pub(crate) fn shared(&self) -> Option<&Arc<crate::auth_l2::SharedCache>> {
        self.shared.as_ref()
    }

    pub(crate) fn get(&self, hash: &[u8], ttl: Duration) -> Option<Result<AuthContext, LvError>> {
        let entries = self.entries.lock().unwrap();
        let (value, at) = entries.get(hash)?;
        if at.elapsed() >= ttl {
            return None;
        }
        // A cached key must not outlive its expiry or rotation grace period.
        if let Ok(ctx) = value
            && ctx.valid_until.is_some_and(|until| until <= Utc::now())
        {
            return None;
        }
        Some(value.clone())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(crate) fn put(&self, generation: u64, hash: Vec<u8>, value: Result<AuthContext, LvError>) {
        let mut entries = self.entries.lock().unwrap();
        if self.generation() != generation {
            return;
        }
        if entries.len() > CACHE_CAPACITY {
            entries.clear();
        }
        entries.insert(hash, (value, Instant::now()));
    }

    fn get_customer(&self, key: &CustomerKey, ttl: Duration) -> Option<Option<CustomerGate>> {
        let customers = self.customers.lock().unwrap();
        customers.get(key).filter(|(_, at)| at.elapsed() < ttl).map(|(c, _)| c.clone())
    }

    fn put_customer(&self, generation: u64, key: CustomerKey, value: Option<CustomerGate>) {
        let mut customers = self.customers.lock().unwrap();
        if self.generation() != generation {
            return;
        }
        if customers.len() > CACHE_CAPACITY {
            customers.clear();
        }
        customers.insert(key, (value, Instant::now()));
    }

    /// Drops every cached entry (after management changes, which may affect any key).
    pub fn clear(&self) {
        // Under both locks, so `put` sees either the new generation or an entry we then remove.
        let mut entries = self.entries.lock().unwrap();
        let mut customers = self.customers.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        entries.clear();
        customers.clear();
        if let Some(shared) = &self.shared {
            shared.invalidate();
        }
    }
}

/// Works out the client's address: the peer, unless the peer is a trusted proxy, in which case
/// the right-most `X-Forwarded-For` hop that is not itself trusted. Entries further left are
/// supplied by the client and cannot be believed.
pub(crate) fn request_ip(state: &AppState, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    let forwarded: Vec<&str> = headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).collect();
    client_ip(peer, &forwarded, &state.trusted_proxies)
}

fn client_ip(peer: Option<IpAddr>, forwarded_for: &[&str], trusted: &[Cidr]) -> Option<IpAddr> {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|c| c.contains(ip));
    let mut current = peer?.to_canonical();
    if !is_trusted(current) {
        return Some(current);
    }
    for hop in forwarded_for.iter().rev().flat_map(|h| h.rsplit(',')) {
        let Ok(ip) = hop.trim().parse::<IpAddr>() else {
            return Some(current);
        };
        current = ip.to_canonical();
        if !is_trusted(current) {
            break;
        }
    }
    Some(current)
}

pub(crate) fn ip_allowed(list: &[Cidr], ip: Option<IpAddr>) -> bool {
    list.is_empty() || ip.is_some_and(|ip| list.iter().any(|c| c.contains(ip)))
}

/// The value at a dotted path, treating `null` as absent.
fn param_present(raw: &Value, path: &str) -> bool {
    path.split('.').try_fold(raw, |v, part| v.get(part)).is_some_and(|v| !v.is_null())
}

/// The end user a request names: a header, then the body's `user` or `metadata.user_id`.
pub(crate) fn end_user_of<'a>(auth: &'a AuthContext, raw: Option<&'a Value>) -> Option<&'a str> {
    auth.end_user.as_deref().or_else(|| {
        let raw = raw?;
        raw.get("user").and_then(Value::as_str).or_else(|| raw.get("metadata")?.get("user_id")?.as_str())
    })
}

/// Everything decided about a data-plane request before it reaches a model: the model allow-list
/// (including models named as per-request fallbacks), parameters the key requires, and the end
/// user's standing. Returns what the request may reach, for the router to apply to fallbacks.
pub(crate) async fn admit(
    state: &Arc<AppState>,
    auth: &AuthContext,
    model: &str,
    raw: Option<&Value>,
) -> Result<ModelAccess, LvError> {
    let access = admit_access(state, auth, model, raw).await?;
    // An auto-router's name stands for the model it chooses, which everything after applies to.
    let access = crate::auto_router::route(state, auth, model, raw, access)
        .instrument(tracing::info_span!("auto_router.route"))
        .await?;
    // Before budgets and limits, which then apply to where the request is really going.
    let access =
        crate::plugins::route(state, auth, model, raw, access).instrument(tracing::info_span!("plugin.route")).await?;
    let checked =
        crate::budgets::check(state, auth, model, access).instrument(tracing::info_span!("budget.check")).await?;
    if !checked.delay.is_zero() {
        tokio::time::sleep(checked.delay).await;
    }
    // After budgets, so a request refused for those does not use up its rate. Against where the
    // request is really going, which a budget may have changed.
    crate::rate_limits::check(state, auth, checked.access.public_name(model), raw)
        .instrument(tracing::info_span!("rate_limit.check"))
        .await?;
    Ok(checked.access)
}

async fn admit_access(
    state: &AppState,
    auth: &AuthContext,
    model: &str,
    raw: Option<&Value>,
) -> Result<ModelAccess, LvError> {
    auth.note.record_request(model, raw, end_user_of(auth, raw));
    auth.check_model(model)?;
    // An auto-router's own name has no price; the model it chooses is checked once it is chosen.
    let routed = state.auto_routers.as_ref().is_some_and(|r| r.is_router(model));
    if !routed && state.engine.blocks_unpriced() && !state.engine.is_priced(&auth.model_access().route(model)) {
        return Err(LvError::bad_request(format!(
            "model `{model}` has no known price, and this gateway refuses unpriced models"
        ))
        .with_param("model"));
    }
    let named_fallbacks: Vec<&str> = raw
        .and_then(|r| r.get("fallbacks"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for fallback in &named_fallbacks {
        auth.check_model(fallback).map_err(|e| e.with_param("fallbacks"))?;
    }
    let end_user = end_user_of(auth, raw).filter(|u| !u.is_empty());
    for path in &auth.enforced_params {
        let present = raw.is_some_and(|r| param_present(r, path)) || (path == "user" && end_user.is_some());
        if !present {
            return Err(LvError::bad_request(format!("this key requires `{path}` on every request")).with_param(path));
        }
    }
    let access = auth.model_access();
    let (Some(user), Some(store)) = (end_user, &state.store) else {
        return Ok(access);
    };
    if user.len() > 256 {
        return Err(LvError::bad_request("the end user id is limited to 256 bytes").with_param("user"));
    }
    let key = (auth.organization_id, user.to_string());
    let gate = match state.auth_cache.get_customer(&key, state.key_cache_ttl) {
        Some(gate) => gate,
        None => {
            let generation = state.auth_cache.generation();
            let found = store.find_customer(auth.organization_id, user).await.map_err(|e| {
                tracing::error!(error = %e, "customer lookup failed");
                LvError::new(ErrorKind::ServiceUnavailable, "authorization is temporarily unavailable")
            })?;
            let found = match found {
                None if state.customers.auto_create => {
                    let c = &state.customers;
                    let new = store
                        .ensure_customer(auth.organization_id, user, &c.default_models, &c.default_regions)
                        .await
                        .map_err(|e| {
                            tracing::error!(error = %e, "cannot record a new customer");
                            LvError::new(ErrorKind::ServiceUnavailable, "authorization is temporarily unavailable")
                        })?;
                    Some(new)
                }
                other => other,
            };
            let gate = match found {
                Some(c) => {
                    let models = store.expand_model_list(&c.models).await.map_err(lookup_failed)?;
                    Some(CustomerGate { blocked: c.blocked, models, regions: c.allowed_regions })
                }
                None => None,
            };
            state.auth_cache.put_customer(generation, key, gate.clone());
            gate
        }
    };
    let Some(gate) = gate else {
        return Ok(access);
    };
    if gate.blocked {
        return Err(LvError::new(ErrorKind::PermissionDenied, "this end user is blocked").with_param("user"));
    }
    let access = access.and(gate.models).in_regions(gate.regions);
    let denied = |m: &str| LvError::new(ErrorKind::PermissionDenied, format!("this end user may not use model `{m}`"));
    if !access.allows(model) {
        return Err(denied(model).with_param("model"));
    }
    if let Some(fallback) = named_fallbacks.iter().find(|f| !access.allows(f)) {
        return Err(denied(fallback).with_param("fallbacks"));
    }
    Ok(access)
}

/// Accepts the header styles used by the major client SDKs, then any the deployment configured.
pub(crate) fn presented_key<'a>(headers: &'a HeaderMap, configured: &[String]) -> Option<&'a str> {
    if let Some(v) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        if v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") {
            return Some(v[7..].trim());
        }
        // AWS clients (Bedrock pass-through) sign with an access key, and the key is sent as its id:
        // `AWS4-HMAC-SHA256 Credential=<key>/<date>/<region>/<service>/aws4_request, ...`. Their
        // signature is not checked: the key alone is what is presented, as with a bearer token.
        if let Some(rest) = v.strip_prefix("AWS4-HMAC-SHA256 ")
            && let Some(credential) = rest.split(',').find_map(|p| p.trim().strip_prefix("Credential="))
            && let Some((key, _)) = credential.split_once('/')
            && !key.is_empty()
        {
            return Some(key);
        }
    }
    ["x-api-key", "api-key", "x-goog-api-key"]
        .into_iter()
        .chain(configured.iter().map(String::as_str))
        .find_map(|h| headers.get(h).and_then(|v| v.to_str().ok()).map(str::trim))
        .or_else(|| crate::realtime::key_in_protocols(headers))
}

/// Google clients may send the key as a `key` query parameter.
pub(crate) fn query_key(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|kv| kv.strip_prefix("key=")).map(String::from)
}

/// Compares in time independent of where the inputs differ.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Resolves a presented credential to an [`AuthContext`].
pub(crate) async fn authenticate(
    state: &AppState,
    presented: &str,
    asked: Option<&crate::plugins::Asked>,
) -> Result<AuthContext, LvError> {
    if let Some(master) = &state.master_key
        && constant_time_eq(presented.as_bytes(), master.as_bytes())
    {
        return Ok(AuthContext::master());
    }
    let invalid = || LvError::new(ErrorKind::Authentication, "invalid API key");
    let (Some(store), Some(pepper)) = (&state.store, &state.key_pepper) else {
        return Err(invalid());
    };
    if !keys::is_virtual_key(presented) {
        // A plugin decides on credentials of its own, except a JWT that the gateway verifies, and
        // anything that looks like one of our keys, which must not go anywhere.
        if let Some(plugin) = state.plugins.as_ref().and_then(|p| p.auth())
            && !presented.starts_with("sk-lv-")
            && !(state.jwt.is_some() && crate::plugins::looks_like_jwt(presented))
        {
            return crate::plugins::authenticate(state, plugin, presented, asked).await;
        }
        // Anything shaped like a key of ours is a wrong key: it must not go to an identity provider.
        if presented.starts_with("sk-") {
            return Err(invalid());
        }
        return crate::external::authenticate(state, presented).await;
    }
    let hash = keys::hash(pepper, presented);
    let generation = state.auth_cache.generation();
    if let Some(cached) = state.auth_cache.get(&hash, state.key_cache_ttl) {
        return cached;
    }
    let shared = crate::auth_l2::lookup(state, &hash).await;
    let row = match shared.row {
        Some(row) => Some(row),
        None => match store.find_key_for_auth(&hash).await {
            Ok(Some(row)) => {
                let row = expand_row(store, row).await?;
                crate::auth_l2::store(state, &hash, &row, shared.epoch);
                Some(row)
            }
            Ok(None) => None,
            Err(e) => return Err(lookup_failed(e)),
        },
    };
    let resolved = row.map_or_else(|| Err(invalid()), context_from_row);
    if let Ok(ctx) = &resolved {
        touch(store, ctx.key_id);
    }
    state.auth_cache.put(generation, hash, resolved.clone());
    resolved
}

/// Notes a key's use, without holding up the request.
fn touch(store: &Store, key: Option<Uuid>) {
    if let Some(id) = key {
        let store = store.clone();
        tokio::spawn(async move {
            let _ = store.touch_key(id).await;
        });
    }
}

/// Adds the routing settings' aliases to a caller's own, which win where both name the same model.
fn with_global_aliases(state: &AppState, ctx: &mut AuthContext) {
    let global = state.engine.model_aliases();
    if global.to.is_empty() {
        return;
    }
    if ctx.aliases.is_empty() {
        ctx.aliases = global.to.clone();
        return;
    }
    let mut merged = (*global.to).clone();
    merged.extend(ctx.aliases.iter().map(|(k, v)| (k.clone(), v.clone())));
    ctx.aliases = Arc::new(merged);
}

pub(crate) async fn require_key(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let ip = request_ip(&state, peer, req.headers());
    let denied = || LvError::new(ErrorKind::PermissionDenied, "requests from this address are not allowed");
    let failed = |reason: &str| {
        if let Some(metrics) = &state.metrics {
            metrics.auth_failed(reason);
        }
    };
    if !ip_allowed(&state.allowed_ips, ip) {
        failed("address");
        return ApiError(denied()).into_response();
    }
    if state.master_key.is_none() && state.store.is_none() {
        let mut ctx = AuthContext::master();
        with_global_aliases(&state, &mut ctx);
        req.extensions_mut().insert(Arc::new(ctx));
        return next.run(req).await;
    }
    let from_query = query_key(req.uri().query());
    let presented = presented_key(req.headers(), &state.key_headers).map(String::from).or(from_query);
    let outcome = match presented {
        Some(presented) => {
            let asked = crate::plugins::Asked {
                method: req.method().to_string(),
                path: req.uri().path().to_string(),
                client_ip: ip.map(|ip| ip.to_string()),
            };
            authenticate(&state, &presented, Some(&asked)).instrument(tracing::info_span!("auth")).await
        }
        None => {
            let (headers, path, method) = (req.headers().clone(), req.uri().path().to_string(), req.method().clone());
            match no_bearer_identity(&state, peer, &headers, &path, &method).await {
                Ok(Some(ctx)) => Ok(ctx),
                Ok(None) => {
                    Err(LvError::new(ErrorKind::Authentication, "missing API key: send `Authorization: Bearer <key>`"))
                }
                Err(response) => {
                    failed("identity");
                    return *response;
                }
            }
        }
    };
    match outcome {
        Ok(mut ctx) => {
            if !ip_allowed(&ctx.allowed_ips, ip) {
                failed("address");
                return ApiError(denied()).into_response();
            }
            ctx.note = Arc::default();
            ctx.end_user = state.end_user_headers.iter().find_map(|h| {
                req.headers()
                    .get(h)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
            });
            with_global_aliases(&state, &mut ctx);
            req.extensions_mut().insert(Arc::new(ctx));
            next.run(req).await
        }
        Err(e) => {
            failed("credential");
            ApiError(e).into_response()
        }
    }
}

/// Identities that come without a bearer token: headers from a trusted proxy, and dashboard
/// sessions, which reach the management API only.
async fn no_bearer_identity(
    state: &AppState,
    peer: Option<IpAddr>,
    headers: &HeaderMap,
    path: &str,
    method: &Method,
) -> Result<Option<AuthContext>, Box<Response>> {
    if let Some(cfg) = &state.trusted_header {
        let from_proxy = peer.is_some_and(|p| state.trusted_proxies.iter().any(|c| c.contains(p)));
        if from_proxy && let Some(outcome) = crate::external::from_headers(state, cfg, headers).await {
            return outcome.map(Some).map_err(|e| Box::new(ApiError(e).into_response()));
        }
    }
    if !path.starts_with("/admin/") {
        return Ok(None);
    }
    let found = crate::session::current(state, headers).await.map_err(|p| Box::new(p.into_response()))?;
    let Some((token, session)) = found else {
        return Ok(None);
    };
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        crate::session::check_csrf(state, headers, &token).map_err(|p| Box::new(p.into_response()))?;
    }
    Ok(Some(AuthContext {
        is_master: false,
        user_id: Some(session.user_id),
        allowed_models: Some(vec![]),
        scopes: vec!["admin".into()],
        valid_until: Some(session.expires_at),
        mapped_grants: session.grants,
        ..AuthContext::master()
    }))
}

/// A key's and its team's `store_bodies` together. `off` on either wins, so a team that keeps
/// nothing cannot have a key of its own keep things, and a key that wants nothing kept is obeyed.
pub(crate) fn bodies_setting(key: Option<&str>, team: Option<&str>) -> Option<bool> {
    let said = [key, team];
    if said.contains(&Some("off")) {
        Some(false)
    } else if said.contains(&Some("on")) {
        Some(true)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_on_either_the_key_or_its_team_wins() {
        assert_eq!(bodies_setting(None, None), None);
        assert_eq!(bodies_setting(Some("default"), Some("default")), None);
        assert_eq!(bodies_setting(Some("on"), None), Some(true));
        assert_eq!(bodies_setting(Some("default"), Some("on")), Some(true));
        assert_eq!(bodies_setting(Some("on"), Some("off")), Some(false));
        assert_eq!(bodies_setting(Some("off"), Some("on")), Some(false));
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn extracts_keys_from_all_supported_headers() {
        let none: &[String] = &[];
        assert_eq!(presented_key(&headers(&[("authorization", "Bearer sk-1")]), none), Some("sk-1"));
        assert_eq!(presented_key(&headers(&[("authorization", "bearer  sk-2 ")]), none), Some("sk-2"));
        assert_eq!(presented_key(&headers(&[("x-api-key", "sk-3")]), none), Some("sk-3"));
        assert_eq!(presented_key(&headers(&[("api-key", "sk-4")]), none), Some("sk-4"));
        assert_eq!(presented_key(&headers(&[("x-goog-api-key", "sk-5")]), none), Some("sk-5"));
        assert_eq!(presented_key(&headers(&[("authorization", "Basic abc")]), none), None);
        let aws = "AWS4-HMAC-SHA256 Credential=sk-7/20260101/us-east-1/bedrock/aws4_request, SignedHeaders=host, Signature=ab";
        assert_eq!(presented_key(&headers(&[("authorization", aws)]), none), Some("sk-7"));
        let no_key = "AWS4-HMAC-SHA256 Credential=/20260101/us-east-1/bedrock/aws4_request";
        assert_eq!(presented_key(&headers(&[("authorization", no_key)]), none), None);
        assert_eq!(presented_key(&HeaderMap::new(), none), None);
        let custom = ["x-my-key".to_string()];
        assert_eq!(presented_key(&headers(&[("x-my-key", "sk-6")]), none), None);
        assert_eq!(presented_key(&headers(&[("x-my-key", "sk-6")]), &custom), Some("sk-6"));
    }

    #[test]
    fn client_address_ignores_forwarding_from_untrusted_peers() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let trusted: Vec<Cidr> = vec!["10.0.0.0/8".parse().unwrap()];
        // A direct client cannot claim another address.
        assert_eq!(client_ip(Some(ip("203.0.113.9")), &["1.1.1.1"], &trusted), Some(ip("203.0.113.9")));
        // Through a trusted proxy: the right-most untrusted hop, not what the client wrote on the left.
        assert_eq!(client_ip(Some(ip("10.0.0.1")), &["1.1.1.1, 203.0.113.9"], &trusted), Some(ip("203.0.113.9")));
        assert_eq!(
            client_ip(Some(ip("10.0.0.1")), &["1.1.1.1, 203.0.113.9, 10.0.0.2"], &trusted),
            Some(ip("203.0.113.9"))
        );
        assert_eq!(client_ip(Some(ip("10.0.0.1")), &["1.1.1.1", "203.0.113.9"], &trusted), Some(ip("203.0.113.9")));
        // Garbage stops the walk at the last address that can be believed.
        assert_eq!(client_ip(Some(ip("10.0.0.1")), &["junk"], &trusted), Some(ip("10.0.0.1")));
        assert_eq!(client_ip(Some(ip("10.0.0.1")), &[], &trusted), Some(ip("10.0.0.1")));
        assert_eq!(client_ip(None, &[], &trusted), None);
        // An unknown address fails an allow-list but not the absence of one.
        assert!(ip_allowed(&[], None) && !ip_allowed(&trusted, None));
    }

    #[test]
    fn cached_keys_do_not_outlive_their_validity_or_a_clear() {
        let cache = AuthCache::default();
        let ttl = Duration::from_secs(300);
        let expired =
            AuthContext { valid_until: Some(Utc::now() - chrono::Duration::seconds(1)), ..AuthContext::master() };
        cache.put(cache.generation(), b"old".to_vec(), Ok(expired));
        assert!(cache.get(b"old", ttl).is_none(), "an expired key is looked up again");
        cache.put(cache.generation(), b"live".to_vec(), Ok(AuthContext::master()));
        assert!(cache.get(b"live", ttl).is_some());
        // A lookup that began before a change must not store its stale result after it.
        let started = cache.generation();
        cache.clear();
        cache.put(started, b"stale".to_vec(), Ok(AuthContext::master()));
        assert!(cache.get(b"stale", ttl).is_none() && cache.get(b"live", ttl).is_none());
    }

    #[test]
    fn required_parameters_and_end_users() {
        let raw = serde_json::json!({"user": "u1", "metadata": {"trace": {"id": "t"}, "gone": null}});
        assert!(param_present(&raw, "user") && param_present(&raw, "metadata.trace.id"));
        assert!(!param_present(&raw, "metadata.gone") && !param_present(&raw, "metadata.trace.other"));
        let plain = AuthContext::master();
        assert_eq!(end_user_of(&plain, Some(&raw)), Some("u1"));
        let anthropic = serde_json::json!({"metadata": {"user_id": "u2"}});
        assert_eq!(end_user_of(&plain, Some(&anthropic)), Some("u2"));
        let header = AuthContext { end_user: Some("h".into()), ..AuthContext::master() };
        assert_eq!(end_user_of(&header, Some(&raw)), Some("h"), "the header wins");
    }

    #[test]
    fn aliases_are_checked_by_what_they_lead_to() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let aliases: HashMap<String, String> =
            [("fast".to_string(), "gpt".to_string()), ("sneaky".to_string(), "claude".to_string())].into();
        let ctx =
            AuthContext { allowed_models: Some(s(&["gpt"])), aliases: Arc::new(aliases), ..AuthContext::master() };
        assert!(ctx.can_use_model("fast") && ctx.can_use_model("gpt"));
        assert!(!ctx.can_use_model("sneaky"), "an alias does not widen the allow-list");
        let access = ctx.model_access();
        assert_eq!(access.route("fast"), "gpt");
        assert!(access.allows("fast") && !access.allows("sneaky"));
    }

    #[test]
    fn team_models_are_reached_only_by_their_team_and_plain_name() {
        let team = Uuid::now_v7();
        let names: HashSet<String> = ["mine".to_string()].into();
        let ctx = AuthContext {
            is_master: false,
            team_id: Some(team),
            team_models: Arc::new(names),
            ..AuthContext::master()
        };
        let own = lv_router::private_group(team, "mine");
        let other = lv_router::private_group(Uuid::now_v7(), "mine");
        let access = ctx.model_access();
        assert_eq!(access.route("mine"), own, "the plain name goes to the team's own group");
        assert!(access.reaches_private(&own) && !access.reaches_private(&other));
        assert!(!ctx.can_use_model(&own) && !ctx.can_use_model(&other), "the internal name is never accepted");
        assert!(!access.allows(&other));
        assert!(!AuthContext::master().model_access().reaches_private(&own), "not even the master key");
        let outsider = AuthContext { team_id: Some(Uuid::now_v7()), ..AuthContext::master() };
        assert_eq!(outsider.model_access().route("mine"), "mine", "another team's callers get no such name");
    }

    #[test]
    fn query_keys() {
        assert_eq!(query_key(Some("alt=sse&key=sk-9")).as_deref(), Some("sk-9"));
        assert_eq!(query_key(Some("alt=sse")), None);
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn model_allow_lists_intersect_with_wildcards() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(intersect(&[&[], &[]]), None);
        assert_eq!(intersect(&[&s(&["gpt", "claude"]), &[], &s(&["gpt"])]), Some(s(&["gpt"])));
        assert_eq!(intersect(&[&s(&["openai/gpt-4o"]), &s(&["openai/*"])]), Some(s(&["openai/gpt-4o"])));
        assert_eq!(intersect(&[&s(&["gpt"]), &s(&["claude"])]), Some(vec![]));
        let ctx = AuthContext { allowed_models: Some(s(&["openai/*", "claude"])), ..AuthContext::master() };
        assert!(ctx.can_use_model("openai/gpt-4o") && ctx.can_use_model("claude") && !ctx.can_use_model("gemini"));
    }
}
