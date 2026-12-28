//! Secret managers, and the `${secret:MANAGER:NAME[@VERSION][#FIELD]}` references that read them.
//!
//! - `MANAGER` is the `name` of an entry in `secret_managers`.
//! - `NAME` is the secret's name or path in that manager.
//! - `@VERSION` picks a version, where the manager has them (the latest otherwise).
//! - `#FIELD` takes one field of a secret holding a JSON object (Vault's always do).
//!
//! References are checked when the file is read and left in place ([`crate::Config::draft`]).
//! What reads them is the gateway's, since it needs the network. Most are read once before the
//! configuration is used. Those in a deployment's `api_key`, `credentials` and `headers` stay
//! references: the gateway reads them again every `refresh_secs`, so a provider key rotated in
//! the manager is picked up without a restart.

use std::collections::BTreeMap;

use crate::yaml::Value;
use serde::Deserialize;

/// One reference to a secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SecretRef {
    pub manager: String,
    pub name: String,
    pub version: Option<String>,
    pub field: Option<String>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl SecretRef {
    /// Parses what is between `${` and `}`: `secret:MANAGER:NAME[@VERSION][#FIELD]`.
    pub fn parse(expr: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "`${{{expr}}}`: expected `${{secret:MANAGER:NAME}}`, optionally followed by `@VERSION` and then `#FIELD`"
            )
        };
        let spec = expr.strip_prefix("secret:").ok_or_else(bad)?;
        let (manager, rest) = spec.split_once(':').ok_or_else(bad)?;
        let (rest, field) = match rest.split_once('#') {
            Some((rest, field)) => (rest, Some(field)),
            None => (rest, None),
        };
        let (name, version) = match rest.rsplit_once('@') {
            Some((name, version)) => (name, Some(version)),
            None => (rest, None),
        };
        let clean = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace());
        if !valid_name(manager) || !clean(name) || !version.is_none_or(clean) || !field.is_none_or(clean) {
            return Err(bad());
        }
        Ok(Self {
            manager: manager.to_string(),
            name: name.to_string(),
            version: version.map(String::from),
            field: field.map(String::from),
        })
    }

    /// The reference as written in a configuration.
    pub fn text(&self) -> String {
        let mut out = format!("${{secret:{}:{}", self.manager, self.name);
        if let Some(v) = &self.version {
            out.push('@');
            out.push_str(v);
        }
        if let Some(f) = &self.field {
            out.push('#');
            out.push_str(f);
        }
        out.push('}');
        out
    }

    /// The secret as the manager stores it, without the field: what one read fetches.
    pub fn whole(&self) -> Self {
        Self { field: None, ..self.clone() }
    }
}

impl std::fmt::Display for SecretRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())
    }
}

/// Every well-formed reference in `text`. Malformed ones were refused when the file was read.
pub fn references_in(text: &str) -> Vec<SecretRef> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${secret:") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { break };
        if let Ok(r) = SecretRef::parse(&after[..end]) {
            found.push(r);
        }
        rest = &after[end + 1..];
    }
    found
}

/// `text` with each reference replaced by its value. The error is the first reference without one.
pub fn expand(text: &str, value: &dyn Fn(&SecretRef) -> Option<String>) -> Result<String, SecretRef> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${secret:") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { break };
        out.push_str(&rest[..start]);
        match SecretRef::parse(&after[..end]) {
            Ok(r) => out.push_str(&value(&r).ok_or(r)?),
            Err(_) => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The value a field of a secret holds, when the secret is a JSON object. Strings are taken as
/// they are; numbers and booleans as their JSON text.
pub fn field_of(secret: &str, field: &str) -> Result<String, String> {
    let object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(secret)
        .map_err(|_| format!("the secret is not a JSON object, so has no field `{field}`"))?;
    match object.get(field) {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        Some(v @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_))) => Ok(v.to_string()),
        Some(_) => Err(format!("the secret's field `{field}` is not text")),
        None => Err(format!("the secret has no field `{field}`")),
    }
}

