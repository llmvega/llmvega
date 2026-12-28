//! Deployment routing (ARCHITECTURE.md §5.4).
//!
//! A [`Router`] owns model groups, each a list of deployments. [`Router::execute`] resolves the
//! requested model to a group, filters deployments (circuit breaker, health, capacity, context
//! window, tags), picks one with the configured [`Strategy`], runs the caller's attempt function,
//! and on failure retries other deployments, updates breakers and finally walks the fallback
//! groups that match the error class. When every deployment is at capacity, requests can wait in
//! a priority queue instead of failing.
//!
//! The router is generic over the deployment payload `T`, so it knows nothing about providers or
//! HTTP. Shared state lives behind [`StateBackend`]: in memory for one instance, in Redis for
//! many.

pub mod auto;
pub mod backend;
mod queue;
pub mod redis_backend;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub use backend::{
    BreakerState, DeploymentSnapshot, FailurePolicy, HealthStatus, MemoryBackend, Outcome, StateBackend, now_ms,
};
use lv_types::{ErrorKind, LvError, error::Fallbacks};
use rand::{Rng, SeedableRng, rngs::StdRng};
pub use redis_backend::{RedisBackend, RedisBreaker, choose_tls_provider, redis_connection, redis_connection_waiting};
use tracing::Instrument;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    #[default]
    SimpleShuffle,
    RoundRobin,
    LeastBusy,
    LatencyBased,
    UsageBased,
    /// The cheapest priced deployments, weighted among equals; unpriced ones only when none is priced.
    CostBased,
}

/// What a deployment costs, per input token plus per output token; `None` when it has no known price.
pub type CostFn<T> = Arc<dyn Fn(&Deployment<T>) -> Option<f64> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct RouterSettings {
    pub strategy: Strategy,
    pub num_retries: u32,
    /// Per-error-class retry counts overriding `num_retries`.
    pub retry_policy: HashMap<ErrorKind, u32>,
    pub retry_backoff: Duration,
    pub max_backoff: Duration,
    pub allowed_fails: u32,
    /// Per-error-class `allowed_fails` overrides.
    pub allowed_fails_policy: HashMap<ErrorKind, u32>,
    pub cooldown: Duration,
    /// Upper bound for cooldowns that grow after failed half-open probes.
    pub max_cooldown: Duration,
    /// Concurrent probe requests allowed once a cooldown ends.
    pub half_open_probes: u32,
    pub fallbacks: BTreeMap<String, Vec<String>>,
    pub context_window_fallbacks: BTreeMap<String, Vec<String>>,
    pub content_policy_fallbacks: BTreeMap<String, Vec<String>>,
    pub default_fallbacks: Vec<String>,
    pub max_fallbacks: usize,
    pub latency_buffer: f64,
    /// Skip deployments whose latest health check failed (unless all of them failed).
    pub exclude_unhealthy: bool,
    /// Route by request tags (see [`RequestCtx::tags`]).
    pub enable_tag_filtering: bool,
    /// How long a request may wait for capacity; zero fails immediately unless the request sets
    /// a priority.
    pub queue_timeout: Duration,
    /// How long a call may take, for deployments without a timeout of their own.
    pub timeout: Duration,
    /// How long a stream may go quiet, for deployments without a timeout of their own.
    pub stream_timeout: Duration,
    /// How long a request may take in all, retries, waiting for capacity and fallbacks included.
    pub total_timeout: Option<Duration>,
    pub seed: Option<u64>,
}

impl Default for RouterSettings {
    fn default() -> Self {
        Self {
            strategy: Strategy::SimpleShuffle,
            num_retries: 2,
            retry_policy: HashMap::new(),
            retry_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(10),
            allowed_fails: 3,
            allowed_fails_policy: HashMap::new(),
            cooldown: Duration::from_secs(60),
            max_cooldown: Duration::from_secs(600),
            half_open_probes: 1,
            fallbacks: BTreeMap::new(),
            context_window_fallbacks: BTreeMap::new(),
            content_policy_fallbacks: BTreeMap::new(),
            default_fallbacks: Vec::new(),
            max_fallbacks: 5,
            latency_buffer: 0.1,
            exclude_unhealthy: false,
            enable_tag_filtering: false,
            queue_timeout: Duration::ZERO,
            timeout: Duration::from_secs(600),
            stream_timeout: Duration::from_secs(120),
            total_timeout: None,
            seed: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeploymentInfo {
    pub id: String,
    pub weight: u32,
    pub order: u32,
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
    pub max_parallel: Option<u32>,
    /// Context window; requests estimated to exceed it skip this deployment.
    pub max_input_tokens: Option<u64>,
    pub tags: Vec<String>,
    /// Where it runs, for callers limited to certain regions.
    pub region: Option<String>,
}

impl DeploymentInfo {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            weight: 1,
            order: 0,
            rpm: None,
            tpm: None,
            max_parallel: None,
            max_input_tokens: None,
            tags: vec![],
            region: None,
        }
    }
}

/// The deployments a name routes to, and what a wildcard group's `*` stood for in it.
pub type Matched<T> = (Vec<Arc<Deployment<T>>>, Option<String>);

#[derive(Debug)]
pub struct Deployment<T> {
    pub info: DeploymentInfo,
    pub group: String,
    pub payload: T,
}

/// Per-request routing inputs.
#[derive(Debug, Clone, Default)]
pub struct RequestCtx {
    /// Estimated prompt size, compared against `max_input_tokens`.
    pub estimated_input_tokens: u64,
    pub tags: Vec<String>,
    /// Lower is more urgent. Setting it lets the request wait for capacity.
    pub priority: Option<i32>,
    /// Fallback groups for this request, replacing the configured ones.
    pub fallbacks: Option<Vec<String>>,
    /// Streaming requests track time to first token instead of total latency.
    pub streaming: bool,
    /// Models this caller may use. Fallbacks outside it are skipped, whoever configured them.
    pub access: ModelAccess,
    /// Fails the model asked for with this, without trying its deployments or counting it against
    /// them, so that its fallbacks are tried (for testing them).
    pub simulated_failure: Option<LvError>,
}

/// `pattern` may end in `*` (e.g. `openai/*`).
pub fn model_matches(pattern: &str, model: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => model.starts_with(prefix),
        None => pattern == model,
    }
}

