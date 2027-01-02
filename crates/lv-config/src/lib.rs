//! `llmvega.yaml`: schema, environment interpolation and validation.
//!
//! ```yaml
//! auth:
//!   master_key: ${env:LV_MASTER_KEY}
//! model_groups:
//!   - name: gpt-4o
//!     deployments:
//!       - provider: openai
//!         model: gpt-4o
//!         api_key: ${env:OPENAI_API_KEY}
//!       - provider: azure_openai
//!         model: gpt-4o-eu
//!         weight: 2
//! routing:
//!   strategy: latency-based
//!   num_retries: 2
//!   fallbacks:
//!     gpt-4o: [claude-sonnet]
//! ```
//!
//! Unknown keys are rejected so typos fail at boot instead of being silently ignored.

pub mod import;
mod interpolate;
pub mod prompt;
pub mod secret_managers;
pub mod shown;
pub mod yaml;

use std::{
    collections::{BTreeMap, HashSet},
    net::IpAddr,
};

use serde::Deserialize;

pub use interpolate::interpolate_env;
pub use secret_managers::{
    AwsKmsConfig, AwsSecretsManagerConfig, AzureKeyVaultConfig, ConjurConfig, CustomSecretManagerConfig,
    GoogleKmsConfig, GoogleSecretManagerConfig, SecretDestination, SecretManagerConfig, SecretManagerKind, SecretRef,
    VaultAppRole, VaultConfig, VaultKubernetes,
};

/// Whether a secret has too few distinct characters to have come from a random generator.
fn too_repetitive(secret: &str) -> bool {
    secret.chars().collect::<std::collections::HashSet<_>>().len() < 8
}

/// Whether a secret looks copied from an example or left as a placeholder rather than generated:
/// a run of counting characters, or words people type in place of a value.
fn looks_like_example(secret: &str) -> bool {
    let lower = secret.to_ascii_lowercase();
    [
        "0123456789",
        "abcdefgh",
        "changeme",
        "change-me",
        "change_me",
        "example",
        "placeholder",
        "replace",
        "your-",
        "your_",
        "xxxxxx",
        "secret-key",
        "password",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

impl Config {
    /// What a production instance must not start with: secrets that look like examples or
    /// placeholders, and authentication turned off. Empty in `development`, where the caller warns
    /// with [`Config::development_warnings`] instead.
    pub fn production_problems(&self) -> Vec<String> {
        if self.server.environment == Environment::Development {
            return Vec::new();
        }
        self.unsafe_settings()
    }

    /// The same findings as [`Config::production_problems`], for a `development` instance to warn about.
    pub fn development_warnings(&self) -> Vec<String> {
        if self.server.environment == Environment::Development { self.unsafe_settings() } else { Vec::new() }
    }

    /// `auth.first_owner`, when it names someone.
    pub fn first_owner(&self) -> Option<&FirstOwnerConfig> {
        self.auth.first_owner.as_ref().filter(|o| !o.email.trim().is_empty())
    }

    fn unsafe_settings(&self) -> Vec<String> {
        let hint = "generate one with `llmvega setup init`";
        let mut out = Vec::new();
        if self.auth.allow_unauthenticated {
            out.push(
                "auth.allow_unauthenticated turns authentication off; it is for local development only".to_string(),
            );
        }
        let mut secrets: Vec<(String, &str)> = Vec::new();
        if let Some(k) = &self.auth.master_key {
            secrets.push(("auth.master_key".into(), k));
        }
        if let Some(p) = &self.auth.key_pepper {
            secrets.push(("auth.key_pepper".into(), p));
        }
        if let Some(s) = &self.secrets {
            for (name, key) in &s.keys {
                secrets.push((format!("secrets.keys.{name}"), key));
            }
        }
        for (name, value) in secrets {
            if looks_like_example(value) {
                out.push(format!("{name} looks like an example or placeholder value; {hint}"));
            }
        }
        out
    }
}

/// An IP address or CIDR range (`10.0.0.0/8`, `2001:db8::/32`, `192.0.2.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let mask = |bits: u32, prefix: u8| if prefix == 0 { 0 } else { u128::MAX << (bits - u32::from(prefix)) };
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                let m = mask(32, self.prefix);
                u128::from(u32::from(n)) & m == u128::from(u32::from(i)) & m
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                let m = mask(128, self.prefix);
                u128::from(n) & m == u128::from(i) & m
            }
            _ => false,
        }
    }
}

impl std::str::FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let net = addr.trim().parse::<IpAddr>().map_err(|e| e.to_string())?.to_canonical();
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.trim().parse::<u8>().map_err(|e| e.to_string())?,
            None => max,
        };
        if prefix > max {
            return Err(format!("prefix /{prefix} is too long"));
        }
        Ok(Self { net, prefix })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("invalid YAML: {0}")]
    Yaml(String),
    #[error("{0}")]
    Interpolation(String),
    #[error("invalid config: {}", .0.join("; "))]
    Invalid(Vec<String>),
}

/// A configuration file read up to its `${secret:...}` references ([`Config::draft`]).
#[derive(Debug, Clone)]
pub struct Draft {
    doc: yaml::Value,
    /// The file as written, before any reference was read, as it may be shown.
    shown: serde_json::Value,
    /// The file's `secret_managers`, already checked.
    pub managers: Vec<SecretManagerConfig>,
    /// Every reference [`Draft::finish`] needs a value for, each once. Those in deployments'
    /// credentials are not among them: they stay references ([`Config::refreshed_secrets`]).
    pub references: Vec<SecretRef>,
}

impl Draft {
    /// The configuration, with each reference outside deployments' credentials replaced by what
    /// `value` gives for it, then validated.
    pub fn finish(mut self, value: &dyn Fn(&SecretRef) -> Option<String>) -> Result<Config, ConfigError> {
        secret_managers::substitute(&mut self.doc, "", value).map_err(|e| {
            ConfigError::Interpolation(format!(
                "{e}: secret manager references are read by the gateway (`llmvega check`)"
            ))
        })?;
        let mut cfg: Config = yaml::from_value(&self.doc).map_err(ConfigError::Yaml)?;
        prompt::load_files(&mut cfg.prompts).map_err(ConfigError::Invalid)?;
        cfg.validate()?;
        cfg.shown = self.shown;
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub responses: ResponsesConfig,
    /// Where and how the gateway listens.
    #[serde(default)]
    pub server: ServerConfig,
    /// Who may call the gateway, and how people and programs sign in.
    #[serde(default)]
    pub auth: AuthConfig,
    /// The model names callers ask for, each served by one or more deployments.
    #[serde(default)]
    pub model_groups: Vec<ModelGroupConfig>,
    /// How a deployment is chosen within a group, and what happens when calls fail.
    #[serde(default)]
    pub routing: RoutingConfig,
    /// Shared routing state for multi-instance deployments. Without it, state is per instance.
    #[serde(default)]
    pub redis: Option<RedisConfig>,
    /// PostgreSQL for virtual keys, tenants and the audit log. Without it, only the master key
    /// authenticates and the admin API is unavailable.
    #[serde(default)]
    pub database: Option<DatabaseConfig>,
    /// The audit log of administrative changes.
    #[serde(default)]
    pub audit: AuditConfig,
    /// Sends invitations, password resets and key-expiry warnings. Without it those are not sent.
    #[serde(default)]
    pub email: Option<EmailConfig>,
    #[serde(default)]
    pub team_models: TeamModelsConfig,
    /// The catalogue of models, with their capabilities and prices.
    #[serde(default)]
    pub model_hub: ModelHubConfig,
    /// The keys that protect secrets stored in the database. Without this section they are protected
    /// by a key derived from `auth.key_pepper`, which then cannot be replaced.
    #[serde(default)]
    pub secrets: Option<SecretsConfig>,
    #[serde(default)]
    pub pricing: PricingConfig,
    /// How usage is recorded: request logs, how long they are kept, and what they hold.
    #[serde(default)]
    pub usage: UsageConfig,
    /// What happens as budgets run low and run out.
    #[serde(default)]
    pub budgets: BudgetsConfig,
    #[serde(default)]
    pub rate_limits: RateLimitsConfig,
    /// What Prometheus can read at `/metrics`.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// Sending traces out over OTLP.
    #[serde(default)]
    pub tracing: TracingConfig,
    /// Response caching: exact matches only, off until enabled.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Sending request logs elsewhere: webhooks, OpenTelemetry and object storage.
    #[serde(default)]
    pub exports: ExportsConfig,
    /// Email alerts about budgets, outages, failures, slow and hanging requests, and a daily report.
    #[serde(default)]
    pub alerts: AlertsConfig,
    /// A daily cost file in the FinOps FOCUS format, written to a bucket.
    #[serde(default)]
    pub focus: Option<FocusConfig>,
    /// Services that look at what is asked and answered, and allow, block or mask it.
    #[serde(default)]
    pub guardrails: Vec<GuardrailConfig>,
    /// Files uploaded through `/v1/files` and the batches made from them (needs `database`).
    #[serde(default)]
    pub files: FilesConfig,
    /// Vector stores (`/v1/vector_stores`, needs `database` with pgvector).
    #[serde(default)]
    pub vector_stores: VectorStoresConfig,
    /// Routes that forward a provider's own API, or any service, as it is sent.
    #[serde(default)]
    pub pass_through: PassThroughConfig,
    /// Where `${secret:MANAGER:NAME}` references are read from.
    #[serde(default)]
    pub secret_managers: Vec<SecretManagerConfig>,
    /// Services called at points requests pass through: custom auth, routing, before and after the
    /// model call, and logging.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// MCP servers whose tools the gateway offers at `/mcp`, to callers granted them.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Prompt templates requests name with `prompt_id`, besides those added while running.
    #[serde(default)]
    pub prompts: Vec<prompt::PromptConfig>,
    /// Web search services callers reach through `/v1/search`, besides those added while running.
    #[serde(default)]
    pub search_tools: Vec<SearchToolConfig>,
    /// Model names that stand for a choice between model groups, made by what each request asks.
    #[serde(default)]
    pub auto_routers: Vec<AutoRouterConfig>,
    /// The file as written, with its secrets hidden ([`shown`]); set when it is read.
    #[serde(skip)]
    pub shown: serde_json::Value,
}

// ---------------------------------------------------------------------------------------------
// Auto-routers
// ---------------------------------------------------------------------------------------------

/// How an auto-router chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutoRouterKind {
    /// By how much the prompt resembles each route's example phrases, embedded with `embedding_model`.
    Semantic,
    /// By rules judging how hard the prompt is, to the model of its tier.
    Complexity,
}

/// One route of a semantic auto-router.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutoRoute {
    /// The model group requests like these go to.
    pub model: String,
    /// Phrases typical of such requests.
    pub utterances: Vec<String>,
}

/// The model of each tier of a complexity auto-router; a tier without one goes to `default`
/// (`reasoning` to `complex` first).
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ComplexityTiers {
    /// The model group for simple prompts; unset uses `default`.
    pub simple: Option<String>,
    /// The model group for middling prompts; unset uses `default`.
    pub medium: Option<String>,
    /// The model group for demanding prompts; unset uses `default`.
    pub complex: Option<String>,
    /// The model group for prompts that need reasoning; unset uses `complex`, then `default`.
    pub reasoning: Option<String>,
}

fn default_auto_threshold() -> f32 {
    0.5
}

/// A model name that stands for a choice between model groups, made by what each request asks.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutoRouterConfig {
    /// The name callers ask for, and keys are granted.
    pub name: String,
    /// `semantic` chooses by likeness to each route's examples; `complexity` by how demanding the prompt
    /// looks.
    pub kind: AutoRouterKind,
    /// Where a request goes when nothing else is chosen.
    pub default: String,
    /// `semantic`: the model group that embeds prompts and examples.
    #[serde(default)]
    pub embedding_model: Option<String>,
    /// `semantic`: the least cosine similarity to a route's closest example for it to be chosen.
    #[serde(default = "default_auto_threshold")]
    pub threshold: f32,
    /// `semantic`: the routes.
    #[serde(default)]
    pub routes: Vec<AutoRoute>,
    /// `complexity`: the model of each tier.
    #[serde(default)]
    pub tiers: ComplexityTiers,
}

impl AutoRouterConfig {
    pub fn problems(&self, groups: &HashSet<&str>, errs: &mut Vec<String>) {
        let at = format!("auto_routers.{}", self.name);
        if self.name.trim().is_empty() {
            errs.push("auto_routers: every router needs a name".into());
        }
        if groups.contains(self.name.as_str()) {
            errs.push(format!("{at}: a model group in this file has this name already"));
        }
        let mut targets: Vec<(&str, &str)> = vec![("default", self.default.as_str())];
        match self.kind {
            AutoRouterKind::Semantic => {
                if self.embedding_model.as_deref().is_none_or(str::is_empty) {
                    errs.push(format!("{at}.embedding_model: a semantic router needs one"));
                }
                if self.routes.is_empty() {
                    errs.push(format!("{at}.routes: a semantic router needs at least one"));
                }
                if !(-1.0..=1.0).contains(&self.threshold) {
                    errs.push(format!("{at}.threshold: a cosine similarity, from -1 to 1"));
                }
                for r in &self.routes {
                    if r.utterances.is_empty() || r.utterances.iter().any(|u| u.trim().is_empty()) {
                        errs.push(format!("{at}.routes.{}: give non-empty utterances", r.model));
                    }
                    targets.push(("routes", r.model.as_str()));
                }
                let t = &self.tiers;
                if t.simple.is_some() || t.medium.is_some() || t.complex.is_some() || t.reasoning.is_some() {
                    errs.push(format!("{at}.tiers: only for a complexity router"));
                }
            }
            AutoRouterKind::Complexity => {
                if !self.routes.is_empty() || self.embedding_model.is_some() {
                    errs.push(format!("{at}: routes and embedding_model are only for a semantic router"));
                }
                let t = &self.tiers;
                if t.simple.is_none() && t.medium.is_none() && t.complex.is_none() && t.reasoning.is_none() {
                    errs.push(format!("{at}.tiers: a complexity router needs at least one tier"));
                }
                for (tier, m) in
                    [("simple", &t.simple), ("medium", &t.medium), ("complex", &t.complex), ("reasoning", &t.reasoning)]
                {
                    if let Some(m) = m {
                        targets.push((tier, m.as_str()));
                    }
                }
            }
        }
        // Models may be added while running, so they are not looked for here; one that is missing
        // fails the requests sent to it.
        for (field, m) in targets {
            if m.trim().is_empty() {
                errs.push(format!("{at}.{field}: name a model"));
            }
        }
    }
}

/// Routes that forward requests unchanged, adding the credentials and recording what they used.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PassThroughConfig {
    /// The routes.
    pub routes: Vec<PassThroughRoute>,
    /// The largest request body forwarded.
    pub max_request_bytes: usize,
}

impl Default for PassThroughConfig {
    fn default() -> Self {
        Self { routes: Vec::new(), max_request_bytes: 32 * 1024 * 1024 }
    }
}

/// Providers whose own API can be passed through, with their credentials added.
pub const PASS_THROUGH_PROVIDERS: [&str; 7] =
    ["openai", "azure", "anthropic", "gemini", "vertex_ai", "bedrock", "cohere"];

/// One pass-through route: everything under `path` goes to the same place under the provider's
/// API, or under `target`.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassThroughRoute {
    /// Names the route in records and in the `pass_through:<name>` scope.
    pub name: String,
    /// Where the route is served, such as `/openai`.
    pub path: String,
    /// A provider whose API this is; its credentials come from `deployment`.
    #[serde(default)]
    pub provider: Option<String>,
    /// The deployment whose address and credentials are used; the first of `provider` if not given.
    #[serde(default)]
    pub deployment: Option<String>,
    /// For any other service: the base address requests go to.
    #[serde(default)]
    pub target: Option<String>,
    /// Headers added to every request, such as a credential (`${env:...}`). Replace the caller's own.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Time allowed until the response starts.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Paths the gateway serves itself, which a pass-through route cannot take.
const RESERVED_PATHS: [&str; 14] = [
    "/v1",
    "/v1beta",
    "/v2",
    "/admin",
    "/healthz",
    "/readyz",
    "/metrics",
    "/ui",
    "/auth",
    "/scim",
    "/models",
    "/chat",
    "/embeddings",
    "/rerank",
];

/// Whether `t` is an http(s) address with a host and no query or fragment.
fn plain_http_address(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://")) else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    !host.is_empty() && !host.contains('@') && !t.contains('?') && !t.contains('#') && !t.contains(char::is_whitespace)
}

impl PassThroughConfig {
    fn problems(&self, errs: &mut Vec<String>) {
        if self.max_request_bytes == 0 {
            errs.push("pass_through.max_request_bytes must be positive".into());
        }
        let (mut names, mut paths) = (HashSet::new(), HashSet::new());
        for (i, r) in self.routes.iter().enumerate() {
            let at = format!("pass_through.routes[{i}]");
            let name_ok = !r.name.is_empty()
                && r.name.len() <= 64
                && r.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !name_ok {
                errs.push(format!("{at}.name: letters, digits, `_` and `-`, at most 64"));
            }
            if !names.insert(r.name.as_str()) {
                errs.push(format!("{at}: the name `{}` is used twice", r.name));
            }
            let path_ok = r.path.len() > 1
                && r.path.starts_with('/')
                && r.path[1..].split('/').all(|s| {
                    !s.is_empty()
                        && s != "."
                        && s != ".."
                        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                });
            if !path_ok {
                errs.push(format!("{at}.path: like `/openai`: segments of letters, digits, `_`, `-` and `.`"));
            }
            let lower = r.path.to_ascii_lowercase();
            if RESERVED_PATHS.iter().any(|p| lower == *p || lower.starts_with(&format!("{p}/"))) {
                errs.push(format!("{at}.path: `{}` is served by the gateway itself", r.path));
            }
            if !paths.insert(r.path.as_str()) {
                errs.push(format!("{at}: the path `{}` is used twice", r.path));
            }
            if let Some(inner) = self.routes.iter().find(|o| o.path.starts_with(&format!("{}/", r.path))) {
                errs.push(format!("{at}.path: `{}` holds `{}`, so one would hide the other", r.path, inner.path));
            }
            match (&r.provider, &r.target) {
                (Some(p), None) => {
                    if !PASS_THROUGH_PROVIDERS.contains(&p.as_str()) {
                        errs.push(format!("{at}.provider: one of {}", PASS_THROUGH_PROVIDERS.join(", ")));
                    }
                }
                (None, Some(t)) => {
                    if !plain_http_address(t) {
                        errs.push(format!("{at}.target: an http(s) address with no query"));
                    }
                    if r.deployment.is_some() {
                        errs.push(format!("{at}.deployment: only with `provider`"));
                    }
                }
                _ => errs.push(format!("{at}: one of `provider` or `target`")),
            }
            for name in r.headers.keys() {
                let ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
                let hop = matches!(
                    name.to_ascii_lowercase().as_str(),
                    "host" | "content-length" | "transfer-encoding" | "connection" | "upgrade" | "te" | "trailer"
                );
                if !ok || hop {
                    errs.push(format!("{at}.headers: `{name}` cannot be set"));
                }
            }
            if r.timeout_ms == Some(0) {
                errs.push(format!("{at}.timeout_ms must be positive"));
            }
        }
    }
}

/// Files and batches.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FilesConfig {
    /// The largest file accepted.
    pub max_bytes: usize,
    /// How long files, and batches with their results, are kept.
    pub retention_days: i64,
    /// How often a running batch is looked at.
    pub batch_poll_secs: u64,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self { max_bytes: 200 * 1024 * 1024, retention_days: 30, batch_poll_secs: 30 }
    }
}

/// Vector stores.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct VectorStoresConfig {
    /// The model group a store embeds with when its maker names none.
    pub embedding_model: Option<String>,
    /// The model group (an OCR model, such as Mistral's) that reads PDFs and images added to a
    /// store; without it only text files can be added.
    pub ocr_model: Option<String>,
}

/// The search services `/v1/search` speaks to.
pub const SEARCH_PROVIDERS: &[&str] = &["perplexity", "tavily", "exa", "brave", "google_pse", "serper", "searxng"];

