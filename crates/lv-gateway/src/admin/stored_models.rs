//! Models and named credentials added at run time.
//!
//! They join the config file's models on every instance at once. Adding them takes `models:write`
//! across the whole instance. Even so, what they hold is limited as for teams' own models: a
//! provider that needs credentials must be given them outright, as plain values, because an
//! adapter left without any falls back on the gateway's own environment, files or cloud role. So
//! nothing here can name a file, a profile or a role for the gateway to read or assume, and an
//! address never reaches the cloud metadata service.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use lv_store::{
    Credential, CredentialPatch, ModelSecrets, NewCredential, NewStoredModel, StoredModel, StoredModelPatch,
};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use super::{ApiResult, PageQuery, Principal, Problem, Res, created_tagged, no_content, ok, paged, tagged};
use crate::{
    AppState,
    runtime::{self, TeamSecrets, credential_context, mode_of, stored_model_context, stored_model_id},
};

type St = State<Arc<AppState>>;

/// Credential values that are secrets.
const SECRET_CREDENTIALS: [&str; 6] = [
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "access_token",
    "azure_client_secret",
    // Only inline service-account JSON; a path would have the gateway read its own files.
    "vertex_credentials",
];
/// Credential values that end up in URLs, so are limited to characters that cannot redirect one.
const PLAIN_CREDENTIALS: [&str; 4] = ["vertex_project", "account_id", "azure_tenant_id", "azure_client_id"];

fn url_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !value.contains("..")
}

/// Tells a field set to `null` (`Some(None)`) from one left out (`None`).
fn double_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn no_pepper() -> Problem {
    Problem::invalid("`auth.key_pepper` is not configured")
}

/// Checks credential values, and answers whether they are enough on their own for `provider`
/// (`None` when no provider is known yet, as for a credential not meant for one).
fn check_secret_values(api_key: Option<&str>, credentials: &BTreeMap<String, String>) -> Result<(), Problem> {
    if api_key.is_some_and(str::is_empty) {
        return Err(Problem::invalid("`api_key` is empty"));
    }
    for (name, value) in credentials {
        let secret = SECRET_CREDENTIALS.contains(&name.as_str());
        let plain = PLAIN_CREDENTIALS.contains(&name.as_str());
        if !(secret || plain) {
            return Err(Problem::invalid(format!(
                "credential `{name}` is not accepted here: give values, not names of files, profiles or roles (accepted: {}, {})",
                SECRET_CREDENTIALS.join(", "),
                PLAIN_CREDENTIALS.join(", ")
            )));
        }
        if value.is_empty() || (plain && !url_safe(value)) {
            return Err(Problem::invalid(format!("credential `{name}` has an invalid value")));
        }
        if name == "vertex_credentials" {
            check_service_account(value)?;
        }
    }
    Ok(())
}

/// Inline service-account JSON whose token address, if it names one, is Google's or at least https.
fn check_service_account(value: &str) -> Result<(), Problem> {
    let json: serde_json::Value = serde_json::from_str(value).map_err(|_| {
        Problem::invalid("`vertex_credentials` must be the service account's JSON itself, not a path to it")
    })?;
    if !json.is_object() {
        return Err(Problem::invalid("`vertex_credentials` must be a JSON object"));
    }
    if let Some(uri) = json.get("token_uri")
        && !uri.as_str().is_some_and(|u| u.starts_with("https://") && lv_http::outbound::safe_url(u))
    {
        return Err(Problem::invalid("`vertex_credentials.token_uri` must be an https address"));
    }
    Ok(())
}

/// Whether credentials are enough for `provider` without anything of the gateway's own.
fn stated_for(provider: &str, has_api_key: bool, names: &[String]) -> bool {
    let has = |n: &str| names.iter().any(|x| x == n);
    match provider {
        "bedrock" => has_api_key || (has("aws_access_key_id") && has("aws_secret_access_key")),
        // An API key means nothing to SageMaker or Polly; they sign with a key pair.
        "sagemaker" | "aws_polly" => has("aws_access_key_id") && has("aws_secret_access_key"),
        // Their sign-in (a service key, a signing key) is not among the values accepted here, so
        // they would only ever use the gateway's own: deployments of theirs belong in the config file.
        "sap" | "oci" => false,
        "vertex_ai" => has("access_token") || has("vertex_credentials"),
        "azure" | "azure_ai" => {
            has_api_key
                || has("access_token")
                || (has("azure_tenant_id") && has("azure_client_id") && has("azure_client_secret"))
        }
        _ => has_api_key,
    }
}

fn not_stated(provider: &str) -> Problem {
    Problem::invalid(format!(
        "provider `{provider}` needs credentials, given outright so the gateway never falls back on its own: \
         bedrock takes `api_key` or `aws_access_key_id` and `aws_secret_access_key`; vertex_ai takes `vertex_credentials` \
         (the service account's JSON) or `access_token`; azure takes `api_key`, `access_token`, or `azure_tenant_id`, \
         `azure_client_id` and `azure_client_secret`; sagemaker and aws_polly take `aws_access_key_id` and `aws_secret_access_key`; \
         sap and oci deployments go in the config file; others take `api_key`"
    ))
}