/// Whether the string at this YAML path is read again while running: a deployment's `api_key`, and
/// the values of its `credentials` and `headers`.
pub(crate) fn refreshed(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("model_groups[") else { return false };
    let Some((_, rest)) = rest.split_once("].deployments[") else { return false };
    let Some((_, field)) = rest.split_once("].") else { return false };
    field == "api_key" || field.starts_with("credentials.") || field.starts_with("headers.")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretManagerKind {
    /// HashiCorp Vault's key/value engine.
    HashicorpVault,
    /// AWS Secrets Manager.
    AwsSecretsManager,
    /// Google Secret Manager.
    GoogleSecretManager,
    /// Azure Key Vault.
    AzureKeyVault,
    /// Google Cloud KMS: a reference's name is a ciphertext, which the key decrypts.
    GoogleKms,
    /// AWS KMS: a reference's name is a ciphertext, which KMS decrypts.
    AwsKms,
    /// CyberArk Conjur (Secrets Manager, Self-Hosted or Cloud), signed in to with a host's API key.
    CyberarkConjur,
    /// A secret store of your own, behind a small HTTP API (see [`CustomSecretManagerConfig`]).
    Custom,
}

impl SecretManagerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HashicorpVault => "hashicorp_vault",
            Self::AwsSecretsManager => "aws_secrets_manager",
            Self::GoogleSecretManager => "google_secret_manager",
            Self::AzureKeyVault => "azure_key_vault",
            Self::GoogleKms => "google_kms",
            Self::AwsKms => "aws_kms",
            Self::CyberarkConjur => "cyberark_conjur",
            Self::Custom => "custom",
        }
    }

    /// A key management service, which decrypts what it is given rather than storing secrets.
    pub fn is_kms(self) -> bool {
        matches!(self, Self::GoogleKms | Self::AwsKms)
    }
}

fn default_refresh_secs() -> u64 {
    300
}

fn default_timeout_ms() -> u64 {
    10_000
}

/// One secret manager. Its own settings may use `${env:...}` but not `${secret:...}`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretManagerConfig {
    /// What references call it: letters, digits, `-` and `_`.
    pub name: String,
    /// Which manager it is; its settings are in the section named below.
    pub kind: SecretManagerKind,
    /// How often secrets in deployments' credentials are read again. 0 reads them only at start.
    #[serde(default = "default_refresh_secs")]
    pub refresh_secs: u64,
    /// Time allowed for each call to the manager, including signing in.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// For `kind: hashicorp_vault`.
    #[serde(default)]
    pub vault: Option<VaultConfig>,
    /// For `kind: aws_secrets_manager`.
    #[serde(default)]
    pub aws: Option<AwsSecretsManagerConfig>,
    /// For `kind: google_secret_manager`.
    #[serde(default)]
    pub google: Option<GoogleSecretManagerConfig>,
    /// For `kind: azure_key_vault`.
    #[serde(default)]
    pub azure: Option<AzureKeyVaultConfig>,
    /// For `kind: google_kms`.
    #[serde(default)]
    pub google_kms: Option<GoogleKmsConfig>,
    /// For `kind: aws_kms`.
    #[serde(default)]
    pub aws_kms: Option<AwsKmsConfig>,
    /// For `kind: cyberark_conjur`.
    #[serde(default)]
    pub conjur: Option<ConjurConfig>,
    /// For `kind: custom`.
    #[serde(default)]
    pub custom: Option<CustomSecretManagerConfig>,
}

/// Google Cloud KMS. `${secret:NAME:CIPHERTEXT}` is the base64 of what
/// `gcloud kms encrypt` wrote, decrypted with `key` when the configuration is read. Credentials as
/// for Google Secret Manager.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoogleKmsConfig {
    /// `projects/P/locations/L/keyRings/R/cryptoKeys/K`.
    pub key: String,
    /// Instead of `https://cloudkms.googleapis.com`.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Credentials, as a Vertex AI deployment takes them. Left out, those where the gateway runs.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
}

/// AWS KMS. `${secret:NAME:CIPHERTEXT}` is the base64 of a ciphertext blob, such as
/// `aws kms encrypt` prints. Credentials as for AWS Secrets Manager.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AwsKmsConfig {
    /// The key's region.
    pub region: String,
    /// The key that must have made each ciphertext; any key KMS allows otherwise.
    #[serde(default)]
    pub key_id: Option<String>,
    /// Instead of `https://kms.<region>.amazonaws.com`, such as a VPC endpoint.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
}

