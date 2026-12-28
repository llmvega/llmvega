//! Alerts by email and webhook (ARCHITECTURE.md §11). Rules from the configuration and from
//! `/admin/v1/alert_rules` say who is told of what. Every instance watches; the database is where
//! they agree that an alert has been sent, so each is sent once between them, again only after the
//! rule's repeat time while it lasts, and once more when it is over.
//!
//! What is watched: budget crossings (as they happen), deployments and whole model groups out of
//! rotation, failure spikes and slow requests per model group (from the request log, so every
//! instance sees the same), requests with no answer, the database and routing state, log
//! destinations giving batches up, and a report of yesterday once a day.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use lv_config::{AlertKind, AlertRuleConfig, AlertWebhook, AlertWebhookFormat, AlertsConfig, Config};
use lv_router::BreakerState;
use uuid::Uuid;

use crate::{AppState, auth::AuthContext};

/// Alerts about one occurrence (a budget crossing, a day's report) are never sent twice: their
/// claims last as long as an alert's state is kept.
const ONCE_MINS: i32 = 7 * 24 * 60;

/// The seal context of a stored rule's webhooks.
pub(crate) fn webhooks_context(id: Uuid) -> String {
    format!("alert_rule:{id}")
}

/// A stored rule's webhooks, opened. One this gateway cannot read is left out, and said so.
pub(crate) fn stored_webhooks(r: &lv_store::AlertRule, keyring: Option<&crate::seal::Keyring>) -> Vec<AlertWebhook> {
    let Some(sealed) = &r.webhooks else { return Vec::new() };
    let opened = keyring.and_then(|k| k.open(&webhooks_context(r.id), sealed));
    match opened.and_then(|plain| serde_json::from_slice(&plain).ok()) {
        Some(hooks) => hooks,
        None => {
            tracing::error!(rule = %r.name, "cannot read an alert rule's webhooks (is a key missing from `secrets`?)");
            Vec::new()
        }
    }
}

/// Where a webhook posts, without what makes its address a secret.
pub(crate) fn webhook_host(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default()
}

/// A rule as used here, from either place.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rule {
    /// `file-<name>` for one in the configuration, the stored id otherwise.
    pub id: String,
    pub name: String,
    pub emails: Vec<String>,
    pub webhooks: Vec<AlertWebhook>,
    /// Empty means every kind.
    pub kinds: Vec<AlertKind>,
    pub repeat_after_mins: i32,
}

impl Rule {
    fn wants(&self, kind: AlertKind) -> bool {
        self.kinds.is_empty() || self.kinds.contains(&kind)
    }

    fn from_config(r: &AlertRuleConfig) -> Self {
        Self {
            id: format!("file-{}", r.name),
            name: r.name.clone(),
            emails: r.emails.clone(),
            webhooks: r.webhooks.clone(),
            kinds: r.kinds.clone(),
            repeat_after_mins: r.repeat_after_mins.min(10_080) as i32,
        }
    }

    pub(crate) fn from_stored(r: &lv_store::AlertRule, keyring: Option<&crate::seal::Keyring>) -> Self {
        Self {
            id: r.id.to_string(),
            name: r.name.clone(),
            emails: r.emails.clone(),
            webhooks: stored_webhooks(r, keyring),
            kinds: r.kinds.iter().filter_map(|k| AlertKind::parse(k)).collect(),
            repeat_after_mins: r.repeat_after_mins,
        }
    }
}

/// One thing to say.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Alert {
    pub kind: AlertKind,
    /// What it is about, such as `deployment:gpt-1`. The same fingerprint is the same alert.
    pub fingerprint: String,
    pub subject: String,
    pub body: String,
}

/// A request waiting for its answer.
struct Waiting {
    id: Uuid,
    since: Instant,
    started_at: DateTime<Utc>,
    call: &'static str,
    auth: Arc<AuthContext>,
}

/// What this instance has seen, for what needs remembering between looks.
#[derive(Default)]
struct Watch {
    /// Since when each deployment or group has been seen out of rotation.
    down_since: HashMap<String, Instant>,
    /// Alerts this instance raised that are about a condition only it can see the end of.
    raised: HashMap<AlertKind, HashSet<String>>,
    /// Batches given up on per log destination at the last look.
    dead_lettered: HashMap<String, u64>,
    /// Claims made here while the database could not be reached: (rule, fingerprint) to when.
    local_claims: HashMap<(String, String), Instant>,
    /// The last day reported on.
    reported: Option<NaiveDate>,
}

