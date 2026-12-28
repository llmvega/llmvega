//! The response cache on a request's path (ARCHITECTURE.md §10).
//!
//! A lookup comes after admission, so a hit gets past no check on models, budgets or rates. The
//! metering layer stores a response once it has finished and succeeded, because it has already read
//! the response's usage and cost. A backend that fails or is slow is a miss: a cache must not be able
//! to take a request down with it.
//!
//! What keeps tenants apart is the namespace, which comes from who is asking. A request's own
//! `namespace` narrows it and cannot widen it. What a caller's access does to a model is part of the
//! key, so an alias, a region limit or a team's own model cannot lead to someone else's answer.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use chrono::Utc;
use futures::future::join_all;
use lv_cache::{
    AzureAuth, AzureTarget, CacheBackend, DiskCache, Entry, EntryInfo, Hasher, MemoryCache, RedisCache, RedisTarget,
    RedisTls, S3Target, canonical,
};
use lv_config::{AzureBlobConfig, CacheBackendKind, CacheConfig, CacheMode, Config, RedisMode, S3Config};
use lv_core::{CostContext, ExecMeta};
use lv_router::{ModelAccess, PRIVATE_GROUP_PREFIX};
use lv_types::{EmbeddingInput, EmbeddingRequest, EmbeddingVector, ErrorKind, LvError, Usage};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tracing::Instrument;
use uuid::Uuid;

use crate::{AppState, AuthContext, metering::Kind};

/// What a request can ask of the cache.
pub(crate) const CONTROLS: [&str; 6] = ["no-cache", "no-store", "ttl", "s-maxage", "namespace", "use-cache"];

/// Writes in progress: past this, responses go uncached rather than piling up behind a slow backend.
const MOST_WRITES: usize = 256;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MOST_NAMESPACE_LENGTH: usize = 200;

pub(crate) fn valid_controls(list: &[String]) -> Result<(), String> {
    match list.iter().find(|c| !CONTROLS.contains(&c.as_str())) {
        Some(bad) => Err(format!("`{bad}` is not a cache control (these are: {})", CONTROLS.join(", "))),
        None => Ok(()),
    }
}

/// What this one request asked for, in its `cache` field or `x-llmvega-cache` header.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Controls {
    no_cache: bool,
    no_store: bool,
    use_cache: Option<bool>,
    ttl: Option<u64>,
    s_maxage: Option<u64>,
    namespace: Option<String>,
}

fn bad_control(detail: impl std::fmt::Display) -> LvError {
    LvError::bad_request(format!("invalid cache control: {detail}")).with_param("cache")
}

impl Controls {
    fn read_body(&mut self, value: &Value) -> Result<(), LvError> {
        let Value::Object(fields) = value else {
            return Err(bad_control("`cache` must be an object"));
        };
        for (name, value) in fields {
            let flag = || value.as_bool().ok_or_else(|| bad_control(format!("`{name}` is true or false")));
            let seconds = || value.as_u64().ok_or_else(|| bad_control(format!("`{name}` is a number of seconds")));
            match name.as_str() {
                "no-cache" => self.no_cache = flag()?,
                "no-store" => self.no_store = flag()?,
                "use-cache" => self.use_cache = Some(flag()?),
                "ttl" => self.ttl = Some(seconds()?),
                "s-maxage" => self.s_maxage = Some(seconds()?),
                "namespace" => {
                    self.namespace =
                        Some(value.as_str().map(String::from).ok_or_else(|| bad_control("`namespace` is text"))?);
                }
                other => return Err(bad_control(format!("`{other}` is not known"))),
            }
        }
        Ok(())
    }

    /// `no-cache, ttl=60, namespace=mine`, as `Cache-Control` is written.
    fn read_header(&mut self, text: &str) -> Result<(), LvError> {
        for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (name, value) = part.split_once('=').map_or((part, None), |(n, v)| (n.trim(), Some(v.trim())));
            let seconds = || {
                value
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| bad_control(format!("`{name}` is a number of seconds")))
            };
            match name {
                "no-cache" => self.no_cache = true,
                "no-store" => self.no_store = true,
                "use-cache" => self.use_cache = Some(value != Some("false")),
                "ttl" => self.ttl = Some(seconds()?),
                "s-maxage" => self.s_maxage = Some(seconds()?),
                "namespace" => {
                    self.namespace = Some(value.ok_or_else(|| bad_control("`namespace` needs a value"))?.to_string());
                }
                other => return Err(bad_control(format!("`{other}` is not known"))),
            }
        }
        Ok(())
    }

    fn used(&self) -> Vec<&'static str> {
        [
            ("no-cache", self.no_cache),
            ("no-store", self.no_store),
            ("use-cache", self.use_cache.is_some()),
            ("ttl", self.ttl.is_some()),
            ("s-maxage", self.s_maxage.is_some()),
            ("namespace", self.namespace.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, used)| used.then_some(name))
        .collect()
    }
}

