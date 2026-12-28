//! Where request logs go: destinations for every request, or an organization's or a team's own,
//! what each has delivered, testing one, which a key's requests reach, and leaving keys and teams
//! out of exports altogether. Destinations from the configuration file are shown and tested here but
//! changed there.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use lv_config::DestinationConfig;
use lv_observability::{DestinationStats, LogEvent, Owner};
use lv_store::{NewLogDestination, Store, StoredLogDestination, UsageEvent};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ApiResult, Principal, Problem, Res,
    cache::{HIDDEN, without_credentials},
    created,
    keys::key_res,
    no_content, ok,
};
use crate::{
    AppState,
    exports::{destination_context, exporter_for, file_id, open_stored, owner_of, tenant_may_send},
};

type St = State<Arc<AppState>>;

/// A webhook's URL as it may be shown: its origin only, since some services put the token in the path.
fn origin_only(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) => {
            let origin = parsed.origin().ascii_serialization();
            if parsed.path() == "/" && parsed.query().is_none() {
                origin
            } else {
                format!("{origin}/… (path hidden)")
            }
        }
        Err(_) => HIDDEN.to_string(),
    }
}

/// Settings as they may be shown and audited: every key, token, secret and header value hidden.
pub(crate) fn redacted(d: &DestinationConfig) -> Value {
    let mut out = serde_json::to_value(d).unwrap_or(Value::Null);
    let hide = |value: &mut Value, fields: &[&str]| {
        for field in fields {
            if let Some(v) = value.get_mut(*field).filter(|v| !v.is_null()) {
                *v = Value::String(HIDDEN.into());
            }
        }
    };
    let headers = |h: &std::collections::BTreeMap<String, String>| -> Value {
        h.keys().map(|name| (name.clone(), Value::String(HIDDEN.into()))).collect::<serde_json::Map<_, _>>().into()
    };
    if let Some(w) = &d.webhook {
        out["webhook"]["url"] = Value::String(origin_only(&w.url));
        out["webhook"]["headers"] = headers(&w.headers);
        hide(&mut out["webhook"], &["signing_secret"]);
    }
    if let Some(o) = &d.otlp {
        out["otlp"]["endpoint"] = Value::String(without_credentials(&o.endpoint));
        out["otlp"]["headers"] = headers(&o.headers);
    }
    if d.s3.is_some() {
        hide(&mut out["s3"], &["secret_access_key", "session_token"]);
    }
    if d.azure.is_some() {
        hide(&mut out["azure"], &["access_key", "sas_token"]);
    }
    if let Some(l) = &d.langfuse {
        out["langfuse"]["host"] = Value::String(without_credentials(&l.host));
        hide(&mut out["langfuse"], &["secret_key"]);
    }
    if let Some(l) = &d.langsmith {
        out["langsmith"]["endpoint"] = Value::String(without_credentials(&l.endpoint));
        hide(&mut out["langsmith"], &["api_key"]);
    }
    if let Some(dd) = &d.datadog {
        if let Some(endpoint) = &dd.endpoint {
            out["datadog"]["endpoint"] = Value::String(without_credentials(endpoint));
        }
        hide(&mut out["datadog"], &["api_key"]);
    }
    out
}

fn res_of(owner: Owner, row: Option<&StoredLogDestination>) -> Res {
    match owner {
        Owner::Instance => Res::Instance,
        Owner::Organization(org) => Res::Org(org),
        Owner::Team(team) => Res::Team { org: row.and_then(|r| r.organization_id), team },
    }
}

fn status(stats: Option<&DestinationStats>, backlog: Option<u64>) -> Value {
    json!({
        "delivered": stats.map_or(0, |s| s.delivered),
        "dead_lettered": stats.map_or(0, |s| s.dead_lettered),
        "failed_attempts": stats.map_or(0, |s| s.failed_attempts),
        "dropped": stats.map_or(0, |s| s.dropped),
        "last_error": stats.and_then(|s| s.last_error.clone()),
        "last_delivered_at": stats.and_then(|s| s.last_delivered_at),
        "running": stats.is_some(),
        "backlog": backlog,
    })
}

fn stats_of(st: &AppState, id: &str) -> Option<DestinationStats> {
    st.exports.as_ref()?.stats().into_iter().find(|s| s.id == id)
}

