//! Guardrails on the data plane (ARCHITECTURE.md §10): which apply to a request, and running them
//! before, alongside and after the model call without holding requests up more than they must.
//!
//! - A request no guardrail applies to passes straight through.
//! - Every guardrail of a phase runs at once, so a phase takes as long as its slowest guardrail.
//! - Guardrails `during_call` run alongside the model call; a block cancels the call.
//! - Each guardrail has a time limit, a breaker and a cache of recent verdicts (`lv-guardrails`).
//! - A streamed answer is looked at a window at a time: `cut_off` lets text go as it comes and ends
//!   the stream on a block, `hold` holds each window until it has been allowed.

use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures::{StreamExt, future::join_all};
use lv_config::{
    GuardrailAction, GuardrailConfig, GuardrailKind, GuardrailOnError, GuardrailPhase, GuardrailStreamMode,
};
use lv_guardrails::{
    CheckContext, CheckFailure, CheckRequest, Format, Outcome, Phase, Text, TextRef, Verdict, WebhookGuardrail,
    WebhookSettings,
    builtin::{self, BuiltinSettings, Entity},
};
use lv_types::{
    ErrorKind, LvError,
    wire::{anthropic_messages, gemini_generate},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{AppState, auth::AuthContext, metering::Kind};

pub(crate) const HEADER: &str = "x-llmvega-guardrails";

/// What a team's guardrail submission is sealed under until it is decided.
pub(crate) fn submission_context(id: Uuid) -> String {
    format!("guardrail_submission:{id}")
}

/// What a stored guardrail's settings are sealed under.
pub(crate) fn guardrail_context(id: Uuid) -> String {
    format!("guardrail:{id}")
}

/// One guardrail in use.
pub(crate) struct Guardrail {
    pub config: GuardrailConfig,
    check: Check,
    /// Changes whenever anything about it does; an unchanged one keeps its connections, breaker and
    /// cache across a refresh.
    version: String,
    /// `file-<name>` or the stored id.
    pub id: String,
}

/// How a guardrail looks: inside the gateway, or by asking a service.
enum Check {
    Builtin(BuiltinSettings),
    Webhook(Box<WebhookGuardrail>),
}

impl Guardrail {
    fn has(&self, phase: GuardrailPhase) -> bool {
        self.config.phases.contains(&phase)
    }

    /// Its verdict, and whether it was a reused one. A built-in one answers at once.
    pub(crate) async fn check(&self, request: &CheckRequest) -> Result<(Verdict, bool), CheckFailure> {
        match &self.check {
            Check::Builtin(settings) => Ok((builtin::check(settings, request), false)),
            Check::Webhook(hook) => hook.check(request).await,
        }
    }

    /// Whether it is being skipped while it keeps failing. Built-in ones never are.
    pub(crate) fn breaker_open(&self) -> bool {
        matches!(&self.check, Check::Webhook(hook) if hook.breaker().is_open())
    }
}

fn action_of(a: GuardrailAction) -> builtin::Action {
    match a {
        GuardrailAction::Block => builtin::Action::Block,
        GuardrailAction::Mask => builtin::Action::Mask,
    }
}

pub(crate) fn builtin_of(c: &GuardrailConfig) -> BuiltinSettings {
    let Some(b) = &c.builtin else { return BuiltinSettings::default() };
    let entity = |name: &str| Entity::ALL.into_iter().find(|e| e.as_str() == name);
    BuiltinSettings {
        pii: b.pii.as_ref().map(|p| (p.entities.iter().filter_map(|e| entity(e)).collect(), action_of(p.action))),
        secrets: b.secrets.as_ref().map(|s| action_of(s.action)),
        keywords: b.keywords.as_ref().map(|k| (k.words.clone(), k.case_sensitive, action_of(k.action))),
        tools: b.tools.as_ref().map(|t| (t.allow.clone(), t.deny.clone())),
    }
}

fn version_of(c: &GuardrailConfig) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(c).unwrap_or_default()))
}

pub(crate) fn settings_of(c: &GuardrailConfig) -> WebhookSettings {
    WebhookSettings {
        name: c.name.clone(),
        url: c.url.clone(),
        headers: c.headers.clone(),
        signing_secret: c.signing_secret.clone(),
        timeout: Duration::from_millis(c.timeout_ms),
        cache_ttl: Duration::from_secs(c.cache_ttl_secs),
        breaker_failures: c.breaker_failures,
        breaker_window: Duration::from_secs(c.breaker_window_secs),
        breaker_cooldown: Duration::from_secs(c.breaker_cooldown_secs),
    }
}

/// The guardrails in use and what they are attached to.
#[derive(Default)]
pub(crate) struct Registry {
    guardrails: RwLock<HashMap<String, Arc<Guardrail>>>,
    /// (target type, target id) to guardrail names.
    attachments: RwLock<HashMap<(String, String), Vec<String>>>,
    policies: RwLock<Arc<Policies>>,
    /// The checks of `logging_only` guardrails, for what is kept.
    log_masks: RwLock<Arc<Vec<BuiltinSettings>>>,
}

/// A policy's live version with what it inherits worked out.
#[derive(Debug, Clone)]
pub(crate) struct LivePolicy {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) version: i32,
    /// Its own guardrails and those it keeps from its parent.
    pub(crate) guardrails: Vec<String>,
    /// Its own conditions, or its parent's when it has none.
    pub(crate) conditions: lv_store::PolicyConditions,
}

