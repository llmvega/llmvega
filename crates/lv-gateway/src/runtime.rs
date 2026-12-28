//! What is configured in the database rather than the config file, kept in step on every instance:
//! single sign-on providers, models and credentials added at run time, and the models teams bring
//! themselves.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use lv_config::{DeploymentMode, IdentityConfig, OidcConfig};
use lv_core::{TeamDeployment, private_group};
use lv_store::{Actor, RewrapKind, StoredTeamModel};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AppState, seal::Keyring, sso::OidcProvider};

/// A team model's credentials, sealed together.
#[derive(Serialize, Deserialize, Default)]
pub(crate) struct TeamSecrets {
    pub(crate) api_key: Option<String>,
    #[serde(default)]
    pub(crate) credentials: BTreeMap<String, String>,
}

pub(crate) fn team_model_context(id: Uuid) -> String {
    format!("team_model:{id}")
}

pub(crate) fn sso_context(id: &str) -> String {
    format!("sso_provider:{id}")
}

/// What the cache settings saved at run time are sealed under.
pub(crate) const CACHE_SETTINGS_CONTEXT: &str = "cache_settings";

/// Puts the cache settings saved at run time in use, or the file's once they are removed. Nothing
/// changes unless they did, and on a failure the cache in use stays.
pub(crate) async fn refresh_cache(state: &AppState) {
    let (Some(store), Some(keyring)) = (&state.store, &state.keyring) else {
        return;
    };
    let stored = match store.cache_settings().await {
        Ok(stored) => stored,
        Err(e) => {
            tracing::warn!(error = %e, "cannot load the cache settings");
            return;
        }
    };
    let sealed = stored.as_ref().map(|s| s.sealed.as_slice());
    if state.cache.applies(sealed) {
        return;
    }
    let cfg = state.cache.config();
    let settings = match sealed {
        None => cfg.cache.clone(),
        Some(sealed) => {
            let opened = keyring.open(CACHE_SETTINGS_CONTEXT, sealed);
            match opened.and_then(|plain| serde_json::from_slice::<lv_config::CacheConfig>(&plain).ok()) {
                Some(settings) => settings,
                None => {
                    tracing::error!(
                        "cannot read the cache settings saved at run time (is a key missing from `secrets`?)"
                    );
                    return;
                }
            }
        }
    };
    match crate::cache::build(cfg, &settings).await {
        Ok(cache) => state.cache.set(cache, sealed.map(<[u8]>::to_vec)),
        Err(e) => {
            tracing::error!(error = %e, "cannot open the response cache the saved settings describe; the one in use stays")
        }
    }
}

fn deployment(keyring: &Keyring, stored: StoredTeamModel) -> Option<TeamDeployment> {
    let m = stored.model;
    let plain = keyring.open(&team_model_context(m.id), &stored.secrets)?;
    let secrets: TeamSecrets = serde_json::from_slice(&plain).ok()?;
    let mode = match m.mode.as_str() {
        "embedding" => DeploymentMode::Embedding,
        "rerank" => DeploymentMode::Rerank,
        _ => DeploymentMode::Chat,
    };
    let unsigned = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
    Some(TeamDeployment {
        id: format!("{}#{}", private_group(m.team_id, &m.name), m.id),
        group: private_group(m.team_id, &m.name),
        provider: m.provider,
        model: m.model,
        api_base: m.api_base,
        api_key: secrets.api_key,
        api_version: m.api_version,
        region: m.region,
        credentials: secrets.credentials,
        weight: u32::try_from(m.weight).unwrap_or(1),
        order: u32::try_from(m.order_index).unwrap_or(0),
        rpm: unsigned(m.rpm),
        tpm: unsigned(m.tpm),
        max_parallel: m.max_parallel.and_then(|v| u32::try_from(v).ok()),
        timeout: unsigned(m.timeout_ms).map(Duration::from_millis),
        stream_timeout: unsigned(m.stream_timeout_ms).map(Duration::from_millis),
        max_input_tokens: unsigned(m.max_input_tokens),
        mode,
        tags: vec![],
        base_model: None,
        prices: Default::default(),
    })
}

pub(crate) fn credential_context(id: Uuid) -> String {
    format!("credential:{id}")
}

pub(crate) fn stored_model_context(id: Uuid) -> String {
    format!("stored_model:{id}")
}

/// What a deployment id is for a model added at run time.
pub(crate) fn stored_model_id(id: Uuid) -> String {
    format!("model:{id}")
}