fn check_api_base(api_base: Option<&str>) -> Result<(), Problem> {
    let Some(base) = api_base else { return Ok(()) };
    let valid = (base.starts_with("https://") || base.starts_with("http://")) && reqwest::Url::parse(base).is_ok();
    if !valid || base.len() > 2048 {
        return Err(Problem::invalid("`api_base` must be an http or https address"));
    }
    if !lv_http::outbound::safe_url(base) {
        return Err(Problem::invalid("`api_base` must not be the cloud metadata service"));
    }
    Ok(())
}

fn check_plain_settings(model: Option<&str>, region: Option<&str>, api_version: Option<&str>) -> Result<(), Problem> {
    if let Some(model) = model {
        let bad = model.is_empty()
            || model.len() > 256
            || model.contains("..")
            || model.chars().any(|c| c.is_whitespace() || c.is_control() || "?#\\%".contains(c));
        if bad {
            return Err(Problem::invalid("`model` has characters a model name cannot have"));
        }
    }
    if region.is_some_and(|r| !url_safe(r) || r.contains('.')) {
        return Err(Problem::invalid("`region` is not a region name"));
    }
    if api_version.is_some_and(|v| !url_safe(v)) {
        return Err(Problem::invalid("`api_version` has invalid characters"));
    }
    Ok(())
}

fn check_group(name: &str) -> Result<(), Problem> {
    let bad = name.is_empty()
        || name.len() > 200
        || name.starts_with(lv_router::PRIVATE_GROUP_PREFIX)
        || name.chars().any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err(Problem::invalid(
            "`model_group` must be 1 to 200 characters without spaces, and not a team's name",
        ));
    }
    Ok(())
}

/// A group named with one `*` answers every name it matches, and a model of `*` there is sent the
/// part the `*` stood for. A `*` anywhere else has no meaning, so it is refused.
fn check_wildcard(group: &str, model: &str) -> Result<(), Problem> {
    if group.matches('*').count() > 1 {
        return Err(Problem::invalid("`model_group` may hold one `*` at most"));
    }
    if model.contains('*') && (model != "*" || !group.contains('*')) {
        return Err(Problem::invalid(
            "`model` may be `*` only, and only in a group whose name has a `*`, such as `openai/*`",
        ));
    }
    Ok(())
}

fn check_numbers(values: &[(&str, Option<i64>)]) -> Result<(), Problem> {
    match values.iter().find(|(_, v)| v.is_some_and(|v| v < 0)) {
        Some((name, _)) => Err(Problem::invalid(format!("`{name}` must not be negative"))),
        None => Ok(()),
    }
}

fn check_mode(mode: &str) -> Result<(), Problem> {
    if ["chat", "embedding", "rerank"].contains(&mode) {
        Ok(())
    } else {
        Err(Problem::invalid("`mode` is chat, embedding or rerank"))
    }
}

fn check_pricing(base_model: Option<&str>, prices: Option<&BTreeMap<String, String>>) -> Result<(), Problem> {
    if let Some(b) = base_model
        && (b.is_empty() || b.len() > 200 || b.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        return Err(Problem::invalid("`base_model` must be 1 to 200 characters without spaces"));
    }
    for (field, price) in prices.into_iter().flatten() {
        if !super::pricing::known_price_field(field) {
            return Err(Problem::invalid(format!("`{field}` is not a price field")));
        }
        if lv_pricing::parse_price(price).is_none() {
            return Err(Problem::invalid(format!("`{field}` must be a non-negative decimal string")));
        }
    }
    Ok(())
}

fn check_tags(tags: &[String]) -> Result<(), Problem> {
    if tags.len() > 50 || tags.iter().any(|t| t.is_empty() || t.len() > 64 || t.chars().any(char::is_control)) {
        return Err(Problem::invalid("`tags` are at most 50, each 1 to 64 characters"));
    }
    Ok(())
}

fn seal(
    st: &AppState,
    context: &str,
    api_key: Option<String>,
    credentials: BTreeMap<String, String>,
) -> Result<(Vec<u8>, bool, Vec<String>), Problem> {
    let keyring = st.keyring.as_ref().ok_or_else(no_pepper)?;
    let has_key = api_key.is_some();
    let names = credentials.keys().cloned().collect();
    let plain = serde_json::to_vec(&TeamSecrets { api_key, credentials }).map_err(|_| Problem::internal())?;
    let sealed = keyring.seal(context, &plain).ok_or_else(Problem::internal)?;
    Ok((sealed, has_key, names))
}

fn instance(p: &Principal, write: bool) -> Result<(), Problem> {
    if write {
        p.require("models:write", "models:read", Res::Instance)
    } else {
        p.require("models:read", "models:read", Res::Instance)
    }
}

async fn reload(st: &AppState) {
    runtime::refresh(st).await;
    st.auth_cache.clear();
}