/// A web search service offered at `/v1/search`.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchToolConfig {
    /// Letters, digits, `-` and `_`; what callers name in `search_tool_name`.
    pub name: String,
    /// One of [`SEARCH_PROVIDERS`].
    pub provider: String,
    /// What it is for, for people.
    #[serde(default)]
    pub description: Option<String>,
    /// The service's key; `searxng` needs none.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Instead of the service's own address (and required for `searxng`).
    #[serde(default)]
    pub api_base: Option<String>,
    /// Google's programmable search engine id (`cx`), for `google_pse`.
    #[serde(default)]
    pub engine_id: Option<String>,
    /// What one search costs, in dollars, recorded against the caller and their budgets.
    #[serde(default)]
    pub cost_per_query: Option<String>,
    /// Whether every caller may use it without being granted it.
    #[serde(default)]
    pub available_to_all: bool,
    /// How long a search may take.
    #[serde(default = "default_search_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_search_timeout_ms() -> u64 {
    30_000
}

/// What is wrong with a search tool's settings, wherever they come from.
pub fn search_tool_problems(
    provider: &str,
    api_key: Option<&str>,
    api_base: Option<&str>,
    engine_id: Option<&str>,
    cost_per_query: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if !SEARCH_PROVIDERS.contains(&provider) {
        out.push(format!("provider is one of {}", SEARCH_PROVIDERS.join(", ")));
        return out;
    }
    let keyless = provider == "searxng";
    if !keyless && api_key.is_none_or(|k| k.trim().is_empty()) {
        out.push(format!("`{provider}` needs an api_key"));
    }
    if keyless && api_base.is_none() {
        out.push("`searxng` needs the api_base of its instance".into());
    }
    if api_base.is_some_and(|b| !is_http_url(b)) {
        out.push("api_base must be an http or https address".into());
    }
    if provider == "google_pse" && engine_id.is_none_or(|e| e.trim().is_empty()) {
        out.push("`google_pse` needs an engine_id (the search engine's `cx`)".into());
    }
    if cost_per_query.is_some_and(|c| !c.trim().parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0)) {
        out.push("cost_per_query is a number of dollars, 0 or more".into());
    }
    out
}

impl SearchToolConfig {
    fn problems(&self, errs: &mut Vec<String>) {
        let at = format!("search_tools.{}", self.name);
        if !valid_name(&self.name) {
            errs.push(format!("{at}: names are letters, digits, `-` and `_`"));
        }
        for p in search_tool_problems(
            &self.provider,
            self.api_key.as_deref(),
            self.api_base.as_deref(),
            self.engine_id.as_deref(),
            self.cost_per_query.as_deref(),
        ) {
            errs.push(format!("{at}: {p}"));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 600_000 {
            errs.push(format!("{at}.timeout_ms is from 1 to 600000"));
        }
    }
}

/// When a guardrail looks. The same names as in the webhook contract.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailPhase {
    /// Before the model is called: can block, or mask what is sent.
    PreCall,
    /// Alongside the model call: can block, which cancels the call. No mask.
    DuringCall,
    /// On the answer: can block, or mask a whole answer; streams are looked at a window at a time.
    PostCall,
    /// Never on a request: masks what it finds (blocking too becomes masking) in the bodies kept with
    /// request logs and sent to log destinations. Built-in guardrails only, applied to every request.
    LoggingOnly,
}

/// What happens when a guardrail does not answer in time, fails, or is being skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailOnError {
    /// The request goes on as if it had been allowed.
    #[default]
    Allow,
    /// The request is refused.
    Block,
}

/// How a streamed answer is looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailStreamMode {
    /// Text goes out as it arrives while each window is checked; a block ends the stream there.
    /// Nothing is held up, but what went before the window that failed has been sent.
    #[default]
    CutOff,
    /// Each window is held until it has been checked. Nothing that fails is sent, at the cost of
    /// the guardrail's time once per window.
    Hold,
}

/// Whether a guardrail runs inside the gateway or is a service elsewhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailKind {
    /// A service speaking the webhook contract: your own, or a third party's behind an adapter.
    #[default]
    Webhook,
    /// Checks inside the gateway, with no network call: personal data, secrets, words, tools.
    Builtin,
}

/// What a built-in check does with what it finds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailAction {
    /// The request, or answer, is refused.
    #[default]
    Block,
    /// Replaced with a marker such as `[EMAIL]` or `[SECRET]`.
    Mask,
}

/// Personal data: `email`, `phone`, `credit_card`, `iban`, `us_ssn`, `ip_address`; empty means all.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PiiCheckConfig {
    /// What to look for: `email`, `phone`, `credit_card`, `iban`, `us_ssn` and `ip_address`. Empty looks for
    /// all of them.
    pub entities: Vec<String>,
    /// What a finding does.
    pub action: GuardrailAction,
}

pub const PII_ENTITIES: [&str; 6] = ["email", "phone", "credit_card", "iban", "us_ssn", "ip_address"];

/// Secrets and credentials: cloud and API keys, private keys, JWTs.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SecretsCheckConfig {
    /// What a finding does.
    pub action: GuardrailAction,
}

/// Words or phrases of your own, matched as whole words.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct KeywordsCheckConfig {
    /// Words or phrases to look for.
    pub words: Vec<String>,
    /// Matches case exactly.
    pub case_sensitive: bool,
    /// What a finding does.
    pub action: GuardrailAction,
}

/// Which tools a request may declare and an answer may call, by name. An empty `allow` allows any
/// tool not denied.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsCheckConfig {
    /// The only tools a request may name; empty allows any not denied.
    pub allow: Vec<String>,
    /// Tools a request may not name.
    pub deny: Vec<String>,
}

/// The checks of a built-in guardrail; give at least one.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BuiltinGuardrailConfig {
    /// Personal details, such as email addresses and card numbers.
    pub pii: Option<PiiCheckConfig>,
    /// Credentials, such as API keys and private keys.
    pub secrets: Option<SecretsCheckConfig>,
    /// Words or phrases of your own.
    pub keywords: Option<KeywordsCheckConfig>,
    /// Which tools a request may name.
    pub tools: Option<ToolsCheckConfig>,
}

/// One guardrail: built in, or a service speaking the webhook contract (ARCHITECTURE.md §10). The
/// same shape is used in the file and through the management API.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GuardrailConfig {
    /// Letters, digits, `-` and `_`; unique.
    pub name: String,
    /// Off keeps it configured but never runs it.
    pub enabled: bool,
    /// `webhook` POSTs each check to `url`; `builtin` runs the checks in `builtin` inside the gateway.
    pub kind: GuardrailKind,
    /// For a built-in guardrail: what it checks.
    pub builtin: Option<BuiltinGuardrailConfig>,
    /// For a webhook guardrail: where checks are POSTed.
    pub url: String,
    /// Sent with every check, such as an `authorization` header. Kept secret like a password.
    pub headers: BTreeMap<String, String>,
    /// Signs each check: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`.
    pub signing_secret: Option<String>,
    /// When it runs.
    pub phases: Vec<GuardrailPhase>,
    /// How long a check is waited for.
    pub timeout_ms: u64,
    /// What happens when it does not answer in time, fails, or is being skipped.
    pub on_error: GuardrailOnError,
    /// Applies to every request, besides those it is attached to.
    pub default_on: bool,
    /// Applies to requests for these model groups (may end in `*`), besides those it is attached to.
    pub models: Vec<String>,
    /// How long a verdict is reused for the same text and the same caller; 0 reuses none.
    pub cache_ttl_secs: u64,
    /// How a streamed answer is looked at after the call.
    pub stream_mode: GuardrailStreamMode,
    /// How much new text of a streamed answer makes a window.
    pub stream_window_chars: usize,
    /// Failures within `breaker_window_secs` after which it is skipped (and `on_error` applies at
    /// once) for `breaker_cooldown_secs`.
    pub breaker_failures: u32,
    /// See `breaker_failures`.
    pub breaker_window_secs: u64,
    /// See `breaker_failures`.
    pub breaker_cooldown_secs: u64,
}

impl Default for GuardrailConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            kind: GuardrailKind::Webhook,
            builtin: None,
            url: String::new(),
            headers: BTreeMap::new(),
            signing_secret: None,
            phases: vec![GuardrailPhase::PreCall],
            timeout_ms: 300,
            on_error: GuardrailOnError::Allow,
            default_on: false,
            models: Vec::new(),
            cache_ttl_secs: 60,
            stream_mode: GuardrailStreamMode::CutOff,
            stream_window_chars: 500,
            breaker_failures: 5,
            breaker_window_secs: 30,
            breaker_cooldown_secs: 30,
        }
    }
}

impl GuardrailConfig {
    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        if !valid_name(&self.name) {
            errs.push(format!("{at}.name must be 1 to 64 letters, digits, `-` or `_`"));
        }
        match self.kind {
            GuardrailKind::Webhook => {
                if !is_http_url(&self.url) {
                    errs.push(format!("{at}.url must be an http(s) URL"));
                }
                if self.builtin.is_some() {
                    errs.push(format!("{at}: `builtin` is for a guardrail of kind builtin"));
                }
            }
            GuardrailKind::Builtin => {
                if !self.url.is_empty() || !self.headers.is_empty() || self.signing_secret.is_some() {
                    errs.push(format!("{at}: a built-in guardrail takes no url, headers or signing_secret"));
                }
                match &self.builtin {
                    None => errs.push(format!("{at}: a built-in guardrail needs `builtin` with at least one check")),
                    Some(b) => {
                        if b.pii.is_none() && b.secrets.is_none() && b.keywords.is_none() && b.tools.is_none() {
                            errs.push(format!("{at}.builtin needs at least one of pii, secrets, keywords and tools"));
                        }
                        for e in b.pii.iter().flat_map(|p| &p.entities) {
                            if !PII_ENTITIES.contains(&e.as_str()) {
                                errs.push(format!("{at}.builtin.pii: `{e}` is not one of {}", PII_ENTITIES.join(", ")));
                            }
                        }
                        if b.keywords
                            .as_ref()
                            .is_some_and(|k| k.words.is_empty() || k.words.iter().any(|w| w.trim().is_empty()))
                        {
                            errs.push(format!("{at}.builtin.keywords needs words, none of them empty"));
                        }
                        if b.tools.as_ref().is_some_and(|t| t.allow.is_empty() && t.deny.is_empty()) {
                            errs.push(format!("{at}.builtin.tools needs `allow` or `deny`"));
                        }
                    }
                }
            }
        }
        if self.phases.is_empty() {
            errs.push(format!("{at}.phases needs at least one of pre_call, during_call, post_call and logging_only"));
        }
        if self.phases.contains(&GuardrailPhase::LoggingOnly) && self.kind != GuardrailKind::Builtin {
            errs.push(format!("{at}.phases: logging_only works with built-in guardrails only"));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 60_000 {
            errs.push(format!("{at}.timeout_ms must be between 1 and 60000"));
        }
        if self.stream_window_chars == 0 {
            errs.push(format!("{at}.stream_window_chars must be positive"));
        }
        if self.models.iter().any(|m| m.is_empty()) {
            errs.push(format!("{at}.models has an empty name, which would match every model"));
        }
        if self.breaker_failures == 0 || self.breaker_window_secs == 0 {
            errs.push(format!("{at}.breaker_failures and breaker_window_secs must be positive"));
        }
        if self.signing_secret.as_deref().is_some_and(|s| s.len() < 16) {
            errs.push(format!("{at}.signing_secret must be at least 16 characters"));
        }
        header_problems(at, &self.headers, errs);
    }
}

/// What an alert is about. Rules name the kinds they want; a rule naming none wants them all.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// A budget passed its soft limit.
    BudgetSoftLimit,
    /// A budget was used up.
    BudgetExhausted,
    /// A deployment was taken out of rotation after failing, and when it is back.
    DeploymentDown,
    /// Every deployment of a model group is out of rotation, and when one is back.
    ModelGroupDown,
    /// A model group's share of failed requests passed `failure_spike.error_rate`.
    FailureSpike,
    /// At least `slow_requests.min_count` requests to a model group took longer than its threshold.
    SlowRequests,
    /// A request has had no answer for `hanging_after_secs`.
    HangingRequests,
    /// The database or the routing state cannot be reached.
    ServiceDown,
    /// A log destination keeps failing and batches are being given up on.
    ExportFailing,
    /// Yesterday's spend and requests, once a day.
    DailyReport,
}

impl AlertKind {
    pub const ALL: [AlertKind; 10] = [
        AlertKind::BudgetSoftLimit,
        AlertKind::BudgetExhausted,
        AlertKind::DeploymentDown,
        AlertKind::ModelGroupDown,
        AlertKind::FailureSpike,
        AlertKind::SlowRequests,
        AlertKind::HangingRequests,
        AlertKind::ServiceDown,
        AlertKind::ExportFailing,
        AlertKind::DailyReport,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AlertKind::BudgetSoftLimit => "budget_soft_limit",
            AlertKind::BudgetExhausted => "budget_exhausted",
            AlertKind::DeploymentDown => "deployment_down",
            AlertKind::ModelGroupDown => "model_group_down",
            AlertKind::FailureSpike => "failure_spike",
            AlertKind::SlowRequests => "slow_requests",
            AlertKind::HangingRequests => "hanging_requests",
            AlertKind::ServiceDown => "service_down",
            AlertKind::ExportFailing => "export_failing",
            AlertKind::DailyReport => "daily_report",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Who is told of which alerts. The same shape is used in the file and through the management API.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AlertRuleConfig {
    /// Letters, digits, `-` and `_`; unique.
    pub name: String,
    /// Off keeps it configured but sends nothing.
    pub enabled: bool,
    /// Who is mailed.
    pub emails: Vec<String>,
    /// Where alerts are posted, such as a Slack channel's incoming webhook.
    pub webhooks: Vec<AlertWebhook>,
    /// What about. Empty means everything.
    pub kinds: Vec<AlertKind>,
    /// The same alert, about the same thing, is sent again only after this long while it lasts.
    pub repeat_after_mins: u64,
}

impl Default for AlertRuleConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            emails: Vec::new(),
            webhooks: Vec::new(),
            kinds: Vec::new(),
            repeat_after_mins: 60,
        }
    }
}

/// An address alerts are posted to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AlertWebhook {
    /// Often a secret in itself (a Slack or Teams webhook's address is enough to post): give it as
    /// `${secret:...}` or `${env:...}`.
    pub url: String,
    /// How the alert is written, for the service it goes to.
    #[serde(default)]
    pub format: AlertWebhookFormat,
}

/// The shape of what is posted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertWebhookFormat {
    /// `{kind, subject, body, resolved, sent_at}`.
    #[default]
    Json,
    /// A Slack incoming webhook's `{text}`, also taken by Mattermost and Rocket.Chat.
    Slack,
    /// A Microsoft Teams workflow's or connector's `{text}`.
    Teams,
    /// A Discord webhook's `{content}`.
    Discord,
}

impl AlertWebhook {
    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        if !is_secure_url(&self.url) {
            errs.push(format!("{at}.url must use https (plain http only to this machine)"));
        }
    }
}

impl AlertRuleConfig {
    pub fn wants(&self, kind: AlertKind) -> bool {
        self.enabled && (self.kinds.is_empty() || self.kinds.contains(&kind))
    }

    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        if !valid_name(&self.name) {
            errs.push(format!("{at}.name must be 1 to 64 letters, digits, `-` or `_`"));
        }
        if self.emails.is_empty() && self.webhooks.is_empty() {
            errs.push(format!("{at}: give at least one address in `emails`, or a webhook in `webhooks`"));
        }
        if self.webhooks.len() > 10 {
            errs.push(format!("{at}.webhooks has more than 10"));
        }
        for (i, w) in self.webhooks.iter().enumerate() {
            w.problems(&format!("{at}.webhooks[{i}]"), errs);
        }
        if self.emails.len() > 50 {
            errs.push(format!("{at}.emails has more than 50 addresses"));
        }
        for email in &self.emails {
            if !looks_like_email(email) {
                errs.push(format!("{at}.emails: `{email}` is not an email address"));
            }
        }
        if self.repeat_after_mins == 0 || self.repeat_after_mins > 7 * 24 * 60 {
            errs.push(format!("{at}.repeat_after_mins must be between 1 and 10080"));
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A plain `local@domain` with no spaces, angle brackets or line breaks; the mailer checks it fully.
fn looks_like_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    let plain = |part: &str| {
        !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control() || "<>,;@\"()[]\\".contains(c))
    };
    email.len() <= 254
        && plain(local)
        && plain(domain)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// When a model group counts as failing.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FailureSpikeConfig {
    /// Over how long requests are counted.
    pub window_secs: u64,
    /// Fewer requests than this in the window say nothing.
    pub min_requests: u64,
    /// The share of them that failed, from 0 to 1, at which to alert.
    pub error_rate: f64,
}

impl Default for FailureSpikeConfig {
    fn default() -> Self {
        Self { window_secs: 300, min_requests: 20, error_rate: 0.5 }
    }
}

/// When a model group counts as slow.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SlowRequestsConfig {
    /// The window slow requests are counted in.
    pub window_secs: u64,
    /// A request taking at least this long, from arrival to its last byte, is slow.
    pub threshold_ms: u64,
    /// How many slow requests in the window to alert at.
    pub min_count: u64,
}

impl Default for SlowRequestsConfig {
    fn default() -> Self {
        Self { window_secs: 300, threshold_ms: 60_000, min_count: 5 }
    }
}

/// Alerts by email (needs `email`) and webhook. Each instance watches, and instances sharing a database send each
/// alert once between them.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AlertsConfig {
    /// Who is told of what. More can be added through `/admin/v1/alert_rules`.
    pub rules: Vec<AlertRuleConfig>,
    /// How often health, failures and slow requests are looked at.
    pub check_every_secs: u64,
    /// How long a deployment, or every deployment of a group, must stay out of rotation before an
    /// alert, so that a moment's trouble is not reported.
    pub down_for_secs: u64,
    /// When a rise in failures is reported.
    pub failure_spike: FailureSpikeConfig,
    /// When slow requests are reported.
    pub slow_requests: SlowRequestsConfig,
    /// A request with no answer after this long is reported. Streamed answers count from their first
    /// byte, so a long stream is not hanging.
    pub hanging_after_secs: u64,
    /// The hour, in UTC, at which yesterday's report is sent.
    pub daily_report_hour_utc: u32,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            check_every_secs: 30,
            down_for_secs: 60,
            failure_spike: FailureSpikeConfig::default(),
            slow_requests: SlowRequestsConfig::default(),
            hanging_after_secs: 600,
            daily_report_hour_utc: 8,
        }
    }
}

impl AlertsConfig {
    pub fn problems(&self, errs: &mut Vec<String>) {
        let mut names = HashSet::new();
        for (i, rule) in self.rules.iter().enumerate() {
            if !names.insert(rule.name.as_str()) {
                errs.push(format!("alerts.rules: `{}` is named twice", rule.name));
            }
            rule.problems(&format!("alerts.rules[{i}]"), errs);
        }
        if self.check_every_secs == 0 || self.hanging_after_secs == 0 {
            errs.push("alerts.check_every_secs and alerts.hanging_after_secs must be positive".into());
        }
        let spike = &self.failure_spike;
        if spike.window_secs == 0 || spike.min_requests == 0 || !(spike.error_rate > 0.0 && spike.error_rate <= 1.0) {
            errs.push(
                "alerts.failure_spike needs a positive window and minimum, and an error_rate above 0 and at most 1"
                    .into(),
            );
        }
        let slow = &self.slow_requests;
        if slow.window_secs == 0 || slow.threshold_ms == 0 || slow.min_count == 0 {
            errs.push("alerts.slow_requests.window_secs, threshold_ms and min_count must be positive".into());
        }
        if spike.window_secs > 86_400 || slow.window_secs > 86_400 {
            errs.push("alerts windows must be at most a day".into());
        }
        if self.daily_report_hour_utc > 23 {
            errs.push("alerts.daily_report_hour_utc must be 0 to 23".into());
        }
    }
}

/// A daily file of yesterday's costs in the FOCUS format (CSV), for FinOps tools that read from a
/// bucket. Give `s3` or `azure`.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FocusConfig {
    /// Where the file is written: this or `azure`.
    pub s3: Option<S3Config>,
    /// Where the file is written: this or `s3`.
    pub azure: Option<AzureBlobConfig>,
    /// The hour, in UTC, from which yesterday's file is written. The day's usage must be on the
    /// record by then.
    pub hour_utc: u32,
}