pub(crate) struct Alerts {
    config: AlertsConfig,
    /// From the configuration, with `budgets.alert_emails` as a rule of its own.
    file_rules: Vec<Rule>,
    stored: RwLock<Vec<Rule>>,
    /// Whether every instance sees the same deployment health (routing state in Redis). If not,
    /// only an instance that saw a deployment go can say it is back.
    shared_routing: bool,
    waiting: Mutex<HashMap<u64, Waiting>>,
    next_waiting: std::sync::atomic::AtomicU64,
    watch: Mutex<Watch>,
}

/// Holds a request's place among those waiting for an answer; dropping it removes it.
pub(crate) struct WaitingGuard {
    alerts: Arc<Alerts>,
    slot: u64,
}

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.alerts.waiting.lock().unwrap().remove(&self.slot);
    }
}

impl Alerts {
    pub(crate) fn new(cfg: &Config) -> Self {
        let mut file_rules: Vec<Rule> = cfg.alerts.rules.iter().filter(|r| r.enabled).map(Rule::from_config).collect();
        if !cfg.budgets.alert_emails.is_empty() {
            file_rules.push(Rule {
                id: "budgets.alert_emails".into(),
                name: "budgets.alert_emails".into(),
                emails: cfg.budgets.alert_emails.clone(),
                webhooks: Vec::new(),
                kinds: vec![AlertKind::BudgetSoftLimit, AlertKind::BudgetExhausted],
                repeat_after_mins: ONCE_MINS,
            });
        }
        Self {
            config: cfg.alerts.clone(),
            file_rules,
            stored: RwLock::new(Vec::new()),
            shared_routing: cfg.redis.is_some(),
            waiting: Mutex::new(HashMap::new()),
            next_waiting: Default::default(),
            watch: Mutex::new(Watch::default()),
        }
    }

    pub(crate) fn rules(&self) -> Vec<Rule> {
        let mut out = self.file_rules.clone();
        out.extend(self.stored.read().unwrap().iter().cloned());
        out
    }

    pub(crate) fn set_stored(&self, rules: Vec<Rule>) {
        *self.stored.write().unwrap() = rules;
    }

    /// Notes a request as waiting for its answer until the guard is dropped.
    pub(crate) fn wait(self: &Arc<Self>, call: &'static str, auth: Arc<AuthContext>) -> WaitingGuard {
        let slot = self.next_waiting.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let waiting = Waiting { id: Uuid::now_v7(), since: Instant::now(), started_at: Utc::now(), call, auth };
        self.waiting.lock().unwrap().insert(slot, waiting);
        WaitingGuard { alerts: self.clone(), slot }
    }

    fn wants(&self, kind: AlertKind) -> bool {
        self.rules().iter().any(|r| r.wants(kind))
    }

    /// Claims in this process while the database cannot be reached: once per repeat time.
    fn claim_here(&self, rule: &Rule, fingerprint: &str, repeat_mins: i32) -> bool {
        let mut watch = self.watch.lock().unwrap();
        let key = (rule.id.clone(), fingerprint.to_string());
        let repeat = Duration::from_secs(repeat_mins.max(1) as u64 * 60);
        match watch.local_claims.get(&key) {
            Some(at) if at.elapsed() < repeat => false,
            _ => {
                watch.local_claims.insert(key, Instant::now());
                true
            }
        }
    }

    fn release_here(&self, rule: &Rule, fingerprint: &str) {
        self.watch.lock().unwrap().local_claims.remove(&(rule.id.clone(), fingerprint.to_string()));
    }
}

/// What a webhook of this format is sent.
pub(crate) fn webhook_payload(
    format: AlertWebhookFormat,
    kind: AlertKind,
    subject: &str,
    body: &str,
    resolved: bool,
) -> serde_json::Value {
    let text = format!("*{subject}*\n{body}");
    match format {
        AlertWebhookFormat::Json => serde_json::json!({
            "kind": kind.as_str(),
            "subject": subject,
            "body": body,
            "resolved": resolved,
            "sent_at": Utc::now().to_rfc3339(),
        }),
        AlertWebhookFormat::Slack | AlertWebhookFormat::Teams => serde_json::json!({"text": text}),
        // Discord takes at most 2000 characters.
        AlertWebhookFormat::Discord => {
            serde_json::json!({"content": format!("**{subject}**\n{body}").chars().take(2000).collect::<String>()})
        }
    }
}