/// CyberArk Conjur. A reference's name is a variable id such as `prod/llm/openai`; `@VERSION` is a
/// version number.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConjurConfig {
    /// Such as `https://conjur.example.com` (for Conjur Cloud, `https://TENANT.secretsmgr.cyberark.cloud/api`).
    pub url: String,
    /// The Conjur account (`conjur` for Conjur Cloud).
    pub account: String,
    /// The host or user signing in, such as `host/llmvega`.
    pub login: String,
    /// Its API key.
    pub api_key: String,
}

/// A secret store of your own. The gateway calls:
///
/// - `GET {url}/secrets/{name}` (with `?version=V` for `@V`): `200` with `{"value": "..."}`, or
///   `404` when there is no such secret.
/// - `PUT {url}/secrets/{name}` with `{"value": "..."}` to store one, for key storage.
///
/// Each request carries `headers`, which is where its credentials go.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomSecretManagerConfig {
    /// The service's address.
    pub url: String,
    /// Sent with every request, such as an `authorization` header.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_vault_mount() -> String {
    "secret".into()
}

fn default_kv_version() -> u8 {
    2
}

/// HashiCorp Vault (or OpenBao), through a key/value secrets engine.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    /// Such as `https://vault.example.com:8200`.
    pub address: String,
    /// Vault Enterprise namespace, sent as `X-Vault-Namespace`.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Where the key/value engine is mounted.
    #[serde(default = "default_vault_mount")]
    pub mount: String,
    /// 1 or 2: the key/value engine's version. Version 2 keeps versions of each secret.
    #[serde(default = "default_kv_version")]
    pub kv_version: u8,
    /// Exactly one way to sign in: a token, AppRole or Kubernetes.
    #[serde(default)]
    pub token: Option<String>,
    /// Signs in with AppRole.
    #[serde(default)]
    pub approle: Option<VaultAppRole>,
    /// Signs in with the pod's Kubernetes service account.
    #[serde(default)]
    pub kubernetes: Option<VaultKubernetes>,
    /// PEM file of a certificate authority to trust for the Vault server, besides the usual ones.
    #[serde(default)]
    pub ca_file: Option<String>,
}

fn default_approle_mount() -> String {
    "approle".into()
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VaultAppRole {
    /// The role id.
    pub role_id: String,
    /// The secret id.
    pub secret_id: String,
    /// Where the AppRole method is mounted.
    #[serde(default = "default_approle_mount")]
    pub mount: String,
}

fn default_kubernetes_mount() -> String {
    "kubernetes".into()
}

fn default_kubernetes_jwt() -> String {
    "/var/run/secrets/kubernetes.io/serviceaccount/token".into()
}

/// Signs in with the pod's service account token.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VaultKubernetes {
    /// The Vault role to sign in as.
    pub role: String,
    /// The service account token.
    #[serde(default = "default_kubernetes_jwt")]
    pub jwt_file: String,
    /// Where the Kubernetes method is mounted.
    #[serde(default = "default_kubernetes_mount")]
    pub mount: String,
}

/// AWS Secrets Manager. Credentials are found as for a Bedrock deployment: these `credentials`,
/// then the `AWS_*` variables, a shared profile, a web identity or the instance's role.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AwsSecretsManagerConfig {
    /// The secrets' region.
    pub region: String,
    /// Instead of `https://secretsmanager.<region>.amazonaws.com`, such as a VPC endpoint.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Credentials, as a Bedrock deployment takes them. Left out, those where the gateway runs.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
}

/// Google Secret Manager. Credentials are found as for a Vertex AI deployment, with
/// `google_credentials` in place of `vertex_credentials`.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoogleSecretManagerConfig {
    /// The project holding the secrets.
    pub project: String,
    /// Instead of `https://secretmanager.googleapis.com`, such as a regional endpoint.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Credentials, as a Vertex AI deployment takes them. Left out, those where the gateway runs.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
}