impl FocusConfig {
    pub fn problems(&self, errs: &mut Vec<String>) {
        match (&self.s3, &self.azure) {
            (Some(s3), None) => s3.problems("focus.s3", errs),
            (None, Some(azure)) => azure.problems("focus.azure", errs),
            _ => errs.push("focus needs one of `s3` and `azure`".into()),
        }
        if self.hour_utc > 23 {
            errs.push("focus.hour_utc must be 0 to 23".into());
        }
    }
}

/// What rate limits do when Redis cannot answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedisDownPolicy {
    /// Each instance enforces its share of each limit by itself.
    #[default]
    Local,
    /// Nothing is limited until Redis returns.
    Open,
    /// Requests under a limit are refused until Redis returns.
    Closed,
}

/// How rate limits behave. The limits themselves are managed through `/admin/v1/rate_limits`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct RateLimitsConfig {
    /// What limits do while Redis cannot be reached.
    pub on_redis_down: RedisDownPolicy,
    /// How many instances share each limit, for `on_redis_down: local`.
    pub expected_instances: u32,
    /// How long a parallel slot lasts if its holder never gives it back. Should exceed the longest request.
    pub parallel_lease_secs: u64,
    /// The share of `max_tokens` reserved on the way in, on top of the estimated prompt.
    pub output_reservation: f64,
    /// How full a model counts as busy, for `best_effort` and `dynamic` limits.
    pub saturation: f64,
}

impl Default for RateLimitsConfig {
    fn default() -> Self {
        Self {
            on_redis_down: RedisDownPolicy::Local,
            expected_instances: 1,
            parallel_lease_secs: 900,
            output_reservation: 0.5,
            saturation: 0.9,
        }
    }
}

/// How budgets behave. The budgets themselves are managed through `/admin/v1/budgets`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct BudgetsConfig {
    /// The status of a refusal, 429 or 402. OpenAI clients already handle 429, which is the default.
    pub exceeded_status: Option<u16>,
    /// From this fraction of a limit, requests are held back increasingly, up to `throttle_max_ms`.
    pub throttle_from: Option<Price>,
    /// The longest a request is held back.
    pub throttle_max_ms: u64,
    /// Told when a budget passes its soft limit or runs out (needs `email`).
    pub alert_emails: Vec<String>,
}

impl Default for BudgetsConfig {
    fn default() -> Self {
        Self { exceeded_status: None, throttle_from: None, throttle_max_ms: 2000, alert_emails: Vec::new() }
    }
}

/// Recording what requests did (needs `database`). With `redis` events go through a stream, so a
/// database outage holds them there; without it they go straight to the database.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct UsageConfig {
    /// Where events wait when the way out is down. Must be on disk that outlasts a restart, or events
    /// from an outage are lost with the machine.
    pub wal_dir: String,
    /// How often recorded usage is written out, at the latest.
    pub flush_ms: u64,
    /// The most usage events written at once.
    pub batch_size: usize,
    /// Seconds before another writer takes over a batch that was read but never acknowledged.
    pub claim_after_secs: u64,
    /// Days of request logs to keep.
    pub log_retention_days: i64,
    /// Days of daily totals to keep. By default they are kept indefinitely.
    pub daily_retention_days: Option<i64>,
    /// Days to keep stored bodies, when that is less than the log they belong to.
    pub body_retention_days: Option<i64>,
    /// Lets a request ask not to have its bodies stored or its error message kept, with
    /// `x-llmvega-no-log` or `metadata.no_log`. Its usage and cost are recorded either way.
    pub allow_no_log: bool,
    /// Keeps the message of a failed request on its log entry. Off by default, because a provider's
    /// error can quote the prompt. Whatever looks like a credential is removed first.
    pub store_error_messages: bool,
    /// Keeps what was asked and answered with each request log. Off by default, because it puts
    /// conversations in the database, unencrypted, for as long as the log is kept.
    pub store_bodies: bool,
    /// The most kept of each body, which past this is cut short and says so.
    pub body_max_bytes: usize,
    /// More field names to redact from stored bodies, on top of those that name secrets.
    pub redact_fields: Vec<String>,
    /// The largest export allowed, which is held in the database until it is removed after 7 days.
    pub export_max_bytes: usize,
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            wal_dir: "llmvega-usage-wal".into(),
            flush_ms: 250,
            batch_size: 500,
            claim_after_secs: 60,
            log_retention_days: 90,
            daily_retention_days: None,
            body_retention_days: None,
            allow_no_log: true,
            store_error_messages: false,
            store_bodies: false,
            body_max_bytes: 64 * 1024,
            redact_fields: vec![],
            export_max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// What can be added to metrics as labels besides the model, provider and call type. Each multiplies
/// the number of series Prometheus keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetricLabel {
    Key,
    Team,
    Project,
    Organization,
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MetricsConfig {
    /// Serves `/metrics`.
    pub enabled: bool,
    /// What a scraper must send as `Authorization: Bearer`. Required when enabled, unless `public`.
    pub bearer_token: Option<String>,
    /// Serves `/metrics` to anyone who can reach it, for when the network is what protects it.
    pub public: bool,
    /// Requests, tokens and spend, also per these.
    pub labels: Vec<MetricLabel>,
    /// The spend and limit of each key's own budget, as gauges. Needs `key` in `labels`.
    pub key_budget_gauges: bool,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct TracingConfig {
    /// Sends traces.
    pub enabled: bool,
    /// Where spans go, as OTLP over HTTP, such as `http://collector:4318/v1/traces`.
    pub otlp_endpoint: Option<String>,
    /// Headers sent with them, for a collector that wants a credential.
    pub otlp_headers: BTreeMap<String, String>,
    /// The `service.name` spans carry.
    pub service_name: String,
    /// The share of traces kept that did not arrive already sampled, from 0 to 1.
    pub sample_ratio: f64,
    /// Sends `traceparent` to providers, which tells them this request's trace id.
    pub propagate_upstream: bool,
}

impl Default for TracingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            otlp_endpoint: None,
            otlp_headers: BTreeMap::new(),
            service_name: "llmvega".into(),
            sample_ratio: 1.0,
            propagate_upstream: false,
        }
    }
}

/// How the prices in the catalog become what requests are charged.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct PricingConfig {
    /// Refuse requests for models with no known price, so nothing runs up unrecorded spend.
    pub block_unpriced: bool,
    /// Provider id, or `*` for the rest, to the fraction taken off (`0.1` is 10% off).
    pub discounts: BTreeMap<String, Price>,
    /// Provider id, or `*` for the rest, to the fraction added after any discount.
    pub margins: BTreeMap<String, Price>,
}

/// A price or fraction, written as a string or a number. Kept as text, because a float would change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Price(pub String);

impl schemars::JsonSchema for Price {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Price".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "A price or fraction, written as a string or a number.",
            "type": ["string", "number"]
        })
    }
}

impl<'de> Deserialize<'de> for Price {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::String(text) => Ok(Self(text)),
            serde_json::Value::Number(n) => Ok(Self(n.to_string())),
            other => Err(serde::de::Error::custom(format!("expected a price, got {other:?}"))),
        }
    }
}

impl Price {
    fn is_valid(&self) -> bool {
        self.0.parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0)
    }
}

/// To replace a key: add the new one everywhere and make it `active`, run `llmvega rotate-secrets`,
/// then remove the old one. Every instance must hold the new key before the command runs.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    /// Which key new values use.
    pub active: String,
    /// Key name to key material: at least 32 random characters, from outside the database.
    pub keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct AuditConfig {
    /// Field names whose values never reach the audit log, besides the built-in ones (passwords,
    /// secrets, tokens, API keys, credentials, cookies). Matched as whole words, at any depth.
    pub redact_fields: Vec<String>,
}

/// How mail leaves this gateway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmailTls {
    /// Upgrades a plain connection, and refuses to send if the server cannot.
    #[default]
    Starttls,
    /// TLS from the start.
    Tls,
    /// In the clear. Only to this machine.
    None,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmailConfig {
    /// The SMTP server.
    pub host: String,
    /// Its port, such as 587 for `starttls` or 465 for `tls`.
    #[serde(default = "default_smtp_port")]
    pub port: u16,
    /// For signing in to it; left out, mail is sent without signing in.
    #[serde(default)]
    pub username: Option<String>,
    /// For signing in to it, with `username`.
    #[serde(default)]
    pub password: Option<String>,
    /// How the connection is protected.
    #[serde(default)]
    pub tls: EmailTls,
    /// The sender, such as `LLMVega <llmvega@example.com>`.
    pub from: String,
}

fn default_smtp_port() -> u16 {
    587
}

/// The catalogue of models at `/admin/v1/model_hub`, and whether it is also served to anyone,
/// signed in or not, at `/public/model_hub`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ModelHubConfig {
    /// Serves the catalogue to anyone, without signing in.
    pub public: bool,
    /// Models left out of the public catalogue, by name; `*` at the end matches any ending.
    pub hide: Vec<String>,
}

impl ModelHubConfig {
    /// Whether a model is in the public catalogue.
    pub fn shows(&self, model: &str) -> bool {
        !self.hide.iter().any(|h| match h.strip_suffix('*') {
            Some(prefix) => model.starts_with(prefix),
            None => h == model,
        })
    }
}

/// Models teams add with their own credentials. A team's administrator chooses where the gateway
/// sends requests and what it presents, so what they may choose is limited here.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct TeamModelsConfig {
    /// Lets team administrators add models with their own credentials.
    pub enabled: bool,
    /// Providers they may use; empty allows any.
    pub allowed_providers: Vec<String>,
    /// Base URLs they may name, by prefix. Empty allows none, so requests go only to each
    /// provider's public address: otherwise they could aim the gateway at internal services.
    pub allowed_api_bases: Vec<String>,
}

impl Default for TeamModelsConfig {
    fn default() -> Self {
        Self { enabled: true, allowed_providers: Vec::new(), allowed_api_bases: Vec::new() }
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// A PostgreSQL connection URL, such as `postgres://llmvega:PASSWORD@db:5432/llmvega`.
    pub url: String,
    /// The most connections this instance opens.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// Connections kept open even when idle.
    #[serde(default)]
    pub min_connections: u32,
    /// How long a request waits for a free connection before it fails.
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
    /// An idle connection is closed after this long. 0 keeps them.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// A connection is replaced after this long, so connections move to a failed-over or resized
    /// server in time. 0 keeps them.
    #[serde(default = "default_max_lifetime_secs")]
    pub max_lifetime_secs: u64,
    /// Apply pending migrations at startup (use `llmvega migrate` in production pipelines).
    #[serde(default = "yes")]
    pub auto_migrate: bool,
    /// A read replica, for usage reports, request log searches and the dashboard's charts, so they
    /// do not load the primary. What they show lags behind by the replica's delay. Takes the same
    /// pool settings, and `aws_iam` when set.
    #[serde(default)]
    pub read_url: Option<String>,
    /// Signs in to Amazon RDS or Aurora with an IAM authentication token in place of the URL's
    /// password, made anew before each one expires. The URL names the user and should ask for TLS
    /// (`?sslmode=require`).
    #[serde(default)]
    pub aws_iam: Option<DatabaseAwsIam>,
}

/// Signing in to Amazon RDS with IAM.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatabaseAwsIam {
    /// The database's region.
    pub region: String,
    /// Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs.
    #[serde(default)]
    pub credentials: std::collections::BTreeMap<String, String>,
}

fn default_acquire_timeout_secs() -> u64 {
    10
}

fn default_idle_timeout_secs() -> u64 {
    600
}

fn default_max_lifetime_secs() -> u64 {
    1800
}

fn default_max_connections() -> u32 {
    20
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RedisConfig {
    /// `redis://` or `rediss://` URL (Redis or Valkey).
    pub url: String,
    /// Key namespace, so several deployments can share one Redis.
    #[serde(default = "default_namespace")]
    pub namespace: String,
}

fn default_namespace() -> String {
    "llmvega".into()
}

/// What a deployment serves; decides how health checks probe it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentMode {
    #[default]
    Chat,
    Embedding,
    Rerank,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct HealthCheckConfig {
    /// Probe every deployment periodically. Each probe is a minimal real request.
    pub enabled: bool,
    /// How often each deployment is probed.
    pub interval_secs: u64,
    /// How long a probe may take.
    pub timeout_ms: u64,
    /// Route around deployments whose latest check failed.
    pub exclude_unhealthy: bool,
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self { enabled: false, interval_secs: 300, timeout_ms: 30_000, exclude_unhealthy: true }
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    /// The address to listen on.
    pub host: String,
    /// The port to listen on.
    pub port: u16,
    /// The largest request body accepted, in megabytes.
    pub request_body_limit_mb: usize,
    /// Seconds to wait for in-flight requests (including streams) on shutdown.
    pub shutdown_grace_secs: u64,
    /// Emit `x-llmvega-transform-warnings` headers describing lossy translations.
    pub debug_headers: bool,
    /// Proxies (CIDRs) whose `X-Forwarded-For` is believed when working out a client's address.
    pub trusted_proxies: Vec<String>,
    /// Private networks (CIDRs) that an organization's MCP servers and search tools may reach,
    /// besides the public internet. Empty, they reach the public internet only. Never the cloud
    /// metadata service. The instance's own servers and tools may be on any network.
    pub tenant_networks: Vec<String>,
    /// The address people reach this gateway at, for links in emails and sign-in prompts.
    pub public_url: Option<String>,
    /// `production` (the default) refuses to start with example or placeholder secrets and with
    /// authentication turned off; `development` only warns about them.
    pub environment: Environment,
    /// Serve HTTPS with this certificate and key, read again when the files change.
    pub tls: Option<ServerTls>,
    /// `Strict-Transport-Security` lifetime in seconds. Sent for a year by default when `tls` is set;
    /// set it where a proxy in front ends TLS. `0` sends none.
    pub hsts_max_age_secs: Option<u64>,
    /// The most data-plane requests (streams included) served at once on this instance; past it a
    /// request is answered 503 with `Retry-After` at once. Unset sets no limit.
    pub max_in_flight: Option<u32>,
}

/// The certificate the gateway serves HTTPS with.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerTls {
    /// PEM certificate chain, the gateway's own certificate first.
    pub cert_file: String,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1).
    pub key_file: String,
    /// How often, in seconds, the files are checked for a new certificate.
    #[serde(default = "tls_reload_secs")]
    pub reload_secs: u64,
}

fn tls_reload_secs() -> u64 {
    60
}

impl ServerConfig {
    /// The `Strict-Transport-Security` value to send, if any.
    pub fn hsts(&self) -> Option<String> {
        let age = self.hsts_max_age_secs.or(self.tls.as_ref().map(|_| 31_536_000))?;
        (age > 0).then(|| format!("max-age={age}"))
    }
}

/// Where an instance runs, which decides how strictly its secrets are checked at start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    #[default]
    Production,
    Development,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 4000,
            request_body_limit_mb: 32,
            shutdown_grace_secs: 30,
            debug_headers: false,
            trusted_proxies: Vec::new(),
            tenant_networks: Vec::new(),
            public_url: None,
            environment: Environment::Production,
            tls: None,
            hsts_max_age_secs: None,
            max_in_flight: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// A key with every permission, for setting up and emergencies. Give applications virtual keys instead.
    pub master_key: Option<String>,
    /// Server-side secret mixed into every key hash. Required with a database; changing it
    /// invalidates every virtual key.
    pub key_pepper: Option<String>,
    /// Seconds an authenticated key stays cached before the database is consulted again.
    pub key_cache_ttl_secs: Option<u64>,
    /// Client addresses (CIDRs) allowed to call authenticated routes; empty allows all.
    pub allowed_ips: Vec<String>,
    /// Headers naming the end user of a request, besides `x-llmvega-end-user-id`.
    pub end_user_headers: Vec<String>,
    /// Run without any authentication. Only for local development; must be set explicitly.
    pub allow_unauthenticated: bool,
    /// Once a single sign-on provider is set up, nobody signs in to the dashboard with a password,
    /// and passwords can no longer be set, reset or used to accept an invitation. Ignored while no
    /// provider is set up, so this cannot lock everyone out; the master key still reaches the API.
    pub disable_password_login: bool,
    /// Dashboard sessions.
    pub session: SessionConfig,
    /// Accept signed JWTs from an identity provider as bearer tokens.
    pub jwt: Option<JwtConfig>,
    /// Accept opaque tokens, checked with the provider's introspection endpoint (RFC 7662).
    pub introspection: Option<IntrospectionConfig>,
    /// Accept identity headers set by a trusted proxy such as oauth2-proxy.
    pub trusted_header: Option<TrustedHeaderConfig>,
    /// Single sign-on providers for the dashboard (OpenID Connect). More can be added at runtime,
    /// through `/admin/v1/sso_providers`.
    pub oidc: Vec<OidcConfig>,
    /// Headers that may carry a key, besides `Authorization` and the ones major SDKs use.
    pub key_headers: Vec<String>,
    /// Also cache resolved keys in Redis (`redis`), so instances share lookups and a restart starts warm.
    pub key_cache_redis: bool,
    /// Rotates keys on their schedule. Without it, keys cannot be given a schedule.
    pub key_rotation: Option<KeyRotationConfig>,
    /// Writes the secret of every key created or rotated through the management API to a secret
    /// manager, as well as returning it. A key is created, or rotated, only once this has worked.
    pub key_storage: Option<SecretDestination>,
    /// Warn a key's owner by email this many days before it expires (needs `email`).
    pub key_expiry_alert_days: Option<i64>,
    /// What every new user starts with.
    pub default_user: DefaultUserConfig,
    /// End users named on requests.
    pub customers: CustomersConfig,
    /// Keys minted by command-line sign-in.
    pub cli_login: CliLoginConfig,
    /// Makes the first owner when the gateway starts with a database and no owner yet, so a new
    /// instance can be signed in to without `llmvega setup owner`. Ignored once an owner exists.
    pub first_owner: Option<FirstOwnerConfig>,
}

/// The instance's first owner, made at start when there is none yet.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct FirstOwnerConfig {
    /// Their email address, which they sign in with. Empty leaves `first_owner` off, so it can be
    /// given as `${env:LV_OWNER_EMAIL:-}`.
    pub email: String,
    /// Their password, held to the same rules as any other: 12 or more characters, not a common
    /// one. Kept secret like a password; change it from the dashboard after signing in.
    pub password: String,
}

/// Where new secrets of rotating keys go: a webhook, a secret manager, or both. A key rotates only
/// once every one of them has accepted its new secret.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct KeyRotationConfig {
    /// Receives each new secret, signed with `signing_secret`.
    pub webhook_url: Option<String>,
    /// Signs what is sent to `webhook_url`, in `x-llmvega-signature`.
    pub signing_secret: Option<String>,
    /// Writes each new secret to a secret manager.
    pub secret_manager: Option<SecretDestination>,
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct DefaultUserConfig {
    /// Models every new user may use.
    pub models: Vec<String>,
    /// Organizations (ids) every new user joins.
    pub organizations: Vec<String>,
    /// Teams (ids) every new user joins.
    pub teams: Vec<String>,
    /// `group` is ignored here: these hold for everyone.
    pub grants: Vec<DefaultGrant>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefaultGrant {
    /// The role given.
    pub role: String,
    /// `instance`, `organization`, `team` or `project`.
    pub scope_type: String,
    /// The organization's, team's or project's id; none for `instance`.
    #[serde(default)]
    pub scope_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CustomersConfig {
    /// Record end users on first sight, so they can be managed and limited later. Anyone with a key
    /// can then add rows by naming new end users.
    pub auto_create: bool,
    /// Limits for customers created this way.
    pub default_models: Vec<String>,
    /// Regions they may be served in.
    pub default_regions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct CliLoginConfig {
    /// How long a key minted by `llmvega login` lasts.
    pub key_lifetime_secs: i64,
}

impl Default for CliLoginConfig {
    fn default() -> Self {
        Self { key_lifetime_secs: 24 * 3600 }
    }
}

/// The stateful Responses API. Off by default, because turning it on keeps conversation content.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct ResponsesConfig {
    /// Store responses in the database, enabling `previous_response_id` on every provider, and
    /// `GET`/`DELETE /v1/responses/{id}`. Clients opt out per request with `store: false`.
    pub store: bool,
    /// Days until a stored response is deleted.
    pub retention_days: i64,
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self { store: false, retention_days: 30 }
    }
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SessionConfig {
    /// A session ends after this long without a request.
    pub idle_secs: i64,
    /// A session ends this long after sign-in, however active it is.
    pub absolute_secs: i64,
    /// Mark cookies `Secure`. Turn off only when the dashboard is opened over plain HTTP, such as
    /// a home server at `http://192.168.1.10:3000`: browsers drop `Secure` cookies there. Also
    /// `"true"` or `"false"`, so it can come from the environment.
    #[serde(deserialize_with = "bool_or_text")]
    #[schemars(with = "bool")]
    pub secure_cookie: bool,
}

/// A boolean, or the text `true` or `false` that an `${env:...}` reference gives.
fn bool_or_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        Bool(bool),
        Text(String),
    }
    match Either::deserialize(d)? {
        Either::Bool(b) => Ok(b),
        Either::Text(t) => match t.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(serde::de::Error::custom(format!("expected true or false, not {other:?}"))),
        },
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { idle_secs: 8 * 3600, absolute_secs: 7 * 24 * 3600, secure_cookie: true }
    }
}