pub(crate) fn mode_of(name: &str) -> DeploymentMode {
    match name {
        "embedding" => DeploymentMode::Embedding,
        "rerank" => DeploymentMode::Rerank,
        _ => DeploymentMode::Chat,
    }
}

/// A stored model as the router takes it, with its own secrets or its credential's opened. `None`
/// when they cannot be read (a key missing from `secrets`), or when it is blocked.
pub(crate) fn stored_deployment(
    keyring: &Keyring,
    r: lv_store::RoutableModel,
) -> Result<Option<lv_core::StoredDeployment>, ()> {
    let m = r.model;
    if m.blocked {
        return Ok(None);
    }
    let secrets: TeamSecrets = match (&r.own_secrets, &r.credential_secrets, m.credential_id) {
        (Some(sealed), _, _) => {
            let plain = keyring.open(&stored_model_context(m.id), sealed).ok_or(())?;
            serde_json::from_slice(&plain).map_err(|_| ())?
        }
        (None, Some(sealed), Some(credential)) => {
            let plain = keyring.open(&credential_context(credential), sealed).ok_or(())?;
            serde_json::from_slice(&plain).map_err(|_| ())?
        }
        _ => TeamSecrets::default(),
    };
    let unsigned = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok());
    Ok(Some(lv_core::StoredDeployment {
        id: stored_model_id(m.id),
        group: m.model_group,
        provider: m.provider,
        model: m.model,
        api_base: m.api_base,
        api_key: secrets.api_key,
        api_version: m.api_version,
        region: m.region,
        credentials: secrets.credentials,
        weight: u32::try_from(m.weight).unwrap_or(1),
        order: u32::try_from(m.order_index).unwrap_or(0),
        rpm: unsigned(m.rpm),
        tpm: unsigned(m.tpm),
        max_parallel: m.max_parallel.and_then(|v| u32::try_from(v).ok()),
        timeout: unsigned(m.timeout_ms).map(Duration::from_millis),
        stream_timeout: unsigned(m.stream_timeout_ms).map(Duration::from_millis),
        max_input_tokens: unsigned(m.max_input_tokens),
        mode: mode_of(&m.mode),
        tags: m.tags,
        base_model: m.base_model,
        prices: m.prices,
    }))
}

/// Reloads both from the database. On failure what is already loaded stays in use.
pub(crate) async fn refresh(state: &AppState) {
    crate::exports::refresh(state).await;
    crate::alerts::refresh(state).await;
    crate::guardrails::refresh(state).await;
    crate::admin::router::refresh(state).await;
    let (Some(store), Some(keyring)) = (&state.store, &state.keyring) else {
        return;
    };
    match store.list_price_overrides().await {
        Ok(rows) => state.engine.set_price_overrides(override_map(rows)),
        Err(e) => tracing::warn!(error = %e, "cannot load price overrides"),
    }
    match store.list_price_adjustments().await {
        Ok(rows) => {
            let mut set = lv_core::PriceAdjustments::default();
            for row in rows {
                if let Some(d) = row.discount {
                    set.discounts.insert(row.provider.clone(), d);
                }
                if let Some(m) = row.margin {
                    set.margins.insert(row.provider, m);
                }
            }
            state.engine.set_price_adjustments(set);
        }
        Err(e) => tracing::warn!(error = %e, "cannot load discounts and margins"),
    }
    match store.list_model_group_settings().await {
        Ok(rows) => *state.group_settings.write().unwrap() = Arc::new(rows),
        Err(e) => tracing::warn!(error = %e, "cannot load model group settings"),
    }
    match store.all_team_models().await {
        Ok(rows) => {
            let total = rows.len();
            let models: Vec<TeamDeployment> = rows.into_iter().filter_map(|r| deployment(keyring, r)).collect();
            if models.len() != total {
                tracing::error!(
                    unreadable = total - models.len(),
                    "some team models cannot be decrypted (is a key missing from `secrets`?)"
                );
            }
            state.engine.set_team_models(models);
        }
        Err(e) => tracing::warn!(error = %e, "cannot load team models"),
    }
    match store.all_stored_models().await {
        Ok(rows) => {
            let mut unreadable = 0;
            let mut models = Vec::with_capacity(rows.len());
            for row in rows {
                match stored_deployment(keyring, row) {
                    Ok(Some(m)) => models.push(m),
                    Ok(None) => {}
                    Err(()) => unreadable += 1,
                }
            }
            if unreadable > 0 {
                tracing::error!(
                    unreadable,
                    "some stored models' secrets cannot be decrypted (is a key missing from `secrets`?)"
                );
            }
            state.engine.set_stored_models(models);
        }
        Err(e) => tracing::warn!(error = %e, "cannot load stored models"),
    }
    match store.enabled_sso_providers().await {
        Ok(rows) => {
            let mut providers = std::collections::HashMap::new();
            for row in rows {
                let secret = keyring
                    .open(&sso_context(&row.id), &row.client_secret)
                    .and_then(|plain| String::from_utf8(plain).ok());
                let Some(client_secret) = secret else {
                    tracing::error!(provider = %row.id, "cannot decrypt a sign-on provider's secret");
                    continue;
                };
                let identity: IdentityConfig = serde_json::from_value(row.identity).unwrap_or_default();
                let cfg = OidcConfig {
                    id: row.id.clone(),
                    issuer: row.issuer,
                    client_id: row.client_id,
                    client_secret,
                    redirect_uri: row.redirect_uri,
                    scopes: row.scopes,
                    identity,
                };
                providers.insert(row.id, Arc::new(OidcProvider::new(cfg)));
            }
            *state.runtime_oidc.write().unwrap() = providers;
        }
        Err(e) => tracing::warn!(error = %e, "cannot load sign-on providers"),
    }
    refresh_cache(state).await;
}