/// Takes a request's cache controls out of it, since no provider would know what to do with them,
/// whether or not this gateway caches anything.
pub(crate) fn controls(
    state: &AppState,
    auth: &AuthContext,
    raw: &mut Value,
    headers: &HeaderMap,
) -> Result<Controls, LvError> {
    let in_body = raw.as_object_mut().and_then(|fields| fields.remove("cache"));
    if state.cache.get().is_none() {
        return Ok(Controls::default());
    }
    let mut controls = Controls::default();
    if let Some(text) = headers.get("x-llmvega-cache").and_then(|v| v.to_str().ok()) {
        controls.read_header(text)?;
    }
    if let Some(value) = &in_body {
        controls.read_body(value)?;
    }
    if controls.namespace.as_ref().is_some_and(|n| n.is_empty() || n.len() > MOST_NAMESPACE_LENGTH) {
        return Err(bad_control(format!("`namespace` is 1 to {MOST_NAMESPACE_LENGTH} characters")));
    }
    if let Some(allowed) = &auth.allowed_cache_controls
        && let Some(refused) = controls.used().into_iter().find(|c| !allowed.iter().any(|a| a == c))
    {
        return Err(LvError::new(
            ErrorKind::PermissionDenied,
            format!("this key may not use the cache control `{refused}`"),
        )
        .with_param("cache"));
    }
    Ok(controls)
}

/// A response on its way to being cached, for the metering layer to store once it is finished.
#[derive(Debug, Clone)]
pub(crate) struct PendingStore {
    pub(crate) key: String,
    ttl: Duration,
}

/// What the cache did for a request, for its record.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CacheNote {
    pub(crate) hit: bool,
    pub(crate) saved_tokens: u64,
    pub(crate) saved_cost: Option<Decimal>,
}

/// Marks a response as coming from the cache, so that it is not read as a provider's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CacheServed;

struct Effective {
    enabled: bool,
    mode: CacheMode,
    ttl_secs: u64,
}

/// Whether a group's name answers for `model`, as the router decides it.
fn group_matches(group: &str, model: &str) -> bool {
    match group.split_once('*') {
        Some((prefix, suffix)) => {
            model.len() > prefix.len() + suffix.len() && model.starts_with(prefix) && model.ends_with(suffix)
        }
        None => group == model,
    }
}

fn mode_named(name: Option<&str>) -> Option<CacheMode> {
    match name? {
        "default_on" => Some(CacheMode::DefaultOn),
        "default_off" => Some(CacheMode::DefaultOff),
        _ => None,
    }
}

type CachedPolicy = (Option<lv_store::CachePolicy>, Instant);

