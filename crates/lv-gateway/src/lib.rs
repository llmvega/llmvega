//! The LLMVega gateway: OpenAI-compatible HTTP endpoints in front of [`lv_core::Engine`].

mod admin;
mod admission;
mod alerts;
mod auth;
mod auth_l2;
mod auto_router;
mod body;
mod budgets;
mod cache;
mod cli;
pub mod command_line;
mod database;
mod exports;
mod external;
mod files;
mod focus;
mod guardrails;
mod handlers;
mod instances;
mod mail;
mod maintenance;
mod mcp;
mod metering;
mod ocr;
mod pass_through;
mod plugins;
mod prompts;
mod rate_limits;
mod realtime;
mod responses;
mod responses_ws;
mod runtime;
mod seal;
mod search;
mod session;
pub mod setup;
mod sso;
mod telemetry;
pub mod tls;
mod usage;
mod utils;
mod vectors;
mod videos;

pub use admin::openapi;
pub use auth::AuthContext;
pub use database::connect as connect_database;
pub use maintenance::run_key_maintenance;
pub use runtime::rotate_stored_secrets;

fn secret_managers_of(cfg: &Config) -> Result<Option<lv_secrets::Managers>, String> {
    if cfg.secret_managers.is_empty() { Ok(None) } else { lv_secrets::Managers::new(&cfg.secret_managers).map(Some) }
}

/// Reads a configuration file (a path, or `s3://` or `gs://` in object storage), reading its
/// `${secret:...}` references from their secret managers.
/// Those in deployments' credentials are left for [`AppState::from_config`], which reads them again
/// while running.
pub async fn load_config(path: &str) -> Result<Config, String> {
    let src = if lv_secrets::config_file::is_remote(path) {
        lv_secrets::config_file::fetch(path, &|name| std::env::var(name).ok()).await?
    } else {
        std::fs::read_to_string(path).map_err(|e| format!("cannot read config file {path}: {e}"))?
    };
    config_from_yaml(&src, &|name| std::env::var(name).ok()).await
}