/// The live policies and where they are attached.
#[derive(Debug, Default)]
pub(crate) struct Policies {
    pub(crate) live: HashMap<Uuid, LivePolicy>,
    /// (target type, target id) to policy ids; the instance is (`instance`, `*`).
    pub(crate) attachments: HashMap<(String, String), Vec<Uuid>>,
}

/// The most policies one inherits through, which also stops a loop.
const MOST_ANCESTORS: usize = 16;

impl Policies {
    /// Works out each policy's guardrails and conditions from its live version and its parent's.
    pub(crate) fn build(
        live: &[(lv_store::Policy, lv_store::PolicyVersion)],
        attachments: &[lv_store::PolicyAttachment],
    ) -> Self {
        let by_id: HashMap<Uuid, &(lv_store::Policy, lv_store::PolicyVersion)> =
            live.iter().map(|pv| (pv.0.id, pv)).collect();
        let mut out = HashMap::new();
        for (policy, version) in live {
            // The chain from the policy up, then folded down from the furthest ancestor.
            let mut chain = vec![(policy, version)];
            let mut next = policy.parent_id;
            while let Some(parent) = next {
                if chain.len() > MOST_ANCESTORS || chain.iter().any(|(p, _)| p.id == parent) {
                    tracing::error!(policy = %policy.name, "a policy's ancestors loop or go too deep; its own guardrails only");
                    chain.truncate(1);
                    break;
                }
                // A parent without a live version adds nothing; its own parent still counts.
                match by_id.get(&parent) {
                    Some((p, v)) => {
                        chain.push((p, v));
                        next = p.parent_id;
                    }
                    None => break,
                }
            }
            let mut guardrails: Vec<String> = Vec::new();
            let mut conditions = lv_store::PolicyConditions::default();
            for (_, v) in chain.iter().rev() {
                guardrails.retain(|g| !v.exempt.contains(g));
                for g in &v.guardrails {
                    if !guardrails.contains(g) {
                        guardrails.push(g.clone());
                    }
                }
                if !v.conditions.is_empty() {
                    conditions = v.conditions.clone();
                }
            }
            out.insert(
                policy.id,
                LivePolicy {
                    id: policy.id,
                    name: policy.name.clone(),
                    version: version.version,
                    guardrails,
                    conditions,
                },
            );
        }
        let mut map: HashMap<(String, String), Vec<Uuid>> = HashMap::new();
        for a in attachments {
            map.entry((a.target_type.clone(), a.target_id.clone())).or_default().push(a.policy_id);
        }
        Self { live: out, attachments: map }
    }
}

/// What is known of a request when working out which guardrails apply.
#[derive(Debug, Default, Clone)]
pub(crate) struct Subject<'a> {
    pub(crate) key_id: Option<Uuid>,
    pub(crate) team_id: Option<Uuid>,
    pub(crate) project_id: Option<Uuid>,
    pub(crate) organization_id: Option<Uuid>,
    pub(crate) model: Option<&'a str>,
    pub(crate) tags: &'a [String],
    /// `None` when it is not known, which policies conditioned on it are taken to match.
    pub(crate) call_type: Option<&'a str>,
    /// Whether the request's tags are known; when not, policies conditioned on tags are taken to
    /// match, so as never to say no guardrail applies when one might.
    pub(crate) tags_known: bool,
    pub(crate) named: &'a [String],
}

impl<'a> Subject<'a> {
    fn of(auth: &AuthContext) -> Self {
        Self {
            key_id: auth.key_id,
            team_id: auth.team_id,
            project_id: auth.project_id,
            organization_id: auth.organization_id,
            ..Default::default()
        }
    }

    fn targets(&self) -> Vec<(&'static str, String)> {
        let mut targets: Vec<(&'static str, String)> = vec![("instance", "*".into())];
        targets.extend(self.key_id.map(|k| ("key", k.to_string())));
        targets.extend(self.team_id.map(|t| ("team", t.to_string())));
        targets.extend(self.project_id.map(|p| ("project", p.to_string())));
        targets.extend(self.organization_id.map(|o| ("organization", o.to_string())));
        targets.extend(self.model.map(|m| ("model", m.to_string())));
        targets.extend(self.tags.iter().map(|t| ("tag", t.clone())));
        targets
    }

    fn meets(&self, c: &lv_store::PolicyConditions) -> bool {
        let model =
            c.models.is_empty() || self.model.is_some_and(|m| c.models.iter().any(|p| lv_store::budget_applies(p, m)));
        let tags = c.tags.is_empty() || !self.tags_known || self.tags.iter().any(|t| c.tags.contains(t));
        let call = c.call_types.is_empty() || self.call_type.is_none_or(|k| c.call_types.iter().any(|x| x == k));
        model && tags && call
    }
}

/// Why a guardrail applies to a request.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Reason {
    pub(crate) guardrail: String,
    /// `default_on`, `model` (the guardrail's own model list), `attachment`, `policy` or `request`.
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) policy_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<i32>,
}

impl Registry {
    pub(crate) fn get(&self, name: &str) -> Option<Arc<Guardrail>> {
        self.guardrails.read().unwrap().get(name).cloned()
    }

    fn is_empty(&self) -> bool {
        self.guardrails.read().unwrap().is_empty()
    }