pub(crate) struct ResponseCache {
    backend: Arc<dyn CacheBackend>,
    config: CacheConfig,
    /// Keys what is hashed, and seals what is stored outside this process.
    pepper: Option<Vec<u8>>,
    sealed: bool,
    models: Vec<(String, lv_config::ModelCachePolicy)>,
    policies: Mutex<HashMap<(&'static str, Uuid), CachedPolicy>>,
    policy_ttl: Duration,
    writes: Arc<Semaphore>,
}

/// Opens the backend settings name. Redis is connected to now, so that settings that cannot work
/// say so at once; the object stores are reached on first use, and `settings/test` tries them.
pub(crate) async fn open_backend(cfg: &Config, c: &CacheConfig) -> Result<Arc<dyn CacheBackend>, String> {
    let namespace = cfg.redis.as_ref().map_or("llmvega", |r| r.namespace.as_str());
    let longest = Duration::from_secs(c.max_ttl_secs);
    Ok(match c.backend {
        CacheBackendKind::Memory => Arc::new(MemoryCache::new(c.max_bytes)),
        CacheBackendKind::Disk => {
            let path = c.disk_path.clone().ok_or("the disk cache backend needs cache.disk_path")?;
            Arc::new(DiskCache::new(path, c.max_bytes))
        }
        CacheBackendKind::Redis => {
            let (target, tls) = match (&c.redis, &c.redis_url) {
                (Some(r), _) => {
                    let ca_pem = match &r.ca_file {
                        Some(file) => {
                            Some(std::fs::read(file).map_err(|e| format!("cannot read cache.redis.ca_file: {e}"))?)
                        }
                        None => None,
                    };
                    let target = match r.mode {
                        RedisMode::Standalone => {
                            RedisTarget::Standalone { url: r.urls.first().cloned().unwrap_or_default() }
                        }
                        RedisMode::Sentinel => RedisTarget::Sentinel {
                            sentinels: r.urls.clone(),
                            master: r.master_name.clone().unwrap_or_default(),
                            username: r.username.clone(),
                            password: r.password.clone(),
                            tls: r.tls,
                        },
                        RedisMode::Cluster => RedisTarget::Cluster { nodes: r.urls.clone() },
                    };
                    (target, RedisTls { ca_pem })
                }
                (None, Some(url)) => (RedisTarget::Standalone { url: url.clone() }, RedisTls::default()),
                (None, None) => {
                    let url = cfg.redis.as_ref().map(|r| r.url.clone());
                    let url =
                        url.ok_or("the redis cache backend needs cache.redis_url, cache.redis or a `redis` section")?;
                    (RedisTarget::Standalone { url }, RedisTls::default())
                }
            };
            let cache = RedisCache::connect(&target, &tls, namespace).await.map_err(|e| e.to_string())?;
            Arc::new(cache)
        }
        CacheBackendKind::S3 => {
            let s3 = c.s3.as_ref().ok_or("the s3 cache backend needs cache.s3")?;
            let target = s3_target(s3, "cache.s3", true)?;
            lv_cache::s3_cache(&target, c.max_bytes, longest).map_err(|e| e.to_string())?
        }
        CacheBackendKind::Azure => {
            let azure = c.azure.as_ref().ok_or("the azure cache backend needs cache.azure")?;
            let target = azure_target(azure, "cache.azure")?;
            lv_cache::azure_cache(&target, c.max_bytes, longest).map_err(|e| e.to_string())?
        }
    })
}

/// Where an S3 bucket is and how to be let in. Without keys of its own, and where `from_env` allows,
/// the `AWS_*` variables give them.
pub(crate) fn s3_target(s3: &S3Config, at: &str, from_env: bool) -> Result<S3Target, String> {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let (id, secret, token) = match (&s3.access_key_id, &s3.secret_access_key) {
        (Some(id), Some(secret)) => (id.clone(), secret.clone(), s3.session_token.clone()),
        _ if !from_env => return Err(format!("{at} needs `access_key_id` and `secret_access_key`")),
        _ => (
            env("AWS_ACCESS_KEY_ID").ok_or(format!("{at} has no keys, and AWS_ACCESS_KEY_ID is not set"))?,
            env("AWS_SECRET_ACCESS_KEY").ok_or(format!("{at} has no keys, and AWS_SECRET_ACCESS_KEY is not set"))?,
            env("AWS_SESSION_TOKEN"),
        ),
    };
    Ok(S3Target {
        bucket: s3.bucket.clone(),
        region: s3.region.clone(),
        endpoint: s3.endpoint.clone(),
        path_style: s3.path_style,
        credentials: lv_providers::sigv4::AwsCredentials {
            access_key_id: id,
            secret_access_key: secret,
            session_token: token,
        },
        prefix: s3.prefix.clone(),
    })
}

/// Where an Azure Blob Storage container is and how to be let in.
pub(crate) fn azure_target(azure: &AzureBlobConfig, at: &str) -> Result<AzureTarget, String> {
    let auth = match (&azure.access_key, &azure.sas_token) {
        (Some(key), _) => AzureAuth::SharedKey(key.clone()),
        (None, Some(token)) => AzureAuth::Sas(token.clone()),
        (None, None) => return Err(format!("{at} needs one of `access_key` and `sas_token`")),
    };
    Ok(AzureTarget {
        account: azure.account.clone(),
        container: azure.container.clone(),
        endpoint: azure.endpoint.clone(),
        auth,
        prefix: azure.prefix.clone(),
    })
}

/// The cache these settings describe, or none when they leave it off.
pub(crate) async fn build(cfg: &Config, c: &CacheConfig) -> Result<Option<Arc<ResponseCache>>, String> {
    if !c.enabled {
        return Ok(None);
    }
    let backend = open_backend(cfg, c).await?;
    Ok(Some(Arc::new(ResponseCache::new(cfg, c.clone(), backend))))
}

/// The cache in use, which settings changed at run time replace while requests go on.
pub(crate) struct CacheSlot {
    current: std::sync::RwLock<Option<Arc<ResponseCache>>>,
    /// The configuration, for building a cache from settings changed at run time.
    config: Config,
    /// The sealed settings in use, or none when the configuration file's are.
    applied: Mutex<Option<Vec<u8>>>,
}

impl CacheSlot {
    pub(crate) fn new(config: &Config, cache: Option<Arc<ResponseCache>>) -> Self {
        Self { current: std::sync::RwLock::new(cache), config: config.clone(), applied: Mutex::new(None) }
    }

