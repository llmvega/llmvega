//! Records what each data-plane request did, at one point every route passes through.
//!
//! Handlers say what they know through the request's [`RequestNote`] and the response's extensions.
//! This reads usage from the response in the client's own format, so forwarded and translated requests
//! are counted alike, without holding up a stream. A stream the client abandons is still recorded,
//! with estimated usage, because the provider may well have charged for it.

use std::{
    convert::Infallible,
    future::Future,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::Next,
    response::Response,
};
use bytes::BytesMut;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use lv_core::{CostBreakdown, CostContext, ExecMeta};
use lv_store::UsageEvent;
use lv_types::Usage;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, AuthContext};

const MAX_BUFFERED: usize = 128 * 1024 * 1024;
/// The content type of the AWS event streams Bedrock streams in.
const AWS_EVENT_STREAM: &str = "application/vnd.amazon.eventstream";
/// Rough token size, for estimates only. The same rule the executor uses.
const CHARS_PER_TOKEN: u64 = 4;
/// The most kept of an error's message, under `usage.store_error_messages`.
const MOST_ERROR_MESSAGE: usize = 1000;
/// Runs this long, among letters and digits, are taken for credentials in an error's message.
const CREDENTIAL_LENGTH: usize = 20;

/// What a handler has learned about its request, for recording when it finishes.
#[derive(Debug, Default, Clone)]
pub struct RequestDetails {
    pub model: Option<String>,
    pub tags: Vec<String>,
    pub session_id: Option<String>,
    pub end_user: Option<String>,
    pub service_tier: Option<String>,
    /// Characters in an input to be spoken.
    pub input_chars: u64,
    /// Usage, when the handler already has it and the response may not show it.
    pub usage: Option<Usage>,
    /// The budgets this request was checked against, so its spend lands on the same counters.
    pub budgets: Vec<crate::budgets::AppliedBudget>,
    /// Whether this request is being recorded: true of model calls, not of token counting.
    pub metered: bool,
    /// Slots and token reservations to settle when it finishes, and when they were taken.
    pub limit_hold: Option<(crate::rate_limits::LimitHold, i64)>,
    pub limit_view: Option<crate::rate_limits::LimitView>,
    /// Limited access groups this request falls in.
    pub access_groups: Vec<String>,
    /// The key's own budget, if it has one: which, how much is spent, and the limit, in counter units.
    pub key_budget: Option<(Uuid, i64, Option<i64>)>,
    /// Set when bodies are being kept.
    pub body_policy: Option<Arc<BodyPolicy>>,
    pub request_body: Option<Arc<Value>>,
    /// Whether this request may ask not to be logged, and whether it has.
    pub allow_no_log: bool,
    pub no_log: bool,
    /// What the cache did, the key it looked under, and where to keep this response.
    pub(crate) cache: Option<crate::cache::CacheNote>,
    pub(crate) cache_key: Option<String>,
    pub(crate) cache_store: Option<crate::cache::PendingStore>,
    /// What each guardrail made of this request.
    pub(crate) guardrails: Vec<lv_guardrails::Outcome>,
    /// Whether guardrails that look at the answer, or alongside the call, apply.
    pub(crate) guardrails_after: bool,
    /// Set when what this request does is recorded elsewhere (a background response's run).
    pub(crate) not_recorded: bool,
}

/// What `usage.store_bodies` keeps.
#[derive(Debug, Clone)]
pub struct BodyPolicy {
    pub max_bytes: usize,
    pub redact: Vec<String>,
    /// `logging_only` guardrails, which mask every string they find something in.
    pub masks: Arc<Vec<lv_guardrails::builtin::BuiltinSettings>>,
}

/// Masks, with each `logging_only` guardrail, every string in a body that it finds something in.
fn mask_strings(value: &mut Value, masks: &[lv_guardrails::builtin::BuiltinSettings]) {
    match value {
        Value::String(s) => {
            for m in masks {
                if let Some(out) = lv_guardrails::builtin::mask_text(m, s) {
                    *s = out;
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| mask_strings(v, masks)),
        Value::Object(fields) => fields.values_mut().for_each(|v| mask_strings(v, masks)),
        _ => {}
    }
}

impl BodyPolicy {
    /// A body as it should be stored: without secrets, masked by `logging_only` guardrails, and
    /// cut short past the limit.
    fn prepare(&self, mut body: Value) -> Value {
        lv_store::redact_body(&mut body, &self.redact);
        if !self.masks.is_empty() {
            mask_strings(&mut body, &self.masks);
        }
        let text = body.to_string();
        if text.len() <= self.max_bytes {
            return body;
        }
        let mut end = self.max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        json!({"truncated": true, "bytes": text.len(), "preview": &text[..end]})
    }
}

#[derive(Debug, Default)]
pub struct RequestNote(Mutex<RequestDetails>);

impl RequestNote {
    pub(crate) fn update(&self, change: impl FnOnce(&mut RequestDetails)) {
        change(&mut self.0.lock().unwrap());
    }

    pub(crate) fn snapshot(&self) -> RequestDetails {
        self.0.lock().unwrap().clone()
    }

    /// What is known about a request, for a run of its own later (a background response): the
    /// budgets it is charged to and who it is for, without what this request holds or has used.
    pub(crate) fn fresh_copy(&self) -> RequestNote {
        let mut details = self.snapshot();
        details.usage = None;
        details.metered = false;
        details.limit_hold = None;
        details.limit_view = None;
        details.cache = None;
        details.cache_key = None;
        details.cache_store = None;
        details.guardrails.clear();
        details.not_recorded = false;
        RequestNote(Mutex::new(details))
    }

    /// Reads what can be told from a request body.
    pub(crate) fn record_request(&self, model: &str, raw: Option<&Value>, end_user: Option<&str>) {
        let string = |value: Option<&Value>| value.and_then(Value::as_str).map(String::from);
        self.update(|note| {
            note.model = Some(model.to_string());
            note.end_user = end_user.map(String::from);
            let Some(raw) = raw else {
                return;
            };
            let metadata = raw.get("metadata");
            let asked_no_log = metadata.and_then(|m| m.get("no_log")).is_some_and(|v| {
                v.as_bool() == Some(true) || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("true"))
            });
            if asked_no_log && note.allow_no_log {
                note.no_log = true;
                note.body_policy = None;
            }
            let list = |value: Option<&Value>| -> Vec<String> {
                value
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                    .unwrap_or_default()
            };
            note.tags.extend(list(raw.get("tags")));
            note.tags.extend(list(metadata.and_then(|m| m.get("tags"))));
            note.tags.sort();
            note.tags.dedup();
            if note.session_id.is_none() {
                note.session_id = string(metadata.and_then(|m| m.get("session_id")));
            }
            note.service_tier = string(raw.get("service_tier")).filter(|t| !matches!(t.as_str(), "auto" | "default"));
            note.input_chars = raw.get("input").and_then(Value::as_str).map_or(0, |s| s.chars().count() as u64);
            if let Some(policy) = &note.body_policy {
                note.request_body = Some(Arc::new(policy.prepare(raw.clone())));
            }
        });
    }
}

/// Which kind of data-plane request this is, and how its usage is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Chat,
    Completion,
    Embedding,
    Rerank,
    Messages,
    Responses,
    Compaction,
    Gemini,
    Image,
    Speech,
    Transcription,
    Moderation,
    /// Reading a document's text (`/v1/ocr`), paid by the page.
    Ocr,
    /// A web search (`/v1/search`), paid by the query.
    Search,
    /// A call of an MCP server's tool, paid by the call where it has a price.
    McpCall,
    /// A request passed through to a provider's own API, or another service, as it was sent.
    PassThrough,
}

