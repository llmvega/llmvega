//! The LLMVega engine: resolves a requested model to deployments through the router and
//! executes the call with the matching provider adapter. It has no HTTP server and no database,
//! so the gateway and the Python SDK share it unchanged.

mod catalogue;
mod formats;
mod health;
mod mock;
mod pricing;

use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use lv_config::{Config, DeploymentMode, RoutingConfig};
use lv_providers::{ProviderAdapter, ProviderRegistry, Secret, SecretLookup, Target, exec};
use lv_router::{
    Attempt, Deployment, DeploymentInfo, DeploymentSnapshot, MemoryBackend, ModelAccess, RedisBackend, RequestCtx,
    Router, RouterSettings, StateBackend, Strategy,
};
use lv_types::{
    Conversation, EmbeddingOutput, EmbeddingRequest, ErrorKind, LvError, ModelOutput, OutputDelta, RerankOutput,
    RerankRequest, TransformReport,
};
use serde_json::Value;

pub use catalogue::{CatalogueEntry, PreviewRequest, RequestPreview};
pub use exec::{DeltaStream, FormValue, ForwardBody, Forwarded, NativeBody};
pub use formats::ClientFormat;
pub use health::HealthReport;
pub use lv_pricing::{Catalog, CatalogSource, CostBreakdown, CostContext, PriceEntry};
pub use lv_providers::NativeApi;
pub use lv_router::{BreakerState, ExecMeta, HealthStatus, private_group};
pub use pricing::{PriceAdjustments, PriceOverrides};

/// What the router needs to call one deployment.
pub struct DeploymentPayload {
    pub target: Target,
    pub adapter: Arc<dyn ProviderAdapter>,
    pub mode: DeploymentMode,
    /// What this deployment is priced as.
    pub pricing: pricing::DeploymentPricing,
    /// This deployment's own client, where it trusts another authority or presents a certificate.
    pub client: Option<reqwest::Client>,
}

impl DeploymentPayload {
    /// The client to call this deployment with: its own, or else `shared`.
    pub fn client_or<'a>(&'a self, shared: &'a reqwest::Client) -> &'a reqwest::Client {
        self.client.as_ref().unwrap_or(shared)
    }
}

pub struct ChatOutcome {
    pub output: ModelOutput,
    pub meta: ExecMeta,
    pub report: TransformReport,
}

pub struct StreamOutcome {
    pub stream: DeltaStream,
    pub meta: ExecMeta,
    pub report: TransformReport,
}

pub struct ForwardOutcome {
    pub response: Forwarded,
    pub meta: ExecMeta,
}

pub struct RerankOutcome {
    pub output: RerankOutput,
    pub meta: ExecMeta,
}

pub struct EmbedOutcome {
    pub output: EmbeddingOutput,
    pub meta: ExecMeta,
}

/// One row of [`Engine::deployments`].
#[derive(Debug, Clone)]
pub struct DeploymentView {
    pub id: String,
    pub group: String,
    pub provider: String,
    pub model: String,
    pub status: DeploymentSnapshot,
}

/// A deployment a routing plugin may choose.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub region: Option<String>,
    pub tags: Vec<String>,
    pub healthy: bool,
}

/// A batch handed to a provider.
#[derive(Debug, Clone)]
pub struct SubmittedBatch {
    pub deployment_id: String,
    pub provider: String,
    pub upstream_model: String,
    pub provider_file_id: String,
    pub provider_batch_id: String,
    /// In OpenAI's words.
    pub status: String,
}

/// One deployment of a model a team brought itself.
#[derive(Debug, Clone)]
pub struct TeamDeployment {
    pub id: String,
    /// See [`lv_router::private_group`].
    pub group: String,
    pub provider: String,
    pub model: String,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub api_version: Option<String>,
    pub region: Option<String>,
    pub credentials: std::collections::BTreeMap<String, String>,
    pub weight: u32,
    pub order: u32,
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
    pub max_parallel: Option<u32>,
    pub timeout: Option<Duration>,
    pub stream_timeout: Option<Duration>,
    pub max_input_tokens: Option<u64>,
    pub mode: DeploymentMode,
    pub tags: Vec<String>,
    /// The catalog model it is priced as, where `model` is a name of its own.
    pub base_model: Option<String>,
    /// Its own prices, such as `input_cost_per_token`, as decimal strings.
    pub prices: std::collections::BTreeMap<String, String>,
}

/// A deployment added at run time (`stored_models`); the same fields as a team's.
pub type StoredDeployment = TeamDeployment;

/// One deployment as configured, without credentials.
#[derive(Debug, Clone)]
pub struct ModelSettings {
    pub id: String,
    pub group: String,
    pub provider: String,
    pub model: String,
    pub mode: DeploymentMode,
    pub weight: u32,
    pub order: u32,
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
    pub max_parallel: Option<u32>,
    pub max_input_tokens: Option<u64>,
    pub region: Option<String>,
    pub tags: Vec<String>,
}