/// Tells `rule`'s addresses and webhooks. Answers how many it reached, and the first failure.
async fn notify(state: &AppState, rule: &Rule, alert: &Alert, subject: &str, resolved: bool) -> (i32, Option<String>) {
    let (mut reached, mut failure) =
        if rule.emails.is_empty() { (0, None) } else { mail(state, rule, subject, &alert.body).await };
    for hook in &rule.webhooks {
        let payload = webhook_payload(hook.format, alert.kind, subject, &alert.body, resolved);
        // The address is left out of what is logged and kept: it is enough to post with.
        let sent = state.http.post(&hook.url).json(&payload).send().await;
        match sent {
            Ok(r) if r.status().is_success() => reached += 1,
            Ok(r) => {
                let e = format!("a webhook answered {}", r.status().as_u16());
                tracing::warn!(rule = %rule.name, error = %e, "cannot send an alert");
                failure.get_or_insert(e);
            }
            Err(e) => {
                let e = format!(
                    "a webhook could not be reached ({})",
                    if e.is_timeout() { "timed out" } else { "no connection" }
                );
                tracing::warn!(rule = %rule.name, error = %e, "cannot send an alert");
                failure.get_or_insert(e);
            }
        }
    }
    (reached, failure)
}

/// Mails `rule`'s addresses. Answers how many it reached, and the first failure.
async fn mail(state: &AppState, rule: &Rule, subject: &str, body: &str) -> (i32, Option<String>) {
    let Some(mailer) = &state.mailer else {
        return (0, Some("email is not configured".into()));
    };
    let mut reached = 0;
    let mut failure = None;
    for to in &rule.emails {
        match mailer.send(to, subject, body.to_string()).await {
            Ok(()) => reached += 1,
            Err(e) => {
                tracing::warn!(rule = %rule.name, error = %e, "cannot send an alert");
                failure.get_or_insert(e);
            }
        }
    }
    (reached, failure)
}

async fn record(state: &AppState, rule: &Rule, alert: &Alert, resolved: bool, reached: i32, error: Option<String>) {
    let Some(store) = &state.store else { return };
    let n = lv_store::NewAlertNotification {
        rule: rule.id.clone(),
        kind: alert.kind.as_str().into(),
        fingerprint: alert.fingerprint.clone(),
        resolved,
        subject: alert.subject.clone(),
        body: alert.body.clone(),
        recipients: reached,
        error,
    };
    if let Err(e) = store.record_alert_notification(&n).await {
        tracing::warn!(error = %e, "cannot record a sent alert");
    }
}

/// Sends `alert` to every rule that wants it and has not been told within its repeat time. With
/// `once`, a rule is told only once about that fingerprint. Answers false if some rule's mail could
/// not be sent at all, in which case its claim is given back for the next look.
pub(crate) async fn raise(state: &AppState, alert: &Alert, once: bool) -> bool {
    let Some(alerts) = &state.alerts else { return true };
    let mut all_heard = true;
    for rule in alerts.rules().into_iter().filter(|r| r.wants(alert.kind)) {
        let repeat = if once { ONCE_MINS } else { rule.repeat_after_mins };
        let claimed = match &state.store {
            Some(store) => match store.claim_alert(&rule.id, &alert.fingerprint, alert.kind.as_str(), repeat).await {
                Ok(claimed) => claimed,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot claim an alert in the database; deciding here");
                    alerts.claim_here(&rule, &alert.fingerprint, repeat)
                }
            },
            None => alerts.claim_here(&rule, &alert.fingerprint, repeat),
        };
        if !claimed {
            continue;
        }
        let subject = format!("[LLMVega] {}", alert.subject);
        let (reached, error) = notify(state, &rule, alert, &subject, false).await;
        if error.is_some() && reached == 0 {
            all_heard = false;
            // Nobody heard: the next look tries again.
            let released = match &state.store {
                Some(store) => store.release_alert(&rule.id, &alert.fingerprint).await.is_ok(),
                None => false,
            };
            if !released {
                alerts.release_here(&rule, &alert.fingerprint);
            }
        }
        record(state, &rule, alert, false, reached, error).await;
    }
    all_heard
}

