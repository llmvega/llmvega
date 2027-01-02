//! Request logs in the shapes particular services take: Langfuse traces, LangSmith runs and
//! Datadog log entries. Each request is one trace or run, named for the model it went to, with
//! its usage and cost; what was said goes along only when the destination includes bodies.

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::{
    LogEvent,
    exporter::{ExportError, Exporter, http_client},
};

fn base_url(kind: &str, base: &str, path: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(&format!("{}{path}", base.trim_end_matches('/')))
        .map_err(|_| format!("{kind}: the address is not valid"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{kind}: the address must be http(s)"));
    }
    Ok(url)
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The name a trace or run goes by: the model asked for, or what kind of call it was.
fn name_of(e: &LogEvent) -> String {
    e.model.requested.clone().or_else(|| e.model.group.clone()).unwrap_or_else(|| e.call_type.clone())
}

fn cost_of(e: &LogEvent) -> Option<f64> {
    e.cost.as_deref().and_then(|c| c.parse().ok())
}

/// What the gateway knows about a request besides its usage, as flat metadata.
fn metadata(e: &LogEvent) -> Map<String, Value> {
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        if !v.is_null() {
            m.insert(k.into(), v);
        }
    };
    put("request_id", json!(e.request_id));
    put("call_type", json!(e.call_type));
    put("status", json!(e.status));
    put("http_status", json!(e.http_status));
    put("provider", json!(e.model.provider));
    put("model_group", json!(e.model.group));
    put("upstream_model", json!(e.model.upstream));
    put("deployment", json!(e.model.deployment));
    put("attempts", json!(e.attempts));
    if !e.fallbacks.is_empty() {
        put("fallbacks", json!(e.fallbacks));
    }
    put("stream", json!(e.stream));
    put("cache_hit", json!(e.cache.hit));
    put("cost", json!(e.cost));
    put("cost_breakdown", e.cost_breakdown.clone().unwrap_or(Value::Null));
    put("usage_estimated", json!(e.usage.estimated));
    put("api_key_id", json!(e.attribution.api_key_id));
    put("user_id", json!(e.attribution.user_id));
    put("team_id", json!(e.attribution.team_id));
    put("project_id", json!(e.attribution.project_id));
    put("organization_id", json!(e.attribution.organization_id));
    put("trace_id", json!(e.trace_id));
    if let Some(err) = &e.error {
        put("error_code", json!(err.code));
    }
    m
}

fn error_text(e: &LogEvent) -> Option<String> {
    e.error
        .as_ref()
        .map(|err| err.message.clone().or_else(|| err.code.clone()).unwrap_or_else(|| format!("failed: {}", e.status)))
}

async fn sent(kind: &str, request: reqwest::RequestBuilder) -> Result<reqwest::Response, ExportError> {
    let response = request.send().await.map_err(|e| ExportError::from_request(kind, &e))?;
    if response.status().is_success() { Ok(response) } else { Err(ExportError::from_status(kind, response.status())) }
}

// ---------------------------------------------------------------------------------------------
// Langfuse
// ---------------------------------------------------------------------------------------------

const LANGFUSE: &str = "langfuse";

/// Langfuse's ingestion API: each request a trace holding one generation, sent with the project's
/// public and secret keys. Ids are the request's, so a batch sent again replaces rather than adds.
pub struct LangfuseExporter {
    http: reqwest::Client,
    url: reqwest::Url,
    public_key: String,
    secret_key: String,
}

impl LangfuseExporter {
    pub fn new(host: &str, public_key: &str, secret_key: &str) -> Result<Self, String> {
        Ok(Self {
            http: http_client(),
            url: base_url(LANGFUSE, host, "/api/public/ingestion")?,
            public_key: public_key.into(),
            secret_key: secret_key.into(),
        })
    }
}

/// The ingestion batch for `events`.
pub fn langfuse_batch(events: &[LogEvent]) -> Value {
    let batch: Vec<Value> = events
        .iter()
        .flat_map(|e| {
            let trace = e.request_id.to_string();
            let now = rfc3339(e.ended_at);
            let mut tags = e.attribution.tags.clone();
            if e.test {
                tags.push("test".into());
            }
            let trace_body = json!({
                "id": trace,
                "name": name_of(e),
                "timestamp": rfc3339(e.started_at),
                "userId": e.attribution.end_user,
                "sessionId": e.attribution.session_id,
                "tags": tags,
                "input": e.request_body,
                "output": e.response_body,
                "metadata": metadata(e),
            });
            let mut usage = json!({
                "input": e.usage.prompt_tokens,
                "output": e.usage.completion_tokens,
                "total": e.usage.total_tokens,
            });
            if e.usage.cache_read_tokens > 0 {
                usage["cache_read_input_tokens"] = json!(e.usage.cache_read_tokens);
            }
            if e.usage.reasoning_tokens > 0 {
                usage["reasoning"] = json!(e.usage.reasoning_tokens);
            }
            let generation = json!({
                "id": format!("{trace}-generation"),
                "traceId": trace,
                "name": e.call_type,
                "startTime": rfc3339(e.started_at),
                "endTime": rfc3339(e.ended_at),
                "completionStartTime": e.first_token_at.map(rfc3339),
                "model": e.model.upstream.clone().or_else(|| e.model.requested.clone()),
                "input": e.request_body,
                "output": e.response_body,
                "usageDetails": usage,
                "costDetails": cost_of(e).map(|total| json!({"total": total})),
                "level": if e.error.is_some() { "ERROR" } else { "DEFAULT" },
                "statusMessage": error_text(e),
                "metadata": metadata(e),
            });
            [
                json!({"id": format!("{trace}-trace"), "timestamp": now, "type": "trace-create", "body": trace_body}),
                json!({"id": format!("{trace}-generation"), "timestamp": now, "type": "generation-create", "body": generation}),
            ]
        })
        .collect();
    json!({ "batch": batch })
}

#[async_trait]
impl Exporter for LangfuseExporter {
    fn kind(&self) -> &'static str {
        LANGFUSE
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let request = self
            .http
            .post(self.url.clone())
            .basic_auth(&self.public_key, Some(&self.secret_key))
            .json(&langfuse_batch(events));
        let response = sent(LANGFUSE, request).await?;
        // Answered 207 with the items it could not take: a server's trouble is worth another try
        // (the ids make it safe), a refusal of what was sent is not.
        let answer: Value = response.json().await.unwrap_or(Value::Null);
        let errors = answer.get("errors").and_then(Value::as_array).cloned().unwrap_or_default();
        if errors.is_empty() {
            return Ok(());
        }
        let passing = errors
            .iter()
            .any(|e| e.get("status").and_then(Value::as_u64).is_some_and(|s| s >= 500 || s == 429 || s == 408));
        let message = format!("{LANGFUSE}: {} of the batch refused", errors.len());
        Err(if passing { ExportError::retryable(message) } else { ExportError::permanent(message) })
    }
}