fn stored_view(st: &AppState, row: &StoredLogDestination, backlog: Option<u64>) -> Value {
    let settings = open_stored(st, row).map(|d| redacted(&d));
    json!({
        "id": row.id.to_string(),
        "source": "runtime",
        "owner_type": row.owner_type,
        "owner_id": row.owner_id,
        "name": row.name,
        "kind": row.kind,
        "enabled": row.enabled,
        "settings": settings,
        "created_by": row.created_by,
        "created_at": row.created_at,
        "updated_by": row.updated_by,
        "updated_at": row.updated_at,
        "status": status(stats_of(st, &row.id.to_string()).as_ref(), backlog),
        // Counts are this instance's; the backlog is everyone's.
        "status_from": "this instance",
    })
}

fn file_view(st: &AppState, d: &DestinationConfig, backlog: Option<u64>) -> Value {
    let id = file_id(&d.name);
    json!({
        "id": id,
        "source": "file",
        "owner_type": "instance",
        "owner_id": null,
        "name": d.name,
        "kind": d.kind,
        "enabled": d.enabled,
        "settings": redacted(d),
        "status": status(stats_of(st, &id).as_ref(), backlog),
        "status_from": "this instance",
    })
}

fn hub_needed(st: &AppState) -> Result<&lv_observability::ExportHub, Problem> {
    st.exports.as_deref().ok_or_else(|| Problem::invalid("log exports need a database"))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DestinationBody {
    /// `instance` (every request), `organization` or `team`. Left out on a replacement, which keeps
    /// the owner.
    owner_type: Option<String>,
    owner_id: Option<Uuid>,
    /// As in `exports.destinations` in the configuration file: `name`, `kind` (`webhook`, `otlp`,
    /// `s3`, `azure`, `langfuse`, `langsmith` or `datadog`), the section for that kind, `enabled`, `include_bodies`, `redact_identities`.
    destination: Value,
}

/// Who a new destination belongs to, and where its row is placed so that those who can see the
/// owner can see it.
async fn owner_from(
    s: &Store,
    owner_type: Option<&str>,
    owner_id: Option<Uuid>,
) -> Result<(Owner, Res, (Option<Uuid>, Option<Uuid>)), Problem> {
    match (owner_type, owner_id) {
        (Some("instance"), None) | (None, None) => Ok((Owner::Instance, Res::Instance, (None, None))),
        (Some("organization"), Some(id)) => {
            let org = s.get_org(id).await?;
            Ok((Owner::Organization(org.id), Res::Org(org.id), (Some(org.id), None)))
        }
        (Some("team"), Some(id)) => {
            let team = s.get_team(id).await?;
            Ok((
                Owner::Team(team.id),
                Res::Team { org: team.organization_id, team: team.id },
                (team.organization_id, Some(team.id)),
            ))
        }
        _ => Err(Problem::invalid(
            "`owner_type` is instance (without `owner_id`), organization or team (with `owner_id`)",
        )),
    }
}

/// Checks a destination as its owner would have it, answering what to seal.
fn checked(st: &AppState, p: &Principal, owner: Owner, res: Res, body: Value) -> Result<DestinationConfig, Problem> {
    let d: DestinationConfig =
        serde_json::from_value(body).map_err(|e| Problem::invalid(format!("`destination`: {e}")))?;
    let mut problems = Vec::new();
    d.problems("destination", &mut problems);
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    let tenant = owner != Owner::Instance;
    if tenant && !tenant_may_send(&st.exports_config, &d) {
        return Err(Problem::invalid(
            "an organization's or a team's destination must be at an address in `exports.allowed_destinations`",
        ));
    }
    if d.include_bodies && !p.has("requests.bodies:read", res) {
        return Err(Problem::forbidden("send what requests said (requests.bodies:read)"));
    }
    exporter_for(&d, tenant).map_err(Problem::invalid)?;
    Ok(d)
}

fn sealed(st: &AppState, id: Uuid, d: &DestinationConfig) -> Result<Vec<u8>, Problem> {
    let keyring = st
        .keyring
        .as_ref()
        .ok_or_else(|| Problem::invalid("storing a destination needs `auth.key_pepper` or `secrets`"))?;
    let plain = serde_json::to_vec(d).map_err(|_| Problem::invalid("cannot store this destination"))?;
    keyring.seal(&destination_context(id), &plain).ok_or_else(|| Problem::invalid("cannot seal this destination"))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<DestinationBody>) -> ApiResult {
    let s = p.db()?;
    hub_needed(&st)?;
    let (owner, res, place) = owner_from(s, b.owner_type.as_deref(), b.owner_id).await?;
    p.require("logs:write", "logs:read", res)?;
    let d = checked(&st, &p, owner, res, b.destination)?;
    if owner == Owner::Instance && st.exports_config.destinations.iter().any(|f| f.name == d.name) {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "the configuration file already has a destination by that name",
        ));
    }
    let id = Uuid::now_v7();
    let new = NewLogDestination {
        id,
        owner_type: match owner {
            Owner::Instance => "instance",
            Owner::Organization(_) => "organization",
            Owner::Team(_) => "team",
        }
        .into(),
        owner_id: match owner {
            Owner::Instance => None,
            Owner::Organization(id) | Owner::Team(id) => Some(id),
        },
        name: d.name.clone(),
        kind: serde_json::to_value(d.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
        enabled: d.enabled,
        sealed: sealed(&st, id, &d)?,
        organization_id: place.0,
        team_id: place.1,
        summary: redacted(&d),
    };
    let row = s.create_log_destination(&p.actor(), &new).await?;
    crate::exports::refresh(&st).await;
    created(stored_view(&st, &row, None))
}