/// As [`load_config`], from YAML text.
pub async fn config_from_yaml(src: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, String> {
    let draft = Config::draft(src, env).map_err(|e| e.to_string())?;
    if draft.references.is_empty() {
        return draft.finish(&|_| None).map_err(|e| e.to_string());
    }
    let managers = lv_secrets::Managers::new(&draft.managers)?;
    let values = managers.read_all(&draft.references).await.map_err(|e| format!("cannot read secrets: {e}"))?;
    draft.finish(&|r| values.get(r).cloned()).map_err(|e| e.to_string())
}
pub use telemetry::{send_trace_context_upstream, trace_layer, tracer_provider, tracer_provider_with};

/// Forgets cached budgets and limits, as a change to them does.
pub fn forget_cached_limits(state: &AppState) {
    if let Some(cache) = state.cache.get() {
        cache.clear_policies();
    }
    if let Some(budgets) = &state.budgets {
        budgets.clear();
    }
    if let Some(limits) = &state.rate_limits {
        limits.clear();
    }
}

use std::{
    future::Future,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    middleware,
    routing::{get, post},
};
use lv_config::Config;
use lv_core::Engine;
use lv_providers::ProviderRegistry;
use lv_store::Store;

pub struct AppState {
    pub engine: Engine,
    /// `None` only when the config explicitly allows unauthenticated access.
    pub master_key: Option<String>,
    pub debug_headers: bool,
    /// False once shutting down.
    pub ready: AtomicBool,
    /// Asked to drain through the management API: still serving, but no longer saying it is ready.
    pub(crate) drained: AtomicBool,
    /// When this instance started.
    pub(crate) started_at: chrono::DateTime<chrono::Utc>,
    /// Names this instance among the others, until it stops.
    pub(crate) instance_id: uuid::Uuid,
    pub(crate) instance_name: String,
    /// Virtual keys, tenants and the audit log; `None` runs with the master key only.
    pub store: Option<Store>,
    pub key_pepper: Option<Vec<u8>>,
    pub auth_cache: auth::AuthCache,
    pub key_cache_ttl: Duration,
    pub trusted_proxies: Vec<lv_config::Cidr>,
    pub allowed_ips: Vec<lv_config::Cidr>,
    /// Lower-case header names that identify a request's end user, in priority order.
    pub end_user_headers: Vec<String>,
    /// Calls to identity providers. Never follows redirects: a provider's URLs are configured.
    pub(crate) http: reqwest::Client,
    /// As `http`, for what an organization set up: only to the public internet and
    /// `tenant_networks`.
    pub(crate) tenant_http: reqwest::Client,
    /// The private networks an organization's services may reach (`server.tenant_networks`).
    pub(crate) tenant_networks: lv_http::outbound::TenantNetworks,
    /// The `Strict-Transport-Security` value sent with every response, if any.
    pub(crate) hsts: Option<axum::http::HeaderValue>,
    pub(crate) jwt: Option<lv_config::JwtConfig>,
    pub(crate) jwt_keys: external::Jwks,
    pub(crate) introspection: Option<lv_config::IntrospectionConfig>,
    pub(crate) trusted_header: Option<lv_config::TrustedHeaderConfig>,
    pub(crate) oidc: Vec<Arc<sso::OidcProvider>>,
    /// Providers configured in the database (see `runtime`).
    pub(crate) runtime_oidc: std::sync::RwLock<std::collections::HashMap<String, Arc<sso::OidcProvider>>>,
    /// Headers that may carry a key, besides the usual ones.
    pub(crate) key_headers: Vec<String>,
    pub(crate) key_rotation: Option<lv_config::KeyRotationConfig>,
    /// Where every key's secret is written when it is created or rotated.
    pub(crate) key_storage: Option<lv_config::SecretDestination>,
    /// Services called at points requests pass through.
    pub(crate) plugins: Option<Arc<plugins::Plugins>>,
    /// Model names that choose a model group by what each request asks.
    pub(crate) auto_routers: Option<Arc<auto_router::AutoRouters>>,
    /// Slots for data-plane requests, with `server.max_in_flight` set.
    pub(crate) admission: Option<Arc<tokio::sync::Semaphore>>,
    /// MCP servers and the connections to them.
    pub(crate) mcp: mcp::McpHub,
    /// The configuration file's prompts.
    pub(crate) prompts: Vec<prompts::PromptDef>,
    /// The configured secret managers, for credentials read while running and keys' secrets.
    pub(crate) secret_managers: Option<lv_secrets::Managers>,
    pub(crate) key_expiry_alert_days: Option<i64>,
    pub(crate) mailer: Option<mail::Mailer>,
    pub(crate) public_url: Option<String>,
    pub(crate) default_user: lv_config::DefaultUserConfig,
    pub(crate) customers: lv_config::CustomersConfig,
    pub(crate) cli_key_lifetime_secs: i64,
    pub(crate) team_models: lv_config::TeamModelsConfig,
    /// Protects secrets stored in the database.
    pub(crate) keyring: Option<seal::Keyring>,
    /// Checks and counts spend; present with a database.
    pub(crate) budgets: Option<budgets::BudgetEngine>,
    pub(crate) export_max_bytes: usize,
    /// Present when requests and responses are being kept.
    pub(crate) body_policy: Option<Arc<metering::BodyPolicy>>,
    /// How bodies are kept for a key or team that keeps them when the instance does not.
    pub(crate) body_template: Arc<metering::BodyPolicy>,
    /// Access groups named in the configuration.
    pub(crate) config_access_groups: std::collections::HashSet<String>,
    /// The configuration file's model groups, with each one's description if it has one.
    pub(crate) config_groups: std::collections::HashMap<String, Option<String>>,
    /// Settings for groups added while running, as last loaded.
    pub(crate) group_settings: std::sync::RwLock<Arc<Vec<lv_store::ModelGroupSettings>>>,
    /// Checks rate limits; present with a database.
    pub(crate) rate_limits: Option<rate_limits::LimitEngine>,
    /// Records what requests did; present with a database.
    pub(crate) usage: Option<Arc<usage::UsagePipeline>>,
    /// Present when the response cache is on.
    pub(crate) cache: cache::CacheSlot,
    /// Sends request logs to their destinations once they are on the record; present with a database.
    pub(crate) exports: Option<Arc<lv_observability::ExportHub>>,
    pub(crate) exports_config: lv_config::ExportsConfig,
    /// Email alerts; present when mail can be sent.
    pub(crate) alerts: Option<Arc<alerts::Alerts>>,
    /// Guardrails in use and what they are attached to.
    pub(crate) guardrails: Option<Arc<guardrails::Registry>>,
    pub(crate) guardrails_config: Vec<lv_config::GuardrailConfig>,
    /// The configuration file's routing settings, which those saved at run time replace.
    pub(crate) routing_config: lv_config::RoutingConfig,
    /// The configuration file as written, with its secrets hidden.
    pub(crate) config_shown: serde_json::Value,
    pub(crate) model_hub: lv_config::ModelHubConfig,
    /// The routing settings saved at run time that are in use, to tell when they change.
    pub(crate) routing_applied: std::sync::Mutex<Option<serde_json::Value>>,
    pub(crate) files: lv_config::FilesConfig,
    /// Whether the database can keep embeddings (pgvector), found when the gateway starts.
    pub(crate) vectors_enabled: std::sync::atomic::AtomicBool,
    pub(crate) vector_embedding_model: Option<String>,
    /// The model group that reads PDFs and images added to vector stores.
    pub(crate) vector_ocr_model: Option<String>,
    /// The configuration file's search tools.
    pub(crate) search_tools: Vec<search::SearchToolDef>,
    /// Pass-through routes, and the client they send with, which does not follow redirects.
    pub(crate) pass_through: Vec<Arc<pass_through::Route>>,
    pub(crate) pass_through_max_bytes: usize,
    pub(crate) pass_through_client: reqwest::Client,
    /// Writes a daily FOCUS cost file, when configured.
    pub(crate) focus: Option<Arc<focus::DailyFocus>>,
    pub(crate) store_error_messages: bool,
    pub(crate) allow_no_log: bool,
    /// Present when `/metrics` is on.
    pub(crate) metrics: Option<Arc<telemetry::Metrics>>,
    pub(crate) metrics_token: Option<String>,
    pub(crate) tracing_enabled: bool,
    pub(crate) session: lv_config::SessionConfig,
    /// `auth.disable_password_login`.
    pub(crate) disable_password_login: bool,
    pub(crate) responses: lv_config::ResponsesConfig,
    /// Password hashing is deliberately expensive, so only a few run at once.
    pub(crate) hash_gate: tokio::sync::Semaphore,
}

impl AppState {
    /// What a model group is for: the file's description, or the one set while running.
    pub(crate) fn group_description(&self, name: &str) -> Option<String> {
        match self.config_groups.get(name) {
            Some(d) => d.clone(),
            None => self.group_settings.read().unwrap().iter().find(|g| g.name == name)?.description.clone(),
        }
    }

    /// Whether the configuration names this access group.
    pub(crate) fn config_access_group(&self, name: &str) -> bool {
        self.config_access_groups.contains(name)
    }

    /// Builds the engine, connecting to Redis (routing state) and PostgreSQL (keys, tenants)
    /// when configured.
    pub async fn from_config(cfg: &Config) -> Result<Arc<Self>, String> {
        let backend = lv_core::state_backend(cfg).await.map_err(|e| e.message)?;
        let store = match &cfg.database {
            Some(db) => {
                let store = database::connect(db).await?;
                if db.auto_migrate {
                    store.migrate().await.map_err(|e| format!("database migration failed: {e}"))?;
                }
                if !store.rls_enforced().await.unwrap_or(false) {
                    tracing::warn!(
                        "the database role is a superuser or has BYPASSRLS, so row-level security is not protecting \
                         tenant data; connect as an ordinary role"
                    );
                }
                Some(store.system())
            }
            None => None,
        };
        let shared = match (&cfg.redis, cfg.auth.key_cache_redis, &cfg.auth.key_pepper) {
            (Some(redis), true, Some(pepper)) => {
                let ttl = Duration::from_secs(cfg.auth.key_cache_ttl_secs.unwrap_or(10));
                Some(
                    auth_l2::SharedCache::connect(&redis.url, &redis.namespace, pepper.as_bytes().to_vec(), ttl)
                        .await
                        .map_err(|e| format!("cannot connect to Redis for the key cache: {e}"))?,
                )
            }
            _ => None,
        };
        let budget_redis = match &cfg.redis {
            Some(redis) if store.is_some() => {
                let connection = lv_router::redis_connection(&redis.url)
                    .await
                    .map_err(|e| format!("cannot connect to Redis for spend counters: {e}"))?;
                Some(connection)
            }
            _ => None,
        };
        let cache = cache::build(cfg, &cfg.cache).await.map_err(|e| format!("cannot open the response cache: {e}"))?;
        let secret_managers = secret_managers_of(cfg)?;
        if let Some(managers) = &secret_managers {
            // Deployments' credentials are read while running; reading them now too means one that
            // cannot be read stops the start rather than failing calls later.
            managers
                .read_all(&cfg.refreshed_secrets())
                .await
                .map_err(|e| format!("cannot read deployments' credentials from secret managers: {e}"))?;
        }
        let vectors = match &store {
            Some(s) => s.enable_vectors().await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "cannot tell whether the database has pgvector");
                false
            }),
            None => false,
        };
        if store.is_some() && !vectors {
            tracing::info!("vector stores are off: the database has no pgvector extension");
        }
        let state = Self::build_with(cfg, backend, store, shared, budget_redis, cache, secret_managers)?;
        state.vectors_enabled.store(vectors, std::sync::atomic::Ordering::Relaxed);
        runtime::refresh(&state).await;
        Ok(state)
    }

    /// Builds the state from already-connected backends (shared by several instances in tests).
    pub fn build(
        cfg: &Config,
        backend: Arc<dyn lv_router::StateBackend>,
        store: Option<Store>,
    ) -> Result<Arc<Self>, String> {
        // Only the backends that need no connection can be opened here; the rest need `from_config`.
        let cache = match cfg.cache.backend {
            lv_config::CacheBackendKind::Memory | lv_config::CacheBackendKind::Disk if cfg.cache.enabled => {
                let backend: Arc<dyn lv_cache::CacheBackend> = match &cfg.cache.disk_path {
                    Some(path) if cfg.cache.backend == lv_config::CacheBackendKind::Disk => {
                        Arc::new(lv_cache::DiskCache::new(path, cfg.cache.max_bytes))
                    }
                    _ => Arc::new(lv_cache::MemoryCache::new(cfg.cache.max_bytes)),
                };
                Some(Arc::new(cache::ResponseCache::new(cfg, cfg.cache.clone(), backend)))
            }
            _ if cfg.cache.enabled => return Err("this cache backend is opened by AppState::from_config".into()),
            _ => None,
        };
        // Deployments' credentials are read at their first use.
        Self::build_with(cfg, backend, store, None, None, cache, secret_managers_of(cfg)?)
    }

    fn build_with(
        cfg: &Config,
        backend: Arc<dyn lv_router::StateBackend>,
        store: Option<Store>,
        shared: Option<Arc<auth_l2::SharedCache>>,
        budget_redis: Option<redis::aio::ConnectionManager>,
        cache: Option<Arc<cache::ResponseCache>>,
        secret_managers: Option<lv_secrets::Managers>,
    ) -> Result<Arc<Self>, String> {
        let settings = lv_store::StoreSettings {
            model_groups: cfg.access_groups(),
            audit_redact: cfg.audit.redact_fields.clone(),
        };
        let store = store.map(|s| s.with_settings(settings));
        let store_present = store.is_some();
        let limit_redis = budget_redis.clone();
        let redis = cfg.redis.as_ref().map(|r| (r.url.as_str(), r.namespace.as_str()));
        let exports =
            store.as_ref().map(|_| lv_observability::ExportHub::new(exports::delivery_settings(&cfg.exports), redis));
        let usage = store
            .as_ref()
            .map(|s| Arc::new(usage::UsagePipeline::new(s.clone(), cfg.usage.clone(), redis, exports.clone())));
        let mailer = match (&cfg.email, &cfg.server.public_url) {
            (Some(email), Some(public)) => Some(mail::Mailer::new(email, public)?),
            _ => None,
        };
        let mailer_present = mailer.is_some();
        let cidrs = |list: &[String]| -> Result<Vec<lv_config::Cidr>, String> {
            list.iter().map(|c| c.parse().map_err(|e| format!("`{c}`: {e}"))).collect()
        };
        let tenant_networks = {
            let list = cidrs(&cfg.server.tenant_networks)?;
            if list.is_empty() {
                lv_http::outbound::TenantNetworks::default()
            } else {
                lv_http::outbound::TenantNetworks::new(move |ip| list.iter().any(|c| c.contains(ip)))
            }
        };
        let mcp_networks = tenant_networks.clone();
        let mut end_user_headers = vec!["x-llmvega-end-user-id".to_string()];
        end_user_headers.extend(cfg.auth.end_user_headers.iter().map(|h| h.to_ascii_lowercase()));
        let lookup = secret_managers.clone().map(|m| Arc::new(m) as Arc<dyn lv_providers::SecretLookup>);
        let instance_id = uuid::Uuid::new_v4();
        let engine =
            Engine::from_config_with(cfg, &ProviderRegistry::builtin(), backend, lookup).map_err(|e| e.message)?;
        let pass_through = pass_through::resolve(&engine, &cfg.pass_through.routes).map_err(|e| e.message)?;
        Ok(Arc::new(Self {
            pass_through,
            pass_through_max_bytes: cfg.pass_through.max_request_bytes,
            pass_through_client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(lv_http::outbound::GuardedResolver::new()))
                .connect_timeout(Duration::from_secs(10))
                .pool_idle_timeout(Duration::from_secs(90))
                .tcp_keepalive(Duration::from_secs(30))
                .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| format!("cannot build the pass-through client: {e}"))?,
            engine,
            master_key: cfg.auth.master_key.clone(),
            debug_headers: cfg.server.debug_headers,
            ready: AtomicBool::new(true),
            drained: AtomicBool::new(false),
            started_at: chrono::Utc::now(),
            instance_id,
            instance_name: instances::name_for(instance_id),
            store,
            key_pepper: cfg.auth.key_pepper.as_ref().map(|p| p.as_bytes().to_vec()),
            auth_cache: auth::AuthCache::with_shared(shared),
            key_cache_ttl: Duration::from_secs(cfg.auth.key_cache_ttl_secs.unwrap_or(10)),
            trusted_proxies: cidrs(&cfg.server.trusted_proxies)?,
            allowed_ips: cidrs(&cfg.auth.allowed_ips)?,
            end_user_headers,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(lv_http::outbound::GuardedResolver::new()))
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())?,
            tenant_http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(lv_http::outbound::GuardedResolver::for_tenants(tenant_networks.clone())))
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())?,
            tenant_networks,
            hsts: cfg.server.hsts().and_then(|v| axum::http::HeaderValue::from_str(&v).ok()),
            jwt: cfg.auth.jwt.clone(),
            jwt_keys: external::Jwks::default(),
            introspection: cfg.auth.introspection.clone(),
            trusted_header: cfg.auth.trusted_header.clone(),
            oidc: cfg.auth.oidc.iter().cloned().map(|o| Arc::new(sso::OidcProvider::new(o))).collect(),
            runtime_oidc: Default::default(),
            key_headers: cfg.auth.key_headers.iter().map(|h| h.to_ascii_lowercase()).collect(),
            key_rotation: cfg.auth.key_rotation.clone(),
            key_storage: cfg.auth.key_storage.clone(),
            secret_managers,
            key_expiry_alert_days: cfg.auth.key_expiry_alert_days,
            mailer,
            public_url: cfg.server.public_url.clone(),
            default_user: cfg.auth.default_user.clone(),
            customers: cfg.auth.customers.clone(),
            cli_key_lifetime_secs: cfg.auth.cli_login.key_lifetime_secs,
            team_models: cfg.team_models.clone(),
            keyring: seal::Keyring::from_config(cfg),
            budgets: store_present.then(|| {
                let ttl = Duration::from_secs(cfg.auth.key_cache_ttl_secs.unwrap_or(10));
                let namespace = cfg.redis.as_ref().map_or("llmvega", |r| r.namespace.as_str());
                budgets::BudgetEngine::new(&cfg.budgets, budget_redis.clone(), namespace, ttl)
            }),
            export_max_bytes: cfg.usage.export_max_bytes,
            body_policy: cfg.usage.store_bodies.then(|| {
                Arc::new(metering::BodyPolicy {
                    max_bytes: cfg.usage.body_max_bytes,
                    redact: cfg.usage.redact_fields.clone(),
                    masks: Arc::default(),
                })
            }),
            body_template: Arc::new(metering::BodyPolicy {
                max_bytes: cfg.usage.body_max_bytes,
                redact: cfg.usage.redact_fields.clone(),
                masks: Arc::default(),
            }),
            config_access_groups: cfg.access_groups().into_keys().collect(),
            config_groups: cfg.model_groups.iter().map(|g| (g.name.clone(), g.description.clone())).collect(),
            group_settings: Default::default(),
            rate_limits: store_present.then(|| {
                let ttl = Duration::from_secs(cfg.auth.key_cache_ttl_secs.unwrap_or(10));
                let namespace = cfg.redis.as_ref().map_or("llmvega", |r| r.namespace.as_str());
                rate_limits::LimitEngine::new(&cfg.rate_limits, limit_redis, namespace, ttl)
            }),
            usage,
            store_error_messages: cfg.usage.store_error_messages,
            allow_no_log: cfg.usage.allow_no_log,
            cache: cache::CacheSlot::new(cfg, cache),
            exports,
            exports_config: {
                // A plugin's `log` hook is an export destination like any other.
                let mut exports = cfg.exports.clone();
                exports.destinations.extend(
                    cfg.plugins
                        .iter()
                        .filter(|p| p.hooks.contains(&lv_config::PluginHook::Log))
                        .map(lv_config::PluginConfig::log_destination),
                );
                exports
            },
            mcp: mcp::McpHub::new(&cfg.mcp_servers, mcp_networks),
            prompts: cfg.prompts.iter().map(prompts::PromptDef::from_file).collect(),
            auto_routers: auto_router::AutoRouters::new(&cfg.auto_routers),
            admission: cfg.server.max_in_flight.map(|n| Arc::new(tokio::sync::Semaphore::new(n as usize))),
            plugins: if cfg.plugins.is_empty() { None } else { Some(Arc::new(plugins::Plugins::new(&cfg.plugins)?)) },
            // Rules may post to webhooks without email; stored ones need the database.
            alerts: (mailer_present
                || cfg.database.is_some()
                || cfg.alerts.rules.iter().any(|r| !r.webhooks.is_empty()))
            .then(|| Arc::new(alerts::Alerts::new(cfg))),
            guardrails: Some({
                let registry = Arc::new(guardrails::Registry::default());
                registry.set(cfg.guardrails.iter().map(|g| (format!("file-{}", g.name), g.clone())).collect());
                registry
            }),
            guardrails_config: cfg.guardrails.clone(),
            routing_config: cfg.routing.clone(),
            config_shown: cfg.shown.clone(),
            model_hub: cfg.model_hub.clone(),
            routing_applied: std::sync::Mutex::new(None),
            files: cfg.files.clone(),
            vectors_enabled: std::sync::atomic::AtomicBool::new(false),
            vector_embedding_model: cfg.vector_stores.embedding_model.clone(),
            vector_ocr_model: cfg.vector_stores.ocr_model.clone(),
            search_tools: cfg.search_tools.iter().map(search::SearchToolDef::from_file).collect(),
            focus: match &cfg.focus {
                Some(f) if store_present => Some(Arc::new(focus::DailyFocus::new(f)?)),
                _ => None,
            },
            metrics: if cfg.metrics.enabled { Some(Arc::new(telemetry::Metrics::new(&cfg.metrics)?)) } else { None },
            metrics_token: cfg.metrics.bearer_token.clone(),
            tracing_enabled: cfg.tracing.enabled,
            session: cfg.auth.session.clone(),
            disable_password_login: cfg.auth.disable_password_login,
            responses: cfg.responses.clone(),
            hash_gate: tokio::sync::Semaphore::new(4),
        }))
    }
}