    /// Puts `wanted` in use, keeping what is unchanged.
    pub(crate) fn set(&self, wanted: Vec<(String, GuardrailConfig)>) {
        let mut current = self.guardrails.write().unwrap();
        let mut next = HashMap::new();
        for (id, config) in wanted.into_iter().filter(|(_, c)| c.enabled) {
            let version = version_of(&config);
            if let Some(same) = current.get(&config.name).filter(|g| g.version == version && g.id == id) {
                next.insert(config.name.clone(), same.clone());
                continue;
            }
            let check = match config.kind {
                GuardrailKind::Builtin => Ok(Check::Builtin(builtin_of(&config))),
                GuardrailKind::Webhook => {
                    WebhookGuardrail::new(settings_of(&config)).map(|w| Check::Webhook(Box::new(w)))
                }
            };
            match check {
                Ok(check) => {
                    next.insert(config.name.clone(), Arc::new(Guardrail { check, version, id, config }));
                }
                Err(e) => tracing::error!(guardrail = %config.name, error = %e, "cannot set up a guardrail"),
            }
        }
        let mut masks: Vec<(&String, BuiltinSettings)> = next
            .values()
            .filter(|g| g.config.kind == GuardrailKind::Builtin && g.has(GuardrailPhase::LoggingOnly))
            .map(|g| (&g.config.name, builtin_of(&g.config).masking_only()))
            .collect();
        masks.sort_by(|a, b| a.0.cmp(b.0));
        *self.log_masks.write().unwrap() = Arc::new(masks.into_iter().map(|(_, m)| m).collect());
        *current = next;
    }

    /// The checks of the `logging_only` guardrails in use.
    pub(crate) fn log_masks(&self) -> Arc<Vec<BuiltinSettings>> {
        self.log_masks.read().unwrap().clone()
    }

    pub(crate) fn set_policies(&self, policies: Policies) {
        *self.policies.write().unwrap() = Arc::new(policies);
    }

    pub(crate) fn policies(&self) -> Arc<Policies> {
        self.policies.read().unwrap().clone()
    }

    /// Whether a guardrail of this name is in use.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.guardrails.read().unwrap().contains_key(name)
    }

    pub(crate) fn set_attachments(&self, rows: &[lv_store::GuardrailAttachment]) {
        let mut map: HashMap<(String, String), Vec<String>> = HashMap::new();
        for r in rows {
            map.entry((r.target_type.clone(), r.target_id.clone())).or_default().push(r.guardrail.clone());
        }
        *self.attachments.write().unwrap() = map;
    }

    /// Why each guardrail applies to a request: on by default, for its model, attached to its key,
    /// team, project, organization, model or tags, through a policy attached to any of those or to
    /// the instance whose conditions it meets, or named by the request. A guardrail named but not in
    /// use (disabled, or failing to set up) is left out.
    pub(crate) fn reasons(&self, subject: &Subject) -> Vec<Reason> {
        let guardrails = self.guardrails.read().unwrap();
        let attachments = self.attachments.read().unwrap();
        let policies = self.policies();
        let mut out: Vec<Reason> = Vec::new();
        let reason = |guardrail: &str, source: &str| Reason {
            guardrail: guardrail.to_string(),
            source: source.into(),
            target_type: None,
            target_id: None,
            policy_id: None,
            policy: None,
            version: None,
        };
        for g in guardrails.values() {
            if g.config.default_on {
                out.push(reason(&g.config.name, "default_on"));
            } else if subject.model.is_some_and(|m| g.config.models.iter().any(|p| lv_store::budget_applies(p, m))) {
                out.push(reason(&g.config.name, "model"));
            }
        }
        for (kind, id) in subject.targets() {
            let key = (kind.to_string(), id.clone());
            for name in attachments.get(&key).into_iter().flatten() {
                out.push(Reason {
                    target_type: Some(kind.into()),
                    target_id: Some(id.clone()),
                    ..reason(name, "attachment")
                });
            }
            for policy in policies.attachments.get(&key).into_iter().flatten().filter_map(|p| policies.live.get(p)) {
                if !subject.meets(&policy.conditions) {
                    continue;
                }
                for name in &policy.guardrails {
                    out.push(Reason {
                        target_type: Some(kind.into()),
                        target_id: Some(id.clone()),
                        policy_id: Some(policy.id),
                        policy: Some(policy.name.clone()),
                        version: Some(policy.version),
                        ..reason(name, "policy")
                    });
                }
            }
        }
        out.extend(subject.named.iter().map(|n| reason(n, "request")));
        out.retain(|r| guardrails.contains_key(&r.guardrail));
        out
    }

    /// The guardrails for a request, by name, each once.
    fn applicable(&self, subject: &Subject) -> Vec<Arc<Guardrail>> {
        let names: HashSet<String> = self.reasons(subject).into_iter().map(|r| r.guardrail).collect();
        let guardrails = self.guardrails.read().unwrap();
        let mut out: Vec<Arc<Guardrail>> = names.iter().filter_map(|n| guardrails.get(n).cloned()).collect();
        out.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        out
    }
}

/// Whether any guardrail applies to requests from `auth` for `model`.
pub(crate) fn apply_to(state: &AppState, auth: &AuthContext, model: &str) -> bool {
    // Tags and the kind of call are not known here, so a policy conditioned on them counts.
    let subject = Subject { model: Some(model), ..Subject::of(auth) };
    state.guardrails.as_ref().is_some_and(|r| !r.applicable(&subject).is_empty())
}