pub struct Engine {
    router: Arc<Router<DeploymentPayload>>,
    client: reqwest::Client,
    health_timeout: Duration,
    registry: ProviderRegistry,
    pricing: pricing::PricingState,
    aliases: std::sync::RwLock<Arc<ModelAliases>>,
}

/// The routing settings' other names for model groups.
#[derive(Debug, Default)]
pub struct ModelAliases {
    /// Each alias and the group it stands for.
    pub to: Arc<std::collections::HashMap<String, String>>,
    /// Aliases left out of model lists.
    pub hidden: std::collections::HashSet<String>,
}

impl ModelAliases {
    fn of(r: &RoutingConfig) -> Self {
        Self {
            to: Arc::new(r.model_group_alias.iter().map(|(k, v)| (k.clone(), v.model().to_string())).collect()),
            hidden: r.model_group_alias.iter().filter(|(_, v)| v.hidden()).map(|(k, _)| k.clone()).collect(),
        }
    }
}

/// Builds the client for a deployment with its own TLS settings, reading the files they name.
fn upstream_client(tls: &lv_config::UpstreamTls) -> Result<reqwest::Client, String> {
    let read = |what: &str, path: &str| std::fs::read(path).map_err(|e| format!("cannot read {what} `{path}`: {e}"));
    let ca = tls.ca_file.as_deref().map(|p| read("ca_file", p)).transpose()?;
    let identity = match (&tls.cert_file, &tls.key_file) {
        (Some(cert), Some(key)) => {
            let mut pem = read("cert_file", cert)?;
            pem.push(b'\n');
            pem.extend(read("key_file", key)?);
            Some(pem)
        }
        _ => None,
    };
    lv_http::build_client_with_tls(ca.as_deref(), identity.as_deref())
}

/// Connects the routing-state backend named in the config: Redis when configured, otherwise
/// process-local memory.
pub async fn state_backend(cfg: &Config) -> Result<Arc<dyn StateBackend>, LvError> {
    match &cfg.redis {
        Some(r) => {
            let b = RedisBackend::connect(&r.url, &r.namespace)
                .await
                .map_err(|e| LvError::internal(format!("cannot connect to Redis at the configured url: {e}")))?;
            Ok(Arc::new(b))
        }
        None => Ok(Arc::new(MemoryBackend::default())),
    }
}

impl Engine {
    /// An engine with process-local routing state.
    pub fn from_config(cfg: &Config, registry: &ProviderRegistry) -> Result<Self, LvError> {
        Self::from_config_with_backend(cfg, registry, Arc::new(MemoryBackend::default()))
    }

    pub fn from_config_with_backend(
        cfg: &Config,
        registry: &ProviderRegistry,
        backend: Arc<dyn StateBackend>,
    ) -> Result<Self, LvError> {
        Self::from_config_with(cfg, registry, backend, None)
    }

    /// As [`Engine::from_config_with_backend`], with `secrets` reading the `${secret:...}` references
    /// left in deployments' credentials each time a deployment is called.
    pub fn from_config_with(
        cfg: &Config,
        registry: &ProviderRegistry,
        backend: Arc<dyn StateBackend>,
        secrets: Option<Arc<dyn SecretLookup>>,
    ) -> Result<Self, LvError> {
        let r = &cfg.routing;
        let mut groups = Vec::new();
        for g in &cfg.model_groups {
            let mut deps = Vec::new();
            for (i, d) in g.deployments.iter().enumerate() {
                let adapter = registry.get(&d.provider).ok_or_else(|| {
                    let known: Vec<&str> = registry.ids().collect();
                    LvError::bad_request(format!(
                        "model group `{}`: unknown provider `{}` (known: {})",
                        g.name,
                        d.provider,
                        known.join(", ")
                    ))
                })?;
                let target = Target {
                    provider: d.provider.clone(),
                    model: d.model.clone(),
                    api_base: d.api_base.clone(),
                    api_key: d.api_key.clone().map(Secret::new),
                    api_version: d.api_version.clone(),
                    headers: d.headers.clone(),
                    // The routing settings' timeouts apply where a deployment has none, read at each call
                    // so that changing them while running takes effect.
                    timeout: d.timeout_ms.map(Duration::from_millis),
                    stream_timeout: d.stream_timeout_ms.map(Duration::from_millis),
                    region: d.region.clone(),
                    credentials: d.credentials.iter().map(|(k, v)| (k.clone(), Secret::new(v.clone()))).collect(),
                    secrets: secrets.clone(),
                };
                let info = DeploymentInfo {
                    id: d.resolved_id(&g.name, i),
                    weight: d.weight,
                    order: d.order,
                    rpm: d.rpm,
                    tpm: d.tpm,
                    max_parallel: d.max_parallel,
                    max_input_tokens: d.max_input_tokens,
                    tags: d.tags.clone(),
                    region: d.region.clone(),
                };
                let pricing = pricing::DeploymentPricing::from_config(d);
                let client = match &d.tls {
                    Some(tls) => Some(upstream_client(tls).map_err(|e| {
                        LvError::bad_request(format!("model group `{}`, deployment `{}`: tls: {e}", g.name, info.id))
                    })?),
                    None => None,
                };
                deps.push((info, DeploymentPayload { target, adapter, mode: d.mode, pricing, client }));
            }
            groups.push((g.name.clone(), deps));
        }
        let client =
            lv_http::build_client().map_err(|e| LvError::internal(format!("cannot build HTTP client: {e}")))?;
        let mut engine = Self::new(Router::with_backend(groups, router_settings(r), backend), client);
        engine.health_timeout = Duration::from_millis(r.health_check.timeout_ms);
        engine.registry = registry.clone();
        engine.pricing = pricing::PricingState::from_config(&cfg.pricing);
        engine.price_deployments_for_routing();
        *engine.aliases.get_mut().unwrap() = Arc::new(ModelAliases::of(r));
        Ok(engine)
    }