/// Says that what `alert` is about is over, to each rule that was told of it.
pub(crate) async fn clear(state: &AppState, alert: &Alert) {
    let Some(alerts) = &state.alerts else { return };
    for rule in alerts.rules().into_iter().filter(|r| r.wants(alert.kind)) {
        let was_on = match &state.store {
            Some(store) => match store.resolve_alert(&rule.id, &alert.fingerprint).await {
                Ok(was_on) => was_on,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot mark an alert over in the database; deciding here");
                    alerts
                        .watch
                        .lock()
                        .unwrap()
                        .local_claims
                        .remove(&(rule.id.clone(), alert.fingerprint.clone()))
                        .is_some()
                }
            },
            None => alerts
                .watch
                .lock()
                .unwrap()
                .local_claims
                .remove(&(rule.id.clone(), alert.fingerprint.clone()))
                .is_some(),
        };
        if !was_on {
            continue;
        }
        let subject = format!("[LLMVega] Resolved: {}", alert.subject);
        let (reached, error) = notify(state, &rule, alert, &subject, true).await;
        if error.is_some()
            && reached == 0
            && let Some(store) = &state.store
        {
            let _ = store.unresolve_alert(&rule.id, &alert.fingerprint).await;
        }
        record(state, &rule, alert, true, reached, error).await;
    }
}

/// Loads the stored rules.
pub(crate) async fn refresh(state: &AppState) {
    let (Some(alerts), Some(store)) = (&state.alerts, &state.store) else { return };
    match store.list_alert_rules().await {
        Ok(rows) => alerts.set_stored(
            rows.iter().filter(|r| r.enabled).map(|r| Rule::from_stored(r, state.keyring.as_ref())).collect(),
        ),
        Err(e) => tracing::warn!(error = %e, "cannot load alert rules; those in use stay"),
    }
}

/// Raises what is so now, and clears what was raised and no longer is. `known` are the
/// fingerprints that may need clearing.
async fn settle(state: &AppState, now: Vec<Alert>, known: HashSet<String>, ended: impl Fn(&str) -> Alert) {
    let current: HashSet<String> = now.iter().map(|a| a.fingerprint.clone()).collect();
    for alert in &now {
        raise(state, alert, false).await;
    }
    for fingerprint in known.difference(&current) {
        clear(state, &ended(fingerprint)).await;
    }
}

/// The fingerprints of `kind` that are on, as the database has them, or as this instance saw them.
async fn on(state: &AppState, kind: AlertKind, shared: bool) -> HashSet<String> {
    let alerts = state.alerts.as_ref().expect("checked by the caller");
    let mut out: HashSet<String> = alerts.watch.lock().unwrap().raised.get(&kind).cloned().unwrap_or_default();
    if shared
        && let Some(store) = &state.store
        && let Ok(rows) = store.active_alerts(kind.as_str()).await
    {
        out.extend(rows.into_iter().map(|(_, fingerprint)| fingerprint));
    }
    out
}

fn remember(state: &AppState, kind: AlertKind, alerts_now: &[Alert]) {
    let alerts = state.alerts.as_ref().expect("checked by the caller");
    alerts.watch.lock().unwrap().raised.insert(kind, alerts_now.iter().map(|a| a.fingerprint.clone()).collect());
}