/// A provider a model can use.
#[derive(Serialize, JsonSchema)]
pub(crate) struct ProviderInfo {
    id: String,
    /// Whether a model of it must be given credentials (a local server needs none).
    requires_credentials: bool,
    /// Whether, without `api_base`, it calls an address on the public internet; if not, a model of
    /// it usually needs `api_base`.
    default_address_is_public: bool,
}

/// `GET /admin/v1/providers`
pub(crate) async fn list_providers(State(st): St, p: Principal) -> ApiResult {
    instance(&p, false)?;
    let data: Vec<ProviderInfo> = st
        .engine
        .providers()
        .into_iter()
        .map(|(id, requires_credentials, default_address_is_public)| ProviderInfo {
            id,
            requires_credentials,
            default_address_is_public,
        })
        .collect();
    ok(serde_json::json!({ "data": data }))
}

// ---------------------------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialBody {
    /// Letters, digits, `-`, `_` and `.`; how models refer to it.
    name: String,
    description: Option<String>,
    /// The provider it is meant for. Models of other providers cannot use it.
    provider: Option<String>,
    api_key: Option<String>,
    /// Plain values only: see `SECRET_CREDENTIALS` and `PLAIN_CREDENTIALS` in the source, or the error.
    #[serde(default)]
    credentials: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialPatchBody {
    name: Option<String>,
    /// `null` removes it.
    #[serde(default, deserialize_with = "double_option")]
    description: Option<Option<String>>,
    /// `null` makes it usable by any provider.
    #[serde(default, deserialize_with = "double_option")]
    provider: Option<Option<String>>,
    /// Replaces its secrets, together with `credentials`.
    api_key: Option<String>,
    credentials: Option<BTreeMap<String, String>>,
}

/// A credential, with how many models use it.
#[derive(Serialize, JsonSchema)]
pub(crate) struct CredentialView {
    #[serde(flatten)]
    credential: Credential,
    models: i64,
}

impl super::Versioned for CredentialView {
    fn version(&self) -> chrono::DateTime<chrono::Utc> {
        self.credential.updated_at
    }
}

fn check_credential_name(name: &str) -> Result<(), Problem> {
    let ok =
        !name.is_empty() && name.len() <= 100 && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c));
    if ok { Ok(()) } else { Err(Problem::invalid("`name` is 1 to 100 letters, digits, `-`, `_` or `.`")) }
}

fn check_description(d: Option<&str>) -> Result<(), Problem> {
    if d.is_some_and(|d| d.chars().count() > 500) {
        return Err(Problem::invalid("`description` is at most 500 characters"));
    }
    Ok(())
}

fn check_provider(st: &AppState, provider: &str) -> Result<(), Problem> {
    st.engine
        .provider_requires_credentials(provider)
        .map(|_| ())
        .ok_or_else(|| Problem::invalid(format!("unknown provider `{provider}`")))
}

pub(crate) async fn list_credentials(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    instance(&p, false)?;
    let s = p.db()?;
    let page = s.list_credentials(q.page()).await?;
    let uses = s.credential_use_counts().await?;
    let data = page
        .data
        .into_iter()
        .map(|credential| CredentialView { models: uses.get(&credential.id).copied().unwrap_or(0), credential })
        .collect();
    paged(lv_store::Paged { data, next_cursor: page.next_cursor })
}

pub(crate) async fn create_credential(State(st): St, p: Principal, Json(b): Json<CredentialBody>) -> ApiResult {
    instance(&p, true)?;
    check_credential_name(&b.name)?;
    check_description(b.description.as_deref())?;
    if let Some(provider) = &b.provider {
        check_provider(&st, provider)?;
    }
    check_secret_values(b.api_key.as_deref(), &b.credentials)?;
    if b.api_key.is_none() && b.credentials.is_empty() {
        return Err(Problem::invalid("a credential needs `api_key` or `credentials`"));
    }
    let names: Vec<String> = b.credentials.keys().cloned().collect();
    if let Some(provider) = &b.provider
        && !stated_for(provider, b.api_key.is_some(), &names)
    {
        return Err(not_stated(provider));
    }
    let id = Uuid::now_v7();
    let (secrets, has_api_key, credential_names) = seal(&st, &credential_context(id), b.api_key, b.credentials)?;
    let credential = p
        .db()?
        .create_credential(
            &p.actor(),
            NewCredential {
                id,
                name: b.name,
                description: b.description,
                provider: b.provider,
                secrets,
                has_api_key,
                credential_names,
            },
        )
        .await?;
    created_tagged(&CredentialView { credential, models: 0 })
}

pub(crate) async fn get_credential(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    instance(&p, false)?;
    let s = p.db()?;
    let credential = s.get_credential(id).await?;
    let models = s.credential_uses(id).await?;
    p.read(&CredentialView { credential, models })
}