pub fn app(state: Arc<AppState>, body_limit_bytes: usize) -> Router {
    let data_plane = Router::new()
        .route("/v1/chat/completions", post(handlers::chat_completions))
        .route("/chat/completions", post(handlers::chat_completions))
        .route("/v1/embeddings", post(handlers::embeddings))
        .route("/embeddings", post(handlers::embeddings))
        .route("/v1/models", get(handlers::list_models))
        .route("/v1/messages", post(handlers::anthropic_messages))
        .route("/v1/messages/count_tokens", post(handlers::anthropic_count_tokens))
        .route("/utils/token_counter", post(utils::token_counter))
        .route("/v1/model/info", get(utils::model_info))
        .route("/model/info", get(utils::model_info))
        .route("/v1beta/models/{model_action}", post(handlers::gemini))
        .route("/v1/rerank", post(handlers::rerank))
        .route("/v2/rerank", post(handlers::rerank))
        .route("/rerank", post(handlers::rerank))
        .route("/v1/completions", post(handlers::completions))
        .route("/completions", post(handlers::completions))
        .route("/v1/images/generations", post(handlers::image_generations))
        .route("/v1/images/edits", post(handlers::image_edits))
        .route("/v1/images/variations", post(handlers::image_variations))
        .route("/v1/moderations", post(handlers::moderations))
        .route("/v1/audio/speech", post(handlers::audio_speech))
        .route("/v1/audio/transcriptions", post(handlers::audio_transcriptions))
        .route("/v1/audio/translations", post(handlers::audio_translations))
        .route("/v1/responses", post(handlers::responses).get(responses_ws::upgrade))
        .route("/v1/responses/compact", post(responses::compact))
        .route("/v1/responses/{id}", get(responses::retrieve).delete(responses::delete))
        .route("/v1/responses/{id}/input_items", get(responses::input_items_list))
        .route("/v1/responses/{id}/cancel", post(responses::cancel))
        .route("/v1/realtime", get(realtime::upgrade))
        .route("/models", get(handlers::list_models))
        .route(
            "/v1/files",
            post(files::upload).get(files::list).layer(DefaultBodyLimit::max(state.files.max_bytes + (1 << 20))),
        )
        .route("/v1/files/{id}", get(files::get).delete(files::delete))
        .route("/v1/files/{id}/content", get(files::content))
        .route("/v1/batches", post(files::create_batch).get(files::list_batches))
        .route("/v1/batches/{id}", get(files::get_batch))
        .route("/v1/batches/{id}/cancel", post(files::cancel_batch))
        .route("/v1/vector_stores", post(vectors::create).get(vectors::list))
        .route("/v1/vector_stores/{id}", get(vectors::get).post(vectors::update).delete(vectors::delete))
        .route("/v1/vector_stores/{id}/search", post(vectors::search))
        .route("/v1/vector_stores/{id}/files", post(vectors::add).get(vectors::list_files))
        .route("/v1/vector_stores/{id}/files/{file_id}", get(vectors::get_file).delete(vectors::remove_file))
        .route("/v1/vector_stores/{id}/files/{file_id}/content", get(vectors::file_content))
        .route("/v1/rag/ingest", post(vectors::rag_ingest))
        .route("/v1/rag/query", post(vectors::rag_query))
        .route(
            "/v1/videos",
            post(videos::create).get(videos::list).layer(DefaultBodyLimit::max(state.files.max_bytes + (1 << 20))),
        )
        .route("/v1/videos/{id}", get(videos::get).delete(videos::delete))
        .route("/v1/videos/{id}/content", get(videos::content))
        .route("/v1/videos/{id}/remix", post(videos::remix))
        .route("/v1/ocr", post(ocr::ocr))
        .route("/v1/search", post(search::search))
        .route("/v1/search/tools", get(search::list))
        .route("/v1/search/{tool}", post(search::search_with))
        .route_layer(middleware::from_fn_with_state(state.clone(), guardrails::layer))
        .route_layer(middleware::from_fn_with_state(state.clone(), plugins::layer))
        .route_layer(middleware::from_fn_with_state(state.clone(), prompts::layer))
        .route_layer(middleware::from_fn_with_state(state.clone(), metering::layer))
        .route_layer(middleware::from_fn_with_state(state.clone(), admission::layer));
    let api = data_plane
        .merge(pass_through::router(&state))
        .merge(mcp::router(&state))
        .merge(admin::routes(state.clone()))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_key))
        .route_layer(middleware::from_fn_with_state(state.clone(), telemetry::trace_request));
    Router::new()
        .merge(api)
        .merge(session::routes(state.clone()))
        .route("/public/model_hub", get(admin::hub::public_hub))
        .route("/healthz", get(handlers::healthz))
        .route("/readyz", get(handlers::readyz))
        .route("/metrics", get(telemetry::scrape))
        .layer(DefaultBodyLimit::max(body_limit_bytes))
        .layer(middleware::map_response_with_state(state.clone(), strict_transport))
        .with_state(state)
}