// ---------------------------------------------------------------------------------------------
// LangSmith
// ---------------------------------------------------------------------------------------------

const LANGSMITH: &str = "langsmith";

/// LangSmith's batch run API: each request a root `llm` run in the named project.
pub struct LangsmithExporter {
    http: reqwest::Client,
    url: reqwest::Url,
    api_key: String,
    project: String,
}

impl LangsmithExporter {
    pub fn new(endpoint: &str, api_key: &str, project: &str) -> Result<Self, String> {
        Ok(Self {
            http: http_client(),
            url: base_url(LANGSMITH, endpoint, "/runs/batch")?,
            api_key: api_key.into(),
            project: project.into(),
        })
    }
}

/// The runs to post for `events`, in `project`.
pub fn langsmith_batch(events: &[LogEvent], project: &str) -> Value {
    let runs: Vec<Value> = events
        .iter()
        .map(|e| {
            let id = e.request_id;
            let mut extra = metadata(e);
            extra.insert("ls_provider".into(), json!(e.model.provider));
            extra.insert("ls_model_name".into(), json!(e.model.upstream.clone().or_else(|| e.model.requested.clone())));
            if let Some(user) = &e.attribution.end_user {
                extra.insert("end_user".into(), json!(user));
            }
            if let Some(session) = &e.attribution.session_id {
                extra.insert("session_id".into(), json!(session));
            }
            let usage = json!({
                "input_tokens": e.usage.prompt_tokens,
                "output_tokens": e.usage.completion_tokens,
                "total_tokens": e.usage.total_tokens,
            });
            let mut outputs = match &e.response_body {
                Some(Value::Object(body)) => body.clone(),
                Some(other) => Map::from_iter([("output".to_string(), other.clone())]),
                None => Map::new(),
            };
            outputs.insert("usage_metadata".into(), usage);
            let mut tags = e.attribution.tags.clone();
            if e.test {
                tags.push("test".into());
            }
            json!({
                "id": id,
                "trace_id": id,
                "dotted_order": format!("{}{}", e.started_at.format("%Y%m%dT%H%M%S%6fZ"), id),
                "name": name_of(e),
                "run_type": "llm",
                "start_time": rfc3339(e.started_at),
                "end_time": rfc3339(e.ended_at),
                "inputs": match &e.request_body {
                    Some(Value::Object(body)) => Value::Object(body.clone()),
                    Some(other) => json!({"input": other}),
                    None => json!({}),
                },
                "outputs": outputs,
                "error": error_text(e),
                "session_name": project,
                "tags": tags,
                "total_cost": cost_of(e),
                "extra": {"metadata": extra},
            })
        })
        .collect();
    json!({ "post": runs })
}

