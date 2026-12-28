//! Looking after the response cache, and what it should do for a team or a project.
//!
//! The backend itself is set in the configuration file, and these routes work on the one running.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use lv_cache::{namespace_of_key, valid_key};
use lv_store::{CachePolicyValues, Store};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, audit_scope, budgets::authority, keys::key_res, no_content, ok};
use lv_config::CacheConfig;

use crate::{AppState, cache::ResponseCache};

type St = State<Arc<AppState>>;

/// Most keys one request may remove.
const MOST_KEYS: usize = 1000;

fn cache_of(st: &AppState) -> Result<Arc<ResponseCache>, Problem> {
    st.cache.get().ok_or_else(|| Problem::invalid("the response cache is not enabled"))
}

/// Says only that the backend failed, the detail going to the log.
fn unavailable(e: lv_cache::CacheError) -> Problem {
    tracing::warn!(error = %e, "the response cache's backend failed");
    Problem::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "cache_unavailable",
        "the response cache's backend failed",
    )
}

pub(crate) const HIDDEN: &str = "(hidden)";

/// A URL without whatever credentials it carries.
pub(crate) fn without_credentials(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() => {
            // A query can carry a password too, for clients that take one there.
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            format!("{} (credentials hidden)", parsed.as_str().trim_end_matches('/'))
        }
        Ok(parsed) => parsed.as_str().trim_end_matches('/').to_string(),
        Err(_) => HIDDEN.to_string(),
    }
}

/// Settings as they may be shown and audited: every key, token and password hidden.
pub(crate) fn redacted(c: &CacheConfig) -> Value {
    let mut out = serde_json::to_value(c).unwrap_or(Value::Null);
    let hide = |value: &mut Value, fields: &[&str]| {
        for field in fields {
            if let Some(v) = value.get_mut(*field).filter(|v| !v.is_null()) {
                *v = Value::String(HIDDEN.into());
            }
        }
    };
    if let Some(url) = c.redis_url.as_deref() {
        out["redis_url"] = Value::String(without_credentials(url));
    }
    if let Some(redis) = &c.redis {
        out["redis"]["urls"] = redis.urls.iter().map(|u| Value::String(without_credentials(u))).collect();
        hide(&mut out["redis"], &["password"]);
    }
    if out.get("s3").is_some_and(|v| !v.is_null()) {
        hide(&mut out["s3"], &["secret_access_key", "session_token"]);
    }
    if out.get("azure").is_some_and(|v| !v.is_null()) {
        hide(&mut out["azure"], &["access_key", "sas_token"]);
    }
    out
}

pub(crate) async fn settings(State(st): St, p: Principal) -> ApiResult {
    p.require("cache:read", "cache:read", Res::Instance)?;
    let mut view = match st.cache.get() {
        Some(cache) => {
            let mut view = redacted(cache.config());
            view["backend_name"] = json!(cache.backend().name());
            view
        }
        None => json!({"enabled": false}),
    };
    view["source"] = json!(if st.cache.set_at_runtime() { "runtime" } else { "file" });
    if let Some(store) = &st.store
        && st.cache.set_at_runtime()
        && let Ok(Some(saved)) = store.cache_settings().await
    {
        view["updated_by"] = json!(saved.updated_by);
        view["updated_at"] = json!(saved.updated_at);
    }
    ok(view)
}

/// Settings from a request body, checked as the configuration file's are.
fn settings_from(st: &AppState, body: Value) -> Result<CacheConfig, Problem> {
    let settings: CacheConfig =
        serde_json::from_value(body).map_err(|e| Problem::invalid(format!("not cache settings: {e}")))?;
    let problems = settings.check(st.cache.config());
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    Ok(settings)
}

/// Writes, reads back and removes an entry, which shows a backend can be used and not only reached.
async fn round_trip(backend: &Arc<dyn lv_cache::CacheBackend>, request_id: &str) -> Result<Value, Problem> {
    let key =
        format!("test-{}/{}", request_id.replace(|c: char| !c.is_ascii_alphanumeric(), ""), Uuid::now_v7().simple());
    let wrote = b"llmvega cache test".to_vec();
    let started = std::time::Instant::now();
    backend.put(&key, wrote.clone(), std::time::Duration::from_secs(60)).await.map_err(unavailable)?;
    let read = backend.get(&key).await.map_err(unavailable)?;
    backend.delete(&key).await.map_err(unavailable)?;
    Ok(json!({
        "backend": backend.name(),
        "ok": read.as_deref() == Some(wrote.as_slice()),
        "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
    }))
}