/// Tells browsers to use HTTPS only, where `server.hsts_max_age_secs` or `server.tls` says to.
async fn strict_transport(
    State(state): State<Arc<AppState>>,
    mut res: axum::response::Response,
) -> axum::response::Response {
    if let Some(v) = &state.hsts {
        res.headers_mut().insert(axum::http::header::STRICT_TRANSPORT_SECURITY, v.clone());
    }
    res
}

/// Serves until `shutdown` resolves, then stops accepting connections, marks the instance
/// not-ready and waits up to `grace` for in-flight requests (including streams) to finish.
pub async fn serve_with_shutdown<L>(
    listener: L,
    state: Arc<AppState>,
    body_limit_bytes: usize,
    grace: Duration,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()>
where
    L: axum::serve::Listener<Addr = std::net::SocketAddr>,
{
    use axum::serve::ListenerExt;
    // Seen through `tap_io`, any listener gives each request its client's address.
    let listener = listener.tap_io(|_| ());
    let notify = Arc::new(tokio::sync::Notify::new());
    let usage = state.usage.clone();
    let st = state.clone();
    let n = notify.clone();
    let signal = async move {
        shutdown.await;
        st.ready.store(false, std::sync::atomic::Ordering::SeqCst);
        tracing::info!("shutdown requested; draining in-flight requests");
        n.notify_waiters();
    };
    let make_service = app(state, body_limit_bytes).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = axum::serve(listener, make_service).with_graceful_shutdown(signal);
    let deadline = async move {
        notify.notified().await;
        tokio::time::sleep(grace).await;
    };
    let outcome = tokio::select! {
        res = server => res,
        _ = deadline => {
            tracing::warn!(grace_secs = grace.as_secs_f64(), "shutdown grace period expired; closing remaining connections");
            Ok(())
        }
    };
    // What finished before shutdown must not be lost with this process.
    if let Some(usage) = usage {
        usage.flush().await;
    }
    outcome
}

/// Clears the auth cache whenever any instance commits a management change. After a lost
/// connection the cache is cleared too, since notifications may have been missed meanwhile.
/// Hears about changes made through other instances.
///
/// While the database cannot be reached nothing can be heard, and caches keep serving until they
/// expire. Whatever may have been missed is forgotten once listening again, in both of the ways that
/// happens: reconnecting here after an error, and the listener reconnecting itself, which it reports
/// as a lost connection only after it has succeeded.
async fn listen_for_invalidations(state: Arc<AppState>, store: Store) {
    fn forget_everything(state: &AppState) {
        state.auth_cache.clear();
        forget_cached_limits(state);
    }
    loop {
        match store.invalidation_listener().await {
            Ok(mut listener) => {
                forget_everything(&state);
                runtime::refresh(&state).await;
                loop {
                    match listener.try_recv().await {
                        Ok(Some(notification)) => {
                            forget_everything(&state);
                            let action = notification.payload();
                            if [
                                "team_models.",
                                "models.",
                                "credentials.",
                                "sso_providers.",
                                "price_overrides.",
                                "cache_settings.",
                                "log_destinations.",
                                "log_exclusions.",
                                "alert_rules.",
                                "guardrails.",
                                "guardrail_attachments.",
                                "router_settings.",
                                "policies.",
                                "policy_attachments.",
                            ]
                            .iter()
                            .any(|p| action.starts_with(p))
                            {
                                runtime::refresh(&state).await;
                            }
                            // Asked to drain or resume: act now rather than at the next heartbeat.
                            if action.starts_with("instances.") {
                                instances::heartbeat(&state).await;
                            }
                        }
                        Ok(None) => {
                            tracing::warn!("invalidation listener lost its connection and reconnected");
                            forget_everything(&state);
                            runtime::refresh(&state).await;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "invalidation listener failed");
                            break;
                        }
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "cannot listen for invalidations"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Starts background work: cross-instance cache invalidation, scheduled key work, and periodic
/// health checks when enabled.
pub fn spawn_background_tasks(state: &Arc<AppState>, cfg: &Config) {
    alerts::spawn(state.clone());
    files::spawn(state.clone());
    videos::spawn(state.clone());
    vectors::spawn(state.clone());
    if let Some(usage) = &state.usage {
        usage.start();
    }
    if let Some(store) = &state.store {
        tokio::spawn(listen_for_invalidations(state.clone(), store.clone()));
        let alive = state.clone();
        tokio::spawn(async move {
            loop {
                instances::heartbeat(&alive).await;
                tokio::time::sleep(instances::HEARTBEAT).await;
            }
        });
        let keys_state = state.clone();
        tokio::spawn(async move {
            loop {
                maintenance::run_key_maintenance(&keys_state).await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
        let store = store.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = store.sweep_idempotency().await {
                    tracing::warn!(error = %e, "cannot sweep expired idempotency keys");
                }
                if let Err(e) = store.sweep_responses().await {
                    tracing::warn!(error = %e, "cannot sweep expired responses");
                }
                if let Err(e) = store.sweep_auth().await {
                    tracing::warn!(error = %e, "cannot sweep expired sessions");
                }
                if let Err(e) = store.system().sweep_health().await {
                    tracing::warn!(error = %e, "cannot sweep old health checks");
                }
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
    }
    // Whichever cache is in use at the time, since settings can change it.
    let tidying = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Some(cache) = tidying.cache.get()
                && let Err(e) = cache.backend().maintain().await
            {
                tracing::warn!(error = %e, "cannot tidy the response cache");
            }
        }
    });
    let hc = &cfg.routing.health_check;
    if hc.enabled {
        let state = state.clone();
        let every = Duration::from_secs(hc.interval_secs);
        tokio::spawn(async move {
            loop {
                let reports = state.engine.run_health_checks().await;
                instances::record(&state, &reports).await;
                let unhealthy: Vec<&str> = reports.iter().filter(|r| !r.healthy).map(|r| r.id.as_str()).collect();
                if unhealthy.is_empty() {
                    tracing::debug!(deployments = reports.len(), "health check passed");
                } else {
                    tracing::warn!(?unhealthy, "health check found unhealthy deployments");
                }
                tokio::time::sleep(every).await;
            }
        });
    }
}

/// Resolves on SIGINT or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
