//! Secret managers: HashiCorp Vault, AWS Secrets Manager, Google Secret Manager, Azure Key Vault,
//! CyberArk Conjur and a store of your own over HTTP; and Google Cloud KMS and AWS KMS, which
//! decrypt values written in the configuration.
//!
//! [`Managers`] reads the `${secret:MANAGER:NAME[@VERSION][#FIELD]}` references of a configuration
//! (see `lv_config::secret_managers`) and writes keys' secrets for key rotation and key storage.
//!
//! - Every reference is read before the gateway starts ([`Managers::read_all`]), so a missing
//!   secret or a manager that refuses access stops it at once, saying which.
//! - References left in deployments' credentials are read again while running, through
//!   [`lv_providers::SecretLookup`]. A value older than the manager's `refresh_secs` is still used
//!   while a fresh one is read in the background, so no call waits on the manager. If that read
//!   fails, the value in hand stays in use and the read is tried again later.
//! - Secret values never appear in errors or logs.

mod aws;
mod azure;
pub mod config_file;
mod conjur;
mod custom;
mod google;
mod kms;
mod rds;
mod vault;

pub use rds::{RdsIam, auth_token as rds_auth_token};

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use lv_config::{SecretManagerConfig, SecretManagerKind, SecretRef, secret_managers};
use lv_providers::{Secret, SecretLookup, Target};
use lv_types::{ErrorKind, LvError};

/// How long a refresh that failed waits before it is tried again, unless `refresh_secs` is sooner.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

/// One manager's way of reading and writing.
enum Backend {
    Vault(vault::Vault),
    Aws(aws::Aws),
    Google(google::Google),
    Azure(azure::Azure),
    GoogleKms(kms::GoogleKms),
    AwsKms(kms::AwsKms),
    Conjur(conjur::Conjur),
    Custom(custom::Custom),
}

struct Manager {
    kind: SecretManagerKind,
    refresh: Option<Duration>,
    http: reqwest::Client,
    backend: Backend,
}

impl Manager {
    fn new(config: &SecretManagerConfig) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.timeout_ms))
            .connect_timeout(Duration::from_millis(config.timeout_ms.min(10_000)))
            // A token sent to the manager must not follow a redirect somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("llmvega/", env!("CARGO_PKG_VERSION")));
        let missing = |section: &str| format!("kind `{}` needs a `{section}` section", config.kind.as_str());
        let backend = match config.kind {
            SecretManagerKind::HashicorpVault => {
                let v = config.vault.clone().ok_or_else(|| missing("vault"))?;
                if let Some(file) = &v.ca_file {
                    let pem = std::fs::read(file).map_err(|e| format!("cannot read vault.ca_file {file}: {e}"))?;
                    let cert = reqwest::Certificate::from_pem(&pem)
                        .map_err(|e| format!("vault.ca_file {file} is not a PEM certificate: {e}"))?;
                    builder = builder.add_root_certificate(cert);
                }
                Backend::Vault(vault::Vault::new(v))
            }
            SecretManagerKind::AwsSecretsManager => {
                Backend::Aws(aws::Aws::new(config.aws.clone().ok_or_else(|| missing("aws"))?))
            }
            SecretManagerKind::GoogleSecretManager => {
                Backend::Google(google::Google::new(config.google.clone().ok_or_else(|| missing("google"))?))
            }
            SecretManagerKind::AzureKeyVault => {
                Backend::Azure(azure::Azure::new(config.azure.clone().ok_or_else(|| missing("azure"))?))
            }
            SecretManagerKind::GoogleKms => {
                Backend::GoogleKms(kms::GoogleKms::new(config.google_kms.clone().ok_or_else(|| missing("google_kms"))?))
            }
            SecretManagerKind::AwsKms => {
                Backend::AwsKms(kms::AwsKms::new(config.aws_kms.clone().ok_or_else(|| missing("aws_kms"))?))
            }
            SecretManagerKind::CyberarkConjur => {
                Backend::Conjur(conjur::Conjur::new(config.conjur.clone().ok_or_else(|| missing("conjur"))?))
            }
            SecretManagerKind::Custom => {
                Backend::Custom(custom::Custom::new(config.custom.clone().ok_or_else(|| missing("custom"))?))
            }
        };
        let http = builder.build().map_err(|e| format!("cannot build an HTTP client: {e}"))?;
        let refresh = (config.refresh_secs > 0).then(|| Duration::from_secs(config.refresh_secs));
        Ok(Self { kind: config.kind, refresh, http, backend })
    }

    /// The secret as stored, without picking a field.
    async fn read(&self, name: &str, version: Option<&str>) -> Result<String, String> {
        match &self.backend {
            Backend::Vault(b) => b.read(&self.http, name, version).await,
            Backend::Aws(b) => b.read(&self.http, name, version).await,
            Backend::Google(b) => b.read(&self.http, name, version).await,
            Backend::Azure(b) => b.read(&self.http, name, version).await,
            Backend::GoogleKms(b) => b.read(&self.http, name, version).await,
            Backend::AwsKms(b) => b.read(&self.http, name, version).await,
            Backend::Conjur(b) => b.read(&self.http, name, version).await,
            Backend::Custom(b) => b.read(&self.http, name, version).await,
        }
    }

    async fn write(&self, name: &str, value: &str) -> Result<(), String> {
        match &self.backend {
            Backend::Vault(b) => b.write(&self.http, name, value).await,
            Backend::Aws(b) => b.write(&self.http, name, value).await,
            Backend::Google(b) => b.write(&self.http, name, value).await,
            Backend::Azure(b) => b.write(&self.http, name, value).await,
            Backend::GoogleKms(_) | Backend::AwsKms(_) => Err(kms::stores_nothing()),
            Backend::Conjur(b) => b.write(&self.http, name, value).await,
            Backend::Custom(b) => b.write(&self.http, name, value).await,
        }
    }
}