/// Azure Key Vault. Signs in with a client secret when one is given (`credentials` or the `AZURE_*`
/// variables), and otherwise with the machine's managed identity.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AzureKeyVaultConfig {
    /// Such as `https://my-vault.vault.azure.net`.
    pub vault_url: String,
    /// `azure_tenant_id`, `azure_client_id` and `azure_client_secret`. Left out, the `AZURE_*` variables or
    /// the machine's managed identity.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
}

const AWS_CREDENTIALS: &[&str] = &[
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_profile_name",
    "aws_shared_credentials_file",
    "aws_role_name",
    "aws_session_name",
    "aws_web_identity_token_file",
    "aws_sts_endpoint",
    "aws_imds_endpoint",
    "aws_container_credentials_uri",
    "aws_container_authorization_token",
];

const GOOGLE_CREDENTIALS: &[&str] = &["google_credentials", "access_token", "gcp_metadata_host"];

const AZURE_CREDENTIALS: &[&str] = &[
    "azure_tenant_id",
    "azure_client_id",
    "azure_client_secret",
    "azure_authority_host",
    "azure_managed_identity_client_id",
    "azure_imds_endpoint",
];

fn unknown_credentials(at: &str, given: &BTreeMap<String, String>, known: &[&str], errs: &mut Vec<String>) {
    for name in given.keys().filter(|k| !known.contains(&k.as_str())) {
        errs.push(format!("{at}.credentials: unknown `{name}` (known: {})", known.join(", ")));
    }
}