    /// Replaces the models teams brought themselves. They are not health-checked or listed with the
    /// deployment's own: a probe would spend a team's credit, and their state is the team's.
    pub fn set_team_models(&self, models: Vec<TeamDeployment>) {
        self.router.set_private_groups(self.runtime_groups(models, "team model"));
    }

    /// Replaces the deployments added at run time, which join the file's groups of the same name.
    pub fn set_stored_models(&self, models: Vec<StoredDeployment>) {
        self.router.set_stored_groups(self.runtime_groups(models, "stored model"));
    }

    /// Calls a deployment that is not routed to, once, as a health check would: to test settings
    /// before saving them. Answers how long it took.
    pub async fn test_deployment(&self, m: StoredDeployment) -> Result<f64, LvError> {
        let Some(adapter) = self.registry.get(&m.provider) else {
            return Err(LvError::new(ErrorKind::BadRequest, format!("unknown provider `{}`", m.provider)));
        };
        let (_, payload) = self.runtime_payload(m, adapter.clone());
        let started = std::time::Instant::now();
        health::probe(&self.client, &payload, "test", self.health_timeout).await?;
        Ok(started.elapsed().as_secs_f64() * 1000.0)
    }

    /// Every provider this gateway can call: its id, whether it needs credentials, and whether its
    /// default address is on the public internet. Sorted by id.
    pub fn providers(&self) -> Vec<(String, bool, bool)> {
        let mut out: Vec<(String, bool, bool)> = self
            .registry
            .ids()
            .filter_map(|id| {
                self.registry.get(id).map(|a| (id.to_string(), a.requires_credentials(), a.default_address_is_public()))
            })
            .collect();
        out.sort();
        out
    }

    /// Whether a provider calls with nothing but the credentials it is given, so needs some stated.
    pub fn provider_requires_credentials(&self, provider: &str) -> Option<bool> {
        self.registry.get(provider).map(|a| a.requires_credentials())
    }

    fn runtime_payload(
        &self,
        m: TeamDeployment,
        adapter: Arc<dyn ProviderAdapter>,
    ) -> (DeploymentInfo, DeploymentPayload) {
        let target = Target {
            provider: m.provider,
            model: m.model,
            api_base: m.api_base,
            api_key: m.api_key.map(Secret::new),
            api_version: m.api_version,
            headers: Default::default(),
            timeout: m.timeout,
            stream_timeout: m.stream_timeout,
            region: m.region.clone(),
            credentials: m.credentials.into_iter().map(|(k, v)| (k, Secret::new(v))).collect(),
            // Stored sealed in the database, never as references.
            secrets: None,
        };
        let info = DeploymentInfo {
            id: m.id,
            weight: m.weight,
            order: m.order,
            rpm: m.rpm,
            tpm: m.tpm,
            max_parallel: m.max_parallel,
            max_input_tokens: m.max_input_tokens,
            tags: m.tags,
            region: m.region,
        };
        let pricing = pricing::DeploymentPricing::new(m.base_model, &m.prices);
        (info, DeploymentPayload { target, adapter, mode: m.mode, pricing, client: None })
    }

    fn runtime_groups(
        &self,
        models: Vec<TeamDeployment>,
        what: &str,
    ) -> Vec<(String, Vec<(DeploymentInfo, DeploymentPayload)>)> {
        let mut groups: std::collections::BTreeMap<String, Vec<(DeploymentInfo, DeploymentPayload)>> =
            Default::default();
        for m in models {
            let Some(adapter) = self.registry.get(&m.provider) else {
                tracing::warn!(id = %m.id, provider = %m.provider, "skipping a {what} with an unknown provider");
                continue;
            };
            let group = m.group.clone();
            groups.entry(group).or_default().push(self.runtime_payload(m, adapter.clone()));
        }
        groups.into_iter().collect()
    }

    /// The model groups as configured, without credentials.
    pub fn model_settings(&self) -> Vec<ModelSettings> {
        self.router
            .deployments()
            .into_iter()
            .map(|d| ModelSettings {
                id: d.info.id.clone(),
                group: d.group.clone(),
                provider: d.payload.target.provider.clone(),
                model: d.payload.target.model.clone(),
                mode: d.payload.mode,
                weight: d.info.weight,
                order: d.info.order,
                rpm: d.info.rpm,
                tpm: d.info.tpm,
                max_parallel: d.info.max_parallel,
                max_input_tokens: d.info.max_input_tokens,
                region: d.info.region.clone(),
                tags: d.info.tags.clone(),
            })
            .collect()
    }