/// Without a body, tries the backend in use. With settings in the body, opens and tries the backend
/// they describe, without saving or using them.
pub(crate) async fn test(State(st): St, p: Principal, body: axum::body::Bytes) -> ApiResult {
    p.require("cache:write", "cache:read", Res::Instance)?;
    if body.is_empty() {
        let cache = cache_of(&st)?;
        return ok(round_trip(cache.backend(), &p.request_id).await?);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|e| Problem::invalid(format!("not JSON: {e}")))?;
    let settings = settings_from(&st, body)?;
    let backend = crate::cache::open_backend(st.cache.config(), &settings).await.map_err(|e| {
        tracing::warn!(error = %e, "cannot open the response cache's backend");
        Problem::invalid("cannot open that backend; the log says why")
    })?;
    ok(round_trip(&backend, &p.request_id).await?)
}

/// Replaces the configuration file's cache settings with these, on every instance, once the backend
/// they name has been opened and tried. They are kept sealed, since they carry its credentials.
pub(crate) async fn put_settings(State(st): St, p: Principal, Json(body): Json<Value>) -> ApiResult {
    p.require("cache:write", "cache:read", Res::Instance)?;
    let (Some(store), Some(keyring)) = (&st.store, &st.keyring) else {
        return Err(Problem::invalid(
            "settings changed at run time need a database and `auth.key_pepper` or `secrets`",
        ));
    };
    let settings = settings_from(&st, body)?;
    let cache = crate::cache::build(st.cache.config(), &settings).await.map_err(|e| {
        tracing::warn!(error = %e, "cannot open the response cache's backend");
        Problem::invalid("cannot open that backend; the log says why")
    })?;
    // A backend these settings cannot use is a fault in the settings, not an outage.
    if let Some(cache) = &cache {
        round_trip(cache.backend(), &p.request_id)
            .await
            .map_err(|_| Problem::invalid("that backend could not write and read back an entry; the log says why"))?;
    }
    let plain = serde_json::to_vec(&settings).map_err(|_| Problem::invalid("cannot save these settings"))?;
    let sealed = keyring
        .seal(crate::runtime::CACHE_SETTINGS_CONTEXT, &plain)
        .ok_or_else(|| Problem::invalid("cannot seal these settings"))?;
    store.put_cache_settings(&p.actor(), &sealed, redacted(&settings)).await?;
    st.cache.set(cache, Some(sealed));
    crate::forget_cached_limits(&st);
    settings_view(&st).await
}

/// Goes back to the configuration file's settings, on every instance.
pub(crate) async fn delete_settings(State(st): St, p: Principal) -> ApiResult {
    p.require("cache:write", "cache:read", Res::Instance)?;
    let s = p.db()?;
    if !s.delete_cache_settings(&p.actor()).await? {
        return Err(Problem::not_found());
    }
    let cfg = st.cache.config();
    match crate::cache::build(cfg, &cfg.cache).await {
        Ok(cache) => st.cache.set(cache, None),
        Err(e) => {
            tracing::error!(error = %e, "cannot open the configuration file's response cache; the one in use stays")
        }
    }
    no_content()
}

async fn settings_view(st: &Arc<AppState>) -> ApiResult {
    let mut view = st.cache.get().map_or_else(|| json!({"enabled": false}), |c| redacted(c.config()));
    view["source"] = json!("runtime");
    ok(view)
}

pub(crate) async fn ping(State(st): St, p: Principal) -> ApiResult {
    p.require("cache:read", "cache:read", Res::Instance)?;
    let cache = cache_of(&st)?;
    cache.backend().ping().await.map_err(unavailable)?;
    ok(json!({"backend": cache.backend().name(), "ok": true}))
}

pub(crate) async fn redis_info(State(st): St, p: Principal) -> ApiResult {
    p.require("cache:read", "cache:read", Res::Instance)?;
    let cache = cache_of(&st)?;
    match cache.backend().info().await.map_err(unavailable)? {
        Some(info) => ok(info),
        None => Err(Problem::invalid("the response cache's backend is not Redis")),
    }
}