async fn check_services(state: &AppState) -> (bool, bool) {
    let database = match &state.store {
        Some(store) => matches!(tokio::time::timeout(Duration::from_secs(5), store.ping()).await, Ok(Ok(()))),
        None => true,
    };
    let routing = matches!(tokio::time::timeout(Duration::from_secs(5), state.engine.state_ok()).await, Ok(Ok(())));
    let mut down = Vec::new();
    for (name, up, what) in [
        (
            "database",
            database,
            "The database cannot be reached. Keys cannot be checked against it and usage waits to be recorded.",
        ),
        (
            "routing_state",
            routing,
            "The routing state (Redis) cannot be reached. Deployment health and rate limits are not shared between instances meanwhile.",
        ),
    ] {
        if !up {
            down.push(Alert {
                kind: AlertKind::ServiceDown,
                fingerprint: format!("service:{name}"),
                subject: format!("{name} cannot be reached"),
                body: format!("{what}\n\nSeen at {} by this instance.\n", Utc::now().to_rfc3339()),
            });
        }
    }
    // Only this instance can tell that it reaches them again.
    let known = on(state, AlertKind::ServiceDown, false).await;
    remember(state, AlertKind::ServiceDown, &down);
    settle(state, down, known, |fingerprint| {
        let name = fingerprint.trim_start_matches("service:");
        Alert {
            kind: AlertKind::ServiceDown,
            fingerprint: fingerprint.to_string(),
            subject: format!("{name} cannot be reached"),
            body: format!("{name} can be reached again, as of {}.\n", Utc::now().to_rfc3339()),
        }
    })
    .await;
    (database, routing)
}

/// Whether a deployment is out of rotation: its breaker is open, or half open while a probe decides
/// whether it is back, or its health check fails.
fn out_of_rotation(status: &lv_router::DeploymentSnapshot) -> bool {
    let unhealthy = status.health.as_ref().is_some_and(|h| !h.healthy);
    status.breaker != BreakerState::Closed || unhealthy
}

async fn check_deployments(state: &AppState, alerts: &Alerts) {
    if !alerts.wants(AlertKind::DeploymentDown) && !alerts.wants(AlertKind::ModelGroupDown) {
        return;
    }
    let Some(views) = state.engine.try_deployments().await else {
        // Unknown is not healthy: nothing is raised or cleared until it can be read.
        return;
    };
    let down_for = Duration::from_secs(alerts.config.down_for_secs);
    let mut groups: HashMap<&str, (usize, usize)> = HashMap::new();
    let mut down_deployments = Vec::new();
    let mut up = HashSet::new();
    let mut seen_down: HashSet<String> = HashSet::new();
    for view in &views {
        let status = &view.status;
        let down = out_of_rotation(status);
        let entry = groups.entry(view.group.as_str()).or_default();
        entry.0 += 1;
        let fingerprint = format!("deployment:{}", view.id);
        if down {
            entry.1 += 1;
            seen_down.insert(fingerprint.clone());
            let why = if status.breaker != BreakerState::Closed {
                format!(
                    "Its recent failures took it out of rotation ({} in the last minute); it is tried again once its cooldown is over{}.",
                    status.recent_failures,
                    status
                        .cooldown_remaining(lv_router::now_ms())
                        .map(|d| format!(", in {}s", d.as_secs()))
                        .unwrap_or_default()
                )
            } else {
                "Its health check fails.".to_string()
            };
            down_deployments.push((
                fingerprint,
                Alert {
                    kind: AlertKind::DeploymentDown,
                    fingerprint: format!("deployment:{}", view.id),
                    subject: format!("Deployment {} of {} is out of rotation", view.id, view.group),
                    body: format!(
                        "Deployment {} ({} {}) of model group {} is out of rotation.\n\n{why}\n\nOther deployments of the group, if any, take its requests meanwhile.\n",
                        view.id, view.provider, view.model, view.group
                    ),
                },
            ));
        } else {
            up.insert(fingerprint);
        }
    }
    let mut down_groups = Vec::new();
    for (group, (total, down)) in &groups {
        let fingerprint = format!("group:{group}");
        if total == down {
            seen_down.insert(fingerprint.clone());
            down_groups.push((
                fingerprint.clone(),
                Alert {
                    kind: AlertKind::ModelGroupDown,
                    fingerprint,
                    subject: format!("Model group {group} has no deployment in rotation"),
                    body: format!(
                        "Every deployment of model group {group} ({total}) is out of rotation, so its requests fail or go to fallbacks.\n"
                    ),
                },
            ));
        }
    }
    // Only what has stayed down for `down_for_secs` is reported.
    let confirmed = {
        let mut watch = alerts.watch.lock().unwrap();
        watch.down_since.retain(|k, _| seen_down.contains(k));
        for k in &seen_down {
            watch.down_since.entry(k.clone()).or_insert_with(Instant::now);
        }
        let ok = |k: &str| watch.down_since.get(k).is_some_and(|since| since.elapsed() >= down_for);
        let deployments: Vec<Alert> = down_deployments.into_iter().filter(|(k, _)| ok(k)).map(|(_, a)| a).collect();
        let groups: Vec<Alert> = down_groups.into_iter().filter(|(k, _)| ok(k)).map(|(_, a)| a).collect();
        (deployments, groups)
    };
    let all: HashSet<String> = views.iter().map(|v| format!("deployment:{}", v.id)).collect();
    for (kind, now) in [(AlertKind::DeploymentDown, confirmed.0), (AlertKind::ModelGroupDown, confirmed.1)] {
        let mut known = on(state, kind, alerts.shared_routing).await;
        // Still down, though not yet for long enough to raise: not over either.
        known.retain(|k| !seen_down.contains(k));
        // A deployment no longer configured is over too; one whose state is unknown is not.
        if kind == AlertKind::DeploymentDown {
            known.retain(|k| up.contains(k) || !all.contains(k));
        }
        remember(state, kind, &now);
        settle(state, now, known, |fingerprint| {
            let (what, name) = fingerprint.split_once(':').unwrap_or(("deployment", fingerprint));
            let subject = if what == "group" {
                format!("Model group {name} has no deployment in rotation")
            } else {
                format!("Deployment {name} is out of rotation")
            };
            Alert {
                kind,
                fingerprint: fingerprint.to_string(),
                subject,
                body: format!(
                    "{} {name} is back in rotation, as of {}.\n",
                    if what == "group" { "Model group" } else { "Deployment" },
                    Utc::now().to_rfc3339()
                ),
            }
        })
        .await;
    }
}