pub(crate) async fn update_credential(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<CredentialPatchBody>,
) -> ApiResult {
    instance(&p, true)?;
    let s = p.db()?;
    let before = s.get_credential(id).await?;
    if let Some(name) = &b.name {
        check_credential_name(name)?;
    }
    check_description(b.description.as_ref().and_then(|d| d.as_deref()))?;
    if let Some(Some(provider)) = &b.provider {
        check_provider(&st, provider)?;
    }
    let provider = b.provider.clone().unwrap_or(before.provider.clone());
    let secrets = if b.api_key.is_some() || b.credentials.is_some() {
        let credentials = b.credentials.unwrap_or_default();
        check_secret_values(b.api_key.as_deref(), &credentials)?;
        if b.api_key.is_none() && credentials.is_empty() {
            return Err(Problem::invalid("a credential needs `api_key` or `credentials`"));
        }
        Some(seal(&st, &credential_context(id), b.api_key, credentials)?)
    } else {
        None
    };
    let (has_key, names) = match &secrets {
        Some((_, k, n)) => (*k, n.clone()),
        None => (before.has_api_key, before.credential_names.clone()),
    };
    if let Some(provider) = &provider
        && !stated_for(provider, has_key, &names)
    {
        return Err(not_stated(provider));
    }
    // Models already using it must still be able to.
    if b.provider.is_some() || secrets.is_some() {
        let mut page = lv_store::Page::new(None, Some(200));
        loop {
            let models = s.list_stored_models(page).await?;
            for m in models.data.iter().filter(|m| m.credential_id == Some(id)) {
                if provider.as_ref().is_some_and(|p| p != &m.provider) {
                    return Err(Problem::invalid(format!(
                        "model {} of provider `{}` uses this credential, which would then be for `{}` only",
                        m.id,
                        m.provider,
                        provider.as_deref().unwrap_or_default()
                    )));
                }
                if st.engine.provider_requires_credentials(&m.provider) == Some(true)
                    && !stated_for(&m.provider, has_key, &names)
                {
                    return Err(Problem::invalid(format!(
                        "model {} of provider `{}` uses this credential, and these values would not be enough for it",
                        m.id, m.provider
                    )));
                }
            }
            match models.next_cursor {
                Some(next) => page = lv_store::Page::new(Some(next), Some(200)),
                None => break,
            }
        }
    }
    let patch = CredentialPatch { name: b.name, description: b.description, provider: b.provider, secrets };
    let credential = s.update_credential(&p.actor(), id, patch).await?;
    let models = s.credential_uses(id).await?;
    reload(&st).await;
    tagged(&CredentialView { credential, models })
}