    pub(crate) fn get(&self) -> Option<Arc<ResponseCache>> {
        self.current.read().unwrap().clone()
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    /// Puts a cache in use, with the sealed settings it came from, or none for the file's.
    pub(crate) fn set(&self, cache: Option<Arc<ResponseCache>>, sealed: Option<Vec<u8>>) {
        *self.current.write().unwrap() = cache;
        *self.applied.lock().unwrap() = sealed;
    }

    /// Whether these sealed settings, or the file's for none, are the ones in use.
    pub(crate) fn applies(&self, sealed: Option<&[u8]>) -> bool {
        self.applied.lock().unwrap().as_deref() == sealed
    }

    /// Whether the settings in use were set while running, rather than read from the file.
    pub(crate) fn set_at_runtime(&self) -> bool {
        self.applied.lock().unwrap().is_some()
    }
}

impl ResponseCache {
    pub(crate) fn new(cfg: &Config, config: CacheConfig, backend: Arc<dyn CacheBackend>) -> Self {
        let sealed = config.encrypt && config.backend != CacheBackendKind::Memory;
        Self {
            backend,
            sealed,
            pepper: cfg.auth.key_pepper.as_ref().map(|p| p.as_bytes().to_vec()),
            models: cfg.model_groups.iter().filter_map(|g| Some((g.name.clone(), g.cache.clone()?))).collect(),
            policies: Mutex::default(),
            policy_ttl: Duration::from_secs(cfg.auth.key_cache_ttl_secs.unwrap_or(10)),
            writes: Arc::new(Semaphore::new(MOST_WRITES)),
            config,
        }
    }

    pub(crate) fn backend(&self) -> &Arc<dyn CacheBackend> {
        &self.backend
    }

    pub(crate) fn config(&self) -> &CacheConfig {
        &self.config
    }

    /// Forgets policies, as a change to one does.
    pub(crate) fn clear_policies(&self) {
        self.policies.lock().unwrap().clear();
    }

    async fn policy_row(
        &self,
        state: &AppState,
        scope_type: &'static str,
        id: Uuid,
    ) -> Result<Option<lv_store::CachePolicy>, ()> {
        {
            let policies = self.policies.lock().unwrap();
            if let Some((row, _)) = policies.get(&(scope_type, id)).filter(|(_, at)| at.elapsed() < self.policy_ttl) {
                return Ok(row.clone());
            }
        }
        let Some(store) = &state.store else {
            return Ok(None);
        };
        match store.cache_policy(scope_type, id).await {
            Ok(row) => {
                self.policies.lock().unwrap().insert((scope_type, id), (row.clone(), Instant::now()));
                Ok(row)
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot read a cache policy");
                Err(())
            }
        }
    }

    /// What applies to this request: the project's say over the team's, over the model's, over the
    /// gateway's. With a policy that cannot be read, nothing is cached: it might say not to.
    async fn effective(&self, state: &AppState, auth: &AuthContext, target: &str) -> Effective {
        let mut out = Effective { enabled: true, mode: self.config.mode, ttl_secs: self.config.ttl_secs };
        let of_model = self.models.iter().find(|(name, _)| lv_router::model_matches(name, target));
        if let Some((_, policy)) = of_model {
            out.enabled = policy.enabled.unwrap_or(out.enabled);
            out.mode = policy.mode.unwrap_or(out.mode);
            out.ttl_secs = policy.ttl_secs.unwrap_or(out.ttl_secs);
        } else {
            // A group added while running: the most specific of its settings that matches.
            let settings = state.group_settings.read().unwrap().clone();
            let of_group = settings
                .iter()
                .filter(|g| group_matches(&g.name, target))
                .max_by_key(|g| (!g.name.contains('*'), g.name.len()));
            if let Some(g) = of_group {
                out.enabled = g.cache_enabled.unwrap_or(out.enabled);
                out.mode = mode_named(g.cache_mode.as_deref()).unwrap_or(out.mode);
                out.ttl_secs = g.cache_ttl_secs.map_or(out.ttl_secs, |t| (t as u64).min(self.config.max_ttl_secs));
            }
        }
        for (scope_type, id) in [("team", auth.team_id), ("project", auth.project_id)] {
            let Some(id) = id else {
                continue;
            };
            let Ok(row) = self.policy_row(state, scope_type, id).await else {
                out.enabled = false;
                return out;
            };
            if let Some(row) = row {
                out.enabled = row.enabled.unwrap_or(out.enabled);
                out.mode = mode_named(row.mode.as_deref()).unwrap_or(out.mode);
                out.ttl_secs = row.ttl_secs.map_or(out.ttl_secs, |t| (t as u64).min(self.config.max_ttl_secs));
            }
        }
        out
    }

    /// Whose answers these are. Only this keeps tenants apart, so a request has no say in it beyond
    /// narrowing it: what it names is hashed and filed under the tenant.
    fn namespace(&self, auth: &AuthContext, controls: &Controls, private_model: bool) -> String {
        let tenant = if self.config.shared_namespace && !private_model {
            "shared".to_string()
        } else if let Some(team) = auth.team_id {
            format!("team-{team}")
        } else if let Some(key) = auth.key_id {
            format!("key-{key}")
        } else if let Some(user) = auth.user_id {
            format!("user-{user}")
        } else {
            "master".to_string()
        };
        match &controls.namespace {
            Some(chosen) => {
                let hash = Hasher::new(self.pepper.as_deref()).part(chosen.as_bytes()).finish();
                format!("{tenant}.sub-{}", &hash[..24])
            }
            None => tenant,
        }
    }