impl SecretManagerConfig {
    pub(crate) fn problems(&self, errs: &mut Vec<String>) {
        let at = format!("secret_managers.{}", self.name);
        if !valid_name(&self.name) {
            errs.push(format!("{at}: names are letters, digits, `-` and `_`"));
        }
        if self.timeout_ms == 0 {
            errs.push(format!("{at}.timeout_ms must be positive"));
        }
        if self.refresh_secs != 0 && self.refresh_secs < 10 {
            errs.push(format!("{at}.refresh_secs must be at least 10, or 0 to read secrets only at start"));
        }
        let given = [
            ("vault", self.vault.is_some(), SecretManagerKind::HashicorpVault),
            ("aws", self.aws.is_some(), SecretManagerKind::AwsSecretsManager),
            ("google", self.google.is_some(), SecretManagerKind::GoogleSecretManager),
            ("azure", self.azure.is_some(), SecretManagerKind::AzureKeyVault),
            ("google_kms", self.google_kms.is_some(), SecretManagerKind::GoogleKms),
            ("aws_kms", self.aws_kms.is_some(), SecretManagerKind::AwsKms),
            ("conjur", self.conjur.is_some(), SecretManagerKind::CyberarkConjur),
            ("custom", self.custom.is_some(), SecretManagerKind::Custom),
        ];
        for (section, present, kind) in given {
            if present && kind != self.kind {
                errs.push(format!("{at}: `{section}` does not go with kind `{}`", self.kind.as_str()));
            }
            if !present && kind == self.kind {
                errs.push(format!("{at}: kind `{}` needs a `{section}` section", self.kind.as_str()));
            }
        }
        if let Some(v) = &self.vault {
            if !crate::is_secure_url(&v.address) {
                errs.push(format!("{at}.vault.address must use https (plain http only to this machine)"));
            }
            if !matches!(v.kv_version, 1 | 2) {
                errs.push(format!("{at}.vault.kv_version is 1 or 2"));
            }
            let ways = [v.token.is_some(), v.approle.is_some(), v.kubernetes.is_some()];
            if ways.iter().filter(|w| **w).count() != 1 {
                errs.push(format!("{at}.vault needs exactly one of `token`, `approle` and `kubernetes`"));
            }
            let segment = |s: &str| !s.is_empty() && !s.starts_with('/') && !s.ends_with('/') && !s.contains("..");
            let mounts =
                [Some(&v.mount), v.approle.as_ref().map(|a| &a.mount), v.kubernetes.as_ref().map(|k| &k.mount)];
            if mounts.into_iter().flatten().any(|m| !segment(m)) {
                errs.push(format!("{at}.vault: mounts are paths without a leading or trailing `/`"));
            }
        }
        if let Some(a) = &self.aws {
            if a.region.trim().is_empty() {
                errs.push(format!("{at}.aws.region is needed"));
            }
            if a.endpoint.as_deref().is_some_and(|e| !crate::is_secure_url(e)) {
                errs.push(format!("{at}.aws.endpoint must use https (plain http only to this machine)"));
            }
            unknown_credentials(&format!("{at}.aws"), &a.credentials, AWS_CREDENTIALS, errs);
        }
        if let Some(g) = &self.google {
            if g.project.trim().is_empty() {
                errs.push(format!("{at}.google.project is needed"));
            }
            if g.endpoint.as_deref().is_some_and(|e| !crate::is_secure_url(e)) {
                errs.push(format!("{at}.google.endpoint must use https (plain http only to this machine)"));
            }
            unknown_credentials(&format!("{at}.google"), &g.credentials, GOOGLE_CREDENTIALS, errs);
        }
        if let Some(z) = &self.azure {
            if !crate::is_secure_url(&z.vault_url) {
                errs.push(format!("{at}.azure.vault_url must use https (plain http only to this machine)"));
            }
            unknown_credentials(&format!("{at}.azure"), &z.credentials, AZURE_CREDENTIALS, errs);
        }
        if let Some(k) = &self.google_kms {
            let parts: Vec<&str> = k.key.split('/').collect();
            let shaped = parts.len() == 8
                && [(0, "projects"), (2, "locations"), (4, "keyRings"), (6, "cryptoKeys")]
                    .iter()
                    .all(|(i, word)| parts[*i] == *word && !parts[i + 1].is_empty());
            if !shaped {
                errs.push(format!("{at}.google_kms.key is `projects/P/locations/L/keyRings/R/cryptoKeys/K`"));
            }
            if k.endpoint.as_deref().is_some_and(|e| !crate::is_secure_url(e)) {
                errs.push(format!("{at}.google_kms.endpoint must use https (plain http only to this machine)"));
            }
            unknown_credentials(&format!("{at}.google_kms"), &k.credentials, GOOGLE_CREDENTIALS, errs);
        }
        if let Some(k) = &self.aws_kms {
            if k.region.trim().is_empty() {
                errs.push(format!("{at}.aws_kms.region is needed"));
            }
            if k.endpoint.as_deref().is_some_and(|e| !crate::is_secure_url(e)) {
                errs.push(format!("{at}.aws_kms.endpoint must use https (plain http only to this machine)"));
            }
            unknown_credentials(&format!("{at}.aws_kms"), &k.credentials, AWS_CREDENTIALS, errs);
        }
        if let Some(c) = &self.conjur {
            if !crate::is_secure_url(&c.url) {
                errs.push(format!("{at}.conjur.url must use https (plain http only to this machine)"));
            }
            if [&c.account, &c.login, &c.api_key].iter().any(|v| v.trim().is_empty()) {
                errs.push(format!("{at}.conjur needs `account`, `login` and `api_key`"));
            }
        }
        if let Some(c) = &self.custom {
            if !crate::is_secure_url(&c.url) {
                errs.push(format!("{at}.custom.url must use https (plain http only to this machine)"));
            }
            for name in c.headers.keys() {
                if name.is_empty() || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
                    errs.push(format!("{at}.custom.headers: `{name}` is not a header name"));
                }
            }
        }
    }
}

/// Where a key's secret is written in a secret manager.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretDestination {
    /// The `name` of an entry in `secret_managers`.
    pub manager: String,
    /// The secret's name. `{key_id}` is replaced with the key's id, and must appear, so that each
    /// key has its own secret.
    pub name: String,
}

impl SecretDestination {
    pub fn name_for(&self, key_id: &str) -> String {
        self.name.replace("{key_id}", key_id)
    }

    pub(crate) fn problems(&self, at: &str, managers: &[SecretManagerConfig], errs: &mut Vec<String>) {
        match managers.iter().find(|m| m.name == self.manager) {
            None => errs.push(format!("{at}.manager: no secret manager is named `{}`", self.manager)),
            Some(m) if m.kind.is_kms() => errs.push(format!(
                "{at}.manager: `{}` is a key management service, which decrypts values but stores none",
                self.manager
            )),
            Some(_) => {}
        }
        if !self.name.contains("{key_id}") {
            errs.push(format!("{at}.name must contain `{{key_id}}`, so that each key has its own secret"));
        }
    }
}