async fn check_request_log(state: &AppState, alerts: &Alerts) {
    let Some(store) = &state.store else { return };
    let spike = &alerts.config.failure_spike;
    let slow = &alerts.config.slow_requests;
    let now = Utc::now();
    if alerts.wants(AlertKind::FailureSpike) {
        let since = now - chrono::Duration::seconds(spike.window_secs as i64);
        if let Ok(rows) = store.group_health_since(since, slow.threshold_ms as i64).await {
            let raised: Vec<Alert> = rows
                .iter()
                .filter(|g| {
                    g.requests >= spike.min_requests as i64 && g.failures as f64 >= spike.error_rate * g.requests as f64
                })
                .map(|g| Alert {
                    kind: AlertKind::FailureSpike,
                    fingerprint: format!("group:{}", g.model_group),
                    subject: format!("Requests to {} are failing", g.model_group),
                    body: format!(
                        "{} of {} requests to model group {} in the last {} seconds failed with a server error ({:.0}%, alerting from {:.0}%).\n",
                        g.failures,
                        g.requests,
                        g.model_group,
                        spike.window_secs,
                        100.0 * g.failures as f64 / g.requests as f64,
                        100.0 * spike.error_rate
                    ),
                })
                .collect();
            let known = on(state, AlertKind::FailureSpike, true).await;
            remember(state, AlertKind::FailureSpike, &raised);
            settle(state, raised, known, |fingerprint| {
                let group = fingerprint.trim_start_matches("group:");
                Alert {
                    kind: AlertKind::FailureSpike,
                    fingerprint: fingerprint.to_string(),
                    subject: format!("Requests to {group} are failing"),
                    body: format!("Failures of requests to model group {group} are back under the alerting rate.\n"),
                }
            })
            .await;
        }
    }
    if alerts.wants(AlertKind::SlowRequests) {
        let since = now - chrono::Duration::seconds(slow.window_secs as i64);
        if let Ok(rows) = store.group_health_since(since, slow.threshold_ms as i64).await {
            let raised: Vec<Alert> = rows
                .iter()
                .filter(|g| g.slow >= slow.min_count as i64)
                .map(|g| Alert {
                    kind: AlertKind::SlowRequests,
                    fingerprint: format!("group:{}", g.model_group),
                    subject: format!("Requests to {} are slow", g.model_group),
                    body: format!(
                        "{} requests to model group {} in the last {} seconds took at least {} ms to start answering (of {} in all).\n",
                        g.slow, g.model_group, slow.window_secs, slow.threshold_ms, g.requests
                    ),
                })
                .collect();
            let known = on(state, AlertKind::SlowRequests, true).await;
            remember(state, AlertKind::SlowRequests, &raised);
            settle(state, raised, known, |fingerprint| {
                let group = fingerprint.trim_start_matches("group:");
                Alert {
                    kind: AlertKind::SlowRequests,
                    fingerprint: fingerprint.to_string(),
                    subject: format!("Requests to {group} are slow"),
                    body: format!("Requests to model group {group} are no longer slow.\n"),
                }
            })
            .await;
        }
    }
}