/// Names are paths within the manager: they may not climb out of where the manager reads, or
/// carry anything a URL would read as other than a path.
fn check_name(name: &str) -> Result<(), String> {
    let bad = name.starts_with('/')
        || name.ends_with('/')
        || name.split('/').any(|s| s.is_empty() || s == "." || s == "..")
        || name.chars().any(|c| c.is_control() || matches!(c, '?' | '#' | '\\' | '%'));
    if bad { Err("is not a usable secret name".into()) } else { Ok(()) }
}

/// The value a reference stands for, from the secret as stored. A Vault secret is a set of fields:
/// without `#FIELD`, one with a single field gives that field.
fn pick(kind: SecretManagerKind, stored: &str, r: &SecretRef) -> Result<String, String> {
    if let Some(field) = &r.field {
        return secret_managers::field_of(stored, field);
    }
    if kind != SecretManagerKind::HashicorpVault {
        return Ok(stored.to_string());
    }
    let fields: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(stored).map_err(|_| "Vault returned something other than a set of fields".to_string())?;
    match fields.len() {
        1 => {
            let (only, _) = fields.iter().next().expect("one field");
            secret_managers::field_of(stored, only)
        }
        n => Err(format!("this Vault secret has {n} fields: name one with `#FIELD`")),
    }
}

struct Cached {
    stored: String,
    /// When it should be read again; never, for a manager that reads only at start.
    due: Option<Instant>,
    refreshing: bool,
}

struct Inner {
    managers: HashMap<String, Manager>,
    /// By the secret as stored (without a field), so fields of one secret share a read.
    cache: Mutex<HashMap<SecretRef, Cached>>,
}

/// Every configured secret manager. Cheap to clone.
#[derive(Clone)]
pub struct Managers(Arc<Inner>);

impl std::fmt::Debug for Managers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Managers").field("names", &self.0.managers.keys().collect::<Vec<_>>()).finish()
    }
}

fn unavailable(r: &SecretRef, why: &str) -> LvError {
    LvError::new(ErrorKind::ServiceUnavailable, format!("cannot read {r} from its secret manager: {why}"))
}