/// A failed response's stable error code (`rate_limited`, `not_found`, …), as a response extension.
/// Recorded in place of what the body says, since the Anthropic and Gemini formats carry no `code`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ErrorCode(pub(crate) &'static str);

/// What a request costs when no model's prices say: a search tool's price a query. A response
/// extension.
#[derive(Debug, Clone)]
pub(crate) struct Charged(pub(crate) CostBreakdown);

/// What a pass-through route knows of its request, as a response extension: the route, and the
/// provider, deployment and model as the request named it, where there are any.
#[derive(Debug, Clone, Default)]
pub(crate) struct PassThroughMeta {
    pub(crate) route: String,
    pub(crate) provider: Option<String>,
    pub(crate) deployment_id: Option<String>,
    pub(crate) model: Option<String>,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Chat => "chat",
            Kind::Completion => "completion",
            Kind::Embedding => "embedding",
            Kind::Rerank => "rerank",
            Kind::Messages => "messages",
            Kind::Responses => "responses",
            Kind::Compaction => "compaction",
            Kind::Gemini => "gemini",
            Kind::Image => "image",
            Kind::Speech => "speech",
            Kind::Transcription => "transcription",
            Kind::Moderation => "moderation",
            Kind::Ocr => "ocr",
            Kind::Search => "search",
            Kind::McpCall => "mcp_call",
            Kind::PassThrough => "pass_through",
        }
    }

    /// `None` for what is not a model call: reading stored responses, listing models, counting tokens.
    pub(crate) fn of(method: &Method, path: &str) -> Option<Self> {
        if method != Method::POST {
            return None;
        }
        Some(match path {
            // A retrieval query is a chat completion, given what was found first.
            "/v1/chat/completions" | "/chat/completions" | "/v1/rag/query" => Kind::Chat,
            "/v1/completions" | "/completions" => Kind::Completion,
            "/v1/embeddings" | "/embeddings" => Kind::Embedding,
            "/v1/rerank" | "/v2/rerank" | "/rerank" => Kind::Rerank,
            "/v1/messages" => Kind::Messages,
            "/v1/responses" => Kind::Responses,
            "/v1/responses/compact" => Kind::Compaction,
            "/v1/images/generations" | "/v1/images/edits" | "/v1/images/variations" => Kind::Image,
            "/v1/audio/speech" => Kind::Speech,
            "/v1/audio/transcriptions" | "/v1/audio/translations" => Kind::Transcription,
            "/v1/moderations" => Kind::Moderation,
            "/v1/ocr" | "/ocr" => Kind::Ocr,
            "/v1/search" => Kind::Search,
            p if p.starts_with("/v1/search/") => Kind::Search,
            p if p.starts_with("/v1beta/models/") && !p.ends_with(":countTokens") => Kind::Gemini,
            _ => return None,
        })
    }
}

/// Marks the request as a model call, which rate limits count, on a route this module's layer does
/// not see (Realtime, pass-through, videos, batches, vector stores). Without it the limits pass the
/// request over, as they do token counting, which reaches the same admission without being a call.
pub(crate) fn counts_as_call(auth: &crate::AuthContext) {
    auth.note.update(|note| note.metered = true);
}

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(0)
}

/// Usage in Anthropic's shape, where input excludes what the cache served. `base` holds what an
/// earlier event of the same stream reported.
fn anthropic_usage(u: &Value, base: &Usage) -> Usage {
    let or = |field: &str, earlier: u64| u.get(field).and_then(Value::as_u64).unwrap_or(earlier);
    let cache_read = or("cache_read_input_tokens", base.cache_read_tokens);
    let cache_write = or("cache_creation_input_tokens", base.cache_write_tokens);
    let earlier_input = base.prompt_tokens.saturating_sub(base.cache_read_tokens + base.cache_write_tokens);
    let prompt = or("input_tokens", earlier_input) + cache_read + cache_write;
    let completion = or("output_tokens", base.completion_tokens);
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cache_write_1h_tokens: u
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(base.cache_write_1h_tokens),
        ..Default::default()
    }
}

fn gemini_usage(u: &Value) -> Usage {
    let prompt = number(u.get("promptTokenCount"));
    let thoughts = number(u.get("thoughtsTokenCount"));
    let completion = number(u.get("candidatesTokenCount")) + thoughts;
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        cache_read_tokens: number(u.get("cachedContentTokenCount")),
        reasoning_tokens: thoughts,
        ..Default::default()
    }
}

fn responses_usage(u: &Value) -> Usage {
    let prompt = number(u.get("input_tokens"));
    let completion = number(u.get("output_tokens"));
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        cache_read_tokens: number(u.pointer("/input_tokens_details/cached_tokens")),
        reasoning_tokens: number(u.pointer("/output_tokens_details/reasoning_tokens")),
        ..Default::default()
    }
}