/// A stored destination this caller may see, and where it is.
async fn visible(
    s: &Store,
    p: &Principal,
    id: Uuid,
    perm: &str,
) -> Result<(StoredLogDestination, Owner, Res), Problem> {
    let row = s.log_destination(id).await?.ok_or_else(Problem::not_found)?;
    let owner = owner_of(&row).ok_or_else(Problem::not_found)?;
    let res = res_of(owner, Some(&row));
    p.require(perm, "logs:read", res)?;
    Ok((row, owner, res))
}

fn uuid_or_404(id: &str) -> Result<Uuid, Problem> {
    id.parse().map_err(|_| Problem::not_found())
}

pub(crate) async fn get(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    let backlog = match &st.exports {
        Some(hub) => hub.backlog().await,
        None => Default::default(),
    };
    if let Some(name) = id.strip_prefix("file-") {
        p.require("logs:read", "logs:read", Res::Instance)?;
        let d = st.exports_config.destinations.iter().find(|d| d.name == name).ok_or_else(Problem::not_found)?;
        return ok(file_view(&st, d, backlog.get(&id).copied()));
    }
    let s = p.db()?;
    let (row, _, _) = visible(s, &p, uuid_or_404(&id)?, "logs:read").await?;
    ok(stored_view(&st, &row, backlog.get(&id).copied()))
}

pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    if !p.key_allows("logs:read") {
        return Err(Problem::forbidden("read log destinations with this key"));
    }
    let backlog = match &st.exports {
        Some(hub) => hub.backlog().await,
        None => Default::default(),
    };
    let mut data = Vec::new();
    if p.has("logs:read", Res::Instance) {
        for d in &st.exports_config.destinations {
            data.push(file_view(&st, d, backlog.get(&file_id(&d.name)).copied()));
        }
    }
    if let Ok(s) = p.db() {
        for row in s.list_log_destinations().await? {
            let Some(owner) = owner_of(&row) else { continue };
            if p.has("logs:read", res_of(owner, Some(&row))) {
                data.push(stored_view(&st, &row, backlog.get(&row.id.to_string()).copied()));
            }
        }
    }
    ok(json!({ "data": data }))
}

