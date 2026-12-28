//! Alert rules (by email and webhook) and what was sent. Alerts concern the whole gateway, so only instance
//! administrators see and set them. Rules from the configuration file are shown here but changed
//! there.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_config::{AlertKind, AlertRuleConfig, AlertWebhook};
use lv_store::{AlertRule, NewAlertRule};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiResult, PageQuery, Principal, Problem, Res, created, no_content, ok, paged};
use crate::{AppState, alerts::Rule};

type St = State<Arc<AppState>>;

/// A rule as it is given and shown.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleBody {
    /// Letters, digits, `-` and `_`; unique.
    name: String,
    #[serde(default = "yes")]
    enabled: bool,
    /// Who is mailed: up to 50 addresses. A rule needs an address or a webhook.
    #[serde(default)]
    emails: Vec<String>,
    /// Where alerts are posted: up to 10 of `{url, format}`, `format` being `json` (the default),
    /// `slack`, `teams` or `discord`. Addresses are kept sealed and never shown again. Left out when
    /// a rule is replaced, its webhooks stay as they are.
    #[serde(default)]
    #[schemars(with = "Option<Vec<Value>>")]
    webhooks: Option<Vec<AlertWebhook>>,
    /// What about: `budget_soft_limit`, `budget_exhausted`, `deployment_down`, `model_group_down`,
    /// `failure_spike`, `slow_requests`, `hanging_requests`, `service_down`, `export_failing` and
    /// `daily_report`. Empty means all of them.
    #[serde(default)]
    kinds: Vec<String>,
    /// The same alert, about the same thing, is sent again only after this long while it lasts.
    #[serde(default = "an_hour")]
    repeat_after_mins: u64,
}

fn yes() -> bool {
    true
}

fn an_hour() -> u64 {
    60
}

fn alerts_needed(st: &AppState) -> Result<&crate::alerts::Alerts, Problem> {
    st.alerts.as_deref().ok_or_else(|| {
        Problem::new(axum::http::StatusCode::CONFLICT, "conflict", "alerts need a database or email to be configured")
    })
}

/// `webhooks` sealed for the rule `id`, or `None` for none.
fn sealed(st: &AppState, id: Uuid, webhooks: &[AlertWebhook]) -> Result<Option<Vec<u8>>, Problem> {
    if webhooks.is_empty() {
        return Ok(None);
    }
    let keyring = st
        .keyring
        .as_ref()
        .ok_or_else(|| Problem::invalid("keeping webhook addresses needs `auth.key_pepper` or `secrets`"))?;
    let plain = serde_json::to_vec(webhooks).map_err(|_| Problem::invalid("cannot keep these webhooks"))?;
    keyring
        .seal(&crate::alerts::webhooks_context(id), &plain)
        .map(Some)
        .ok_or_else(|| Problem::invalid("cannot keep these webhooks"))
}

/// Checks a rule for `id`; `kept` are the webhooks it keeps when the body leaves them out.
fn checked(st: &AppState, id: Uuid, b: RuleBody, kept: Vec<AlertWebhook>) -> Result<NewAlertRule, Problem> {
    if !b.emails.is_empty() && st.mailer.is_none() {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "email is not configured (`email` and `server.public_url`), so alerts can only go to webhooks",
        ));
    }
    let mut kinds = Vec::new();
    for kind in &b.kinds {
        kinds.push(AlertKind::parse(kind).ok_or_else(|| Problem::invalid(format!("`{kind}` is not a kind of alert")))?);
    }
    let config = AlertRuleConfig {
        name: b.name,
        enabled: b.enabled,
        emails: b.emails,
        webhooks: b.webhooks.unwrap_or(kept),
        kinds,
        repeat_after_mins: b.repeat_after_mins,
    };
    let mut problems = Vec::new();
    config.problems("rule", &mut problems);
    if let Some(first) = problems.into_iter().next() {
        return Err(Problem::invalid(first));
    }
    if st.alerts.as_ref().is_some_and(|a| a.rules().iter().any(|r| r.id == format!("file-{}", config.name))) {
        return Err(Problem::new(
            axum::http::StatusCode::CONFLICT,
            "conflict",
            "the configuration file already has a rule by that name",
        ));
    }
    let mut kinds: Vec<String> = config.kinds.iter().map(|k| k.as_str().to_string()).collect();
    kinds.sort();
    kinds.dedup();
    Ok(NewAlertRule {
        webhooks: sealed(st, id, &config.webhooks)?,
        name: config.name,
        enabled: config.enabled,
        emails: config.emails,
        kinds,
        repeat_after_mins: config.repeat_after_mins as i32,
    })
}

/// Webhooks as shown: their format and host, never their address.
fn shown_webhooks(hooks: &[AlertWebhook]) -> Value {
    hooks.iter().map(|w| json!({"format": w.format, "host": crate::alerts::webhook_host(&w.url)})).collect()
}

fn view(st: &AppState, rule: &AlertRule) -> Value {
    let mut out = serde_json::to_value(rule).unwrap_or(Value::Null);
    out["webhooks"] = shown_webhooks(&crate::alerts::stored_webhooks(rule, st.keyring.as_ref()));
    out["source"] = json!("api");
    out
}

fn file_view(rule: &Rule) -> Value {
    json!({
        "id": rule.id,
        "name": rule.name,
        "enabled": true,
        "emails": rule.emails,
        "webhooks": shown_webhooks(&rule.webhooks),
        "kinds": rule.kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        "repeat_after_mins": rule.repeat_after_mins,
        "source": "file",
    })
}