/// Usage in whichever provider's shape a passed-through response or stream event has it.
fn pass_through_usage(doc: &Value, base: &Usage) -> Option<Usage> {
    // Gemini answers a stream asked for without SSE as one array of its chunks.
    if let Some(items) = doc.as_array() {
        return items.iter().rev().find_map(|item| pass_through_usage(item, base));
    }
    if let Some(u) = doc.get("usageMetadata") {
        return Some(gemini_usage(u));
    }
    // The last chunk of a Bedrock InvokeModel stream.
    if let Some(m) = doc.get("amazon-bedrock-invocationMetrics") {
        return Some(Usage::new(number(m.get("inputTokenCount")), number(m.get("outputTokenCount"))));
    }
    let u = doc
        .get("usage")
        .or_else(|| doc.pointer("/message/usage"))
        .or_else(|| doc.pointer("/response/usage"))
        .or_else(|| doc.pointer("/delta/usage"))
        .or_else(|| doc.get("meta"))
        .filter(|u| u.is_object())?;
    // Cohere.
    if let Some(billed) = u.get("billed_units") {
        return Some(Usage::new(number(billed.get("input_tokens")), number(billed.get("output_tokens"))));
    }
    // Bedrock Converse, whose input excludes what the cache served.
    if u.get("inputTokens").is_some() || u.get("outputTokens").is_some() {
        let (read, write) = (number(u.get("cacheReadInputTokens")), number(u.get("cacheWriteInputTokens")));
        let prompt = number(u.get("inputTokens")) + read + write;
        let completion = number(u.get("outputTokens"));
        return Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cache_read_tokens: read,
            cache_write_tokens: write,
            ..Default::default()
        });
    }
    if u.get("prompt_tokens").is_some() || u.get("completion_tokens").is_some() {
        return Some(lv_types::wire::openai_chat::parse_usage(u));
    }
    // The Responses API, whose input includes what the cache served.
    if u.get("input_tokens_details").is_some() || u.get("output_tokens_details").is_some() {
        return Some(responses_usage(u));
    }
    // Anthropic.
    if u.get("input_tokens").is_some() || u.get("output_tokens").is_some() {
        return Some(anthropic_usage(u, base));
    }
    None
}