async fn check_hanging(state: &AppState, alerts: &Alerts) {
    if !alerts.wants(AlertKind::HangingRequests) {
        return;
    }
    let after = Duration::from_secs(alerts.config.hanging_after_secs);
    let hanging: Vec<Alert> = {
        let waiting = alerts.waiting.lock().unwrap();
        waiting
            .values()
            .filter(|w| w.since.elapsed() >= after)
            .map(|w| {
                let note = w.auth.note.snapshot();
                let model = note.model.unwrap_or_else(|| "(not yet known)".into());
                let key = w.auth.key_id.map_or("the master key".to_string(), |k| format!("key {k}"));
                Alert {
                    kind: AlertKind::HangingRequests,
                    fingerprint: format!("request:{}", w.id),
                    subject: format!("A {} request has had no answer for {} seconds", w.call, w.since.elapsed().as_secs()),
                    body: format!(
                        "A {} request for model {model}, made with {key} at {}, has had no answer for {} seconds.\n\nThe provider may be hanging; the request ends at its timeout, if one is set.\n",
                        w.call,
                        w.started_at.to_rfc3339(),
                        w.since.elapsed().as_secs()
                    ),
                }
            })
            .collect()
    };
    for alert in &hanging {
        raise(state, alert, false).await;
    }
}

async fn check_exports(state: &AppState, alerts: &Alerts) {
    let Some(hub) = &state.exports else { return };
    if !alerts.wants(AlertKind::ExportFailing) {
        return;
    }
    let mut raised = Vec::new();
    {
        let mut watch = alerts.watch.lock().unwrap();
        for s in hub.stats() {
            let before = watch.dead_lettered.insert(s.id.clone(), s.dead_lettered).unwrap_or(0);
            if s.dead_lettered > before {
                raised.push(Alert {
                    kind: AlertKind::ExportFailing,
                    fingerprint: format!("destination:{}", s.id),
                    subject: format!("Request logs are not reaching {}", s.name),
                    body: format!(
                        "The log destination {} ({}, {}) gave up on {} events since the last look, after retrying.\n\nLast error: {}\n",
                        s.name,
                        s.kind,
                        s.id,
                        s.dead_lettered - before,
                        s.last_error.as_deref().unwrap_or("(none recorded)")
                    ),
                });
            }
        }
    }
    for alert in &raised {
        raise(state, alert, false).await;
    }
}

async fn check_daily_report(state: &AppState, alerts: &Alerts) {
    let Some(store) = &state.store else { return };
    let now = Utc::now();
    let yesterday = now.date_naive() - chrono::Duration::days(1);
    if now.hour() < alerts.config.daily_report_hour_utc || alerts.watch.lock().unwrap().reported == Some(yesterday) {
        return;
    }
    if !alerts.wants(AlertKind::DailyReport) {
        alerts.watch.lock().unwrap().reported = Some(yesterday);
        return;
    }
    let report = match store.day_report(yesterday).await {
        Ok(report) => report,
        Err(e) => {
            tracing::warn!(error = %e, "cannot build the daily report; will try again");
            return;
        }
    };
    if raise(state, &daily_report(&report), true).await {
        alerts.watch.lock().unwrap().reported = Some(yesterday);
    }
}

pub(crate) fn daily_report(r: &lv_store::DayReport) -> Alert {
    let mut body = format!(
        "LLMVega on {}:\n\n  Spend:     ${}\n  Requests:  {} ({} failed)\n  Tokens:    {}\n",
        r.day,
        r.spend.round_dp(2),
        r.requests,
        r.failures,
        r.tokens
    );
    for (title, list) in [("model groups", &r.models), ("teams", &r.teams), ("keys", &r.keys)] {
        if list.is_empty() {
            continue;
        }
        body.push_str(&format!("\nTop {title} by spend:\n"));
        for s in list {
            body.push_str(&format!("  {:<40} ${:>12}  {} requests\n", s.name, s.spend.round_dp(2), s.requests));
        }
    }
    Alert {
        kind: AlertKind::DailyReport,
        fingerprint: format!("daily_report:{}", r.day),
        subject: format!("Daily report for {}: ${} over {} requests", r.day, r.spend.round_dp(2), r.requests),
        body,
    }
}