pub(crate) async fn delete_credential(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    instance(&p, true)?;
    p.db()?.delete_credential(&p.actor(), id).await?;
    reload(&st).await;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredModelBody {
    /// What callers ask for. A group the config file has too gains this deployment.
    model_group: String,
    provider: String,
    /// The provider's name for the model.
    model: String,
    api_base: Option<String>,
    api_version: Option<String>,
    region: Option<String>,
    /// The name or id of a credential to use, instead of `api_key` and `credentials`.
    credential: Option<String>,
    api_key: Option<String>,
    #[serde(default)]
    credentials: BTreeMap<String, String>,
    weight: Option<i32>,
    order: Option<i32>,
    rpm: Option<i64>,
    tpm: Option<i64>,
    max_parallel: Option<i32>,
    timeout_ms: Option<i64>,
    stream_timeout_ms: Option<i64>,
    max_input_tokens: Option<i64>,
    /// `chat` (default), `embedding` or `rerank`.
    mode: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    blocked: bool,
    /// The catalog model to price it as, where `model` is a name of its own (such as an Azure
    /// deployment's).
    base_model: Option<String>,
    /// Its own prices, such as `input_cost_per_token`: `"0.0000025"`, in place of the catalog's.
    #[serde(default)]
    prices: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredModelPatchBody {
    model_group: Option<String>,
    model: Option<String>,
    /// `null` removes it, and the provider's own address is used.
    #[serde(default, deserialize_with = "double_option")]
    api_base: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    api_version: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    region: Option<Option<String>>,
    /// Switches to this credential (a name or an id).
    credential: Option<String>,
    /// Replaces its own credentials, together with `credentials`.
    api_key: Option<String>,
    credentials: Option<BTreeMap<String, String>>,
    weight: Option<i32>,
    order: Option<i32>,
    #[serde(default, deserialize_with = "double_option")]
    rpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    tpm: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    max_parallel: Option<Option<i32>>,
    #[serde(default, deserialize_with = "double_option")]
    timeout_ms: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    stream_timeout_ms: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    max_input_tokens: Option<Option<i64>>,
    mode: Option<String>,
    tags: Option<Vec<String>>,
    blocked: Option<bool>,
    /// `null` prices it by `model` again.
    #[serde(default, deserialize_with = "double_option")]
    base_model: Option<Option<String>>,
    /// Replaces its own prices; `{}` removes them.
    prices: Option<BTreeMap<String, String>>,
}

/// What a connection test found.
#[derive(Serialize, JsonSchema)]
pub(crate) struct TestResult {
    ok: bool,
    latency_ms: Option<f64>,
    /// What went wrong, as the provider or the gateway said it.
    error: Option<String>,
}

/// A stored model with the deployment id it routes under.
#[derive(Serialize, JsonSchema)]
pub(crate) struct StoredModelView {
    #[serde(flatten)]
    model: StoredModel,
    /// Its id in routing, health and usage: `model:<id>`.
    deployment_id: String,
}

impl super::Versioned for StoredModelView {
    fn version(&self) -> chrono::DateTime<chrono::Utc> {
        self.model.updated_at
    }
}

fn view(model: StoredModel) -> StoredModelView {
    StoredModelView { deployment_id: stored_model_id(model.id), model }
}

async fn find_credential(p: &Principal, reference: &str) -> Result<Credential, Problem> {
    let s = p.db()?;
    let found = match reference.parse::<Uuid>() {
        Ok(id) => s.get_credential(id).await,
        Err(_) => s.credential_by_name(reference).await,
    };
    found.map_err(|e| match e {
        lv_store::StoreError::NotFound => Problem::invalid(format!("no credential is named `{reference}`")),
        e => e.into(),
    })
}

/// Where a model's secrets come from, checked against its provider, and sealed when its own.
async fn model_secrets(
    st: &AppState,
    p: &Principal,
    id: Uuid,
    provider: &str,
    credential: Option<&str>,
    api_key: Option<String>,
    credentials: BTreeMap<String, String>,
) -> Result<ModelSecrets, Problem> {
    let required = st
        .engine
        .provider_requires_credentials(provider)
        .ok_or_else(|| Problem::invalid(format!("unknown provider `{provider}`")))?;
    if let Some(reference) = credential {
        if api_key.is_some() || !credentials.is_empty() {
            return Err(Problem::invalid("give `credential`, or `api_key` and `credentials`, not both"));
        }
        let c = find_credential(p, reference).await?;
        if c.provider.as_ref().is_some_and(|cp| cp != provider) {
            return Err(Problem::invalid(format!(
                "credential `{}` is for provider `{}`",
                c.name,
                c.provider.as_deref().unwrap_or_default()
            )));
        }
        if required && !stated_for(provider, c.has_api_key, &c.credential_names) {
            return Err(Problem::invalid(format!("credential `{}` is not enough for provider `{provider}`", c.name)));
        }
        return Ok(ModelSecrets::Credential(c.id));
    }
    check_secret_values(api_key.as_deref(), &credentials)?;
    let names: Vec<String> = credentials.keys().cloned().collect();
    if required && !stated_for(provider, api_key.is_some(), &names) {
        return Err(not_stated(provider));
    }
    if api_key.is_none() && credentials.is_empty() {
        return Ok(ModelSecrets::None);
    }
    let (sealed, has_api_key, credential_names) = seal(st, &stored_model_context(id), api_key, credentials)?;
    Ok(ModelSecrets::Own { sealed, has_api_key, credential_names })
}

fn check_body_numbers(weight: Option<i32>, order: Option<i32>, rest: &[(&str, Option<i64>)]) -> Result<(), Problem> {
    check_numbers(&[("weight", weight.map(i64::from)), ("order", order.map(i64::from))])?;
    check_numbers(rest)?;
    if weight == Some(0) {
        return Err(Problem::invalid("`weight` must be positive"));
    }
    Ok(())
}

pub(crate) async fn list_stored_models(p: Principal, Query(q): Query<PageQuery>) -> ApiResult {
    instance(&p, false)?;
    let page = p.db()?.list_stored_models(q.page()).await?;
    paged(lv_store::Paged { data: page.data.into_iter().map(view).collect(), next_cursor: page.next_cursor })
}

pub(crate) async fn create_stored_model(State(st): St, p: Principal, Json(b): Json<StoredModelBody>) -> ApiResult {
    instance(&p, true)?;
    let group = b.model_group.trim().to_string();
    check_group(&group)?;
    check_wildcard(&group, &b.model)?;
    check_plain_settings(Some(&b.model), b.region.as_deref(), b.api_version.as_deref())?;
    check_api_base(b.api_base.as_deref())?;
    check_body_numbers(
        b.weight,
        b.order,
        &[
            ("rpm", b.rpm),
            ("tpm", b.tpm),
            ("max_parallel", b.max_parallel.map(i64::from)),
            ("timeout_ms", b.timeout_ms),
            ("stream_timeout_ms", b.stream_timeout_ms),
            ("max_input_tokens", b.max_input_tokens),
        ],
    )?;
    let mode = b.mode.unwrap_or_else(|| "chat".into());
    check_mode(&mode)?;
    check_tags(&b.tags)?;
    check_pricing(b.base_model.as_deref(), Some(&b.prices))?;
    let id = Uuid::now_v7();
    let secrets = model_secrets(&st, &p, id, &b.provider, b.credential.as_deref(), b.api_key, b.credentials).await?;
    let model = p
        .db()?
        .create_stored_model(
            &p.actor(),
            NewStoredModel {
                id,
                model_group: group,
                provider: b.provider,
                model: b.model,
                api_base: b.api_base,
                api_version: b.api_version,
                region: b.region,
                secrets,
                weight: b.weight.unwrap_or(1),
                order_index: b.order.unwrap_or(0),
                rpm: b.rpm,
                tpm: b.tpm,
                max_parallel: b.max_parallel,
                timeout_ms: b.timeout_ms,
                stream_timeout_ms: b.stream_timeout_ms,
                max_input_tokens: b.max_input_tokens,
                mode,
                tags: b.tags,
                blocked: b.blocked,
                base_model: b.base_model,
                prices: b.prices,
            },
        )
        .await?;
    reload(&st).await;
    created_tagged(&view(model))
}

pub(crate) async fn get_stored_model(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    instance(&p, false)?;
    p.read(&view(p.db()?.get_stored_model(id).await?))
}

pub(crate) async fn update_stored_model(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    Json(b): Json<StoredModelPatchBody>,
) -> ApiResult {
    instance(&p, true)?;
    let before = p.db()?.get_stored_model(id).await?;
    if let Some(group) = &b.model_group {
        check_group(group.trim())?;
    }
    check_wildcard(
        b.model_group.as_deref().map_or(before.model_group.as_str(), str::trim),
        b.model.as_deref().unwrap_or(&before.model),
    )?;
    check_plain_settings(
        b.model.as_deref(),
        b.region.as_ref().and_then(|r| r.as_deref()),
        b.api_version.as_ref().and_then(|v| v.as_deref()),
    )?;
    check_api_base(b.api_base.as_ref().and_then(|a| a.as_deref()))?;
    let flat = |v: Option<Option<i64>>| v.flatten();
    check_body_numbers(
        b.weight,
        b.order,
        &[
            ("rpm", flat(b.rpm)),
            ("tpm", flat(b.tpm)),
            ("max_parallel", b.max_parallel.flatten().map(i64::from)),
            ("timeout_ms", flat(b.timeout_ms)),
            ("stream_timeout_ms", flat(b.stream_timeout_ms)),
            ("max_input_tokens", flat(b.max_input_tokens)),
        ],
    )?;
    if let Some(mode) = &b.mode {
        check_mode(mode)?;
    }
    if let Some(tags) = &b.tags {
        check_tags(tags)?;
    }
    check_pricing(b.base_model.as_ref().and_then(|m| m.as_deref()), b.prices.as_ref())?;
    let secrets = if b.credential.is_some() || b.api_key.is_some() || b.credentials.is_some() {
        Some(
            model_secrets(
                &st,
                &p,
                id,
                &before.provider,
                b.credential.as_deref(),
                b.api_key,
                b.credentials.unwrap_or_default(),
            )
            .await?,
        )
    } else {
        None
    };
    let patch = StoredModelPatch {
        model_group: b.model_group.map(|g| g.trim().to_string()),
        model: b.model,
        api_base: b.api_base,
        api_version: b.api_version,
        region: b.region,
        secrets,
        weight: b.weight,
        order_index: b.order,
        rpm: b.rpm,
        tpm: b.tpm,
        max_parallel: b.max_parallel,
        timeout_ms: b.timeout_ms,
        stream_timeout_ms: b.stream_timeout_ms,
        max_input_tokens: b.max_input_tokens,
        mode: b.mode,
        tags: b.tags,
        blocked: b.blocked,
        base_model: b.base_model,
        prices: b.prices,
    };
    let model = p.db()?.update_stored_model(&p.actor(), id, patch).await?;
    reload(&st).await;
    tagged(&view(model))
}

pub(crate) async fn delete_stored_model(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    instance(&p, true)?;
    p.db()?.delete_stored_model(&p.actor(), id).await?;
    reload(&st).await;
    no_content()
}

/// `POST /admin/v1/stored_models/{id}:block`, `:unblock` and `:test`.
pub(crate) async fn stored_model_action(
    State(st): St,
    p: Principal,
    Path(raw): Path<String>,
    _body: Bytes,
) -> ApiResult {
    let (id, action) = raw.split_once(':').ok_or_else(|| {
        Problem::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "use one of `:block`, `:unblock` or `:test`")
    })?;
    let id: Uuid = id.parse().map_err(|_| Problem::not_found())?;
    match action {
        "block" | "unblock" => {
            instance(&p, true)?;
            let patch = StoredModelPatch { blocked: Some(action == "block"), ..Default::default() };
            let model = p.db()?.update_stored_model(&p.actor(), id, patch).await?;
            reload(&st).await;
            tagged(&view(model))
        }
        "test" => {
            instance(&p, true)?;
            let row = p
                .db()?
                .all_stored_models()
                .await?
                .into_iter()
                .find(|r| r.model.id == id)
                .ok_or_else(Problem::not_found)?;
            let keyring = st.keyring.as_ref().ok_or_else(no_pepper)?;
            let mut unblocked = row;
            unblocked.model.blocked = false;
            let deployment = runtime::stored_deployment(keyring, unblocked)
                .map_err(|()| {
                    Problem::invalid("this model's secrets cannot be read (is a key missing from `secrets`?)")
                })?
                .ok_or_else(Problem::internal)?;
            ok(test(&st, deployment).await)
        }
        _ => Err(Problem::not_found()),
    }
}

async fn test(st: &AppState, deployment: lv_core::StoredDeployment) -> TestResult {
    match st.engine.test_deployment(deployment).await {
        Ok(latency) => TestResult { ok: true, latency_ms: Some(latency), error: None },
        Err(e) => TestResult { ok: false, latency_ms: None, error: Some(e.to_string()) },
    }
}

/// `POST /admin/v1/stored_models:test`: calls a model with these settings once, without saving it.
pub(crate) async fn test_new_model(State(st): St, p: Principal, Json(b): Json<StoredModelBody>) -> ApiResult {
    instance(&p, true)?;
    check_plain_settings(Some(&b.model), b.region.as_deref(), b.api_version.as_deref())?;
    check_api_base(b.api_base.as_deref())?;
    let mode = b.mode.unwrap_or_else(|| "chat".into());
    check_mode(&mode)?;
    let probe_id = Uuid::now_v7();
    let required = st
        .engine
        .provider_requires_credentials(&b.provider)
        .ok_or_else(|| Problem::invalid(format!("unknown provider `{}`", b.provider)))?;
    let (api_key, credentials) = match &b.credential {
        Some(reference) => {
            if b.api_key.is_some() || !b.credentials.is_empty() {
                return Err(Problem::invalid("give `credential`, or `api_key` and `credentials`, not both"));
            }
            let c = find_credential(&p, reference).await?;
            if c.provider.as_ref().is_some_and(|cp| cp != &b.provider) {
                return Err(Problem::invalid(format!("credential `{}` is for another provider", c.name)));
            }
            let sealed = p.db()?.credential_secrets(c.id).await?;
            let keyring = st.keyring.as_ref().ok_or_else(no_pepper)?;
            let plain = keyring
                .open(&credential_context(c.id), &sealed)
                .ok_or_else(|| Problem::invalid("this credential cannot be read (is a key missing from `secrets`?)"))?;
            let secrets: TeamSecrets = serde_json::from_slice(&plain).map_err(|_| Problem::internal())?;
            (secrets.api_key, secrets.credentials)
        }
        None => {
            check_secret_values(b.api_key.as_deref(), &b.credentials)?;
            (b.api_key, b.credentials)
        }
    };
    let names: Vec<String> = credentials.keys().cloned().collect();
    if required && !stated_for(&b.provider, api_key.is_some(), &names) {
        return Err(not_stated(&b.provider));
    }
    let unsigned = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
    let deployment = lv_core::StoredDeployment {
        id: format!("test:{probe_id}"),
        group: b.model_group,
        provider: b.provider,
        model: b.model,
        api_base: b.api_base,
        api_key,
        api_version: b.api_version,
        region: b.region,
        credentials,
        weight: 1,
        order: 0,
        rpm: None,
        tpm: None,
        max_parallel: None,
        timeout: unsigned(b.timeout_ms).map(std::time::Duration::from_millis),
        stream_timeout: None,
        max_input_tokens: None,
        mode: mode_of(&mode),
        tags: vec![],
        base_model: None,
        prices: Default::default(),
    };
    ok(test(&st, deployment).await)
}

// ---------------------------------------------------------------------------------------------
// Settings for groups added here
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, JsonSchema)]
pub(crate) struct GroupSettingsList {
    /// Those set here, for groups the configuration file does not have.
    data: Vec<lv_store::ModelGroupSettings>,
    /// The configuration file's groups, whose settings are kept in the file.
    configured: Vec<String>,
}