/// Usage reported by one JSON document: a whole response or one stream event.
fn usage_in(kind: Kind, doc: &Value, base: &Usage) -> Option<Usage> {
    match kind {
        Kind::PassThrough => pass_through_usage(doc, base),
        Kind::Messages => {
            let u = doc.get("usage").or_else(|| doc.pointer("/message/usage"))?;
            Some(anthropic_usage(u, base))
        }
        Kind::Gemini => doc.get("usageMetadata").map(gemini_usage),
        Kind::Responses | Kind::Compaction => {
            doc.get("usage").or_else(|| doc.pointer("/response/usage")).filter(|u| !u.is_null()).map(responses_usage)
        }
        // Tokens a rerank read, where its provider prices them (Voyage, Jina, Together).
        Kind::Rerank => doc
            .pointer("/meta/billed_units/input_tokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .map(|n| Usage::new(n, 0)),
        Kind::Moderation | Kind::Ocr | Kind::Search | Kind::McpCall => None,
        _ => doc.get("usage").filter(|u| !u.is_null()).map(lv_types::wire::openai_chat::parse_usage),
    }
}

/// The text a stream event adds to its response, for estimating usage if the stream stops early.
fn text_in(kind: Kind, event: &Value) -> usize {
    let len = |value: Option<&Value>| value.and_then(Value::as_str).map_or(0, str::len);
    match kind {
        Kind::Messages => len(event.pointer("/delta/text")),
        Kind::Responses => {
            if event.get("type").and_then(Value::as_str) == Some("response.output_text.delta") {
                len(event.get("delta"))
            } else {
                0
            }
        }
        Kind::Gemini => len(event.pointer("/candidates/0/content/parts/0/text")),
        Kind::PassThrough => {
            let responses = event.get("type").and_then(Value::as_str) == Some("response.output_text.delta");
            len(event.pointer("/choices/0/delta/content"))
                + len(event.pointer("/choices/0/text"))
                + len(event.pointer("/delta/text"))
                + len(event.pointer("/candidates/0/content/parts/0/text"))
                + len(event.pointer("/delta/message/content/text"))
                + if responses { len(event.get("delta")) } else { 0 }
        }
        _ => len(event.pointer("/choices/0/delta/content")) + len(event.pointer("/choices/0/text")),
    }
}

/// Counts a finished request towards its budgets, and gives back what it held against rate limits.
fn settle(recording: &Recording, cost: Option<&CostBreakdown>, tokens: u64) -> impl Future<Output = ()> + use<> {
    let total = cost.map(|c| c.total).unwrap_or_default();
    let provider = recording.provider_and_model().0;
    let (state, auth, meta) = (recording.state.clone(), recording.auth.clone(), recording.meta.clone());
    async move {
        crate::rate_limits::settle(state.clone(), auth.clone(), tokens).await;
        crate::budgets::record(state, auth, meta, provider, total).await;
    }
}

/// States what the key has spent and has left, for a key with a budget of its own.
fn set_key_headers(headers: &mut HeaderMap, note: &RequestNote) {
    let Some((_, spent, limit)) = note.snapshot().key_budget else {
        return;
    };
    let amount = |units: i64| HeaderValue::from_str(&crate::budgets::to_amount(units).normalize().to_string()).ok();
    if let Some(value) = amount(spent) {
        headers.insert("x-llmvega-key-spend", value);
    }
    if let Some(value) = limit.and_then(|limit| amount((limit - spent).max(0))) {
        headers.insert("x-llmvega-key-remaining-budget", value);
    }
}

fn set_limit_headers(headers: &mut HeaderMap, view: Option<crate::rate_limits::LimitView>) {
    let Some(view) = view else {
        return;
    };
    for (name, value) in [
        ("x-ratelimit-limit-requests", view.limit_requests),
        ("x-ratelimit-remaining-requests", view.remaining_requests),
        ("x-ratelimit-limit-tokens", view.limit_tokens),
        ("x-ratelimit-remaining-tokens", view.remaining_tokens),
    ] {
        if let Some(value) = value {
            headers.insert(name, HeaderValue::from(value));
        }
    }
}

struct Recording {
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    kind: Kind,
    request_id: Uuid,
    started_at: DateTime<Utc>,
    client_ip: Option<String>,
    request_bytes: u64,
    meta: Option<ExecMeta>,
    /// Set for a passed-through request.
    pass: Option<PassThroughMeta>,
    /// Set for a request whose price is known without a model's.
    charged: Option<CostBreakdown>,
    http_status: u16,
    stream: bool,
    extra_tags: Vec<String>,
    session_header: Option<String>,
    response_body: Option<Value>,
    error_message: Option<String>,
    trace_id: Option<String>,
}

impl Recording {
    fn context<'a>(&self, details: &'a RequestDetails, doc: Option<&Value>) -> CostContext<'a> {
        let images = match self.kind {
            Kind::Image => doc.and_then(|d| d.get("data")).and_then(Value::as_array).map_or(0, |a| a.len() as u64),
            _ => 0,
        };
        let seconds = match self.kind {
            // `verbose_json` gives the audio's `duration`; `json` from newer models (and from the
            // providers translated to OpenAI's shape) gives `usage.seconds`.
            Kind::Transcription => doc
                .and_then(|d| d.get("duration").or_else(|| d.pointer("/usage/seconds")))
                .and_then(|d| d.as_f64().map(|f| f.to_string()).or_else(|| d.as_str().map(String::from)))
                .and_then(|text| lv_pricing::parse_price(&text))
                .unwrap_or_default(),
            _ => Decimal::ZERO,
        };
        let pages = match self.kind {
            Kind::Ocr => number(doc.and_then(|d| d.pointer("/usage_info/pages_processed"))),
            _ => 0,
        };
        CostContext {
            service_tier: details.service_tier.as_deref(),
            pages,
            images,
            seconds,
            characters: if self.kind == Kind::Speech { details.input_chars } else { 0 },
            queries: u64::from(self.kind == Kind::Rerank),
            ..Default::default()
        }
    }

    fn cost(&self, usage: &Usage, details: &RequestDetails, doc: Option<&Value>) -> Option<CostBreakdown> {
        if let Some(charged) = &self.charged {
            return Some(charged.clone().normalized());
        }
        let context = self.context(details, doc);
        let cost = match (&self.meta, &self.pass) {
            (Some(meta), _) => self.state.engine.cost(meta, usage, &context),
            (None, Some(PassThroughMeta { deployment_id: Some(id), model: Some(model), .. })) => {
                self.state.engine.pass_through_cost(id, model, usage, &context)
            }
            _ => None,
        };
        cost.map(CostBreakdown::normalized)
    }

    /// The provider and the model it served, as far as is known.
    fn provider_and_model(&self) -> (Option<String>, Option<String>) {
        if let Some((provider, model)) = self.meta.as_ref().and_then(|m| self.state.engine.deployment_target(m)) {
            return (Some(provider), Some(model));
        }
        self.pass.as_ref().map_or((None, None), |p| (p.provider.clone(), p.model.clone()))
    }

    fn emit(
        &self,
        usage: &Usage,
        cost: Option<CostBreakdown>,
        status: &str,
        error_code: Option<String>,
        first_token_at: Option<DateTime<Utc>>,
    ) {
        let (pipeline, metrics) = (&self.state.usage, &self.state.metrics);
        if pipeline.is_none() && metrics.is_none() {
            return;
        }
        let details = self.auth.note.snapshot();
        if details.not_recorded {
            return;
        }
        let key_budget = details.key_budget;
        let (provider, upstream) = self.provider_and_model();
        let mut tags = details.tags;
        tags.extend(self.extra_tags.iter().cloned());
        if let Some(pass) = &self.pass {
            tags.push(format!("pass_through:{}", pass.route));
        }
        tags.sort();
        tags.dedup();
        let event = UsageEvent {
            request_id: self.request_id,
            started_at: self.started_at,
            first_token_at,
            ended_at: Utc::now(),
            call_type: self.kind.name().to_string(),
            status: status.to_string(),
            http_status: self.http_status,
            error_code,
            api_key_id: self.auth.key_id,
            user_id: self.auth.user_id,
            team_id: self.auth.team_id,
            project_id: self.auth.project_id,
            organization_id: self.auth.organization_id,
            end_user: details.end_user,
            requested_model: details.model,
            model_group: self.meta.as_ref().map(|m| m.model_group.clone()).filter(|g| !g.is_empty()),
            deployment_id: self
                .meta
                .as_ref()
                .map(|m| m.deployment_id.clone())
                .or_else(|| self.pass.as_ref().and_then(|p| p.deployment_id.clone()))
                .filter(|d| !d.is_empty()),
            provider,
            upstream_model: upstream,
            attempts: self.meta.as_ref().map_or(0, |m| m.attempts),
            fallbacks: self.meta.as_ref().map(|m| m.fallbacks.clone()).unwrap_or_default(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            usage_estimated: usage.estimated,
            cost: cost.as_ref().map(|c| c.total),
            cost_breakdown: cost.map(|c| json!(c)),
            stream: self.stream,
            tags,
            session_id: details.session_id.or_else(|| self.session_header.clone()),
            client_ip: self.client_ip.clone(),
            access_groups: details.access_groups,
            request_body: details.request_body.as_deref().cloned(),
            response_body: self.response_body.clone(),
            error_message: self.error_message.clone(),
            trace_id: self.trace_id.clone(),
            cache_hit: details.cache.is_some_and(|c| c.hit),
            saved_tokens: details.cache.map_or(0, |c| c.saved_tokens),
            saved_cost: details.cache.and_then(|c| c.saved_cost),
            guardrails: (!details.guardrails.is_empty()).then(|| json!(details.guardrails)),
        };
        if let Some(metrics) = metrics {
            metrics.observe(&event, self.meta.as_ref().map_or(Duration::ZERO, |m| m.queued));
            if let Some((_, spent, limit)) = key_budget {
                let amount = |units: i64| f64::try_from(crate::budgets::to_amount(units)).unwrap_or(0.0);
                metrics.observe_key_budget(self.auth.key_id, amount(spent), limit.map(amount));
            }
        }
        if let Some(pipeline) = pipeline {
            pipeline.emit(event);
        }
    }

    /// Whether to keep bodies of this request: the configuration's call, or its key's or team's,
    /// unless it asked not to.
    fn body_policy(&self) -> Option<Arc<BodyPolicy>> {
        self.auth.note.snapshot().body_policy
    }

    /// Keeps what this failure said, where that is wanted.
    fn keep_error_message(&mut self, message: impl FnOnce() -> Option<String>) {
        if self.state.store_error_messages && !self.auth.note.snapshot().no_log {
            self.error_message = message();
        }
    }

    fn estimated_usage(&self, text_bytes: usize) -> Usage {
        let prompt = self.request_bytes / CHARS_PER_TOKEN;
        let completion = text_bytes as u64 / CHARS_PER_TOKEN;
        Usage { estimated: true, ..Usage::new(prompt, completion) }
    }
}