    fn hasher(&self) -> Hasher {
        Hasher::new(self.pepper.as_deref())
    }

    fn seal(&self, key: &str, entry: &Entry) -> Option<Vec<u8>> {
        let plain = entry.encode();
        match (&self.pepper, self.sealed) {
            (Some(pepper), true) => crate::seal::seal(pepper, &format!("cache:{key}"), &plain),
            _ => Some(plain),
        }
    }

    fn open(&self, key: &str, stored: &[u8]) -> Option<Entry> {
        match (&self.pepper, self.sealed) {
            (Some(pepper), true) => Entry::decode(&crate::seal::open(pepper, &format!("cache:{key}"), stored)?),
            _ => Entry::decode(stored),
        }
    }

    async fn read(&self, state: &AppState, key: &str, controls: &Controls) -> Option<Entry> {
        let timeout = Duration::from_millis(self.config.lookup_timeout_ms);
        let stored = match tokio::time::timeout(timeout, self.backend.get(key)).await {
            Ok(Ok(stored)) => stored?,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot read from the response cache");
                note_error(state, "read");
                return None;
            }
            Err(_) => {
                tracing::warn!("the response cache took too long to answer");
                note_error(state, "timeout");
                return None;
            }
        };
        let Some(entry) = self.open(key, &stored) else {
            // Written with another key, or by something else, or altered.
            tracing::warn!("a response cache entry cannot be read");
            note_error(state, "unreadable");
            return None;
        };
        let age = Utc::now().timestamp().saturating_sub(entry.info.created_at);
        if controls.s_maxage.is_some_and(|most| age > i64::try_from(most).unwrap_or(i64::MAX)) {
            return None;
        }
        Some(entry)
    }

    fn write(self: &Arc<Self>, state: &AppState, key: String, entry: &Entry, ttl: Duration) {
        if entry.body.len() > self.config.max_entry_bytes {
            return;
        }
        let Ok(permit) = self.writes.clone().try_acquire_owned() else {
            note_error(state, "overloaded");
            return;
        };
        let Some(stored) = self.seal(&key, entry) else {
            return;
        };
        let cache = self.clone();
        let metrics = state.metrics.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let failed = match tokio::time::timeout(WRITE_TIMEOUT, cache.backend.put(&key, stored, ttl)).await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "timed out".to_string(),
            };
            tracing::warn!(error = %failed, "cannot write to the response cache");
            if let Some(metrics) = metrics {
                metrics.cache_error("write");
            }
        });
    }

    /// Whether requests of this kind to this model are cached for this caller, and for how long.
    async fn applies(
        &self,
        state: &AppState,
        auth: &AuthContext,
        controls: &Controls,
        kind: Kind,
        target: &str,
    ) -> Option<Duration> {
        if !self.config.call_types.iter().any(|c| c == kind.name()) {
            return None;
        }
        let effective = self.effective(state, auth, target).await;
        let wanted = controls.use_cache.unwrap_or(effective.mode == CacheMode::DefaultOn);
        if !effective.enabled || !wanted {
            note_result(state, "bypass");
            return None;
        }
        let ttl = controls.ttl.unwrap_or(effective.ttl_secs).min(self.config.max_ttl_secs);
        Some(Duration::from_secs(ttl))
    }
}

fn note_error(state: &AppState, kind: &str) {
    if let Some(metrics) = &state.metrics {
        metrics.cache_error(kind);
    }
}

fn note_result(state: &AppState, result: &str) {
    if let Some(metrics) = &state.metrics {
        metrics.cache_result(result);
    }
}

/// Fields that say how to treat a request, and not what is being asked.
const NOT_THE_QUESTION: [&str; 4] = ["metadata", "tags", "timeout", "priority"];

fn the_question(raw: &Value) -> Value {
    let mut question = raw.clone();
    if let Some(fields) = question.as_object_mut() {
        for field in NOT_THE_QUESTION {
            fields.remove(field);
        }
    }
    question
}

fn parts_of_access(access: &ModelAccess, model: &str) -> (String, String, bool) {
    let route = access.route(model);
    let private = route.starts_with(PRIVATE_GROUP_PREFIX);
    (route, access.regions_key(), private)
}

/// One request's lookup.
pub(crate) struct Ask<'a> {
    pub(crate) kind: Kind,
    pub(crate) model: &'a str,
    pub(crate) access: &'a ModelAccess,
    pub(crate) raw: &'a Value,
    /// Anything else that changes the answer, such as request headers a provider acts on.
    pub(crate) also: &'a [&'a str],
}