/// How a provider's identities map to users and roles here.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct IdentityConfig {
    /// The claim holding the user's email address.
    pub email_claim: String,
    /// The claim holding their groups, for `role_mappings` and `team_mappings`.
    pub groups_claim: String,
    /// Create a user on first sign-in; otherwise the account must already exist.
    pub auto_provision: bool,
    /// Only these email domains may sign in; empty allows any.
    pub allowed_email_domains: Vec<String>,
    /// Link accounts by email even when the provider does not assert `email_verified`. Only for a
    /// provider that verifies every address itself: otherwise anyone who registers someone
    /// else's address there can take over their account.
    pub trust_unverified_email: bool,
    /// Members of a group are given a role.
    pub role_mappings: Vec<RoleMapping>,
    /// Members of a group belong to a team, for as long as the provider says so.
    pub team_mappings: Vec<TeamMapping>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TeamMapping {
    /// The provider's group.
    pub group: String,
    /// The team's id.
    pub team_id: String,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            email_claim: "email".into(),
            groups_claim: "groups".into(),
            auto_provision: false,
            allowed_email_domains: Vec::new(),
            trust_unverified_email: false,
            role_mappings: Vec::new(),
            team_mappings: Vec::new(),
        }
    }
}

/// Members of `group` hold `role` at the scope, for as long as the provider says so.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoleMapping {
    /// The provider's group.
    pub group: String,
    /// The role given.
    pub role: String,
    /// `instance`, `organization`, `team` or `project`.
    pub scope_type: String,
    /// The organization's, team's or project's id; none for `instance`.
    #[serde(default)]
    pub scope_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JwtConfig {
    /// The `iss` tokens must carry, whose discovery document gives the signing keys.
    pub issuer: String,
    /// The `aud` tokens must carry.
    pub audience: String,
    /// Defaults to the `jwks_uri` in the issuer's discovery document.
    #[serde(default)]
    pub jwks_url: Option<String>,
    /// The claim naming the user.
    #[serde(default = "default_subject_claim")]
    pub subject_claim: String,
    /// A claim naming the team (its id) the token acts in. Without one, no model can be called.
    #[serde(default)]
    pub team_claim: Option<String>,
    /// A claim naming the team by name, looked up in `team_organization_id`. The token's holder
    /// becomes a member for as long as tokens say so.
    #[serde(default)]
    pub team_name_claim: Option<String>,
    /// Creates a team named by `team_name_claim` if there is none yet.
    #[serde(default)]
    pub auto_create_teams: bool,
    /// The organization `team_name_claim` teams are looked up, and created, in.
    #[serde(default)]
    pub team_organization_id: Option<String>,
    /// A claim naming the organization (its id) the token acts in, when it names no team. The
    /// holder must already belong to it.
    #[serde(default)]
    pub organization_claim: Option<String>,
    /// The claim holding key scopes.
    #[serde(default = "default_scopes_claim")]
    pub scopes_claim: String,
    /// Key scopes (`inference`, `admin`, ...) when the token carries none.
    #[serde(default = "default_token_scopes")]
    pub default_scopes: Vec<String>,
    /// How a user a token names is found, or created.
    #[serde(default)]
    pub identity: IdentityConfig,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntrospectionConfig {
    /// The provider's introspection endpoint.
    pub url: String,
    /// What the gateway signs in to it as.
    pub client_id: String,
    /// With `client_id`.
    pub client_secret: String,
    /// The field naming the user.
    #[serde(default = "default_subject_claim")]
    pub subject_claim: String,
    /// A field naming the team (its id) the token acts in.
    #[serde(default)]
    pub team_claim: Option<String>,
    /// The field holding key scopes.
    #[serde(default = "default_scopes_claim")]
    pub scopes_claim: String,
    /// Key scopes when the token carries none.
    #[serde(default = "default_token_scopes")]
    pub default_scopes: Vec<String>,
    /// How a user a token names is found, or created.
    #[serde(default)]
    pub identity: IdentityConfig,
}

/// Believed only from `server.trusted_proxies`; anyone else's copy of these headers is ignored.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustedHeaderConfig {
    /// The header naming the user.
    pub user_header: String,
    /// The header with their email address.
    #[serde(default)]
    pub email_header: Option<String>,
    /// The header with their groups, for `identity` mappings.
    #[serde(default)]
    pub groups_header: Option<String>,
    /// The header naming their team (its id).
    #[serde(default)]
    pub team_header: Option<String>,
    /// The key scopes of the users it names.
    #[serde(default = "default_token_scopes")]
    pub default_scopes: Vec<String>,
    /// How a user it names is found, or created.
    #[serde(default)]
    pub identity: IdentityConfig,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    /// Short name used in the sign-in URL.
    pub id: String,
    /// The provider's issuer URL, whose discovery document is read.
    pub issuer: String,
    /// This gateway's client id with the provider.
    pub client_id: String,
    /// With `client_id`.
    pub client_secret: String,
    /// This gateway's `/auth/sso/<id>/callback`, as registered with the provider.
    pub redirect_uri: String,
    /// The scopes asked for at sign-in.
    #[serde(default = "default_oidc_scopes")]
    pub scopes: Vec<String>,
    /// How a user who signs in is found, or created.
    #[serde(default)]
    pub identity: IdentityConfig,
}

fn default_subject_claim() -> String {
    "sub".into()
}

fn default_scopes_claim() -> String {
    "scope".into()
}

fn default_token_scopes() -> Vec<String> {
    vec!["inference".into()]
}

fn default_oidc_scopes() -> Vec<String> {
    vec!["openid".into(), "email".into(), "profile".into()]
}

/// Tokens and credentials must not travel in the clear, except to this machine.
pub fn is_secure_url(url: &str) -> bool {
    url.starts_with("https://")
        || ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|local| {
            url.strip_prefix(local)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
        })
}

/// What the cache may answer. Images and speech are left out: an image's URL expires, and speech
/// is audio there is no reason to hold.
pub const CACHEABLE_CALLS: &[&str] =
    &["chat", "completion", "embedding", "rerank", "messages", "gemini", "responses", "transcription", "moderation"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheBackendKind {
    /// In this instance's memory, up to `max_bytes`.
    #[default]
    Memory,
    /// In Redis, shared by every instance.
    Redis,
    /// In files under `disk_path`, up to `max_bytes`.
    Disk,
    /// S3, or a store that speaks its API, such as Google Cloud Storage's interoperability API.
    S3,
    /// Azure Blob Storage.
    Azure,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedisMode {
    /// A single server.
    #[default]
    Standalone,
    /// A master found through Sentinel, followed through failovers.
    Sentinel,
    /// A Redis Cluster.
    Cluster,
}

/// Where the redis cache backend is, when it is not the `redis` section's server.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CacheRedisConfig {
    /// How the servers in `urls` are reached.
    pub mode: RedisMode,
    /// `redis://` or `rediss://` (TLS). Standalone: the server. Sentinel: the sentinels, whose own
    /// credentials go in their URLs. Cluster: any of its nodes, the first one's credentials used for all.
    pub urls: Vec<String>,
    /// Sentinel: the name the sentinels know the master by.
    pub master_name: Option<String>,
    /// Sentinel: the master's credentials, which are not those of the sentinels.
    pub username: Option<String>,
    /// Sentinel: the master's password.
    pub password: Option<String>,
    /// Sentinel: reach the master over TLS.
    pub tls: bool,
    /// A PEM certificate authority to trust for TLS instead of the system's (standalone and cluster).
    pub ca_file: Option<String>,
}

/// An S3 bucket, or one in a store that speaks S3's API.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct S3Config {
    /// The bucket.
    pub bucket: String,
    /// The bucket's region.
    pub region: String,
    /// For a store other than AWS's, such as `https://storage.googleapis.com`.
    pub endpoint: Option<String>,
    /// Addresses the bucket in the path rather than the host name, as most such stores want.
    pub path_style: bool,
    /// Left out, the `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` variables.
    pub access_key_id: Option<String>,
    /// With `access_key_id`.
    pub secret_access_key: Option<String>,
    /// With `access_key_id`, for temporary credentials.
    pub session_token: Option<String>,
    /// Where in the bucket entries go.
    pub prefix: String,
}

/// An Azure Blob Storage container.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AzureBlobConfig {
    /// The storage account.
    pub account: String,
    /// The container.
    pub container: String,
    /// The storage account's access key (shared key). Or `sas_token`.
    pub access_key: Option<String>,
    /// A shared access signature for the container, without the leading `?`.
    pub sas_token: Option<String>,
    /// For anything but `https://<account>.blob.core.windows.net`, such as another cloud or an emulator.
    pub endpoint: Option<String>,
    /// Where in the container entries go.
    pub prefix: String,
}

/// Where request logs are sent, and how. Each finished request is sent once it is on the record, to
/// every destination it belongs to, with retries; see ARCHITECTURE.md §11.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ExportsConfig {
    /// Destinations for every request. More, including teams' and organizations' own, can be added
    /// through the management API.
    pub destinations: Vec<DestinationConfig>,
    /// URL prefixes that organizations' and teams' own destinations may send to. Empty allows none, so
    /// only instance administrators can add destinations: otherwise a tenant could aim the gateway at
    /// internal services.
    pub allowed_destinations: Vec<String>,
    /// How many events wait for the slowest destination before the oldest are dropped.
    pub max_backlog: usize,
    /// The most events sent to a destination at once.
    pub batch_size: usize,
    /// How long events wait for a batch to fill.
    pub flush_ms: u64,
    /// How long a batch is retried before it is given up on and counted as dead-lettered.
    pub retry_for_secs: u64,
    /// How long another instance waits before taking over a batch an instance has stopped working on.
    pub claim_after_secs: u64,
}

impl Default for ExportsConfig {
    fn default() -> Self {
        Self {
            destinations: Vec::new(),
            allowed_destinations: Vec::new(),
            max_backlog: 1_000_000,
            batch_size: 200,
            flush_ms: 1000,
            retry_for_secs: 900,
            claim_after_secs: 60,
        }
    }
}

impl ExportsConfig {
    pub fn problems(&self, errs: &mut Vec<String>) {
        if self.max_backlog == 0 || self.batch_size == 0 || self.flush_ms == 0 || self.claim_after_secs == 0 {
            errs.push(
                "exports.max_backlog, exports.batch_size, exports.flush_ms and exports.claim_after_secs must be positive"
                    .to_string(),
            );
        }
        if self.batch_size > 10_000 {
            errs.push("exports.batch_size must be at most 10000".to_string());
        }
        for prefix in &self.allowed_destinations {
            if !is_http_url(prefix) {
                errs.push(format!("exports.allowed_destinations: `{prefix}` is not an http(s) URL"));
            }
        }
        let mut names = HashSet::new();
        for (i, destination) in self.destinations.iter().enumerate() {
            if !names.insert(destination.name.as_str()) {
                errs.push(format!("exports.destinations: `{}` is named twice", destination.name));
            }
            destination.problems(&format!("exports.destinations[{i}]"), errs);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DestinationKind {
    /// JSON batches POSTed to a URL, optionally signed.
    #[default]
    Webhook,
    /// OpenTelemetry log records over OTLP/HTTP (protobuf).
    Otlp,
    /// Compressed JSON lines in an S3 bucket, or a store that speaks S3's API, such as GCS.
    S3,
    /// Compressed JSON lines in an Azure Blob Storage container.
    Azure,
    /// Traces in Langfuse, through its ingestion API.
    Langfuse,
    /// Runs in a LangSmith project.
    Langsmith,
    /// Structured log entries in Datadog.
    Datadog,
}

/// One place request logs go. The same shape is used in the file and through the management API.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DestinationConfig {
    /// Letters, digits, `-` and `_`; unique among the destinations of its owner.
    pub name: String,
    /// Where logs go; its settings are in the section of the same name.
    pub kind: DestinationKind,
    /// Off keeps it configured but sends nothing.
    pub enabled: bool,
    /// Whether stored request and response bodies go too. They are there only when
    /// `usage.store_bodies` keeps them and the request did not ask to be left out.
    pub include_bodies: bool,
    /// Leaves out who asked: key, user and end-user identifiers and the client's address.
    pub redact_identities: bool,
    /// For `kind: webhook`.
    pub webhook: Option<WebhookConfig>,
    /// For `kind: otlp`.
    pub otlp: Option<OtlpConfig>,
    /// For `kind: s3`.
    pub s3: Option<S3Config>,
    /// For `kind: azure`.
    pub azure: Option<AzureBlobConfig>,
    /// For `kind: langfuse`.
    pub langfuse: Option<LangfuseConfig>,
    /// For `kind: langsmith`.
    pub langsmith: Option<LangsmithConfig>,
    /// For `kind: datadog`.
    pub datadog: Option<DatadogConfig>,
}

/// A Langfuse project, by its keys.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct LangfuseConfig {
    /// Langfuse's address: `https://cloud.langfuse.com` (the default), `https://us.cloud.langfuse.com`
    /// or your own.
    pub host: String,
    /// The project's public key.
    pub public_key: String,
    /// Kept secret like a password.
    pub secret_key: String,
}

impl Default for LangfuseConfig {
    fn default() -> Self {
        Self { host: "https://cloud.langfuse.com".into(), public_key: String::new(), secret_key: String::new() }
    }
}

/// A LangSmith project.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct LangsmithConfig {
    /// LangSmith's API: `https://api.smith.langchain.com` (the default),
    /// `https://eu.api.smith.langchain.com` or your own.
    pub endpoint: String,
    /// Kept secret like a password.
    pub api_key: String,
    /// The project runs are put in; `default` unless given.
    pub project: String,
}

impl Default for LangsmithConfig {
    fn default() -> Self {
        Self { endpoint: "https://api.smith.langchain.com".into(), api_key: String::new(), project: "default".into() }
    }
}

/// Datadog's log intake.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DatadogConfig {
    /// The Datadog site: `datadoghq.com` (the default), `datadoghq.eu`, `us3.datadoghq.com`,
    /// `us5.datadoghq.com`, `ap1.datadoghq.com` or `ddog-gov.com`.
    pub site: String,
    /// In place of the site's intake, such as a Datadog Agent or Observability Pipelines worker.
    pub endpoint: Option<String>,
    /// Kept secret like a password.
    pub api_key: String,
    /// The `service` the entries are under; `llmvega` unless given.
    pub service: String,
    /// Added to every entry's tags, such as `env:prod`.
    pub tags: Vec<String>,
}

impl Default for DatadogConfig {
    fn default() -> Self {
        Self {
            site: "datadoghq.com".into(),
            endpoint: None,
            api_key: String::new(),
            service: "llmvega".into(),
            tags: Vec::new(),
        }
    }
}

impl DatadogConfig {
    /// Where entries are sent: the endpoint given, or the site's log intake.
    pub fn intake(&self) -> String {
        self.endpoint.clone().unwrap_or_else(|| format!("https://http-intake.logs.{}", self.site))
    }
}

/// A key, which goes in a header: something, on one line.
fn key_problem(at: &str, field: &str, key: &str, errs: &mut Vec<String>) {
    if key.trim().is_empty() || key.chars().any(char::is_control) || key.len() > 1024 {
        errs.push(format!("{at}.{field} is required, on one line"));
    }
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    /// Where batches are POSTed.
    pub url: String,
    /// Sent with every batch, such as an `authorization` header. Kept secret like a password.
    pub headers: BTreeMap<String, String>,
    /// Signs each batch: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`.
    pub signing_secret: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct OtlpConfig {
    /// The collector's base URL; logs go to `<endpoint>/v1/logs`.
    pub endpoint: String,
    /// Sent with every batch, such as an API key header. Kept secret like a password.
    pub headers: BTreeMap<String, String>,
}

/// A point a plugin is called at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginHook {
    /// Decides on credentials that are not the gateway's own keys.
    Auth,
    /// Chooses the model group and the order of its deployments.
    Route,
    /// Sees, changes or refuses a request before guardrails and the model.
    PreCall,
    /// Sees, changes or refuses a whole answer; is shown a streamed one once it has ended.
    PostCall,
    /// Receives each request as it went on the record, as an export destination.
    Log,
}

/// What a plugin that fails or does not answer means.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginOnError {
    /// The request is refused.
    #[default]
    Deny,
    /// The request goes on as if the plugin had let it through.
    Allow,
}

fn default_plugin_timeout_ms() -> u64 {
    2000
}

fn default_plugin_cache_secs() -> u64 {
    60
}

fn default_plugin_scopes() -> Vec<String> {
    vec!["inference".into()]
}

/// A plugin: a webhook speaking `llmvega.plugin.v1`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    /// Letters, digits, `-` and `_`.
    pub name: String,
    /// Where calls are POSTed.
    pub url: String,
    /// Where in a request it is called.
    pub hooks: Vec<PluginHook>,
    /// Models (`*` at the end matches any ending) whose requests it sees; empty is every model. Not
    /// for `auth`, which comes before any model is known.
    #[serde(default)]
    pub models: Vec<String>,
    /// How long a call may take.
    #[serde(default = "default_plugin_timeout_ms")]
    pub timeout_ms: u64,
    /// For `route`, `pre_call` and `post_call`. An auth plugin that fails always refuses.
    #[serde(default)]
    pub on_error: PluginOnError,
    /// Signs every call: `x-llmvega-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.body">`.
    #[serde(default)]
    pub signing_secret: Option<String>,
    /// Sent with every call, such as an `authorization` header.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// `auth`: how long an answer is kept for the same credential. 0 asks every time.
    #[serde(default = "default_plugin_cache_secs")]
    pub cache_secs: u64,
    /// `auth`: how a user it names is found, or created, as for a JWT.
    #[serde(default)]
    pub identity: IdentityConfig,
    /// `auth`: the scopes of a user it names when it names none of ours.
    #[serde(default = "default_plugin_scopes")]
    pub default_scopes: Vec<String>,
    /// `auth`: whether a credential it vouches for may have administrative scopes, by its own say or
    /// through the key it names. Without this they are taken away.
    #[serde(default)]
    pub allow_admin: bool,
    /// `log`: whether stored request and response bodies are sent too.
    #[serde(default)]
    pub include_bodies: bool,
}

impl PluginConfig {
    /// The export destination a `log` plugin is.
    pub fn log_destination(&self) -> DestinationConfig {
        DestinationConfig {
            name: format!("plugin-{}", self.name),
            kind: DestinationKind::Webhook,
            enabled: true,
            include_bodies: self.include_bodies,
            redact_identities: false,
            webhook: Some(WebhookConfig {
                url: self.url.clone(),
                headers: self.headers.clone(),
                signing_secret: self.signing_secret.clone(),
            }),
            ..DestinationConfig::default()
        }
    }