fn error_code_in(body: &[u8]) -> Option<String> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    let error = doc.get("error")?;
    if let Some(code) = error.get("code").and_then(Value::as_str) {
        return Some(code.to_string());
    }
    // The gateway's own Gemini-format errors carry it as an ErrorInfo's reason.
    let reason = error.get("details").and_then(Value::as_array).and_then(|details| {
        details.iter().find(|d| d["domain"] == lv_types::wire::gemini_generate::ERROR_DOMAIN)?["reason"].as_str()
    });
    if let Some(reason) = reason {
        return Some(reason.to_ascii_lowercase());
    }
    let named = error.get("type").or_else(|| error.get("status")).and_then(Value::as_str)?;
    Some(stable_code(named).unwrap_or(named).to_string())
}

/// The stable code for a provider's own error type (Anthropic) or status (Google), so that its
/// failures are counted with everyone else's.
fn stable_code(named: &str) -> Option<&'static str> {
    Some(match named {
        "invalid_request_error" | "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => "bad_request",
        "authentication_error" | "UNAUTHENTICATED" => "authentication_failed",
        "permission_error" | "PERMISSION_DENIED" => "permission_denied",
        "not_found_error" | "NOT_FOUND" => "not_found",
        "rate_limit_error" | "RESOURCE_EXHAUSTED" => "rate_limited",
        "overloaded_error" | "UNAVAILABLE" => "service_unavailable",
        "DEADLINE_EXCEEDED" | "timeout_error" => "timeout",
        "api_error" | "INTERNAL" | "UNKNOWN" => "internal_server_error",
        _ => return None,
    })
}

/// What an error says, shortened, with anything that looks like a credential taken out.
fn error_message_in(body: &[u8]) -> Option<String> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    let message = doc.pointer("/error/message").and_then(Value::as_str)?;
    Some(clean_error_message(message))
}