pub(crate) async fn replace(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<DestinationBody>,
) -> ApiResult {
    if id.starts_with("file-") {
        return Err(Problem::invalid("a destination from the configuration file is changed there"));
    }
    let s = p.db()?;
    let (row, owner, res) = visible(s, &p, uuid_or_404(&id)?, "logs:write").await?;
    if b.owner_type.is_some() || b.owner_id.is_some() {
        return Err(Problem::invalid("a destination's owner cannot change; create another"));
    }
    let d = checked(&st, &p, owner, res, b.destination)?;
    let new = NewLogDestination {
        id: row.id,
        owner_type: row.owner_type.clone(),
        owner_id: row.owner_id,
        name: d.name.clone(),
        kind: serde_json::to_value(d.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
        enabled: d.enabled,
        sealed: sealed(&st, row.id, &d)?,
        organization_id: row.organization_id,
        team_id: row.team_id,
        summary: redacted(&d),
    };
    let row = s.replace_log_destination(&p.actor(), row.id, &new).await?.ok_or_else(Problem::not_found)?;
    crate::exports::refresh(&st).await;
    ok(stored_view(&st, &row, None))
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    if id.starts_with("file-") {
        return Err(Problem::invalid("a destination from the configuration file is removed there"));
    }
    let s = p.db()?;
    let (row, _, _) = visible(s, &p, uuid_or_404(&id)?, "logs:write").await?;
    if !s.delete_log_destination(&p.actor(), row.id).await? {
        return Err(Problem::not_found());
    }
    crate::exports::refresh(&st).await;
    if let Some(hub) = &st.exports {
        hub.forget(&row.id.to_string()).await;
    }
    no_content()
}

/// Sends one made-up request, marked `"test": true`, and says how it went.
async fn try_one(d: &DestinationConfig, tenant: bool) -> Value {
    let exporter = match exporter_for(d, tenant) {
        Ok(exporter) => exporter,
        Err(e) => return json!({ "delivered": false, "error": e }),
    };
    match exporter.export(&[LogEvent::test_event()]).await {
        Ok(()) => json!({ "delivered": true }),
        Err(e) => json!({ "delivered": false, "error": e.message, "retryable": e.retryable }),
    }
}

pub(crate) async fn test(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    if let Some(name) = id.strip_prefix("file-") {
        p.require("logs:write", "logs:read", Res::Instance)?;
        let d = st.exports_config.destinations.iter().find(|d| d.name == name).ok_or_else(Problem::not_found)?;
        return ok(try_one(d, false).await);
    }
    let s = p.db()?;
    let (row, owner, _) = visible(s, &p, uuid_or_404(&id)?, "logs:write").await?;
    let d = open_stored(&st, &row).ok_or_else(|| Problem::invalid("cannot read this destination's settings"))?;
    ok(try_one(&d, owner != Owner::Instance).await)
}

/// Which destinations a key's requests reach, of those this caller may see.
async fn key_destinations(st: &AppState, p: &Principal, id: Uuid) -> Result<(Value, Vec<(String, Owner)>), Problem> {
    let s = p.db()?;
    let key = s.get_key(id).await?;
    let res = key_res(&key);
    p.require("logs:read", "logs:read", res)?;
    let hub = hub_needed(st)?;
    let left_out = hub.left_out();
    let as_sent = UsageEvent {
        api_key_id: Some(key.id),
        team_id: key.team_id,
        organization_id: key.organization_id,
        ..Default::default()
    };
    let excluded = left_out.keys.contains(&key.id) || key.team_id.is_some_and(|t| left_out.teams.contains(&t));
    let mut reached = Vec::new();
    if !excluded {
        for d in hub.destinations() {
            let owner_res = match d.owner {
                Owner::Instance => Res::Instance,
                Owner::Organization(org) => Res::Org(org),
                Owner::Team(team) => Res::Team { org: key.organization_id, team },
            };
            if d.wants(&as_sent) && p.has("logs:read", owner_res) {
                reached.push((d.id.clone(), d.owner, d.name.clone(), d.exporter.kind()));
            }
        }
    }
    reached.sort_by(|a, b| a.0.cmp(&b.0));
    let view = json!({
        "key_id": key.id,
        "excluded": excluded,
        "destinations": reached.iter().map(|(id, _, name, kind)| json!({"id": id, "name": name, "kind": kind})).collect::<Vec<_>>(),
    });
    Ok((view, reached.into_iter().map(|(id, owner, _, _)| (id, owner)).collect()))
}

pub(crate) async fn for_key(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let (view, _) = key_destinations(&st, &p, id).await?;
    ok(view)
}

/// Tests every destination a key's requests reach that this caller may change.
pub(crate) async fn test_for_key(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let (mut view, reached) = key_destinations(&st, &p, id).await?;
    let s = p.db()?;
    let mut results = Vec::new();
    for (destination, owner) in reached {
        // Only where this caller could change the destination: a test sends to it.
        let d = if let Some(name) = destination.strip_prefix("file-") {
            p.has("logs:write", Res::Instance)
                .then(|| st.exports_config.destinations.iter().find(|d| d.name == name).cloned())
                .flatten()
        } else {
            match s.log_destination(uuid_or_404(&destination)?).await? {
                Some(row) if p.has("logs:write", res_of(owner, Some(&row))) => open_stored(&st, &row),
                _ => None,
            }
        };
        let result = match d {
            Some(d) => try_one(&d, owner != Owner::Instance).await,
            None => json!({ "skipped": "testing this destination needs logs:write" }),
        };
        results.push(json!({ "id": destination, "result": result }));
    }
    view["tests"] = Value::Array(results);
    ok(view)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ExclusionPath {
    /// `key` or `team`.
    kind: String,
    id: Uuid,
}

pub(crate) async fn list_exclusions(p: Principal) -> ApiResult {
    p.require("logs:read", "logs:read", Res::Instance)?;
    let (keys, teams) = p.db()?.not_exported().await?;
    ok(json!({ "keys": keys, "teams": teams }))
}

async fn set_exclusion(st: &AppState, p: &Principal, path: ExclusionPath, excluded: bool) -> ApiResult {
    // Only an instance administrator: a destination for every request is theirs to keep.
    p.require("logs:write", "logs:read", Res::Instance)?;
    if !["key", "team"].contains(&path.kind.as_str()) {
        return Err(Problem::invalid("`key` or `team`"));
    }
    if !p.db()?.set_not_exported(&p.actor(), &path.kind, path.id, excluded).await? {
        return Err(Problem::not_found());
    }
    crate::exports::refresh(st).await;
    no_content()
}

pub(crate) async fn exclude(State(st): St, p: Principal, Path(path): Path<ExclusionPath>) -> ApiResult {
    set_exclusion(&st, &p, path, true).await
}

pub(crate) async fn include(State(st): St, p: Principal, Path(path): Path<ExclusionPath>) -> ApiResult {
    set_exclusion(&st, &p, path, false).await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn destinations_are_shown_without_secrets() {
        let webhook = DestinationConfig {
            name: "w".into(),
            webhook: Some(lv_config::WebhookConfig {
                url: "https://hooks.example.com/services/T000/B000/XXXXSECRETPATH?token=QUERYSECRET".into(),
                headers: BTreeMap::from([("authorization".to_string(), "Bearer HEADERSECRET".to_string())]),
                signing_secret: Some("SIGNINGSECRET-0123".into()),
            }),
            ..Default::default()
        };
        let otlp = DestinationConfig {
            name: "o".into(),
            kind: lv_config::DestinationKind::Otlp,
            otlp: Some(lv_config::OtlpConfig {
                endpoint: "https://user:URLPASSWORD@otel.example.com:4318/?key=OTLPQUERY".into(),
                headers: BTreeMap::from([("x-api-key".to_string(), "OTLPHEADER".to_string())]),
            }),
            ..Default::default()
        };
        let s3 = DestinationConfig {
            name: "s".into(),
            kind: lv_config::DestinationKind::S3,
            s3: Some(lv_config::S3Config {
                bucket: "b".into(),
                region: "r".into(),
                access_key_id: Some("AKIAVISIBLE".into()),
                secret_access_key: Some("S3SECRET".into()),
                session_token: Some("S3TOKEN".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let azure = DestinationConfig {
            name: "a".into(),
            kind: lv_config::DestinationKind::Azure,
            azure: Some(lv_config::AzureBlobConfig {
                account: "acct".into(),
                container: "c".into(),
                access_key: Some("AZUREKEY".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let sas = DestinationConfig {
            azure: Some(lv_config::AzureBlobConfig {
                access_key: None,
                sas_token: Some("sig=AZURESAS".into()),
                ..azure.azure.clone().unwrap()
            }),
            ..azure.clone()
        };
        let langfuse = DestinationConfig {
            name: "lf".into(),
            kind: lv_config::DestinationKind::Langfuse,
            langfuse: Some(lv_config::LangfuseConfig {
                public_key: "pk-lf-visible".into(),
                secret_key: "LANGFUSESECRET".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let langsmith = DestinationConfig {
            name: "ls".into(),
            kind: lv_config::DestinationKind::Langsmith,
            langsmith: Some(lv_config::LangsmithConfig { api_key: "LANGSMITHKEY".into(), ..Default::default() }),
            ..Default::default()
        };
        let datadog = DestinationConfig {
            name: "dd".into(),
            kind: lv_config::DestinationKind::Datadog,
            datadog: Some(lv_config::DatadogConfig {
                api_key: "DATADOGKEY".into(),
                endpoint: Some("https://agent:DDURLPASSWORD@dd.example.com".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let text = [webhook, otlp, s3, azure, sas, langfuse, langsmith, datadog]
            .iter()
            .map(|d| redacted(d).to_string())
            .collect::<String>();
        assert!(text.contains("pk-lf-visible"), "a public key is shown");
        for secret in [
            "XXXXSECRETPATH",
            "QUERYSECRET",
            "HEADERSECRET",
            "SIGNINGSECRET",
            "URLPASSWORD",
            "OTLPQUERY",
            "OTLPHEADER",
            "S3SECRET",
            "S3TOKEN",
            "AZUREKEY",
            "AZURESAS",
            "LANGFUSESECRET",
            "LANGSMITHKEY",
            "DATADOGKEY",
            "DDURLPASSWORD",
        ] {
            assert!(!text.contains(secret), "{secret} shown: {text}");
        }
        for shown in
            ["https://hooks.example.com", "authorization", "x-api-key", "otel.example.com", "AKIAVISIBLE", "acct"]
        {
            assert!(text.contains(shown), "{shown} missing: {text}");
        }
    }
}