    fn problems(&self, errs: &mut Vec<String>) {
        let at = format!("plugins.{}", self.name);
        let valid_name = !self.name.is_empty()
            && self.name.len() <= 64
            && self.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid_name {
            errs.push(format!("{at}: names are letters, digits, `-` and `_`"));
        }
        if !is_secure_url(&self.url) {
            errs.push(format!("{at}.url must use https (plain http only to this machine)"));
        }
        if self.hooks.is_empty() {
            errs.push(format!("{at}.hooks: name at least one of auth, route, pre_call, post_call and log"));
        }
        let distinct: HashSet<_> = self.hooks.iter().collect();
        if distinct.len() != self.hooks.len() {
            errs.push(format!("{at}.hooks: each hook once"));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 60_000 {
            errs.push(format!("{at}.timeout_ms is from 1 to 60000"));
        }
        if self.signing_secret.as_ref().is_some_and(|s| s.len() < 32 || too_repetitive(s)) {
            errs.push(format!("{at}.signing_secret must be at least 32 random characters"));
        }
        if self.models.iter().any(|m| m.trim().is_empty()) {
            errs.push(format!("{at}.models: empty names match nothing"));
        }
        if self.hooks == [PluginHook::Auth] && !self.models.is_empty() {
            errs.push(format!("{at}.models: an auth plugin is called before any model is known"));
        }
        header_problems(&at, &self.headers, errs);
    }
}

/// An MCP server whose tools the gateway offers, reached over streamable HTTP (`url`) or run as a
/// local process speaking over its standard input and output (`command`).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Letters, digits, `-` and `_`, without `__`, which separates a server from its tool's name.
    pub name: String,
    /// What it is for, for people.
    #[serde(default)]
    pub description: Option<String>,
    /// Its streamable HTTP address.
    #[serde(default)]
    pub url: Option<String>,
    /// The program to run instead, with `args` and `env`. Only in this file, never through the API.
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments for `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables for `command`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Sent with every request to a `url` server, such as an `authorization` header.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The only tools offered from it; empty offers all it lists.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Whether every caller may use it without being granted it.
    #[serde(default)]
    pub available_to_all: bool,
    /// How long a tool call may take.
    #[serde(default = "default_mcp_timeout_ms")]
    pub timeout_ms: u64,
    /// What a call of any of its tools costs, in dollars, charged to the caller as a model call is.
    #[serde(default)]
    pub cost_per_call: Option<String>,
    /// What a call of a particular tool costs, in place of `cost_per_call`.
    #[serde(default)]
    pub tool_costs: BTreeMap<String, String>,
}

/// Whether `text` is a price in dollars: a number, 0 or more.
fn is_price(text: &str) -> bool {
    text.trim().parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0)
}

fn default_mcp_timeout_ms() -> u64 {
    30_000
}

/// What a server name may be: as other names, but without `__`.
pub fn valid_mcp_name(name: &str) -> bool {
    valid_name(name) && !name.contains("__")
}

impl McpServerConfig {
    fn problems(&self, errs: &mut Vec<String>) {
        let at = format!("mcp_servers.{}", self.name);
        if !valid_mcp_name(&self.name) {
            errs.push(format!("{at}: names are letters, digits, `-` and `_`, without `__`"));
        }
        match (&self.url, &self.command) {
            (Some(url), None) => {
                if !is_http_url(url) {
                    errs.push(format!("{at}.url must be an http or https address"));
                }
                if !self.args.is_empty() || !self.env.is_empty() {
                    errs.push(format!("{at}: `args` and `env` are for a `command`"));
                }
            }
            (None, Some(command)) => {
                if command.trim().is_empty() {
                    errs.push(format!("{at}.command is empty"));
                }
                if !self.headers.is_empty() {
                    errs.push(format!("{at}.headers are for a `url`"));
                }
            }
            _ => errs.push(format!("{at}: give either `url` or `command`")),
        }
        if self.timeout_ms == 0 || self.timeout_ms > 600_000 {
            errs.push(format!("{at}.timeout_ms is from 1 to 600000"));
        }
        if self.allowed_tools.iter().any(|t| t.trim().is_empty()) {
            errs.push(format!("{at}.allowed_tools: empty names match nothing"));
        }
        if self.cost_per_call.as_deref().is_some_and(|c| !is_price(c)) {
            errs.push(format!("{at}.cost_per_call is a number of dollars, 0 or more"));
        }
        for (tool, cost) in &self.tool_costs {
            if !is_price(cost) {
                errs.push(format!("{at}.tool_costs.{tool} is a number of dollars, 0 or more"));
            }
        }
        header_problems(&at, &self.headers, errs);
    }
}

/// Header names a destination may not set, because the gateway sets them or they would change how
/// the request is carried.
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "x-llmvega-signature",
];

fn header_problems(at: &str, headers: &BTreeMap<String, String>, errs: &mut Vec<String>) {
    for (name, value) in headers {
        let valid_name =
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !valid_name || value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            errs.push(format!("{at}.headers: `{name}` is not a valid header"));
        } else if RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            errs.push(format!("{at}.headers: `{name}` is set by the gateway"));
        }
    }
}

impl Default for DestinationConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: DestinationKind::default(),
            enabled: true,
            include_bodies: false,
            redact_identities: false,
            webhook: None,
            otlp: None,
            s3: None,
            azure: None,
            langfuse: None,
            langsmith: None,
            datadog: None,
        }
    }
}

impl DestinationConfig {
    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 64
            && self.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !name_ok {
            errs.push(format!("{at}.name must be 1 to 64 letters, digits, `-` or `_`"));
        }
        let given = [
            self.webhook.is_some(),
            self.otlp.is_some(),
            self.s3.is_some(),
            self.azure.is_some(),
            self.langfuse.is_some(),
            self.langsmith.is_some(),
            self.datadog.is_some(),
        ];
        if given.iter().filter(|g| **g).count() > 1 {
            errs.push(format!("{at}: give only the section for its kind"));
        }
        match self.kind {
            DestinationKind::Webhook => match &self.webhook {
                None => errs.push(format!("{at}: a webhook destination needs `webhook`")),
                Some(w) => {
                    if !is_http_url(&w.url) {
                        errs.push(format!("{at}.webhook.url must be an http(s) URL"));
                    }
                    if w.signing_secret.as_deref().is_some_and(|s| s.len() < 16) {
                        errs.push(format!("{at}.webhook.signing_secret must be at least 16 characters"));
                    }
                    header_problems(&format!("{at}.webhook"), &w.headers, errs);
                }
            },
            DestinationKind::Otlp => match &self.otlp {
                None => errs.push(format!("{at}: an otlp destination needs `otlp`")),
                Some(o) => {
                    if !is_http_url(&o.endpoint) {
                        errs.push(format!("{at}.otlp.endpoint must be an http(s) URL"));
                    }
                    header_problems(&format!("{at}.otlp"), &o.headers, errs);
                }
            },
            DestinationKind::S3 => match &self.s3 {
                None => errs.push(format!("{at}: an s3 destination needs `s3`")),
                Some(s3) => s3.problems(&format!("{at}.s3"), errs),
            },
            DestinationKind::Azure => match &self.azure {
                None => errs.push(format!("{at}: an azure destination needs `azure`")),
                Some(azure) => azure.problems(&format!("{at}.azure"), errs),
            },
            DestinationKind::Langfuse => match &self.langfuse {
                None => errs.push(format!("{at}: a langfuse destination needs `langfuse`")),
                Some(l) => {
                    if !is_http_url(&l.host) {
                        errs.push(format!("{at}.langfuse.host must be an http(s) URL"));
                    }
                    key_problem(&format!("{at}.langfuse"), "public_key", &l.public_key, errs);
                    key_problem(&format!("{at}.langfuse"), "secret_key", &l.secret_key, errs);
                }
            },
            DestinationKind::Langsmith => match &self.langsmith {
                None => errs.push(format!("{at}: a langsmith destination needs `langsmith`")),
                Some(l) => {
                    if !is_http_url(&l.endpoint) {
                        errs.push(format!("{at}.langsmith.endpoint must be an http(s) URL"));
                    }
                    key_problem(&format!("{at}.langsmith"), "api_key", &l.api_key, errs);
                    if l.project.trim().is_empty() || l.project.len() > 128 {
                        errs.push(format!("{at}.langsmith.project must be 1 to 128 characters"));
                    }
                }
            },
            DestinationKind::Datadog => match &self.datadog {
                None => errs.push(format!("{at}: a datadog destination needs `datadog`")),
                Some(d) => {
                    let site_ok = !d.site.is_empty()
                        && d.site.len() <= 100
                        && d.site.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
                    if !site_ok {
                        errs.push(format!("{at}.datadog.site must be a host name, such as datadoghq.eu"));
                    }
                    if d.endpoint.as_deref().is_some_and(|e| !is_http_url(e)) {
                        errs.push(format!("{at}.datadog.endpoint must be an http(s) URL"));
                    }
                    key_problem(&format!("{at}.datadog"), "api_key", &d.api_key, errs);
                    if d.service.trim().is_empty() || d.service.len() > 100 {
                        errs.push(format!("{at}.datadog.service must be 1 to 100 characters"));
                    }
                    if d.tags.len() > 50
                        || d.tags.iter().any(|t| t.trim().is_empty() || t.contains(',') || t.len() > 200)
                    {
                        errs.push(format!("{at}.datadog.tags: at most 50, each without commas"));
                    }
                }
            },
        }
    }

    /// The base of every URL this destination sends to, for checking against
    /// [`ExportsConfig::allowed_destinations`].
    pub fn base_url(&self) -> Option<String> {
        match self.kind {
            DestinationKind::Webhook => self.webhook.as_ref().map(|w| w.url.clone()),
            DestinationKind::Otlp => self.otlp.as_ref().map(|o| o.endpoint.clone()),
            DestinationKind::S3 => self.s3.as_ref().map(|s3| match &s3.endpoint {
                Some(endpoint) => endpoint.clone(),
                None => format!("https://s3.{}.amazonaws.com", s3.region),
            }),
            DestinationKind::Azure => self.azure.as_ref().map(|azure| match &azure.endpoint {
                Some(endpoint) => endpoint.clone(),
                None => format!("https://{}.blob.core.windows.net", azure.account),
            }),
            DestinationKind::Langfuse => self.langfuse.as_ref().map(|l| l.host.clone()),
            DestinationKind::Langsmith => self.langsmith.as_ref().map(|l| l.endpoint.clone()),
            DestinationKind::Datadog => self.datadog.as_ref().map(DatadogConfig::intake),
        }
    }
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

impl S3Config {
    /// What is wrong with these settings, found at `at` in the configuration.
    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        if self.bucket.is_empty() || self.region.is_empty() {
            errs.push(format!("{at} needs `bucket` and `region`"));
        }
        if self.access_key_id.is_some() != self.secret_access_key.is_some() {
            errs.push(format!("{at}: give `access_key_id` and `secret_access_key` together"));
        }
        if self.endpoint.as_deref().is_some_and(|e| !is_http_url(e)) {
            errs.push(format!("{at}.endpoint must be an http(s) URL"));
        }
    }
}

impl AzureBlobConfig {
    /// What is wrong with these settings, found at `at` in the configuration.
    pub fn problems(&self, at: &str, errs: &mut Vec<String>) {
        if self.account.is_empty() || self.container.is_empty() {
            errs.push(format!("{at} needs `account` and `container`"));
        }
        if self.access_key.is_some() == self.sas_token.is_some() {
            errs.push(format!("{at} needs one of `access_key` and `sas_token`"));
        }
        if self.endpoint.as_deref().is_some_and(|e| !is_http_url(e)) {
            errs.push(format!("{at}.endpoint must be an http(s) URL"));
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    /// Everything is cached unless it says otherwise.
    #[default]
    DefaultOn,
    /// Only what asks with `use-cache`.
    DefaultOff,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    /// Turns the response cache on.
    pub enabled: bool,
    pub backend: CacheBackendKind,
    pub mode: CacheMode,
    /// How long an answer is kept, unless a request or a policy asks otherwise.
    pub ttl_secs: u64,
    /// The most a request or a policy may ask for.
    pub max_ttl_secs: u64,
    /// Which of [`CACHEABLE_CALLS`] are cached.
    pub call_types: Vec<String>,
    /// A larger response is not kept.
    pub max_entry_bytes: usize,
    /// How much the memory and disk backends hold.
    pub max_bytes: u64,
    /// For the redis backend, if not the `redis` section's server. Or `redis`, for more than one server.
    pub redis_url: Option<String>,
    /// For the redis backend: Sentinel, a cluster, or TLS with an authority of its own.
    pub redis: Option<CacheRedisConfig>,
    pub s3: Option<S3Config>,
    pub azure: Option<AzureBlobConfig>,
    /// For the disk backend.
    pub disk_path: Option<String>,
    /// Lets every tenant's identical requests share answers, which also lets one tenant tell what
    /// another has asked by how fast it is answered. A team's own models are never shared.
    pub shared_namespace: bool,
    /// Encrypts what leaves this process, with a key derived from `auth.key_pepper`.
    pub encrypt: bool,
    /// How long to wait for the backend before treating a lookup as a miss.
    pub lookup_timeout_ms: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: CacheBackendKind::Memory,
            mode: CacheMode::DefaultOn,
            ttl_secs: 3600,
            max_ttl_secs: 86_400,
            call_types: ["chat", "completion", "embedding", "rerank", "messages", "gemini"].map(String::from).to_vec(),
            max_entry_bytes: 4 * 1024 * 1024,
            max_bytes: 256 * 1024 * 1024,
            redis_url: None,
            redis: None,
            s3: None,
            azure: None,
            disk_path: None,
            shared_namespace: false,
            encrypt: true,
            lookup_timeout_ms: 100,
        }
    }
}

impl CacheConfig {
    /// What is wrong with these settings for this configuration, as the configuration file is checked.
    pub fn check(&self, config: &Config) -> Vec<String> {
        let mut errs = vec![];
        self.problems(config, &mut errs);
        errs
    }

    fn problems(&self, config: &Config, errs: &mut Vec<String>) {
        for call in self.call_types.iter().filter(|c| !CACHEABLE_CALLS.contains(&c.as_str())) {
            errs.push(format!(
                "cache.call_types: `{call}` cannot be cached (these can: {})",
                CACHEABLE_CALLS.join(", ")
            ));
        }
        if self.ttl_secs == 0 || self.ttl_secs > self.max_ttl_secs {
            errs.push("cache.ttl_secs must be positive and at most cache.max_ttl_secs".to_string());
        }
        for group in &config.model_groups {
            let ttl = group.cache.as_ref().and_then(|c| c.ttl_secs);
            if ttl.is_some_and(|t| t == 0 || t > self.max_ttl_secs) {
                errs.push(format!(
                    "model group `{}`: cache.ttl_secs must be positive and at most cache.max_ttl_secs",
                    group.name
                ));
            }
        }
        if !self.enabled {
            return;
        }
        if self.max_entry_bytes == 0 || self.max_bytes == 0 || self.lookup_timeout_ms == 0 {
            errs.push(
                "cache.max_entry_bytes, cache.max_bytes and cache.lookup_timeout_ms must be positive".to_string(),
            );
        }
        match self.backend {
            CacheBackendKind::Memory => {}
            CacheBackendKind::Redis => match (&self.redis_url, &self.redis) {
                (Some(_), Some(_)) => errs.push("cache.redis_url and cache.redis: give one or the other".to_string()),
                (None, None) if config.redis.is_none() => errs.push(
                    "the redis cache backend needs cache.redis_url, cache.redis or a `redis` section".to_string(),
                ),
                (_, Some(redis)) => redis.problems(errs),
                _ => {}
            },
            CacheBackendKind::S3 => match &self.s3 {
                None => errs.push("the s3 cache backend needs cache.s3".to_string()),
                Some(s3) => s3.problems("cache.s3", errs),
            },
            CacheBackendKind::Azure => match &self.azure {
                None => errs.push("the azure cache backend needs cache.azure".to_string()),
                Some(azure) => azure.problems("cache.azure", errs),
            },
            CacheBackendKind::Disk => {
                if self.disk_path.is_none() {
                    errs.push("the disk cache backend needs cache.disk_path".to_string());
                }
            }
        }
        if self.backend != CacheBackendKind::Memory && self.encrypt && config.auth.key_pepper.is_none() {
            errs.push(
                "cache.encrypt needs auth.key_pepper, or `encrypt: false` to keep answers readable in the backend"
                    .to_string(),
            );
        }
    }
}

impl CacheRedisConfig {
    fn problems(&self, errs: &mut Vec<String>) {
        if self.urls.iter().any(|u| !u.starts_with("redis://") && !u.starts_with("rediss://")) {
            errs.push("cache.redis.urls must be redis:// or rediss:// URLs".to_string());
        }
        match self.mode {
            RedisMode::Standalone if self.urls.len() != 1 => {
                errs.push("cache.redis: standalone takes one URL".to_string());
            }
            RedisMode::Sentinel if self.urls.is_empty() || self.master_name.is_none() => {
                errs.push("cache.redis: sentinel needs the sentinels' `urls` and `master_name`".to_string());
            }
            RedisMode::Cluster if self.urls.is_empty() => {
                errs.push("cache.redis: cluster needs at least one node's URL".to_string());
            }
            _ => {}
        }
        if self.mode == RedisMode::Sentinel && self.ca_file.is_some() {
            errs.push("cache.redis.ca_file is not supported with sentinel".to_string());
        }
        if self.mode != RedisMode::Sentinel && (self.username.is_some() || self.password.is_some() || self.tls) {
            errs.push(
                "cache.redis: `username`, `password` and `tls` are for sentinel; otherwise they go in the URL"
                    .to_string(),
            );
        }
    }
}

/// How the cache treats one model. A team's or a project's policy takes precedence over this.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelCachePolicy {
    /// Whether this model's answers are cached; unset follows `cache`.
    pub enabled: Option<bool>,
    pub mode: Option<CacheMode>,
    /// How long its answers are kept; unset follows `cache.ttl_secs`.
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelGroupConfig {
    /// Public model name clients request. May contain one `*` wildcard (`openai/*`).
    pub name: String,
    /// What it is for, shown in the model hub.
    #[serde(default)]
    pub description: Option<String>,
    /// Named sets this model belongs to; an allow-list naming `group:<name>` covers all its models.
    #[serde(default)]
    pub access_groups: Vec<String>,
    /// How the response cache treats this model.
    #[serde(default)]
    pub cache: Option<ModelCachePolicy>,
    /// Where its requests go: one or more providers' models.
    pub deployments: Vec<DeploymentConfig>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeploymentConfig {
    /// Stable id; generated from group/provider/model/index when omitted.
    #[serde(default)]
    pub id: Option<String>,
    /// The provider's id, such as `openai`, `anthropic` or `groq`. An unknown one is refused.
    pub provider: String,
    /// Provider model name; `*` substitutes the wildcard capture of the group name.
    pub model: String,
    /// Instead of the provider's own address, such as a proxy or a compatible server.
    #[serde(default)]
    pub api_base: Option<String>,
    /// The provider's key, usually given as `${env:...}` or `${secret:...}`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// The API version, for providers that want one, such as Azure OpenAI.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Its share of requests, relative to the group's other deployments, where the strategy picks at random
    /// among them.
    #[serde(default = "one")]
    pub weight: u32,
    /// Lower orders are tried first; higher orders only when all lower ones are unavailable.
    #[serde(default)]
    pub order: u32,
    /// The most requests a minute it is sent. At the limit, other deployments are used, or the request waits
    /// up to `routing.queue_timeout_ms`.
    #[serde(default)]
    pub rpm: Option<u64>,
    /// The most tokens a minute it is sent, likewise.
    #[serde(default)]
    pub tpm: Option<u64>,
    /// The most requests in flight to it at once, likewise.
    #[serde(default)]
    pub max_parallel: Option<u32>,
    /// In place of `routing.timeout_ms`.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// In place of `routing.stream_timeout_ms`.
    #[serde(default)]
    pub stream_timeout_ms: Option<u64>,
    /// Sent with every request to it.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// With `routing.enable_tag_filtering`, a request with tags goes only to deployments with one of them,
    /// and one without prefers deployments tagged `default`.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Cloud region (AWS Bedrock, Vertex AI).
    #[serde(default)]
    pub region: Option<String>,
    /// Provider-specific credentials, e.g. `aws_access_key_id`, `aws_secret_access_key`,
    /// `aws_session_token`. Values support `${env:…}`.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    /// Context window; requests estimated to exceed it skip this deployment.
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub mode: DeploymentMode,
    /// The catalog name to price this as, where `model` is a name of your own (Azure deployments).
    #[serde(default)]
    pub base_model: Option<String>,
    /// Prices for this deployment, such as `input_cost_per_token`, replacing the catalog's.
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
    /// An authority to trust and a client certificate to present, for a provider behind mutual TLS.
    #[serde(default)]
    pub tls: Option<UpstreamTls>,
}

/// TLS settings for calls to one deployment. Files are named only in the configuration file, never
/// through the API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTls {
    /// PEM certificates to trust besides the system's, such as a private authority.
    #[serde(default)]
    pub ca_file: Option<String>,
    /// PEM client certificate chain to present.
    #[serde(default)]
    pub cert_file: Option<String>,
    /// PEM private key of `cert_file`.
    #[serde(default)]
    pub key_file: Option<String>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// At random, by `weight`.
    #[default]
    SimpleShuffle,
    /// Each in turn, shared across instances through `redis`.
    RoundRobin,
    /// The one with the fewest requests in flight.
    LeastBusy,
    /// The fastest lately (to the first token, when streaming), at random among those within `latency_buffer` of it.
    LatencyBased,
    /// The one that has used the fewest tokens this minute.
    UsageBased,
    /// The cheapest deployment by its price per token.
    CostBased,
}

#[derive(Debug, Clone, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct RoutingConfig {
    pub strategy: Strategy,
    /// Extra attempts after the first, within a model group.
    pub num_retries: u32,
    /// The wait before the first retry, doubling with each one after, with jitter, up to `max_backoff_ms`. A
    /// provider's `Retry-After` is waited for too, up to the same limit.
    pub retry_backoff_ms: u64,
    /// The longest wait between retries.
    pub max_backoff_ms: u64,
    /// How long a call to a deployment may take, for deployments without a `timeout_ms` of their own.
    pub timeout_ms: u64,
    /// How long a stream may go quiet, for deployments without a `stream_timeout_ms` of their own.
    pub stream_timeout_ms: u64,
    /// Deployment failures per minute tolerated before a cooldown.
    pub allowed_fails: u32,
    /// How long a deployment is taken out of rotation once it fails more than `allowed_fails` times in a
    /// minute. Doubles after each failed recovery probe, up to `max_cooldown_secs`.
    pub cooldown_secs: f64,
    /// A model group to the groups tried in turn when it fails.
    pub fallbacks: BTreeMap<String, Vec<String>>,
    /// Like `fallbacks`, for requests too long for the group. A group without an entry here uses `fallbacks`.
    pub context_window_fallbacks: BTreeMap<String, Vec<String>>,
    /// Like `fallbacks`, for requests a provider refuses on content grounds. A group without an entry here
    /// uses `fallbacks`.
    pub content_policy_fallbacks: BTreeMap<String, Vec<String>>,
    /// Fallbacks for any group without its own list.
    pub default_fallbacks: Vec<String>,
    /// The most fallback groups tried for one request.
    pub max_fallbacks: usize,
    /// Latency-based routing picks randomly among deployments within this fraction of the fastest.
    pub latency_buffer: f64,
    /// Seed for routing randomness (tests and reproducible benchmarks).
    pub seed: Option<u64>,
    /// Retry counts per error code (`rate_limited`, `timeout`, …) overriding `num_retries`.
    pub retry_policy: BTreeMap<String, u32>,
    /// `allowed_fails` per error code.
    pub allowed_fails_policy: BTreeMap<String, u32>,
    /// Cooldowns double after each failed recovery probe, up to this limit.
    pub max_cooldown_secs: f64,
    /// Concurrent probe requests allowed when a cooldown ends.
    pub half_open_probes: u32,
    /// Route by request tags (`metadata.tags` or the `x-llmvega-tags` header).
    pub enable_tag_filtering: bool,
    /// How long a request may wait for capacity when every deployment is at its limit.
    pub queue_timeout_ms: u64,
    /// How long a request may take in all, retries and fallbacks included; 0 sets no limit.
    pub total_timeout_ms: u64,
    /// Other names for model groups, which callers may use in their place.
    pub model_group_alias: BTreeMap<String, ModelAlias>,
    /// Probing deployments in the background.
    pub health_check: HealthCheckConfig,
}

/// What an alias stands for: a model group, given by name or with whether to list the alias.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged, expecting = "a model group's name, or {model, hidden}")]
pub enum ModelAlias {
    To(String),
    Detailed(AliasTarget),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AliasTarget {
    /// The model group it stands for.
    pub model: String,
    /// Left out of `/v1/models`, though still usable.
    #[serde(default)]
    pub hidden: bool,
}

impl ModelAlias {
    pub fn model(&self) -> &str {
        match self {
            Self::To(m) => m,
            Self::Detailed(t) => &t.model,
        }
    }

    pub fn hidden(&self) -> bool {
        matches!(self, Self::Detailed(t) if t.hidden)
    }
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            strategy: Strategy::SimpleShuffle,
            num_retries: 2,
            retry_backoff_ms: 500,
            max_backoff_ms: 10_000,
            timeout_ms: 600_000,
            stream_timeout_ms: 120_000,
            allowed_fails: 3,
            cooldown_secs: 60.0,
            fallbacks: BTreeMap::new(),
            context_window_fallbacks: BTreeMap::new(),
            content_policy_fallbacks: BTreeMap::new(),
            default_fallbacks: Vec::new(),
            max_fallbacks: 5,
            latency_buffer: 0.1,
            seed: None,
            retry_policy: BTreeMap::new(),
            allowed_fails_policy: BTreeMap::new(),
            max_cooldown_secs: 600.0,
            half_open_probes: 1,
            enable_tag_filtering: false,
            queue_timeout_ms: 0,
            total_timeout_ms: 0,
            model_group_alias: BTreeMap::new(),
            health_check: HealthCheckConfig::default(),
        }
    }
}

/// A name that cannot be mistaken for an id or a model pattern.
fn valid_group_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        && name.parse::<uuid_shape::Id>().is_err()
}

mod uuid_shape {
    /// The shape of an id, checked without taking a dependency for it.
    pub(super) struct Id;

    impl std::str::FromStr for Id {
        type Err = ();

        fn from_str(s: &str) -> Result<Self, ()> {
            let groups: Vec<&str> = s.split('-').collect();
            let sizes = [8, 4, 4, 4, 12];
            let ok = groups.len() == 5
                && groups.iter().zip(sizes).all(|(g, n)| g.len() == n && g.bytes().all(|c| c.is_ascii_hexdigit()));
            if ok { Ok(Self) } else { Err(()) }
        }
    }
}

impl Config {
    /// The named model sets declared on model groups.
    pub fn access_groups(&self) -> std::collections::HashMap<String, Vec<String>> {
        let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
        for group in &self.model_groups {
            for name in &group.access_groups {
                out.entry(name.clone()).or_default().push(group.name.clone());
            }
        }
        out
    }

    pub fn from_file(path: &str) -> Result<Self, ConfigError> {
        let src = std::fs::read_to_string(path).map_err(|source| ConfigError::Io { path: path.into(), source })?;
        Self::from_yaml(&src, &|name| std::env::var(name).ok())
    }

    /// Parses YAML, resolving `${env:VAR}` references with `env`, then validates. A file with
    /// `${secret:...}` references outside deployments' credentials needs them read first: see
    /// [`Config::draft`].
    pub fn from_yaml(src: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        Self::draft(src, env)?.finish(&|_| None)
    }

    /// The first step of reading a file whose `${secret:...}` references need reading: the file
    /// parsed, its environment references resolved, and its secret managers. References are
    /// checked to name a configured manager.
    pub fn draft(src: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Draft, ConfigError> {
        let mut doc = yaml::from_str(src).map_err(ConfigError::Yaml)?;
        let shown = shown::shown(&doc);
        interpolate_env(&mut doc, env).map_err(ConfigError::Interpolation)?;
        let managers: Vec<SecretManagerConfig> = match doc.get("secret_managers") {
            Some(v) => yaml::from_value(v).map_err(ConfigError::Yaml)?,
            None => Vec::new(),
        };
        let mut strings = Vec::new();
        secret_managers::strings(&doc, "", &mut strings);
        let mut errs = Vec::new();
        let mut references = std::collections::BTreeSet::new();
        for (path, text) in strings {
            for r in secret_managers::references_in(text) {
                if path.starts_with("secret_managers") {
                    errs.push(format!("{path}: a secret manager's own settings cannot come from a secret manager"));
                } else if !managers.iter().any(|m| m.name == r.manager) {
                    errs.push(format!("{path}: {r} names secret manager `{}`, which is not configured", r.manager));
                } else if !secret_managers::refreshed(&path) {
                    references.insert(r);
                }
            }
        }
        let mut names = HashSet::new();
        for m in &managers {
            if !names.insert(m.name.as_str()) {
                errs.push(format!("secret_managers: `{}` is named twice", m.name));
            }
            m.problems(&mut errs);
        }
        if !errs.is_empty() {
            return Err(ConfigError::Invalid(errs));
        }
        Ok(Draft { doc, shown, managers, references: references.into_iter().collect() })
    }

    /// Every `${secret:...}` reference left in deployments' credentials, which are read while running.
    pub fn refreshed_secrets(&self) -> Vec<SecretRef> {
        let mut found = std::collections::BTreeSet::new();
        for d in self.model_groups.iter().flat_map(|g| &g.deployments) {
            let texts = d.api_key.iter().chain(d.credentials.values()).chain(d.headers.values());
            found.extend(texts.flat_map(|t| secret_managers::references_in(t)));
        }
        found.into_iter().collect()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut errs = Vec::new();
        self.cache.problems(self, &mut errs);
        self.exports.problems(&mut errs);
        self.alerts.problems(&mut errs);
        if self.files.max_bytes == 0 || self.files.retention_days < 1 || self.files.batch_poll_secs == 0 {
            errs.push("files.max_bytes, files.retention_days and files.batch_poll_secs must be positive".into());
        }
        self.pass_through.problems(&mut errs);
        let mut guardrail_names = HashSet::new();
        for (i, g) in self.guardrails.iter().enumerate() {
            if !guardrail_names.insert(g.name.as_str()) {
                errs.push(format!("guardrails: `{}` is named twice", g.name));
            }
            g.problems(&format!("guardrails[{i}]"), &mut errs);
        }
        if self.alerts.rules.iter().any(|r| !r.emails.is_empty()) && self.email.is_none() {
            errs.push("alerts.rules need `email` to send with".to_string());
        }
        if !self.alerts.rules.is_empty() && self.database.is_none() {
            errs.push(
                "alerts.rules need a `database`: it is how instances agree that an alert has been sent".to_string(),
            );
        }
        if let Some(focus) = &self.focus {
            focus.problems(&mut errs);
            if self.database.is_none() {
                errs.push("focus needs a `database`: costs are read from the usage on record".to_string());
            }
        }
        if !self.exports.destinations.is_empty() && self.database.is_none() {
            errs.push(
                "exports.destinations need a `database`: requests are exported once they are on the record".to_string(),
            );
        }
        if self.metrics.enabled && self.metrics.bearer_token.is_none() && !self.metrics.public {
            errs.push("metrics needs `bearer_token`, or `public: true` if the network is what protects it".to_string());
        }
        if self.metrics.key_budget_gauges && !self.metrics.labels.contains(&MetricLabel::Key) {
            errs.push("metrics.key_budget_gauges needs `key` in metrics.labels".to_string());
        }
        if self.tracing.enabled && self.tracing.otlp_endpoint.is_none() {
            errs.push("tracing needs `otlp_endpoint`".to_string());
        }
        if !(0.0..=1.0).contains(&self.tracing.sample_ratio) {
            errs.push("tracing.sample_ratio must be between 0 and 1".to_string());
        }
        for (name, days) in [
            ("usage.log_retention_days", Some(self.usage.log_retention_days)),
            ("usage.daily_retention_days", self.usage.daily_retention_days),
            ("usage.body_retention_days", self.usage.body_retention_days),
        ] {
            if days.is_some_and(|d| d < 1) {
                errs.push(format!("{name} must be at least 1"));
            }
        }
        match (&self.auth.master_key, self.auth.allow_unauthenticated) {
            (Some(k), _) if !k.starts_with("sk-") || k.len() < 20 => {
                errs.push("auth.master_key must start with `sk-` and be at least 20 characters".into())
            }
            (Some(k), _) if too_repetitive(k.trim_start_matches("sk-")) => {
                errs.push("auth.master_key is too predictable; use a randomly generated value".into())
            }
            (None, false) if self.database.is_none() => errs.push(
                "auth.master_key is required (set auth.allow_unauthenticated: true only for local development)".into(),
            ),
            _ => {}
        }
        if let Some(db) = &self.database {
            if db.max_connections == 0 {
                errs.push("database.max_connections must be at least 1".into());
            }
            if db.min_connections > db.max_connections {
                errs.push("database.min_connections cannot be more than database.max_connections".into());
            }
            if db.acquire_timeout_secs == 0 {
                errs.push("database.acquire_timeout_secs must be at least 1".into());
            }
            if db.aws_iam.as_ref().is_some_and(|iam| iam.region.trim().is_empty()) {
                errs.push("database.aws_iam.region is required".into());
            }
        }
        if self.database.is_some() {
            match &self.auth.key_pepper {
                None => errs.push("auth.key_pepper is required when a database is configured".into()),
                Some(p) if p.len() < 32 => errs.push("auth.key_pepper must be at least 32 characters".into()),
                Some(p) if too_repetitive(p) => {
                    errs.push("auth.key_pepper is too predictable; use a randomly generated value".into())
                }
                _ => {}
            }
        }
        for (what, list) in [
            ("server.trusted_proxies", &self.server.trusted_proxies),
            ("server.tenant_networks", &self.server.tenant_networks),
            ("auth.allowed_ips", &self.auth.allowed_ips),
        ] {
            if let Some(bad) = list.iter().find(|c| c.parse::<Cidr>().is_err()) {
                errs.push(format!("{what}: `{bad}` is not an IP address or CIDR range"));
            }
        }
        if let Some(tls) = &self.server.tls {
            if tls.cert_file.trim().is_empty() || tls.key_file.trim().is_empty() {
                errs.push("server.tls needs cert_file and key_file".into());
            }
            if tls.reload_secs == 0 {
                errs.push("server.tls.reload_secs must be at least 1".into());
            }
        }
        if self.server.max_in_flight == Some(0) {
            errs.push("server.max_in_flight must be at least 1 (leave it out for no limit)".into());
        }
        if let Some(public) = &self.server.public_url
            && !is_secure_url(public)
        {
            errs.push("server.public_url must use https (plain http only to this machine)".into());
        }
        if let Some(email) = &self.email {
            if self.database.is_none() {
                errs.push("email needs a database".into());
            }
            if self.server.public_url.is_none() {
                errs.push("email needs server.public_url, for the links it sends".into());
            }
            let local = ["127.0.0.1", "localhost", "::1"].contains(&email.host.as_str());
            if email.tls == EmailTls::None && !local {
                errs.push("email.tls: none is allowed only to this machine".into());
            }
            if !email.from.contains('@') {
                errs.push("email.from must be an address such as `LLMVega <llmvega@example.com>`".into());
            }
        }
        if let Some(secrets) = &self.secrets {
            if !secrets.keys.contains_key(&secrets.active) {
                errs.push(format!("secrets.active: there is no key named `{}`", secrets.active));
            }
            for (name, value) in &secrets.keys {
                if name.is_empty() || name.len() > 64 {
                    errs.push("secrets.keys: names are 1 to 64 characters".into());
                }
                if value.len() < 32 || too_repetitive(value) {
                    errs.push(format!("secrets.keys.{name} must be at least 32 random characters"));
                }
            }
        }
        for (what, map) in [("discounts", &self.pricing.discounts), ("margins", &self.pricing.margins)] {
            if let Some((provider, _)) = map.iter().find(|(_, v)| !v.is_valid()) {
                errs.push(format!("pricing.{what}.{provider} is not a fraction"));
            }
        }
        if self.pricing.discounts.values().any(|v| v.0.parse::<f64>().is_ok_and(|f| f > 1.0)) {
            errs.push("pricing.discounts are fractions of at most 1".into());
        }
        if self.budgets.exceeded_status.is_some_and(|s| s != 429 && s != 402) {
            errs.push("budgets.exceeded_status must be 429 or 402".into());
        }
        if self
            .budgets
            .throttle_from
            .as_ref()
            .is_some_and(|f| !f.is_valid() || f.0.parse::<f64>().is_ok_and(|v| v >= 1.0))
        {
            errs.push("budgets.throttle_from must be a fraction below 1".into());
        }
        if !self.budgets.alert_emails.is_empty() && self.email.is_none() {
            errs.push("budgets.alert_emails needs email".into());
        }
        let limits = &self.rate_limits;
        if limits.expected_instances == 0 || limits.parallel_lease_secs == 0 {
            errs.push("rate_limits.expected_instances and parallel_lease_secs must be positive".into());
        }
        if !(0.0..=1.0).contains(&limits.output_reservation) || !(0.0..=1.0).contains(&limits.saturation) {
            errs.push("rate_limits.output_reservation and saturation are fractions from 0 to 1".into());
        }
        if self.usage.batch_size == 0 || self.usage.flush_ms == 0 {
            errs.push("usage.batch_size and usage.flush_ms must be positive".into());
        }
        if self.usage.log_retention_days < 1 {
            errs.push("usage.log_retention_days must be at least 1".into());
        }
        if self.auth.key_cache_redis && self.redis.is_none() {
            errs.push("auth.key_cache_redis needs redis".into());
        }
        if let Some(rotation) = &self.auth.key_rotation {
            match (&rotation.webhook_url, &rotation.signing_secret) {
                (Some(url), Some(secret)) => {
                    if !is_secure_url(url) {
                        errs.push(
                            "auth.key_rotation.webhook_url must use https (plain http only to this machine)".into(),
                        );
                    }
                    if secret.len() < 32 || too_repetitive(secret) {
                        errs.push("auth.key_rotation.signing_secret must be at least 32 random characters".into());
                    }
                }
                (None, None) => {}
                _ => errs.push("auth.key_rotation.webhook_url and signing_secret go together".into()),
            }
            if rotation.webhook_url.is_none() && rotation.secret_manager.is_none() {
                errs.push("auth.key_rotation needs a webhook_url, a secret_manager, or both".into());
            }
            if let Some(dest) = &rotation.secret_manager {
                dest.problems("auth.key_rotation.secret_manager", &self.secret_managers, &mut errs);
            }
            if self.database.is_none() {
                errs.push("auth.key_rotation needs a database".into());
            }
        }
        if let Some(dest) = &self.auth.key_storage {
            dest.problems("auth.key_storage", &self.secret_managers, &mut errs);
            if self.database.is_none() {
                errs.push("auth.key_storage needs a database: it is where keys are made".into());
            }
        }
        let mut mcp_names = HashSet::new();
        for m in &self.mcp_servers {
            if !mcp_names.insert(m.name.as_str()) {
                errs.push(format!("mcp_servers: `{}` is named twice", m.name));
            }
            m.problems(&mut errs);
        }
        let mut search_names = HashSet::new();
        for t in &self.search_tools {
            if !search_names.insert(t.name.as_str()) {
                errs.push(format!("search_tools: `{}` is named twice", t.name));
            }
            t.problems(&mut errs);
        }
        let mut prompt_names = HashSet::new();
        for p in &self.prompts {
            if !prompt_names.insert(p.name.as_str()) {
                errs.push(format!("prompts: `{}` is named twice", p.name));
            }
            if !valid_name(&p.name) {
                errs.push(format!("prompts.{}: names are letters, digits, `-` and `_`, at most 64", p.name));
            }
            for why in prompt::template_problems(&p.messages, p.model.as_deref(), &p.parameters) {
                errs.push(format!("prompts.{}: {why}", p.name));
            }
        }
        let mut plugin_names = HashSet::new();
        for p in &self.plugins {
            if !plugin_names.insert(p.name.as_str()) {
                errs.push(format!("plugins: `{}` is named twice", p.name));
            }
            p.problems(&mut errs);
            if p.hooks.contains(&PluginHook::Log) {
                let name = format!("plugin-{}", p.name);
                if self.exports.destinations.iter().any(|d| d.name == name) {
                    errs.push(format!("plugins.{}: its log destination `{name}` is named in exports too", p.name));
                }
                if self.database.is_none() {
                    errs.push(format!(
                        "plugins.{}: `log` needs a database: requests are sent once on the record",
                        p.name
                    ));
                }
            }
        }
        let with = |hook: PluginHook| self.plugins.iter().filter(|p| p.hooks.contains(&hook)).count();
        if with(PluginHook::Auth) > 1 {
            errs.push("plugins: only one may have the `auth` hook".into());
        }
        if with(PluginHook::Route) > 1 {
            errs.push("plugins: only one may have the `route` hook".into());
        }
        if with(PluginHook::Auth) == 1 {
            if self.auth.introspection.is_some() {
                errs.push(
                    "plugins: an `auth` plugin and auth.introspection would both decide on the same tokens".into(),
                );
            }
            if self.database.is_none() || self.auth.key_pepper.is_none() {
                errs.push("plugins: the `auth` hook needs a database and auth.key_pepper".into());
            }
        }
        let mut manager_names = HashSet::new();
        for m in &self.secret_managers {
            if !manager_names.insert(m.name.as_str()) {
                errs.push(format!("secret_managers: `{}` is named twice", m.name));
            }
            m.problems(&mut errs);
        }
        if self.auth.key_expiry_alert_days.is_some() && self.email.is_none() {
            errs.push("auth.key_expiry_alert_days needs email".into());
        }
        if self.auth.key_expiry_alert_days.is_some_and(|d| d < 1) {
            errs.push("auth.key_expiry_alert_days must be at least 1".into());
        }
        if self.auth.cli_login.key_lifetime_secs < 60 {
            errs.push("auth.cli_login.key_lifetime_secs must be at least 60".into());
        }
        let invalid_header =
            |h: &String| h.is_empty() || !h.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
        if let Some(bad) = self.auth.key_headers.iter().find(|h| invalid_header(h)) {
            errs.push(format!("auth.key_headers: `{bad}` is not a header name"));
        }
        for base in &self.team_models.allowed_api_bases {
            if !is_secure_url(base) {
                errs.push(format!("team_models.allowed_api_bases: `{base}` must use https"));
            }
        }
        let ids = [
            ("auth.default_user.organizations", &self.auth.default_user.organizations),
            ("auth.default_user.teams", &self.auth.default_user.teams),
        ];
        for (what, list) in ids {
            if let Some(bad) = list.iter().find(|id| id.parse::<uuid_shape::Id>().is_err()) {
                errs.push(format!("{what}: `{bad}` is not an id"));
            }
        }
        if self.responses.store && self.database.is_none() {
            errs.push("responses.store needs a database".into());
        }
        if self.responses.retention_days < 1 {
            errs.push("responses.retention_days must be at least 1".into());
        }
        let auth = &self.auth;
        let uses_providers = auth.jwt.is_some()
            || auth.introspection.is_some()
            || auth.trusted_header.is_some()
            || !auth.oidc.is_empty();
        if uses_providers && self.database.is_none() {
            errs.push("auth.jwt, introspection, trusted_header and oidc need a database (users live there)".into());
        }
        if auth.session.idle_secs <= 0 || auth.session.absolute_secs <= 0 {
            errs.push("auth.session durations must be positive".into());
        }
        let mut urls: Vec<(String, &str)> = Vec::new();
        if let Some(j) = &auth.jwt {
            urls.push(("auth.jwt.issuer".into(), &j.issuer));
            if j.auto_create_teams && j.team_name_claim.is_none() {
                errs.push("auth.jwt.auto_create_teams needs team_name_claim".into());
            }
            if let Some(u) = &j.jwks_url {
                urls.push(("auth.jwt.jwks_url".into(), u));
            }
        }
        if let Some(i) = &auth.introspection {
            urls.push(("auth.introspection.url".into(), &i.url));
        }
        let mut seen_oidc = HashSet::new();
        for o in &auth.oidc {
            urls.push((format!("auth.oidc[{}].issuer", o.id), &o.issuer));
            let good_id = !o.id.is_empty() && o.id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
            if !good_id {
                errs.push(format!("auth.oidc: `{}` is not a valid id (letters, digits, `-`, `_`)", o.id));
            }
            if !seen_oidc.insert(&o.id) {
                errs.push(format!("auth.oidc: `{}` is defined twice", o.id));
            }
        }
        for (what, url) in urls {
            if !is_secure_url(url) {
                errs.push(format!("{what} must use https (plain http only to this machine)"));
            }
        }
        if auth.trusted_header.is_some() && self.server.trusted_proxies.is_empty() {
            errs.push(
                "auth.trusted_header needs server.trusted_proxies: otherwise anyone could set those headers".into(),
            );
        }
        // With a database, models can be added from the dashboard instead.
        if self.model_groups.is_empty() && self.database.is_none() {
            errs.push(
                "model_groups must define at least one model group (or set `database` and add models from the dashboard)"
                    .into(),
            );
        }
        if let Some(owner) = self.first_owner() {
            if self.database.is_none() {
                errs.push("auth.first_owner needs a `database` to keep the owner in".into());
            }
            if !owner.email.contains('@') || owner.email.len() > 254 {
                errs.push("auth.first_owner.email is not an email address".into());
            }
            if owner.password.is_empty() {
                errs.push("auth.first_owner.password is empty".into());
            }
        }
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        for (gi, g) in self.model_groups.iter().enumerate() {
            let at = format!("model_groups[{gi}]");
            if g.name.trim().is_empty() {
                errs.push(format!("{at}.name must not be empty"));
            }
            if g.name.matches('*').count() > 1 {
                errs.push(format!("{at}.name may contain at most one `*`"));
            }
            if !names.insert(g.name.as_str()) {
                errs.push(format!("{at}.name `{}` is defined twice", g.name));
            }
            if let Some(bad) = g.access_groups.iter().find(|n| !valid_group_name(n)) {
                errs.push(format!("{at}.access_groups: `{bad}` is not a valid name (letters, digits, `-`, `_`)"));
            }
            if g.deployments.is_empty() {
                errs.push(format!("{at} (`{}`) has no deployments", g.name));
            }
            for (di, d) in g.deployments.iter().enumerate() {
                let at = format!("{at}.deployments[{di}]");
                if d.provider.trim().is_empty() {
                    errs.push(format!("{at}.provider must not be empty"));
                }
                if d.model.trim().is_empty() {
                    errs.push(format!("{at}.model must not be empty"));
                }
                if d.model == "*" && !g.name.contains('*') {
                    errs.push(format!("{at}.model `*` requires a wildcard group name"));
                }
                if d.weight == 0 {
                    errs.push(format!("{at}.weight must be positive"));
                }
                if let Some((field, _)) = d.prices.iter().find(|(_, price)| !price.is_valid()) {
                    errs.push(format!("{at}.prices.{field} is not a price"));
                }
                if let Some(tls) = &d.tls {
                    if tls.cert_file.is_some() != tls.key_file.is_some() {
                        errs.push(format!("{at}.tls needs cert_file and key_file together"));
                    }
                    if *tls == UpstreamTls::default() {
                        errs.push(format!("{at}.tls sets nothing"));
                    }
                }
                if let Some(id) = &d.id
                    && !ids.insert(id.clone())
                {
                    errs.push(format!("{at}.id `{id}` is used twice"));
                }
                // Models added at run time are `model:<id>`, and a connection test's `test:<id>`.
                if d.id.as_deref().is_some_and(|id| id.starts_with("model:") || id.starts_with("test:")) {
                    errs.push(format!(
                        "{at}.id must not start with `model:` or `test:`, which are for models added at run time"
                    ));
                }
            }
        }
        let mut router_names = HashSet::new();
        for r in &self.auto_routers {
            if !router_names.insert(r.name.as_str()) {
                errs.push(format!("auto_routers: `{}` is named twice", r.name));
            }
            r.problems(&names, &mut errs);
        }
        errs.extend(self.routing.problems(&|name| names.contains(name)));
        if errs.is_empty() { Ok(()) } else { Err(ConfigError::Invalid(errs)) }
    }
}

impl RoutingConfig {
    /// What is wrong with these settings, `known` saying which model groups exist. Fallbacks to a
    /// group that later goes away are skipped when they come up.
    pub fn problems(&self, known: &dyn Fn(&str) -> bool) -> Vec<String> {
        let r = self;
        let mut errs: Vec<String> = Vec::new();
        let lists = [
            ("fallbacks", &r.fallbacks),
            ("context_window_fallbacks", &r.context_window_fallbacks),
            ("content_policy_fallbacks", &r.content_policy_fallbacks),
        ];
        for (field, map) in lists {
            for (from, targets) in map {
                if !known(from) {
                    errs.push(format!("routing.{field}: unknown model group `{from}`"));
                }
                for t in targets {
                    if !known(t) {
                        errs.push(format!("routing.{field}.{from}: unknown model group `{t}`"));
                    }
                    if t == from {
                        errs.push(format!("routing.{field}.{from}: a group cannot fall back to itself"));
                    }
                }
            }
        }
        for t in &r.default_fallbacks {
            if !known(t) {
                errs.push(format!("routing.default_fallbacks: unknown model group `{t}`"));
            }
        }
        for (alias, to) in &r.model_group_alias {
            if alias.trim().is_empty() {
                errs.push("routing.model_group_alias: an alias needs a name".into());
            } else if known(alias) {
                errs.push(format!("routing.model_group_alias.{alias}: a model group has this name already"));
            }
            if !known(to.model()) {
                errs.push(format!("routing.model_group_alias.{alias}: unknown model group `{}`", to.model()));
            }
        }
        if !(0.0..=10.0).contains(&r.latency_buffer) {
            errs.push("routing.latency_buffer must be between 0 and 10".into());
        }
        for (field, map) in [("retry_policy", &r.retry_policy), ("allowed_fails_policy", &r.allowed_fails_policy)] {
            for code in map.keys() {
                if lv_types::ErrorKind::from_code(code).is_none() {
                    errs.push(format!(
                        "routing.{field}: unknown error code `{code}` (e.g. rate_limited, timeout, service_unavailable)"
                    ));
                }
            }
        }
        if r.half_open_probes == 0 {
            errs.push("routing.half_open_probes must be at least 1".into());
        }
        if r.health_check.enabled && r.health_check.interval_secs == 0 {
            errs.push("routing.health_check.interval_secs must be positive".into());
        }
        if r.cooldown_secs < 0.0 {
            errs.push("routing.cooldown_secs must not be negative".into());
        }
        if r.max_backoff_ms < r.retry_backoff_ms {
            errs.push("routing.max_backoff_ms must not be less than retry_backoff_ms".into());
        }
        if r.timeout_ms == 0 || r.stream_timeout_ms == 0 {
            errs.push("routing.timeout_ms and routing.stream_timeout_ms must be positive".into());
        }
        if r.max_cooldown_secs < r.cooldown_secs {
            errs.push("routing.max_cooldown_secs must not be less than cooldown_secs".into());
        }
        if !r.cooldown_secs.is_finite() || !r.max_cooldown_secs.is_finite() || !r.latency_buffer.is_finite() {
            errs.push("routing: numbers must be finite".into());
        }
        errs
    }
}

impl DeploymentConfig {
    /// The configured id, or a deterministic one derived from its position.
    pub fn resolved_id(&self, group: &str, index: usize) -> String {
        self.id.clone().unwrap_or_else(|| format!("{group}/{}/{}#{index}", self.provider, self.model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-test-0123456789abcdef";

    #[test]
    fn cidr_ranges() {
        let c = |s: &str| s.parse::<Cidr>().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(c("10.0.0.0/8").contains(ip("10.9.8.7")) && !c("10.0.0.0/8").contains(ip("11.0.0.1")));
        assert!(c("192.0.2.1").contains(ip("192.0.2.1")) && !c("192.0.2.1").contains(ip("192.0.2.2")));
        assert!(c("0.0.0.0/0").contains(ip("8.8.8.8")) && !c("0.0.0.0/0").contains(ip("::1")));
        assert!(c("2001:db8::/32").contains(ip("2001:db8:1::1")) && !c("2001:db8::/32").contains(ip("2001:db9::1")));
        assert!(c("127.0.0.1").contains(ip("::ffff:127.0.0.1")), "IPv4-mapped addresses count as IPv4");
        assert!("10.0.0.0/33".parse::<Cidr>().is_err() && "nope".parse::<Cidr>().is_err());
    }

    #[test]
    fn predictable_secrets_are_rejected() {
        let yaml = |extra: &str, master: &str| {
            format!(
                "auth:\n  master_key: {master}\n{extra}model_groups:\n  - name: g\n    deployments:\n      - {{provider: openai, model: m, api_key: k}}\n"
            )
        };
        assert!(Config::from_yaml(&yaml("", KEY), &|_| None).is_ok());
        let err = Config::from_yaml(&yaml("", "sk-aaaaaaaaaaaaaaaaaaaaaaaa"), &|_| None).unwrap_err().to_string();
        assert!(err.contains("too predictable"), "{err}");
        let bad_ips = yaml("  allowed_ips: [\"not-an-ip\"]\n", KEY);
        assert!(Config::from_yaml(&bad_ips, &|_| None).unwrap_err().to_string().contains("auth.allowed_ips"));
    }

    #[test]
    fn production_refuses_example_secrets_and_development_only_warns() {
        let yaml = |server: &str, auth: &str| {
            format!(
                "server: {{{server}}}\nauth: {{{auth}}}\ndatabase: {{url: \"postgres://localhost/m\"}}\nmodel_groups:\n  - name: g\n    deployments: [{{provider: openai, model: m, api_key: k}}]\n"
            )
        };
        let good = "master_key: sk-Qm7vT2xK9pLw4ZrN8bYc, key_pepper: Hq4nW8vZp2Lr6Tx9Kb3Mf7Yc1Gd5Sj0A";
        let cfg = Config::from_yaml(&yaml("", good), &|_| None).unwrap();
        assert!(cfg.production_problems().is_empty(), "{:?}", cfg.production_problems());

        // Copied from an example, or a placeholder: refused in production, named, with what to do.
        let copied = "master_key: sk-local-0123456789abcdef, key_pepper: change-me-to-a-long-random-pepper-value";
        let cfg = Config::from_yaml(&yaml("", copied), &|_| None).unwrap();
        let problems = cfg.production_problems();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[0].starts_with("auth.master_key looks like an example")
                && problems[0].contains("llmvega setup init")
        );
        assert!(problems[1].starts_with("auth.key_pepper"));
        assert!(cfg.development_warnings().is_empty());
        // In development the same are only warned about.
        let cfg = Config::from_yaml(&yaml("environment: development", copied), &|_| None).unwrap();
        assert!(cfg.production_problems().is_empty());
        assert_eq!(cfg.development_warnings().len(), 2);

        // Authentication turned off is for development only.
        let open = "server: {}\nauth: {allow_unauthenticated: true}\nmodel_groups:\n  - name: g\n    deployments: [{provider: openai, model: m, api_key: k}]\n";
        let cfg = Config::from_yaml(open, &|_| None).unwrap();
        assert!(cfg.production_problems()[0].contains("allow_unauthenticated"));
        let unknown = Config::from_yaml("server: {environment: staging}\n", &|_| None).unwrap_err().to_string();
        assert!(unknown.contains("staging"), "{unknown}");
    }

    #[test]
    fn a_database_lets_the_master_key_be_retired() {
        let with_db = "auth: {key_pepper: Hq4nW8vZp2Lr6Tx9Kb3Mf7Yc1Gd5Sj0A}\ndatabase: {url: \"postgres://localhost/m\"}\nmodel_groups:\n  - name: g\n    deployments: [{provider: openai, model: m, api_key: k}]\n";
        assert!(Config::from_yaml(with_db, &|_| None).is_ok());
        // Without a database there is nothing else to sign in with.
        let without =
            "auth: {}\nmodel_groups:\n  - name: g\n    deployments: [{provider: openai, model: m, api_key: k}]\n";
        assert!(Config::from_yaml(without, &|_| None).unwrap_err().to_string().contains("auth.master_key is required"));
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
    }

    fn base() -> String {
        format!(
            r#"
auth:
  master_key: {KEY}
model_groups:
  - name: gpt
    deployments:
      - provider: openai
        model: gpt-4o
        api_key: ${{env:OPENAI_KEY}}
      - provider: groq
        model: llama
        weight: 3
        order: 1
  - name: claude
    deployments:
      - provider: anthropic
        model: claude-sonnet
  - name: "openai/*"
    deployments:
      - provider: openai
        model: "*"
routing:
  strategy: latency-based
  fallbacks:
    gpt: [claude]
"#
        )
    }

    #[test]
    fn parses_full_config_with_env() {
        let cfg = Config::from_yaml(&base(), &env(&[("OPENAI_KEY", "sk-real")])).unwrap();
        assert_eq!(cfg.server.port, 4000);
        assert_eq!(cfg.model_groups.len(), 3);
        let d = &cfg.model_groups[0].deployments;
        assert_eq!(d[0].api_key.as_deref(), Some("sk-real"));
        assert_eq!((d[1].weight, d[1].order), (3, 1));
        assert_eq!(cfg.routing.strategy, Strategy::LatencyBased);
        assert_eq!(cfg.routing.num_retries, 2);
        assert_eq!(cfg.routing.fallbacks["gpt"], vec!["claude"]);
        assert_eq!(d[0].resolved_id("gpt", 0), "gpt/openai/gpt-4o#0");
    }

    #[test]
    fn missing_env_var_is_reported_with_its_path() {
        let err = Config::from_yaml(&base(), &env(&[])).unwrap_err().to_string();
        assert!(err.contains("OPENAI_KEY"), "{err}");
        assert!(err.contains("model_groups[0].deployments[0].api_key"), "{err}");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let src = base().replace("strategy: latency-based", "strategy: latency-based\n  num_retrys: 3");
        let err = Config::from_yaml(&src, &env(&[("OPENAI_KEY", "x")])).unwrap_err().to_string();
        assert!(err.contains("num_retrys"), "{err}");
    }

    #[test]
    fn validation_collects_all_errors() {
        let src = r#"
auth:
  master_key: weak
model_groups:
  - name: a
    deployments: []
  - name: a
    deployments:
      - {provider: openai, model: "*", weight: 0}
routing:
  fallbacks:
    a: [missing, a]
"#;
        let Err(ConfigError::Invalid(errs)) = Config::from_yaml(src, &env(&[])) else {
            panic!("expected validation errors")
        };
        let all = errs.join("\n");
        for needle in [
            "master_key",
            "has no deployments",
            "defined twice",
            "requires a wildcard",
            "weight must be positive",
            "unknown model group `missing`",
            "cannot fall back to itself",
        ] {
            assert!(all.contains(needle), "missing `{needle}` in:\n{all}");
        }
    }

    #[test]
    fn stage6_routing_options() {
        let src = format!(
            "{}redis: {{url: \"redis://localhost:6379\"}}\n",
            base().replace(
                "strategy: latency-based",
                "strategy: latency-based\n  retry_policy: {rate_limited: 4}\n  allowed_fails_policy: {timeout: 0}\n  queue_timeout_ms: 2000\n  health_check: {enabled: true, interval_secs: 60}"
            )
        );
        let cfg = Config::from_yaml(&src, &env(&[("OPENAI_KEY", "k")])).unwrap();
        assert_eq!(cfg.routing.retry_policy["rate_limited"], 4);
        assert!(cfg.routing.health_check.enabled && cfg.routing.health_check.exclude_unhealthy);
        assert_eq!(cfg.redis.unwrap().namespace, "llmvega");
        let bad =
            base().replace("strategy: latency-based", "strategy: latency-based\n  retry_policy: {rate_limitted: 4}");
        let err = Config::from_yaml(&bad, &env(&[("OPENAI_KEY", "k")])).unwrap_err().to_string();
        assert!(err.contains("unknown error code `rate_limitted`"), "{err}");
    }

    #[test]
    fn access_groups_come_from_model_groups() {
        let src = format!(
            "auth: {{master_key: {KEY}}}\nmodel_groups:\n  - name: a\n    access_groups: [beta, cheap]\n    deployments: [{{provider: openai, model: m}}]\n  - name: b\n    access_groups: [beta]\n    deployments: [{{provider: openai, model: m}}]\n"
        );
        let groups = Config::from_yaml(&src, &env(&[])).unwrap().access_groups();
        assert_eq!(groups["beta"], vec!["a", "b"]);
        assert_eq!(groups["cheap"], vec!["a"]);
        let id = src.replace("cheap", "0190a000-0000-7000-8000-000000000000");
        let err = Config::from_yaml(&id, &env(&[])).unwrap_err().to_string();
        assert!(err.contains("not a valid name"), "a name must not pass for a stored group's id: {err}");
    }

    #[test]
    fn new_settings_are_checked_together() {
        let src = format!(
            "secrets: {{active: nope, keys: {{weak: short}}}}\nauth:\n  master_key: {KEY}\n  key_cache_redis: true\n  key_expiry_alert_days: 0\n  key_headers: [\"bad header\"]\n  key_rotation: {{webhook_url: \"http://example.com/x\", signing_secret: short}}\nserver: {{public_url: \"http://example.com\"}}\nemail: {{host: smtp.example.com, tls: none, from: nobody}}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m}}]\n"
        );
        let Err(ConfigError::Invalid(errs)) = Config::from_yaml(&src, &env(&[])) else {
            panic!("expected validation errors")
        };
        let all = errs.join("\n");
        for needle in [
            "key_cache_redis needs redis",
            "secrets.active",
            "secrets.keys.weak",
            "key_expiry_alert_days must be at least 1",
            "not a header name",
            "webhook_url must use https",
            "signing_secret",
            "public_url must use https",
            "tls: none is allowed only",
            "email.from",
            "email needs a database",
        ] {
            assert!(all.contains(needle), "missing `{needle}` in:\n{all}");
        }
    }

    #[test]
    fn prices_stay_as_written_and_are_checked() {
        let doc = |prices: &str, top: &str| {
            format!(
                "auth: {{master_key: {KEY}}}\n{top}model_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, prices: {prices}}}]\n"
            )
        };
        let cfg = Config::from_yaml(
            &doc(
                "{input_cost_per_token: \"0.00000015\", output_cost_per_token: 0.5}",
                "pricing: {discounts: {openai: 0.1}}\n",
            ),
            &env(&[]),
        )
        .unwrap();
        let prices = &cfg.model_groups[0].deployments[0].prices;
        assert_eq!(prices["input_cost_per_token"].0, "0.00000015");
        assert_eq!(prices["output_cost_per_token"].0, "0.5");
        assert_eq!(cfg.pricing.discounts["openai"].0, "0.1");
        let bad = Config::from_yaml(&doc("{input_cost_per_token: free}", ""), &env(&[])).unwrap_err().to_string();
        assert!(bad.contains("is not a price"), "{bad}");
        let bad =
            Config::from_yaml(&doc("{}", "pricing: {discounts: {openai: 2}}\n"), &env(&[])).unwrap_err().to_string();
        assert!(bad.contains("at most 1"), "{bad}");
    }

    #[test]
    fn pass_through_routes_are_checked() {
        let doc = |routes: &str| {
            format!(
                "auth: {{master_key: {KEY}}}\npass_through:\n  routes: {routes}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m}}]\n"
            )
        };
        let good = doc(
            "[{name: openai, path: /openai, provider: openai}, {name: tools, path: /svc/tools, target: \"https://tools.example.com/api\", headers: {Authorization: \"Bearer ${env:T}\"}}]",
        );
        let cfg = Config::from_yaml(&good, &env(&[("T", "tok")])).unwrap();
        assert_eq!(cfg.pass_through.routes[1].headers["Authorization"], "Bearer tok");
        assert_eq!(cfg.pass_through.max_request_bytes, 32 * 1024 * 1024);
        for (routes, needle) in [
            ("[{name: a, path: /x, provider: mistral}]", ".provider: one of"),
            ("[{name: a, path: /x}]", "one of `provider` or `target`"),
            ("[{name: a, path: /x, provider: openai, target: \"https://e.com\"}]", "one of `provider` or `target`"),
            ("[{name: a, path: /x, target: \"https://e.com/?k=1\"}]", "no query"),
            ("[{name: a, path: /x, target: \"ftp://e.com\"}]", "no query"),
            ("[{name: a, path: /x, target: \"https://e.com\", deployment: d}]", "only with `provider`"),
            ("[{name: a, path: /v1/x, provider: openai}]", "served by the gateway itself"),
            ("[{name: a, path: /admin, provider: openai}]", "served by the gateway itself"),
            ("[{name: a, path: x, provider: openai}]", ".path: like"),
            ("[{name: a, path: /x/../y, provider: openai}]", ".path: like"),
            ("[{name: a, path: /x/, provider: openai}]", ".path: like"),
            ("[{name: \"a b\", path: /x, provider: openai}]", ".name:"),
            ("[{name: a, path: /x, provider: openai}, {name: a, path: /y, provider: openai}]", "used twice"),
            ("[{name: a, path: /x, provider: openai}, {name: b, path: /x, provider: openai}]", "used twice"),
            (
                "[{name: a, path: /x, provider: openai}, {name: b, path: /x/y, provider: openai}]",
                "one would hide the other",
            ),
            ("[{name: a, path: /x, target: \"https://e.com\", headers: {Host: h}}]", "cannot be set"),
            ("[{name: a, path: /x, provider: openai, timeout_ms: 0}]", "timeout_ms must be positive"),
        ] {
            let err = Config::from_yaml(&doc(routes), &env(&[])).unwrap_err().to_string();
            assert!(err.contains(needle), "{routes}: expected `{needle}` in {err}");
        }
    }

    #[test]
    fn search_tools_are_checked() {
        let doc = |tools: &str| {
            format!(
                "search_tools: {tools}\nauth: {{master_key: {KEY}}}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, api_key: k}}]\n"
            )
        };
        let good = "[{name: web, provider: tavily, api_key: tvly-1, cost_per_query: \"0.008\"}, {name: local, provider: searxng, api_base: \"http://searx.internal\"}]";
        let cfg = Config::from_yaml(&doc(good), &|_| None).unwrap();
        assert_eq!(cfg.search_tools.len(), 2);
        assert_eq!((cfg.search_tools[0].timeout_ms, cfg.search_tools[0].available_to_all), (30_000, false));
        assert_eq!(cfg.shown["search_tools"][0]["api_key"], "(hidden)");
        for (tools, needle) in [
            ("[{name: a, provider: bing, api_key: k}]", "provider is one of"),
            ("[{name: a, provider: tavily}]", "needs an api_key"),
            ("[{name: a, provider: searxng}]", "needs the api_base"),
            ("[{name: a, provider: google_pse, api_key: k}]", "needs an engine_id"),
            ("[{name: a, provider: exa, api_key: k, api_base: \"ftp://h\"}]", "http or https"),
            ("[{name: a, provider: exa, api_key: k, cost_per_query: \"-1\"}]", "0 or more"),
            ("[{name: \"a b\", provider: exa, api_key: k}]", "names are letters"),
            ("[{name: a, provider: exa, api_key: k, timeout_ms: 0}]", "timeout_ms is from 1"),
            ("[{name: a, provider: exa, api_key: k}, {name: a, provider: brave, api_key: k}]", "`a` is named twice"),
        ] {
            let err = Config::from_yaml(&doc(tools), &|_| None).unwrap_err().to_string();
            assert!(err.contains(needle), "{tools}: {err}");
        }
    }

    #[test]
    fn mcp_servers_are_checked() {
        let doc = |servers: &str| {
            format!(
                "mcp_servers: {servers}\nauth: {{master_key: {KEY}}}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, api_key: k}}]\n"
            )
        };
        let good = "[{name: files, url: \"http://mcp.internal/mcp\", headers: {authorization: \"Bearer t\"}}, {name: local, command: npx, args: [server], env: {TOKEN: x}}]";
        let cfg = Config::from_yaml(&doc(good), &|_| None).unwrap();
        assert_eq!(cfg.mcp_servers.len(), 2);
        assert_eq!((cfg.mcp_servers[0].timeout_ms, cfg.mcp_servers[0].available_to_all), (30_000, false));
        // Its environment is shown hidden, as headers are.
        assert_eq!(cfg.shown["mcp_servers"][1]["env"]["TOKEN"], "(hidden)");
        for (servers, needle) in [
            ("[{name: a__b, url: \"http://h/mcp\"}]", "without `__`"),
            ("[{name: a}]", "either `url` or `command`"),
            ("[{name: a, url: \"http://h\", command: x}]", "either `url` or `command`"),
            ("[{name: a, url: \"ftp://h\"}]", "http or https"),
            ("[{name: a, url: \"http://h\", args: [x]}]", "are for a `command`"),
            ("[{name: a, command: x, headers: {a: b}}]", "are for a `url`"),
            ("[{name: a, url: \"http://h\", timeout_ms: 0}]", "timeout_ms is from 1 to 600000"),
            ("[{name: a, url: \"http://h\", allowed_tools: [\" \"]}]", "empty names match nothing"),
            ("[{name: a, url: \"http://h\", headers: {host: x}}]", "set by the gateway"),
            ("[{name: a, url: \"http://h\"}, {name: a, command: x}]", "`a` is named twice"),
        ] {
            let err = Config::from_yaml(&doc(servers), &|_| None).unwrap_err().to_string();
            assert!(err.contains(needle), "{servers}: {err}");
        }
    }

    #[test]
    fn prompts_are_read_inline_and_from_dotprompt_files() {
        let dir = std::env::temp_dir().join(format!("lv-prompts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("summarize.prompt");
        std::fs::write(
            &file,
            "---\nmodel: a\nconfig: {temperature: 0.1}\n---\n{{role \"system\"}}Be brief.\n{{role \"user\"}}{{text}}\n",
        )
        .unwrap();
        let doc = |prompts: &str| {
            format!(
                "prompts: {prompts}\nauth: {{master_key: {KEY}}}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, api_key: k}}]\n"
            )
        };
        let good = format!(
            "[{{name: support, messages: [{{role: system, content: \"Help with {{{{product}}}}\"}}], parameters: {{temperature: 0}}}}, {{name: summarize, file: \"{}\"}}]",
            file.display()
        );
        let cfg = Config::from_yaml(&doc(&good), &|_| None).unwrap();
        assert_eq!(cfg.prompts.len(), 2);
        assert_eq!(cfg.prompts[0].messages[0].content, "Help with {{product}}");
        assert_eq!(cfg.prompts[1].model.as_deref(), Some("a"));
        assert_eq!(cfg.prompts[1].messages.len(), 2);
        assert_eq!(cfg.prompts[1].parameters["temperature"], 0.1);
        for (prompts, needle) in [
            ("[{name: a, messages: []}]", "at least one message"),
            ("[{name: \"a b\", messages: [{role: user, content: x}]}]", "names are letters"),
            ("[{name: a, messages: [{role: tool, content: x}]}]", "`messages[0].role` is one of"),
            ("[{name: a, messages: [{role: user, content: \"{{#if}}\"}]}]", "is not a variable"),
            ("[{name: a, messages: [{role: user, content: x}], parameters: {model: b}}]", "cannot be set by a prompt"),
            ("[{name: a, file: /nonexistent/x.prompt}]", "cannot read"),
            ("[{name: a, file: x.prompt, model: b}]", "either `file` or"),
            (
                "[{name: a, messages: [{role: user, content: x}]}, {name: a, messages: [{role: user, content: y}]}]",
                "`a` is named twice",
            ),
        ] {
            let err = Config::from_yaml(&doc(prompts), &|_| None).unwrap_err().to_string();
            assert!(err.contains(needle), "{prompts}: {err}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plugins_are_checked() {
        let doc = |plugins: &str, extra: &str| {
            format!(
                "plugins: {plugins}\nauth: {{master_key: {KEY}, key_pepper: pepper-0123456789abcdefghijklmnopqrstuv}}\n{extra}model_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, api_key: k}}]\n"
            )
        };
        let db = "database: {url: \"postgres://x\"}\n";
        let good = "[{name: acme, url: \"https://p.example.com/hook\", hooks: [auth, route, pre_call, post_call, log], signing_secret: s-0123456789abcdefghijklmnopqrstuv}]";
        let cfg = Config::from_yaml(&doc(good, db), &|_| None).unwrap();
        let p = &cfg.plugins[0];
        assert_eq!((p.timeout_ms, p.cache_secs, p.on_error), (2000, 60, PluginOnError::Deny));
        assert_eq!(p.default_scopes, ["inference"]);
        assert!(!p.allow_admin && !p.include_bodies);
        let dest = p.log_destination();
        assert_eq!((dest.name.as_str(), dest.kind), ("plugin-acme", DestinationKind::Webhook));
        assert_eq!(dest.webhook.as_ref().unwrap().signing_secret, p.signing_secret);
        // Plain http is fine to this machine.
        let local = "[{name: l, url: \"http://127.0.0.1:9000/p\", hooks: [pre_call], on_error: allow}]";
        assert_eq!(Config::from_yaml(&doc(local, ""), &|_| None).unwrap().plugins[0].on_error, PluginOnError::Allow);

        let one = |fields: &str| format!("[{{name: p, url: \"https://p.example.com\", {fields}}}]");
        for (plugins, extra, needle) in [
            (one("hooks: [pre_call]").replace("name: p", "name: \"p q\""), "", "names are letters"),
            (one("hooks: [pre_call]").replace("https://p", "http://p"), "", "must use https"),
            (one("hooks: []"), "", "name at least one"),
            (one("hooks: [pre_call, pre_call]"), "", "each hook once"),
            (one("hooks: [pre_call], timeout_ms: 0"), "", "timeout_ms is from 1 to 60000"),
            (one("hooks: [pre_call], timeout_ms: 60001"), "", "timeout_ms is from 1 to 60000"),
            (one("hooks: [pre_call], signing_secret: short"), "", "at least 32 random characters"),
            (one("hooks: [pre_call], models: [\" \"]"), "", "empty names match nothing"),
            (one("hooks: [auth], models: [a]"), db, "before any model is known"),
            (one("hooks: [pre_call], headers: {x-llmvega-signature: x}"), "", "x-llmvega-signature"),
            (one("hooks: [pre_call], colour: red"), "", "unknown field `colour`"),
            (one("hooks: [dance]"), "", "unknown variant `dance`"),
            (
                "[{name: p, url: \"https://a.example.com\", hooks: [pre_call]}, {name: p, url: \"https://b.example.com\", hooks: [post_call]}]".into(),
                "",
                "`p` is named twice",
            ),
            (
                "[{name: a, url: \"https://a.example.com\", hooks: [auth]}, {name: b, url: \"https://b.example.com\", hooks: [auth]}]".into(),
                db,
                "only one may have the `auth` hook",
            ),
            (
                "[{name: a, url: \"https://a.example.com\", hooks: [route]}, {name: b, url: \"https://b.example.com\", hooks: [route]}]".into(),
                "",
                "only one may have the `route` hook",
            ),
            (one("hooks: [auth]"), "", "needs a database and auth.key_pepper"),
            (one("hooks: [log]"), "", "`log` needs a database"),
            (
                one("hooks: [log]"),
                "database: {url: \"postgres://x\"}\nexports: {destinations: [{name: plugin-p, kind: webhook, webhook: {url: \"https://w.example.com\"}}]}\n",
                "is named in exports too",
            ),
        ] {
            let err = Config::from_yaml(&doc(&plugins, extra), &|_| None).unwrap_err().to_string();
            assert!(err.contains(needle), "{plugins} {extra}: expected `{needle}` in {err}");
        }
    }

    #[test]
    fn secret_managers_and_their_references_are_checked() {
        let doc = |managers: &str, extra: &str| {
            format!(
                "secret_managers: {managers}\nauth: {{master_key: {KEY}, key_pepper: pepper-0123456789abcdefghijklmnopqrstuv{extra}}}\ndatabase: {{url: \"postgres://x\"}}\nmodel_groups:\n  - name: a\n    deployments: [{{provider: openai, model: m, api_key: \"${{secret:v:llm/key#k}}\", headers: {{x-t: \"t-${{secret:v:t}}\"}}}}]\n"
            )
        };
        let vault =
            "[{name: v, kind: hashicorp_vault, vault: {address: \"https://vault.example.com\", token: \"${env:VT}\"}}]";
        let good = doc(vault, "");
        let draft = Config::draft(&good, &env(&[("VT", "tok")])).unwrap();
        assert!(draft.references.is_empty(), "deployments' credentials stay references");
        let cfg = draft.finish(&|_| None).unwrap();
        assert_eq!(cfg.secret_managers[0].vault.as_ref().unwrap().token.as_deref(), Some("tok"));
        assert_eq!(cfg.secret_managers[0].refresh_secs, 300);
        assert_eq!(cfg.model_groups[0].deployments[0].api_key.as_deref(), Some("${secret:v:llm/key#k}"));
        let refreshed: Vec<String> = cfg.refreshed_secrets().iter().map(|r| r.text()).collect();
        assert_eq!(refreshed, ["${secret:v:llm/key#k}", "${secret:v:t}"]);

        // Anything else is read before use, each reference once.
        let with_master = good.replace(&format!("master_key: {KEY}"), "master_key: \"${secret:v:gw#m}\"");
        let draft = Config::draft(&with_master, &env(&[("VT", "tok")])).unwrap();
        assert_eq!(draft.references, [SecretRef::parse("secret:v:gw#m").unwrap()]);
        let cfg = draft.finish(&|r| (r.name == "gw").then(|| KEY.to_string())).unwrap();
        assert_eq!(cfg.auth.master_key.as_deref(), Some(KEY));

        for (managers, extra, needle) in [
            (
                "[{name: v, kind: aws_secrets_manager, vault: {address: \"https://v.example.com\", token: t}}]",
                "",
                "`vault` does not go with kind",
            ),
            ("[{name: v, kind: aws_secrets_manager}]", "", "needs a `aws` section"),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"https://v.example.com\"}}]",
                "",
                "exactly one of `token`",
            ),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"https://v.example.com\", token: t, approle: {role_id: r, secret_id: s}}}]",
                "",
                "exactly one of `token`",
            ),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"http://v.example.com\", token: t}}]",
                "",
                "must use https",
            ),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"https://v.example.com\", token: t, kv_version: 3}}]",
                "",
                "kv_version is 1 or 2",
            ),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"https://v.example.com\", token: t, mount: /secret}}]",
                "",
                "mounts are paths",
            ),
            (
                "[{name: v, kind: hashicorp_vault, refresh_secs: 5, vault: {address: \"https://v.example.com\", token: t}}]",
                "",
                "at least 10",
            ),
            (
                "[{name: v, kind: hashicorp_vault, timeout_ms: 0, vault: {address: \"https://v.example.com\", token: t}}]",
                "",
                "timeout_ms must be positive",
            ),
            (
                "[{name: \"v w\", kind: hashicorp_vault, vault: {address: \"https://v.example.com\", token: t}}]",
                "",
                "names are letters",
            ),
            (&format!("[{}, {}]", &vault[1..vault.len() - 1], &vault[1..vault.len() - 1]), "", "named twice"),
            (
                "[{name: v, kind: aws_secrets_manager, aws: {region: us-east-1, credentials: {aws_key: x}}}]",
                "",
                "unknown `aws_key`",
            ),
            ("[{name: v, kind: google_secret_manager, google: {project: \" \"}}]", "", "google.project is needed"),
            ("[{name: v, kind: azure_key_vault, azure: {vault_url: \"http://kv.example.com\"}}]", "", "must use https"),
            (
                "[{name: v, kind: hashicorp_vault, vault: {address: \"https://v.example.com\", token: \"${secret:v:t}\"}}]",
                "",
                "cannot come from a secret manager",
            ),
            (vault, ", key_rotation: {}", "needs a webhook_url, a secret_manager, or both"),
            (vault, ", key_rotation: {webhook_url: \"https://h.example.com\"}", "go together"),
            (
                vault,
                ", key_rotation: {secret_manager: {manager: nope, name: \"k/{key_id}\"}}",
                "no secret manager is named `nope`",
            ),
            (vault, ", key_storage: {manager: v, name: keys}", "must contain `{key_id}`"),
        ] {
            let err = match Config::draft(&doc(managers, extra), &env(&[("VT", "tok")])) {
                Ok(draft) => draft.finish(&|_| None).unwrap_err().to_string(),
                Err(e) => e.to_string(),
            };
            assert!(err.contains(needle), "{managers} {extra}: expected `{needle}` in {err}");
        }
        let err = Config::from_yaml(&doc("[]", ""), &env(&[])).unwrap_err().to_string();
        assert!(err.contains("names secret manager `v`, which is not configured"), "{err}");
        let err = Config::from_yaml(&with_master, &env(&[("VT", "tok")])).unwrap_err().to_string();
        assert!(err.contains("auth.master_key: ${secret:v:gw#m} has not been read"), "{err}");
    }

    #[test]
    fn auth_is_required_unless_explicitly_disabled() {
        let src = "model_groups:\n  - name: m\n    deployments:\n      - {provider: openai, model: x}\n";
        assert!(Config::from_yaml(src, &env(&[])).is_err());
        let open = format!("auth:\n  allow_unauthenticated: true\n{src}");
        assert!(Config::from_yaml(&open, &env(&[])).is_ok());
    }
}

/// The configuration file's JSON Schema, for editors and the configuration reference.
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(Config)
}

mod reference;
pub use reference::reference_markdown;
