//! Virtual keys: create (the secret is returned once), list, read, update, rotate, block and
//! delete. A key is scoped to a project, team, organization or (instance-wide) to nothing; its
//! models must sit within every enclosing scope's allow-list.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Duration, Utc};
use lv_store::{ApiKey, KeyFilter, KeyPatch, KeyRotation, KeySort, NewKeyRow, PERMISSIONS, Store, Visibility, keys};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, batch_response, body_tagged, check_batch_size, metadata_or_empty,
    no_content, paged, parse_duration, tagged, validate_models,
};
use crate::AppState;

type St = State<Arc<AppState>>;

const MAX_GRACE_SECS: u64 = 7 * 24 * 3600;
const MIN_ROTATION_SECS: i64 = 3600;
const MAX_EXPIRY_SECS: i64 = 100 * 365 * 86400;

pub(crate) fn key_res(k: &ApiKey) -> Res {
    match (k.project_id, k.team_id, k.organization_id) {
        (Some(project), Some(team), org) => Res::Project { org, team, project },
        (None, Some(team), org) => Res::Team { org, team },
        (None, None, Some(org)) => Res::Org(org),
        _ => Res::Instance,
    }
}

pub(crate) fn is_own(p: &Principal, k: &ApiKey) -> bool {
    p.user_id().is_some() && k.user_id == p.user_id()
}

/// The allow-lists of every scope enclosing a key.
async fn ceilings(
    s: &Store,
    org: Option<Uuid>,
    team: Option<Uuid>,
    project: Option<Uuid>,
) -> Result<Vec<(&'static str, Vec<String>)>, Problem> {
    let mut out = vec![];
    if let Some(id) = project {
        out.push(("project", s.get_project(id).await?.models));
    }
    if let Some(id) = team {
        out.push(("team", s.get_team(id).await?.models));
    }
    if let Some(id) = org {
        out.push(("organization", s.get_org(id).await?.models));
    }
    Ok(out)
}