    /// Whether a provider of this name exists, and whether its default address is public.
    pub fn provider_default_is_public(&self, provider: &str) -> Option<bool> {
        self.registry.get(provider).map(|a| a.default_address_is_public())
    }

    pub fn new(router: Router<DeploymentPayload>, client: reqwest::Client) -> Self {
        let engine = Self {
            router: Arc::new(router),
            client,
            health_timeout: Duration::from_secs(30),
            registry: ProviderRegistry::default(),
            pricing: Default::default(),
            aliases: Default::default(),
        };
        engine.price_deployments_for_routing();
        engine
    }

    /// The routing settings in use now.
    pub fn routing(&self) -> Arc<RouterSettings> {
        self.router.settings()
    }

    /// Puts routing settings in use while running: the strategy, retries, cooldowns, fallbacks,
    /// default timeouts and the rest. Whether unhealthy deployments are skipped and the random seed
    /// stay as they are, since health checks and the seed are set when the gateway starts.
    pub fn set_routing(&self, r: &RoutingConfig) {
        let current = self.router.settings();
        let next =
            RouterSettings { exclude_unhealthy: current.exclude_unhealthy, seed: current.seed, ..router_settings(r) };
        self.router.set_settings(next);
        *self.aliases.write().unwrap() = Arc::new(ModelAliases::of(r));
    }

    /// The other names for model groups in use now.
    pub fn model_aliases(&self) -> Arc<ModelAliases> {
        self.aliases.read().unwrap().clone()
    }

    pub fn has_model(&self, model: &str) -> bool {
        self.router.has_model(model)
    }

    /// Public (non-wildcard) model group names.
    pub fn models(&self) -> Vec<String> {
        self.router.group_names()
    }

    /// Whether the routing-state backend is reachable (readiness).
    pub async fn state_ok(&self) -> Result<(), String> {
        let any: Vec<String> = self.router.deployments().into_iter().take(1).map(|d| d.info.id.clone()).collect();
        self.router.snapshots(&any).await.map(|_| ())
    }

    /// Whether every deployment that can serve `model` handles `api` natively (used to flag
    /// estimated answers).
    pub fn serves_natively(&self, model: &str, api: NativeApi) -> bool {
        let deps = self.router.deployments_of(model);
        !deps.is_empty() && deps.iter().all(|d| d.payload.adapter.supports_native(api, "messages"))
    }

    pub async fn deployments(&self) -> Vec<DeploymentView> {
        self.read_deployments(true).await.unwrap_or_default()
    }

    /// As [`Engine::deployments`], but `None` when the routing state cannot be read, rather than
    /// every deployment looking healthy.
    /// The deployments of a group, with whether each is healthy, for a routing plugin.
    pub async fn candidates(&self, group: &str) -> Vec<Candidate> {
        let deployments = self.router.deployments_of(group);
        let ids: Vec<String> = deployments.iter().map(|d| d.info.id.clone()).collect();
        let snapshots = self.router.snapshots(&ids).await.unwrap_or_default();
        deployments
            .iter()
            .enumerate()
            .map(|(i, d)| Candidate {
                id: d.info.id.clone(),
                provider: d.payload.target.provider.clone(),
                model: d.payload.target.model.clone(),
                region: d.info.region.clone(),
                tags: d.info.tags.clone(),
                healthy: snapshots.get(i).and_then(|s| s.health.as_ref()).is_none_or(|h| h.healthy),
            })
            .collect()
    }

    pub async fn try_deployments(&self) -> Option<Vec<DeploymentView>> {
        self.read_deployments(false).await
    }

    async fn read_deployments(&self, default_on_error: bool) -> Option<Vec<DeploymentView>> {
        let deps: Vec<_> = self.router.deployments().into_iter().collect();
        let ids: Vec<String> = deps.iter().map(|d| d.info.id.clone()).collect();
        let snaps = match self.router.snapshots(&ids).await {
            Ok(snaps) => snaps,
            Err(_) if default_on_error => vec![DeploymentSnapshot::default(); ids.len()],
            Err(_) => return None,
        };
        let views = deps
            .into_iter()
            .zip(snaps)
            .map(|(d, status)| DeploymentView {
                id: d.info.id.clone(),
                group: d.group.clone(),
                provider: d.payload.target.provider.clone(),
                model: d.payload.target.model.clone(),
                status,
            })
            .collect();
        Some(views)
    }