/// Strings in the subtree at `path`, with their paths.
pub(crate) fn strings<'a>(v: &'a Value, path: &str, out: &mut Vec<(String, &'a str)>) {
    match v {
        Value::String(s) => out.push((path.to_string(), s)),
        Value::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                strings(item, &format!("{path}[{i}]"), out);
            }
        }
        Value::Mapping(map) => {
            for (k, item) in map {
                let key = k.clone();
                strings(item, &if path.is_empty() { key } else { format!("{path}.{key}") }, out);
            }
        }
        _ => {}
    }
}

/// Replaces references in every string not read again while running. The error names the path.
pub(crate) fn substitute(
    v: &mut Value,
    path: &str,
    value: &dyn Fn(&SecretRef) -> Option<String>,
) -> Result<(), String> {
    match v {
        Value::String(s) if s.contains("${secret:") && !refreshed(path) => {
            *s = expand(s, value).map_err(|r| format!("{path}: {r} has not been read"))?;
        }
        Value::Sequence(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                substitute(item, &format!("{path}[{i}]"), value)?;
            }
        }
        Value::Mapping(map) => {
            for (k, item) in map.iter_mut() {
                let key = k.clone();
                substitute(item, &if path.is_empty() { key } else { format!("{path}.{key}") }, value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_parsed_strictly() {
        let r = SecretRef::parse("secret:vault:llm/openai@3#key").unwrap();
        assert_eq!(
            (r.manager.as_str(), r.name.as_str(), r.version.as_deref(), r.field.as_deref()),
            ("vault", "llm/openai", Some("3"), Some("key"))
        );
        assert_eq!(r.text(), "${secret:vault:llm/openai@3#key}");
        assert_eq!(r.whole().text(), "${secret:vault:llm/openai@3}");
        let plain = SecretRef::parse("secret:aws:prod/openai").unwrap();
        assert_eq!((plain.version, plain.field), (None, None));
        for bad in [
            "secret:vault",
            "secret::name",
            "secret:va ult:name",
            "secret:vault:",
            "secret:vault:a b",
            "secret:vault:name@",
            "secret:vault:name#",
            "env:X",
        ] {
            assert!(SecretRef::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn references_expand_where_they_are_and_nowhere_else() {
        let text = "Bearer ${secret:v:a#k} and ${secret:v:b}";
        assert_eq!(references_in(text).len(), 2);
        let value = |r: &SecretRef| Some(format!("<{}>", r.name));
        assert_eq!(expand(text, &value).unwrap(), "Bearer <a> and <b>");
        let missing = expand(text, &|r: &SecretRef| (r.name == "a").then(|| "x".into())).unwrap_err();
        assert_eq!(missing.name, "b");
        assert_eq!(expand("no references", &value).unwrap(), "no references");
    }

    #[test]
    fn fields_come_from_json_objects() {
        assert_eq!(field_of(r#"{"key":"sk-1","n":3,"on":true}"#, "key").unwrap(), "sk-1");
        assert_eq!(field_of(r#"{"n":3}"#, "n").unwrap(), "3");
        assert!(field_of(r#"{"o":{}}"#, "o").unwrap_err().contains("not text"));
        assert!(field_of(r#"{"a":"b"}"#, "c").unwrap_err().contains("no field"));
        assert!(field_of("sk-plain", "key").unwrap_err().contains("not a JSON object"));
    }

    #[test]
    fn only_deployment_credentials_are_read_again() {
        for path in [
            "model_groups[0].deployments[2].api_key",
            "model_groups[10].deployments[0].credentials.aws_secret_access_key",
            "model_groups[1].deployments[1].headers.x-api-key",
        ] {
            assert!(refreshed(path), "{path}");
        }
        for path in [
            "auth.master_key",
            "model_groups[0].deployments[0].api_base",
            "model_groups[0].name",
            "pass_through.routes[0].headers.authorization",
        ] {
            assert!(!refreshed(path), "{path}");
        }
    }
}