/// Answers from the cache if it can. Otherwise, leaves word for the metering layer to store the response.
pub(crate) async fn lookup(
    state: &AppState,
    auth: &AuthContext,
    controls: &Controls,
    call_id: &str,
    ask: Ask<'_>,
) -> Option<Response> {
    let cache = state.cache.get()?;
    let span = tracing::info_span!("cache", hit = tracing::field::Empty);
    let found = async {
        let (route, regions, private) = parts_of_access(ask.access, ask.model);
        let ttl = cache.applies(state, auth, controls, ask.kind, ask.access.public_name(ask.model)).await?;
        let mut hasher = cache
            .hasher()
            .part(ask.kind.name().as_bytes())
            .part(route.as_bytes())
            .part(regions.as_bytes())
            .part(canonical(&the_question(ask.raw)).as_bytes());
        for extra in ask.also {
            hasher = hasher.part(extra.as_bytes());
        }
        let key = format!("{}/{}", cache.namespace(auth, controls, private), hasher.finish());
        if !controls.no_cache
            && let Some(entry) = cache.read(state, &key, controls).await
        {
            tracing::Span::current().record("hit", true);
            note_result(state, "hit");
            return Some(Ok(hit_response(state, auth, call_id, &key, &entry)));
        }
        tracing::Span::current().record("hit", false);
        note_result(state, "miss");
        Some(Err(PendingStore { key, ttl }))
    }
    .instrument(span)
    .await?;
    match found {
        Ok(response) => Some(response),
        Err(pending) => {
            // A request that asked to stay out of the log does not leave its answer here instead.
            let stores = !controls.no_store && controls.ttl != Some(0) && !auth.note.snapshot().no_log;
            auth.note.update(|note| {
                note.cache_key = Some(pending.key.clone());
                note.cache_store = stores.then_some(pending);
            });
            None
        }
    }
}

fn saved_cost_of(info: &EntryInfo) -> Option<Decimal> {
    info.cost.as_deref().and_then(|c| c.parse().ok())
}

fn hit_response(state: &AppState, auth: &AuthContext, call_id: &str, key: &str, entry: &Entry) -> Response {
    auth.note.update(|note| {
        note.cache =
            Some(CacheNote { hit: true, saved_tokens: entry.info.tokens, saved_cost: saved_cost_of(&entry.info) });
    });
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, entry.info.content_type.as_str())
        .body(Body::from(entry.body.clone()))
        .expect("static response parts are valid");
    if entry.info.content_type.starts_with("text/event-stream") {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        response.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    mark_served(state, &mut response, call_id, &entry.info);
    let age = Utc::now().timestamp().saturating_sub(entry.info.created_at).max(0);
    response.headers_mut().insert("x-llmvega-cache-age", HeaderValue::from(age));
    if let Ok(value) = HeaderValue::from_str(key) {
        response.headers_mut().insert("x-llmvega-cache-key", value);
    }
    response
}

fn mark_served(state: &AppState, response: &mut Response, call_id: &str, info: &EntryInfo) {
    let meta = ExecMeta { model_group: info.model_group.clone(), ..Default::default() };
    crate::handlers::decorate(response, state, call_id, Some(&meta), None);
    response.headers_mut().remove("x-llmvega-deployment-id");
    response.headers_mut().insert("x-llmvega-cache-hit", HeaderValue::from_static("true"));
    response.extensions_mut().insert(CacheServed);
}

/// Stores a finished, successful response, as the metering layer has it.
pub(crate) fn store_response(
    state: &AppState,
    pending: PendingStore,
    meta: Option<&ExecMeta>,
    usage: &Usage,
    cost: Option<Decimal>,
    content_type: &str,
    body: Vec<u8>,
) {
    let Some(cache) = state.cache.get() else {
        return;
    };
    let entry = Entry {
        info: EntryInfo {
            content_type: content_type.to_string(),
            created_at: Utc::now().timestamp(),
            model_group: meta.map(|m| m.model_group.clone()).unwrap_or_default(),
            tokens: usage.total_tokens,
            cost: cost.map(|c| c.to_string()),
        },
        body,
    };
    cache.write(state, pending.key, &entry, pending.ttl);
}

/// How much of a response this gateway will hold on to while it finishes, to store it.
pub(crate) fn most_entry_bytes(state: &AppState) -> usize {
    state.cache.get().map_or(0, |c| c.config.max_entry_bytes)
}

// ---------------------------------------------------------------------------------------------
// Embeddings, cached an input at a time
// ---------------------------------------------------------------------------------------------

/// What the cache has of an embedding request.
pub(crate) struct ItemLookup {
    keys: Vec<String>,
    found: Vec<Option<Entry>>,
    /// How long to keep what is missing, unless it is not to be kept.
    ttl: Option<Duration>,
}

fn chars_of(input: &EmbeddingInput) -> u64 {
    match input {
        EmbeddingInput::Text(text) => text.chars().count() as u64,
        EmbeddingInput::Tokens(tokens) => tokens.len() as u64,
    }
}