/// Groups under this prefix belong to one team (`team:<id>/<name>`) and exist at runtime. Nothing
/// reaches one except through the [`ModelAccess`] of a caller in that team.
pub const PRIVATE_GROUP_PREFIX: &str = "team:";

/// The name of a team's own model group.
pub fn private_group(team: impl std::fmt::Display, name: &str) -> String {
    format!("{PRIVATE_GROUP_PREFIX}{team}/{name}")
}

/// What a request may reach. A model has to be on every allow-list (none means any model). A name
/// may first be translated by the caller's aliases, then to their team's own model of that name;
/// lists are checked against the translated public name. Deployments can be limited to regions.
#[derive(Debug, Clone, Default)]
pub struct ModelAccess {
    lists: Vec<Vec<String>>,
    aliases: Arc<HashMap<String, String>>,
    regions: Vec<String>,
    team: Option<String>,
    team_models: Arc<HashSet<String>>,
    /// Deployments out of bounds for now, such as those past their budget.
    withheld: Arc<HashSet<String>>,
    /// For one group, the only deployments to use, in the order to try them (a routing plugin's).
    preferred: Option<(String, Arc<Vec<String>>)>,
}

impl ModelAccess {
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// Adds an allow-list; an empty one restricts nothing.
    pub fn and(mut self, list: Vec<String>) -> Self {
        if !list.is_empty() {
            self.lists.push(list);
        }
        self
    }

    /// Requires an exact set, which unlike [`ModelAccess::and`] may be empty and allow nothing.
    pub fn exactly(mut self, list: Vec<String>) -> Self {
        self.lists.push(list);
        self
    }

    /// What this caller's names mean.
    pub fn with_aliases(mut self, aliases: Arc<HashMap<String, String>>) -> Self {
        self.aliases = aliases;
        self
    }

    /// Limits requests to deployments in these regions, with entries ending in `*` as prefixes. A
    /// deployment that states no region is not served, because it could be anywhere.
    pub fn in_regions(mut self, regions: Vec<String>) -> Self {
        if !regions.is_empty() {
            self.regions = regions;
        }
        self
    }

    /// Lets this caller reach the models their team brought, under the names given.
    pub fn in_team(mut self, team: impl std::fmt::Display, models: Arc<HashSet<String>>) -> Self {
        self.team = Some(format!("{PRIVATE_GROUP_PREFIX}{team}/"));
        self.team_models = models;
        self
    }

    /// The same access, with one name sent somewhere else for this request.
    pub fn redirected(mut self, model: &str, target: &str) -> Self {
        let mut aliases = (*self.aliases).clone();
        aliases.insert(model.to_string(), target.to_string());
        self.aliases = Arc::new(aliases);
        self
    }

    /// The name a requested model translates to, before any team's own model.
    pub fn public_name<'a>(&'a self, model: &'a str) -> &'a str {
        self.aliases.get(model).map_or(model, String::as_str)
    }

    /// The group a requested name routes to.
    pub fn route(&self, model: &str) -> String {
        let public = self.public_name(model);
        match &self.team {
            Some(prefix) if self.team_models.contains(public) => format!("{prefix}{public}"),
            _ => public.to_string(),
        }
    }

    /// The regions this caller is limited to, as text that is the same however they were listed.
    pub fn regions_key(&self) -> String {
        let mut regions = self.regions.clone();
        regions.sort();
        regions.join(",")
    }

    /// Whether this caller may reach a team's own group. Any other name is unaffected.
    pub fn reaches_private(&self, group: &str) -> bool {
        !group.starts_with(PRIVATE_GROUP_PREFIX) || self.team.as_deref().is_some_and(|prefix| group.starts_with(prefix))
    }

    pub fn allows(&self, model: &str) -> bool {
        let public = self.public_name(model);
        !public.starts_with(PRIVATE_GROUP_PREFIX)
            && self.lists.iter().all(|list| list.iter().any(|pattern| model_matches(pattern, public)))
    }

    /// Keeps requests away from these deployments, trying what else can serve them.
    pub fn withholding(mut self, deployments: HashSet<String>) -> Self {
        self.withheld = Arc::new(deployments);
        self
    }

    /// Within `group`, uses only these deployments, the first available of them, then the next.
    /// The configured strategy, weights and order do not apply there; everything else still does.
    pub fn preferring(mut self, group: &str, deployments: Vec<String>) -> Self {
        self.preferred = Some((group.to_string(), Arc::new(deployments)));
        self
    }