impl Managers {
    pub fn new(configs: &[SecretManagerConfig]) -> Result<Self, String> {
        let mut managers = HashMap::new();
        for config in configs {
            let manager = Manager::new(config).map_err(|e| format!("secret_managers.{}: {e}", config.name))?;
            managers.insert(config.name.clone(), manager);
        }
        Ok(Self(Arc::new(Inner { managers, cache: Mutex::default() })))
    }

    pub fn is_empty(&self) -> bool {
        self.0.managers.is_empty()
    }

    fn manager(&self, name: &str) -> Result<&Manager, String> {
        self.0.managers.get(name).ok_or_else(|| format!("no secret manager is named `{name}`"))
    }

    /// Reads a secret from its manager now, keeping it for later lookups.
    async fn fetch(&self, whole: &SecretRef) -> Result<String, String> {
        let manager = self.manager(&whole.manager)?;
        // A KMS reference names a ciphertext, which is not a path.
        if !manager.kind.is_kms() {
            check_name(&whole.name)?;
        }
        let stored = manager.read(&whole.name, whole.version.as_deref()).await?;
        let due = manager.refresh.map(|every| Instant::now() + every);
        let mut cache = self.0.cache.lock().unwrap();
        if let Some(old) = cache.get(whole)
            && old.stored != stored
        {
            tracing::info!(secret = %whole, "a secret has a new value in its secret manager");
        }
        cache.insert(whole.clone(), Cached { stored: stored.clone(), due, refreshing: false });
        Ok(stored)
    }

    /// Reads again in the background. Until it is done the value in hand is used, and if it fails
    /// that value goes on being used.
    fn refresh_later(&self, whole: SecretRef) {
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(e) = this.fetch(&whole).await {
                tracing::warn!(secret = %whole, error = %e, "cannot read a secret again; the value in hand stays in use");
                let retry =
                    this.manager(&whole.manager).ok().and_then(|m| m.refresh).map(|r| r.min(RETRY_AFTER_FAILURE));
                if let Some(entry) = this.0.cache.lock().unwrap().get_mut(&whole) {
                    entry.refreshing = false;
                    entry.due = retry.map(|r| Instant::now() + r);
                }
            }
        });
    }

    /// The value a reference stands for: what is in hand, else read now.
    pub async fn value(&self, r: &SecretRef) -> Result<String, LvError> {
        let whole = r.whole();
        let kind = self.manager(&r.manager).map_err(|e| unavailable(r, &e))?.kind;
        let in_hand = {
            let mut cache = self.0.cache.lock().unwrap();
            cache.get_mut(&whole).map(|entry| {
                let stale = entry.due.is_some_and(|due| due <= Instant::now());
                let start = stale && !entry.refreshing;
                if start {
                    entry.refreshing = true;
                }
                (entry.stored.clone(), start)
            })
        };
        let stored = match in_hand {
            Some((stored, refresh)) => {
                if refresh {
                    self.refresh_later(whole);
                }
                stored
            }
            None => self.fetch(&whole).await.map_err(|e| unavailable(r, &e))?,
        };
        pick(kind, &stored, r).map_err(|e| unavailable(r, &e))
    }

    /// Reads every reference now, each secret once. The error lists every one that could not be
    /// read, and why.
    pub async fn read_all(&self, references: &[SecretRef]) -> Result<BTreeMap<SecretRef, String>, String> {
        let mut tasks = tokio::task::JoinSet::new();
        let mut wholes: Vec<SecretRef> = references.iter().map(SecretRef::whole).collect();
        wholes.sort();
        wholes.dedup();
        for whole in wholes {
            let this = self.clone();
            tasks.spawn(async move {
                let result = this.fetch(&whole).await;
                (whole, result)
            });
        }
        let mut failures = Vec::new();
        while let Some(done) = tasks.join_next().await {
            match done {
                Ok((_, Ok(_))) => {}
                Ok((whole, Err(e))) => failures.push(format!("{whole}: {e}")),
                Err(e) => failures.push(format!("a secret read stopped: {e}")),
            }
        }
        let mut values = BTreeMap::new();
        for r in references {
            match self.value(r).await {
                Ok(v) => {
                    values.insert(r.clone(), v);
                }
                // Already reported, unless only picking the field failed.
                Err(e) if !failures.iter().any(|f| f.starts_with(&r.whole().text())) => failures.push(e.message),
                Err(_) => {}
            }
        }
        failures.sort();
        failures.dedup();
        if failures.is_empty() { Ok(values) } else { Err(failures.join("; ")) }
    }

    /// Writes `value` as the secret `name` in the manager named `manager`, creating the secret if it
    /// is not there yet. A new version where the manager keeps versions.
    pub async fn write(&self, manager: &str, name: &str, value: &str) -> Result<(), String> {
        check_name(name).map_err(|e| format!("`{name}` {e}"))?;
        self.manager(manager)?
            .write(name, value)
            .await
            .map_err(|e| format!("secret manager `{manager}`: cannot write `{name}`: {e}"))
    }
}

