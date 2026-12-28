//! Guardrails and what they are attached to. Instance administrators add guardrails, since each
//! one is a service the gateway sends request text to; anyone who may read guardrails sees which
//! exist (credentials hidden), and organizations' and teams' administrators attach them to what is
//! theirs. Guardrails from the configuration file are shown and tested here but changed there.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use lv_config::GuardrailConfig;
use lv_guardrails::{CheckContext, CheckRequest, Phase, Text};
use lv_store::{GuardrailAttachment, NewGuardrailAttachment};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, cache::HIDDEN, created, keys::key_res, no_content, ok};
use crate::{
    AppState,
    guardrails::{guardrail_context, open_stored},
};

type St = State<Arc<AppState>>;

/// Settings as they may be shown and audited: header values and the signing secret hidden, and
/// the URL's path, which some services put a token in.
pub(crate) fn redacted(g: &GuardrailConfig) -> Value {
    let mut out = serde_json::to_value(g).unwrap_or(Value::Null);
    out["headers"] =
        g.headers.keys().map(|k| (k.clone(), Value::String(HIDDEN.into()))).collect::<serde_json::Map<_, _>>().into();
    if g.signing_secret.is_some() {
        out["signing_secret"] = Value::String(HIDDEN.into());
    }
    if let Ok(url) = reqwest::Url::parse(&g.url)
        && (url.path() != "/" || url.query().is_some())
    {
        out["url"] = Value::String(format!("{}/… (path hidden)", url.origin().ascii_serialization()));
    }
    out
}

pub(crate) fn may_read_some(p: &Principal) -> Result<(), Problem> {
    let v = p.visibility("guardrails:read");
    if v.all || !v.org_ids.is_empty() || !v.team_ids.is_empty() || !v.project_ids.is_empty() {
        Ok(())
    } else {
        Err(Problem::forbidden("read guardrails"))
    }
}

fn view(st: &AppState, id: &str, config: &GuardrailConfig, source: &str, enabled: bool) -> Value {
    let mut out = redacted(config);
    out["id"] = json!(id);
    out["source"] = json!(source);
    out["enabled"] = json!(enabled);
    let in_use = st.guardrails.as_ref().and_then(|r| r.get(&config.name));
    out["breaker_open"] = json!(in_use.as_ref().is_some_and(|g| g.breaker_open()));
    out
}

pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    may_read_some(&p)?;
    let mut data: Vec<Value> =
        st.guardrails_config.iter().map(|g| view(&st, &format!("file-{}", g.name), g, "file", g.enabled)).collect();
    // Stored ones are read as the system: a tenant administrator sees which exist, not their secrets.
    if let Some(store) = &st.store {
        for row in store.list_guardrails().await? {
            match open_stored(&st, &row) {
                Some(config) => data.push(view(&st, &row.id.to_string(), &config, "api", row.enabled)),
                None => data.push(
                    json!({"id": row.id, "name": row.name, "source": "api", "error": "its settings cannot be read"}),
                ),
            }
        }
    }
    ok(json!({ "data": data }))
}

fn checked(st: &AppState, body: Value, keep_name: Option<&str>) -> Result<GuardrailConfig, Problem> {
    let g: GuardrailConfig = serde_json::from_value(body).map_err(|e| Problem::invalid(e.to_string()))?;
    let mut problems = Vec::new();
    g.problems("guardrail", &mut problems);
    if !problems.is_empty() {
        return Err(Problem::invalid(problems.join("; ")));
    }
    if keep_name.is_some_and(|name| name != g.name) {
        return Err(Problem::invalid("a guardrail's name cannot change, since attachments use it; add another"));
    }
    if keep_name.is_none() && st.guardrails_config.iter().any(|f| f.name == g.name) {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "the configuration file already has a guardrail by that name",
        ));
    }
    Ok(g)
}

fn sealed(st: &AppState, id: Uuid, g: &GuardrailConfig) -> Result<Vec<u8>, Problem> {
    let keyring = st.keyring.as_ref().ok_or_else(|| Problem::invalid("storing guardrails needs `auth.key_pepper`"))?;
    let plain = serde_json::to_vec(g).map_err(|e| Problem::invalid(e.to_string()))?;
    keyring.seal(&guardrail_context(id), &plain).ok_or_else(|| Problem::invalid("cannot seal this guardrail"))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(body): Json<Value>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let g = checked(&st, body, None)?;
    let id = Uuid::now_v7();
    let row =
        p.db()?.create_guardrail(&p.actor(), id, &g.name, g.enabled, &sealed(&st, id, &g)?, &redacted(&g)).await?;
    crate::guardrails::refresh(&st).await;
    created(view(&st, &row.id.to_string(), &g, "api", row.enabled))
}