/// Who answers for a namespace: a team's or a key's belongs to them, and anything else to the instance.
async fn namespace_authority(s: &Store, namespace: &str) -> Result<Res, Problem> {
    let id = |text: &str| text.parse::<Uuid>().map_err(|_| Problem::not_found());
    if let Some(team) = namespace.strip_prefix("team-") {
        let team = s.get_team(id(team)?).await?;
        return Ok(Res::Team { org: team.organization_id, team: team.id });
    }
    if let Some(key) = namespace.strip_prefix("key-") {
        return Ok(key_res(&s.get_key(id(key)?).await?));
    }
    Ok(Res::Instance)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteBody {
    /// As given in `x-llmvega-cache-key`.
    keys: Option<Vec<String>>,
    /// Everything under one: `team-<id>`, `key-<id>`, `user-<id>`, `master` or `shared`.
    namespace: Option<String>,
}

pub(crate) async fn delete(State(st): St, p: Principal, Json(b): Json<DeleteBody>) -> ApiResult {
    let cache = cache_of(&st)?;
    let s = p.db()?;
    let backend = cache.backend();
    let mut removed = 0;
    match (b.keys, b.namespace) {
        (Some(keys), None) => {
            if keys.len() > MOST_KEYS {
                return Err(Problem::invalid(format!("at most {MOST_KEYS} keys at a time")));
            }
            for key in &keys {
                if !valid_key(key) {
                    return Err(Problem::invalid(format!("`{key}` is not a cache key")));
                }
            }
            // All or nothing, checked before anything is removed.
            let mut places = Vec::with_capacity(keys.len());
            for key in &keys {
                let namespace = namespace_of_key(key).unwrap_or_default();
                let res = namespace_authority(s, namespace).await?;
                p.require("cache:write", "cache:read", res)?;
                places.push(res);
            }
            for key in &keys {
                removed += u64::from(backend.delete(key).await.map_err(unavailable)?);
            }
            let place = places.first().copied().map_or((None, None), audit_scope);
            s.record_cache_removal(&p.actor(), "keys", removed, place).await?;
        }
        (None, Some(namespace)) => {
            // A sub-namespace is hashed, so what can be named here is the whole of a tenant's.
            if namespace.is_empty() || !lv_cache::valid_prefix(&namespace) || namespace.contains('.') {
                return Err(Problem::invalid(format!("`{namespace}` is not a cache namespace")));
            }
            let res = namespace_authority(s, &namespace).await?;
            p.require("cache:write", "cache:read", res)?;
            removed = backend.delete_prefix(&namespace).await.map_err(unavailable)?;
            s.record_cache_removal(&p.actor(), &namespace, removed, audit_scope(res)).await?;
        }
        _ => return Err(Problem::invalid("name either `keys` or `namespace`")),
    }
    ok(json!({"removed": removed}))
}

pub(crate) async fn flush_all(State(st): St, p: Principal) -> ApiResult {
    p.require("cache:write", "cache:read", Res::Instance)?;
    let cache = cache_of(&st)?;
    let removed = cache.backend().delete_prefix("").await.map_err(unavailable)?;
    if let Some(s) = &st.store {
        s.record_cache_removal(&p.actor(), "everything", removed, (None, None)).await?;
    }
    ok(json!({"removed": removed}))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyBody {
    /// Left out, what applies from further out does.
    enabled: Option<bool>,
    /// `default_on`, or `default_off` to cache only what asks with `use-cache`.
    mode: Option<String>,
    ttl_secs: Option<i64>,
}

fn scope_type(text: &str) -> Result<&'static str, Problem> {
    match text {
        "team" => Ok("team"),
        "project" => Ok("project"),
        _ => Err(Problem::invalid("a cache policy applies to a `team` or a `project`")),
    }
}

/// Who sets a policy: as with budgets, a team's is set from outside the team, and a project's by its team.
async fn setter_of(s: &Store, st: &AppState, scope: &str, id: Uuid) -> Result<Res, Problem> {
    let (res, _) = authority(s, st, scope, &id.to_string(), None).await?;
    Ok(res)
}

/// Where a policy can be seen: in the team it falls in, and further out.
async fn seen_in(s: &Store, st: &AppState, scope: &str, id: Uuid) -> Result<Res, Problem> {
    if scope == "team" {
        let team = s.get_team(id).await?;
        return Ok(Res::Team { org: team.organization_id, team: team.id });
    }
    setter_of(s, st, scope, id).await
}

/// Refuses in a way that says no more than the caller could already see.
async fn may_set(s: &Store, st: &AppState, p: &Principal, scope: &str, id: Uuid) -> Result<Res, Problem> {
    let res = setter_of(s, st, scope, id).await?;
    if p.has("cache:write", res) {
        return Ok(res);
    }
    if p.has("cache:read", seen_in(s, st, scope, id).await?) {
        return Err(Problem::forbidden("set this cache policy (cache:write)"));
    }
    Err(Problem::not_found())
}

async fn readable(s: &Store, p: &Principal, st: &AppState, scope: &str, id: Uuid) -> Result<(), Problem> {
    if p.has("cache:read", seen_in(s, st, scope, id).await?) { Ok(()) } else { Err(Problem::not_found()) }
}

pub(crate) async fn put_policy(
    State(st): St,
    p: Principal,
    Path((scope, id)): Path<(String, Uuid)>,
    Json(b): Json<PolicyBody>,
) -> ApiResult {
    let s = p.db()?;
    let scope = scope_type(&scope)?;
    let res = may_set(s, &st, &p, scope, id).await?;
    if let Some(mode) = &b.mode
        && !["default_on", "default_off"].contains(&mode.as_str())
    {
        return Err(Problem::invalid("`mode` is default_on or default_off"));
    }
    if let Some(ttl) = b.ttl_secs {
        let most = st.cache.get().map_or(i64::MAX, |c| i64::try_from(c.config().max_ttl_secs).unwrap_or(i64::MAX));
        if ttl <= 0 || ttl > most {
            return Err(Problem::invalid(format!("`ttl_secs` must be positive and at most {most}")));
        }
    }
    let values = CachePolicyValues { enabled: b.enabled, mode: b.mode, ttl_secs: b.ttl_secs };
    // The row is placed where the team is, so that those who can see the team can see it.
    let place = match (scope, res) {
        ("team", _) => {
            let team = s.get_team(id).await?;
            (team.organization_id, Some(team.id))
        }
        (_, res) => audit_scope(res),
    };
    let row = s.put_cache_policy(&p.actor(), (scope, id), &values, place).await?;
    crate::forget_cached_limits(&st);
    ok(row)
}

pub(crate) async fn get_policy(State(st): St, p: Principal, Path((scope, id)): Path<(String, Uuid)>) -> ApiResult {
    let s = p.db()?;
    let scope = scope_type(&scope)?;
    readable(s, &p, &st, scope, id).await?;
    match s.cache_policy(scope, id).await? {
        Some(row) => ok(row),
        None => Err(Problem::not_found()),
    }
}

pub(crate) async fn list_policies(p: Principal) -> ApiResult {
    if !p.key_allows("cache:read") {
        return Err(Problem::forbidden("read cache policies with this key"));
    }
    let rows = p.db()?.list_cache_policies().await?;
    let place = |row: &lv_store::CachePolicy| match (row.team_id, row.organization_id) {
        (Some(team), org) => Res::Team { org, team },
        (None, Some(org)) => Res::Org(org),
        (None, None) => Res::Instance,
    };
    let data: Vec<Value> = rows
        .into_iter()
        .filter(|row| p.has("cache:read", place(row)))
        .filter_map(|row| serde_json::to_value(row).ok())
        .collect();
    ok(json!({"data": data}))
}

pub(crate) async fn delete_policy(State(st): St, p: Principal, Path((scope, id)): Path<(String, Uuid)>) -> ApiResult {
    let s = p.db()?;
    let scope = scope_type(&scope)?;
    let res = may_set(s, &st, &p, scope, id).await?;
    if !s.delete_cache_policy(&p.actor(), (scope, id), audit_scope(res)).await? {
        return Err(Problem::not_found());
    }
    crate::forget_cached_limits(&st);
    no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_shown_without_secrets() {
        let settings: CacheConfig = serde_json::from_value(json!({
            "enabled": true,
            "redis_url": "redis://user:url-password@cache:6379/0?password=query-password",
            "redis": {"mode": "sentinel", "urls": ["redis://:sentinel-password@s1:26379"], "master_name": "m", "password": "master-password"},
            "s3": {"bucket": "b", "region": "r", "access_key_id": "AKID", "secret_access_key": "s3-secret", "session_token": "s3-token"},
            "azure": {"account": "a", "container": "c", "access_key": "azure-key", "sas_token": "sig=azure-sas"},
        }))
        .unwrap();
        let shown = redacted(&settings).to_string();
        for secret in [
            "url-password",
            "query-password",
            "sentinel-password",
            "master-password",
            "s3-secret",
            "s3-token",
            "azure-key",
            "azure-sas",
        ] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        // What is not secret stays, so that it can be checked.
        for kept in ["cache:6379", "s1:26379", "AKID", "\"bucket\":\"b\"", "\"account\":\"a\""] {
            assert!(shown.contains(kept), "{kept} not in {shown}");
        }
    }
}