fn clean_error_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len().min(MOST_ERROR_MESSAGE));
    let mut run = String::new();
    let is_run = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+' | '=');
    let finish = |run: &mut String, out: &mut String| {
        if run.len() >= CREDENTIAL_LENGTH {
            out.push_str("[removed]");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in message.chars() {
        if is_run(c) {
            run.push(c);
        } else {
            finish(&mut run, &mut out);
            out.push(c);
        }
    }
    finish(&mut run, &mut out);
    if out.len() > MOST_ERROR_MESSAGE {
        let mut end = MOST_ERROR_MESSAGE;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// What the response cost, and what each part of it came to: input and output always, the other
/// parts where they cost something, and, where `pricing.discounts` or `pricing.margins` changed it,
/// the price before that and the difference.
fn set_cost_header(headers: &mut HeaderMap, cost: Option<&CostBreakdown>) {
    let Some(c) = cost else {
        return;
    };
    let mut put = |name: &'static str, amount: Decimal| {
        if let Ok(value) = HeaderValue::from_str(&amount.to_string()) {
            headers.insert(name, value);
        }
    };
    put("x-llmvega-response-cost", c.total);
    put("x-llmvega-response-cost-input", c.input.normalize());
    put("x-llmvega-response-cost-output", c.output.normalize());
    for (name, amount) in [
        ("x-llmvega-response-cost-cache-read", c.cache_read),
        ("x-llmvega-response-cost-cache-write", c.cache_write),
        ("x-llmvega-response-cost-reasoning", c.reasoning),
        ("x-llmvega-response-cost-media", c.media),
        ("x-llmvega-response-cost-tools", c.tools),
    ] {
        if !amount.is_zero() {
            put(name, amount.normalize());
        }
    }
    if !c.adjustment.is_zero() {
        put("x-llmvega-response-cost-original", (c.total - c.adjustment).normalize());
        put("x-llmvega-response-cost-adjustment", c.adjustment.normalize());
    }
}

/// The middleware form, for routes behind `auth::require_key`.
pub(crate) async fn layer(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let Some(kind) = Kind::of(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let Some(auth) = request.extensions().get::<Arc<AuthContext>>().cloned() else {
        return next.run(request).await;
    };
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let client_ip = crate::auth::request_ip(&state, peer, request.headers()).map(|ip| ip.to_string());
    let headers = request.headers().clone();
    around(state, auth, kind, client_ip, &headers, next.run(request)).await
}

/// Runs a request and records it. Also used directly by WebSocket mode, whose messages do not pass
/// through the middleware.
pub(crate) async fn around(
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    kind: Kind,
    client_ip: Option<String>,
    headers: &HeaderMap,
    call: impl Future<Output = Response>,
) -> Response {
    let started_at = Utc::now();
    let header_text =
        |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    let extra_tags: Vec<String> = header_text("x-llmvega-tags")
        .map(|t| t.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let session_header = header_text("x-llmvega-session-id").map(String::from);
    let asked_no_log = header_text("x-llmvega-no-log").is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    let request_bytes = header_text("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    // Before the call, because budgets on tags and sessions are checked during it.
    auth.note.update(|note| {
        note.tags.extend(extra_tags.iter().cloned());
        note.session_id = session_header.clone();
        note.metered = true;
        note.allow_no_log = state.allow_no_log;
        note.no_log = state.allow_no_log && asked_no_log;
        note.body_policy = match (note.no_log, auth.store_bodies) {
            (true, _) | (false, Some(false)) => None,
            (false, Some(true)) => Some(state.body_policy.clone().unwrap_or_else(|| state.body_template.clone())),
            (false, None) => state.body_policy.clone(),
        };
        if let (Some(policy), Some(registry)) = (&note.body_policy, &state.guardrails) {
            let masks = registry.log_masks();
            if !masks.is_empty() {
                note.body_policy = Some(Arc::new(BodyPolicy { masks, ..(**policy).clone() }));
            }
        }
    });
    // Until the answer starts: a stream that has begun is not hanging.
    let waiting = state.alerts.as_ref().map(|alerts| alerts.wait(kind.name(), auth.clone()));
    let response = call.await;
    drop(waiting);
    let (mut parts, body) = response.into_parts();
    set_limit_headers(&mut parts.headers, auth.note.snapshot().limit_view);
    let request_id = parts
        .headers
        .get("x-llmvega-call-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(Uuid::now_v7);
    let status = parts.status;
    let content_type =
        parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let stream = content_type.starts_with("text/event-stream") || content_type.starts_with(AWS_EVENT_STREAM);
    let mut recording = Recording {
        state: state.clone(),
        auth,
        kind,
        request_id,
        started_at,
        client_ip,
        request_bytes,
        meta: parts.extensions.get::<ExecMeta>().cloned(),
        pass: parts.extensions.get::<PassThroughMeta>().cloned(),
        charged: parts.extensions.get::<Charged>().map(|c| c.0.clone()),
        http_status: status.as_u16(),
        stream,
        extra_tags,
        session_header,
        response_body: None,
        error_message: None,
        trace_id: if state.tracing_enabled { crate::telemetry::current_trace_id() } else { None },
    };

    if parts.extensions.remove::<crate::cache::CacheServed>().is_some() {
        // Not a provider's response: no usage to read and nothing to pay, whatever it says inside.
        let first_token_at = stream.then(Utc::now);
        if !stream && let Some(policy) = recording.body_policy() {
            let (kept, rebuilt) = match to_bytes(body, MAX_BUFFERED).await {
                Ok(bytes) => (serde_json::from_slice(&bytes).ok().map(|doc| policy.prepare(doc)), Body::from(bytes)),
                Err(_) => (None, Body::empty()),
            };
            recording.response_body = kept;
            parts.headers.insert("x-llmvega-response-cost", HeaderValue::from_static("0"));
            settle(&recording, None, 0).await;
            set_key_headers(&mut parts.headers, &recording.auth.note);
            recording.emit(&Usage::default(), None, "success", None, first_token_at);
            return Response::from_parts(parts, rebuilt);
        }
        parts.headers.insert("x-llmvega-response-cost", HeaderValue::from_static("0"));
        settle(&recording, None, 0).await;
        set_key_headers(&mut parts.headers, &recording.auth.note);
        recording.emit(&Usage::default(), None, "success", None, first_token_at);
        return Response::from_parts(parts, body);
    }
    let cache_key = recording.auth.note.snapshot().cache_key;
    if let Some(key) = cache_key.filter(|_| status.is_success()) {
        parts.headers.insert("x-llmvega-cache-hit", HeaderValue::from_static("false"));
        if let Ok(value) = HeaderValue::from_str(&key) {
            parts.headers.insert("x-llmvega-cache-key", value);
        }
    }
    if stream && status.is_success() {
        return Response::from_parts(parts, tap_stream(recording, body, content_type));
    }
    let binary = !content_type.starts_with("application/json") && status.is_success();
    if binary {
        // Audio and the like, which there is nothing to read in and no reason to hold in memory.
        let details = recording.auth.note.snapshot();
        let usage = details.usage.unwrap_or_default();
        let cost = recording.cost(&usage, &details, None);
        set_cost_header(&mut parts.headers, cost.as_ref());
        settle(&recording, cost.as_ref(), usage.total_tokens).await;
        recording.emit(&usage, cost, "success", None, None);
        return Response::from_parts(parts, body);
    }
    let bytes = match to_bytes(body, MAX_BUFFERED).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(error = %e, "cannot read a response to record it");
            settle(&recording, None, 0).await;
            recording.emit(&Usage::default(), None, "error", Some("response_unreadable".into()), None);
            return Response::from_parts(parts, Body::empty());
        }
    };
    if !status.is_success() {
        if let Some(policy) = recording.body_policy() {
            recording.response_body = serde_json::from_slice(&bytes).ok().map(|doc| policy.prepare(doc));
        }
        recording.keep_error_message(|| error_message_in(&bytes));
        settle(&recording, None, 0).await;
        let code = parts.extensions.get::<ErrorCode>().map(|c| c.0.to_string()).or_else(|| error_code_in(&bytes));
        recording.emit(&Usage::default(), None, "error", code, None);
        return Response::from_parts(parts, Body::from(bytes));
    }
    let doc: Option<Value> = serde_json::from_slice(&bytes).ok();
    let details = recording.auth.note.snapshot();
    let usage =
        details.usage.or_else(|| doc.as_ref().and_then(|d| usage_in(kind, d, &Usage::default()))).unwrap_or_default();
    let cost = recording.cost(&usage, &details, doc.as_ref());
    set_cost_header(&mut parts.headers, cost.as_ref());
    if let (Some(policy), Some(doc)) = (recording.body_policy(), &doc) {
        recording.response_body = Some(policy.prepare(doc.clone()));
    }
    if let Some(pending) = details.cache_store.clone().filter(|_| doc.is_some()) {
        let total = cost.as_ref().map(|c| c.total);
        crate::cache::store_response(
            &state,
            pending,
            recording.meta.as_ref(),
            &usage,
            total,
            &content_type,
            bytes.to_vec(),
        );
    }
    // Counted before the client has its answer, so its next request sees it.
    settle(&recording, cost.as_ref(), usage.total_tokens).await;
    set_key_headers(&mut parts.headers, &recording.auth.note);
    recording.emit(&usage, cost, "success", None, None);
    Response::from_parts(parts, Body::from(bytes))
}

/// What has been seen of a stream, and recording it however the stream ends.
struct StreamWatch {
    recording: Recording,
    /// The request's span, which is to last as long as the stream does.
    span: tracing::Span,
    body_policy: Option<Arc<BodyPolicy>>,
    usage: Option<Usage>,
    last_doc: Option<Value>,
    first_token_at: Option<DateTime<Utc>>,
    text_bytes: usize,
    done: bool,
    failed: Option<String>,
    /// Events kept for storing, and how many bytes of them, or past how many that stopped.
    events: Vec<Value>,
    event_bytes: usize,
    events_cut: bool,
    /// The stream as sent, while it is to be cached and short enough to be.
    kept_for_cache: Option<Vec<u8>>,
    content_type: String,
}

impl StreamWatch {
    fn keep(&mut self, event: &Value) {
        let Some(policy) = &self.body_policy else {
            return;
        };
        if self.events_cut {
            return;
        }
        let mut event = event.clone();
        lv_store::redact_body(&mut event, &policy.redact);
        self.event_bytes += event.to_string().len();
        if self.event_bytes > policy.max_bytes {
            self.events_cut = true;
        } else {
            self.events.push(event);
        }
    }

    fn observe(&mut self, frame: &[u8]) {
        let Ok(text) = std::str::from_utf8(frame) else {
            return;
        };
        let mut said = None;
        for line in text.lines() {
            if let Some(code) = line.strip_prefix(lv_types::wire::anthropic_messages::ERROR_CODE_COMMENT) {
                said = Some(code.trim().to_string());
            } else if let Some(data) = line.strip_prefix("data:").map(str::trim)
                && let Ok(event) = serde_json::from_str::<Value>(data)
            {
                self.observe_event(event, data.as_bytes());
            }
        }
        // The gateway's own error event says its code beside it, which the event cannot hold.
        if said.is_some() && self.failed.is_some() {
            self.failed = said;
        }
    }

    /// One message of an AWS event stream. An InvokeModel stream carries each of the model's own
    /// events base64-encoded in `bytes`; a Converse stream carries its events as they are.
    fn observe_aws(&mut self, message: &lv_providers::EventStreamMessage) {
        if message.header(":message-type") == Some("exception") {
            self.failed = Some(message.header(":exception-type").unwrap_or("stream_error").to_string());
            self.recording.keep_error_message(|| Some(String::from_utf8_lossy(&message.payload).into_owned()));
            return;
        }
        let Ok(payload) = serde_json::from_slice::<Value>(&message.payload) else {
            return;
        };
        let inner = payload.get("bytes").and_then(Value::as_str).and_then(|b| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(b).ok()
        });
        match inner {
            Some(raw) => {
                if let Ok(event) = serde_json::from_slice::<Value>(&raw) {
                    self.observe_event(event, &raw);
                }
            }
            None => self.observe_event(payload, &message.payload),
        }
    }

    fn observe_event(&mut self, event: Value, raw: &[u8]) {
        self.keep(&event);
        let kind = self.recording.kind;
        let added = text_in(kind, &event);
        if added > 0 {
            self.text_bytes += added;
            self.first_token_at.get_or_insert_with(Utc::now);
        }
        let base = self.usage.unwrap_or_default();
        if let Some(usage) = usage_in(kind, &event, &base) {
            self.usage = Some(usage);
        }
        if event.get("error").is_some_and(|e| !e.is_null())
            || event.get("type").and_then(Value::as_str) == Some("response.failed")
        {
            self.failed = error_code_in(raw).or_else(|| Some("stream_error".into()));
            self.recording.keep_error_message(|| error_message_in(raw));
        }
        self.last_doc = Some(event);
    }

    /// Records the request, and answers the counting of its spend, which the caller runs however it can.
    fn finish(&mut self, status: &str) -> Option<impl Future<Output = ()> + use<>> {
        if self.done {
            return None;
        }
        self.done = true;
        let details = self.recording.auth.note.snapshot();
        let usage = details
            .usage
            .or_else(|| self.usage.take())
            .unwrap_or_else(|| self.recording.estimated_usage(self.text_bytes));
        let cost = self.recording.cost(&usage, &details, self.last_doc.as_ref());
        let failed = self.failed.take();
        // Only a stream that ran to its end is an answer. Any other is part of one.
        if status == "success"
            && failed.is_none()
            && let (Some(kept), Some(pending)) = (self.kept_for_cache.take(), details.cache_store.clone())
        {
            let total = cost.as_ref().map(|c| c.total);
            crate::cache::store_response(
                &self.recording.state,
                pending,
                self.recording.meta.as_ref(),
                &usage,
                total,
                &self.content_type,
                kept,
            );
        }
        let status = if failed.is_some() { "error" } else { status };
        if self.body_policy.is_some() {
            self.recording.response_body = Some(json!({"events": self.events, "truncated": self.events_cut}));
        }
        let counting = settle(&self.recording, cost.as_ref(), usage.total_tokens);
        self.recording.emit(&usage, cost, status, failed, self.first_token_at);
        Some(counting)
    }
}

/// A stream the client stops reading is dropped, and this is what records it.
impl Drop for StreamWatch {
    fn drop(&mut self) {
        // A span's end is when it was last entered.
        self.span.in_scope(|| {});
        if let Some(counting) = self.finish("client_disconnected")
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(counting);
        }
    }
}

/// Holds on to a stream for the cache, and lets go of it past the limit, so that a long stream
/// does not sit in memory only to be turned away when it ends.
fn keep_while_it_fits(kept: &mut Option<Vec<u8>>, chunk: &[u8], most: usize) {
    if let Some(held) = kept {
        held.extend_from_slice(chunk);
        if held.len() > most {
            *kept = None;
        }
    }
}

/// Passes a stream through unchanged, reading usage as it goes by.
fn tap_stream(recording: Recording, body: Body, content_type: String) -> Body {
    let mut upstream = body.into_data_stream();
    // Here and not below, where this runs only when the stream is first read, outside the span.
    let span = tracing::Span::current();
    let kept_for_cache = recording.auth.note.snapshot().cache_store.map(|_| Vec::new());
    let most_kept = crate::cache::most_entry_bytes(&recording.state);
    let out = async_stream::stream! {
        let mut watch = StreamWatch {
            body_policy: recording.body_policy(),
            span,
            recording,
            usage: None,
            last_doc: None,
            first_token_at: None,
            text_bytes: 0,
            done: false,
            failed: None,
            events: vec![],
            event_bytes: 0,
            events_cut: false,
            kept_for_cache,
            content_type,
        };
        let mut buffer = BytesMut::new();
        // An event stream that cannot be read is still passed on, unread.
        let mut aws = watch.content_type.starts_with(AWS_EVENT_STREAM).then(|| Some(lv_providers::EventStreamDecoder::new()));
        while let Some(chunk) = upstream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    watch.failed = Some("stream_error".into());
                    tracing::warn!(error = %e, "a response stream failed");
                    break;
                }
            };
            keep_while_it_fits(&mut watch.kept_for_cache, &chunk, most_kept);
            if let Some(reading) = aws.as_mut() {
                if let Some(decoder) = reading {
                    match decoder.push(&chunk) {
                        Ok(messages) => messages.iter().for_each(|m| watch.observe_aws(m)),
                        Err(e) => {
                            tracing::warn!(error = %e, "cannot read an event stream to record it");
                            *reading = None;
                        }
                    }
                }
            } else {
                buffer.extend_from_slice(&chunk);
                while let Some(end) = frame_end(&buffer) {
                    let frame = buffer.split_to(end);
                    watch.observe(&frame);
                }
            }
            yield Ok::<Bytes, Infallible>(chunk);
        }
        if !buffer.is_empty() {
            watch.observe(&buffer);
        }
        if let Some(counting) = watch.finish("success") {
            counting.await;
        }
    };
    Body::from_stream(out)
}