#[async_trait]
impl Exporter for LangsmithExporter {
    fn kind(&self) -> &'static str {
        LANGSMITH
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let mut key = reqwest::header::HeaderValue::from_str(&self.api_key)
            .map_err(|_| ExportError::permanent("langsmith: the API key is not valid in a header"))?;
        key.set_sensitive(true);
        let request =
            self.http.post(self.url.clone()).header("x-api-key", key).json(&langsmith_batch(events, &self.project));
        sent(LANGSMITH, request).await.map(|_| ())
    }
}

// ---------------------------------------------------------------------------------------------
// Datadog
// ---------------------------------------------------------------------------------------------

const DATADOG: &str = "datadog";
/// The most entries Datadog takes in one request.
const DATADOG_MOST: usize = 1000;

/// Datadog's log intake (v2): each request one structured log entry, with the event's fields as
/// its attributes, so they can be searched and graphed.
pub struct DatadogExporter {
    http: reqwest::Client,
    url: reqwest::Url,
    api_key: String,
    service: String,
    tags: Vec<String>,
}

impl DatadogExporter {
    /// `intake` is the site's log intake, such as `https://http-intake.logs.datadoghq.com`.
    pub fn new(intake: &str, api_key: &str, service: &str, tags: &[String]) -> Result<Self, String> {
        Ok(Self {
            http: http_client(),
            url: base_url(DATADOG, intake, "/api/v2/logs")?,
            api_key: api_key.into(),
            service: service.into(),
            tags: tags.to_vec(),
        })
    }
}

/// The log entries for `events`.
pub fn datadog_entries(events: &[LogEvent], service: &str, tags: &[String]) -> Vec<Value> {
    events
        .iter()
        .map(|e| {
            let mut entry = serde_json::to_value(e).unwrap_or_else(|_| json!({}));
            let mut ddtags: Vec<String> = tags.to_vec();
            ddtags.push(format!("call_type:{}", e.call_type));
            if let Some(model) = &e.model.requested {
                ddtags.push(format!("model:{model}"));
            }
            if let Some(provider) = &e.model.provider {
                ddtags.push(format!("provider:{provider}"));
            }
            ddtags.push(format!("status:{}", e.status));
            ddtags.extend(e.attribution.tags.iter().map(|t| format!("request_tag:{t}")));
            if let Value::Object(fields) = &mut entry {
                fields.insert("ddsource".into(), json!("llmvega"));
                fields.insert("service".into(), json!(service));
                fields.insert("ddtags".into(), json!(ddtags.join(",")));
                fields.insert(
                    "message".into(),
                    json!(format!("{} {} {} in {} ms", e.call_type, name_of(e), e.status, e.duration_ms)),
                );
                fields.insert("status".into(), json!(if e.error.is_some() { "error" } else { "info" }));
                fields.insert("outcome".into(), json!(e.status));
                // `cost` stays a decimal string, as in every other destination; this copy is a
                // number, so a measure facet on it can be summed and graphed.
                if let Some(amount) = cost_of(e) {
                    fields.insert("cost_amount".into(), json!(amount));
                }
            }
            entry
        })
        .collect()
}