pub(crate) async fn list(State(st): St, p: Principal) -> ApiResult {
    p.require("alerts:read", "alerts:read", Res::Instance)?;
    let stored = p.db()?.list_alert_rules().await?;
    let mut data: Vec<Value> = match &st.alerts {
        // Those from the file, with `budgets.alert_emails` among them.
        Some(alerts) => alerts.rules().iter().filter(|r| Uuid::parse_str(&r.id).is_err()).map(file_view).collect(),
        None => Vec::new(),
    };
    data.extend(stored.iter().map(|r| view(&st, r)));
    ok(json!({ "data": data, "email_configured": st.mailer.is_some() }))
}

pub(crate) async fn create(State(st): St, p: Principal, Json(b): Json<RuleBody>) -> ApiResult {
    p.require("alerts:write", "alerts:read", Res::Instance)?;
    alerts_needed(&st)?;
    let id = Uuid::now_v7();
    let new = checked(&st, id, b, Vec::new())?;
    let row = p.db()?.create_alert_rule(&p.actor(), id, &new).await?;
    crate::alerts::refresh(&st).await;
    created(view(&st, &row))
}

fn stored_id(id: &str) -> Result<Uuid, Problem> {
    if id.starts_with("file-") || id == "budgets.alert_emails" {
        return Err(Problem::invalid("a rule from the configuration file is changed there"));
    }
    Uuid::parse_str(id).map_err(|_| Problem::not_found())
}

pub(crate) async fn get(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("alerts:read", "alerts:read", Res::Instance)?;
    if let Some(rule) =
        st.alerts.as_ref().and_then(|a| a.rules().into_iter().find(|r| r.id == id && Uuid::parse_str(&r.id).is_err()))
    {
        return ok(file_view(&rule));
    }
    let id = Uuid::parse_str(&id).map_err(|_| Problem::not_found())?;
    let row = p.db()?.alert_rule(id).await?.ok_or_else(Problem::not_found)?;
    ok(view(&st, &row))
}

pub(crate) async fn replace(State(st): St, p: Principal, Path(id): Path<String>, Json(b): Json<RuleBody>) -> ApiResult {
    p.require("alerts:write", "alerts:read", Res::Instance)?;
    let id = stored_id(&id)?;
    alerts_needed(&st)?;
    let before = p.db()?.alert_rule(id).await?.ok_or_else(Problem::not_found)?;
    let kept = crate::alerts::stored_webhooks(&before, st.keyring.as_ref());
    let new = checked(&st, id, b, kept)?;
    let row = p.db()?.replace_alert_rule(&p.actor(), id, &new).await?.ok_or_else(Problem::not_found)?;
    crate::alerts::refresh(&st).await;
    ok(view(&st, &row))
}

pub(crate) async fn delete(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("alerts:write", "alerts:read", Res::Instance)?;
    let id = stored_id(&id)?;
    if !p.db()?.delete_alert_rule(&p.actor(), id).await? {
        return Err(Problem::not_found());
    }
    crate::alerts::refresh(&st).await;
    no_content()
}

/// Sends the rule's addresses and webhooks a test message now, and says how it went. Nothing is
/// recorded as sent, and no alert is claimed.
pub(crate) async fn test(State(st): St, p: Principal, Path(id): Path<String>) -> ApiResult {
    p.require("alerts:write", "alerts:read", Res::Instance)?;
    let alerts = alerts_needed(&st)?;
    let rule = match alerts.rules().into_iter().find(|r| r.id == id) {
        Some(rule) => rule,
        // A disabled stored rule is not in use, but can still be tried.
        None => {
            let id = Uuid::parse_str(&id).map_err(|_| Problem::not_found())?;
            Rule::from_stored(&p.db()?.alert_rule(id).await?.ok_or_else(Problem::not_found)?, st.keyring.as_ref())
        }
    };
    let mut results = Vec::new();
    let text = format!("This is a test of the alert rule {}. Alerts for it will arrive like this.\n", rule.name);
    for hook in &rule.webhooks {
        let payload =
            crate::alerts::webhook_payload(hook.format, AlertKind::DailyReport, "[LLMVega] Test alert", &text, false);
        let host = crate::alerts::webhook_host(&hook.url);
        results.push(match st.http.post(&hook.url).json(&payload).send().await {
            Ok(r) if r.status().is_success() => json!({ "webhook": host, "sent": true }),
            Ok(r) => json!({ "webhook": host, "sent": false, "error": format!("it answered {}", r.status().as_u16()) }),
            Err(_) => json!({ "webhook": host, "sent": false, "error": "it could not be reached" }),
        });
    }
    let Some(mailer) = st.mailer.as_ref() else {
        return ok(json!({ "results": results }));
    };
    for to in &rule.emails {
        let outcome = mailer
            .send(
                to,
                "[LLMVega] Test alert",
                format!("This is a test of the alert rule {}. Alerts for it will arrive like this.\n", rule.name),
            )
            .await;
        results.push(match outcome {
            Ok(()) => json!({ "email": to, "sent": true }),
            Err(e) => json!({ "email": to, "sent": false, "error": e }),
        });
    }
    ok(json!({ "results": results }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryQuery {
    kind: Option<String>,
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

/// What was sent, newest first, for 30 days.
pub(crate) async fn history(p: Principal, Query(q): Query<HistoryQuery>) -> ApiResult {
    p.require("alerts:read", "alerts:read", Res::Instance)?;
    if let Some(kind) = &q.kind
        && AlertKind::parse(kind).is_none()
    {
        return Err(Problem::invalid(format!("`{kind}` is not a kind of alert")));
    }
    let page = PageQuery { limit: q.limit, cursor: q.cursor }.page();
    paged(p.db()?.list_alert_notifications(q.kind.as_deref(), page).await?)
}