/// Puts the configuration's guardrails and the stored ones in use, with their attachments. On a
/// failure to read the database, those in use stay.
pub(crate) async fn refresh(state: &AppState) {
    let Some(registry) = &state.guardrails else { return };
    let mut wanted: Vec<(String, GuardrailConfig)> =
        state.guardrails_config.iter().map(|g| (format!("file-{}", g.name), g.clone())).collect();
    if let Some(store) = &state.store {
        let rows = match store.list_guardrails().await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "cannot load guardrails; those in use stay");
                return;
            }
        };
        for row in rows.iter().filter(|r| r.enabled) {
            match open_stored(state, row) {
                Some(config) => wanted.push((row.id.to_string(), config)),
                None => {
                    tracing::error!(guardrail = %row.id, "cannot read a guardrail's settings (is a key missing from `secrets`?)")
                }
            }
        }
        match store.list_guardrail_attachments().await {
            Ok(rows) => registry.set_attachments(&rows),
            Err(e) => tracing::warn!(error = %e, "cannot load guardrail attachments; those in use stay"),
        }
        match (store.live_policies().await, store.list_policy_attachments().await) {
            (Ok(live), Ok(attached)) => registry.set_policies(Policies::build(&live, &attached)),
            (Err(e), _) | (_, Err(e)) => tracing::warn!(error = %e, "cannot load policies; those in use stay"),
        }
    }
    registry.set(wanted);
}

pub(crate) fn open_stored(state: &AppState, row: &lv_store::StoredGuardrail) -> Option<GuardrailConfig> {
    let keyring = state.keyring.as_ref()?;
    let plain = keyring.open(&guardrail_context(row.id), &row.sealed)?;
    serde_json::from_slice(&plain).ok()
}

pub(crate) fn format_of(kind: Kind) -> Format {
    match kind {
        Kind::Chat => Format::Chat,
        Kind::Completion => Format::Completion,
        Kind::Embedding => Format::Embedding,
        Kind::Rerank => Format::Rerank,
        Kind::Messages => Format::Messages,
        Kind::Responses | Kind::Compaction => Format::Responses,
        Kind::Gemini => Format::Gemini,
        Kind::Moderation => Format::Moderation,
        Kind::Image => Format::Image,
        Kind::Speech => Format::Speech,
        // Pass-through routes are refused where guardrails apply, and never come here.
        // Documents to read and search queries are not looked at yet.
        // Tool calls are looked at through `check_tool`, not as a request body.
        Kind::Transcription | Kind::PassThrough | Kind::Ocr | Kind::Search | Kind::McpCall => Format::Other,
    }
}

/// What one guardrail's look came to, with `on_error` applied.
enum Decision {
    Allow,
    Block(String),
    Mask(Vec<Option<String>>),
}

async fn look(
    g: &Guardrail,
    phase: Phase,
    streaming: bool,
    texts: &[Text],
    tools: &[String],
    context: &CheckContext,
) -> (Outcome, Decision) {
    let started = Instant::now();
    let request = CheckRequest {
        schema: lv_guardrails::SCHEMA.into(),
        phase,
        streaming,
        texts: texts.to_vec(),
        tools: tools.to_vec(),
        context: context.clone(),
    };
    let outcome = |result: &str, cached: bool, let_through: Option<bool>, reason: Option<String>| Outcome {
        guardrail: g.config.name.clone(),
        phase,
        result: result.into(),
        let_through,
        ms: started.elapsed().as_millis() as u64,
        cached,
        reason,
    };
    match g.check(&request).await {
        Ok((Verdict::Allow, cached)) => (outcome("allowed", cached, None, None), Decision::Allow),
        Ok((Verdict::Block { reason }, cached)) => {
            let why = reason.clone().unwrap_or_else(|| "no reason given".into());
            (outcome("blocked", cached, None, reason), Decision::Block(why))
        }
        // Text already sent cannot be changed; a guardrail asking for that is taken to object to it.
        Ok((Verdict::Mask { .. }, cached)) if phase == Phase::DuringCall || streaming => (
            outcome("blocked", cached, None, Some("asked to mask what can no longer be changed".into())),
            Decision::Block("asked to mask what can no longer be changed".into()),
        ),
        Ok((Verdict::Mask { texts }, cached)) => (outcome("masked", cached, None, None), Decision::Mask(texts)),
        Err(failure) => {
            let result = if failure == CheckFailure::Skipped { "skipped" } else { "failed" };
            let why = failure.describe();
            match g.config.on_error {
                GuardrailOnError::Allow => (outcome(result, false, Some(true), Some(why)), Decision::Allow),
                GuardrailOnError::Block => (
                    outcome(result, false, Some(false), Some(why.clone())),
                    Decision::Block(format!("it failed: {why}")),
                ),
            }
        }
    }
}

/// Runs `guardrails` at once over `texts`. Answers every outcome, the first block, and the masks to
/// apply in the guardrails' order.
async fn look_all(
    guardrails: &[Arc<Guardrail>],
    phase: Phase,
    streaming: bool,
    texts: &[Text],
    tools: &[String],
    context: &CheckContext,
) -> (Vec<Outcome>, Option<(String, String)>, Vec<Vec<Option<String>>>) {
    let results = join_all(guardrails.iter().map(|g| look(g, phase, streaming, texts, tools, context))).await;
    let mut outcomes = Vec::with_capacity(results.len());
    let mut blocked = None;
    let mut masks = Vec::new();
    for (g, (outcome, decision)) in guardrails.iter().zip(results) {
        outcomes.push(outcome);
        match decision {
            Decision::Allow => {}
            Decision::Block(why) => {
                blocked.get_or_insert((g.config.name.clone(), why));
            }
            Decision::Mask(texts) => masks.push(texts),
        }
    }
    (outcomes, blocked, masks)
}