#[async_trait]
impl Exporter for DatadogExporter {
    fn kind(&self) -> &'static str {
        DATADOG
    }

    async fn export(&self, events: &[LogEvent]) -> Result<(), ExportError> {
        let mut key = reqwest::header::HeaderValue::from_str(&self.api_key)
            .map_err(|_| ExportError::permanent("datadog: the API key is not valid in a header"))?;
        key.set_sensitive(true);
        for chunk in events.chunks(DATADOG_MOST) {
            let request = self.http.post(self.url.clone()).header("DD-API-KEY", key.clone()).json(&datadog_entries(
                chunk,
                &self.service,
                &self.tags,
            ));
            sent(DATADOG, request).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogError, LogModel, LogUsage};

    fn sample() -> LogEvent {
        let mut e = LogEvent::test_event();
        e.model = LogModel {
            requested: Some("gpt-mini".into()),
            group: Some("gpt-mini".into()),
            provider: Some("openai".into()),
            upstream: Some("gpt-4o-mini".into()),
            deployment: None,
        };
        e.usage = LogUsage { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17, ..Default::default() };
        e.cost = Some("0.0042".into());
        e.attribution.end_user = Some("u-1".into());
        e.attribution.tags = vec!["beta".into()];
        e
    }

    #[test]
    fn langfuse_gets_a_trace_and_its_generation() {
        let e = sample();
        let batch = langfuse_batch(std::slice::from_ref(&e));
        let items = batch["batch"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "trace-create");
        assert_eq!(items[0]["body"]["id"], e.request_id.to_string());
        assert_eq!(items[0]["body"]["userId"], "u-1");
        assert_eq!(items[0]["body"]["name"], "gpt-mini");
        let g = &items[1]["body"];
        assert_eq!(items[1]["type"], "generation-create");
        assert_eq!(g["traceId"], e.request_id.to_string());
        assert_eq!(g["model"], "gpt-4o-mini");
        assert_eq!(g["usageDetails"], json!({"input": 12, "output": 5, "total": 17}));
        assert_eq!(g["costDetails"]["total"], 0.0042);
        assert_eq!(g["level"], "DEFAULT");
        // No bodies unless the destination includes them.
        assert!(g["input"].is_null() && items[0]["body"]["input"].is_null());
    }

    #[test]
    fn langsmith_gets_a_root_llm_run_in_its_project() {
        let mut e = sample();
        e.error = Some(LogError { code: Some("rate_limited".into()), message: None });
        let batch = langsmith_batch(std::slice::from_ref(&e), "prod");
        let run = &batch["post"][0];
        assert_eq!(run["id"], e.request_id.to_string());
        assert_eq!(run["trace_id"], run["id"]);
        assert_eq!(run["run_type"], "llm");
        assert_eq!(run["session_name"], "prod");
        assert_eq!(run["error"], "rate_limited");
        assert_eq!(run["outputs"]["usage_metadata"]["total_tokens"], 17);
        assert_eq!(run["extra"]["metadata"]["ls_model_name"], "gpt-4o-mini");
        let dotted = run["dotted_order"].as_str().unwrap();
        assert!(dotted.ends_with(&e.request_id.to_string()) && dotted.contains('T') && dotted.contains('Z'));
    }

    #[test]
    fn datadog_gets_searchable_entries() {
        let e = sample();
        let entries = datadog_entries(std::slice::from_ref(&e), "gateway", &["env:prod".into()]);
        let entry = &entries[0];
        assert_eq!(entry["ddsource"], "llmvega");
        assert_eq!(entry["service"], "gateway");
        let tags = entry["ddtags"].as_str().unwrap();
        for t in ["env:prod", "model:gpt-mini", "provider:openai", "request_tag:beta"] {
            assert!(tags.split(',').any(|x| x == t), "{t} in {tags}");
        }
        assert_eq!(entry["request_id"], e.request_id.to_string());
        assert_eq!(entry["usage"]["total_tokens"], 17);
        assert_eq!(entry["status"], "info");
        assert_eq!(entry["cost"], "0.0042", "the exact cost stays as it is");
        assert_eq!(entry["cost_amount"], 0.0042, "and a number can be graphed");
        let mut free = sample();
        free.cost = None;
        assert!(datadog_entries(&[free], "gateway", &[])[0].get("cost_amount").is_none());
    }

    #[test]
    fn addresses_must_be_http() {
        assert!(LangfuseExporter::new("ftp://x", "pk", "sk").is_err());
        assert!(LangsmithExporter::new("not a url", "k", "p").is_err());
        assert!(DatadogExporter::new("https://http-intake.logs.datadoghq.eu", "k", "s", &[]).is_ok());
    }
}