impl SecretLookup for Managers {
    fn expand<'a>(&'a self, text: &'a str) -> Pin<Box<dyn Future<Output = Result<String, LvError>> + Send + 'a>> {
        Box::pin(async move {
            let mut values = HashMap::new();
            for r in secret_managers::references_in(text) {
                let value = self.value(&r).await?;
                values.insert(r, value);
            }
            secret_managers::expand(text, &|r| values.get(r).cloned())
                .map_err(|r| LvError::new(ErrorKind::ServiceUnavailable, format!("{r} has not been read")))
        })
    }
}

/// A target holding only credentials, for the credential sources of `lv_providers::auth`.
fn credential_target(provider: &str, region: Option<String>, credentials: &BTreeMap<String, String>) -> Target {
    Target {
        provider: provider.to_string(),
        region,
        credentials: credentials.iter().map(|(k, v)| (k.clone(), Secret::new(v.clone()))).collect(),
        ..Default::default()
    }
}

/// Response text for an error message: short, on one line.
fn excerpt(body: &str) -> String {
    let one_line: String = body.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let trimmed = one_line.trim();
    match trimmed.char_indices().nth(300) {
        Some((at, _)) => format!("{}...", &trimmed[..at]),
        None => trimmed.to_string(),
    }
}

fn transport(e: reqwest::Error) -> String {
    let e = e.without_url();
    if e.is_timeout() { "the secret manager did not answer in time".into() } else { format!("cannot reach it: {e}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_inside_the_manager() {
        for good in ["openai", "llm/openai", "prod/llm/openai-key", "a.b_c-d"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in [
            "/abs",
            "trailing/",
            "a//b",
            "../sys/policy",
            "a/../../b",
            "a/./b",
            "q?x=1",
            "f#x",
            "back\\slash",
            "pct%2e",
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_vault_secret_with_one_field_needs_no_field_named() {
        let r = SecretRef::parse("secret:v:a").unwrap();
        assert_eq!(pick(SecretManagerKind::HashicorpVault, r#"{"key":"sk-1"}"#, &r).unwrap(), "sk-1");
        let two = r#"{"key":"sk-1","org":"o"}"#;
        assert!(pick(SecretManagerKind::HashicorpVault, two, &r).unwrap_err().contains("2 fields"));
        let field = SecretRef::parse("secret:v:a#org").unwrap();
        assert_eq!(pick(SecretManagerKind::HashicorpVault, two, &field).unwrap(), "o");
        assert_eq!(pick(SecretManagerKind::AwsSecretsManager, two, &r).unwrap(), two);
        assert_eq!(pick(SecretManagerKind::AzureKeyVault, "plain", &r).unwrap(), "plain");
    }

    #[test]
    fn excerpts_are_short_and_on_one_line() {
        assert_eq!(excerpt(" a\nb "), "a b");
        assert_eq!(excerpt(&"x".repeat(400)).len(), 303);
    }
}