    pub async fn chat(&self, conv: &Conversation, access: &ModelAccess) -> Result<ChatOutcome, LvError> {
        let mut conv = conv.clone();
        let mock = mock::take(&mut conv.extra_params)?;
        let (mut ctx, timeout) = request_ctx(&mut conv, access);
        ctx.simulated_failure = mock.failure;
        let answer = mock.answer.as_deref();
        let client = &self.client;
        let router = &self.router;
        let conv = &conv;
        let (res, meta) = self
            .router
            .execute(&conv.model, &ctx, |dep, attempt| async move {
                if let Some(text) = answer {
                    return Ok(mock::answer(conv, &dep.payload.target.model, text));
                }
                let client = dep.payload.client_or(client);
                let target = with_timeout(target_for(&dep, &attempt)?, timeout);
                let res = exec::chat(client, dep.payload.adapter.as_ref(), conv, &target).await?;
                if let Some(u) = &res.output.usage {
                    router.record_tokens(&dep.info.id, u.total_tokens).await;
                }
                Ok(res)
            })
            .await?;
        Ok(ChatOutcome { output: res.output, meta, report: res.report })
    }

    /// Opens a stream. Retries and fallbacks apply until the first delta arrives; after that
    /// the stream is committed to one deployment, which counts as busy until the stream ends.
    pub async fn chat_stream(&self, conv: &Conversation, access: &ModelAccess) -> Result<StreamOutcome, LvError> {
        let mut conv = conv.clone();
        let mock = mock::take(&mut conv.extra_params)?;
        let (mut ctx, timeout) = request_ctx(&mut conv, access);
        ctx.simulated_failure = mock.failure;
        let answer = mock.answer.as_deref();
        let client = &self.client;
        let conv = &conv;
        let (res, meta, lease) = self
            .router
            .execute_leased(&conv.model, &ctx, |dep, attempt| async move {
                if let Some(text) = answer {
                    return Ok(mock::answer_stream(conv, &dep.payload.target.model, text));
                }
                let client = dep.payload.client_or(client);
                let target = with_timeout(target_for(&dep, &attempt)?, timeout);
                exec::chat_stream(client, dep.payload.adapter.clone(), conv, &target).await
            })
            .await?;
        let router = self.router.clone();
        let deployment_id = meta.deployment_id.clone();
        let mut deltas = res.stream;
        let stream = async_stream::stream! {
            // The lease lives as long as the stream.
            let _lease = lease;
            while let Some(item) = deltas.next().await {
                if let Ok(OutputDelta::Usage { usage }) = &item {
                    router.record_tokens(&deployment_id, usage.total_tokens).await;
                }
                yield item;
            }
        };
        Ok(StreamOutcome { stream: Box::pin(stream), meta, report: res.report })
    }