fn stored_id(id: &str) -> Result<Uuid, Problem> {
    if id.starts_with("file-") {
        return Err(Problem::invalid("a guardrail from the configuration file is changed there"));
    }
    Uuid::parse_str(id).map_err(|_| Problem::not_found())
}

pub(crate) async fn get(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    may_read_some(&p)?;
    if let Some(name) = id.strip_prefix("file-") {
        let g = st.guardrails_config.iter().find(|g| g.name == name).ok_or_else(Problem::not_found)?;
        return ok(view(&st, &id, g, "file", g.enabled));
    }
    let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
    let row = store.guardrail(stored_id(&id)?).await?.ok_or_else(Problem::not_found)?;
    let g = open_stored(&st, &row).ok_or_else(|| Problem::invalid("its settings cannot be read"))?;
    ok(view(&st, &id, &g, "api", row.enabled))
}

pub(crate) async fn replace(State(st): St, p: Principal, Path(id): Path<String>, Json(body): Json<Value>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let id = stored_id(&id)?;
    let s = p.db()?;
    let row = s.guardrail(id).await?.ok_or_else(Problem::not_found)?;
    let g = checked(&st, body, Some(&row.name))?;
    let row = s
        .replace_guardrail(&p.actor(), id, g.enabled, &sealed(&st, id, &g)?, &redacted(&g))
        .await?
        .ok_or_else(Problem::not_found)?;
    crate::guardrails::refresh(&st).await;
    ok(view(&st, &row.id.to_string(), &g, "api", row.enabled))
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    if !p.db()?.delete_guardrail(&p.actor(), stored_id(&id)?).await? {
        return Err(Problem::not_found());
    }
    crate::guardrails::refresh(&st).await;
    no_content()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestBody {
    /// The text to look at, as a user's message.
    text: String,
    /// `pre_call` (the default), `during_call` or `post_call`.
    #[serde(default)]
    phase: Option<String>,
}

/// Sends one made-up text to a guardrail in use now, and says what it answered and how long it took.
pub(crate) async fn test(State(st): St, p: Principal, Path(id): Path<String>, Json(b): Json<TestBody>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let name = match id.strip_prefix("file-") {
        Some(name) => name.to_string(),
        None => {
            let store = st.store.as_ref().ok_or_else(Problem::not_found)?;
            store.guardrail(stored_id(&id)?).await?.ok_or_else(Problem::not_found)?.name
        }
    };
    let g = st
        .guardrails
        .as_ref()
        .and_then(|r| r.get(&name))
        .ok_or_else(|| Problem::invalid("this guardrail is not in use (is it enabled?)"))?;
    let phase: Phase = match b.phase {
        None => Phase::PreCall,
        Some(p) => serde_json::from_value(json!(p))
            .map_err(|_| Problem::invalid("`phase` is pre_call, during_call or post_call"))?,
    };
    let request = CheckRequest {
        schema: lv_guardrails::SCHEMA.into(),
        phase,
        streaming: false,
        texts: vec![Text { role: "user".into(), text: b.text }],
        tools: vec![],
        context: CheckContext {
            request_id: Uuid::now_v7().to_string(),
            call_type: "test".into(),
            ..Default::default()
        },
    };
    let started = std::time::Instant::now();
    let outcome = g.check(&request).await;
    let ms = started.elapsed().as_millis() as u64;
    ok(match outcome {
        Ok((verdict, cached)) => json!({ "verdict": verdict, "cached": cached, "ms": ms }),
        Err(e) => json!({ "error": e.describe(), "ms": ms, "on_error": g.config.on_error }),
    })
}

/// What kinds of guardrail there are and how each is set up, for choosing one: built in, or a
/// third party's service behind the webhook contract.
pub(crate) async fn catalog(p: Principal) -> ApiResult {
    may_read_some(&p)?;
    let common = json!({
        "phases": {"type": "array", "items": ["pre_call", "during_call", "post_call"], "default": ["pre_call"]},
        "default_on": {"type": "boolean", "default": false, "about": "Applies to every request"},
        "models": {"type": "array", "items": "model group, may end in *", "about": "Applies to requests for these models"},
        "stream_mode": {"type": "string", "items": ["cut_off", "hold"], "default": "cut_off"},
        "stream_window_chars": {"type": "integer", "default": 500},
    });
    ok(json!({
        "kinds": [
            {
                "kind": "builtin",
                "title": "Built in",
                "about": "Checks inside the gateway, with no network call. Answers in microseconds and never times out.",
                "added_time": "microseconds",
                "settings": {
                    "common": common,
                    "builtin": {
                        "pii": {
                            "about": "Personal data, found by pattern and checksum",
                            "entities": lv_config::PII_ENTITIES,
                            "actions": ["block", "mask"],
                            "masks": {"email": "[EMAIL]", "phone": "[PHONE]", "credit_card": "[CARD]", "iban": "[IBAN]", "us_ssn": "[SSN]", "ip_address": "[IP]"},
                        },
                        "secrets": {
                            "about": "Cloud and API keys (AWS, GitHub, Slack, OpenAI and similar, Google, Stripe), private keys and JWTs",
                            "actions": ["block", "mask"],
                            "masks": {"secret": "[SECRET]"},
                        },
                        "keywords": {
                            "about": "Words or phrases of your own, matched as whole words",
                            "fields": {"words": "array of strings", "case_sensitive": "boolean, default false"},
                            "actions": ["block", "mask"],
                            "masks": {"keyword": "[REDACTED]"},
                        },
                        "tools": {
                            "about": "Which tools a request may declare and an answer may call",
                            "fields": {"allow": "array of tool names; empty allows any not denied", "deny": "array of tool names"},
                            "actions": ["block"],
                        },
                    },
                },
            },
            {
                "kind": "webhook",
                "title": "Third party or your own service",
                "about": "Any service that speaks the guardrail webhook contract: a vendor behind a small adapter, an open-source guardrail, or your own classifier.",
                "added_time": "its answer time, bounded by timeout_ms; nothing when it runs during_call and answers before the model",
                "settings": {
                    "common": common,
                    "webhook": {
                        "url": {"type": "string", "required": true},
                        "headers": {"type": "object", "about": "Sent with every check, kept secret"},
                        "signing_secret": {"type": "string", "about": "Signs each check with x-llmvega-signature"},
                        "timeout_ms": {"type": "integer", "default": 300},
                        "on_error": {"type": "string", "items": ["allow", "block"], "default": "allow"},
                        "cache_ttl_secs": {"type": "integer", "default": 60},
                        "breaker_failures": {"type": "integer", "default": 5},
                        "breaker_window_secs": {"type": "integer", "default": 30},
                        "breaker_cooldown_secs": {"type": "integer", "default": 30},
                    },
                },
                "contract": {
                    "request": {"schema": lv_guardrails::SCHEMA, "phase": "pre_call", "streaming": false, "texts": [{"role": "user", "text": "..."}], "tools": ["..."], "context": {"request_id": "...", "call_type": "chat", "model": "...", "key_id": "...", "team_id": "...", "tags": []}},
                    "responses": [{"action": "allow"}, {"action": "block", "reason": "..."}, {"action": "mask", "texts": ["... or null to leave one as it was"]}],
                },
            },
        ],
    }))
}

// ---------------------------------------------------------------------------------------------
// Attachments
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttachBody {
    /// The guardrail's name.
    guardrail: String,
    /// `key`, `team`, `project` or `organization` (whose administrators may attach), or `model` or
    /// `tag` (instance administrators only).
    target_type: String,
    /// An id, or a model group's name or a tag.
    target_id: String,
}

/// Where a target sits, and so who may attach to it and who may see the attachment.
pub(crate) async fn place_of(
    s: &lv_store::Store,
    kind: &str,
    id: &str,
) -> Result<(Res, Option<Uuid>, Option<Uuid>), Problem> {
    let uuid = || Uuid::parse_str(id).map_err(|_| Problem::invalid("`target_id` is not an id"));
    Ok(match kind {
        "key" => {
            let k = s.get_key(uuid()?).await?;
            (key_res(&k), k.organization_id, k.team_id)
        }
        "team" => {
            let t = s.get_team(uuid()?).await?;
            (Res::Team { org: t.organization_id, team: t.id }, t.organization_id, Some(t.id))
        }
        "project" => {
            let pr = s.get_project(uuid()?).await?;
            let team = s.get_team(pr.team_id).await?;
            (
                Res::Project { org: team.organization_id, team: team.id, project: pr.id },
                team.organization_id,
                Some(team.id),
            )
        }
        "organization" => {
            let o = s.get_org(uuid()?).await?;
            (Res::Org(o.id), Some(o.id), None)
        }
        "model" | "tag" => {
            if id.is_empty() {
                return Err(Problem::invalid("`target_id` is empty"));
            }
            (Res::Instance, None, None)
        }
        _ => return Err(Problem::invalid("`target_type` is key, team, project, organization, model or tag")),
    })
}

pub(crate) async fn list_attachments(p: Principal) -> ApiResult {
    may_read_some(&p)?;
    let rows: Vec<GuardrailAttachment> = p.db()?.list_guardrail_attachments().await?;
    ok(json!({ "data": rows }))
}

pub(crate) async fn attach(State(st): St, p: Principal, Json(b): Json<AttachBody>) -> ApiResult {
    let s = p.db()?;
    let exists = st.guardrails_config.iter().any(|g| g.name == b.guardrail)
        || match &st.store {
            Some(store) => store.list_guardrails().await?.iter().any(|g| g.name == b.guardrail),
            None => false,
        };
    if !exists {
        return Err(Problem::invalid(format!("there is no guardrail named `{}`", b.guardrail)));
    }
    let (res, organization_id, team_id) = place_of(s, &b.target_type, &b.target_id).await?;
    p.require("guardrails:write", "guardrails:read", res)?;
    let row = s
        .attach_guardrail(
            &p.actor(),
            &NewGuardrailAttachment {
                guardrail: b.guardrail,
                target_type: b.target_type,
                target_id: b.target_id,
                organization_id,
                team_id,
            },
        )
        .await?;
    crate::guardrails::refresh(&st).await;
    created(row)
}

pub(crate) async fn detach(State(st): St, p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = s.guardrail_attachment(id).await?.ok_or_else(Problem::not_found)?;
    let res = match place_of(s, &row.target_type, &row.target_id).await {
        Ok((res, _, _)) => res,
        // What it was attached to is gone: whoever could see the attachment's place may remove it.
        Err(_) => match (row.organization_id, row.team_id) {
            (org, Some(team)) => Res::Team { org, team },
            (Some(org), None) => Res::Org(org),
            _ => Res::Instance,
        },
    };
    p.require("guardrails:write", "guardrails:read", res)?;
    if !s.detach_guardrail(&p.actor(), id).await? {
        return Err(Problem::not_found());
    }
    crate::guardrails::refresh(&st).await;
    no_content()
}

// ---------------------------------------------------------------------------------------------
// Teams' submissions
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubmitBody {
    /// The team it is for, the only place it will apply.
    team_id: Uuid,
    /// Its settings, as `POST /admin/v1/guardrails` takes them. It may not be on for every request
    /// nor set for models.
    guardrail: Value,
    /// Why the team wants it, for whoever decides.
    #[serde(default)]
    note: Option<String>,
}

/// Asks for a guardrail of the team's own, which waits for an instance administrator.
pub(crate) async fn submit(State(st): St, p: Principal, Json(b): Json<SubmitBody>) -> ApiResult {
    let s = p.db()?;
    let team = s.get_team(b.team_id).await?;
    p.require("guardrails:write", "guardrails:read", Res::Team { org: team.organization_id, team: team.id })?;
    let g = checked(&st, b.guardrail, None)?;
    if g.default_on || !g.models.is_empty() {
        return Err(Problem::invalid(
            "a team's guardrail applies only where the team attaches it: it may not be on for every request nor set for models",
        ));
    }
    let taken = match &st.store {
        Some(store) => store.list_guardrails().await?.iter().any(|x| x.name == g.name),
        None => false,
    };
    if taken {
        return Err(Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "a guardrail already has that name"));
    }
    let note = b.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
    if note.is_some_and(|n| n.chars().count() > 2000) {
        return Err(Problem::invalid("a note is at most 2000 characters"));
    }
    let keyring = st.keyring.as_ref().ok_or_else(|| Problem::invalid("storing guardrails needs `auth.key_pepper`"))?;
    let id = Uuid::now_v7();
    let plain = serde_json::to_vec(&g).map_err(|e| Problem::invalid(e.to_string()))?;
    let sealed = keyring
        .seal(&crate::guardrails::submission_context(id), &plain)
        .ok_or_else(|| Problem::invalid("cannot seal this guardrail"))?;
    let summary = redacted(&g);
    let new = lv_store::NewGuardrailSubmission {
        id,
        name: &g.name,
        organization_id: team.organization_id,
        team_id: team.id,
        sealed: &sealed,
        summary: &summary,
        note,
    };
    let row = s.submit_guardrail(&p.actor(), &new).await?;
    created(row)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SubmissionsQuery {
    /// `true` for only those waiting.
    pending: Option<bool>,
}

#[derive(Debug, serde::Serialize, JsonSchema)]
pub(crate) struct SubmissionList {
    data: Vec<lv_store::GuardrailSubmission>,
}

/// Those this caller may see: a team's own, or all of them for instance administrators.
pub(crate) async fn list_submissions(
    p: Principal,
    axum::extract::Query(q): axum::extract::Query<SubmissionsQuery>,
) -> ApiResult {
    may_read_some(&p)?;
    ok(SubmissionList { data: p.db()?.list_guardrail_submissions(q.pending.unwrap_or(false)).await? })
}

pub(crate) async fn get_submission(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    may_read_some(&p)?;
    ok(p.db()?.guardrail_submission(id).await?.ok_or_else(Problem::not_found)?)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionBody {
    /// Why; needed to decline.
    #[serde(default)]
    note: Option<String>,
}

/// Adds the guardrail and attaches it to the team. Instance administrators only.
pub(crate) async fn approve(
    State(st): St,
    p: Principal,
    Path(id): Path<Uuid>,
    body: Option<Json<DecisionBody>>,
) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let s = p.db()?;
    let keyring = st.keyring.as_ref().ok_or_else(|| Problem::invalid("storing guardrails needs `auth.key_pepper`"))?;
    let Some(submitted) = s.guardrail_submission_sealed(id).await? else {
        return Err(match s.guardrail_submission(id).await? {
            Some(_) => Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "it is not waiting to be decided"),
            None => Problem::not_found(),
        });
    };
    let plain = keyring
        .open(&crate::guardrails::submission_context(id), &submitted)
        .ok_or_else(|| Problem::invalid("its settings cannot be read (is a key missing from `secrets`?)"))?;
    let g: GuardrailConfig =
        serde_json::from_slice(&plain).map_err(|_| Problem::invalid("its settings cannot be read"))?;
    if st.guardrails_config.iter().any(|f| f.name == g.name) {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "the configuration file now has a guardrail by that name",
        ));
    }
    let guardrail_id = Uuid::now_v7();
    let note = body.and_then(|Json(b)| b.note).map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let row = s
        .approve_guardrail_submission(&p.actor(), id, guardrail_id, &sealed(&st, guardrail_id, &g)?, note.as_deref())
        .await?
        .ok_or_else(|| Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "it is not waiting to be decided"))?;
    crate::guardrails::refresh(&st).await;
    ok(row)
}

/// Turns a submission down, with the reason. Instance administrators only.
pub(crate) async fn decline(p: Principal, Path(id): Path<Uuid>, Json(b): Json<DecisionBody>) -> ApiResult {
    p.require("guardrails:write", "guardrails:read", Res::Instance)?;
    let note = b.note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let Some(note) = note else {
        return Err(Problem::invalid("say why, in `note`, for the team"));
    };
    let row =
        p.db()?.close_guardrail_submission(&p.actor(), id, "declined", Some(&note)).await?.ok_or_else(|| {
            Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "it is not waiting to be decided")
        })?;
    ok(row)
}

/// Withdraws a waiting submission, by the team that made it.
pub(crate) async fn withdraw(p: Principal, Path(id): Path<Uuid>) -> ApiResult {
    let s = p.db()?;
    let row = s.guardrail_submission(id).await?.ok_or_else(Problem::not_found)?;
    p.require("guardrails:write", "guardrails:read", Res::Team { org: row.organization_id, team: row.team_id })?;
    s.close_guardrail_submission(&p.actor(), id, "withdrawn", None)
        .await?
        .ok_or_else(|| Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "it is not waiting to be decided"))?;
    no_content()
}