pub(crate) async fn embedding_lookup(
    state: &AppState,
    auth: &AuthContext,
    controls: &Controls,
    access: &ModelAccess,
    req: &EmbeddingRequest,
) -> Option<ItemLookup> {
    let cache = state.cache.get()?;
    let (route, regions, private) = parts_of_access(access, &req.model);
    let ttl = cache.applies(state, auth, controls, Kind::Embedding, access.public_name(&req.model)).await?;
    let namespace = cache.namespace(auth, controls, private);
    let mut extra = req.extra_params.clone();
    for field in NOT_THE_QUESTION {
        extra.remove(field);
    }
    let settings =
        json!({"dimensions": req.dimensions, "encoding_format": req.encoding_format, "user": req.user, "extra": extra});
    let settings = canonical(&settings);
    let keys: Vec<String> = req
        .inputs
        .iter()
        .map(|input| {
            let item = serde_json::to_string(input).unwrap_or_default();
            let hash = cache
                .hasher()
                .part(b"embedding-item")
                .part(route.as_bytes())
                .part(regions.as_bytes())
                .part(settings.as_bytes())
                .part(item.as_bytes())
                .finish();
            format!("{namespace}/{hash}")
        })
        .collect();
    let found = if controls.no_cache {
        vec![None; keys.len()]
    } else {
        join_all(keys.iter().map(|key| cache.read(state, key, controls))).await
    };
    let hits = found.iter().flatten().count();
    note_result(
        state,
        if hits == found.len() {
            "hit"
        } else if hits > 0 {
            "partial"
        } else {
            "miss"
        },
    );
    let stores = !controls.no_store && controls.ttl != Some(0) && !auth.note.snapshot().no_log;
    Some(ItemLookup { keys, found, ttl: stores.then_some(ttl) })
}

impl ItemLookup {
    /// The same request, asking only for what the cache did not have.
    pub(crate) fn missing_from(&self, req: &EmbeddingRequest) -> EmbeddingRequest {
        let inputs = req
            .inputs
            .iter()
            .zip(&self.found)
            .filter(|(_, found)| found.is_none())
            .map(|(input, _)| input.clone())
            .collect();
        EmbeddingRequest { inputs, ..req.clone() }
    }

    pub(crate) fn all_found(&self) -> bool {
        self.found.iter().all(Option::is_some)
    }

    /// What the items that were found would have cost.
    fn saved(&self) -> (u64, Option<Decimal>) {
        let tokens = self.found.iter().flatten().map(|e| e.info.tokens).sum();
        let cost = self.found.iter().flatten().filter_map(|e| saved_cost_of(&e.info)).reduce(|a, b| a + b);
        (tokens, cost)
    }

    fn vector_of(entry: &Entry) -> Option<EmbeddingVector> {
        serde_json::from_slice(&entry.body).ok()
    }

    /// An answer made entirely of cached items.
    pub(crate) fn serve(&self, state: &AppState, auth: &AuthContext, call_id: &str, model: &str) -> Option<Response> {
        let data: Option<Vec<EmbeddingVector>> =
            self.found.iter().map(|e| e.as_ref().and_then(Self::vector_of)).collect();
        let (tokens, saved_cost) = self.saved();
        let output = lv_types::EmbeddingOutput { model: model.to_string(), data: data?, usage: Usage::new(tokens, 0) };
        auth.note.update(|note| note.cache = Some(CacheNote { hit: true, saved_tokens: tokens, saved_cost }));
        let first = self.found.iter().flatten().next()?;
        let mut response = axum::response::IntoResponse::into_response(axum::Json(output.to_openai()));
        mark_served(state, &mut response, call_id, &first.info);
        Some(response)
    }