fn texts_of(refs: &[TextRef]) -> Vec<Text> {
    refs.iter().map(|r| Text { role: r.role.clone(), text: r.text.clone() }).collect()
}

/// Folds masks into `refs`, so that later guardrails' masks apply to earlier ones' results.
fn apply_masks(refs: &mut [TextRef], masks: &[Vec<Option<String>>]) -> Vec<Option<String>> {
    let mut changed: Vec<Option<String>> = vec![None; refs.len()];
    for mask in masks {
        for (i, replacement) in mask.iter().enumerate() {
            if let (Some(new), Some(r)) = (replacement, refs.get_mut(i)) {
                r.text = new.clone();
                changed[i] = Some(new.clone());
            }
        }
    }
    changed
}

fn blocked_error(name: &str, why: &str, after: bool) -> LvError {
    let what = if after { "The answer was blocked" } else { "This request was blocked" };
    LvError::new(ErrorKind::ContentPolicyViolation, format!("{what} by the guardrail {name}: {why}"))
        .with_param(format!("guardrail:{name}"))
}

/// An error in the client's own format.
fn error_body(format: Format, e: &LvError) -> Value {
    match format {
        Format::Messages => anthropic_messages::encode_error(e),
        Format::Gemini => gemini_generate::encode_error(e),
        _ => e.to_openai_body(),
    }
}

pub(crate) fn error_response(format: Format, e: &LvError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::BAD_REQUEST);
    let mut resp = (status, axum::Json(error_body(format, e))).into_response();
    resp.extensions_mut().insert(crate::metering::ErrorCode(e.kind.code()));
    resp
}

/// A stream event saying the stream was stopped, in the client's format.
fn error_frame(format: Format, e: &LvError) -> Bytes {
    let body = error_body(format, e);
    Bytes::from(match format {
        Format::Messages | Format::Responses => format!("event: error\ndata: {body}\n\n"),
        Format::Gemini => format!("data: {body}\r\n\r\n"),
        _ => format!("data: {body}\n\n"),
    })
}

fn summary(outcomes: &[Outcome]) -> String {
    outcomes.iter().map(|o| format!("{}:{}:{}", o.guardrail, o.phase.as_str(), o.result)).collect::<Vec<_>>().join(",")
}

fn note(auth: &AuthContext, outcomes: &[Outcome]) {
    if outcomes.is_empty() {
        return;
    }
    auth.note.update(|n| n.guardrails.extend(outcomes.iter().cloned()));
}

fn observe(state: &AppState, outcomes: &[Outcome]) {
    if let Some(metrics) = &state.metrics {
        for o in outcomes {
            metrics.guardrail(&o.guardrail, o.phase.as_str(), &o.result, o.ms);
        }
    }
}

/// Tags a request carries: in its body, its metadata, or the `x-llmvega-tags` header.
fn tags_of(raw: &Value, headers: &HeaderMap) -> Vec<String> {
    let list = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default()
    };
    let mut tags = list(raw.get("tags"));
    tags.extend(list(raw.pointer("/metadata/tags")));
    if let Some(h) = headers.get("x-llmvega-tags").and_then(|v| v.to_str().ok()) {
        tags.extend(h.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from));
    }
    tags
}

/// Guardrails a request asks for itself: a `guardrails` field (taken out before the provider sees
/// the request) or the `x-llmvega-guardrails` header. A request can add guardrails, never remove
/// those that apply to it.
fn named_by(raw: &mut Value, headers: &HeaderMap) -> (Vec<String>, bool) {
    let mut named = Vec::new();
    let mut taken = false;
    if let Some(obj) = raw.as_object_mut()
        && let Some(field) = obj.remove("guardrails")
    {
        taken = true;
        named.extend(field.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from));
    }
    if let Some(h) = headers.get(HEADER).and_then(|v| v.to_str().ok()) {
        named.extend(h.split(',').map(str::trim).filter(|n| !n.is_empty()).map(String::from));
    }
    (named, taken)
}