    fn region_allowed(&self, region: Option<&str>) -> bool {
        self.regions.is_empty() || region.is_some_and(|r| self.regions.iter().any(|p| model_matches(p, r)))
    }
}

/// Context for one attempt, passed to the caller's attempt function.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub group: String,
    /// The text matched by `*` when the group name is a wildcard pattern.
    pub wildcard_capture: Option<String>,
    /// 1-based attempt number across retries and fallbacks.
    pub number: u32,
    /// The timeouts in force when the attempt began, for deployments without their own.
    pub timeout: Duration,
    pub stream_timeout: Duration,
}

/// What happened while serving a request.
#[derive(Debug, Clone, Default)]
pub struct ExecMeta {
    /// Group that produced the response (differs from the requested one after a fallback).
    pub model_group: String,
    pub deployment_id: String,
    pub attempts: u32,
    /// Fallback groups tried, in order.
    pub fallbacks: Vec<String>,
    /// Time spent waiting for capacity.
    pub queued: Duration,
    /// The text matched by `*` in the group that served it.
    pub wildcard_capture: Option<String>,
}

/// Holds a deployment's in-flight slot until dropped. Returned by [`Router::execute_leased`] so
/// streams stay counted as busy until they end.
pub struct LeaseGuard {
    backend: Arc<dyn StateBackend>,
    id: String,
    lease: u64,
    released: bool,
}

impl LeaseGuard {
    /// Releases the slot now, so the next routing decision already sees it free.
    pub async fn release(mut self) {
        self.released = true;
        if let Err(e) = self.backend.release(&self.id, self.lease).await {
            tracing::warn!(deployment = %self.id, error = %e, "could not release in-flight lease");
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let backend = self.backend.clone();
        let id = std::mem::take(&mut self.id);
        let lease = self.lease;
        let release = async move {
            if let Err(e) = backend.release(&id, lease).await {
                tracing::warn!(deployment = %id, error = %e, "could not release in-flight lease");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(release);
            }
            Err(_) => futures_lite_block_on(release),
        }
    }
}

/// Drops outside a runtime (rare: shutdown) release synchronously on a temporary runtime.
fn futures_lite_block_on(f: impl Future<Output = ()>) {
    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
        rt.block_on(f);
    }
}

struct Group<T> {
    name: String,
    /// `(prefix, suffix)` for wildcard names such as `openai/*`.
    pattern: Option<(String, String)>,
    deployments: Vec<Arc<Deployment<T>>>,
}

/// Why a group had no eligible deployment.
enum PickError {
    /// Everything usable is at its rpm/tpm/parallel limit: worth waiting.
    Capacity,
    Other(LvError),
}

pub struct Router<T> {
    /// The groups as configured in the file.
    configured: Vec<Arc<Group<T>>>,
    /// The groups in use: the file's, with deployments added at run time joined to them and groups
    /// of their own. Replaced as a whole when those change.
    groups: RwLock<Arc<Vec<Arc<Group<T>>>>>,
    /// Teams' own groups, replaced as a whole when they change.
    private: RwLock<Arc<HashMap<String, Arc<Group<T>>>>>,
    /// Replaced as a whole when changed while running; each decision reads the settings once.
    settings: RwLock<Arc<RouterSettings>>,
    backend: Arc<dyn StateBackend>,
    rng: Mutex<StdRng>,
    leases: AtomicU64,
    queue: queue::PriorityQueue,
    /// Prices deployments for cost-based routing.
    cost: RwLock<Option<CostFn<T>>>,
}

fn backend_warning(e: &str) {
    tracing::warn!(error = %e, "routing state unavailable; routing without shared state");
}