/// Prices set at runtime. A row that no longer parses is left out, and the catalog applies.
fn override_map(rows: Vec<lv_store::PriceOverride>) -> lv_core::PriceOverrides {
    rows.into_iter()
        .map(|row| {
            let prices = row
                .prices
                .as_object()
                .map(|fields| {
                    fields
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), lv_pricing::parse_price(v.as_str()?)?)))
                        .collect()
                })
                .unwrap_or_default();
            ((row.provider, row.model), prices)
        })
        .collect()
}

/// Moves every stored secret to the active key, all or none, and answers how many moved. A value this
/// gateway cannot read stops it, because going on would leave it stranded under a key about to go.
pub async fn rotate_stored_secrets(state: &AppState) -> Result<u64, String> {
    let (Some(store), Some(keyring)) = (&state.store, &state.keyring) else {
        return Err("this needs a database and `auth.key_pepper` or `secrets`".into());
    };
    let actor = Actor { kind: "operator", id: "rotate-secrets".into(), request_id: None, if_match: None };
    store
        .rewrap_secrets(&actor, |kind, id, data| {
            let context = match kind {
                RewrapKind::TeamModel => format!("team_model:{id}"),
                RewrapKind::SsoProvider => sso_context(id),
                RewrapKind::CacheSettings => CACHE_SETTINGS_CONTEXT.to_string(),
                RewrapKind::Credential => credential_context(id.parse().ok()?),
                RewrapKind::StoredModel => stored_model_context(id.parse().ok()?),
                RewrapKind::Guardrail => crate::guardrails::guardrail_context(id.parse().ok()?),
                RewrapKind::GuardrailSubmission => crate::guardrails::submission_context(id.parse().ok()?),
                RewrapKind::AlertRule => crate::alerts::webhooks_context(id.parse().ok()?),
                RewrapKind::LogDestination => match id.parse() {
                    Ok(id) => crate::exports::destination_context(id),
                    Err(_) => return None,
                },
            };
            keyring.rewrap(&context, data)
        })
        .await
        .map_err(|e| e.to_string())
}

/// Gives a new user what the deployment says every user starts with. A failure leaves the user
/// without those defaults, which an administrator can see and fix, rather than failing their sign-in.
pub(crate) async fn apply_user_defaults(state: &AppState, actor: &Actor, user: Uuid) {
    let (Some(store), defaults) = (&state.store, &state.default_user) else {
        return;
    };
    if defaults.models.is_empty()
        && defaults.organizations.is_empty()
        && defaults.teams.is_empty()
        && defaults.grants.is_empty()
    {
        return;
    }
    let ids = |list: &[String]| list.iter().filter_map(|id| id.parse().ok()).collect::<Vec<Uuid>>();
    let grants: Vec<(String, String, Option<Uuid>)> = defaults
        .grants
        .iter()
        .map(|g| (g.role.clone(), g.scope_type.clone(), g.scope_id.as_deref().and_then(|id| id.parse().ok())))
        .collect();
    let applied = store
        .apply_user_defaults(
            actor,
            user,
            &defaults.models,
            &ids(&defaults.organizations),
            &ids(&defaults.teams),
            &grants,
        )
        .await;
    if let Err(e) = applied {
        tracing::error!(error = %e, %user, "cannot apply auth.default_user to a new user");
    }
}