    pub async fn embed(&self, req: &EmbeddingRequest, access: &ModelAccess) -> Result<EmbedOutcome, LvError> {
        let ctx = RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        let router = &self.router;
        let (output, meta) = self
            .router
            .execute(&req.model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                let out = exec::embed(client, dep.payload.adapter.as_ref(), req, &target).await?;
                router.record_tokens(&dep.info.id, out.usage.total_tokens).await;
                Ok(out)
            })
            .await?;
        Ok(EmbedOutcome { output, meta })
    }

    /// Forwards an OpenAI-format request (`path` relative to `/v1/`) to a deployment that serves
    /// the OpenAI API natively. Retries and fallbacks apply until the upstream accepts it.
    pub async fn forward(
        &self,
        model: &str,
        path: &str,
        body: &ForwardBody,
        access: &ModelAccess,
    ) -> Result<ForwardOutcome, LvError> {
        let ctx = RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        let (response, meta) = self
            .router
            .execute(model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                exec::forward(client, dep.payload.adapter.as_ref(), &target, NativeApi::OpenAi, path, body, &[]).await
            })
            .await?;
        Ok(ForwardOutcome { response, meta })
    }

    /// Hands a batch's requests to a deployment of `model` that runs batches (OpenAI, Azure OpenAI,
    /// Anthropic, Bedrock or Vertex AI), each line's model rewritten to that deployment's, and
    /// starts the batch there. Routing, retries and fallbacks apply as to any call.
    pub async fn submit_batch(
        &self,
        model: &str,
        access: &ModelAccess,
        lines: &[Value],
        endpoint: &str,
        completion_window: &str,
        metadata: Option<&Value>,
    ) -> Result<(SubmittedBatch, ExecMeta), LvError> {
        let ctx = RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        self.router
            .execute(model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                if !lv_providers::batches::supported(&target.provider) {
                    return Err(LvError::new(
                        ErrorKind::UnsupportedParams,
                        format!(
                            "batches go to OpenAI, Azure OpenAI, Anthropic, Bedrock or Vertex AI deployments, and `{}` is {}",
                            dep.info.id, target.provider
                        ),
                    ));
                }
                let started = lv_providers::batches::submit(
                    client,
                    dep.payload.adapter.as_ref(),
                    &target,
                    lines,
                    endpoint,
                    completion_window,
                    metadata,
                )
                .await?;
                Ok(SubmittedBatch {
                    deployment_id: dep.info.id.clone(),
                    provider: target.provider.clone(),
                    upstream_model: target.model.clone(),
                    provider_file_id: started.input,
                    provider_batch_id: started.id,
                    status: started.status,
                })
            })
            .await
    }

    /// One deployment's target and client, to follow up on what was started there.
    fn followed_deployment(
        &self,
        deployment_id: &str,
    ) -> Result<(Target, Arc<dyn ProviderAdapter>, reqwest::Client), LvError> {
        let (group, dep) = self
            .router
            .grouped_deployments()
            .into_iter()
            .find(|(_, d)| d.info.id == deployment_id)
            .map(|(g, d)| (g.to_string(), d.clone()))
            .ok_or_else(|| {
                LvError::new(ErrorKind::NotFound, format!("deployment `{deployment_id}` is no longer configured"))
            })?;
        let settings = self.router.settings();
        let attempt = Attempt {
            group,
            wildcard_capture: None,
            number: 1,
            timeout: settings.timeout,
            stream_timeout: settings.stream_timeout,
        };
        let target = target_for(&dep, &attempt)?;
        Ok((target, dep.payload.adapter.clone(), dep.payload.client_or(&self.client).clone()))
    }

    /// How a batch started on `deployment_id` stands.
    pub async fn batch_look(
        &self,
        deployment_id: &str,
        batch_id: &str,
    ) -> Result<lv_providers::batches::Look, LvError> {
        let (target, adapter, client) = self.followed_deployment(deployment_id)?;
        lv_providers::batches::look(&client, adapter.as_ref(), &target, batch_id).await
    }

    /// An ended batch's results as OpenAI results lines; `custom_ids` in the order submitted.
    pub async fn batch_results(
        &self,
        deployment_id: &str,
        batch_id: &str,
        look: &lv_providers::batches::Look,
        custom_ids: &[String],
    ) -> Result<lv_providers::batches::Results, LvError> {
        let (target, adapter, client) = self.followed_deployment(deployment_id)?;
        lv_providers::batches::results(&client, adapter.as_ref(), &target, batch_id, look, custom_ids).await
    }

    /// Asks the provider to cancel a batch.
    pub async fn batch_cancel(
        &self,
        deployment_id: &str,
        batch_id: &str,
    ) -> Result<lv_providers::batches::Look, LvError> {
        let (target, adapter, client) = self.followed_deployment(deployment_id)?;
        lv_providers::batches::cancel(&client, adapter.as_ref(), &target, batch_id).await
    }

    /// Calls one deployment's native API, to follow up on what was started there.
    pub async fn deployment_call(
        &self,
        deployment_id: &str,
        method: reqwest::Method,
        path: &str,
        body: &exec::NativeBody,
    ) -> Result<(bytes::Bytes, Option<String>), LvError> {
        let (target, adapter, client) = self.followed_deployment(deployment_id)?;
        exec::native_call(&client, adapter.as_ref(), &target, method, path, body).await
    }

    /// The deployment a pass-through route to `provider` uses: the one named, or else the first of
    /// that provider.
    pub fn pass_through_deployment(&self, provider: &str, named: Option<&str>) -> Result<String, LvError> {
        let mut deployments = self.router.deployments().into_iter();
        let found = match named {
            Some(id) => deployments.find(|d| d.info.id == id),
            None => deployments.find(|d| d.payload.target.provider == provider),
        };
        match found {
            Some(d) if d.payload.target.provider == provider => Ok(d.info.id.clone()),
            Some(d) => Err(LvError::bad_request(format!(
                "deployment `{}` is {}, not {provider}",
                d.info.id, d.payload.target.provider
            ))),
            None => Err(LvError::bad_request(match named {
                Some(id) => format!("no deployment `{id}`"),
                None => format!("no {provider} deployment to pass requests through with"),
            })),
        }
    }

    /// Opens a Realtime connection for `model`: routing picks a deployment as for any call, and
    /// `connect` is given that deployment's WebSocket address and headers. A connection refused in a
    /// way that may pass is tried on the next deployment, as calls are.
    pub async fn realtime<T, F, Fut>(
        &self,
        model: &str,
        access: &ModelAccess,
        query: &str,
        connect: F,
    ) -> Result<(T, ExecMeta), LvError>
    where
        F: Fn(String, Vec<(String, String)>) -> Fut,
        Fut: std::future::Future<Output = Result<T, LvError>>,
    {
        let ctx = RequestCtx { access: access.clone(), ..Default::default() };
        let (client, connect) = (&self.client, &connect);
        self.router
            .execute(model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                let (url, headers) =
                    exec::realtime_endpoint(client, dep.payload.adapter.as_ref(), &target, query).await?;
                connect(url, headers).await.map_err(|e| e.with_provider(&target.provider).with_model(&target.model))
            })
            .await
    }

    /// Passes a request through to a deployment's provider as it was sent, with that deployment's
    /// address and credentials. See [`exec::pass_through`].
    #[allow(clippy::too_many_arguments)]
    pub async fn pass_through(
        &self,
        client: &reqwest::Client,
        deployment_id: &str,
        method: reqwest::Method,
        path: &str,
        headers: &[(String, String)],
        body: bytes::Bytes,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response, LvError> {
        let dep = self.router.deployments().into_iter().find(|d| d.info.id == deployment_id).ok_or_else(|| {
            LvError::new(ErrorKind::NotFound, format!("deployment `{deployment_id}` is no longer configured"))
        })?;
        let mut target = dep.payload.target.clone();
        let settings = self.router.settings();
        target.timeout = target.timeout.or(Some(settings.timeout));
        target.stream_timeout = target.stream_timeout.or(Some(settings.stream_timeout));
        if let Some(value) = TRACE_HEADER.get().and_then(|source| source()) {
            target.headers.insert("traceparent".into(), value);
        }
        exec::pass_through(
            dep.payload.client_or(client),
            dep.payload.adapter.as_ref(),
            &target,
            method,
            path,
            headers,
            body,
            timeout,
        )
        .await
    }

    pub async fn rerank(&self, req: &RerankRequest, access: &ModelAccess) -> Result<RerankOutcome, LvError> {
        let ctx = RequestCtx { access: access.clone(), ..Default::default() };
        let client = &self.client;
        let (output, meta) = self
            .router
            .execute(&req.model, &ctx, |dep, attempt| async move {
                let client = dep.payload.client_or(client);
                let target = target_for(&dep, &attempt)?;
                exec::rerank(client, dep.payload.adapter.as_ref(), req, &target).await
            })
            .await?;
        Ok(RerankOutcome { output, meta })
    }
}