async fn check_models(s: &Store, models: &[String], ceilings: &[(&'static str, Vec<String>)]) -> Result<(), Problem> {
    let parents: Vec<(&str, &[String])> = ceilings.iter().map(|(w, m)| (*w, m.as_slice())).collect();
    validate_models(s, models, &parents).await
}

fn pepper(st: &AppState) -> Result<&[u8], Problem> {
    st.key_pepper.as_deref().ok_or_else(|| Problem::invalid("`auth.key_pepper` is not configured"))
}

/// A key together with its secret, which only the create and rotate responses carry.
#[derive(Serialize, JsonSchema)]
pub(crate) struct KeyWithSecret {
    #[serde(flatten)]
    pub(crate) record: ApiKey,
    /// Shown once; it cannot be retrieved again.
    pub(crate) key: String,
}

/// Owners may manage their own keys in limited ways; anything else needs `keys:write`.
pub(crate) fn require_write(p: &Principal, k: &ApiKey, own_allowed: bool) -> Result<(), Problem> {
    if p.has("keys:write", key_res(k)) || (own_allowed && is_own(p, k) && p.key_allows("keys:write")) {
        Ok(())
    } else if p.has("keys:read", key_res(k)) || (is_own(p, k) && p.key_allows("keys:read")) {
        Err(Problem::forbidden("change this key"))
    } else {
        Err(Problem::not_found())
    }
}

pub(crate) async fn load(s: &Store, p: &Principal, id: Uuid) -> Result<ApiKey, Problem> {
    let k = s.get_key(id).await?;
    let own = is_own(p, &k) && (p.key_allows("keys:read") || p.key_allows("keys:write"));
    if k.deleted_at.is_some() || !(own || p.has("keys:read", key_res(&k))) {
        return Err(Problem::not_found());
    }
    Ok(k)
}

/// Whether a key's or a team's requests keep what was asked and answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum StoreBodies {
    /// As `usage.store_bodies` says.
    Default,
    On,
    Off,
}

impl StoreBodies {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateKey {
    name: Option<String>,
    user_id: Option<Uuid>,
    team_id: Option<Uuid>,
    project_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    #[serde(default)]
    models: Vec<String>,
    scopes: Option<Vec<String>>,
    /// A key owned by its team, project or organization rather than by a person.
    #[serde(default)]
    service_account: bool,
    #[serde(default)]
    allowed_ips: Vec<String>,
    #[serde(default)]
    enforced_params: Vec<String>,
    /// Which cache controls this key's requests may use. Left out, they may use them all.
    allowed_cache_controls: Option<Vec<String>>,
    /// Whether its requests keep what was asked and answered: `default` (as the configuration
    /// says), `on` or `off`. `off` on the key or its team wins.
    store_bodies: Option<StoreBodies>,
    metadata: Option<Value>,
    expires_at: Option<DateTime<Utc>>,
    expires_in_secs: Option<u64>,
    /// How long until it expires, such as `30d`, `12h` or `90m`.
    expires_in: Option<String>,
    /// Model a client names, and the model it gets. The target must be one this key may use.
    aliases: Option<BTreeMap<String, String>>,
    /// Replace the secret on a schedule, such as `30d`. Needs `auth.key_rotation` in the config.
    rotation_interval: Option<String>,
    /// How long the previous secret keeps working after a scheduled rotation (default: not at all).
    rotation_grace: Option<String>,
    /// Use this secret instead of generating one, when moving existing keys here. Must have the
    /// format of a generated key.
    key: Option<String>,
}

/// Checks a key's aliases. A target has to exist and be within what the key may use, so an alias
/// never leads anywhere the plain name could not. Anything else would only fail later, per request.
async fn check_aliases(
    st: &AppState,
    s: &Store,
    team: Option<Uuid>,
    aliases: &BTreeMap<String, String>,
    models: &[String],
    enclosing: &[(&'static str, Vec<String>)],
) -> Result<(), Problem> {
    let team_models = match team {
        Some(team) => s.team_model_names(team).await?,
        None => vec![],
    };
    for (name, target) in aliases {
        let reserved = |m: &str| m.starts_with("group:") || m.starts_with(lv_router::PRIVATE_GROUP_PREFIX);
        if name.is_empty() || name.len() > 200 || reserved(name) || reserved(target) {
            return Err(Problem::invalid(format!("`{name}` -> `{target}` is not a valid alias")));
        }
        if !st.engine.has_model(target) && !team_models.contains(target) {
            return Err(Problem::invalid(format!("alias `{name}` leads to `{target}`, which does not exist")));
        }
    }
    let targets: Vec<String> = aliases.values().cloned().collect();
    let mut lists = enclosing.to_vec();
    lists.push(("key", models.to_vec()));
    check_models(s, &targets, &lists).await
}

fn rotation_from(st: &AppState, interval: Option<&str>, grace: Option<&str>) -> Result<Option<KeyRotation>, Problem> {
    let Some(interval) = interval else {
        if grace.is_some() {
            return Err(Problem::invalid("`rotation_grace` needs `rotation_interval`"));
        }
        return Ok(None);
    };
    if st.key_rotation.is_none() {
        // Without a receiver, nobody would ever get the new secret.
        return Err(Problem::invalid("scheduled rotation needs `auth.key_rotation` in the gateway's config"));
    }
    let interval_secs = parse_duration(interval, "rotation_interval")?;
    if interval_secs < MIN_ROTATION_SECS {
        return Err(Problem::invalid("`rotation_interval` is at least 1 hour"));
    }
    let grace_secs = grace.map(|g| parse_duration(g, "rotation_grace")).transpose()?.unwrap_or(0);
    if grace_secs > MAX_GRACE_SECS as i64 || grace_secs >= interval_secs {
        return Err(Problem::invalid("`rotation_grace` is at most 7 days, and shorter than the interval"));
    }
    Ok(Some(KeyRotation { interval_secs, grace_secs }))
}

fn valid_ips(list: &[String]) -> Result<(), Problem> {
    match list.iter().find(|c| c.parse::<lv_config::Cidr>().is_err()) {
        Some(bad) => Err(Problem::invalid(format!("`{bad}` is not an IP address or CIDR range"))),
        None => Ok(()),
    }
}

fn valid_params(list: &[String]) -> Result<(), Problem> {
    let ok = |p: &String| !p.is_empty() && p.len() <= 200 && p.split('.').all(|part| !part.is_empty());
    match list.iter().find(|p| !ok(p)) {
        Some(bad) => Err(Problem::invalid(format!("`{bad}` is not a parameter path"))),
        None => Ok(()),
    }
}

/// A scope is `inference`, `admin`, `admin:read`, `admin:<permission>`, `pass_through` or
/// `pass_through:<route>`.
fn valid_scope(scope: &str) -> bool {
    matches!(scope, "inference" | "admin" | "admin:read" | "pass_through")
        || scope.strip_prefix("admin:").is_some_and(|perm| PERMISSIONS.contains(&perm))
        || crate::pass_through::route_scope(scope)
}

/// Whether the key in use could itself do everything `scope` would allow.
fn scope_within_caller(p: &Principal, scope: &str) -> bool {
    match scope {
        "inference" => true,
        // Raw access to a provider is given only by whoever has it.
        "pass_through" => p.is_root() || p.auth.scopes.iter().any(|s| s == "pass_through"),
        other if other.starts_with("pass_through:") => {
            p.is_root() || p.auth.scopes.iter().any(|s| s == "pass_through" || s == other)
        }
        "admin" => p.is_root() || p.auth.scopes.iter().any(|s| s == "admin"),
        "admin:read" => p.is_root() || p.auth.scopes.iter().any(|s| s == "admin" || s == "admin:read"),
        other => other.strip_prefix("admin:").is_some_and(|perm| p.key_allows(perm)),
    }
}

pub(crate) async fn create_key(State(st): St, p: Principal, Json(b): Json<CreateKey>) -> ApiResult {
    let s = p.db()?;
    let pepper = pepper(&st)?;

    // Resolve the narrowest scope given; broader ids, when also given, must agree with it.
    let (org, team, project) = match (b.project_id, b.team_id) {
        (Some(pid), t) => {
            let proj = s.get_project(pid).await?;
            if t.is_some_and(|t| t != proj.team_id) {
                return Err(Problem::invalid("`team_id` does not match the project's team"));
            }
            (s.get_team(proj.team_id).await?.organization_id, Some(proj.team_id), Some(pid))
        }
        (None, Some(tid)) => (s.get_team(tid).await?.organization_id, Some(tid), None),
        (None, None) => (b.organization_id, None, None),
    };
    if b.organization_id.is_some() && b.organization_id != org {
        return Err(Problem::invalid("`organization_id` does not match the team's organization"));
    }
    if let Some(o) = org {
        s.get_org(o).await?;
    }
    let res = match (project, team, org) {
        (Some(project), Some(team), org) => Res::Project { org, team, project },
        (None, Some(team), org) => Res::Team { org, team },
        (None, None, Some(o)) => Res::Org(o),
        _ => Res::Instance,
    };
    p.require("keys:write", "keys:read", res)?;

    // The key's owner: the caller by default; anyone else must belong to the key's scope.
    if b.service_account && b.user_id.is_some() {
        return Err(Problem::invalid("a service-account key has no `user_id`"));
    }
    let user_id = if b.service_account { None } else { b.user_id.or(p.user_id()) };
    if let Some(u) = user_id
        && Some(u) != p.user_id()
    {
        // A missing user and a non-member get the same answer, so ids cannot be probed.
        let not_member = || Problem::invalid("the key's user must be a member of the key's team or organization");
        let scope_vis = match res {
            Res::Instance => {
                s.get_user(u).await.map_err(|_| not_member())?;
                Visibility { all: true, ..Default::default() }
            }
            Res::Org(o) => Visibility { org_ids: vec![o], ..Default::default() },
            Res::Team { team, .. } | Res::Project { team, .. } => {
                Visibility { team_ids: vec![team], ..Default::default() }
            }
        };
        if !s.user_visible(&scope_vis, u).await? {
            return Err(not_member());
        }
    }

    let mut scopes = b.scopes.unwrap_or_else(|| vec!["inference".into()]);
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() || scopes.iter().any(|s| !valid_scope(s)) {
        return Err(Problem::invalid("`scopes` must be non-empty: inference, admin, admin:read or admin:<permission>"));
    }
    // A narrow admin key must not be able to mint itself a broader one.
    if let Some(s) = scopes.iter().find(|s| !scope_within_caller(&p, s)) {
        return Err(Problem::forbidden(&format!("create a key with scope `{s}`, which exceeds this key's own")));
    }
    valid_ips(&b.allowed_ips)?;
    valid_params(&b.enforced_params)?;
    if let Some(list) = &b.allowed_cache_controls {
        crate::cache::valid_controls(list).map_err(Problem::invalid)?;
    }
    if scopes.iter().any(|s| s.starts_with("admin")) {
        // An admin key acts with its user's role bindings, so only that user (or the master
        // key) may mint one; otherwise this would be a way to act as someone else.
        if user_id.is_none() {
            return Err(Problem::invalid("admin-scoped keys must belong to a user"));
        }
        if !p.is_root() && user_id != p.user_id() {
            return Err(Problem::forbidden("create an admin-scoped key for another user"));
        }
    }

    let enclosing = ceilings(s, org, team, project).await?;
    check_models(s, &b.models, &enclosing).await?;
    let aliases = b.aliases.unwrap_or_default();
    check_aliases(&st, s, team, &aliases, &b.models, &enclosing).await?;
    let rotation = rotation_from(&st, b.rotation_interval.as_deref(), b.rotation_grace.as_deref())?;
    let in_secs = |secs: i64| Utc::now() + Duration::seconds(secs.min(MAX_EXPIRY_SECS));
    let expires_at = match (b.expires_at, b.expires_in_secs, b.expires_in.as_deref()) {
        (Some(at), None, None) => Some(at),
        (None, Some(secs), None) => Some(in_secs(i64::try_from(secs).unwrap_or(i64::MAX))),
        (None, None, Some(text)) => Some(in_secs(parse_duration(text, "expires_in")?)),
        (None, None, None) => None,
        _ => return Err(Problem::invalid("pass one of `expires_at`, `expires_in` and `expires_in_secs`")),
    };
    if expires_at.is_some_and(|e| e <= Utc::now()) {
        return Err(Problem::invalid("`expires_at` must be in the future"));
    }
    let name = b.name.as_deref().map(super::valid_name).transpose()?;

    let secret = match b.key {
        Some(given) => keys::imported(&given).ok_or_else(|| {
            // The value is not repeated: it may be a real secret pasted by mistake.
            Problem::invalid("`key` must look like a generated key: sk-lv- and 43 random letters and digits")
        })?,
        None => keys::generate(),
    };
    let row = NewKeyRow {
        key_hash: keys::hash(pepper, &secret.plaintext),
        key_prefix: secret.display_prefix.clone(),
        key_last4: secret.last4.clone(),
        name,
        user_id,
        team_id: team,
        project_id: project,
        organization_id: org,
        models: b.models,
        scopes,
        allowed_ips: b.allowed_ips,
        enforced_params: b.enforced_params,
        allowed_cache_controls: b.allowed_cache_controls,
        store_bodies: b.store_bodies.map(|v| v.as_str().to_string()),
        aliases: serde_json::json!(aliases),
        metadata: metadata_or_empty(b.metadata)?,
        expires_at,
        rotation,
    };
    let key = s.create_key(&p.actor(), row).await?;
    if let Some(destination) = &st.key_storage
        && let Err(e) = crate::maintenance::store_secret(&st, destination, key.id, &secret.plaintext).await
    {
        // A key whose secret is not kept where keys are kept is not kept at all.
        if let Err(undo) = s.delete_key(&p.actor(), key.id).await {
            tracing::error!(key = %key.id, error = %undo, "cannot remove a key whose secret could not be stored");
        }
        return Err(secret_not_stored(e));
    }
    let version = key.updated_at;
    body_tagged(StatusCode::CREATED, KeyWithSecret { record: key, key: secret.plaintext }, version)
}

/// The secret manager keys are kept in refused, or could not be reached.
fn secret_not_stored(e: String) -> Problem {
    tracing::warn!(error = %e, "cannot store a key's secret in its secret manager");
    Problem::new(
        StatusCode::BAD_GATEWAY,
        "secret_manager_failed",
        format!("the key's secret could not be stored in its secret manager, so nothing changed: {e}"),
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct KeyQuery {
    team_id: Option<Uuid>,
    user_id: Option<Uuid>,
    project_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    name: Option<String>,
    /// Part of the name, ignoring case.
    q: Option<String>,
    prefix: Option<String>,
    #[serde(default)]
    include_deleted: bool,
    sort: Option<String>,
    order: Option<String>,
}

pub(crate) async fn list_keys(p: Principal, Query(q): Query<KeyQuery>, Query(pg): Query<PageQuery>) -> ApiResult {
    let sort = match q.sort.as_deref() {
        None | Some("id") => KeySort::Id,
        Some("created_at") => KeySort::CreatedAt,
        Some("name") => KeySort::Name,
        Some("last_used_at") => KeySort::LastUsedAt,
        Some("expires_at") => KeySort::ExpiresAt,
        Some(_) => return Err(Problem::invalid("`sort` is one of id, created_at, name, last_used_at, expires_at")),
    };
    let descending = match q.order.as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(_) => return Err(Problem::invalid("`order` is asc or desc")),
    };
    let filter = KeyFilter {
        team_id: q.team_id,
        user_id: q.user_id,
        project_id: q.project_id,
        organization_id: q.organization_id,
        name: q.name,
        name_contains: q.q.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
        prefix: q.prefix,
        include_deleted: q.include_deleted,
        sort,
        descending,
    };
    paged(p.db()?.list_keys(&p.visibility("keys:read"), &filter, pg.page()).await?)
}

/// Every key name the caller can see, for choosing one.
pub(crate) async fn key_names(p: Principal) -> ApiResult {
    let data = p.db()?.list_key_names(&p.visibility("keys:read"), 1000).await?;
    super::ok(serde_json::json!({"data": data}))
}

pub(crate) async fn get_key(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    p.read(&load(p.db()?, &p, id).await?)
}

pub(crate) fn double_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateKey {
    name: Option<String>,
    models: Option<Vec<String>>,
    allowed_ips: Option<Vec<String>>,
    enforced_params: Option<Vec<String>>,
    allowed_cache_controls: Option<Vec<String>>,
    /// `default`, `on` or `off`. A key's owner may turn it off; anything else needs `keys:write`.
    store_bodies: Option<StoreBodies>,
    metadata: Option<Value>,
    blocked: Option<bool>,
    /// `null` clears the expiry.
    #[serde(default, deserialize_with = "double_option")]
    expires_at: Option<Option<DateTime<Utc>>>,
    /// How long until it expires, such as `30d`.
    expires_in: Option<String>,
    aliases: Option<BTreeMap<String, String>>,
    /// `null` stops scheduled rotation.
    #[serde(default, deserialize_with = "double_option")]
    rotation_interval: Option<Option<String>>,
    rotation_grace: Option<String>,
}

async fn apply_update(st: &AppState, p: &Principal, id: Uuid, b: UpdateKey) -> Result<ApiKey, Problem> {
    let s = p.db()?;
    let k = load(s, p, id).await?;
    // Owners may rename, annotate and block their own keys; widening access needs `keys:write`.
    let own_ok = b.models.is_none()
        && b.allowed_ips.is_none()
        && b.enforced_params.is_none()
        && b.allowed_cache_controls.is_none()
        && matches!(b.store_bodies, None | Some(StoreBodies::Off))
        && b.blocked != Some(false)
        && b.expires_at.is_none()
        && b.expires_in.is_none()
        && b.aliases.is_none()
        && b.rotation_interval.is_none()
        && b.rotation_grace.is_none();
    require_write(p, &k, own_ok)?;
    let enclosing = ceilings(s, k.organization_id, k.team_id, k.project_id).await?;
    if let Some(m) = &b.models {
        check_models(s, m, &enclosing).await?;
    }
    if let Some(aliases) = &b.aliases {
        check_aliases(st, s, k.team_id, aliases, b.models.as_ref().unwrap_or(&k.models), &enclosing).await?;
    }
    let rotation = match &b.rotation_interval {
        Some(None) => Some(None),
        Some(Some(interval)) => rotation_from(st, Some(interval), b.rotation_grace.as_deref())?.map(Some),
        None if b.rotation_grace.is_some() => {
            return Err(Problem::invalid("`rotation_grace` needs `rotation_interval`"));
        }
        None => None,
    };
    let expires_at = match (b.expires_at, b.expires_in.as_deref()) {
        (Some(_), Some(_)) => return Err(Problem::invalid("pass `expires_at` or `expires_in`, not both")),
        (None, Some(text)) => {
            Some(Some(Utc::now() + Duration::seconds(parse_duration(text, "expires_in")?.min(MAX_EXPIRY_SECS))))
        }
        (other, None) => other,
    };
    if let Some(Some(e)) = expires_at
        && e <= Utc::now()
    {
        return Err(Problem::invalid("`expires_at` must be in the future"));
    }
    if let Some(list) = &b.allowed_ips {
        valid_ips(list)?;
    }
    if let Some(list) = &b.enforced_params {
        valid_params(list)?;
    }
    if let Some(list) = &b.allowed_cache_controls {
        crate::cache::valid_controls(list).map_err(Problem::invalid)?;
    }
    let patch = KeyPatch {
        allowed_ips: b.allowed_ips,
        enforced_params: b.enforced_params,
        allowed_cache_controls: b.allowed_cache_controls,
        store_bodies: b.store_bodies.map(|v| v.as_str().to_string()),
        name: b.name.as_deref().map(super::valid_name).transpose()?,
        models: b.models,
        metadata: b.metadata.map(|m| metadata_or_empty(Some(m))).transpose()?,
        blocked: b.blocked,
        expires_at,
        aliases: b.aliases.map(|a| serde_json::json!(a)),
        rotation,
    };
    Ok(s.update_key(&p.actor(), id, patch).await?)
}

pub(crate) async fn update_key(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<UpdateKey>,
) -> ApiResult {
    let key = apply_update(&st, &p, id, b).await?;
    st.auth_cache.clear();
    tagged(&key)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchItem {
    id: Uuid,
    update: Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchUpdate {
    items: Vec<BatchItem>,
}

pub(crate) async fn batch_update(State(st): St, p: Principal, Json(b): Json<BatchUpdate>) -> ApiResult {
    check_batch_size(b.items.len())?;
    let mut outcomes = Vec::with_capacity(b.items.len());
    for item in b.items {
        let outcome = match serde_json::from_value::<UpdateKey>(item.update) {
            Ok(update) => apply_update(&st, &p, item.id, update).await.map(|k| serde_json::json!(k)),
            Err(e) => Err(Problem::invalid(e.to_string())),
        };
        outcomes.push(outcome);
    }
    st.auth_cache.clear();
    batch_response(outcomes)
}

pub(crate) async fn delete_key(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let k = load(s, &p, id).await?;
    require_write(&p, &k, true)?;
    s.delete_key(&p.actor(), id).await?;
    st.auth_cache.clear();
    no_content()
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RotateBody {
    /// How long the previous secret keeps working (default: not at all).
    grace_period_secs: Option<u64>,
}

/// `POST /admin/v1/keys/{id}:rotate`, `{id}:block` and `{id}:unblock`.
pub(crate) async fn key_action(State(st): St, p: Principal, Path(raw): Path<String>, body: Bytes) -> ApiResult {
    let s = p.db()?;
    let (id, action) = raw.split_once(':').ok_or_else(|| {
        Problem::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "use `POST /admin/v1/keys/{id}:rotate`, `:block` or `:unblock`",
        )
    })?;
    let id: Uuid = id.parse().map_err(|_| Problem::not_found())?;
    let k = load(s, &p, id).await?;
    let key = match action {
        "rotate" => {
            require_write(&p, &k, true)?;
            let b: RotateBody = if body.iter().all(u8::is_ascii_whitespace) {
                RotateBody::default()
            } else {
                serde_json::from_slice(&body).map_err(|e| Problem::invalid(format!("invalid body: {e}")))?
            };
            let grace = b.grace_period_secs.filter(|g| *g > 0);
            if grace.is_some_and(|g| g > MAX_GRACE_SECS) {
                return Err(Problem::invalid("`grace_period_secs` is at most 7 days"));
            }
            let secret = keys::generate();
            let hash = keys::hash(pepper(&st)?, &secret.plaintext);
            let grace_until = grace.map(|g| Utc::now() + Duration::seconds(g as i64));
            // Stored first: if that fails, the key keeps its secret.
            if let Some(destination) = &st.key_storage {
                crate::maintenance::store_secret(&st, destination, id, &secret.plaintext)
                    .await
                    .map_err(secret_not_stored)?;
            }
            let key = s.rotate_key(&p.actor(), id, &hash, &secret.display_prefix, &secret.last4, grace_until).await?;
            st.auth_cache.clear();
            let version = key.updated_at;
            return body_tagged(StatusCode::OK, KeyWithSecret { record: key, key: secret.plaintext }, version);
        }
        "block" => {
            require_write(&p, &k, true)?;
            s.update_key(&p.actor(), id, KeyPatch { blocked: Some(true), ..Default::default() }).await?
        }
        "unblock" => {
            require_write(&p, &k, false)?;
            s.update_key(&p.actor(), id, KeyPatch { blocked: Some(false), ..Default::default() }).await?
        }
        _ => return Err(Problem::not_found()),
    };
    st.auth_cache.clear();
    tagged(&key)
}