/// The middleware. Sits inside metering, so a blocked request is recorded like any other.
pub(crate) async fn layer(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let Some(registry) = state.guardrails.clone() else {
        return next.run(request).await;
    };
    if registry.is_empty() {
        return next.run(request).await;
    }
    let Some(kind) = Kind::of(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let format = format_of(kind);
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    let Some(auth) = request.extensions().get::<Arc<AuthContext>>().cloned() else {
        return next.run(request).await;
    };
    if !json || format == Format::Other {
        return next.run(request).await;
    }
    let (parts, bytes) = match crate::body::read(request).await {
        Ok(read) => read,
        Err(refused) => return *refused,
    };
    let Ok(mut raw) = serde_json::from_slice::<Value>(&bytes) else {
        // Not JSON after all: the handler says so.
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    };
    let (named, taken) = named_by(&mut raw, &parts.headers);
    if let Some(unknown) = named.iter().find(|n| registry.get(n).is_none()) {
        return error_response(
            format,
            &LvError::bad_request(format!("there is no guardrail named `{unknown}`")).with_param("guardrails"),
        );
    }
    let model = raw.get("model").and_then(Value::as_str).map(String::from).or_else(|| {
        // Gemini names its model in the path.
        parts.uri.path().strip_prefix("/v1beta/models/").and_then(|m| m.split(':').next()).map(String::from)
    });
    let tags = tags_of(&raw, &parts.headers);
    let subject = Subject {
        model: model.as_deref(),
        tags: &tags,
        tags_known: true,
        call_type: Some(kind.name()),
        named: &named,
        ..Subject::of(&auth)
    };
    let applicable = registry.applicable(&subject);
    if applicable.is_empty() {
        let body = if taken { Bytes::from(serde_json::to_vec(&raw).unwrap_or_default()) } else { bytes };
        return next.run(Request::from_parts(parts, Body::from(body))).await;
    }
    let phase = |p: GuardrailPhase| applicable.iter().filter(|g| g.has(p)).cloned().collect::<Vec<_>>();
    let (pre, during, post) =
        (phase(GuardrailPhase::PreCall), phase(GuardrailPhase::DuringCall), phase(GuardrailPhase::PostCall));
    if !during.is_empty() || !post.is_empty() {
        auth.note.update(|n| n.guardrails_after = true);
    }
    let context = CheckContext {
        request_id: Uuid::now_v7().to_string(),
        call_type: kind.name().into(),
        model: model.clone(),
        key_id: auth.key_id.map(|k| k.to_string()),
        team_id: auth.team_id.map(|t| t.to_string()),
        project_id: auth.project_id.map(|p| p.to_string()),
        organization_id: auth.organization_id.map(|o| o.to_string()),
        end_user: auth.end_user.clone(),
        tags,
    };
    let mut refs = lv_guardrails::request_texts(format, &raw);
    let tools = lv_guardrails::request_tools(format, &raw);
    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut changed = taken;

    // Before the call.
    if !pre.is_empty() && !(refs.is_empty() && tools.is_empty()) {
        let (found, blocked, masks) = look_all(&pre, Phase::PreCall, false, &texts_of(&refs), &tools, &context).await;
        outcomes.extend(found);
        if let Some((name, why)) = blocked {
            // The handler, which would say what the request asked for, is never reached: the request
            // log is told here, so a blocked request shows its model, tags and end user too.
            if let Some(model) = &model {
                auth.note.record_request(model, Some(&raw), crate::auth::end_user_of(&auth, Some(&raw)));
            }
            return finish(&state, &auth, outcomes, error_response(format, &blocked_error(&name, &why, false)));
        }
        if !masks.is_empty() {
            let replacements = apply_masks(&mut refs, &masks);
            lv_guardrails::set_texts(&mut raw, &refs, &replacements);
            changed = true;
        }
    }
    let body = if changed { Bytes::from(serde_json::to_vec(&raw).unwrap_or_default()) } else { bytes };
    let mut parts = parts;
    parts.headers.remove(header::CONTENT_LENGTH);
    let call = next.run(Request::from_parts(parts, Body::from(body)));

    // Alongside the call: whichever finishes first, a block stops the other.
    let response = if !during.is_empty() && !(refs.is_empty() && tools.is_empty()) {
        let texts = texts_of(&refs);
        let checks = look_all(&during, Phase::DuringCall, false, &texts, &tools, &context);
        tokio::pin!(call);
        tokio::pin!(checks);
        let (response, (found, blocked, _)) = tokio::select! {
            (found, blocked, masks) = &mut checks => {
                if blocked.is_some() {
                    // Dropping the call cancels it, upstream included.
                    (None, (found, blocked, masks))
                } else {
                    (Some(call.await), (found, blocked, masks))
                }
            }
            response = &mut call => {
                let verdicts = checks.await;
                (Some(response), verdicts)
            }
        };
        outcomes.extend(found);
        if let Some((name, why)) = blocked {
            // A response already begun is dropped unread, which closes its stream.
            drop(response);
            return finish(&state, &auth, outcomes, error_response(format, &blocked_error(&name, &why, false)));
        }
        response.expect("there is a response when nothing blocked")
    } else {
        call.await
    };

    // The answer.
    let response = if post.is_empty() || !response.status().is_success() {
        response
    } else {
        let is_stream = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"));
        if is_stream {
            let (mut parts, body) = response.into_parts();
            set_header(&mut parts.headers, &outcomes);
            note(&auth, &outcomes);
            observe(&state, &outcomes);
            let body = watch_stream(state.clone(), auth.clone(), format, post, context, body);
            return Response::from_parts(parts, body);
        }
        let (response, found) = check_answer(format, &post, &context, response).await;
        outcomes.extend(found);
        response
    };
    finish(&state, &auth, outcomes, response)
}

/// Guardrails on an MCP tool call: its arguments before it is made (`after` false), or its
/// result after. `counted` is the call's name as budgets and logs know it (`mcp/<server>/<tool>`),
/// which guardrails may name in `models`; policies may ask for the call type `mcp_call`. Guardrails
/// `during_call` look at the arguments, as a tool call cannot be watched while it runs. Answers the
/// replacement for each text a guardrail masked, by position, or the block as an error.
pub(crate) async fn check_tool(
    state: &AppState,
    auth: &AuthContext,
    counted: &str,
    tool: &str,
    after: bool,
    texts: &[Text],
) -> Result<Vec<Option<String>>, LvError> {
    let Some(registry) = state.guardrails.as_ref() else { return Ok(vec![]) };
    if registry.is_empty() || texts.is_empty() {
        return Ok(vec![]);
    }
    let subject = Subject { model: Some(counted), call_type: Some("mcp_call"), ..Subject::of(auth) };
    let wanted: Vec<_> = registry
        .applicable(&subject)
        .into_iter()
        .filter(|g| {
            if after {
                g.has(GuardrailPhase::PostCall)
            } else {
                g.has(GuardrailPhase::PreCall) || g.has(GuardrailPhase::DuringCall)
            }
        })
        .collect();
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let phase = if after { Phase::PostCall } else { Phase::PreCall };
    let context = CheckContext {
        request_id: Uuid::now_v7().to_string(),
        call_type: "mcp_call".into(),
        model: Some(counted.to_string()),
        key_id: auth.key_id.map(|k| k.to_string()),
        team_id: auth.team_id.map(|t| t.to_string()),
        project_id: auth.project_id.map(|p| p.to_string()),
        organization_id: auth.organization_id.map(|o| o.to_string()),
        end_user: auth.end_user.clone(),
        tags: vec![],
    };
    let (outcomes, blocked, masks) = look_all(&wanted, phase, false, texts, &[tool.to_string()], &context).await;
    note(auth, &outcomes);
    observe(state, &outcomes);
    if let Some((name, why)) = blocked {
        let what = if after { "The tool's result was blocked" } else { "This tool call was blocked" };
        return Err(LvError::new(ErrorKind::ContentPolicyViolation, format!("{what} by the guardrail {name}: {why}"))
            .with_param(format!("guardrail:{name}")));
    }
    // Each guardrail looked at the texts as they came; where several masked one, the last in name
    // order is kept.
    let mut changed = vec![None; texts.len()];
    for mask in &masks {
        for (slot, replacement) in changed.iter_mut().zip(mask) {
            if replacement.is_some() {
                slot.clone_from(replacement);
            }
        }
    }
    Ok(changed)
}

fn set_header(headers: &mut HeaderMap, outcomes: &[Outcome]) {
    if outcomes.is_empty() {
        return;
    }
    if let Ok(value) = HeaderValue::from_str(&summary(outcomes)) {
        headers.insert(HEADER, value);
    }
}

fn finish(state: &AppState, auth: &AuthContext, outcomes: Vec<Outcome>, mut response: Response) -> Response {
    set_header(response.headers_mut(), &outcomes);
    note(auth, &outcomes);
    observe(state, &outcomes);
    response
}

/// Looks at a whole answer, and blocks or masks it.
async fn check_answer(
    format: Format,
    post: &[Arc<Guardrail>],
    context: &CheckContext,
    response: Response,
) -> (Response, Vec<Outcome>) {
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !json {
        return (response, Vec::new());
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return (Response::from_parts(parts, Body::empty()), Vec::new());
    };
    let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes) else {
        return (Response::from_parts(parts, Body::from(bytes)), Vec::new());
    };
    let mut refs = lv_guardrails::response_texts(format, &doc);
    let tools = lv_guardrails::response_tools(format, &doc);
    if refs.is_empty() && tools.is_empty() {
        return (Response::from_parts(parts, Body::from(bytes)), Vec::new());
    }
    let (found, blocked, masks) = look_all(post, Phase::PostCall, false, &texts_of(&refs), &tools, context).await;
    if let Some((name, why)) = blocked {
        let mut blocked = error_response(format, &blocked_error(&name, &why, true));
        // What the request cost and how it was routed still stand.
        for (name, value) in parts.headers.iter().filter(|(n, _)| n.as_str().starts_with("x-")) {
            blocked.headers_mut().insert(name.clone(), value.clone());
        }
        return (blocked, found);
    }
    if masks.is_empty() {
        return (Response::from_parts(parts, Body::from(bytes)), found);
    }
    let replacements = apply_masks(&mut refs, &masks);
    lv_guardrails::set_texts(&mut doc, &refs, &replacements);
    parts.headers.remove(header::CONTENT_LENGTH);
    (Response::from_parts(parts, Body::from(serde_json::to_vec(&doc).unwrap_or_default())), found)
}

