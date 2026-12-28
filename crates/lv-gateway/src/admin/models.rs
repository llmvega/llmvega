//! The models this gateway serves, and models teams bring with their own credentials.
//!
//! A team's administrator chooses where the gateway sends those requests and what it presents, so
//! everything they supply is limited here. Requests go only to a provider's public address unless
//! the deployment allows a base URL. Credentials must be stated outright, because a provider adapter
//! left without any falls back to the gateway's own: its environment, a credentials file, or the
//! machine's cloud role. Only plain values are accepted, never names of files, profiles or roles.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use lv_config::is_secure_url;
use lv_core::ModelSettings;
use lv_store::{NewTeamModel, Team, TeamModel, TeamModelPatch};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{
    ApiResult, PageQuery, Principal, Problem, Res, created_tagged, no_content, ok, paged, tagged, validate_models,
};
use crate::{
    AppState,
    runtime::{self, TeamSecrets, team_model_context},
};

type St = State<Arc<AppState>>;

/// Plain credential values a team may supply. Other names (`aws_profile_name`,
/// `aws_web_identity_token_file`, `vertex_credentials`, `aws_imds_endpoint`, ...) would have the
/// gateway read its own files or call an address of the team's choosing.
const SECRET_CREDENTIALS: [&str; 4] =
    ["aws_access_key_id", "aws_secret_access_key", "aws_session_token", "access_token"];
/// These end up in URLs, so they are limited to characters that cannot change where a request goes.
const PLAIN_CREDENTIALS: [&str; 2] = ["vertex_project", "account_id"];

fn url_safe(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !value.contains("..")
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ModelSetting {
    id: String,
    model_group: String,
    provider: String,
    model: String,
    mode: String,
    weight: u32,
    order: u32,
    rpm: Option<u64>,
    tpm: Option<u64>,
    max_parallel: Option<u32>,
    max_input_tokens: Option<u64>,
    region: Option<String>,
    tags: Vec<String>,
    access_groups: Vec<String>,
    /// `file` for the config file's deployments, `stored` for those added at run time.
    source: String,
    /// For a stored deployment, its id at `/admin/v1/stored_models/{id}`.
    stored_id: Option<Uuid>,
}

fn mode_name(mode: lv_config::DeploymentMode) -> &'static str {
    match mode {
        lv_config::DeploymentMode::Chat => "chat",
        lv_config::DeploymentMode::Embedding => "embedding",
        lv_config::DeploymentMode::Rerank => "rerank",
    }
}