    /// Puts together what the cache had and what the provider sent, and keeps the new ones.
    pub(crate) fn merge(
        self,
        state: &AppState,
        auth: &AuthContext,
        req: &EmbeddingRequest,
        output: lv_types::EmbeddingOutput,
        meta: &ExecMeta,
    ) -> Result<lv_types::EmbeddingOutput, LvError> {
        let wanted = self.found.iter().filter(|f| f.is_none()).count();
        if output.data.len() != wanted {
            return Err(LvError::new(
                ErrorKind::InternalServer,
                format!("the provider returned {} embeddings for {wanted} inputs", output.data.len()),
            ));
        }
        let cost = state.engine.cost(meta, &output.usage, &CostContext::default()).map(|c| c.total);
        // The provider states the tokens of a batch, so each input takes a share by its length.
        let lengths: Vec<u64> = req
            .inputs
            .iter()
            .zip(&self.found)
            .filter(|(_, found)| found.is_none())
            .map(|(input, _)| chars_of(input).max(1))
            .collect();
        let total_length: u64 = lengths.iter().sum();
        let (saved_tokens, saved_cost) = self.saved();
        let billed = output.usage;
        let mut new = output.data.into_iter().zip(lengths);
        let mut data = Vec::with_capacity(self.found.len());
        let mut tokens_left = billed.prompt_tokens;
        let mut remaining = wanted;
        let cache = state.cache.get();
        for (key, found) in self.keys.into_iter().zip(self.found) {
            if let Some(entry) = found {
                let vector = Self::vector_of(&entry)
                    .ok_or_else(|| LvError::new(ErrorKind::InternalServer, "a cached embedding cannot be read"))?;
                data.push(vector);
                continue;
            }
            let Some((vector, length)) = new.next() else {
                continue;
            };
            remaining -= 1;
            let tokens = if remaining == 0 {
                tokens_left
            } else {
                (billed.prompt_tokens * length / total_length.max(1)).min(tokens_left)
            };
            tokens_left -= tokens;
            if let (Some(cache), Some(ttl)) = (cache.as_ref(), self.ttl) {
                let share = Decimal::from(length) / Decimal::from(total_length.max(1));
                let entry = Entry {
                    info: EntryInfo {
                        content_type: "application/json".into(),
                        created_at: Utc::now().timestamp(),
                        model_group: meta.model_group.clone(),
                        tokens,
                        cost: cost.map(|c| (c * share).normalize().to_string()),
                    },
                    body: serde_json::to_vec(&vector).unwrap_or_default(),
                };
                cache.write(state, key, &entry, ttl);
            }
            data.push(vector);
        }
        if saved_tokens > 0 || saved_cost.is_some() {
            auth.note.update(|note| note.cache = Some(CacheNote { hit: false, saved_tokens, saved_cost }));
        }
        Ok(lv_types::EmbeddingOutput {
            model: output.model,
            data,
            usage: Usage::new(billed.prompt_tokens + saved_tokens, 0),
        })
    }
}

/// The text of an uploaded form, with each file reduced to a hash, for keying what cannot be JSON.
pub(crate) fn form_question(fields: &[(String, lv_core::FormValue)]) -> Value {
    let parts: Vec<Value> = fields
        .iter()
        .map(|(name, value)| match value {
            lv_core::FormValue::Text(text) => json!([name, text]),
            lv_core::FormValue::File { filename, content_type, data } => {
                json!([name, filename, content_type, blake3::hash(data).to_hex().as_str()])
            }
        })
        .collect();
    Value::Array(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_read_the_same_from_a_body_and_a_header() {
        let mut body = Controls::default();
        body.read_body(&json!({"no-cache": true, "ttl": 60, "s-maxage": 5, "namespace": "mine", "use-cache": true}))
            .unwrap();
        let mut header = Controls::default();
        header.read_header("no-cache, ttl=60, s-maxage=5, namespace=mine, use-cache").unwrap();
        assert_eq!(body, header);
        assert_eq!(body.used(), ["no-cache", "use-cache", "ttl", "s-maxage", "namespace"]);
    }

    #[test]
    fn controls_that_make_no_sense_are_refused_rather_than_ignored() {
        for bad in [
            json!("no-cache"),
            json!({"ttl": "soon"}),
            json!({"ttl": -1}),
            json!({"no_cache": true}),
            json!({"namespace": 3}),
        ] {
            assert!(Controls::default().read_body(&bad).is_err(), "{bad}");
        }
        for bad in ["ttl", "ttl=soon", "namespace", "whatever"] {
            assert!(Controls::default().read_header(bad).is_err(), "{bad}");
        }
        assert!(valid_controls(&["no-cache".into()]).is_ok());
        assert!(valid_controls(&["no-cache".into(), "other".into()]).is_err());
    }

    #[test]
    fn how_a_request_is_treated_is_not_part_of_the_question() {
        let a = json!({"model": "m", "messages": [], "metadata": {"a": 1}, "tags": ["x"], "timeout": 3, "priority": 1});
        let b = json!({"model": "m", "messages": []});
        assert_eq!(canonical(&the_question(&a)), canonical(&the_question(&b)));
        let c = json!({"model": "m", "messages": [], "temperature": 0.5});
        assert_ne!(canonical(&the_question(&c)), canonical(&the_question(&b)));
        let d = json!({"model": "m", "messages": [], "user": "u"});
        assert_ne!(canonical(&the_question(&d)), canonical(&the_question(&b)), "users stay apart");
    }

    #[test]
    fn files_in_a_form_are_told_apart_by_what_they_hold() {
        let form = |data: &'static [u8]| {
            vec![
                ("model".to_string(), lv_core::FormValue::Text("m".into())),
                (
                    "file".to_string(),
                    lv_core::FormValue::File { filename: "a.wav".into(), content_type: None, data: data.into() },
                ),
            ]
        };
        assert_eq!(form_question(&form(b"one")), form_question(&form(b"one")));
        assert_ne!(form_question(&form(b"one")), form_question(&form(b"two")));
    }
}