/// One look at everything watched.
pub(crate) async fn check(state: &AppState) {
    let Some(alerts) = &state.alerts else { return };
    if alerts.rules().is_empty() {
        return;
    }
    let (database, _) = check_services(state).await;
    check_deployments(state, alerts).await;
    if database {
        check_request_log(state, alerts).await;
        check_daily_report(state, alerts).await;
    }
    check_hanging(state, alerts).await;
    check_exports(state, alerts).await;
}

/// Watches until the process ends.
pub(crate) fn spawn(state: Arc<AppState>) {
    let Some(alerts) = &state.alerts else { return };
    let every = Duration::from_secs(alerts.config.check_every_secs.max(1));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            check(&state).await;
        }
    });
}

/// Forgets old alert history.
pub(crate) async fn tidy(state: &AppState) {
    let (Some(alerts), Some(store)) = (&state.alerts, &state.store) else { return };
    let ids: Vec<String> = alerts.rules().into_iter().map(|r| r.id).collect();
    if let Err(e) = store.tidy_alerts(&ids).await {
        tracing::warn!(error = %e, "cannot tidy alert history");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deployment_is_back_only_once_its_breaker_has_closed() {
        let at = |breaker| lv_router::DeploymentSnapshot { breaker, ..Default::default() };
        assert!(!out_of_rotation(&at(BreakerState::Closed)));
        assert!(out_of_rotation(&at(BreakerState::Open)));
        assert!(out_of_rotation(&at(BreakerState::HalfOpen)), "a probe has not yet said it is back");
        let failing = lv_router::HealthStatus { healthy: false, checked_at_ms: 0, latency_ms: None, error: None };
        let unhealthy = lv_router::DeploymentSnapshot { health: Some(failing), ..Default::default() };
        assert!(out_of_rotation(&unhealthy), "a failing health check counts too");
    }
    use rust_decimal::Decimal;

    #[test]
    fn a_rule_wanting_nothing_in_particular_wants_everything() {
        let all = Rule {
            id: "a".into(),
            name: "a".into(),
            emails: vec![],
            webhooks: vec![],
            kinds: vec![],
            repeat_after_mins: 60,
        };
        assert!(AlertKind::ALL.iter().all(|k| all.wants(*k)));
        let some = Rule { kinds: vec![AlertKind::DailyReport], ..all };
        assert!(some.wants(AlertKind::DailyReport) && !some.wants(AlertKind::DeploymentDown));
    }

    #[test]
    fn budget_alert_emails_become_a_rule_of_their_own() {
        let cfg = Config {
            budgets: lv_config::BudgetsConfig { alert_emails: vec!["fin@example.com".into()], ..Default::default() },
            ..Default::default()
        };
        let rules = Alerts::new(&cfg).rules();
        assert_eq!(rules.len(), 1);
        assert!(rules[0].wants(AlertKind::BudgetExhausted) && !rules[0].wants(AlertKind::DeploymentDown));
    }

    #[test]
    fn the_daily_report_says_what_was_spent_and_by_whom() {
        let report = lv_store::DayReport {
            day: NaiveDate::from_ymd_opt(2026, 11, 6).unwrap(),
            requests: 1200,
            failures: 3,
            spend: Decimal::new(123_456, 3),
            tokens: 999,
            models: vec![lv_store::Spender { name: "gpt".into(), spend: Decimal::new(100_000, 3), requests: 1000 }],
            teams: vec![],
            keys: vec![],
        };
        let alert = daily_report(&report);
        assert_eq!(alert.fingerprint, "daily_report:2026-11-06");
        assert!(alert.subject.contains("$123.46") && alert.subject.contains("1200 requests"), "{}", alert.subject);
        assert!(alert.body.contains("Top model groups by spend") && alert.body.contains("gpt"));
        assert!(!alert.body.contains("Top teams"), "empty lists are left out");
    }
}