/// Resolves `*` in the deployment model to the wildcard capture of the request.
static TRACE_HEADER: std::sync::OnceLock<fn() -> Option<String>> = std::sync::OnceLock::new();

/// Has every provider call carry the `traceparent` this returns, read from inside the call.
pub fn send_trace_header_from(source: fn() -> Option<String>) {
    let _ = TRACE_HEADER.set(source);
}

fn target_for(dep: &Deployment<DeploymentPayload>, attempt: &Attempt) -> Result<Target, LvError> {
    let mut target = dep.payload.target.clone();
    target.timeout = target.timeout.or(Some(attempt.timeout));
    target.stream_timeout = target.stream_timeout.or(Some(attempt.stream_timeout));
    if let Some(value) = TRACE_HEADER.get().and_then(|source| source()) {
        target.headers.insert("traceparent".into(), value);
    }
    if target.model == "*" {
        target.model = attempt.wildcard_capture.clone().ok_or_else(|| {
            LvError::new(ErrorKind::BadRequest, format!("deployment `{}` needs a wildcard model name", dep.info.id))
        })?;
    }
    Ok(target)
}

fn with_timeout(mut target: Target, timeout: Option<Duration>) -> Target {
    if let Some(t) = timeout {
        target.timeout = Some(t);
        target.stream_timeout = Some(t);
    }
    target
}

/// Extracts routing hints from a request and removes them so they are not sent upstream:
/// `tags` (also read from `metadata.tags`), `priority`, `fallbacks` and `timeout` (seconds).
fn request_ctx(conv: &mut Conversation, access: &ModelAccess) -> (RequestCtx, Option<Duration>) {
    let strings = |v: Option<Value>| -> Vec<String> {
        v.and_then(|v| v.as_array().cloned())
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default()
    };
    let mut tags = strings(conv.extra_params.remove("tags"));
    tags.extend(strings(conv.metadata.get("tags").cloned()));
    let priority = conv.extra_params.remove("priority").and_then(|v| v.as_i64()).map(|p| p as i32);
    let fallbacks = conv.extra_params.remove("fallbacks").map(|v| strings(Some(v)));
    let timeout = conv
        .extra_params
        .remove("timeout")
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|s| *s > 0.0)
        .map(Duration::from_secs_f64);
    let ctx = RequestCtx {
        estimated_input_tokens: exec::estimate_tokens(&conv.text_for_estimation()),
        tags,
        priority,
        fallbacks,
        streaming: conv.stream,
        access: access.clone(),
        simulated_failure: None,
    };
    (ctx, timeout)
}