pub(crate) async fn list_group_settings(State(st): St, p: Principal) -> ApiResult {
    instance(&p, false)?;
    let data = p.db()?.list_model_group_settings().await?;
    let mut configured: Vec<String> = st.config_groups.keys().cloned().collect();
    configured.sort();
    ok(GroupSettingsList { data, configured })
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupSettingsBody {
    /// The model group, as callers name it; it may hold one `*`. Not one of the file's.
    name: String,
    /// What it is for, shown in the model hub; at most 500 characters.
    description: Option<String>,
    /// Whether its answers are cached; absent leaves it to the gateway's settings. A team's or a
    /// project's policy still takes precedence.
    cache_enabled: Option<bool>,
    /// `default_on`, or `default_off` to cache only what asks with `use-cache`.
    cache_mode: Option<String>,
    /// How long its answers are kept, at most the gateway's longest.
    cache_ttl_secs: Option<i64>,
}

/// Sets every value at once: what is left out is cleared.
pub(crate) async fn set_group_settings(State(st): St, p: Principal, Json(b): Json<GroupSettingsBody>) -> ApiResult {
    instance(&p, true)?;
    let name = b.name.trim().to_string();
    check_group(&name)?;
    if name.matches('*').count() > 1 {
        return Err(Problem::invalid("`name` may hold one `*` at most"));
    }
    if st.config_groups.contains_key(&name) {
        return Err(Problem::invalid(format!(
            "`{name}` is a group of the configuration file, whose settings are kept there"
        )));
    }
    let description = b.description.map(|d| d.trim().to_string()).filter(|d| !d.is_empty());
    check_description(description.as_deref())?;
    if b.cache_mode.as_deref().is_some_and(|m| !["default_on", "default_off"].contains(&m)) {
        return Err(Problem::invalid("`cache_mode` is default_on or default_off"));
    }
    if b.cache_ttl_secs.is_some_and(|t| t <= 0) {
        return Err(Problem::invalid("`cache_ttl_secs` must be positive"));
    }
    let values = lv_store::ModelGroupSettingsValues {
        description,
        cache_enabled: b.cache_enabled,
        cache_mode: b.cache_mode,
        cache_ttl_secs: b.cache_ttl_secs,
    };
    let saved = p.db()?.set_model_group_settings(&p.actor(), &name, values).await?;
    reload(&st).await;
    ok(saved)
}

#[derive(Deserialize)]
pub(crate) struct GroupQuery {
    name: String,
}

pub(crate) async fn delete_group_settings(State(st): St, p: Principal, Query(q): Query<GroupQuery>) -> ApiResult {
    instance(&p, true)?;
    p.db()?.delete_model_group_settings(&p.actor(), &q.name).await?;
    reload(&st).await;
    no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn only_plain_values_are_accepted() {
        assert!(check_secret_values(Some("k"), &creds(&[("aws_access_key_id", "a")])).is_ok());
        for name in [
            "aws_profile_name",
            "aws_shared_credentials_file",
            "aws_web_identity_token_file",
            "aws_role_name",
            "aws_imds_endpoint",
            "aws_container_credentials_uri",
            "aws_container_authorization_token",
            "aws_sts_endpoint",
            "gcp_metadata_host",
            "azure_authority_host",
        ] {
            assert!(check_secret_values(None, &creds(&[(name, "x")])).is_err(), "{name}");
        }
        assert!(check_secret_values(None, &creds(&[("vertex_credentials", "/etc/sa.json")])).is_err(), "a path");
        assert!(check_secret_values(None, &creds(&[("vertex_credentials", r#"{"type":"service_account"}"#)])).is_ok());
        assert!(
            check_secret_values(None, &creds(&[("vertex_credentials", r#"{"token_uri":"http://169.254.169.254/x"}"#)]))
                .is_err()
        );
        assert!(check_secret_values(None, &creds(&[("account_id", "evil.example/#")])).is_err());
        assert!(check_secret_values(Some(""), &creds(&[])).is_err());
    }

    #[test]
    fn credentials_must_be_enough_for_the_provider() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(stated_for("openai", true, &[]));
        assert!(!stated_for("openai", false, &names(&["access_token"])));
        assert!(!stated_for("bedrock", false, &names(&["aws_access_key_id"])));
        assert!(stated_for("bedrock", false, &names(&["aws_access_key_id", "aws_secret_access_key"])));
        assert!(stated_for("vertex_ai", false, &names(&["vertex_credentials"])));
        assert!(!stated_for("vertex_ai", true, &[]), "an api key would leave it on the machine's identity");
        assert!(stated_for("azure", false, &names(&["azure_tenant_id", "azure_client_id", "azure_client_secret"])));
        assert!(!stated_for("azure", false, &names(&["azure_tenant_id", "azure_client_id"])));
        assert!(!stated_for("sagemaker", true, &[]), "SageMaker signs with a key pair");
        assert!(!stated_for("aws_polly", true, &[]), "Polly signs with a key pair");
        assert!(stated_for("aws_polly", false, &names(&["aws_access_key_id", "aws_secret_access_key"])));
        assert!(stated_for("sagemaker", false, &names(&["aws_access_key_id", "aws_secret_access_key"])));
        assert!(!stated_for("sap", true, &names(&["access_token"])));
        assert!(!stated_for("oci", true, &names(&["access_token"])));
        assert!(stated_for("watsonx", true, &[]));
    }

    #[test]
    fn addresses_never_reach_the_metadata_service() {
        for ok in
            ["https://api.openai.com/v1", "http://vllm.internal:8000/v1", "http://10.0.0.5/v1", "http://[::1]:11434"]
        {
            assert!(check_api_base(Some(ok)).is_ok(), "{ok}");
        }
        for bad in [
            "http://169.254.169.254/latest",
            "http://metadata.google.internal/computeMetadata",
            "http://[fd00:ec2::254]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fe80::1]/",
            "file:///etc/passwd",
            "ftp://x",
            "not a url",
        ] {
            assert!(check_api_base(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_and_settings_are_checked() {
        assert!(check_group("gpt-4o").is_ok());
        assert!(check_group("team:abc/x").is_err());
        assert!(check_group("a b").is_err());
        assert!(check_group("").is_err());
        assert!(check_wildcard("openai/*", "*").is_ok());
        assert!(check_wildcard("*", "*").is_ok());
        assert!(check_wildcard("openai/*", "gpt-4o").is_ok());
        assert!(check_wildcard("a*b*", "*").is_err());
        assert!(check_wildcard("gpt", "*").is_err());
        assert!(check_wildcard("openai/*", "gpt-*").is_err());
        assert!(check_credential_name("openai-prod.eu_1").is_ok());
        assert!(check_credential_name("has space").is_err());
        assert!(check_plain_settings(Some("../x"), None, None).is_err());
        assert!(check_plain_settings(None, Some("evil.example"), None).is_err());
    }
}