impl<T: Send + Sync + 'static> Router<T> {
    /// A router with process-local state.
    pub fn new(groups: Vec<(String, Vec<(DeploymentInfo, T)>)>, settings: RouterSettings) -> Self {
        Self::with_backend(groups, settings, Arc::new(MemoryBackend::default()))
    }

    /// A router whose state lives in `backend` (shared with other instances).
    pub fn with_backend(
        groups: Vec<(String, Vec<(DeploymentInfo, T)>)>,
        settings: RouterSettings,
        backend: Arc<dyn StateBackend>,
    ) -> Self {
        let rng = match settings.seed {
            Some(seed) => StdRng::seed_from_u64(seed),
            None => StdRng::from_os_rng(),
        };
        let configured: Vec<Arc<Group<T>>> =
            groups.into_iter().map(|(name, deps)| Arc::new(Self::group(name, deps))).collect();
        // Lease ids only need to be unique per deployment across instances.
        let lease_seed = rand::rng().random::<u64>() >> 16 << 16;
        Self {
            groups: RwLock::new(Arc::new(configured.clone())),
            configured,
            private: RwLock::default(),
            settings: RwLock::new(Arc::new(settings)),
            backend,
            rng: Mutex::new(rng),
            leases: AtomicU64::new(lease_seed),
            queue: queue::PriorityQueue::default(),
            cost: RwLock::default(),
        }
    }

    fn group(name: String, deps: Vec<(DeploymentInfo, T)>) -> Group<T> {
        Group {
            pattern: name.split_once('*').map(|(p, s)| (p.to_string(), s.to_string())),
            deployments: deps
                .into_iter()
                .map(|(info, payload)| Arc::new(Deployment { info, group: name.clone(), payload }))
                .collect(),
            name,
        }
    }

    /// Replaces every team's own groups. Requests already running keep the deployment they hold.
    pub fn set_private_groups(&self, groups: Vec<(String, Vec<(DeploymentInfo, T)>)>) {
        let map = groups.into_iter().map(|(name, deps)| (name.clone(), Arc::new(Self::group(name, deps)))).collect();
        *self.private.write().unwrap() = Arc::new(map);
    }

    /// Replaces the deployments added at run time. Each joins the file's group of the same name, after
    /// the file's own deployments, or makes a group of its own. Requests already running keep the
    /// deployment they hold.
    pub fn set_stored_groups(&self, stored: Vec<(String, Vec<(DeploymentInfo, T)>)>) {
        let mut added: HashMap<String, Vec<Arc<Deployment<T>>>> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for (name, deps) in stored {
            if !added.contains_key(&name) {
                order.push(name.clone());
            }
            let list = added.entry(name.clone()).or_default();
            list.extend(
                deps.into_iter().map(|(info, payload)| Arc::new(Deployment { info, group: name.clone(), payload })),
            );
        }
        let mut groups: Vec<Arc<Group<T>>> = self
            .configured
            .iter()
            .map(|g| match added.remove(&g.name) {
                Some(extra) => Arc::new(Group {
                    name: g.name.clone(),
                    pattern: g.pattern.clone(),
                    deployments: g.deployments.iter().cloned().chain(extra).collect(),
                }),
                None => g.clone(),
            })
            .collect();
        for name in order {
            if let Some(deployments) = added.remove(&name) {
                let pattern = name.split_once('*').map(|(p, s)| (p.to_string(), s.to_string()));
                groups.push(Arc::new(Group { name, pattern, deployments }));
            }
        }
        *self.groups.write().unwrap() = Arc::new(groups);
    }

    fn public(&self) -> Arc<Vec<Arc<Group<T>>>> {
        self.groups.read().unwrap().clone()
    }

    /// The settings in use now.
    pub fn settings(&self) -> Arc<RouterSettings> {
        self.settings.read().unwrap().clone()
    }

    /// Puts other settings in use. Requests already running keep the ones they started with for the
    /// attempt in progress; their next decision uses these. The random seed stays as it was.
    pub fn set_settings(&self, settings: RouterSettings) {
        *self.settings.write().unwrap() = Arc::new(settings);
    }

    pub fn backend(&self) -> &Arc<dyn StateBackend> {
        &self.backend
    }

    /// Names of all non-wildcard groups.
    pub fn group_names(&self) -> Vec<String> {
        self.public().iter().filter(|g| g.pattern.is_none()).map(|g| g.name.clone()).collect()
    }

    /// The deployments a name routes to, a team's own included.
    pub fn deployments_of(&self, group: &str) -> Vec<Arc<Deployment<T>>> {
        self.resolve(group).map_or_else(Vec::new, |(group, _)| group.deployments.clone())
    }

    /// Every deployment, with the name of the group it is in.
    pub fn grouped_deployments(&self) -> Vec<(String, Arc<Deployment<T>>)> {
        self.public().iter().flat_map(|g| g.deployments.iter().map(move |d| (g.name.clone(), d.clone()))).collect()
    }

    /// Every deployment in the groups in use (teams' own excepted).
    pub fn deployments(&self) -> Vec<Arc<Deployment<T>>> {
        self.public().iter().flat_map(|g| g.deployments.iter().cloned()).collect()
    }

    /// Current state of the given deployments.
    pub async fn snapshots(&self, ids: &[String]) -> Result<Vec<DeploymentSnapshot>, String> {
        self.backend.snapshot(ids, now_ms()).await
    }

    pub async fn status(&self, id: &str) -> DeploymentSnapshot {
        self.snapshots(&[id.to_string()]).await.ok().and_then(|mut v| v.pop()).unwrap_or_default()
    }

    /// Records tokens consumed by a deployment (TPM limits and usage-based routing).
    pub async fn record_tokens(&self, deployment_id: &str, tokens: u64) {
        if let Err(e) = self.backend.record_usage(deployment_id, 0, tokens, now_ms()).await {
            backend_warning(&e);
        }
    }

    pub async fn set_health(&self, deployment_id: &str, health: HealthStatus) {
        if let Err(e) = self.backend.set_health(deployment_id, health).await {
            backend_warning(&e);
        }
    }

    /// Resolves a requested model to `(group index, wildcard capture)`. Exact names win; among
    /// wildcard patterns the longest literal prefix wins.
    /// The deployments a name routes to, with the part of the name a wildcard group matched.
    pub fn deployments_matching(&self, model: &str) -> Option<Matched<T>> {
        self.resolve(model).map(|(group, capture)| (group.deployments.clone(), capture))
    }

    fn resolve(&self, model: &str) -> Option<(Arc<Group<T>>, Option<String>)> {
        // Checked first, so a wildcard group can never capture a team's name.
        if model.starts_with(PRIVATE_GROUP_PREFIX) {
            return self.private.read().unwrap().get(model).map(|g| (g.clone(), None));
        }
        let groups = self.public();
        if let Some(g) = groups.iter().find(|g| g.pattern.is_none() && g.name == model) {
            return Some((g.clone(), None));
        }
        groups
            .iter()
            .filter_map(|g| {
                let (prefix, suffix) = g.pattern.as_ref()?;
                let capture = model.strip_prefix(prefix.as_str())?.strip_suffix(suffix.as_str())?;
                (!capture.is_empty()).then(|| (g, prefix.len(), capture.to_string()))
            })
            .max_by_key(|(_, prefix_len, _)| *prefix_len)
            .map(|(g, _, capture)| (g.clone(), Some(capture)))
    }

    pub fn has_model(&self, model: &str) -> bool {
        self.resolve(model).is_some()
    }

    /// Sets how deployments are priced for cost-based routing.
    pub fn set_cost_fn(&self, f: CostFn<T>) {
        *self.cost.write().unwrap() = Some(f);
    }

    async fn pick(
        &self,
        group: &Group<T>,
        exclude: &HashSet<String>,
        ctx: &RequestCtx,
    ) -> Result<Arc<Deployment<T>>, PickError> {
        let settings = self.settings();
        let now = now_ms();
        let deps: Vec<&Arc<Deployment<T>>> =
            group.deployments.iter().filter(|d| !exclude.contains(&d.info.id)).collect();
        let ids: Vec<String> = deps.iter().map(|d| d.info.id.clone()).collect();
        let snaps = match self.backend.snapshot(&ids, now).await {
            Ok(s) => s,
            Err(e) => {
                backend_warning(&e);
                vec![DeploymentSnapshot::default(); ids.len()]
            }
        };
        let mut cands: Vec<(&Arc<Deployment<T>>, &DeploymentSnapshot)> = deps.into_iter().zip(snaps.iter()).collect();

        // Before anything else: a caller limited to a region must never be served outside it.
        let before = cands.len();
        cands.retain(|(d, _)| ctx.access.region_allowed(d.info.region.as_deref()));
        if cands.is_empty() && before > 0 {
            return Err(PickError::Other(LvError::new(
                ErrorKind::NoDeploymentsAvailable,
                format!("no deployment of `{}` runs in a region this caller may use", group.name),
            )));
        }

        // Past their budget, which is known before the attempt is paid for. Not a capacity problem,
        // so nothing would come of waiting: this goes straight to whatever falls back.
        let before = cands.len();
        cands.retain(|(d, _)| !ctx.access.withheld.contains(&d.info.id));
        if cands.is_empty() && before > 0 {
            return Err(PickError::Other(LvError::new(
                ErrorKind::BudgetExceeded,
                format!("every deployment of `{}` has used up its budget", group.name),
            )));
        }

        // A routing plugin chose which deployments may serve this request.
        if let Some((_, order)) = ctx.access.preferred.as_ref().filter(|(g, _)| *g == group.name) {
            let before = cands.len();
            cands.retain(|(d, _)| order.contains(&d.info.id));
            if cands.is_empty() && before > 0 {
                return Err(PickError::Other(LvError::new(
                    ErrorKind::NoDeploymentsAvailable,
                    format!("none of the deployments chosen for this request is one of `{}`'s", group.name),
                )));
            }
        }

        // Context window: skipping saves a guaranteed failure. If nothing fits, report it as a
        // context-window error so context-window fallbacks apply.
        if ctx.estimated_input_tokens > 0 {
            let before = cands.len();
            cands.retain(|(d, _)| d.info.max_input_tokens.is_none_or(|m| ctx.estimated_input_tokens <= m));
            if cands.is_empty() && before > 0 {
                return Err(PickError::Other(LvError::new(
                    ErrorKind::ContextWindowExceeded,
                    format!(
                        "the request (~{} tokens) exceeds the context window of every deployment of `{}`",
                        ctx.estimated_input_tokens, group.name
                    ),
                )));
            }
        }
        if settings.enable_tag_filtering {
            let tagged = |d: &Deployment<T>, t: &str| d.info.tags.iter().any(|x| x == t);
            if ctx.tags.is_empty() {
                // Untagged requests prefer deployments tagged `default`, if any exist.
                if cands.iter().any(|(d, _)| tagged(d, "default")) {
                    cands.retain(|(d, _)| tagged(d, "default"));
                }
            } else {
                cands.retain(|(d, _)| ctx.tags.iter().any(|t| tagged(d, t)));
                if cands.is_empty() {
                    return Err(PickError::Other(LvError::new(
                        ErrorKind::NoDeploymentsAvailable,
                        format!("no deployment of `{}` matches tags {:?}", group.name, ctx.tags),
                    )));
                }
            }
        }
        if settings.exclude_unhealthy && cands.iter().any(|(_, s)| s.health.as_ref().is_none_or(|h| h.healthy)) {
            cands.retain(|(_, s)| s.health.as_ref().is_none_or(|h| h.healthy));
        }

        let mut cooling: Vec<Duration> = Vec::new();
        cands.retain(|(_, s)| {
            let ok = s.admits(now, settings.half_open_probes);
            if !ok && let Some(r) = s.cooldown_remaining(now) {
                cooling.push(r);
            }
            ok
        });
        let breaker_ok = !cands.is_empty();
        cands.retain(|(d, s)| {
            d.info.rpm.is_none_or(|rpm| s.minute_requests < rpm)
                && d.info.tpm.is_none_or(|tpm| s.minute_tokens < tpm)
                && d.info.max_parallel.is_none_or(|m| s.in_flight < m)
        });
        if cands.is_empty() {
            if breaker_ok {
                return Err(PickError::Capacity);
            }
            let mut err = LvError::new(
                ErrorKind::NoDeploymentsAvailable,
                format!("no deployment of `{}` is currently available", group.name),
            );
            if !cooling.is_empty() {
                err.message.push_str(" (all eligible deployments are cooling down)");
                err = err.with_retry_after(cooling.into_iter().min());
            }
            return Err(PickError::Other(err));
        }

        // Only those chosen are left by now: the first of them still available, in the order chosen.
        if let Some((_, order)) = ctx.access.preferred.as_ref().filter(|(g, _)| *g == group.name)
            && let Some(chosen) = order.iter().find_map(|id| cands.iter().find(|(d, _)| d.info.id == *id))
        {
            return Ok(chosen.0.clone());
        }

        let min_order = cands.iter().map(|(d, _)| d.info.order).min().unwrap_or(0);
        cands.retain(|(d, _)| d.info.order == min_order);
        let chosen = match settings.strategy {
            Strategy::SimpleShuffle => self.weighted_random(&cands),
            Strategy::RoundRobin => {
                let n = self.backend.next_round_robin(&group.name).await.unwrap_or_else(|e| {
                    backend_warning(&e);
                    self.rng.lock().unwrap().random()
                });
                cands[(n % cands.len() as u64) as usize].0
            }
            Strategy::LeastBusy => {
                let min = cands.iter().map(|(_, s)| s.in_flight).min().unwrap_or(0);
                let least: Vec<_> = cands.iter().copied().filter(|(_, s)| s.in_flight == min).collect();
                self.weighted_random(&least)
            }
            Strategy::LatencyBased => {
                // Unmeasured deployments report 0 so they get explored first.
                let lat = |s: &DeploymentSnapshot| {
                    if ctx.streaming { s.ttft_ms.or(s.latency_ms) } else { s.latency_ms }.unwrap_or(0.0)
                };
                let fastest = cands.iter().map(|(_, s)| lat(s)).fold(f64::INFINITY, f64::min);
                let limit = fastest * (1.0 + settings.latency_buffer);
                let near: Vec<_> = cands.iter().copied().filter(|(_, s)| lat(s) <= limit).collect();
                self.weighted_random(&near)
            }
            Strategy::UsageBased => {
                let min = cands.iter().map(|(_, s)| s.minute_tokens).min().unwrap_or(0);
                let least: Vec<_> = cands.iter().copied().filter(|(_, s)| s.minute_tokens == min).collect();
                self.weighted_random(&least)
            }
            Strategy::CostBased => {
                let cost = self.cost.read().unwrap().clone();
                let priced: Vec<_> = cands
                    .iter()
                    .filter_map(|c| Some((*c, cost.as_ref()?(c.0).filter(|p| p.is_finite() && *p >= 0.0)?)))
                    .collect();
                match priced.iter().map(|(_, p)| *p).reduce(f64::min) {
                    Some(min) => {
                        // Prices this close are treated as equal, so weights still spread the load.
                        let cheapest: Vec<_> =
                            priced.iter().filter(|(_, p)| *p <= min * (1.0 + 1e-9)).map(|(c, _)| *c).collect();
                        self.weighted_random(&cheapest)
                    }
                    None => self.weighted_random(&cands),
                }
            }
        };
        Ok(chosen.clone())
    }

    fn weighted_random<'a>(&self, cands: &[(&'a Arc<Deployment<T>>, &DeploymentSnapshot)]) -> &'a Arc<Deployment<T>> {
        if cands.len() == 1 {
            return cands[0].0;
        }
        let total: u64 = cands.iter().map(|(d, _)| d.info.weight as u64).sum();
        let mut roll = self.rng.lock().unwrap().random_range(0..total.max(1));
        for (d, _) in cands {
            if roll < d.info.weight as u64 {
                return d;
            }
            roll -= d.info.weight as u64;
        }
        cands[cands.len() - 1].0
    }

    fn backoff(&self, retry: u32, hint: Option<Duration>) -> Duration {
        let s = self.settings();
        let exp = s.retry_backoff.saturating_mul(2u32.saturating_pow(retry.saturating_sub(1)));
        let capped = exp.min(s.max_backoff);
        // Full jitter keeps synchronized clients from retrying in lockstep.
        let jittered = capped.mul_f64(self.rng.lock().unwrap().random_range(0.5..=1.0));
        jittered.max(hint.unwrap_or_default().min(s.max_backoff))
    }

    fn fallback_groups(&self, group: &str, err: &LvError, ctx: &RequestCtx, withheld: bool) -> Vec<String> {
        let s = self.settings();
        let generic = || {
            ctx.fallbacks
                .clone()
                .or_else(|| s.fallbacks.get(group).cloned())
                .unwrap_or_else(|| s.default_fallbacks.clone())
        };
        match err.kind.fallbacks() {
            // A caller out of budget is out of budget anywhere. Deployments out of budget are not:
            // going elsewhere is what stopping them is for.
            Fallbacks::None if err.kind == ErrorKind::BudgetExceeded && withheld => generic(),
            Fallbacks::None => vec![],
            Fallbacks::ContextWindow => s.context_window_fallbacks.get(group).cloned().unwrap_or_else(generic),
            Fallbacks::ContentPolicy => s.content_policy_fallbacks.get(group).cloned().unwrap_or_else(generic),
            Fallbacks::Generic => generic(),
        }
    }

    fn failure_policy(&self, err: &LvError, group_size: usize) -> FailurePolicy {
        let s = self.settings();
        FailurePolicy {
            immediate: matches!(err.kind, ErrorKind::RateLimit | ErrorKind::Authentication | ErrorKind::NotFound),
            allowed_fails: s.allowed_fails_policy.get(&err.kind).copied().unwrap_or(s.allowed_fails),
            cooldown: s.cooldown,
            max_cooldown: s.max_cooldown,
            retry_after: err.retry_after,
            group_size,
        }
    }

    /// Runs `attempt` against deployments of `model`'s group with retries, breakers and
    /// fallbacks. `attempt` must be safe to call more than once.
    pub async fn execute<R, F, Fut>(&self, model: &str, ctx: &RequestCtx, attempt: F) -> Result<(R, ExecMeta), LvError>
    where
        F: Fn(Arc<Deployment<T>>, Attempt) -> Fut,
        Fut: Future<Output = Result<R, LvError>>,
    {
        self.run(model, ctx, attempt, false).await.map(|(r, meta, _released)| (r, meta))
    }

    /// Like [`Router::execute`], but hands back the successful attempt's in-flight lease, which
    /// stays held until the guard is dropped (e.g. when a stream ends).
    pub async fn execute_leased<R, F, Fut>(
        &self,
        model: &str,
        ctx: &RequestCtx,
        attempt: F,
    ) -> Result<(R, ExecMeta, LeaseGuard), LvError>
    where
        F: Fn(Arc<Deployment<T>>, Attempt) -> Fut,
        Fut: Future<Output = Result<R, LvError>>,
    {
        self.run(model, ctx, attempt, true).await
    }

    async fn run<R, F, Fut>(
        &self,
        model: &str,
        ctx: &RequestCtx,
        attempt: F,
        hold_lease: bool,
    ) -> Result<(R, ExecMeta, LeaseGuard), LvError>
    where
        F: Fn(Arc<Deployment<T>>, Attempt) -> Fut,
        Fut: Future<Output = Result<R, LvError>>,
    {
        let Some(limit) = self.settings().total_timeout else {
            return self.run_unbounded(model, ctx, attempt, hold_lease).await;
        };
        // Every attempt, wait and fallback together; a stream counts until its response starts.
        tokio::time::timeout(limit, self.run_unbounded(model, ctx, attempt, hold_lease)).await.unwrap_or_else(|_| {
            Err(LvError::new(
                ErrorKind::Timeout,
                format!(
                    "no answer within the {} ms allowed for a request, retries and fallbacks included",
                    limit.as_millis()
                ),
            ))
        })
    }

    async fn run_unbounded<R, F, Fut>(
        &self,
        model: &str,
        ctx: &RequestCtx,
        attempt: F,
        hold_lease: bool,
    ) -> Result<(R, ExecMeta, LeaseGuard), LvError>
    where
        F: Fn(Arc<Deployment<T>>, Attempt) -> Fut,
        Fut: Future<Output = Result<R, LvError>>,
    {
        let not_found =
            || LvError::new(ErrorKind::NotFound, format!("model `{model}` does not exist")).with_param("model");
        let target = ctx.access.route(model);
        // Answered the same as a missing model, so a team's models cannot be probed for.
        if !ctx.access.reaches_private(&target) {
            return Err(not_found());
        }
        let (group, capture) = self.resolve(&target).ok_or_else(not_found)?;
        let mut meta = ExecMeta::default();
        let primary = group.name.clone();
        let err = match &ctx.simulated_failure {
            Some(e) => e.clone(),
            None => match self.execute_group(&group, capture, ctx, &attempt, &mut meta, hold_lease).await {
                Ok((r, lease)) => return Ok((r, meta, lease)),
                Err(e) => e,
            },
        };
        let mut last_err = err.clone();
        // Filtered before the limit, so skipped groups do not use up the allowed ones' places.
        let withheld =
            !group.deployments.is_empty() && group.deployments.iter().all(|d| ctx.access.withheld.contains(&d.info.id));
        let groups = self.fallback_groups(&primary, &err, ctx, withheld);
        let (allowed, denied): (Vec<String>, Vec<String>) = groups.into_iter().partition(|fb| ctx.access.allows(fb));
        if !denied.is_empty() {
            tracing::info!(from = %primary, ?denied, "skipping fallbacks this caller may not use");
        }
        for fb in allowed.into_iter().take(self.settings().max_fallbacks) {
            let Some((fallback, fcap)) = self.resolve(&ctx.access.route(&fb)) else { continue };
            // Without the message, which can quote the prompt. It is there at debug level.
            tracing::info!(from = %primary, to = %fb, kind = ?last_err.kind, "falling back");
            tracing::debug!(error = %last_err, "what the fallback follows");
            meta.fallbacks.push(fb);
            match self.execute_group(&fallback, fcap, ctx, &attempt, &mut meta, hold_lease).await {
                Ok((r, lease)) => return Ok((r, meta, lease)),
                Err(e) => last_err = e,
            }
        }
        let model_group = if meta.model_group.is_empty() { primary } else { meta.model_group };
        last_err.origin = Some(Box::new(lv_types::ErrorOrigin {
            model_group,
            deployment_id: meta.deployment_id,
            attempts: meta.attempts,
            fallbacks: meta.fallbacks,
        }));
        Err(last_err)
    }

    /// Picks a deployment, waiting in the priority queue while the group is at capacity.
    async fn pick_or_wait(
        &self,
        group: &Group<T>,
        exclude: &HashSet<String>,
        ctx: &RequestCtx,
        meta: &mut ExecMeta,
    ) -> Result<Arc<Deployment<T>>, LvError> {
        let wait_budget = match (ctx.priority, self.settings().queue_timeout) {
            (Some(_), t) if t.is_zero() => Duration::from_secs(30),
            (_, t) => t,
        };
        let name = &group.name;
        let started = Instant::now();
        let mut ticket = None;
        loop {
            let my_turn = ticket.as_ref().is_none_or(|t| self.queue.is_first(name, t));
            if my_turn {
                match self.pick(group, exclude, ctx).await {
                    Ok(d) => {
                        if let Some(t) = ticket.take() {
                            self.queue.leave(name, &t);
                        }
                        meta.queued += started.elapsed();
                        return Ok(d);
                    }
                    Err(PickError::Other(e)) => {
                        if let Some(t) = ticket.take() {
                            self.queue.leave(name, &t);
                        }
                        return Err(e);
                    }
                    Err(PickError::Capacity) => {}
                }
            }
            if started.elapsed() >= wait_budget {
                if let Some(t) = ticket.take() {
                    self.queue.leave(name, &t);
                }
                let mut e = LvError::new(
                    ErrorKind::RateLimit,
                    format!("every deployment of `{name}` is at its rate or concurrency limit"),
                );
                e = e.with_retry_after(Some(Duration::from_secs(1)));
                return Err(e);
            }
            if ticket.is_none() {
                ticket = Some(self.queue.join(name, ctx.priority.unwrap_or(i32::MAX)));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn execute_group<R, F, Fut>(
        &self,
        group: &Group<T>,
        capture: Option<String>,
        ctx: &RequestCtx,
        attempt: &F,
        meta: &mut ExecMeta,
        hold_lease: bool,
    ) -> Result<(R, LeaseGuard), LvError>
    where
        F: Fn(Arc<Deployment<T>>, Attempt) -> Fut,
        Fut: Future<Output = Result<R, LvError>>,
    {
        let group_size = group.deployments.len();
        let mut exclude: HashSet<String> = HashSet::new();
        let mut retries = 0;
        let mut last_err: Option<LvError> = None;
        loop {
            let pick = tracing::info_span!("router.pick", model_group = %group.name);
            let dep = match self.pick_or_wait(group, &exclude, ctx, meta).instrument(pick).await {
                Ok(d) => d,
                Err(e) => return Err(last_err.unwrap_or(e)),
            };
            meta.attempts += 1;
            meta.deployment_id = dep.info.id.clone();
            meta.model_group = group.name.clone();
            meta.wildcard_capture = capture.clone();
            let id = dep.info.id.clone();
            let lease_id = self.leases.fetch_add(1, Ordering::Relaxed);
            if let Err(e) = self.backend.acquire(&id, lease_id, now_ms()).await {
                backend_warning(&e);
            }
            let lease = LeaseGuard { backend: self.backend.clone(), id: id.clone(), lease: lease_id, released: false };
            let settings = self.settings();
            let ctx_attempt = Attempt {
                group: group.name.clone(),
                wildcard_capture: capture.clone(),
                number: meta.attempts,
                timeout: settings.timeout,
                stream_timeout: settings.stream_timeout,
            };
            let started = Instant::now();
            let call = tracing::info_span!(
                "provider.call",
                otel.kind = "client",
                deployment = %id,
                model_group = %group.name,
                attempt = meta.attempts,
                error.kind = tracing::field::Empty,
                otel.status_code = tracing::field::Empty,
            );
            let result = attempt(dep.clone(), ctx_attempt).instrument(call.clone()).await;
            if let Err(e) = &result {
                call.record("error.kind", tracing::field::debug(&e.kind));
                call.record("otel.status_code", "error");
            }
            drop(call);
            let now = now_ms();
            let mut lease = lease;
            let err = match result {
                Ok(r) => {
                    let outcome =
                        Outcome::Success { latency_ms: started.elapsed().as_secs_f64() * 1000.0, ttft: ctx.streaming };
                    // One backend call records the outcome and, unless the caller keeps the slot
                    // (an open stream), frees it.
                    if let Err(e) = self.backend.complete(&id, lease_id, outcome, !hold_lease, now).await {
                        backend_warning(&e);
                    }
                    lease.released = !hold_lease;
                    return Ok((r, lease));
                }
                Err(e) => e,
            };
            // Without the message, which can quote the prompt. It is there at debug level.
            tracing::warn!(deployment = %id, attempt = meta.attempts, kind = ?err.kind, "deployment attempt failed");
            tracing::debug!(deployment = %id, error = %err, "what the attempt failed with");
            let outcome = if err.kind.is_deployment_fault() {
                Outcome::Failure(self.failure_policy(&err, group_size))
            } else {
                Outcome::Neutral
            };
            if let Err(e) = self.backend.complete(&id, lease_id, outcome, true, now).await {
                backend_warning(&e);
            }
            lease.released = true;
            if !err.kind.is_deployment_fault() {
                return Err(err);
            }
            let max_retries = settings.retry_policy.get(&err.kind).copied().unwrap_or(settings.num_retries);
            if retries >= max_retries {
                return Err(err);
            }
            retries += 1;
            exclude.insert(id);
            let others_left = group.deployments.iter().any(|d| !exclude.contains(&d.info.id));
            if !others_left {
                if !err.kind.is_retryable() {
                    return Err(err);
                }
                // Every deployment has failed once: retry them after a backoff.
                exclude.clear();
                tokio::time::sleep(self.backoff(retries, err.retry_after)).await;
            }
            last_err = Some(err);
        }
    }
}

#[cfg(test)]
mod tests;