pub fn router_settings(r: &RoutingConfig) -> RouterSettings {
    let policy = |m: &std::collections::BTreeMap<String, u32>| {
        m.iter().filter_map(|(k, v)| ErrorKind::from_code(k).map(|k| (k, *v))).collect()
    };
    RouterSettings {
        strategy: match r.strategy {
            lv_config::Strategy::SimpleShuffle => Strategy::SimpleShuffle,
            lv_config::Strategy::RoundRobin => Strategy::RoundRobin,
            lv_config::Strategy::LeastBusy => Strategy::LeastBusy,
            lv_config::Strategy::LatencyBased => Strategy::LatencyBased,
            lv_config::Strategy::UsageBased => Strategy::UsageBased,
            lv_config::Strategy::CostBased => Strategy::CostBased,
        },
        num_retries: r.num_retries,
        retry_policy: policy(&r.retry_policy),
        retry_backoff: Duration::from_millis(r.retry_backoff_ms),
        max_backoff: Duration::from_millis(r.max_backoff_ms),
        allowed_fails: r.allowed_fails,
        allowed_fails_policy: policy(&r.allowed_fails_policy),
        cooldown: Duration::from_secs_f64(r.cooldown_secs),
        max_cooldown: Duration::from_secs_f64(r.max_cooldown_secs.max(r.cooldown_secs)),
        half_open_probes: r.half_open_probes.max(1),
        fallbacks: r.fallbacks.clone(),
        context_window_fallbacks: r.context_window_fallbacks.clone(),
        content_policy_fallbacks: r.content_policy_fallbacks.clone(),
        default_fallbacks: r.default_fallbacks.clone(),
        max_fallbacks: r.max_fallbacks,
        latency_buffer: r.latency_buffer,
        exclude_unhealthy: r.health_check.enabled && r.health_check.exclude_unhealthy,
        enable_tag_filtering: r.enable_tag_filtering,
        queue_timeout: Duration::from_millis(r.queue_timeout_ms),
        timeout: Duration::from_millis(r.timeout_ms),
        stream_timeout: Duration::from_millis(r.stream_timeout_ms),
        total_timeout: (r.total_timeout_ms > 0).then(|| Duration::from_millis(r.total_timeout_ms)),
        seed: r.seed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lv_mock_provider::MockProvider;
    use lv_types::wire::openai_chat::decode_request;
    use serde_json::json;

    async fn engine(mock: &MockProvider, extra_routing: &str) -> Engine {
        let yaml = format!(
            r#"
auth: {{allow_unauthenticated: true}}
model_groups:
  - name: chat
    deployments:
      - {{provider: openai, model: mock-a, api_base: "{oa}", api_key: mock-key}}
  - name: claude
    deployments:
      - {{provider: anthropic, model: mock-claude, api_base: "{an}", api_key: mock-key}}
  - name: broken
    deployments:
      - {{provider: openai, model: mock-fail-503, api_base: "{oa}", api_key: mock-key}}
  - name: "mock/*"
    deployments:
      - {{provider: openai, model: "*", api_base: "{oa}", api_key: mock-key}}
routing:
  retry_backoff_ms: 1
{extra_routing}
"#,
            oa = mock.openai_base(),
            an = mock.anthropic_base()
        );
        let cfg = Config::from_yaml(&yaml, &|_| None).unwrap();
        Engine::from_config(&cfg, &ProviderRegistry::builtin()).unwrap()
    }

    fn conv(model: &str, stream: bool) -> Conversation {
        decode_request(json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "ping"}]}))
            .unwrap()
    }

    #[tokio::test]
    async fn routes_to_each_provider_and_reports_meta() {
        let mock = MockProvider::start("mock-key").await;
        let e = engine(&mock, "").await;
        for model in ["chat", "claude"] {
            let out = e.chat(&conv(model, false), &ModelAccess::default()).await.unwrap();
            assert_eq!(out.output.text(), "Echo: ping");
            assert_eq!(out.meta.model_group, model);
            assert_eq!(out.meta.attempts, 1);
        }
        let mut models = e.models();
        models.sort();
        assert_eq!(models, vec!["broken", "chat", "claude"]);
    }

    #[tokio::test]
    async fn wildcard_group_substitutes_model() {
        let mock = MockProvider::start("mock-key").await;
        let e = engine(&mock, "").await;
        e.chat(&conv("mock/some-model", false), &ModelAccess::default()).await.unwrap();
        assert_eq!(mock.state.requests()[0].body["model"], "some-model");
    }

    #[tokio::test]
    async fn falls_back_across_providers() {
        let mock = MockProvider::start("mock-key").await;
        let e = engine(&mock, "  fallbacks:\n    broken: [claude]").await;
        let out = e.chat(&conv("broken", false), &ModelAccess::default()).await.unwrap();
        assert_eq!(out.meta.model_group, "claude");
        assert_eq!(out.meta.fallbacks, vec!["claude"]);
        assert_eq!(out.meta.attempts, 4);
        let s = e.chat_stream(&conv("broken", true), &ModelAccess::default()).await.unwrap();
        assert_eq!(s.meta.model_group, "claude");
        let items: Vec<_> = s.stream.collect().await;
        assert!(items.iter().all(Result::is_ok));
    }

    #[tokio::test]
    async fn unknown_provider_is_a_config_error() {
        let cfg = Config::from_yaml(
            "auth: {allow_unauthenticated: true}\nmodel_groups:\n  - name: m\n    deployments:\n      - {provider: nope, model: x}\n",
            &|_| None,
        )
        .unwrap();
        let err = Engine::from_config(&cfg, &ProviderRegistry::builtin()).err().unwrap();
        assert!(err.message.contains("unknown provider `nope`"));
        assert!(err.message.contains("anthropic"));
    }

    #[tokio::test]
    async fn embeddings_route_through_router() {
        let mock = MockProvider::start("mock-key").await;
        let e = engine(&mock, "").await;
        let req = EmbeddingRequest::from_openai(json!({"model": "chat", "input": "x"})).unwrap();
        let out = e.embed(&req, &ModelAccess::default()).await.unwrap();
        assert_eq!(out.output.data.len(), 1);
        assert_eq!(out.meta.model_group, "chat");
    }
}