fn frame_end(buffer: &[u8]) -> Option<usize> {
    let lf = buffer.windows(2).position(|w| w == b"\n\n").map(|at| at + 2);
    let crlf = buffer.windows(4).position(|w| w == b"\r\n\r\n").map(|at| at + 4);
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The text a frame of server-sent events adds.
fn frame_text(format: Format, frame: &[u8]) -> String {
    let mut out = String::new();
    for line in String::from_utf8_lossy(frame).lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(event) = serde_json::from_str::<Value>(data.trim())
            && let Some(text) = lv_guardrails::stream_text(format, &event)
        {
            out.push_str(text);
        }
    }
    out
}

/// Looks at a streamed answer a window at a time.
fn watch_stream(
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    format: Format,
    post: Vec<Arc<Guardrail>>,
    context: CheckContext,
    body: Body,
) -> Body {
    let hold = post.iter().any(|g| g.config.stream_mode == GuardrailStreamMode::Hold);
    let window = post.iter().map(|g| g.config.stream_window_chars).min().unwrap_or(500).max(1);
    let mut upstream = body.into_data_stream();
    let out = async_stream::stream! {
        let mut buffer: Vec<u8> = Vec::new();
        // What has been said so far, and how much of it is not yet looked at.
        let mut answer = String::new();
        let mut unchecked = 0usize;
        // Frames held until their window is allowed (hold), or checks still running (cut off).
        let mut held: Vec<Bytes> = Vec::new();
        let mut running: futures::stream::FuturesUnordered<_> = futures::stream::FuturesUnordered::new();
        let look_at = |answer: String| {
            let (post, context) = (post.clone(), context.clone());
            async move {
                let texts = vec![Text { role: "assistant".into(), text: answer }];
                look_all(&post, Phase::PostCall, true, &texts, &[], &context).await
            }
        };
        let stop = |outcomes: &[Outcome], name: &String, why: &String| {
            note(&auth, outcomes);
            observe(&state, outcomes);
            error_frame(format, &blocked_error(name, why, true))
        };
        loop {
            // In cut-off mode a check may finish while the stream goes on.
            let next = if running.is_empty() {
                upstream.next().await.map(Some)
            } else {
                tokio::select! {
                    chunk = upstream.next() => chunk.map(Some),
                    Some((found, blocked, _)) = running.next() => {
                        let (found, blocked): (Vec<Outcome>, Option<(String, String)>) = (found, blocked);
                        if let Some((name, why)) = blocked {
                            yield Ok::<Bytes, Infallible>(stop(&found, &name, &why));
                            return;
                        }
                        note(&auth, &found);
                        observe(&state, &found);
                        Some(None)
                    }
                }
            };
            let chunk = match next {
                None => break,
                Some(None) => continue,
                Some(Some(Ok(chunk))) => chunk,
                Some(Some(Err(_))) => break,
            };
            buffer.extend_from_slice(&chunk);
            while let Some(end) = frame_end(&buffer) {
                let frame: Vec<u8> = buffer.drain(..end).collect();
                let added = frame_text(format, &frame);
                unchecked += added.chars().count();
                answer.push_str(&added);
                if hold {
                    held.push(Bytes::from(frame));
                } else {
                    yield Ok(Bytes::from(frame));
                }
                if unchecked >= window {
                    unchecked = 0;
                    if hold {
                        let (found, blocked, _) = look_at(answer.clone()).await;
                        if let Some((name, why)) = blocked {
                            yield Ok(stop(&found, &name, &why));
                            return;
                        }
                        note(&auth, &found);
                        observe(&state, &found);
                        for frame in held.drain(..) {
                            yield Ok(frame);
                        }
                    } else {
                        running.push(look_at(answer.clone()));
                    }
                }
            }
        }
        if !buffer.is_empty() {
            let rest = std::mem::take(&mut buffer);
            let added = frame_text(format, &rest);
            unchecked += added.chars().count();
            answer.push_str(&added);
            if hold { held.push(Bytes::from(rest)); } else { yield Ok(Bytes::from(rest)); }
        }
        // What is still running, then the last window.
        while let Some((found, blocked, _)) = running.next().await {
            if let Some((name, why)) = blocked {
                yield Ok(stop(&found, &name, &why));
                return;
            }
            note(&auth, &found);
            observe(&state, &found);
        }
        if unchecked > 0 || (hold && !held.is_empty()) {
            let (found, blocked, _) = look_at(answer).await;
            if let Some((name, why)) = blocked {
                yield Ok(stop(&found, &name, &why));
                return;
            }
            note(&auth, &found);
            observe(&state, &found);
        }
        for frame in held.drain(..) {
            yield Ok(frame);
        }
    };
    Body::from_stream(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str) -> TextRef {
        TextRef { pointer: "/x".into(), role: "user".into(), text: text.into() }
    }

    #[test]
    fn later_masks_apply_over_earlier_ones() {
        let mut refs = vec![r("call 555-0100 or mail a@b.test"), r("fine")];
        let changed = apply_masks(
            &mut refs,
            &[
                vec![Some("call [PHONE] or mail a@b.test".into()), None],
                vec![Some("call [PHONE] or mail [EMAIL]".into()), None],
            ],
        );
        assert_eq!(refs[0].text, "call [PHONE] or mail [EMAIL]");
        assert_eq!(changed, vec![Some("call [PHONE] or mail [EMAIL]".into()), None]);
    }

    #[test]
    fn stream_frames_are_found_in_either_line_ending() {
        assert_eq!(frame_end(b"data: a\n\ndata: b"), Some(9));
        assert_eq!(frame_end(b"data: a\r\n\r\ndata: b"), Some(11));
        assert_eq!(frame_end(b"data: a"), None);
        assert_eq!(frame_text(Format::Chat, b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n"), "Hi");
        assert_eq!(
            frame_text(Format::Messages, b"event: content_block_delta\ndata: {\"delta\":{\"text\":\"Hi\"}}\n\n"),
            "Hi"
        );
        assert_eq!(frame_text(Format::Chat, b"data: [DONE]\n\n"), "");
    }

    #[test]
    fn a_request_can_name_guardrails_and_they_are_taken_out_of_the_body() {
        let mut raw = serde_json::json!({"model": "m", "guardrails": ["pii"], "messages": []});
        let mut headers = HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_static("toxicity, pii"));
        let (named, taken) = named_by(&mut raw, &headers);
        assert!(taken && raw.get("guardrails").is_none());
        assert_eq!(named, vec!["pii", "toxicity", "pii"]);
    }

    #[test]
    fn blocks_say_which_guardrail_and_why_in_each_style() {
        let e = blocked_error("pii", "a card number", false);
        assert_eq!(e.status(), 400);
        let openai = error_body(Format::Chat, &e);
        assert!(openai["error"]["message"].as_str().unwrap().contains("guardrail pii: a card number"));
        assert_eq!(openai["error"]["param"], "guardrail:pii");
        assert_eq!(error_body(Format::Messages, &e)["type"], "error");
        assert!(String::from_utf8_lossy(&error_frame(Format::Messages, &e)).starts_with("event: error\n"));
    }
}