/// Every deployment's settings, without its address or credentials.
pub(crate) async fn list_models(State(st): St, p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let groups = p.db()?.model_groups().clone();
    let data: Vec<ModelSetting> = st
        .engine
        .model_settings()
        .into_iter()
        .map(|m: ModelSettings| ModelSetting {
            access_groups: groups
                .iter()
                .filter(|(_, models)| models.contains(&m.group))
                .map(|(n, _)| n.clone())
                .collect(),
            stored_id: m.id.strip_prefix("model:").and_then(|id| id.parse().ok()),
            source: if m.id.starts_with("model:") { "stored" } else { "file" }.to_string(),
            id: m.id,
            model_group: m.group,
            provider: m.provider,
            model: m.model,
            mode: mode_name(m.mode).to_string(),
            weight: m.weight,
            order: m.order,
            rpm: m.rpm,
            tpm: m.tpm,
            max_parallel: m.max_parallel,
            max_input_tokens: m.max_input_tokens,
            region: m.region,
            tags: m.tags,
        })
        .collect();
    ok(json!({"data": data}))
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ConfigGroup {
    /// Reference it in an allow-list as `group:<name>`.
    name: String,
    models: Vec<String>,
}

/// The access groups declared on model groups in the config file. Those in the database are at
/// `/admin/v1/access_groups`.
pub(crate) async fn list_config_groups(p: Principal) -> ApiResult {
    p.require("models:read", "models:read", Res::Instance)?;
    let mut data: Vec<ConfigGroup> = p
        .db()?
        .model_groups()
        .iter()
        .map(|(name, models)| ConfigGroup { name: name.clone(), models: models.clone() })
        .collect();
    data.sort_by(|a, b| a.name.cmp(&b.name));
    ok(json!({"data": data}))
}

fn team_res(team: &Team) -> Res {
    Res::Team { org: team.organization_id, team: team.id }
}

fn no_pepper() -> Problem {
    Problem::invalid("`auth.key_pepper` is not configured")
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamModelBody {
    /// What the team's callers ask for. It must not be a model this gateway already serves, and
    /// must be within the team's and its organization's allow-lists.
    name: String,
    provider: String,
    /// The provider's name for the model.
    model: String,
    /// Only addresses the deployment allows (`team_models.allowed_api_bases`).
    api_base: Option<String>,
    api_key: Option<String>,
    /// `aws_access_key_id`, `aws_secret_access_key`, `aws_session_token`, `access_token`,
    /// `vertex_project` or `account_id`.
    #[serde(default)]
    credentials: BTreeMap<String, String>,
    api_version: Option<String>,
    region: Option<String>,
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
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamModelPatchBody {
    model: Option<String>,
    /// Replaces the model's credentials, together with `credentials`.
    api_key: Option<String>,
    credentials: Option<BTreeMap<String, String>>,
    api_version: Option<String>,
    region: Option<String>,
    weight: Option<i32>,
    order: Option<i32>,
    rpm: Option<i64>,
    tpm: Option<i64>,
    max_parallel: Option<i32>,
    timeout_ms: Option<i64>,
    stream_timeout_ms: Option<i64>,
    max_input_tokens: Option<i64>,
}

fn enabled(st: &AppState) -> Result<(), Problem> {
    if st.team_models.enabled {
        Ok(())
    } else {
        Err(Problem::new(
            StatusCode::FORBIDDEN,
            "team_models_disabled",
            "this gateway does not allow teams to add models",
        ))
    }
}

/// `allowed` is a prefix at a path boundary, so `https://good.test` does not admit
/// `https://good.test.evil.example`.
fn base_allowed(base: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| {
        let a = a.trim_end_matches('/');
        base.strip_prefix(a).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn check_destination(st: &AppState, provider: &str, api_base: Option<&str>) -> Result<(), Problem> {
    let cfg = &st.team_models;
    if !cfg.allowed_providers.is_empty() && !cfg.allowed_providers.iter().any(|p| p == provider) {
        return Err(Problem::invalid(format!("this gateway does not allow teams to use provider `{provider}`")));
    }
    let Some(public) = st.engine.provider_default_is_public(provider) else {
        return Err(Problem::invalid(format!("unknown provider `{provider}`")));
    };
    match api_base {
        Some(base) if !is_secure_url(base) || !base_allowed(base, &cfg.allowed_api_bases) => {
            Err(Problem::invalid("this gateway does not allow that `api_base` (see `team_models.allowed_api_bases`)"))
        }
        Some(_) => Ok(()),
        None if public => Ok(()),
        None => Err(Problem::invalid(format!("provider `{provider}` needs an `api_base` this gateway allows"))),
    }
}

/// Keeps a team from reading the gateway's own files, or from falling back on its credentials.
fn check_credentials(
    provider: &str,
    api_key: Option<&str>,
    credentials: &BTreeMap<String, String>,
) -> Result<(), Problem> {
    for (name, value) in credentials {
        let secret = SECRET_CREDENTIALS.contains(&name.as_str());
        let plain = PLAIN_CREDENTIALS.contains(&name.as_str());
        if !(secret || plain) {
            return Err(Problem::invalid(format!("credential `{name}` is not accepted on a team's model")));
        }
        if value.is_empty() || (plain && !url_safe(value)) {
            return Err(Problem::invalid(format!("credential `{name}` has an invalid value")));
        }
    }
    let has = |name: &str| credentials.contains_key(name);
    let key = api_key.is_some_and(|k| !k.is_empty());
    let stated = match provider {
        "bedrock" => key || (has("aws_access_key_id") && has("aws_secret_access_key")),
        "sagemaker" | "aws_polly" => has("aws_access_key_id") && has("aws_secret_access_key"),
        // No credential a team may give is one they sign in with.
        "sap" | "oci" => false,
        "vertex_ai" => has("access_token") && has("vertex_project"),
        _ => key,
    };
    if !stated {
        return Err(Problem::invalid(format!(
            "a team's model must state its own credentials for provider `{provider}`: bedrock takes `api_key` or an AWS key pair, sagemaker and aws_polly an AWS key pair, sap and oci are not available to teams, vertex_ai takes `access_token` and `vertex_project`, others take `api_key`"
        )));
    }
    Ok(())
}

fn check_plain_settings(model: Option<&str>, region: Option<&str>, api_version: Option<&str>) -> Result<(), Problem> {
    if let Some(model) = model {
        let bad = model.is_empty()
            || model.len() > 256
            || model.contains("..")
            || model.chars().any(|c| c.is_whitespace() || c.is_control() || "?#\\%*".contains(c));
        if bad {
            return Err(Problem::invalid("`model` has characters a model name cannot have"));
        }
    }
    // A region becomes part of a host name, and a version part of a query string.
    if region.is_some_and(|r| !url_safe(r) || r.contains('.')) {
        return Err(Problem::invalid("`region` is not a region name"));
    }
    if api_version.is_some_and(|v| !url_safe(v)) {
        return Err(Problem::invalid("`api_version` has invalid characters"));
    }
    Ok(())
}

fn check_numbers(values: &[(&str, Option<i64>)]) -> Result<(), Problem> {
    match values.iter().find(|(_, v)| v.is_some_and(|v| v < 0)) {
        Some((name, _)) => Err(Problem::invalid(format!("`{name}` must not be negative"))),
        None => Ok(()),
    }
}

async fn load_team_model(p: &Principal, team: Uuid, id: Uuid) -> Result<(Team, TeamModel), Problem> {
    let s = p.db()?;
    let team = s.get_team(team).await?;
    let model = s.get_team_model(id).await?;
    if model.team_id != team.id || !p.has("models:read", team_res(&team)) {
        return Err(Problem::not_found());
    }
    Ok((team, model))
}

fn seal_secrets(
    st: &AppState,
    id: Uuid,
    api_key: Option<String>,
    credentials: BTreeMap<String, String>,
) -> Result<(Vec<u8>, bool, Vec<String>), Problem> {
    let keyring = st.keyring.as_ref().ok_or_else(no_pepper)?;
    let has_key = api_key.is_some();
    let names = credentials.keys().cloned().collect();
    let plain = serde_json::to_vec(&TeamSecrets { api_key, credentials }).map_err(|_| Problem::internal())?;
    let sealed = keyring.seal(&team_model_context(id), &plain).ok_or_else(Problem::internal)?;
    Ok((sealed, has_key, names))
}

pub(crate) async fn list_team_models(p: Principal, Path(team): Path<Uuid>, Query(q): Query<PageQuery>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(team).await?;
    p.require("models:read", "teams:read", team_res(&team))?;
    paged(s.list_team_models(team.id, q.page()).await?)
}

pub(crate) async fn create_team_model(
    State(st): St,
    p: Principal,
    Path(team): Path<Uuid>,
    Json(b): Json<TeamModelBody>,
) -> ApiResult {
    enabled(&st)?;
    let s = p.db()?;
    let team = s.get_team(team).await?;
    p.require("models:write", "teams:read", team_res(&team))?;
    let name = b.name.trim().to_string();
    let bad_name = name.is_empty() || name.len() > 200 || name.chars().any(|c| c.is_control() || c == '*' || c == ':');
    if bad_name {
        return Err(Problem::invalid("`name` must be 1 to 200 characters, without `*` or `:`"));
    }
    // A team's name must not quietly replace a model everyone else means by it.
    if st.engine.has_model(&name) {
        return Err(Problem::new(StatusCode::CONFLICT, "conflict", format!("this gateway already serves `{name}`")));
    }
    let org_models = match team.organization_id {
        Some(org) => s.get_org(org).await?.models,
        None => vec![],
    };
    validate_models(s, std::slice::from_ref(&name), &[("team", &team.models), ("organization", &org_models)]).await?;
    check_destination(&st, &b.provider, b.api_base.as_deref())?;
    check_credentials(&b.provider, b.api_key.as_deref(), &b.credentials)?;
    check_plain_settings(Some(&b.model), b.region.as_deref(), b.api_version.as_deref())?;
    check_numbers(&[
        ("weight", b.weight.map(i64::from)),
        ("order", b.order.map(i64::from)),
        ("rpm", b.rpm),
        ("tpm", b.tpm),
        ("max_parallel", b.max_parallel.map(i64::from)),
        ("timeout_ms", b.timeout_ms),
        ("stream_timeout_ms", b.stream_timeout_ms),
        ("max_input_tokens", b.max_input_tokens),
    ])?;
    let mode = b.mode.unwrap_or_else(|| "chat".into());
    if !["chat", "embedding", "rerank"].contains(&mode.as_str()) {
        return Err(Problem::invalid("`mode` is chat, embedding or rerank"));
    }
    if b.weight == Some(0) {
        return Err(Problem::invalid("`weight` must be positive"));
    }
    let id = Uuid::now_v7();
    let (secrets, has_api_key, credential_names) = seal_secrets(&st, id, b.api_key, b.credentials)?;
    let model = s
        .create_team_model(
            &p.actor(),
            NewTeamModel {
                id,
                team_id: team.id,
                organization_id: team.organization_id,
                name,
                provider: b.provider,
                model: b.model,
                api_base: b.api_base,
                api_version: b.api_version,
                region: b.region,
                secrets,
                has_api_key,
                credential_names,
                weight: b.weight.unwrap_or(1),
                order_index: b.order.unwrap_or(0),
                rpm: b.rpm,
                tpm: b.tpm,
                max_parallel: b.max_parallel,
                timeout_ms: b.timeout_ms,
                stream_timeout_ms: b.stream_timeout_ms,
                max_input_tokens: b.max_input_tokens,
                mode,
            },
        )
        .await?;
    runtime::refresh(&st).await;
    st.auth_cache.clear();
    created_tagged(&model)
}

pub(crate) async fn get_team_model(p: Principal, Path((team, id)): Path<(Uuid, Uuid)>) -> ApiResult {
    let (_, model) = load_team_model(&p, team, id).await?;
    p.read(&model)
}

pub(crate) async fn update_team_model(
    State(st): St,
    p: Principal,
    Path((team, id)): Path<(Uuid, Uuid)>,
    Json(b): Json<TeamModelPatchBody>,
) -> ApiResult {
    enabled(&st)?;
    let (team, model) = load_team_model(&p, team, id).await?;
    p.require("models:write", "models:read", team_res(&team))?;
    check_plain_settings(b.model.as_deref(), b.region.as_deref(), b.api_version.as_deref())?;
    check_numbers(&[
        ("weight", b.weight.map(i64::from)),
        ("order", b.order.map(i64::from)),
        ("rpm", b.rpm),
        ("tpm", b.tpm),
        ("max_parallel", b.max_parallel.map(i64::from)),
        ("timeout_ms", b.timeout_ms),
        ("stream_timeout_ms", b.stream_timeout_ms),
        ("max_input_tokens", b.max_input_tokens),
    ])?;
    if b.weight == Some(0) {
        return Err(Problem::invalid("`weight` must be positive"));
    }
    let secrets = if b.api_key.is_some() || b.credentials.is_some() {
        let credentials = b.credentials.unwrap_or_default();
        check_credentials(&model.provider, b.api_key.as_deref(), &credentials)?;
        Some(seal_secrets(&st, model.id, b.api_key, credentials)?)
    } else {
        None
    };
    let patch = TeamModelPatch {
        model: b.model,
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
    };
    let model = p.db()?.update_team_model(&p.actor(), id, patch).await?;
    runtime::refresh(&st).await;
    st.auth_cache.clear();
    tagged(&model)
}

pub(crate) async fn delete_team_model(State(st): St, p: Principal, Path((team, id)): Path<(Uuid, Uuid)>) -> ApiResult {
    let (team, _) = load_team_model(&p, team, id).await?;
    p.require("models:write", "models:read", team_res(&team))?;
    p.db()?.delete_team_model(&p.actor(), id).await?;
    runtime::refresh(&st).await;
    st.auth_cache.clear();
    no_content()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_bases_stop_at_a_path_boundary() {
        let allowed = vec!["https://good.test/".to_string(), "https://api.test/v1".to_string()];
        assert!(base_allowed("https://good.test", &allowed));
        assert!(base_allowed("https://good.test/v1", &allowed));
        assert!(base_allowed("https://api.test/v1/x", &allowed));
        assert!(!base_allowed("https://good.test.evil.example", &allowed));
        assert!(!base_allowed("https://good.testevil.example/v1", &allowed));
        assert!(!base_allowed("https://api.test/v12", &allowed));
        assert!(!base_allowed("https://other.test", &allowed));
        assert!(!base_allowed("https://good.test", &[]));
    }

    #[test]
    fn credentials_must_be_stated_and_plain() {
        let creds = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert!(check_credentials("openai", Some("k"), &creds(&[])).is_ok());
        assert!(check_credentials("openai", None, &creds(&[])).is_err(), "would fall back on the gateway's own");
        assert!(check_credentials("openai", Some(""), &creds(&[])).is_err());
        assert!(check_credentials("bedrock", None, &creds(&[("aws_access_key_id", "a")])).is_err(), "half a pair");
        assert!(
            check_credentials("bedrock", None, &creds(&[("aws_access_key_id", "a"), ("aws_secret_access_key", "b")]))
                .is_ok()
        );
        assert!(check_credentials("vertex_ai", Some("k"), &creds(&[])).is_err(), "would use the machine's identity");
        assert!(check_credentials("sagemaker", Some("k"), &creds(&[])).is_err(), "a key is not how SageMaker signs in");
        assert!(check_credentials("aws_polly", Some("k"), &creds(&[])).is_err(), "Polly signs with a key pair");
        assert!(
            check_credentials("sagemaker", None, &creds(&[("aws_access_key_id", "a"), ("aws_secret_access_key", "b")]))
                .is_ok()
        );
        for provider in ["sap", "oci"] {
            assert!(check_credentials(provider, Some("k"), &creds(&[("access_token", "t")])).is_err(), "{provider}");
        }
        assert!(check_credentials("watsonx", Some("ibm-key"), &creds(&[])).is_ok());
        assert!(
            check_credentials("vertex_ai", None, &creds(&[("access_token", "t"), ("vertex_project", "p-1")])).is_ok()
        );
        for name in [
            "aws_profile_name",
            "aws_shared_credentials_file",
            "aws_web_identity_token_file",
            "aws_role_name",
            "vertex_credentials",
            "aws_imds_endpoint",
            "aws_container_credentials_uri",
            "aws_container_authorization_token",
            "aws_sts_endpoint",
            "gcp_metadata_host",
        ] {
            assert!(check_credentials("openai", Some("k"), &creds(&[(name, "x")])).is_err(), "{name}");
        }
        assert!(check_credentials("openai", Some("k"), &creds(&[("account_id", "evil.example/#")])).is_err());
    }

    #[test]
    fn settings_cannot_redirect_a_request() {
        assert!(check_plain_settings(Some("gpt-4o"), Some("eu-west-1"), Some("2024-10-21")).is_ok());
        assert!(check_plain_settings(Some("anthropic.claude-v2:1"), None, None).is_ok());
        for model in ["../../admin", "a b", "x?y=1", "x#y", "a%2e"] {
            assert!(check_plain_settings(Some(model), None, None).is_err(), "{model}");
        }
        for region in ["evil.example", "a/b", "a#", "x@y"] {
            assert!(check_plain_settings(None, Some(region), None).is_err(), "{region}");
        }
        assert!(check_plain_settings(None, None, Some("1&x=2")).is_err());
    }
}