fn frame_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|at| at + 2)
        .or_else(|| buffer.windows(4).position(|w| w == b"\r\n\r\n").map(|at| at + 4))
}

/// For handlers: states usage that the response will not show.
pub(crate) fn note_usage(auth: &AuthContext, usage: &Usage) {
    auth.note.update(|note| note.usage = Some(*usage));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_past_the_limit_is_let_go_of() {
        let mut kept = Some(vec![]);
        keep_while_it_fits(&mut kept, b"12345", 8);
        keep_while_it_fits(&mut kept, b"678", 8);
        assert_eq!(kept.as_deref(), Some(b"12345678".as_slice()), "up to the limit is fine");
        keep_while_it_fits(&mut kept, b"9", 8);
        assert_eq!(kept, None);
        keep_while_it_fits(&mut kept, b"more", 8);
        assert_eq!(kept, None, "and it stays let go of");
    }

    #[test]
    fn calls_are_told_apart_from_everything_else() {
        let post = Method::POST;
        assert_eq!(Kind::of(&post, "/v1/chat/completions"), Some(Kind::Chat));
        assert_eq!(Kind::of(&post, "/v1beta/models/g:generateContent"), Some(Kind::Gemini));
        assert_eq!(Kind::of(&post, "/v1beta/models/g:countTokens"), None);
        assert_eq!(Kind::of(&post, "/v1/messages/count_tokens"), None);
        assert_eq!(Kind::of(&Method::GET, "/v1/models"), None);
        assert_eq!(Kind::of(&post, "/admin/v1/keys"), None);
    }

    #[test]
    fn usage_is_read_in_each_clients_format() {
        let none = Usage::default();
        let chat = json!({"usage": {"prompt_tokens": 10, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 4}}});
        let u = usage_in(Kind::Chat, &chat, &none).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cache_read_tokens), (10, 5, 4));

        // Anthropic's input excludes the cache, and a stream reports in two parts.
        let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 3, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 2, "output_tokens": 1}}});
        let first = usage_in(Kind::Messages, &start, &none).unwrap();
        assert_eq!((first.prompt_tokens, first.cache_read_tokens, first.cache_write_tokens), (12, 7, 2));
        let delta = json!({"type": "message_delta", "usage": {"output_tokens": 40}});
        let last = usage_in(Kind::Messages, &delta, &first).unwrap();
        assert_eq!((last.prompt_tokens, last.completion_tokens, last.cache_read_tokens), (12, 40, 7));

        let gemini = json!({"usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 3, "thoughtsTokenCount": 2, "cachedContentTokenCount": 1}});
        let u = usage_in(Kind::Gemini, &gemini, &none).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.reasoning_tokens, u.cache_read_tokens), (9, 5, 2, 1));

        let done = json!({"type": "response.completed", "response": {"usage": {"input_tokens": 6, "output_tokens": 2, "input_tokens_details": {"cached_tokens": 1}, "output_tokens_details": {"reasoning_tokens": 1}}}});
        let u = usage_in(Kind::Responses, &done, &none).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cache_read_tokens, u.reasoning_tokens), (6, 2, 1, 1));
        assert!(
            usage_in(Kind::Responses, &json!({"type": "response.created", "response": {"usage": null}}), &none)
                .is_none()
        );
    }

    #[test]
    fn frames_end_either_way() {
        assert_eq!(frame_end(b"data: x\n\nmore"), Some(9));
        assert_eq!(frame_end(b"data: x\r\n\r\nmore"), Some(11));
        assert_eq!(frame_end(b"data: x\n"), None);
    }

    #[test]
    fn error_messages_lose_what_looks_like_a_credential() {
        let said = "Incorrect API key provided: sk-abcdefghijklmnopqrstuvwx. Find yours at example.com/keys.";
        let cleaned = clean_error_message(said);
        assert_eq!(cleaned, "Incorrect API key provided: [removed] Find yours at example.com/keys.");
        assert_eq!(clean_error_message("x".repeat(5000).as_str()), "[removed]");
        let long = "word ".repeat(1000);
        let cleaned = clean_error_message(&long);
        assert!(cleaned.len() <= MOST_ERROR_MESSAGE && cleaned.starts_with("word word"));
        assert_eq!(error_message_in(br#"{"error":{"message":"it broke"}}"#).as_deref(), Some("it broke"));
        assert_eq!(error_message_in(b"not json"), None);
    }

    #[test]
    fn error_codes_are_found() {
        assert_eq!(error_code_in(br#"{"error":{"code":"rate_limited","type":"x"}}"#).as_deref(), Some("rate_limited"));
        assert_eq!(error_code_in(br#"{"error":{"type":"not_found_error"}}"#).as_deref(), Some("not_found"));
        assert_eq!(error_code_in(br#"{"error":{"type":"odd_error"}}"#).as_deref(), Some("odd_error"));
        assert_eq!(
            error_code_in(br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"domain":"llmvega","reason":"BUDGET_EXCEEDED"}]}}"#)
                .as_deref(),
            Some("budget_exceeded"),
            "the gateway's own reason, not the status it shares with rate limits"
        );
        assert_eq!(
            error_code_in(br#"{"error":{"code":503,"status":"UNAVAILABLE"}}"#).as_deref(),
            Some("service_unavailable")
        );
        assert_eq!(error_code_in(b"not json"), None);
    }
}
